use crate::convert::{format_ts, i64_to_u64, opt_u64_to_i64};
use crate::store::{decode_github_timeline_row, decode_issue_lifecycle_row, decode_stored_event};
use fabrica_core::escalations::{
    FleetEscalationPage, FleetEscalationQuery, FleetEscalationState, FleetEscalations,
    derive_fleet_escalation,
};
use fabrica_core::telemetry::{LogRecord, events};
use fabrica_core::telemetry_api::{IssueLifecycleMap, TelemetryStoreError};
use rusqlite::{Connection, Transaction, params};

fn error(e: impl std::fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("SQLite fleet escalations: {e}"))
}

pub(crate) fn on_event(
    tx: &Transaction<'_>,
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
        tx.execute(
            "INSERT INTO fleet_escalations (repo, work_key, issue_number, pr_number, agent, occurred_at, event_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (repo, work_key) DO UPDATE SET pr_number = excluded.pr_number,
                agent = excluded.agent, occurred_at = excluded.occurred_at, event_id = excluded.event_id
             WHERE (excluded.occurred_at, excluded.event_id) > (fleet_escalations.occurred_at, fleet_escalations.event_id)",
            params![e.repo, key, issue, pr, e.agent, format_ts(e.ts), e.event_id],
        ).map_err(error)?;
    }
    refresh(tx, &e.repo, issue, pr)
}

pub(crate) fn backfill(tx: &Transaction<'_>) -> Result<(), TelemetryStoreError> {
    let mut stmt = tx
        .prepare("SELECT repo, work_key FROM fleet_escalations")
        .map_err(error)?;
    let mut rows = stmt.query([]).map_err(error)?;
    while let Some(row) = rows.next().map_err(error)? {
        project(
            tx,
            row.get_ref(0).map_err(error)?.as_str().map_err(error)?,
            row.get(1).map_err(error)?,
            true,
        )?;
    }
    Ok(())
}

pub(crate) fn refresh(
    tx: &Transaction<'_>,
    repo: &str,
    number: Option<i64>,
    pr: Option<i64>,
) -> Result<(), TelemetryStoreError> {
    let mut stmt = tx
        .prepare_cached(
            "SELECT work_key FROM fleet_escalations WHERE repo = ?1 AND work_key = ?2
         UNION SELECT work_key FROM fleet_escalations WHERE repo = ?1 AND pr_number IN (?2, ?3)
         UNION SELECT work_key FROM fleet_escalations WHERE repo = ?1 AND pr_number IS NULL
            AND work_key IN (SELECT entity_number FROM github_timeline_events
                WHERE repo = ?1 AND entity_type = 'issue' AND event_type = 'merged' AND pr_number = ?2)",
        )
        .map_err(error)?;
    let mut rows = stmt.query(params![repo, number, pr]).map_err(error)?;
    while let Some(row) = rows.next().map_err(error)? {
        project(tx, repo, row.get(0).map_err(error)?, false)?;
    }
    Ok(())
}

