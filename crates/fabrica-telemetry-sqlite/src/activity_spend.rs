use crate::convert::{format_ts, parse_ts};
use crate::store::{decode_github_timeline_row, decode_issue_lifecycle_row, decode_stored_event};
use fabrica_core::activity_spend::{ActivitySpendQuery, ActivitySpendSnapshot, SpendEvidence};
use fabrica_core::delivery_cost::MAX_COST_ROWS;
use fabrica_core::telemetry_api::TelemetryStoreError;
use rusqlite::{Connection, params};

fn error(e: impl std::fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("SQLite activity spend: {e}"))
}

pub(crate) fn read(
    conn: &mut Connection,
    query: ActivitySpendQuery,
) -> Result<ActivitySpendSnapshot, TelemetryStoreError> {
    query.validate()?;
    let tx = conn.transaction().map_err(error)?;
    let watermark = tx
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM telemetry_events",
            [],
            |row| row.get(0),
        )
        .map_err(error)?;
    let mut stmt = tx
        .prepare(
            "SELECT * FROM telemetry_events WHERE event = 'copilot.completed'
         AND workflow = 'feature_delivery' AND ts >= ?1 AND ts < ?2
         AND (?3 IS NULL OR repo = ?3) AND (?4 IS NULL OR agent = ?4) LIMIT ?5",
        )
        .map_err(error)?;
    let mut rows = stmt
        .query(params![
            format_ts(query.from),
            format_ts(query.to),
            query.repo,
            query.agent,
            MAX_COST_ROWS + 1
        ])
        .map_err(error)?;
    let mut calls = Vec::new();
    while let Some(row) = rows.next().map_err(error)? {
        calls.push(decode_stored_event(row)?.record);
    }
    let mut evidence = SpendEvidence::new(calls);
    if evidence.remaining() == 0 {
        return Ok(evidence.finish(query, watermark));
    }
    let keys = serde_json::to_string(&evidence.lifecycle_keys()).map_err(error)?;
    // Separate seeks keep all three candidate indexes usable without a broad OR join.
    for (index, column) in [(1, "issue_number"), (2, "issue_trace_id"), (3, "pr_number")] {
        let mut stmt = tx.prepare(&format!(
            "SELECT l.*, EXISTS (
                SELECT 1 FROM telemetry_events e WHERE e.repo = l.repo AND e.issue_number = l.issue_number
                AND e.event = 'decomposition.materialized' AND e.workflow = 'feature_delivery'
                AND e.fields_json ->> 'parent_disposition' = 'replace_with_children'
             ) AS replaced
             FROM json_each(?1) k CROSS JOIN issue_lifecycles l
             WHERE l.workflow = 'feature_delivery' AND l.repo = k.value ->> 0
             AND l.{column} = k.value ->> {index} LIMIT ?2"
        )).map_err(error)?;
        let mut rows = stmt
            .query(params![keys, evidence.lifecycle_limit()])
            .map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            evidence.add_lifecycle(
                decode_issue_lifecycle_row(row)?,
                row.get("replaced").map_err(error)?,
            );
        }
    }
    let threads = serde_json::to_string(&evidence.threads()).map_err(error)?;
    let mut stmt = tx
        .prepare(
            "SELECT k.value ->> 0, k.value ->> 2, COALESCE(m.ci_at, s.merged_at)
         FROM json_each(?1) k
         LEFT JOIN merge_ci m ON m.repo = k.value ->> 0 AND m.pr_number = k.value ->> 2
         LEFT JOIN delivery_snapshots s ON s.repo = k.value ->> 0 AND s.pr_number = k.value ->> 2
         WHERE k.value ->> 1 = 'pr' AND COALESCE(m.ci_at, s.merged_at) IS NOT NULL LIMIT ?2",
        )
        .map_err(error)?;
    let mut rows = stmt
        .query(params![threads, evidence.remaining()])
        .map_err(error)?;
    while let Some(row) = rows.next().map_err(error)? {
        evidence.add_merge(
            row.get(0).map_err(error)?,
            row.get(1).map_err(error)?,
            parse_ts(&row.get::<_, String>(2).map_err(error)?, "merged_at")?,
        );
    }
    let mut stmt = tx.prepare(
        "SELECT g.* FROM json_each(?1) k CROSS JOIN github_timeline_events g
         WHERE g.repo = k.value ->> 0 AND g.entity_type = k.value ->> 1 AND g.entity_number = k.value ->> 2
         AND g.event_type IN ('closed', 'reopened', 'merged') LIMIT ?2"
    ).map_err(error)?;
    let mut rows = stmt
        .query(params![threads, evidence.remaining()])
        .map_err(error)?;
    while let Some(row) = rows.next().map_err(error)? {
        evidence.add_transition(&decode_github_timeline_row(row)?);
    }
    Ok(evidence.finish(query, watermark))
}
