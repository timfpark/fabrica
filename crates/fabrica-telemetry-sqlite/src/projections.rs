use crate::convert::{agent_role_to_str, format_ts, u64_to_i64};
use crate::store::{get_fleet_state_conn, upsert_fleet_state_conn};
use fabrica_core::telemetry::LogRecord;
use fabrica_core::telemetry_api::{
    ExecutionBaselineRecord, IssueParticipantRecord, TelemetryStoreError,
    project_execution_baseline as core_project_execution_baseline, project_fleet_events,
};
use rusqlite::{Transaction, params};
use std::collections::BTreeMap;

/// Projects accepted `runner.heartbeat` and `runner.stopped` events into `agent_fleet_state`
/// inside an active SQLite transaction using `fabrica-core`'s canonical fleet projector.
pub fn project_fleet_batch(
    tx: &Transaction<'_>,
    records: &[&LogRecord],
) -> Result<(), TelemetryStoreError> {
    if records.is_empty() {
        return Ok(());
    }

    let mut by_key: BTreeMap<(&str, &str), Vec<&LogRecord>> = BTreeMap::new();
    for &record in records {
        if record.repo.trim().is_empty() || record.agent.trim().is_empty() {
            continue;
        }
        by_key
            .entry((record.repo.as_str(), record.agent.as_str()))
            .or_default()
            .push(record);
    }

    for ((repo, agent), mut group) in by_key {
        let existing = get_fleet_state_conn(tx, repo, agent)?;
        if let Some(updated) = project_fleet_events(existing.as_ref(), &mut group) {
            upsert_fleet_state_conn(tx, &updated)?;
        }
    }

    Ok(())
}

/// Upserts a single [`IssueParticipantRecord`] within an active transaction.
pub fn upsert_participant_tx(
    tx: &Transaction<'_>,
    participant: &IssueParticipantRecord,
) -> Result<(), TelemetryStoreError> {
    let issue_i64 = u64_to_i64(participant.issue_number, "issue_number")?;
    let first_ts = format_ts(participant.first_seen_at);
    let last_ts = format_ts(participant.last_seen_at);

    tx.execute(
        "INSERT INTO issue_participants (
            repo, issue_number, issue_trace_id, agent, role, first_seen_at, last_seen_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        ON CONFLICT(repo, issue_number, agent, role) DO UPDATE SET
            issue_trace_id = excluded.issue_trace_id,
            first_seen_at = CASE
                WHEN excluded.first_seen_at < issue_participants.first_seen_at
                THEN excluded.first_seen_at
                ELSE issue_participants.first_seen_at
            END,
            last_seen_at = CASE
                WHEN excluded.last_seen_at > issue_participants.last_seen_at
                THEN excluded.last_seen_at
                ELSE issue_participants.last_seen_at
            END",
        params![
            participant.repo,
            issue_i64,
            participant.issue_trace_id,
            participant.agent,
            agent_role_to_str(participant.role),
            first_ts,
            last_ts,
        ],
    )
    .map_err(|err| {
        TelemetryStoreError::Query(format!("failed upserting issue_participants: {err}"))
    })?;

    Ok(())
}

/// Inserts a single [`ExecutionBaselineRecord`] within an active transaction, returning
/// `1` if newly inserted or `0` if an entry with the same `event_id` already exists.
pub fn insert_baseline_tx(
    tx: &Transaction<'_>,
    agent: &str,
    baseline: &ExecutionBaselineRecord,
) -> Result<usize, TelemetryStoreError> {
    let duration_i64 = u64_to_i64(baseline.duration_ms, "duration_ms")?;

    tx.execute(
        "INSERT INTO execution_baselines (
            event_id, repo, agent, source, category, command_fingerprint, check_name,
            cache_state, host_profile_hash, runner_label, branch_context,
            base_sha, head_sha, merge_commit_sha, duration_ms, exit_code, conclusion, ts
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7,
            ?8, ?9, ?10, ?11,
            ?12, ?13, ?14, ?15, ?16, ?17, ?18
        )
        ON CONFLICT(event_id) DO NOTHING",
        params![
            baseline.event_id,
            baseline.repo,
            agent,
            baseline.source,
            baseline.category,
            baseline.command_fingerprint,
            baseline.check_name,
            baseline.cache_state,
            baseline.host_profile_hash,
            baseline.runner_label,
            baseline.branch_context,
            baseline.base_sha,
            baseline.head_sha,
            baseline.merge_commit_sha,
            duration_i64,
            baseline.exit_code,
            baseline.conclusion,
            format_ts(baseline.ts),
        ],
    )
    .map_err(|err| {
        TelemetryStoreError::Query(format!("failed inserting execution_baselines row: {err}"))
    })
}

/// Projects `command.completed`, `ci.check.completed`, and `ci.run.completed` into
/// `execution_baselines` via `fabrica-core`'s canonical projector.
pub fn project_execution_baseline(
    tx: &Transaction<'_>,
    record: &LogRecord,
) -> Result<(), TelemetryStoreError> {
    if let Some(baseline) = core_project_execution_baseline(record) {
        insert_baseline_tx(tx, &record.agent, &baseline)?;
    }

    Ok(())
}
