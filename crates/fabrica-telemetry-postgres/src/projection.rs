use chrono::{DateTime, Utc};
use fabrica_core::telemetry::{
    HostProfile, LogRecord, RunnerHeartbeatFields, RunnerState, WorkflowId, compute_issue_trace_id,
    event_fields, events, sha256_hex,
};
use fabrica_core::telemetry_api::{
    AgentFleetStateRecord, ExecutionBaselineRecord, IssueParticipantRecord,
    derive_issue_participant,
};
use serde_json::Value;

/// Materialized projection derived from an accepted `LogRecord` during `ingest_events`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetProjection {
    Heartbeat(Box<AgentFleetStateRecord>),
    Stopped {
        repo: String,
        agent: String,
        run_id: String,
        workflow: WorkflowId,
        stopped_at: DateTime<Utc>,
    },
}

/// Extracts a live `agent_fleet_state` projection from `runner.heartbeat` or `runner.stopped`.
pub fn extract_fleet_projection(record: &LogRecord) -> Option<FleetProjection> {
    if record.repo.trim().is_empty() || record.agent.trim().is_empty() {
        return None;
    }

    match record.event.as_str() {
        events::RUNNER_HEARTBEAT => {
            let fields_val = Value::Object(record.fields.clone());
            let parsed: RunnerHeartbeatFields = serde_json::from_value(fields_val).ok()?;
            let issue_trace_id = record.issue_trace_id.clone().or_else(|| {
                record
                    .issue_number
                    .map(|n| compute_issue_trace_id(&record.repo, n))
            });
            Some(FleetProjection::Heartbeat(Box::new(
                AgentFleetStateRecord {
                    repo: record.repo.clone(),
                    agent: record.agent.clone(),
                    run_id: record.run_id.clone(),
                    runner_version: parsed.runner_version,
                    host_profile: parsed.host_profile,
                    reported_state: parsed.state,
                    workflow: record.workflow.clone(),
                    stage: record.stage.clone(),
                    stage_started_at: parsed.stage_started_at,
                    issue_number: record.issue_number,
                    issue_trace_id,
                    pr_number: record.pr_number,
                    model: parsed.model,
                    active_issue_count: parsed.active_issue_count,
                    polling_interval_seconds: parsed.polling_interval_seconds,
                    heartbeat_interval_seconds: parsed.heartbeat_interval_seconds,
                    last_error: parsed.last_error,
                    last_seen_at: record.ts,
                    stopped_at: None,
                },
            )))
        }
        events::RUNNER_STOPPED => Some(FleetProjection::Stopped {
            repo: record.repo.clone(),
            agent: record.agent.clone(),
            run_id: record.run_id.clone(),
            workflow: record.workflow.clone(),
            stopped_at: record.ts,
        }),
        _ => None,
    }
}

/// Extracts an `issue_participants` projection via `fabrica-core`'s canonical classifier.
pub fn extract_issue_participant(record: &LogRecord) -> Option<IssueParticipantRecord> {
    derive_issue_participant(record)
}

/// Computes a stable short hash for a `HostProfile` when an event omits `host_profile_hash`.
pub fn hash_host_profile(profile: &HostProfile) -> String {
    let canonical = format!(
        "{}:{}:{}:{}",
        profile.os, profile.arch, profile.cpu_count, profile.containerized
    );
    let hex = sha256_hex(canonical.as_bytes());
    format!("host:{}", &hex[..16])
}