fn project(
    tx: &Transaction<'_>,
    repo: &str,
    key: i64,
    legacy_lifecycle: bool,
) -> Result<(), TelemetryStoreError> {
    let mut stmt = tx
        .prepare_cached(
            "SELECT * FROM telemetry_events WHERE event_id =
            (SELECT event_id FROM fleet_escalations WHERE repo = ?1 AND work_key = ?2)",
        )
        .map_err(error)?;
    let mut rows = stmt.query(params![repo, key]).map_err(error)?;
    let trigger = decode_stored_event(
        rows.next()
            .map_err(error)?
            .ok_or_else(|| error("missing trigger"))?,
    )?
    .record;
    let issue = opt_u64_to_i64(trigger.issue_number, "issue_number")?.filter(|n| *n > 0);
    let pr = opt_u64_to_i64(trigger.pr_number, "pr_number")?.filter(|n| *n > 0);
    let mut stmt = tx.prepare_cached(
        "SELECT * FROM telemetry_events WHERE repo = ?1 AND issue_number = ?2
            AND event IN ('pr.merged','pr.merged_reconciled','issue.completed','issue.completed_reconciled')
         UNION ALL SELECT * FROM telemetry_events WHERE repo = ?1 AND pr_number = ?3
            AND event IN ('pr.merged','pr.merged_reconciled')"
    ).map_err(error)?;
    let mut rows = stmt.query(params![repo, issue, pr]).map_err(error)?;
    let mut completions = Vec::new();
    while let Some(row) = rows.next().map_err(error)? {
        completions.push(decode_stored_event(row)?);
    }
    let mut stmt = tx.prepare_cached(
        "SELECT * FROM github_timeline_events WHERE repo = ?1 AND entity_type IN ('issue','pr')
            AND entity_number IN (?2, ?3) AND event_type IN ('labeled','unlabeled','closed','reopened','merged')
         UNION ALL SELECT * FROM github_timeline_events WHERE repo = ?1 AND event_type = 'merged' AND pr_number = ?3
         UNION ALL SELECT * FROM github_timeline_events WHERE ?3 IS NULL AND repo = ?1
            AND entity_type = 'pr' AND event_type = 'merged'
            AND entity_number IN (SELECT pr_number FROM github_timeline_events
                WHERE repo = ?1 AND entity_type = 'issue' AND entity_number = ?2 AND event_type = 'merged')"
    ).map_err(error)?;
    let mut rows = stmt.query(params![repo, issue, pr]).map_err(error)?;
    let mut github = Vec::new();
    while let Some(row) = rows.next().map_err(error)? {
        github.push(decode_github_timeline_row(row)?);
    }
    let mut lifecycles = IssueLifecycleMap::new();
    if let Some(n) = issue {
        // Migrations 0008 and 0010 replay escalations before 0019 adds the marker.
        let lifecycle_sql = if legacy_lifecycle {
            "SELECT *, FALSE AS rework_unavailable FROM issue_lifecycles WHERE repo = ?1 AND issue_number = ?2"
        } else {
            "SELECT * FROM issue_lifecycles WHERE repo = ?1 AND issue_number = ?2"
        };
        let mut stmt = tx.prepare_cached(lifecycle_sql).map_err(error)?;
        let mut rows = stmt.query(params![repo, n]).map_err(error)?;
        if let Some(row) = rows.next().map_err(error)? {
            let lc = decode_issue_lifecycle_row(row)?;
            lifecycles.insert((lc.repo.clone(), lc.issue_number), lc);
        }
    }
    let summary = derive_fleet_escalation(&trigger, &completions, &github, &lifecycles)
        .ok_or_else(|| error("invalid indexed trigger"))?;
    tx.execute(
        "UPDATE fleet_escalations SET outstanding = ?3, summary = ?4 WHERE repo = ?1 AND work_key = ?2",
        params![repo, key, summary.state == FleetEscalationState::Outstanding, serde_json::to_string(&summary).map_err(error)?],
    ).map_err(error)?;
    Ok(())
}

pub(crate) fn list(
    conn: &Connection,
    repo: Option<&str>,
    agent: Option<&str>,
) -> Result<FleetEscalations, TelemetryStoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT f.repo, f.agent, e.summary,
            (SELECT COUNT(*) FROM fleet_escalations WHERE repo = f.repo AND agent = f.agent AND outstanding = 1)
         FROM agent_fleet_state f CROSS JOIN fleet_escalations e ON e.repo = f.repo AND e.work_key = (
            SELECT work_key FROM fleet_escalations WHERE repo = f.repo AND agent = f.agent
            ORDER BY outstanding DESC, occurred_at DESC, event_id DESC LIMIT 1)
         WHERE (?1 IS NULL OR f.repo = ?1) AND (?2 IS NULL OR f.agent = ?2)"
    ).map_err(error)?;
    let mut rows = stmt.query(params![repo, agent]).map_err(error)?;
    let mut result = FleetEscalations::new();
    while let Some(row) = rows.next().map_err(error)? {
        let summary: String = row.get(2).map_err(error)?;
        result.insert(
            (row.get(0).map_err(error)?, row.get(1).map_err(error)?),
            (
                serde_json::from_str(&summary).map_err(error)?,
                i64_to_u64(row.get(3).map_err(error)?, "outstanding")?,
            ),
        );
    }
    Ok(result)
}

pub(crate) fn page(
    conn: &mut Connection,
    request: FleetEscalationQuery,
) -> Result<FleetEscalationPage, TelemetryStoreError> {
    let tx = conn.transaction().map_err(error)?;
    let (total, issue_count) = tx
        .query_row(
            "SELECT COUNT(*), COUNT(*) FILTER (WHERE work_key > 0)
             FROM fleet_escalations WHERE repo = ?1 AND agent = ?2 AND outstanding = 1",
            params![request.repo, request.agent],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(error)?;
    let mut items = Vec::new();
    {
        let seek = if request.before.is_some() {
            "AND (occurred_at, event_id) < (?4, ?5)"
        } else {
            ""
        };
        let mut stmt = tx
            .prepare_cached(&format!(
                "SELECT summary FROM fleet_escalations
                 WHERE repo = ?1 AND agent = ?2 AND outstanding = 1 {seek}
                 ORDER BY occurred_at DESC, event_id DESC LIMIT ?3"
            ))
            .map_err(error)?;
        let mut rows = match &request.before {
            Some((at, id)) => stmt.query(params![
                request.repo,
                request.agent,
                request.fetch_limit(),
                format_ts(*at),
                id
            ]),
            None => stmt.query(params![request.repo, request.agent, request.fetch_limit()]),
        }
        .map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            let summary = row.get_ref(0).map_err(error)?.as_str().map_err(error)?;
            items.push(serde_json::from_str(summary).map_err(error)?);
        }
    }
    tx.commit().map_err(error)?;
    request.finish(items, total, issue_count)
}
