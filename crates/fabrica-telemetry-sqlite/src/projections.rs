use crate::convert::{agent_role_to_str, format_ts, opt_u64_to_i64, u64_to_i64};
use fabrica_core::telemetry::{
    HostProfile, LogRecord, RunnerHeartbeatFields, RunnerState, event_fields, events, sha256_hex,
};
use fabrica_core::telemetry_api::{IssueParticipantRecord, TelemetryStoreError};
use rusqlite::{Transaction, params};
use serde_json::Value;

/// Computes a deterministic 16-hex hash for a [`HostProfile`].
pub fn compute_host_profile_hash(profile: &HostProfile) -> String {
    let canonical = format!(
        "{}:{}:{}:{}",
        profile.os, profile.arch, profile.cpu_count, profile.containerized
    );
    let digest = sha256_hex(canonical.as_bytes());
    digest[..16].to_string()
}

/// Projects `runner.heartbeat` and `runner.stopped` events into `agent_fleet_state`.
pub fn project_fleet_state(
    tx: &Transaction<'_>,
    record: &LogRecord,
) -> Result<(), TelemetryStoreError> {
    if record.repo.trim().is_empty() || record.agent.trim().is_empty() {
        return Ok(());
    }

    let ts_str = format_ts(record.ts);

    match record.event.as_str() {
        events::RUNNER_HEARTBEAT => {
            let fields_val = Value::Object(record.fields.clone());
            let Ok(hb) = serde_json::from_value::<RunnerHeartbeatFields>(fields_val) else {
                return Ok(());
            };
            let host_profile_json = serde_json::to_string(&hb.host_profile).map_err(|err| {
                TelemetryStoreError::Query(format!("failed serializing host_profile: {err}"))
            })?;
            let stage_str = record.stage.as_ref().map(|s| s.as_str().to_string());
            let stage_started_at = hb.stage_started_at.map(format_ts);
            let issue_number = opt_u64_to_i64(record.issue_number, "issue_number")?;
            let pr_number = opt_u64_to_i64(record.pr_number, "pr_number")?;
            let polling_secs = u64_to_i64(hb.polling_interval_seconds, "polling_interval_seconds")?;
            let heartbeat_secs =
                u64_to_i64(hb.heartbeat_interval_seconds, "heartbeat_interval_seconds")?;

            tx.execute(
                "INSERT INTO agent_fleet_state (
                    repo, agent, run_id, runner_version, host_profile_json, reported_state,
                    workflow, stage, stage_started_at, issue_number, issue_trace_id, pr_number, model,
                    active_issue_count, polling_interval_seconds, heartbeat_interval_seconds,
                    last_error, last_seen_at, stopped_at
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6,
                    ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                    ?14, ?15, ?16,
                    ?17, ?18, NULL
                )
                ON CONFLICT(repo, agent) DO UPDATE SET
                    run_id = excluded.run_id,
                    runner_version = excluded.runner_version,
                    host_profile_json = excluded.host_profile_json,
                    reported_state = excluded.reported_state,
                    workflow = excluded.workflow,
                    stage = excluded.stage,
                    stage_started_at = excluded.stage_started_at,
                    issue_number = excluded.issue_number,
                    issue_trace_id = excluded.issue_trace_id,
                    pr_number = excluded.pr_number,
                    model = excluded.model,
                    active_issue_count = excluded.active_issue_count,
                    polling_interval_seconds = excluded.polling_interval_seconds,
                    heartbeat_interval_seconds = excluded.heartbeat_interval_seconds,
                    last_error = excluded.last_error,
                    last_seen_at = excluded.last_seen_at,
                    stopped_at = NULL
                WHERE excluded.last_seen_at >= agent_fleet_state.last_seen_at",
                params![
                    record.repo,
                    record.agent,
                    record.run_id,
                    hb.runner_version,
                    host_profile_json,
                    hb.state.as_str(),
                    record.workflow.as_str(),
                    stage_str,
                    stage_started_at,
                    issue_number,
                    record.issue_trace_id,
                    pr_number,
                    hb.model,
                    i64::from(hb.active_issue_count),
                    polling_secs,
                    heartbeat_secs,
                    hb.last_error,
                    ts_str,
                ],
            )
            .map_err(|err| {
                TelemetryStoreError::Query(format!("failed upserting agent_fleet_state: {err}"))
            })?;
        }
        events::RUNNER_STOPPED => {
            let updated = tx
                .execute(
                    "UPDATE agent_fleet_state
                     SET stopped_at = ?1,
                         last_seen_at = CASE
                             WHEN ?1 > last_seen_at THEN ?1
                             ELSE last_seen_at
                         END,
                         reported_state = ?2,
                         workflow = ?3,
                         stage = NULL,
                         stage_started_at = NULL,
                         active_issue_count = 0
                     WHERE repo = ?4 AND agent = ?5
                       AND (run_id = ?6 OR ?1 >= last_seen_at)",
                    params![
                        ts_str,
                        RunnerState::Idle.as_str(),
                        record.workflow.as_str(),
                        record.repo,
                        record.agent,
                        record.run_id,
                    ],
                )
                .map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed updating agent_fleet_state on runner.stopped: {err}"
                    ))
                })?;

            if updated == 0 {
                let default_host = HostProfile {
                    os: "unknown".to_string(),
                    arch: "unknown".to_string(),
                    cpu_count: 0,
                    containerized: false,
                };
                let host_profile_json = serde_json::to_string(&default_host).map_err(|err| {
                    TelemetryStoreError::Query(format!("failed serializing host_profile: {err}"))
                })?;
                tx.execute(
                    "INSERT INTO agent_fleet_state (
                        repo, agent, run_id, runner_version, host_profile_json, reported_state,
                        workflow, stage, stage_started_at, issue_number, issue_trace_id, pr_number, model,
                        active_issue_count, polling_interval_seconds, heartbeat_interval_seconds,
                        last_error, last_seen_at, stopped_at
                    ) VALUES (
                        ?1, ?2, ?3, '', ?4, ?5,
                        ?6, NULL, NULL, NULL, NULL, NULL, NULL,
                        0, 0, 0,
                        NULL, ?7, ?7
                    )
                    ON CONFLICT(repo, agent) DO NOTHING",
                    params![
                        record.repo,
                        record.agent,
                        record.run_id,
                        host_profile_json,
                        RunnerState::Idle.as_str(),
                        record.workflow.as_str(),
                        ts_str,
                    ],
                )
                .map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed inserting stopped agent_fleet_state row: {err}"
                    ))
                })?;
            }
        }
        _ => {}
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