/// Extracts an `execution_baselines` row from `command.completed`, `ci.check.completed`,
/// or `ci.run.completed`.
pub fn extract_execution_baseline(record: &LogRecord) -> Option<ExecutionBaselineRecord> {
    if record.repo.trim().is_empty() {
        return None;
    }

    let str_field = |key: &str| -> Option<String> {
        record
            .fields
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };

    let inferred_branch_context = || -> Option<String> {
        str_field("branch_context").or_else(|| {
            if record.merge_commit_sha.is_some() {
                Some("main".to_string())
            } else if record.pr_number.is_some() {
                Some("pr".to_string())
            } else {
                None
            }
        })
    };

    match record.event.as_str() {
        events::COMMAND_COMPLETED => {
            let duration_ms = record
                .fields
                .get(event_fields::DURATION_MS)
                .and_then(Value::as_u64)?;
            let source = str_field(event_fields::SOURCE).unwrap_or_else(|| "command".to_string());
            let host_profile_hash = str_field("host_profile_hash").or_else(|| {
                record
                    .fields
                    .get("host_profile")
                    .and_then(|v| serde_json::from_value::<HostProfile>(v.clone()).ok())
                    .map(|hp| hash_host_profile(&hp))
            });
            let exit_code = record
                .fields
                .get("exit_code")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok());

            Some(ExecutionBaselineRecord {
                event_id: record.event_id.clone(),
                repo: record.repo.clone(),
                source,
                category: str_field("category"),
                command_fingerprint: str_field("command_fingerprint"),
                check_name: None,
                cache_state: str_field("cache_state"),
                host_profile_hash,
                runner_label: None,
                branch_context: inferred_branch_context(),
                base_sha: record.base_sha.clone(),
                head_sha: record.head_sha.clone(),
                merge_commit_sha: record.merge_commit_sha.clone(),
                duration_ms,
                exit_code,
                conclusion: None,
                ts: record.ts,
            })
        }
        events::CI_CHECK_COMPLETED => {
            let duration_ms = record
                .fields
                .get(event_fields::DURATION_MS)
                .and_then(Value::as_u64)?;
            Some(ExecutionBaselineRecord {
                event_id: record.event_id.clone(),
                repo: record.repo.clone(),
                source: "ci_check".to_string(),
                category: None,
                command_fingerprint: None,
                check_name: str_field("check_name"),
                cache_state: None,
                host_profile_hash: None,
                runner_label: str_field("runner_label"),
                branch_context: inferred_branch_context(),
                base_sha: record.base_sha.clone(),
                head_sha: record.head_sha.clone(),
                merge_commit_sha: record.merge_commit_sha.clone(),
                duration_ms,
                exit_code: None,
                conclusion: str_field("conclusion"),
                ts: record.ts,
            })
        }
        events::CI_RUN_COMPLETED => {
            let duration_ms = record
                .fields
                .get(event_fields::WAIT_MS)
                .or_else(|| record.fields.get("ci_wait_ms"))
                .or_else(|| record.fields.get(event_fields::DURATION_MS))
                .and_then(Value::as_u64)?;
            Some(ExecutionBaselineRecord {
                event_id: record.event_id.clone(),
                repo: record.repo.clone(),
                source: "ci_run".to_string(),
                category: None,
                command_fingerprint: None,
                check_name: str_field("check_name")
                    .or_else(|| str_field("workflow_name"))
                    .or_else(|| Some("ci_run".to_string())),
                cache_state: None,
                host_profile_hash: None,
                runner_label: str_field("runner_label"),
                branch_context: inferred_branch_context(),
                base_sha: record.base_sha.clone(),
                head_sha: record.head_sha.clone(),
                merge_commit_sha: record.merge_commit_sha.clone(),
                duration_ms,
                exit_code: None,
                conclusion: str_field("conclusion").or_else(|| str_field("outcome")),
                ts: record.ts,
            })
        }
        _ => None,
    }
}

/// Default placeholder `HostProfile` used only when a `runner.stopped` event arrives
/// before any `runner.heartbeat` has been recorded for `(repo, agent)`.
pub fn unknown_host_profile() -> HostProfile {
    HostProfile {
        os: "unknown".to_string(),
        arch: "unknown".to_string(),
        cpu_count: 0,
        containerized: false,
    }
}

