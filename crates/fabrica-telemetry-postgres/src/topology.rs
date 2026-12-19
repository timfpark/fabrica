use crate::query::{ISSUE_LIFECYCLE_SELECT, i64_to_u64, row_to_issue_lifecycle, u64_to_i64};
use crate::store::upsert_lifecycle;
use fabrica_core::telemetry::{LogRecord, WorkflowId};
use fabrica_core::telemetry_api::{
    IssueLifecycleSummary, MAX_TOPOLOGY_UNITS, ObservedWorkflow, TelemetryStoreError,
    TimeRangeQuery, TopologyBackfillUnit, TopologyEventUnit, TopologyProjectionPage, TopologyQuery,
    TopologyStatus, TopologyWrite, UnitTopologyProjection,
};
use sqlx_core::{query::query, row::Row, transaction::Transaction, types::Json};
use sqlx_postgres::{PgPool, PgRow, Postgres};

pub(crate) fn db_error(err: impl std::fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("PostgreSQL topology: {err}"))
}

pub(crate) async fn index_event(
    tx: &mut Transaction<'_, Postgres>,
    record: &LogRecord,
    unit: TopologyEventUnit<'_>,
) -> Result<(), TelemetryStoreError> {
    query(
        "INSERT INTO workflow_units (repo, workflow, unit_key, issue_number, latest_activity, completed)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (repo, workflow, unit_key) DO UPDATE SET
            issue_number = COALESCE(excluded.issue_number, workflow_units.issue_number),
            latest_activity = GREATEST(workflow_units.latest_activity, excluded.latest_activity),
            completed = workflow_units.completed OR excluded.completed"
    ).bind(&record.repo).bind(record.workflow.as_str()).bind(unit.key)
        .bind(unit.issue_number.map(|n| u64_to_i64(n, "issue_number")).transpose()?)
        .bind(record.ts).bind(unit.completed).execute(&mut **tx).await.map_err(db_error)?;
    Ok(())
}

