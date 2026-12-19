use crate::query::{row_to_issue_lifecycle, row_to_stored_event};
use fabrica_core::delivery_cost::{
    CostVisit, DeliveryCostQuery, DeliveryCostSnapshot, DeliveryEvidence, MAX_COST_ROWS,
};
use fabrica_core::requirement_cost::{
    RequirementCostQuery, RequirementCostSnapshot, RequirementRead,
};
use fabrica_core::telemetry_api::{MAX_TOPOLOGY_UNITS, TelemetryStoreError};
use sqlx_core::{query::query, row::Row, types::Json};
use sqlx_postgres::{PgPool, PgRow};

fn db_error(err: impl std::fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("PostgreSQL delivery costs: {err}"))
}

const KEYS: &str = "WITH selected AS MATERIALIZED (
    SELECT (k.value ->> 0)::int AS idx, l.repo, l.issue_trace_id, l.pr_number, l.merged_at
    FROM jsonb_array_elements($1::jsonb) k JOIN issue_lifecycles l
    ON l.repo = k.value ->> 1 AND l.issue_number = (k.value ->> 2)::bigint
)";

const CALLS: &str = "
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
    ) calls LIMIT $2";

fn delivery(row: &PgRow) -> Result<DeliveryEvidence, TelemetryStoreError> {
    Ok(DeliveryEvidence {
        lifecycle: row_to_issue_lifecycle(row)?,
        ambiguous: row.try_get("ambiguous").map_err(db_error)?,
        backfilling: row.try_get("backfilling").map_err(db_error)?,
        visits: Vec::new(),
        events: Vec::new(),
    })
}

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
        units.push(delivery(&row)?);
    }
    if units.len() <= MAX_TOPOLOGY_UNITS && !units.is_empty() {
        let keys = Json(serde_json::to_value(DeliveryEvidence::keys(&units)).map_err(db_error)?);
        let limit = i64::try_from(MAX_COST_ROWS + 1).map_err(db_error)?;
        let rows = query(&format!("{KEYS}{CALLS}"))
            .bind(&keys)
            .bind(limit)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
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

pub(crate) async fn requirements(
    pool: &PgPool,
    request: &RequirementCostQuery,
) -> Result<RequirementCostSnapshot, TelemetryStoreError> {
    request.validate()?;
    let scope = &request.scope;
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
        "SELECT * FROM telemetry_events WHERE workflow = 'feature_delivery'
         AND event IN ('decomposition.started','decomposition.proposed','decomposition.critique_completed',
                       'decomposition.approved','decomposition.materialized','marker.rejected')
         AND (event <> 'marker.rejected' OR fields_json ->> 'marker_kind' = 'lineage')
         AND ts < $1 AND ($2::text IS NULL OR repo = $2) LIMIT $3"
    ).bind(scope.to).bind(&scope.repo).bind(i64::try_from(MAX_COST_ROWS + 1).map_err(db_error)?)
        .fetch_all(&mut *tx).await.map_err(db_error)?;
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        records.push(row_to_stored_event(&row)?.record);
    }
    let mut read = RequirementRead::new(request, watermark, records);
    if read.overflow() {
        return Ok(read.finish());
    }
    let rows = query(
        "SELECT * FROM delivery_cost_candidates WHERE merged_at >= $1 AND merged_at < $2
         AND ($3::text IS NULL OR repo = $3)
         UNION ALL
         SELECT d.* FROM jsonb_array_elements($4::jsonb) k JOIN delivery_cost_candidates d
         ON d.repo = k.value ->> 0 AND d.issue_number = (k.value ->> 1)::bigint
         WHERE d.merged_at < $1 LIMIT $5",
    )
    .bind(scope.from)
    .bind(scope.to)
    .bind(&scope.repo)
    .bind(Json(
        serde_json::to_value(read.earlier_keys()).map_err(db_error)?,
    ))
    .bind(i64::try_from(MAX_TOPOLOGY_UNITS + 1).map_err(db_error)?)
    .fetch_all(&mut *tx)
    .await
    .map_err(db_error)?;
    for row in rows {
        read.add_delivery(delivery(&row)?);
        if read.overflow() {
            return Ok(read.finish());
        }
    }
    read.select();
    let limit = i64::try_from(read.remaining()).map_err(db_error)?;
    let mut sources = read.sources();
    let keys = sources
        .iter()
        .enumerate()
        .map(|(i, s)| (i, &s.repo, &s.trace, s.pr, s.through))
        .collect::<Vec<_>>();
    let rows = query(&format!(
        "WITH selected AS MATERIALIZED (
            SELECT (value ->> 0)::int AS idx, value ->> 1 AS repo, value ->> 2 AS issue_trace_id,
                   (value ->> 3)::bigint AS pr_number, (value ->> 4)::timestamptz AS merged_at
            FROM jsonb_array_elements($1::jsonb)
         ){CALLS}"
    ))
    .bind(Json(serde_json::to_value(keys).map_err(db_error)?))
    .bind(limit)
    .fetch_all(&mut *tx)
    .await
    .map_err(db_error)?;
    for row in rows {
        let idx = row.try_get::<i32, _>("idx").map_err(db_error)?;
        sources[usize::try_from(idx).map_err(db_error)?]
            .events
            .push(row_to_stored_event(&row)?.record);
    }
    tx.commit().await.map_err(db_error)?;
    Ok(read.finish())
}
