use crate::convert::{format_ts, parse_ts};
use crate::store::{decode_issue_lifecycle_row, decode_stored_event};
use fabrica_core::delivery_cost::{
    CostVisit, DeliveryCostQuery, DeliveryCostSnapshot, DeliveryEvidence, MAX_COST_ROWS,
};
use fabrica_core::requirement_cost::{
    RequirementCostQuery, RequirementCostSnapshot, RequirementRead,
};
use fabrica_core::telemetry_api::{MAX_TOPOLOGY_UNITS, TelemetryStoreError};
use rusqlite::{Connection, params};

fn db_error(err: impl std::fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("SQLite delivery costs: {err}"))
}

// Drive each index seek from the bounded key set, even for an all-repository read.
const KEYS: &str = "WITH selected AS MATERIALIZED (
    SELECT k.value ->> 0 AS idx, l.repo, l.issue_trace_id, l.pr_number, l.merged_at
    FROM json_each(?1) k CROSS JOIN issue_lifecycles l
    WHERE l.repo = k.value ->> 1 AND l.issue_number = k.value ->> 2
)";

const CALLS: &str = "
    SELECT k.idx, e.* FROM selected k CROSS JOIN telemetry_events e INDEXED BY idx_delivery_trace_calls
    WHERE e.repo = k.repo AND e.issue_trace_id = k.issue_trace_id AND e.pr_number IS NULL
      AND e.workflow = 'feature_delivery' AND e.event IN ('copilot.invoked', 'copilot.completed')
      AND e.ts <= k.merged_at
    UNION ALL
    SELECT k.idx, e.* FROM selected k CROSS JOIN telemetry_events e INDEXED BY idx_delivery_pr_calls
    WHERE e.repo = k.repo AND e.pr_number = k.pr_number AND e.pr_number IS NOT NULL
      AND e.workflow = 'feature_delivery' AND e.event IN ('copilot.invoked', 'copilot.completed')
      AND e.ts <= k.merged_at LIMIT ?2";

fn delivery(row: &rusqlite::Row<'_>) -> Result<DeliveryEvidence, TelemetryStoreError> {
    Ok(DeliveryEvidence {
        lifecycle: decode_issue_lifecycle_row(row)?,
        ambiguous: row.get("ambiguous").map_err(db_error)?,
        backfilling: row.get("backfilling").map_err(db_error)?,
        visits: Vec::new(),
        events: Vec::new(),
    })
}

