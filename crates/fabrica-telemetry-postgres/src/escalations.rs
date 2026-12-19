use crate::query::{
    i64_to_u64, row_to_github_timeline_event, row_to_issue_lifecycle, row_to_stored_event,
    u64_to_i64,
};
use fabrica_core::escalations::{
    FleetEscalationPage, FleetEscalationQuery, FleetEscalationState, FleetEscalationSummary,
    FleetEscalations, derive_fleet_escalation,
};
use fabrica_core::telemetry::{LogRecord, events};
use fabrica_core::telemetry_api::{IssueLifecycleMap, TelemetryStoreError};
use sqlx_core::{query::query, row::Row, transaction::Transaction, types::Json};
use sqlx_postgres::{PgPool, Postgres};

fn error(e: impl std::fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("PostgreSQL fleet escalations: {e}"))
}

// Serialize trigger and evidence writes even when there is not yet a work row to lock.
pub(crate) async fn lock(
    tx: &mut Transaction<'_, Postgres>,
    repo: &str,
) -> Result<(), TelemetryStoreError> {
    query("SELECT pg_advisory_xact_lock(hashtext('fabrica:fleet_escalations'), hashtext($1))")
        .bind(repo)
        .execute(&mut **tx)
        .await
        .map_err(error)?;
    Ok(())
}

pub(crate) async fn on_event(
    tx: &mut Transaction<'_, Postgres>,
    e: &LogRecord,
    issue: Option<i64>,
    pr: Option<i64>,
) -> Result<(), TelemetryStoreError> {
    if e.event == events::ESCALATION_TRIGGERED {
        let Some(key) = issue
            .filter(|n| *n > 0)
            .or_else(|| pr.filter(|n| *n > 0).map(|n| -n))
        else {
            return Ok(());
        };
        query(
            "INSERT INTO fleet_escalations (repo, work_key, issue_number, pr_number, agent, occurred_at, event_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (repo, work_key) DO UPDATE SET pr_number = excluded.pr_number,
                agent = excluded.agent, occurred_at = excluded.occurred_at, event_id = excluded.event_id
             WHERE (excluded.occurred_at, excluded.event_id) > (fleet_escalations.occurred_at, fleet_escalations.event_id)"
        ).bind(&e.repo).bind(key).bind(issue).bind(pr).bind(&e.agent).bind(e.ts).bind(&e.event_id)
            .execute(&mut **tx).await.map_err(error)?;
    }
    refresh(tx, &e.repo, issue, pr).await
}