pub(crate) async fn replace(
    pool: &PgPool,
    unit: &UnitTopologyProjection,
    lifecycle: Option<&IssueLifecycleSummary>,
    mode: TopologyWrite,
) -> Result<bool, TelemetryStoreError> {
    if let Some(summary) = lifecycle {
        unit.validate_lifecycle(summary)?;
    }
    let mut tx = pool.begin().await.map_err(db_error)?;
    if let Some(summary) = lifecycle {
        crate::escalations::lock(&mut tx, &summary.repo).await?;
    }
    let issue = unit
        .issue_number
        .map(|n| u64_to_i64(n, "issue_number"))
        .transpose()?;
    // Lock the unit before deleting any children, including for concurrent first writes.
    let sql = match &mode {
        TopologyWrite::ReworkOnly(previous) => {
            let Some(summary) = lifecycle else {
                return Err(TelemetryStoreError::Validation("missing rework lifecycle".into()));
            };
            let row = query(&format!(
                "{} WHERE repo = $1 AND issue_number = $2 FOR UPDATE",
                ISSUE_LIFECYCLE_SELECT.as_str()
            ))
            .bind(&summary.repo)
            .bind(issue)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?;
            if !previous.needs_rework_backfill()
                || row.as_ref().map(row_to_issue_lifecycle).transpose()?.as_ref()
                    != Some(previous.as_ref())
            {
                return Ok(false);
            }
            query(
                "UPDATE issue_lifecycles SET rework_active_agent_execution_ms = $3,
                 rework_remote_ci_wait_ms = $4, rework_peer_review_queue_wait_ms = $5,
                 rework_unavailable = $6 WHERE repo = $1 AND issue_number = $2",
            )
            .bind(&summary.repo)
            .bind(issue)
            .bind(u64_to_i64(summary.rework_active_agent_execution_ms, "rework_active_agent_execution_ms")?)
            .bind(u64_to_i64(summary.rework_remote_ci_wait_ms, "rework_remote_ci_wait_ms")?)
            .bind(u64_to_i64(summary.rework_peer_review_queue_wait_ms, "rework_peer_review_queue_wait_ms")?)
            .bind(summary.rework_unavailable)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
            tx.commit().await.map_err(db_error)?;
            return Ok(true);
        }
        TopologyWrite::Live => "INSERT INTO workflow_units (repo, workflow, unit_key, issue_number, has_runner_telemetry, has_rows)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (repo, workflow, unit_key) DO UPDATE SET issue_number = excluded.issue_number,
            has_runner_telemetry = excluded.has_runner_telemetry, has_rows = excluded.has_rows",
        TopologyWrite::Backfill(_) => "UPDATE workflow_units SET has_runner_telemetry = $5, has_rows = $6
         WHERE repo = $1 AND workflow = $2 AND unit_key = $3 AND issue_number IS NOT DISTINCT FROM $4
           AND has_runner_telemetry IS NULL",
    };
    let changed = query(sql)
        .bind(&unit.repo)
        .bind(unit.workflow.as_str())
        .bind(&unit.unit_key)
        .bind(issue)
        .bind(unit.has_runner_telemetry)
        .bind(unit.has_rows())
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    if changed.rows_affected() == 0 {
        return Ok(false);
    }
    if let (TopologyWrite::Backfill(previous), Some(_)) = (mode, lifecycle) {
        let row = query(&format!(
            "{} WHERE repo = $1 AND issue_number = $2",
            ISSUE_LIFECYCLE_SELECT.as_str()
        ))
        .bind(&unit.repo)
        .bind(issue)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?;
        if row
            .as_ref()
            .map(row_to_issue_lifecycle)
            .transpose()?
            .as_ref()
            != previous.as_deref()
        {
            return Ok(false);
        }
    }

    for table in [
        "workflow_stage_executions",
        "workflow_transitions",
        "workflow_loop_cycles",
    ] {
        query(&format!(
            "DELETE FROM {table} WHERE repo = $1 AND workflow = $2 AND unit_key = $3"
        ))
        .bind(&unit.repo)
        .bind(unit.workflow.as_str())
        .bind(&unit.unit_key)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    }
    // Expand each typed row set once, without a round trip per visit or cycle.
    query(
        "INSERT INTO workflow_stage_executions (repo, workflow, unit_key, issue_number, visit_index,
            node_id, stage, agent, model, pass_kind, loop_id, loop_cycle, started_at, ended_at,
            wall_clock_ms, active_duration_ms, ai_credits, row_order)
         SELECT $1, $2, $3, $4, visit_index, node_id, stage, agent, model, pass_kind, loop_id,
            loop_cycle, started_at, ended_at, wall_clock_ms, active_duration_ms, ai_credits, ordinality
         FROM jsonb_populate_recordset(NULL::workflow_stage_executions, $5) WITH ORDINALITY"
    ).bind(&unit.repo).bind(unit.workflow.as_str()).bind(&unit.unit_key).bind(issue)
        .bind(Json(&unit.stage_executions)).execute(&mut *tx).await.map_err(db_error)?;
    query(
        "INSERT INTO workflow_transitions (repo, workflow, unit_key, issue_number, transition_index,
            from_node, to_node, edge_kind, loop_id, loop_cycle, agent, model, occurred_at, row_order)
         SELECT $1, $2, $3, $4, transition_index, from_node, to_node, edge_kind,
            loop_id, loop_cycle, agent, model, occurred_at, ordinality
         FROM jsonb_populate_recordset(NULL::workflow_transitions, $5) WITH ORDINALITY"
    ).bind(&unit.repo).bind(unit.workflow.as_str()).bind(&unit.unit_key).bind(issue)
        .bind(Json(&unit.transitions)).execute(&mut *tx).await.map_err(db_error)?;
    query(
        "INSERT INTO workflow_loop_cycles (repo, workflow, unit_key, issue_number, loop_id,
            loop_kind, cycle_number, trigger_node, return_node, agent, model, started_at, ended_at,
            wall_clock_ms, active_duration_ms, row_order)
         SELECT $1, $2, $3, $4, loop_id, loop_kind, cycle_number, trigger_node, return_node,
            agent, model, started_at, ended_at, wall_clock_ms, active_duration_ms, ordinality
         FROM jsonb_populate_recordset(NULL::workflow_loop_cycles, $5) WITH ORDINALITY",
    )
    .bind(&unit.repo)
    .bind(unit.workflow.as_str())
    .bind(&unit.unit_key)
    .bind(issue)
    .bind(Json(&unit.loop_cycles))
    .execute(&mut *tx)
    .await
    .map_err(db_error)?;
    if let Some(summary) = lifecycle {
        upsert_lifecycle(&mut tx, summary).await?;
    }
    tx.commit().await.map_err(db_error)?;
    Ok(true)
}

fn workflow(row: &PgRow) -> Result<WorkflowId, TelemetryStoreError> {
    WorkflowId::new(row.try_get::<&str, _>("workflow").map_err(db_error)?)
        .map_err(|e| TelemetryStoreError::Query(format!("invalid workflow: {e}")))
}