pub(crate) fn read(
    conn: &mut Connection,
    query: DeliveryCostQuery,
) -> Result<DeliveryCostSnapshot, TelemetryStoreError> {
    query.validate()?;
    let tx = conn.transaction().map_err(db_error)?;
    let watermark = tx
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM telemetry_events",
            [],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    let mut stmt = tx
        .prepare(
            "SELECT * FROM delivery_cost_candidates WHERE merged_at >= ?1 AND merged_at < ?2
         AND (?3 IS NULL OR repo = ?3) AND (?4 IS NULL OR owner_agent = ?4) LIMIT ?5",
        )
        .map_err(db_error)?;
    let mut rows = stmt
        .query(params![
            format_ts(query.from),
            format_ts(query.to),
            query.repo,
            query.author,
            MAX_TOPOLOGY_UNITS + 1
        ])
        .map_err(db_error)?;
    let mut units = Vec::new();
    while let Some(row) = rows.next().map_err(db_error)? {
        units.push(delivery(row)?);
    }
    if units.len() <= MAX_TOPOLOGY_UNITS && !units.is_empty() {
        let keys = serde_json::to_string(&DeliveryEvidence::keys(&units)).map_err(db_error)?;
        let mut remaining = MAX_COST_ROWS + 1;
        let mut calls = tx.prepare(&format!("{KEYS}{CALLS}")).map_err(db_error)?;
        let mut rows = calls.query(params![keys, remaining]).map_err(db_error)?;
        while let Some(row) = rows.next().map_err(db_error)? {
            let idx = row.get::<_, usize>("idx").map_err(db_error)?;
            units[idx].events.push(decode_stored_event(row)?.record);
            remaining -= 1;
        }
        let mut visits = tx.prepare(&format!("{KEYS}
            SELECT k.idx, v.stage, v.node_id, v.pass_kind, v.started_at, v.ended_at
            FROM selected k CROSS JOIN workflow_stage_executions v
            WHERE v.repo = k.repo AND v.workflow = 'feature_delivery' AND v.unit_key = k.issue_trace_id
            LIMIT ?2")).map_err(db_error)?;
        let mut rows = visits.query(params![keys, remaining]).map_err(db_error)?;
        while let Some(row) = rows.next().map_err(db_error)? {
            let idx = row.get::<_, usize>("idx").map_err(db_error)?;
            let text = |name: &str| row.get::<_, String>(name).map_err(db_error);
            units[idx].visits.push(CostVisit {
                stage: row.get("stage").map_err(db_error)?,
                local_checks: text("node_id")? == "local_checks",
                started_at: parse_ts(&text("started_at")?, "started_at")?,
                ended_at: parse_ts(&text("ended_at")?, "ended_at")?,
                pass: text("pass_kind")?.parse()?,
            });
        }
    }
    Ok(DeliveryCostSnapshot::calculate(query, watermark, units))
}

pub(crate) fn requirements(
    conn: &mut Connection,
    query: &RequirementCostQuery,
) -> Result<RequirementCostSnapshot, TelemetryStoreError> {
    query.validate()?;
    let tx = conn.transaction().map_err(db_error)?;
    let watermark = tx
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM telemetry_events",
            [],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    let scope = &query.scope;
    let mut stmt = tx.prepare(
        "SELECT * FROM telemetry_events WHERE workflow = 'feature_delivery'
         AND event IN ('decomposition.started','decomposition.proposed','decomposition.critique_completed',
                       'decomposition.approved','decomposition.materialized','marker.rejected')
         AND (event <> 'marker.rejected' OR fields_json ->> 'marker_kind' = 'lineage')
         AND ts < ?1 AND (?2 IS NULL OR repo = ?2) LIMIT ?3"
    ).map_err(db_error)?;
    let mut rows = stmt
        .query(params![format_ts(scope.to), scope.repo, MAX_COST_ROWS + 1])
        .map_err(db_error)?;
    let mut records = Vec::new();
    while let Some(row) = rows.next().map_err(db_error)? {
        records.push(decode_stored_event(row)?.record);
    }
    let mut read = RequirementRead::new(query, watermark, records);
    if read.overflow() {
        return Ok(read.finish());
    }
    let earlier = serde_json::to_string(&read.earlier_keys()).map_err(db_error)?;
    let mut stmt = tx.prepare(
        "SELECT * FROM delivery_cost_candidates WHERE merged_at >= ?1 AND merged_at < ?2
         AND (?3 IS NULL OR repo = ?3)
         UNION ALL
         SELECT d.* FROM json_each(?4) k CROSS JOIN delivery_cost_candidates d
         WHERE d.repo = k.value ->> 0 AND d.issue_number = k.value ->> 1 AND d.merged_at < ?1 LIMIT ?5"
    ).map_err(db_error)?;
    let mut rows = stmt
        .query(params![
            format_ts(scope.from),
            format_ts(scope.to),
            scope.repo,
            earlier,
            MAX_TOPOLOGY_UNITS + 1
        ])
        .map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        read.add_delivery(delivery(row)?);
        if read.overflow() {
            return Ok(read.finish());
        }
    }
    read.select();
    let remaining = read.remaining();
    let mut sources = read.sources();
    let keys = sources
        .iter()
        .map(|s| (&s.repo, &s.trace, s.pr, format_ts(s.through)))
        .collect::<Vec<_>>();
    let mut stmt = tx
        .prepare(&format!(
            "WITH selected AS MATERIALIZED (
            SELECT key AS idx, value ->> 0 AS repo, value ->> 1 AS issue_trace_id,
                   value ->> 2 AS pr_number, value ->> 3 AS merged_at FROM json_each(?1)
         ){CALLS}"
        ))
        .map_err(db_error)?;
    let mut rows = stmt
        .query(params![
            serde_json::to_string(&keys).map_err(db_error)?,
            remaining
        ])
        .map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let idx = row.get::<_, usize>("idx").map_err(db_error)?;
        sources[idx].events.push(decode_stored_event(row)?.record);
    }
    Ok(read.finish())
}