/// Projects `command.completed`, `ci.check.completed`, and `ci.run.completed` into `execution_baselines`.
pub fn project_execution_baseline(
    tx: &Transaction<'_>,
    record: &LogRecord,
) -> Result<(), TelemetryStoreError> {
    let field_str = |key: &str| -> Option<String> {
        record
            .fields
            .get(key)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };

    let (
        source,
        category,
        command_fingerprint,
        check_name,
        cache_state,
        host_profile_hash,
        runner_label,
        branch_context,
        duration_ms,
        exit_code,
        conclusion,
    ) = match record.event.as_str() {
        events::COMMAND_COMPLETED => {
            let Some(duration_ms) = record
                .fields
                .get(event_fields::DURATION_MS)
                .and_then(Value::as_u64)
            else {
                return Ok(());
            };
            let source = field_str(event_fields::SOURCE).unwrap_or_else(|| "command".to_string());
            let category = field_str("category");
            let command_fingerprint = field_str("command_fingerprint");
            let cache_state = field_str("cache_state");
            let host_profile_hash = field_str("host_profile_hash").or_else(|| {
                record
                    .fields
                    .get("host_profile")
                    .and_then(|v| serde_json::from_value::<HostProfile>(v.clone()).ok())
                    .map(|hp| compute_host_profile_hash(&hp))
            });
            let branch_context = field_str("branch_context").or_else(|| {
                if record.merge_commit_sha.is_some() {
                    Some("main".to_string())
                } else if record.pr_number.is_some() {
                    Some("pr".to_string())
                } else {
                    None
                }
            });
            let exit_code = record
                .fields
                .get("exit_code")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok());
            let conclusion = field_str("conclusion").or_else(|| {
                record
                    .fields
                    .get("passed")
                    .and_then(Value::as_bool)
                    .map(|p| if p { "passed" } else { "failed" }.to_string())
            });
            (
                source,
                category,
                command_fingerprint,
                None,
                cache_state,
                host_profile_hash,
                None,
                branch_context,
                duration_ms,
                exit_code,
                conclusion,
            )
        }
        events::CI_CHECK_COMPLETED => {
            let Some(duration_ms) = record
                .fields
                .get(event_fields::DURATION_MS)
                .and_then(Value::as_u64)
            else {
                return Ok(());
            };
            let source = field_str(event_fields::SOURCE).unwrap_or_else(|| "ci_check".to_string());
            let check_name = field_str("check_name");
            let runner_label = field_str("runner_label");
            let branch_context = field_str("branch_context");
            let conclusion = field_str("conclusion");
            (
                source,
                None,
                None,
                check_name,
                None,
                None,
                runner_label,
                branch_context,
                duration_ms,
                None,
                conclusion,
            )
        }
        events::CI_RUN_COMPLETED => {
            let Some(duration_ms) = record
                .fields
                .get(event_fields::WAIT_MS)
                .or_else(|| record.fields.get("ci_wait_ms"))
                .or_else(|| record.fields.get(event_fields::DURATION_MS))
                .and_then(Value::as_u64)
            else {
                return Ok(());
            };
            let source = field_str(event_fields::SOURCE).unwrap_or_else(|| "ci_run".to_string());
            let check_name = field_str("check_name")
                .or_else(|| field_str("workflow_name"))
                .or_else(|| Some("ci_run".to_string()));
            let runner_label = field_str("runner_label");
            let branch_context = field_str("branch_context");
            let conclusion = field_str("outcome").or_else(|| field_str("conclusion"));
            (
                source,
                None,
                None,
                check_name,
                None,
                None,
                runner_label,
                branch_context,
                duration_ms,
                None,
                conclusion,
            )
        }
        _ => return Ok(()),
    };

    let duration_i64 = u64_to_i64(duration_ms, "duration_ms")?;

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
            record.event_id,
            record.repo,
            record.agent,
            source,
            category,
            command_fingerprint,
            check_name,
            cache_state,
            host_profile_hash,
            runner_label,
            branch_context,
            record.base_sha,
            record.head_sha,
            record.merge_commit_sha,
            duration_i64,
            exit_code,
            conclusion,
            format_ts(record.ts),
        ],
    )
    .map_err(|err| {
        TelemetryStoreError::Query(format!("failed inserting execution_baselines row: {err}"))
    })?;

    Ok(())
}
