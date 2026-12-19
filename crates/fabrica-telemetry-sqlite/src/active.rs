use crate::convert::{format_ts, parse_ts};
use crate::store::decode_stored_event;
use fabrica_core::active_throughput::{ActiveEvidence, ActiveScope, Completion, Execution};
use fabrica_core::telemetry::LogRecord;
use fabrica_core::telemetry_api::{MAX_TOPOLOGY_UNITS, TelemetryStoreError};
use rusqlite::{Connection, Transaction, params};

fn error(e: impl std::fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("SQLite active throughput: {e}"))
}

pub(crate) fn project(
    tx: &Transaction<'_>,
    seq: i64,
    record: &LogRecord,
) -> Result<(), TelemetryStoreError> {
    if let Some(x) = Execution::project(record) {
        tx.prepare_cached(
            "INSERT INTO delivery_execution (seq, repo, agent, start_ms, end_ms, reviewer)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .map_err(error)?
        .execute(params![
            seq, x.repo, x.agent, x.start_ms, x.end_ms, x.reviewer
        ])
        .map_err(error)?;
    }
    Ok(())
}

pub(crate) fn backfill(tx: &Transaction<'_>) -> Result<(), TelemetryStoreError> {
    let mut q = tx
        .prepare(
            "SELECT * FROM telemetry_events WHERE workflow = 'feature_delivery'
        AND event IN ('stage.completed','copilot.invoked','copilot.completed','command.completed')",
        )
        .map_err(error)?;
    let mut rows = q.query([]).map_err(error)?;
    while let Some(row) = rows.next().map_err(error)? {
        let event = decode_stored_event(row)?;
        project(tx, event.seq, &event.record)?;
    }
    Ok(())
}

pub(crate) fn read(
    conn: &mut Connection,
    scope: &ActiveScope,
) -> Result<ActiveEvidence, TelemetryStoreError> {
    let tx = conn.transaction().map_err(error)?;
    let mut result = ActiveEvidence::default();
    let mut merges = tx
        .prepare(
            "SELECT * FROM delivery_completions
        WHERE (merged_at IS NULL OR (merged_at >= ?1 AND merged_at < ?2))
        AND (?3 IS NULL OR repo = ?3) AND (?4 IS NULL OR author = ?4) LIMIT ?5",
        )
        .map_err(error)?;
    let limit = MAX_TOPOLOGY_UNITS + 1;
    let mut rows = merges
        .query(params![
            format_ts(scope.from),
            format_ts(scope.to),
            scope.repo,
            scope.agent,
            limit
        ])
        .map_err(error)?;
    while let Some(row) = rows.next().map_err(error)? {
        result.merges.push(Completion {
            repo: row.get("repo").map_err(error)?,
            pr_number: row.get("pr_number").map_err(error)?,
            issue_number: row.get("issue_number").map_err(error)?,
            owner: row.get("author").map_err(error)?,
            merged_at: row
                .get::<_, Option<String>>("merged_at")
                .map_err(error)?
                .as_deref()
                .map(|t| parse_ts(t, "merged_at"))
                .transpose()?,
            actor: row.get("actor").map_err(error)?,
            sha: row.get("sha").map_err(error)?,
            runner: row.get("runner").map_err(error)?,
            untracked: row.get("untracked").map_err(error)?,
        });
    }
    let mut activity = tx
        .prepare(
            "SELECT * FROM delivery_activity
        WHERE end_ms >= ?1 AND COALESCE(start_ms, end_ms) < ?2
        AND (?3 IS NULL OR repo = ?3) AND (?4 IS NULL OR agent = ?4) LIMIT ?5",
        )
        .map_err(error)?;
    let mut rows = activity
        .query(params![
            scope.from.timestamp_millis(),
            scope.to.timestamp_millis(),
            scope.repo,
            scope.agent,
            limit - result.merges.len()
        ])
        .map_err(error)?;
    while let Some(row) = rows.next().map_err(error)? {
        let terminal = row
            .get::<_, Option<String>>("terminal")
            .map_err(error)?
            .as_deref()
            .map(|t| parse_ts(t, "terminal"))
            .transpose()?;
        result.activity.push(
            Execution {
                repo: row.get("repo").map_err(error)?,
                agent: row.get("agent").map_err(error)?,
                issue_number: row.get("issue_number").map_err(error)?,
                pr_number: row.get("pr_number").map_err(error)?,
                reviewer: row.get("reviewer").map_err(error)?,
                start_ms: row.get("start_ms").map_err(error)?,
                end_ms: row.get("end_ms").map_err(error)?,
            }
            .before_merge(terminal),
        );
    }
    Ok(result)
}