pub(crate) async fn backfill(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<(), TelemetryStoreError> {
    let rows = query("SELECT repo, work_key FROM fleet_escalations")
        .fetch_all(&mut **tx)
        .await
        .map_err(error)?;
    for row in rows {
        project(
            tx,
            row.try_get("repo").map_err(error)?,
            row.try_get("work_key").map_err(error)?,
            true,
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn refresh(
    tx: &mut Transaction<'_, Postgres>,
    repo: &str,
    number: Option<i64>,
    pr: Option<i64>,
) -> Result<(), TelemetryStoreError> {
    let rows = query(
        "SELECT work_key FROM fleet_escalations WHERE repo = $1 AND (work_key = $2 OR pr_number IN ($2, $3))
         UNION SELECT work_key FROM fleet_escalations WHERE repo = $1 AND pr_number IS NULL
            AND work_key IN (SELECT entity_number FROM github_timeline_events
                WHERE repo = $1 AND entity_type = 'issue' AND event_type = 'merged' AND pr_number = $2)"
    ).bind(repo).bind(number).bind(pr).fetch_all(&mut **tx).await.map_err(error)?;
    for row in rows {
        project(tx, repo, row.try_get("work_key").map_err(error)?, false).await?;
    }
    Ok(())
}

async fn project(
    tx: &mut Transaction<'_, Postgres>,
    repo: &str,
    key: i64,
    legacy_lifecycle: bool,
) -> Result<(), TelemetryStoreError> {
    let row = query(
        "SELECT * FROM telemetry_events WHERE event_id =
            (SELECT event_id FROM fleet_escalations WHERE repo = $1 AND work_key = $2)",
    )
    .bind(repo)
    .bind(key)
    .fetch_one(&mut **tx)
    .await
    .map_err(error)?;
    let trigger = row_to_stored_event(&row)?.record;
    let issue = trigger
        .issue_number
        .filter(|n| *n > 0)
        .map(|n| u64_to_i64(n, "issue_number"))
        .transpose()?;
    let pr = trigger
        .pr_number
        .filter(|n| *n > 0)
        .map(|n| u64_to_i64(n, "pr_number"))
        .transpose()?;
    let completions = query(
        "SELECT * FROM telemetry_events WHERE repo = $1 AND issue_number = $2
            AND event IN ('pr.merged','pr.merged_reconciled','issue.completed','issue.completed_reconciled')
         UNION ALL SELECT * FROM telemetry_events WHERE repo = $1 AND pr_number = $3
            AND event IN ('pr.merged','pr.merged_reconciled')"
    ).bind(repo).bind(issue).bind(pr).fetch_all(&mut **tx).await.map_err(error)?
        .iter().map(row_to_stored_event).collect::<Result<Vec<_>, _>>()?;
    let github = query(
        "SELECT * FROM github_timeline_events WHERE repo = $1 AND entity_type IN ('issue','pr')
            AND entity_number IN ($2, $3) AND event_type IN ('labeled','unlabeled','closed','reopened','merged')
         UNION ALL SELECT * FROM github_timeline_events WHERE repo = $1 AND event_type = 'merged' AND pr_number = $3
         UNION ALL SELECT * FROM github_timeline_events WHERE $3 IS NULL AND repo = $1
            AND entity_type = 'pr' AND event_type = 'merged'
            AND entity_number IN (SELECT pr_number FROM github_timeline_events
                WHERE repo = $1 AND entity_type = 'issue' AND entity_number = $2 AND event_type = 'merged')"
    ).bind(repo).bind(issue).bind(pr).fetch_all(&mut **tx).await.map_err(error)?
        .iter().map(row_to_github_timeline_event).collect::<Result<Vec<_>, _>>()?;
    let mut lifecycles = IssueLifecycleMap::new();
    // Migrations 0008 and 0010 replay escalations before 0019 adds the marker.
    let lifecycle_sql = if legacy_lifecycle {
        "SELECT *, FALSE AS rework_unavailable FROM issue_lifecycles WHERE repo = $1 AND issue_number = $2"
    } else {
        "SELECT * FROM issue_lifecycles WHERE repo = $1 AND issue_number = $2"
    };
    if let Some(n) = issue
        && let Some(row) = query(lifecycle_sql)
            .bind(repo)
            .bind(n)
            .fetch_optional(&mut **tx)
            .await
            .map_err(error)?
    {
        let lc = row_to_issue_lifecycle(&row)?;
        lifecycles.insert((lc.repo.clone(), lc.issue_number), lc);
    }
    let summary = derive_fleet_escalation(&trigger, &completions, &github, &lifecycles)
        .ok_or_else(|| error("invalid indexed trigger"))?;
    query("UPDATE fleet_escalations SET outstanding = $3, summary = $4 WHERE repo = $1 AND work_key = $2")
        .bind(repo).bind(key).bind(summary.state == FleetEscalationState::Outstanding).bind(Json(summary))
        .execute(&mut **tx).await.map_err(error)?;
    Ok(())
}

pub(crate) async fn list(
    pool: &PgPool,
    repo: Option<&str>,
    agent: Option<&str>,
) -> Result<FleetEscalations, TelemetryStoreError> {
    let rows = query(
        "SELECT f.repo, f.agent, e.summary,
            (SELECT COUNT(*) FROM fleet_escalations WHERE repo = f.repo AND agent = f.agent AND outstanding) AS n
         FROM agent_fleet_state f JOIN LATERAL (
            SELECT summary FROM fleet_escalations WHERE repo = f.repo AND agent = f.agent
            ORDER BY outstanding DESC, occurred_at DESC, event_id DESC LIMIT 1) e ON TRUE
         WHERE ($1::text IS NULL OR f.repo = $1) AND ($2::text IS NULL OR f.agent = $2)"
    ).bind(repo).bind(agent).fetch_all(pool).await.map_err(error)?;
    let mut result = FleetEscalations::new();
    for row in rows {
        let Json(summary): Json<FleetEscalationSummary> = row.try_get("summary").map_err(error)?;
        result.insert(
            (
                row.try_get("repo").map_err(error)?,
                row.try_get("agent").map_err(error)?,
            ),
            (
                summary,
                i64_to_u64(row.try_get("n").map_err(error)?, "outstanding")?,
            ),
        );
    }
    Ok(result)
}

pub(crate) async fn page(
    pool: &PgPool,
    request: FleetEscalationQuery,
) -> Result<FleetEscalationPage, TelemetryStoreError> {
    let rows = query(
        "WITH counts AS (
            SELECT COUNT(*) AS total, COUNT(*) FILTER (WHERE work_key > 0) AS issue_count
            FROM fleet_escalations WHERE repo = $1 AND agent = $2 AND outstanding
         ), page AS (
            SELECT occurred_at, event_id, summary FROM fleet_escalations
            WHERE repo = $1 AND agent = $2 AND outstanding
              AND (occurred_at, event_id) < (COALESCE($3, 'infinity'::timestamptz), $4)
            ORDER BY occurred_at DESC, event_id DESC LIMIT $5
         )
         SELECT total, issue_count, event_id, summary FROM counts LEFT JOIN page ON TRUE
         ORDER BY occurred_at DESC, event_id DESC",
    )
    .bind(&request.repo)
    .bind(&request.agent)
    .bind(request.before.as_ref().map(|(at, _)| *at))
    .bind(request.before.as_ref().map(|(_, id)| id.as_str()))
    .bind(i64::try_from(request.fetch_limit()).map_err(error)?)
    .fetch_all(pool)
    .await
    .map_err(error)?;
    let first = rows.first().ok_or_else(|| error("missing counts"))?;
    let total = i64_to_u64(first.try_get("total").map_err(error)?, "total")?;
    let issue_count = i64_to_u64(first.try_get("issue_count").map_err(error)?, "issue_count")?;
    let mut items = Vec::new();
    for row in rows {
        if row
            .try_get::<Option<&str>, _>("event_id")
            .map_err(error)?
            .is_some()
        {
            let Json(summary): Json<FleetEscalationSummary> =
                row.try_get("summary").map_err(error)?;
            items.push(summary);
        }
    }
    request.finish(items, total, issue_count)
}
