use crate::query::{row_to_issue_lifecycle, row_to_stored_event};
use fabrica_core::delivery_cost::{
    CostVisit, DeliveryCostQuery, DeliveryCostSnapshot, DeliveryEvidence, MAX_COST_ROWS,
};
use fabrica_core::telemetry_api::{MAX_TOPOLOGY_UNITS, TelemetryStoreError};
use sqlx_core::{query::query, row::Row, types::Json};
use sqlx_postgres::PgPool;

fn db_error(err: impl std::fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("PostgreSQL delivery costs: {err}"))
}

const KEYS: &str = "WITH selected AS MATERIALIZED (
    SELECT (k.value ->> 0)::int AS idx, l.repo, l.issue_trace_id, l.pr_number, l.merged_at
    FROM jsonb_array_elements($1::jsonb) k JOIN issue_lifecycles l
    ON l.repo = k.value ->> 1 AND l.issue_number = (k.value ->> 2)::bigint
)";

pub(crate) async fn read(
    pool: &PgPool,
    scope: &DeliveryCostQuery,
) -> Result<DeliveryCostSnapshot, TelemetryStoreError> {
    scope.validate()?;
    let mut tx = pool.begin().await.map_err(db_error)?;
    query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    let watermark = query("SELECT COALESCE(MAX(seq), 0) FROM telemetry_events")
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?
        .try_get(0)
        .map_err(db_error)?;
    let rows = query(
        "SELECT * FROM delivery_cost_candidates WHERE merged_at >= $1 AND merged_at < $2
         AND ($3::text IS NULL OR repo = $3) AND ($4::text IS NULL OR owner_agent = $4) LIMIT $5",
    )
    .bind(scope.from)
    .bind(scope.to)
    .bind(&scope.repo)
    .bind(&scope.author)
    .bind(i64::try_from(MAX_TOPOLOGY_UNITS + 1).map_err(db_error)?)
    .fetch_all(&mut *tx)
    .await
    .map_err(db_error)?;
    let mut units = Vec::with_capacity(rows.len());
    for row in rows {
        units.push(DeliveryEvidence {
            lifecycle: row_to_issue_lifecycle(&row)?,
            ambiguous: row.try_get("ambiguous").map_err(db_error)?,
            backfilling: row.try_get("backfilling").map_err(db_error)?,
            visits: Vec::new(),
            events: Vec::new(),
        });
    }
    if units.len() <= MAX_TOPOLOGY_UNITS && !units.is_empty() {
        let keys = Json(serde_json::to_value(DeliveryEvidence::keys(&units)).map_err(db_error)?);
        let limit = i64::try_from(MAX_COST_ROWS + 1).map_err(db_error)?;
        let rows = query(&format!("{KEYS}
            SELECT k.idx, calls.* FROM selected k CROSS JOIN LATERAL (
                SELECT e.* FROM telemetry_events e
                WHERE e.repo = k.repo AND e.issue_trace_id = k.issue_trace_id AND e.pr_number IS NULL
                  AND e.workflow = 'feature_delivery' AND e.event IN ('copilot.invoked', 'copilot.completed')
                  AND e.ts <= k.merged_at
                UNION ALL
                SELECT e.* FROM telemetry_events e
                WHERE e.repo = k.repo AND e.pr_number = k.pr_number AND e.pr_number IS NOT NULL
                  AND e.workflow = 'feature_delivery' AND e.event IN ('copilot.invoked', 'copilot.completed')
                  AND e.ts <= k.merged_at LIMIT $2
            ) calls LIMIT $2"))
            .bind(&keys).bind(limit).fetch_all(&mut *tx).await.map_err(db_error)?;
        let remaining = limit - i64::try_from(rows.len()).map_err(db_error)?;
        for row in rows {
            let idx = row.try_get::<i32, _>("idx").map_err(db_error)?;
            units[usize::try_from(idx).map_err(db_error)?]
                .events
                .push(row_to_stored_event(&row)?.record);
        }
        let rows = query(&format!("{KEYS}
            SELECT k.idx, v.* FROM selected k CROSS JOIN LATERAL (
                SELECT stage, node_id, pass_kind, started_at, ended_at FROM workflow_stage_executions
                WHERE repo = k.repo AND workflow = 'feature_delivery' AND unit_key = k.issue_trace_id
                LIMIT $2
            ) v LIMIT $2"))
            .bind(&keys).bind(remaining).fetch_all(&mut *tx).await.map_err(db_error)?;
        for row in rows {
            let idx = row.try_get::<i32, _>("idx").map_err(db_error)?;
            units[usize::try_from(idx).map_err(db_error)?]
                .visits
                .push(CostVisit {
                    stage: row.try_get("stage").map_err(db_error)?,
                    local_checks: row.try_get::<&str, _>("node_id").map_err(db_error)?
                        == "local_checks",
                    started_at: row.try_get("started_at").map_err(db_error)?,
                    ended_at: row.try_get("ended_at").map_err(db_error)?,
                    pass: row
                        .try_get::<&str, _>("pass_kind")
                        .map_err(db_error)?
                        .parse()?,
                });
        }
    }
    tx.commit().await.map_err(db_error)?;
    Ok(DeliveryCostSnapshot::calculate(
        scope.clone(),
        watermark,
        units,
    ))
}