fn count(row: &PgRow, field: &str) -> Result<usize, TelemetryStoreError> {
    usize::try_from(row.try_get::<i64, _>(field).map_err(db_error)?)
        .map_err(|_| TelemetryStoreError::Query(format!("invalid {field} count")))
}

pub(crate) async fn backfill(
    pool: &PgPool,
    repos: &[String],
    after: Option<&TopologyBackfillUnit>,
    limit: usize,
) -> Result<Vec<TopologyBackfillUnit>, TelemetryStoreError> {
    let rows = query(
        "WITH pending AS (
            SELECT repo, workflow, unit_key, issue_number, FALSE AS rework_only FROM workflow_units
            WHERE has_runner_telemetry IS NULL AND (cardinality($1::text[]) = 0 OR repo = ANY($1))
              AND (workflow COLLATE \"C\", repo COLLATE \"C\", unit_key COLLATE \"C\") > ($2, $3, $4)
            ORDER BY workflow COLLATE \"C\", repo COLLATE \"C\", unit_key COLLATE \"C\" LIMIT $5
         ), repairs AS (
            SELECT repo, workflow, issue_trace_id AS unit_key, issue_number, TRUE AS rework_only
            FROM issue_lifecycles
            WHERE NOT rework_unavailable AND rework_ms > 0 AND rework_active_agent_execution_ms = 0
              AND rework_remote_ci_wait_ms = 0 AND rework_peer_review_queue_wait_ms = 0
              AND (cardinality($1::text[]) = 0 OR repo = ANY($1))
              AND (workflow COLLATE \"C\", repo COLLATE \"C\", issue_trace_id COLLATE \"C\") > ($2, $3, $4)
            ORDER BY workflow COLLATE \"C\", repo COLLATE \"C\", issue_trace_id COLLATE \"C\" LIMIT $5
         )
         SELECT repo, workflow, unit_key, issue_number, BOOL_AND(rework_only) AS rework_only
         FROM (SELECT * FROM pending UNION ALL SELECT * FROM repairs) AS units
         GROUP BY workflow, repo, unit_key, issue_number
         ORDER BY workflow COLLATE \"C\", repo COLLATE \"C\", unit_key COLLATE \"C\" LIMIT $5",
    )
    .bind(repos)
    .bind(after.map_or("", |a| a.workflow.as_str()))
    .bind(after.map_or("", |a| a.repo.as_str()))
    .bind(after.map_or("", |a| a.unit_key.as_str()))
    .bind(i64::try_from(limit).unwrap_or(i64::MAX))
    .fetch_all(pool)
    .await
    .map_err(db_error)?;
    rows.iter()
        .map(|row| {
            Ok(TopologyBackfillUnit {
                repo: row.try_get("repo").map_err(db_error)?,
                workflow: workflow(row)?,
                unit_key: row.try_get("unit_key").map_err(db_error)?,
                rework_only: row.try_get("rework_only").map_err(db_error)?,
                issue_number: row
                    .try_get::<Option<i64>, _>("issue_number")
                    .map_err(db_error)?
                    .map(|n| i64_to_u64(n, "issue_number"))
                    .transpose()?,
            })
        })
        .collect()
}

pub(crate) async fn observed(
    pool: &PgPool,
    range: &TimeRangeQuery,
) -> Result<Vec<ObservedWorkflow>, TelemetryStoreError> {
    let rows = query(
        "SELECT workflow, COUNT(DISTINCT (repo, unit_key)) AS units, MAX(ended_at) AS latest
         FROM workflow_activity WHERE ($1::text IS NULL OR repo = $1) AND ($2::text IS NULL OR agent = $2)
           AND ($3::timestamptz IS NULL OR started_at >= $3) AND ($4::timestamptz IS NULL OR started_at <= $4)
         GROUP BY workflow ORDER BY workflow COLLATE \"C\""
    ).bind(&range.repo).bind(&range.agent).bind(range.from).bind(range.to).fetch_all(pool).await.map_err(db_error)?;
    rows.iter()
        .map(|row| {
            Ok(ObservedWorkflow {
                workflow: workflow(row)?,
                observed_unit_count: count(row, "units")?,
                last_activity_at: row.try_get("latest").map_err(db_error)?,
            })
        })
        .collect()
}

pub(crate) async fn page(
    pool: &PgPool,
    filter: &TopologyQuery,
    limit: usize,
) -> Result<TopologyProjectionPage, TelemetryStoreError> {
    let limit = limit.min(MAX_TOPOLOGY_UNITS);
    let completed = match filter.status {
        TopologyStatus::All => None,
        TopologyStatus::Active => Some(false),
        TopologyStatus::Completed => Some(true),
    };
    // Read the metadata and bounded row sets in one snapshot. The metadata row
    // survives even when the model filter or a zero limit excludes every unit.
    let rows = query(
        r#"WITH scoped AS (
            SELECT repo, unit_key, issue_number, has_runner_telemetry AS tracked, model, ended_at
            FROM workflow_activity JOIN workflow_units USING (repo, workflow, unit_key)
            WHERE workflow = $1 AND ($2::text IS NULL OR repo = $2) AND ($3::text IS NULL OR agent = $3)
              AND ($4::timestamptz IS NULL OR started_at >= $4) AND ($5::timestamptz IS NULL OR started_at <= $5)
              AND ($6::boolean IS NULL OR completed = $6) AND has_runner_telemetry IS NOT NULL
         ), matching AS (
            SELECT repo, unit_key, issue_number, tracked, MAX(ended_at) AS activity FROM scoped
            WHERE $7::text IS NULL OR model = $7 GROUP BY repo, unit_key, issue_number, tracked
         ), recent AS (
            SELECT * FROM matching WHERE tracked
            ORDER BY activity DESC, repo COLLATE "C", unit_key COLLATE "C" LIMIT $8
         )
         SELECT NULL AS unit, NULL AS activity, NULL AS repo, NULL AS unit_key,
                ARRAY(SELECT DISTINCT model COLLATE "C" FROM scoped WHERE tracked AND model IS NOT NULL ORDER BY 1) AS models,
                COUNT(*) FILTER (WHERE NOT tracked) AS excluded, COUNT(*) FILTER (WHERE tracked) > $8 AS truncated
         FROM matching
         UNION ALL
         SELECT json_build_object(
             'repo', r.repo, 'workflow', $1, 'unit_key', r.unit_key, 'issue_number', r.issue_number,
             'has_runner_telemetry', true,
             'stage_executions', COALESCE((SELECT json_agg(v ORDER BY row_order) FROM workflow_stage_executions v
                WHERE v.repo = r.repo AND v.workflow = $1 AND v.unit_key = r.unit_key
                  AND ($3 IS NULL OR agent = $3) AND ($7 IS NULL OR model = $7)
                  AND ($4 IS NULL OR started_at >= $4) AND ($5 IS NULL OR started_at <= $5)), '[]'),
             'transitions', COALESCE((SELECT json_agg(t ORDER BY row_order) FROM workflow_transitions t
                WHERE t.repo = r.repo AND t.workflow = $1 AND t.unit_key = r.unit_key
                  AND ($3 IS NULL OR agent = $3) AND ($7 IS NULL OR model = $7)
                  AND ($4 IS NULL OR occurred_at >= $4) AND ($5 IS NULL OR occurred_at <= $5)), '[]'),
             'loop_cycles', COALESCE((SELECT json_agg(c ORDER BY row_order) FROM workflow_loop_cycles c
                WHERE c.repo = r.repo AND c.workflow = $1 AND c.unit_key = r.unit_key
                  AND ($3 IS NULL OR agent = $3) AND ($7 IS NULL OR model = $7)
                  AND ($4 IS NULL OR started_at >= $4) AND ($5 IS NULL OR started_at <= $5)), '[]')
         ), activity, repo COLLATE "C", unit_key COLLATE "C", NULL, NULL, NULL FROM recent r
         ORDER BY activity DESC, repo, unit_key"#
    ).bind(filter.workflow.as_str()).bind(&filter.range.repo).bind(&filter.range.agent)
        .bind(filter.range.from).bind(filter.range.to).bind(completed).bind(&filter.model)
        .bind(i64::try_from(limit).expect("topology cap fits BIGINT"))
        .fetch_all(pool).await.map_err(db_error)?;
    let mut page = TopologyProjectionPage::default();
    for row in rows {
        if let Some(Json(unit)) = row.try_get("unit").map_err(db_error)? {
            page.units.push(unit);
        } else {
            page.available_models = row.try_get("models").map_err(db_error)?;
            page.untracked_units_excluded = count(&row, "excluded")?;
            page.truncated = row.try_get("truncated").map_err(db_error)?;
        }
    }
    Ok(page)
}