/// Returns the canonical database representation of [`RunnerState`].
pub const fn runner_state_as_str(state: RunnerState) -> &'static str {
    state.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabrica_core::config::LogLevel;
    use fabrica_core::stage::Stage;
    use fabrica_core::telemetry::{
        CorrelationContext, RunnerStopReason, RunnerStoppedFields, fields_from_serialize,
    };
    use fabrica_core::telemetry_api::AgentIssueRole;
    use serde_json::{Map, json};

    fn dt(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn extracts_heartbeat_and_stopped_fleet_projections() {
        let ts = dt("2026-12-11T12:00:00Z");
        let corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-42".to_string(),
            stage: Some(Stage::Implementation.into()),
            issue_number: Some(49),
            pr_number: Some(101),
            ..Default::default()
        };
        let hb_fields = RunnerHeartbeatFields {
            state: RunnerState::Active,
            runner_version: "0.1.0".to_string(),
            host_profile: HostProfile {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                cpu_count: 8,
                containerized: true,
            },
            stage_started_at: Some(dt("2026-12-11T11:59:00Z")),
            model: Some("gemini-4-neon".to_string()),
            active_issue_count: 1,
            polling_interval_seconds: 60,
            heartbeat_interval_seconds: 30,
            last_error: None,
        };
        let hb_record = LogRecord::new(
            LogLevel::Info,
            events::RUNNER_HEARTBEAT,
            &corr,
            ts,
            fields_from_serialize(&hb_fields),
        );

        let Some(FleetProjection::Heartbeat(state)) = extract_fleet_projection(&hb_record) else {
            panic!("expected Heartbeat projection");
        };
        assert_eq!(state.repo, "octo/demo");
        assert_eq!(state.agent, "octo-agent-alejandro[bot]");
        assert_eq!(state.reported_state, RunnerState::Active);
        assert_eq!(state.workflow, WorkflowId::feature_delivery());
        assert_eq!(state.stage, Some(Stage::Implementation.into()));
        assert_eq!(state.issue_number, Some(49));
        assert_eq!(state.pr_number, Some(101));
        assert_eq!(state.stopped_at, None);

        let stopped_record = LogRecord::new(
            LogLevel::Info,
            events::RUNNER_STOPPED,
            &corr,
            dt("2026-12-11T12:05:00Z"),
            fields_from_serialize(&RunnerStoppedFields {
                reason: RunnerStopReason::Signal,
                exit_code: 0,
                uptime_ms: 300_000,
            }),
        );
        let Some(FleetProjection::Stopped { stopped_at, .. }) =
            extract_fleet_projection(&stopped_record)
        else {
            panic!("expected Stopped projection");
        };
        assert_eq!(stopped_at, dt("2026-12-11T12:05:00Z"));
    }

    #[test]
    fn extracts_command_ci_check_and_ci_run_baselines() {
        let ts = dt("2026-12-11T13:00:00Z");
        let corr = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-99".to_string(),
            stage: Some(Stage::Implementation.into()),
            issue_number: Some(49),
            pr_number: Some(200),
            head_sha: Some("deadbeef".to_string()),
            ..Default::default()
        };

        let mut cmd_fields = Map::new();
        cmd_fields.insert("source".to_string(), json!("runner_gate"));
        cmd_fields.insert("category".to_string(), json!("check"));
        cmd_fields.insert("command_fingerprint".to_string(), json!("cmd:1234"));
        cmd_fields.insert("cache_state".to_string(), json!("warm"));
        cmd_fields.insert(
            "host_profile".to_string(),
            json!(HostProfile {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                cpu_count: 4,
                containerized: true,
            }),
        );
        cmd_fields.insert("exit_code".to_string(), json!(0));
        cmd_fields.insert("duration_ms".to_string(), json!(1250));

        let cmd_ev = LogRecord::new(
            LogLevel::Info,
            events::COMMAND_COMPLETED,
            &corr,
            ts,
            cmd_fields,
        );
        let cmd_baseline = extract_execution_baseline(&cmd_ev).expect("command baseline");
        assert_eq!(cmd_baseline.source, "runner_gate");
        assert_eq!(
            cmd_baseline.command_fingerprint.as_deref(),
            Some("cmd:1234")
        );
        assert_eq!(cmd_baseline.branch_context.as_deref(), Some("pr"));
        assert!(
            cmd_baseline
                .host_profile_hash
                .as_deref()
                .is_some_and(|h| h.starts_with("host:"))
        );
        assert_eq!(cmd_baseline.duration_ms, 1250);
        assert_eq!(cmd_baseline.exit_code, Some(0));

        let mut check_fields = Map::new();
        check_fields.insert("check_name".to_string(), json!("rust-test"));
        check_fields.insert("runner_label".to_string(), json!("ubuntu-latest"));
        check_fields.insert("branch_context".to_string(), json!("main"));
        check_fields.insert("conclusion".to_string(), json!("success"));
        check_fields.insert("duration_ms".to_string(), json!(42_000));
        let check_ev = LogRecord::new(
            LogLevel::Info,
            events::CI_CHECK_COMPLETED,
            &corr,
            ts,
            check_fields,
        );
        let check_baseline = extract_execution_baseline(&check_ev).expect("ci check baseline");
        assert_eq!(check_baseline.source, "ci_check");
        assert_eq!(check_baseline.check_name.as_deref(), Some("rust-test"));
        assert_eq!(check_baseline.conclusion.as_deref(), Some("success"));

        let mut run_fields = Map::new();
        run_fields.insert("outcome".to_string(), json!("passed"));
        run_fields.insert("wait_ms".to_string(), json!(90_000));
        let run_ev = LogRecord::new(
            LogLevel::Info,
            events::CI_RUN_COMPLETED,
            &corr,
            ts,
            run_fields,
        );
        let run_baseline = extract_execution_baseline(&run_ev).expect("ci run baseline");
        assert_eq!(run_baseline.source, "ci_run");
        assert_eq!(run_baseline.duration_ms, 90_000);
        assert_eq!(run_baseline.conclusion.as_deref(), Some("passed"));

        // Participant extraction delegates to fabrica-core
        let participant = extract_issue_participant(&cmd_ev).expect("participant");
        assert_eq!(participant.role, AgentIssueRole::Author);
    }
}
