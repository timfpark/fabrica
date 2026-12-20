//! Shared cross-backend `TelemetryStore` conformance test suite.
//!
//! Exercises every `TelemetryStore` method identically against both
//! `SqliteTelemetryStore` (always executed) and `PostgresTelemetryStore`
//! (automatically enabled when `FABRICA_TEST_POSTGRES_URL` is set, such as in CI).

use chrono::{DateTime, Duration, Utc};
use fabrica_core::TELEMETRY_SCHEMA_VERSION;
use fabrica_core::config::LogLevel;
use fabrica_core::escalations::{EscalationSnapshot, EscalationStatus, FleetEscalationPage};
use fabrica_core::stage::Stage;
use fabrica_core::telemetry::{
    CorrelationContext, DiagnosticTarget, HostProfile, LogRecord, MAX_HEARTBEAT_ERROR_BYTES,
    MetricKind, MetricRecord, RunnerHeartbeatFields, RunnerState, RunnerStopReason,
    RunnerStoppedFields, WorkflowId, compute_issue_trace_id, event_fields, events,
    fields_from_serialize, truncate_error_for_heartbeat,
};
use fabrica_core::telemetry_api::{
    AgentFleetStateRecord, AgentIssueRole, AgentRoleFilter, BaselineSourceFilter, BoxFuture,
    EventWorkItemFilter, ExecutionBaselineRecord, IngestEventsRequest, IssueEscalationFilter,
    IssueLifecycleStatus, IssueLifecycleSummary, IssueLoopSummary, IssueParticipantRecord,
    IssuesListResponse, IssuesQuery, PaginationQuery, RUN_TAKEOVER_GRACE_SECONDS,
    RepoConwipCapacity, SpanPassKind, StoredGitHubTimelineEvent, StoredTelemetryEvent,
    TEST_VALIDITY_SOURCE, TelemetryStore, TelemetryStoreError, TimeRangeQuery, TopologyEdgeKind,
    TopologyLoopKind, TopologyQuery, TopologyStatus, UNKNOWN_RUNNER_VERSION,
    UnitTopologyProjection, WorkflowLoopCycleItem, WorkflowStageExecutionRecord,
    WorkflowTransitionItem, compute_host_profile_hash, project_execution_baselines,
    project_fleet_states, unknown_host_profile,
};
use fabrica_telemetry::{
    BaselineProjectorService, CiBaselineFilter, CommandBaselineFilter, DEFAULT_MAX_RECENT_SAMPLES,
    FleetLivenessService, InMemoryTelemetryStore, IssuesQueryService, KpisQueryService,
    StreamNotification, TelemetryEventHub, TelemetryIngestionService, query_escalations,
};
use fabrica_telemetry_postgres::{
    LATEST_SCHEMA_VERSION as PG_LATEST_SCHEMA_VERSION, PostgresTelemetryStore,
    acquire_ingest_seq_lock,
};
use fabrica_telemetry_sqlite::SqliteTelemetryStore;
use serde_json::{Map, json};
use sqlx_core::executor::Executor;
use sqlx_postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::Arc;
use uuid::Uuid;

#[path = "store_conformance/active_throughput.rs"]
mod active_throughput;
#[path = "store_conformance/activity_spend.rs"]
mod activity_spend;
#[path = "store_conformance/issues_cursor.rs"]
mod issues_cursor;
#[path = "store_conformance/merge_ci.rs"]
mod merge_ci;
#[path = "store_conformance/quality.rs"]
mod quality;
#[path = "store_conformance/requirement_cost.rs"]
mod requirement_cost;
#[path = "store_conformance/webhook_api.rs"]
mod webhook_api;
#[path = "store_conformance/webhooks.rs"]
mod webhooks;

const TEST_POSTGRES_URL_ENV: &str = "FABRICA_TEST_POSTGRES_URL";

fn dt(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .with_timezone(&Utc)
}

fn sample_host_profile() -> HostProfile {
    HostProfile {
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        cpu_count: 8,
        containerized: true,
    }
}

fn make_event(
    event_id: &str,
    event: &str,
    repo: &str,
    agent: &str,
    ts: DateTime<Utc>,
    issue_number: Option<u64>,
    stage: Option<Stage>,
) -> LogRecord {
    let corr = CorrelationContext {
        agent: agent.to_string(),
        repo: repo.to_string(),
        run_id: "run-conformance-1".to_string(),
        stage: stage.map(Into::into),
        issue_number,
        issue_trace_id: issue_number.map(|n| compute_issue_trace_id(repo, n)),
        ..Default::default()
    };
    let mut fields = Map::new();
    fields.insert("synthetic".to_string(), json!(true));
    let mut rec = LogRecord::new(LogLevel::Info, event, &corr, ts, fields);
    rec.event_id = event_id.to_string();
    rec
}

fn make_metric(
    event_id: &str,
    name: &str,
    value: f64,
    repo: &str,
    agent: &str,
    ts: DateTime<Utc>,
) -> MetricRecord {
    let mut labels = BTreeMap::new();
    labels.insert("repo".to_string(), repo.to_string());
    labels.insert("agent".to_string(), agent.to_string());
    MetricRecord {
        telemetry_schema_version: TELEMETRY_SCHEMA_VERSION,
        event_id: event_id.to_string(),
        ts,
        name: name.to_string(),
        kind: MetricKind::Histogram,
        value,
        labels,
    }
}

fn make_fleet_state(
    repo: &str,
    agent: &str,
    run_id: &str,
    reported_state: RunnerState,
    stage: Option<Stage>,
    last_seen_at: DateTime<Utc>,
) -> AgentFleetStateRecord {
    AgentFleetStateRecord {
        repo: repo.to_string(),
        agent: agent.to_string(),
        run_id: run_id.to_string(),
        runner_version: "0.1.0".to_string(),
        revision: None,
        host_profile: sample_host_profile(),
        reported_state,
        workflow: WorkflowId::default(),
        stage: stage.map(Into::into),
        stage_started_at: stage.map(|_| last_seen_at),
        issue_number: Some(10),
        issue_trace_id: Some(compute_issue_trace_id(repo, 10)),
        pr_number: None,
        model: Some("gemini-4-neon".to_string()),
        active_issue_count: u32::from(reported_state == RunnerState::Active),
        polling_interval_seconds: 60,
        heartbeat_interval_seconds: 30,
        max_active_backlog_items: Some(3),
        last_error: None,
        last_seen_at,
        stopped_at: None,
    }
}

fn make_lifecycle(
    repo: &str,
    issue_number: u64,
    status: IssueLifecycleStatus,
    owner_agent: Option<&str>,
    updated_at: DateTime<Utc>,
) -> IssueLifecycleSummary {
    IssueLifecycleSummary {
        repo: repo.to_string(),
        issue_number,
        issue_trace_id: compute_issue_trace_id(repo, issue_number),
        status,
        owner_agent: owner_agent.map(ToString::to_string),
        pr_number: Some(issue_number + 100),
        issue_created_at: Some(updated_at - Duration::hours(2)),
        triage_completed_at: Some(updated_at - Duration::hours(1)),
        first_claimed_at: Some(updated_at - Duration::minutes(45)),
        pr_opened_at: Some(updated_at - Duration::minutes(20)),
        handoff_at: None,
        merged_at: (status == IssueLifecycleStatus::Merged).then_some(updated_at),
        closed_at: (status == IssueLifecycleStatus::Merged).then_some(updated_at),
        merged_by: (status == IssueLifecycleStatus::Merged)
            .then(|| "octo-agent-alejandro[bot]".to_string()),
        lead_time_ms: Some(7_200_000),
        cycle_time_ms: Some(2_700_000),
        pre_claim_triage_wait_ms: 3_600_000,
        pre_claim_backlog_wait_ms: 900_000,
        active_agent_execution_ms: 1_500_000,
        remote_ci_wait_ms: 600_000,
        peer_review_queue_wait_ms: 400_000,
        human_wait_ms: 0,
        unattributed_gap_ms: 200_000,
        rework_ms: 0,
        rework_unavailable: false,
        rework_active_agent_execution_ms: 0,
        rework_remote_ci_wait_ms: 0,
        rework_peer_review_queue_wait_ms: 0,
        workflow: fabrica_core::telemetry::WorkflowId::default(),
        has_runner_telemetry: false,
        pre_claim_human_wait_ms: 0,
        first_pass_ms: 0,
        backward_loop_ms: 0,
        intra_phase_loop_ms: 0,
        backward_loop_cycles: 0,
        intra_phase_loop_cycles: 0,
        loop_breakdown: Vec::new(),
        rework_rounds: 0,
        review_rounds: 1,
        escalation_count: 0,
        total_ai_credits: 1.5,
        total_input_tokens: 12_000,
        total_output_tokens: 3_000,
        updated_at,
    }
}

fn make_baseline_parity_events(
    repo_a: &str,
    repo_b: &str,
    agent_a: &str,
    agent_b: &str,
    base_ts: DateTime<Utc>,
) -> Vec<LogRecord> {
    let mixed_case_host = HostProfile {
        os: " Linux ".to_string(),
        arch: " X86_64 ".to_string(),
        cpu_count: 8,
        containerized: true,
    };

    // 1. command.completed with inferred branch_context="pr", host_profile hashing, passed->conclusion
    let corr_cmd_pr = CorrelationContext {
        agent: agent_a.to_string(),
        repo: repo_a.to_string(),
        run_id: "run-parity-1".to_string(),
        stage: Some(Stage::Implementation.into()),
        issue_number: Some(41),
        pr_number: Some(410),
        head_sha: Some("1111aaaa".to_string()),
        ..Default::default()
    };
    let mut cmd_pr_fields = Map::new();
    cmd_pr_fields.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
    cmd_pr_fields.insert("category".to_string(), json!("check"));
    cmd_pr_fields.insert("command_fingerprint".to_string(), json!("cmd:parity"));
    cmd_pr_fields.insert("cache_state".to_string(), json!("warm"));
    cmd_pr_fields.insert("host_profile".to_string(), json!(mixed_case_host));
    cmd_pr_fields.insert("exit_code".to_string(), json!(0));
    cmd_pr_fields.insert("passed".to_string(), json!(true));
    cmd_pr_fields.insert(event_fields::DURATION_MS.to_string(), json!(1_500));
    let mut cmd_pr = LogRecord::new(
        LogLevel::Info,
        events::COMMAND_COMPLETED,
        &corr_cmd_pr,
        base_ts,
        cmd_pr_fields,
    );
    cmd_pr.event_id = "conf-proj-cmd-pr".to_string();

    // 2. command.completed with inferred branch_context="main" and default source="command"
    let corr_cmd_main = CorrelationContext {
        agent: agent_a.to_string(),
        repo: repo_a.to_string(),
        run_id: "run-parity-2".to_string(),
        stage: Some(Stage::Implementation.into()),
        pr_number: Some(410),
        merge_commit_sha: Some("2222bbbb".to_string()),
        ..Default::default()
    };
    let mut cmd_main_fields = Map::new();
    cmd_main_fields.insert("command_fingerprint".to_string(), json!("cmd:parity"));
    cmd_main_fields.insert("cache_state".to_string(), json!("cold"));
    cmd_main_fields.insert(
        "host_profile_hash".to_string(),
        json!(compute_host_profile_hash(&sample_host_profile())),
    );
    cmd_main_fields.insert("exit_code".to_string(), json!(1));
    cmd_main_fields.insert("conclusion".to_string(), json!("failed"));
    cmd_main_fields.insert(event_fields::DURATION_MS.to_string(), json!(3_200));
    let mut cmd_main = LogRecord::new(
        LogLevel::Info,
        events::COMMAND_COMPLETED,
        &corr_cmd_main,
        base_ts + Duration::seconds(10),
        cmd_main_fields,
    );
    cmd_main.event_id = "conf-proj-cmd-main".to_string();

    // 3. command.completed with source="test_validity" -> MUST be excluded per ADR 0010
    let mut cmd_tv_fields = Map::new();
    cmd_tv_fields.insert(
        event_fields::SOURCE.to_string(),
        json!(TEST_VALIDITY_SOURCE),
    );
    cmd_tv_fields.insert("category".to_string(), json!("test"));
    cmd_tv_fields.insert("command_fingerprint".to_string(), json!("cmd:parity"));
    cmd_tv_fields.insert("cache_state".to_string(), json!("warm"));
    cmd_tv_fields.insert("host_profile".to_string(), json!(sample_host_profile()));
    cmd_tv_fields.insert("exit_code".to_string(), json!(0));
    cmd_tv_fields.insert(event_fields::DURATION_MS.to_string(), json!(9_999));
    let mut cmd_tv = LogRecord::new(
        LogLevel::Info,
        events::COMMAND_COMPLETED,
        &corr_cmd_pr,
        base_ts + Duration::seconds(20),
        cmd_tv_fields,
    );
    cmd_tv.event_id = "conf-proj-cmd-tv".to_string();

    // 4. ci.check.completed with inferred branch_context="main" and spoofed fields.source ignored
    let corr_ci_main = CorrelationContext {
        agent: agent_b.to_string(),
        repo: repo_b.to_string(),
        run_id: "run-parity-3".to_string(),
        stage: Some(Stage::CiFix.into()),
        pr_number: Some(420),
        merge_commit_sha: Some("3333cccc".to_string()),
        ..Default::default()
    };
    let mut ci_check_fields = Map::new();
    ci_check_fields.insert(event_fields::SOURCE.to_string(), json!("spoofed_source"));
    ci_check_fields.insert("check_name".to_string(), json!("rust-test"));
    ci_check_fields.insert("runner_label".to_string(), json!("ubuntu-latest"));
    ci_check_fields.insert("conclusion".to_string(), json!("success"));
    ci_check_fields.insert(event_fields::DURATION_MS.to_string(), json!(21_000));
    let mut ci_check = LogRecord::new(
        LogLevel::Info,
        events::CI_CHECK_COMPLETED,
        &corr_ci_main,
        base_ts + Duration::seconds(30),
        ci_check_fields,
    );
    ci_check.event_id = "conf-proj-ci-check".to_string();

    // 5. ci.run.completed with ci_wait_ms fallback, conclusion preferred over outcome, inferred "pr"
    let corr_ci_pr = CorrelationContext {
        agent: agent_b.to_string(),
        repo: repo_b.to_string(),
        run_id: "run-parity-4".to_string(),
        stage: Some(Stage::CiFix.into()),
        pr_number: Some(420),
        head_sha: Some("4444dddd".to_string()),
        ..Default::default()
    };
    let mut ci_run_fields = Map::new();
    ci_run_fields.insert(event_fields::WAIT_MS.to_string(), json!(null));
    ci_run_fields.insert("ci_wait_ms".to_string(), json!(52_000));
    ci_run_fields.insert(event_fields::DURATION_MS.to_string(), json!(99_000));
    ci_run_fields.insert("workflow_name".to_string(), json!("CI"));
    ci_run_fields.insert("runner_label".to_string(), json!("ubuntu-latest"));
    ci_run_fields.insert("conclusion".to_string(), json!("failure"));
    ci_run_fields.insert("outcome".to_string(), json!("passed"));
    let mut ci_run = LogRecord::new(
        LogLevel::Info,
        events::CI_RUN_COMPLETED,
        &corr_ci_pr,
        base_ts + Duration::seconds(40),
        ci_run_fields,
    );
    ci_run.event_id = "conf-proj-ci-run".to_string();

    vec![cmd_pr, cmd_main, cmd_tv, ci_check, ci_run]
}

/// Verifies `execution_baselines` idempotent insertion and cross-backend `BaselineSourceFilter`
/// semantics (exact vs. command/CI family matching).
#[allow(clippy::too_many_arguments)]
async fn run_execution_baselines_filter_conformance<S: TelemetryStore>(
    store: &S,
    repo_a: &str,
    repo_b: &str,
    agent_a: &str,
    agent_b: &str,
    t1: DateTime<Utc>,
    t2: DateTime<Utc>,
    t3: DateTime<Utc>,
    t5: DateTime<Utc>,
) {
    let b1 = ExecutionBaselineRecord {
        event_id: "conf-base-1".to_string(),
        repo: repo_a.to_string(),
        agent: agent_a.to_string(),
        source: "runner_gate".to_string(),
        category: Some("test".to_string()),
        command_fingerprint: Some("cargo test".to_string()),
        check_name: None,
        cache_state: Some("warm".to_string()),
        host_profile_hash: Some("host-hash-1".to_string()),
        runner_label: None,
        branch_context: Some("pr".to_string()),
        base_sha: Some("aaa111".to_string()),
        head_sha: Some("bbb222".to_string()),
        merge_commit_sha: None,
        duration_ms: 4_500,
        exit_code: Some(0),
        conclusion: None,
        ts: t2,
    };
    let b2 = ExecutionBaselineRecord {
        event_id: "conf-base-2".to_string(),
        repo: repo_b.to_string(),
        agent: agent_b.to_string(),
        source: "ci_check".to_string(),
        category: None,
        command_fingerprint: None,
        check_name: Some("rust-test".to_string()),
        cache_state: None,
        host_profile_hash: None,
        runner_label: Some("ubuntu-latest".to_string()),
        branch_context: Some("main".to_string()),
        base_sha: None,
        head_sha: Some("ccc333".to_string()),
        merge_commit_sha: Some("ddd444".to_string()),
        duration_ms: 12_000,
        exit_code: None,
        conclusion: Some("success".to_string()),
        ts: t5,
    };
    let b_cmd = ExecutionBaselineRecord {
        event_id: "conf-base-cmd".to_string(),
        repo: repo_a.to_string(),
        agent: agent_a.to_string(),
        source: "command".to_string(),
        category: Some("check".to_string()),
        command_fingerprint: Some("cargo clippy".to_string()),
        check_name: None,
        cache_state: Some("warm".to_string()),
        host_profile_hash: Some("host-hash-1".to_string()),
        runner_label: None,
        branch_context: Some("pr".to_string()),
        base_sha: None,
        head_sha: Some("bbb222".to_string()),
        merge_commit_sha: None,
        duration_ms: 2_000,
        exit_code: Some(0),
        conclusion: Some("passed".to_string()),
        ts: t2,
    };
    let b_tool = ExecutionBaselineRecord {
        event_id: "conf-base-tool".to_string(),
        repo: repo_a.to_string(),
        agent: agent_a.to_string(),
        source: "copilot_tool".to_string(),
        category: Some("build".to_string()),
        command_fingerprint: Some("cargo build".to_string()),
        check_name: None,
        cache_state: Some("cold".to_string()),
        host_profile_hash: Some("host-hash-1".to_string()),
        runner_label: None,
        branch_context: Some("pr".to_string()),
        base_sha: None,
        head_sha: Some("bbb222".to_string()),
        merge_commit_sha: None,
        duration_ms: 6_000,
        exit_code: Some(0),
        conclusion: Some("passed".to_string()),
        ts: t2,
    };
    let b_ci_run = ExecutionBaselineRecord {
        event_id: "conf-base-ci-run".to_string(),
        repo: repo_b.to_string(),
        agent: agent_b.to_string(),
        source: "ci_run".to_string(),
        category: Some("ci".to_string()),
        command_fingerprint: None,
        check_name: Some("CI".to_string()),
        cache_state: None,
        host_profile_hash: None,
        runner_label: Some("ubuntu-latest".to_string()),
        branch_context: Some("pr".to_string()),
        base_sha: None,
        head_sha: Some("ccc333".to_string()),
        merge_commit_sha: None,
        duration_ms: 35_000,
        exit_code: None,
        conclusion: Some("success".to_string()),
        ts: t5,
    };
    let b_ci_literal = ExecutionBaselineRecord {
        event_id: "conf-base-ci-literal".to_string(),
        repo: repo_b.to_string(),
        agent: agent_b.to_string(),
        source: "ci".to_string(),
        category: Some("ci".to_string()),
        command_fingerprint: None,
        check_name: Some("legacy-ci".to_string()),
        cache_state: None,
        host_profile_hash: None,
        runner_label: Some("ubuntu-latest".to_string()),
        branch_context: Some("main".to_string()),
        base_sha: None,
        head_sha: Some("ccc333".to_string()),
        merge_commit_sha: None,
        duration_ms: 15_000,
        exit_code: None,
        conclusion: Some("success".to_string()),
        ts: t5,
    };
    let b_tv = ExecutionBaselineRecord {
        event_id: "conf-base-tv".to_string(),
        repo: repo_a.to_string(),
        agent: agent_a.to_string(),
        source: TEST_VALIDITY_SOURCE.to_string(),
        category: Some("test".to_string()),
        command_fingerprint: Some("cargo test".to_string()),
        check_name: None,
        cache_state: Some("warm".to_string()),
        host_profile_hash: Some("host-hash-1".to_string()),
        runner_label: None,
        branch_context: Some("pr".to_string()),
        base_sha: None,
        head_sha: Some("bbb222".to_string()),
        merge_commit_sha: None,
        duration_ms: 9_000,
        exit_code: Some(0),
        conclusion: Some("passed".to_string()),
        ts: t2,
    };

    assert_eq!(
        store
            .insert_execution_baselines(&[
                b1.clone(),
                b2.clone(),
                b_cmd.clone(),
                b_tool.clone(),
                b_ci_run.clone(),
                b_ci_literal.clone(),
                b_tv.clone(),
            ])
            .await
            .unwrap(),
        7
    );
    // Re-inserting existing event_id is idempotent (0 newly inserted).
    assert_eq!(
        store
            .insert_execution_baselines(std::slice::from_ref(&b1))
            .await
            .unwrap(),
        0
    );

    let cmd_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("runner_gate")),
            &TimeRangeQuery {
                repo: Some(repo_a.to_string()),
                agent: Some(agent_a.to_string()),
                from: Some(t1),
                to: Some(t3),
            },
        )
        .await
        .unwrap();
    assert_eq!(cmd_rows, vec![b1.clone()]);

    // Exact("command") MUST match only literal "command" rows (never expanding to runner_gate / copilot_tool).
    let exact_command_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("command")),
            &TimeRangeQuery {
                repo: Some(repo_a.to_string()),
                agent: Some(agent_a.to_string()),
                from: Some(t1),
                to: Some(t3),
            },
        )
        .await
        .unwrap();
    assert_eq!(exact_command_rows, vec![b_cmd.clone()]);

    let exact_tool_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("copilot_tool")),
            &TimeRangeQuery {
                repo: Some(repo_a.to_string()),
                agent: Some(agent_a.to_string()),
                from: Some(t1),
                to: Some(t3),
            },
        )
        .await
        .unwrap();
    assert_eq!(exact_tool_rows, vec![b_tool.clone()]);

    // CommandFamily matches "command", "runner_gate", and "copilot_tool" while excluding "test_validity" and CI sources.
    let mut cmd_family_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::CommandFamily),
            &TimeRangeQuery {
                from: Some(t1),
                to: Some(t5),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    cmd_family_rows.sort_by(|a, b| a.event_id.cmp(&b.event_id));
    let mut expected_cmd_family = vec![b1.clone(), b_cmd.clone(), b_tool.clone()];
    expected_cmd_family.sort_by(|a, b| a.event_id.cmp(&b.event_id));
    assert_eq!(cmd_family_rows, expected_cmd_family);

    let cmd_rows_wrong_agent = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("runner_gate")),
            &TimeRangeQuery {
                repo: Some(repo_a.to_string()),
                agent: Some(agent_b.to_string()),
                from: Some(t1),
                to: Some(t3),
            },
        )
        .await
        .unwrap();
    assert_eq!(cmd_rows_wrong_agent, Vec::new());

    let ci_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("ci_check")),
            &TimeRangeQuery {
                agent: Some(agent_b.to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(ci_rows, vec![b2.clone()]);

    let ci_run_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("ci_run")),
            &TimeRangeQuery {
                agent: Some(agent_b.to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(ci_run_rows, vec![b_ci_run.clone()]);

    // Exact("ci") MUST match only literal "ci" rows (never expanding to ci_check / ci_run).
    let exact_ci_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("ci")),
            &TimeRangeQuery {
                from: Some(t1),
                to: Some(t5),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(exact_ci_rows, vec![b_ci_literal.clone()]);

    // CiFamily matches "ci", "ci_check", and "ci_run" while excluding command and test_validity rows.
    let mut ci_family_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::CiFamily),
            &TimeRangeQuery {
                from: Some(t1),
                to: Some(t5),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    ci_family_rows.sort_by(|a, b| a.event_id.cmp(&b.event_id));
    let mut expected_ci_family = vec![b2.clone(), b_ci_run.clone(), b_ci_literal.clone()];
    expected_ci_family.sort_by(|a, b| a.event_id.cmp(&b.event_id));
    assert_eq!(ci_family_rows, expected_ci_family);

    let ci_rows_wrong_agent = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("ci_check")),
            &TimeRangeQuery {
                agent: Some(agent_a.to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(ci_rows_wrong_agent, Vec::new());
}

/// Runs the full cross-backend `TelemetryStore` conformance contract against `store`.
async fn run_conformance_suite<S: TelemetryStore + 'static>(store: Arc<S>, expected_backend: &str) {
    assert_eq!(store.backend_name(), expected_backend);
    assert!(store.schema_version().await.unwrap() >= 1);
    assert_eq!(store.latest_event_seq().await.unwrap(), 0);

    let t0 = dt("2026-12-12T10:00:00Z");
    let t1 = t0 + Duration::minutes(1);
    let t2 = t0 + Duration::minutes(2);
    let t3 = t0 + Duration::minutes(3);
    let t4 = t0 + Duration::minutes(4);
    let t5 = t0 + Duration::minutes(5);

    let repo_a = "octo/alpha";
    let repo_b = "octo/beta";
    let repo_c = "octo/gamma";
    let repo_d = "octo/delta";
    let agent_a = "octo-agent-alejandro[bot]";
    let agent_b = "octo-agent-beatriz[bot]";

    // -------------------------------------------------------------------------
    // 1. Idempotent event_id / metric_id ingestion and duplicate counts
    // -------------------------------------------------------------------------
    let ev1 = make_event(
        "conf-ev-1",
        events::WORK_CLAIMED,
        repo_a,
        agent_a,
        t1,
        Some(10),
        Some(Stage::Implementation),
    );
    let ev2 = make_event(
        "conf-ev-2",
        events::RUNNER_HEARTBEAT,
        repo_a,
        agent_a,
        t2,
        Some(10),
        Some(Stage::Implementation),
    );
    // Intentionally ingest an event with an earlier timestamp (t0) AFTER t2 to verify
    // list_events_by_names sorts chronologically by (ts, seq).
    let ev3 = make_event(
        "conf-ev-3",
        events::PR_MERGED,
        repo_a,
        agent_a,
        t0,
        Some(10),
        Some(Stage::Followup),
    );
    let ev4 = make_event(
        "conf-ev-4",
        events::REVIEW_SUBMITTED,
        repo_b,
        agent_b,
        t3,
        Some(20),
        Some(Stage::Review),
    );
    let ev5 = make_event(
        "conf-ev-5",
        events::PR_MERGED,
        repo_b,
        agent_a,
        t4,
        Some(20),
        Some(Stage::Followup),
    );

    let first_ingest = store
        .ingest_events(&[
            ev1.clone(),
            ev2.clone(),
            ev3.clone(),
            ev4.clone(),
            ev5.clone(),
        ])
        .await
        .unwrap();
    assert_eq!(first_ingest.response.accepted, 5);
    assert_eq!(first_ingest.response.duplicates, 0);
    assert_eq!(first_ingest.response.rejected, 0);
    assert_eq!(first_ingest.accepted_event_ids.len(), 5);

    let dup_ingest = store
        .ingest_events(&[ev1.clone(), ev4.clone()])
        .await
        .unwrap();
    assert_eq!(dup_ingest.response.accepted, 0);
    assert_eq!(dup_ingest.response.duplicates, 2);
    assert_eq!(dup_ingest.response.rejected, 0);
    assert_eq!(dup_ingest.accepted_event_ids, Vec::<String>::new());

    let m1 = make_metric(
        "conf-m-1",
        "fabrica.stage.duration_ms",
        1200.0,
        repo_a,
        agent_a,
        t1,
    );
    let m2 = make_metric(
        "conf-m-2",
        "fabrica.stage.duration_ms",
        800.0,
        repo_b,
        agent_b,
        t2,
    );
    let m_first = store
        .ingest_metrics(&[m1.clone(), m2.clone()])
        .await
        .unwrap();
    assert_eq!(m_first.accepted, 2);
    assert_eq!(m_first.duplicates, 0);
    assert_eq!(m_first.rejected, 0);

    let m_dup = store.ingest_metrics(&[m1]).await.unwrap();
    assert_eq!(m_dup.accepted, 0);
    assert_eq!(m_dup.duplicates, 1);

    // -------------------------------------------------------------------------
    // 2. Monotonic agent_fleet_state upserts and list_fleet_agents filtering
    // -------------------------------------------------------------------------
    let fleet_newer = make_fleet_state(
        repo_a,
        agent_a,
        "run-new",
        RunnerState::Active,
        Some(Stage::Implementation),
        t3,
    );
    store.upsert_fleet_state(&fleet_newer).await.unwrap();

    // Older last_seen_at must NOT regress the stored row.
    let fleet_older = make_fleet_state(repo_a, agent_a, "run-stale", RunnerState::Idle, None, t1);
    store.upsert_fleet_state(&fleet_older).await.unwrap();

    let fetched = store
        .get_fleet_state(repo_a, agent_a)
        .await
        .unwrap()
        .expect("fleet state must exist");
    assert_eq!(fetched.run_id, "run-new");
    assert_eq!(fetched.reported_state, RunnerState::Active);
    assert_eq!(fetched.last_seen_at, t3);

    // Equal or newer last_seen_at MUST update the stored row.
    let fleet_updated = make_fleet_state(
        repo_a,
        agent_a,
        "run-newest",
        RunnerState::Draining,
        Some(Stage::Followup),
        t4,
    );
    store.upsert_fleet_state(&fleet_updated).await.unwrap();
    let fetched_updated = store
        .get_fleet_state(repo_a, agent_a)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched_updated.run_id, "run-newest");
    assert_eq!(fetched_updated.reported_state, RunnerState::Draining);

    // Add a fleet row on repo_c (which has no telemetry_events) to test list_known_repos union.
    let fleet_repo_c = make_fleet_state(repo_c, agent_b, "run-gamma", RunnerState::Idle, None, t2);
    store.upsert_fleet_state(&fleet_repo_c).await.unwrap();

    assert_eq!(store.list_fleet_agents(None, None).await.unwrap().len(), 2);
    assert_eq!(
        store
            .list_fleet_agents(Some(repo_a), None)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .list_fleet_agents(None, Some(agent_b))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .list_fleet_agents(Some(repo_c), Some(agent_b))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .list_fleet_agents(Some(repo_c), Some(agent_a))
            .await
            .unwrap()
            .len(),
        0
    );
    assert!(
        store
            .get_fleet_state(repo_c, agent_a)
            .await
            .unwrap()
            .is_none()
    );

    // -------------------------------------------------------------------------
    // 3. issue_participants, issue_lifecycles, get_issue_events, github timeline
    // -------------------------------------------------------------------------
    let alpha_issue = make_lifecycle(repo_a, 10, IssueLifecycleStatus::Merged, Some(agent_a), t4);
    let beta_issue = make_lifecycle(
        repo_b,
        20,
        IssueLifecycleStatus::InProgress,
        Some(agent_a),
        t3,
    );
    // Add a lifecycle on repo_d (which has neither events nor fleet_state) for list_known_repos.
    let delta_issue = make_lifecycle(repo_d, 30, IssueLifecycleStatus::Open, Some(agent_b), t2);

    store.upsert_issue_lifecycle(&alpha_issue).await.unwrap();
    store.upsert_issue_lifecycle(&beta_issue).await.unwrap();
    store.upsert_issue_lifecycle(&delta_issue).await.unwrap();

    let participants = vec![
        IssueParticipantRecord {
            repo: repo_a.to_string(),
            issue_number: 10,
            issue_trace_id: compute_issue_trace_id(repo_a, 10),
            agent: agent_a.to_string(),
            role: AgentIssueRole::Author,
            first_seen_at: t1,
            last_seen_at: t4,
        },
        IssueParticipantRecord {
            repo: repo_a.to_string(),
            issue_number: 10,
            issue_trace_id: compute_issue_trace_id(repo_a, 10),
            agent: agent_b.to_string(),
            role: AgentIssueRole::Reviewer,
            first_seen_at: t2,
            last_seen_at: t3,
        },
        IssueParticipantRecord {
            repo: repo_b.to_string(),
            issue_number: 20,
            issue_trace_id: compute_issue_trace_id(repo_b, 20),
            agent: agent_a.to_string(),
            role: AgentIssueRole::Author,
            first_seen_at: t2,
            last_seen_at: t3,
        },
        IssueParticipantRecord {
            repo: repo_d.to_string(),
            issue_number: 30,
            issue_trace_id: compute_issue_trace_id(repo_d, 30),
            agent: agent_b.to_string(),
            role: AgentIssueRole::Author,
            first_seen_at: t1,
            last_seen_at: t2,
        },
    ];
    assert!(
        store
            .upsert_issue_participants(&participants)
            .await
            .unwrap()
            >= 4
    );

    // Filter issue_participants by agent + role.
    // agent_b is a reviewer on (repo_a, 10) via upsert_issue_participants AND on
    // (repo_b, 20) via automatic projection from ev4 (review.submitted).
    let reviewer_rows = store
        .list_issue_participants(
            &TimeRangeQuery {
                agent: Some(agent_b.to_string()),
                ..Default::default()
            },
            Some(AgentIssueRole::Reviewer),
        )
        .await
        .unwrap();
    let reviewer_issues: BTreeSet<(String, u64)> = reviewer_rows
        .iter()
        .map(|p| (p.repo.clone(), p.issue_number))
        .collect();
    assert_eq!(
        reviewer_issues,
        BTreeSet::from([(repo_a.to_string(), 10), (repo_b.to_string(), 20)])
    );

    // The reviewer on repo_a participated from t2 through t3.
    let reference = InMemoryTelemetryStore::default();
    reference
        .upsert_issue_participants(&participants)
        .await
        .unwrap();
    let mid = t2 + Duration::seconds(30);
    for (from, to, expected_count) in [
        (None, Some(t2), 1),
        (Some(t3), None, 1),
        (Some(t1), Some(mid), 1),
        (Some(mid), Some(t4), 1),
        (Some(t2), Some(mid), 1),
        (Some(mid), Some(mid), 1),
        (Some(t0), Some(t1), 0),
        (Some(t4), Some(t5), 0),
    ] {
        let range = TimeRangeQuery {
            repo: Some(repo_a.to_string()),
            agent: Some(agent_b.to_string()),
            from,
            to,
        };
        let role = Some(AgentIssueRole::Reviewer);
        let expected = reference
            .list_issue_participants(&range, role)
            .await
            .unwrap();
        assert_eq!(expected.len(), expected_count, "{range:?}");
        let actual = store.list_issue_participants(&range, role).await.unwrap();
        assert_eq!(actual, expected, "{expected_backend}: {range:?}");
    }

    // Filter list_issue_lifecycles by agent + role (Any / Author / Reviewer).
    let b_any = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    agent: Some(agent_b.to_string()),
                    ..Default::default()
                },
                role: Some(AgentRoleFilter::Any),
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .unwrap();
    let b_any_issues: BTreeSet<(String, u64)> = b_any
        .issues
        .iter()
        .map(|i| (i.repo.clone(), i.issue_number))
        .collect();
    assert_eq!(
        b_any_issues,
        BTreeSet::from([
            (repo_a.to_string(), 10),
            (repo_b.to_string(), 20),
            (repo_d.to_string(), 30),
        ])
    );

    let b_author = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    agent: Some(agent_b.to_string()),
                    ..Default::default()
                },
                role: Some(AgentRoleFilter::Author),
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .unwrap();
    assert_eq!(b_author.issues.len(), 1);
    assert_eq!(b_author.issues[0].repo, repo_d);
    assert_eq!(b_author.issues[0].issue_number, 30);

    let b_reviewer = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    agent: Some(agent_b.to_string()),
                    ..Default::default()
                },
                role: Some(AgentRoleFilter::Reviewer),
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .unwrap();
    let b_reviewer_issues: BTreeSet<(String, u64)> = b_reviewer
        .issues
        .iter()
        .map(|i| (i.repo.clone(), i.issue_number))
        .collect();
    assert_eq!(
        b_reviewer_issues,
        BTreeSet::from([(repo_a.to_string(), 10), (repo_b.to_string(), 20)])
    );

    // get_issue_events & GitHub timeline upsert/read.
    let issue_10_events = store
        .get_issue_events(repo_a, &compute_issue_trace_id(repo_a, 10))
        .await
        .unwrap();
    assert_eq!(issue_10_events.len(), 3);
    assert_eq!(issue_10_events[0].record.event_id, "conf-ev-3"); // ts = t0
    assert_eq!(issue_10_events[1].record.event_id, "conf-ev-1"); // ts = t1
    assert_eq!(issue_10_events[2].record.event_id, "conf-ev-2"); // ts = t2

    let gh_ev = StoredGitHubTimelineEvent {
        repo: repo_a.to_string(),
        entity_type: "issue".to_string(),
        entity_number: 10,
        github_event_id: "gh-1001".to_string(),
        event_type: "labeled".to_string(),
        actor: Some("maintainer".to_string()),
        label_name: Some("ready".to_string()),
        pr_number: None,
        merge_commit_sha: None,
        state_reason: None,
        occurred_at: t1,
    };
    assert_eq!(
        store
            .upsert_github_timeline_events(std::slice::from_ref(&gh_ev))
            .await
            .unwrap(),
        1
    );
    let gh_rows = store.get_issue_github_timeline(repo_a, 10).await.unwrap();
    assert_eq!(gh_rows, std::slice::from_ref(&gh_ev));

    let pr_ev = StoredGitHubTimelineEvent {
        entity_type: "pr".into(),
        entity_number: 110,
        pr_number: Some(110),
        label_name: Some("needs-human".into()),
        occurred_at: t2,
        ..gh_ev.clone()
    };
    store
        .upsert_github_timeline_events(std::slice::from_ref(&pr_ev))
        .await
        .unwrap();
    assert_eq!(
        store.get_issue_github_timeline(repo_a, 10).await.unwrap(),
        vec![gh_ev, pr_ev]
    );

    // -------------------------------------------------------------------------
    // 4. list_events_by_names, get_issue_lifecycle, and list_known_repos
    // -------------------------------------------------------------------------
    // Empty event_names returns empty Vec without scanning.
    let empty_by_name = store
        .list_events_by_names(&[], &TimeRangeQuery::default())
        .await
        .unwrap();
    assert_eq!(empty_by_name.len(), 0);

    // Multi-name query skips runner.heartbeat and orders chronologically by (ts, seq).
    let by_names = store
        .list_events_by_names(
            &[events::PR_MERGED, events::REVIEW_SUBMITTED],
            &TimeRangeQuery::default(),
        )
        .await
        .unwrap();
    let ids: Vec<&str> = by_names
        .iter()
        .map(|e| e.record.event_id.as_str())
        .collect();
    assert_eq!(ids, vec!["conf-ev-3", "conf-ev-4", "conf-ev-5"]);

    // Filtered by repo, agent, from, and to.
    let filtered = store
        .list_events_by_names(
            &[events::PR_MERGED, events::REVIEW_SUBMITTED],
            &TimeRangeQuery {
                repo: Some(repo_b.to_string()),
                agent: Some(agent_a.to_string()),
                from: Some(t3),
                to: Some(t4),
            },
        )
        .await
        .unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].record.event_id, "conf-ev-5");

    // list_events_for_work_items: empty inputs return empty Vec.
    assert_eq!(
        store
            .list_events_for_work_items(
                &[],
                &[EventWorkItemFilter::Issue {
                    repo: repo_a.to_string(),
                    issue_number: 10,
                }],
                None,
            )
            .await
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        store
            .list_events_for_work_items(&[events::REVIEW_SUBMITTED], &[], None)
            .await
            .unwrap()
            .len(),
        0
    );

    // Matches across IssueTrace / Issue, enforces repo isolation, deduplicates matches,
    // and respects inclusive `to`.
    let by_work_items = store
        .list_events_for_work_items(
            &[events::PR_MERGED, events::REVIEW_SUBMITTED],
            &[
                EventWorkItemFilter::IssueTrace {
                    repo: repo_a.to_string(),
                    issue_trace_id: compute_issue_trace_id(repo_a, 10),
                },
                EventWorkItemFilter::Issue {
                    repo: repo_a.to_string(),
                    issue_number: 10,
                },
                // Wrong repo for issue 20 must not match repo_b's conf-ev-4 / conf-ev-5.
                EventWorkItemFilter::Issue {
                    repo: repo_a.to_string(),
                    issue_number: 20,
                },
            ],
            None,
        )
        .await
        .unwrap();
    let wi_ids: Vec<&str> = by_work_items
        .iter()
        .map(|e| e.record.event_id.as_str())
        .collect();
    assert_eq!(wi_ids, vec!["conf-ev-3"]);

    let by_work_items_bounded = store
        .list_events_for_work_items(
            &[events::PR_MERGED, events::REVIEW_SUBMITTED],
            &[EventWorkItemFilter::Issue {
                repo: repo_b.to_string(),
                issue_number: 20,
            }],
            Some(t3),
        )
        .await
        .unwrap();
    assert_eq!(by_work_items_bounded.len(), 1);
    assert_eq!(by_work_items_bounded[0].record.event_id, "conf-ev-4");

    // Direct primary-key lookup via get_issue_lifecycle.
    let hit = store
        .get_issue_lifecycle(repo_a, 10)
        .await
        .unwrap()
        .expect("lifecycle must exist");
    assert_eq!(hit.repo, repo_a);
    assert_eq!(hit.issue_number, 10);
    assert_eq!(hit.status, IssueLifecycleStatus::Merged);
    assert_eq!(hit.merged_at, Some(t4));
    assert!(
        store
            .get_issue_lifecycle(repo_a, 9999)
            .await
            .unwrap()
            .is_none()
    );

    // Batch primary-key lookup via get_issue_lifecycles_batch: empty slice, multi-repo
    // hits, duplicate keys, missing keys, and repo isolation.
    assert_eq!(
        store.get_issue_lifecycles_batch(&[]).await.unwrap().len(),
        0
    );
    let batch = store
        .get_issue_lifecycles_batch(&[
            (repo_a.to_string(), 10),
            (repo_a.to_string(), 10), // duplicate
            (repo_b.to_string(), 20),
            (repo_a.to_string(), 20), // wrong repo for issue #20
            (repo_d.to_string(), 30),
            (repo_a.to_string(), 9999), // missing
        ])
        .await
        .unwrap();
    assert_eq!(batch.len(), 3);
    assert_eq!(batch.get(&(repo_a.to_string(), 10)), Some(&hit));
    assert_eq!(
        batch.get(&(repo_b.to_string(), 20)).map(|lc| lc.status),
        Some(IssueLifecycleStatus::InProgress)
    );
    assert_eq!(
        batch.get(&(repo_d.to_string(), 30)).map(|lc| lc.status),
        Some(IssueLifecycleStatus::Open)
    );
    assert!(!batch.contains_key(&(repo_a.to_string(), 20)));
    assert!(!batch.contains_key(&(repo_a.to_string(), 9999)));

    // list_known_repos returns sorted, deduplicated union across fleet_state, lifecycles, events.
    let known_repos = store.list_known_repos().await.unwrap();
    assert_eq!(
        known_repos,
        vec![
            repo_a.to_string(),
            repo_b.to_string(),
            repo_d.to_string(),
            repo_c.to_string(),
        ]
    );

    // -------------------------------------------------------------------------
    // 5. list_events_after_seq ordering & filtering
    // -------------------------------------------------------------------------
    assert_eq!(
        store
            .list_events_after_seq(None, None, 0, 0)
            .await
            .unwrap()
            .len(),
        0
    );
    let all_after = store
        .list_events_after_seq(None, None, 0, 100)
        .await
        .unwrap();
    assert_eq!(all_after.len(), 5);
    assert!(all_after.windows(2).all(|w| w[0].seq < w[1].seq));
    assert_eq!(
        store.latest_event_seq().await.unwrap(),
        all_after.last().unwrap().seq
    );

    let after_second = store
        .list_events_after_seq(None, None, all_after[1].seq, 100)
        .await
        .unwrap();
    assert_eq!(after_second.len(), 3);
    assert_eq!(after_second[0].seq, all_after[2].seq);

    let repo_b_after = store
        .list_events_after_seq(Some(repo_b), Some(agent_b), 0, 100)
        .await
        .unwrap();
    assert_eq!(repo_b_after.len(), 1);
    assert_eq!(repo_b_after[0].record.event_id, "conf-ev-4");

    // -------------------------------------------------------------------------
    // 6. list_agent_events and list_issue_lifecycles cursor pagination
    // -------------------------------------------------------------------------
    let mut seen_event_ids = Vec::new();
    let mut ev_cursor = None;
    loop {
        let page = store
            .list_agent_events(
                &TimeRangeQuery {
                    repo: Some(repo_a.to_string()),
                    ..Default::default()
                },
                &PaginationQuery {
                    limit: Some(2),
                    cursor: ev_cursor,
                },
            )
            .await
            .unwrap();
        for ev in page.events {
            seen_event_ids.push(ev.record.event_id);
        }
        ev_cursor = page.next_cursor;
        if ev_cursor.is_none() {
            break;
        }
    }
    let unique_ev_ids: BTreeSet<String> = seen_event_ids.iter().cloned().collect();
    assert_eq!(seen_event_ids.len(), 3);
    assert_eq!(
        unique_ev_ids,
        BTreeSet::from([
            "conf-ev-1".to_string(),
            "conf-ev-2".to_string(),
            "conf-ev-3".to_string(),
        ])
    );

    let mut seen_issues = Vec::new();
    let mut lc_cursor = None;
    loop {
        let page = store
            .list_issue_lifecycles(
                &IssuesQuery::default(),
                &PaginationQuery {
                    limit: Some(2),
                    cursor: lc_cursor,
                },
            )
            .await
            .unwrap();
        for item in page.issues {
            seen_issues.push((item.repo, item.issue_number));
        }
        lc_cursor = page.next_cursor;
        if lc_cursor.is_none() {
            break;
        }
    }
    assert_eq!(
        seen_issues,
        vec![
            (repo_a.to_string(), 10),
            (repo_b.to_string(), 20),
            (repo_d.to_string(), 30),
        ]
    );

    // -------------------------------------------------------------------------
    // 7. execution_baselines idempotent insertion and filtering
    // -------------------------------------------------------------------------
    Box::pin(run_execution_baselines_filter_conformance(
        store.as_ref(),
        repo_a,
        repo_b,
        agent_a,
        agent_b,
        t1,
        t2,
        t3,
        t5,
    ))
    .await;

    // -------------------------------------------------------------------------
    // 8. execution_baselines projection parity across store, fabrica-core, and
    //    in-memory TelemetryIngestionService + ADR 0010 test_validity exclusion
    // -------------------------------------------------------------------------
    let parity_ts = t5 + Duration::minutes(10);
    let parity_events = make_baseline_parity_events(repo_a, repo_b, agent_a, agent_b, parity_ts);

    // Backend direct ingest_events projection (SQLite / PostgreSQL in-transaction projector)
    let parity_ingest = store.ingest_events(&parity_events).await.unwrap();
    assert_eq!(parity_ingest.response.accepted, 5);

    // In-memory store fed through TelemetryIngestionService (in-memory projector path)
    let mem_store = Arc::new(InMemoryTelemetryStore::default());
    let mem_ingest = TelemetryIngestionService::new(mem_store.clone());
    let mem_resp = mem_ingest
        .ingest_events(IngestEventsRequest {
            events: parity_events.clone(),
        })
        .await
        .unwrap();
    assert_eq!(mem_resp.accepted, 5);

    let parity_range = TimeRangeQuery {
        from: Some(parity_ts),
        ..Default::default()
    };

    let mut expected_rows = project_execution_baselines(&parity_events);
    expected_rows.sort_by(|a, b| a.event_id.cmp(&b.event_id));
    assert_eq!(expected_rows.len(), 4);
    assert!(
        expected_rows
            .iter()
            .all(|r| r.event_id != "conf-proj-cmd-tv" && r.source != TEST_VALIDITY_SOURCE)
    );

    let mut backend_rows = store
        .query_execution_baselines(None, &parity_range)
        .await
        .unwrap();
    backend_rows.sort_by(|a, b| a.event_id.cmp(&b.event_id));
    assert_eq!(backend_rows, expected_rows);

    let mut mem_rows = mem_store
        .query_execution_baselines(None, &parity_range)
        .await
        .unwrap();
    mem_rows.sort_by(|a, b| a.event_id.cmp(&b.event_id));
    assert_eq!(mem_rows, expected_rows);

    // Verify defensive ADR 0010 exclusion in BaselineProjectorService::query_command_baselines
    // even if a pre-existing source="test_validity" row was directly persisted in storage.
    let legacy_tv_row = ExecutionBaselineRecord {
        event_id: "conf-proj-legacy-tv".to_string(),
        repo: repo_a.to_string(),
        agent: agent_a.to_string(),
        source: TEST_VALIDITY_SOURCE.to_string(),
        category: Some("test".to_string()),
        command_fingerprint: Some("cmd:parity".to_string()),
        check_name: None,
        cache_state: Some("warm".to_string()),
        host_profile_hash: Some(compute_host_profile_hash(&sample_host_profile())),
        runner_label: None,
        branch_context: Some("pr".to_string()),
        base_sha: None,
        head_sha: Some("5555eeee".to_string()),
        merge_commit_sha: None,
        duration_ms: 77_000,
        exit_code: Some(0),
        conclusion: Some("passed".to_string()),
        ts: parity_ts + Duration::seconds(50),
    };
    assert_eq!(
        store
            .insert_execution_baselines(std::slice::from_ref(&legacy_tv_row))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        mem_store
            .insert_execution_baselines(std::slice::from_ref(&legacy_tv_row))
            .await
            .unwrap(),
        1
    );

    // Cross-backend BaselineSourceFilter parity between persistent store and InMemoryTelemetryStore
    // on projected rows (command, runner_gate, ci_check, ci_run) plus directly inserted test_validity.
    let source_filter_cases: &[(Option<BaselineSourceFilter<'_>>, &[&str])] = &[
        (
            Some(BaselineSourceFilter::Exact("command")),
            &["conf-proj-cmd-main"],
        ),
        (
            Some(BaselineSourceFilter::Exact("runner_gate")),
            &["conf-proj-cmd-pr"],
        ),
        (
            Some(BaselineSourceFilter::Exact("ci_check")),
            &["conf-proj-ci-check"],
        ),
        (
            Some(BaselineSourceFilter::Exact("ci_run")),
            &["conf-proj-ci-run"],
        ),
        (Some(BaselineSourceFilter::Exact("ci")), &[]),
        (
            Some(BaselineSourceFilter::CommandFamily),
            &["conf-proj-cmd-main", "conf-proj-cmd-pr"],
        ),
        (
            Some(BaselineSourceFilter::CiFamily),
            &["conf-proj-ci-check", "conf-proj-ci-run"],
        ),
        (
            None,
            &[
                "conf-proj-ci-check",
                "conf-proj-ci-run",
                "conf-proj-cmd-main",
                "conf-proj-cmd-pr",
                "conf-proj-legacy-tv",
            ],
        ),
    ];
    for &(filter, expected_ids) in source_filter_cases {
        let mut backend_filtered = store
            .query_execution_baselines(filter, &parity_range)
            .await
            .unwrap();
        backend_filtered.sort_by(|a, b| a.event_id.cmp(&b.event_id));

        let mut mem_filtered = mem_store
            .query_execution_baselines(filter, &parity_range)
            .await
            .unwrap();
        mem_filtered.sort_by(|a, b| a.event_id.cmp(&b.event_id));

        assert_eq!(
            backend_filtered, mem_filtered,
            "backend and in-memory stores diverged for filter {filter:?}"
        );
        let actual_ids: Vec<&str> = backend_filtered
            .iter()
            .map(|r| r.event_id.as_str())
            .collect();
        assert_eq!(
            actual_ids, expected_ids,
            "unexpected baseline ids for filter {filter:?}"
        );
    }

    let backend_service = BaselineProjectorService::new(store.clone());
    let mem_service = BaselineProjectorService::new(mem_store.clone());

    let backend_cmd_resp = backend_service
        .query_command_baselines(
            &parity_range,
            &CommandBaselineFilter {
                command_fingerprint: Some("cmd:parity".to_string()),
                ..Default::default()
            },
            DEFAULT_MAX_RECENT_SAMPLES,
        )
        .await
        .unwrap();
    let mem_cmd_resp = mem_service
        .query_command_baselines(
            &parity_range,
            &CommandBaselineFilter {
                command_fingerprint: Some("cmd:parity".to_string()),
                ..Default::default()
            },
            DEFAULT_MAX_RECENT_SAMPLES,
        )
        .await
        .unwrap();
    assert_eq!(backend_cmd_resp, mem_cmd_resp);
    assert_eq!(backend_cmd_resp.groups.len(), 2);
    assert!(
        backend_cmd_resp
            .groups
            .iter()
            .all(|g| g.distribution.count == 1)
    );
    assert!(
        backend_cmd_resp
            .groups
            .iter()
            .any(|g| g.branch_context == "pr" && g.distribution.p50_ms == Some(1_500.0))
    );
    assert!(
        backend_cmd_resp
            .groups
            .iter()
            .any(|g| g.branch_context == "main" && g.distribution.p50_ms == Some(3_200.0))
    );

    let backend_ci_check_resp = backend_service
        .query_ci_baselines(
            &parity_range,
            &CiBaselineFilter::default(),
            DEFAULT_MAX_RECENT_SAMPLES,
        )
        .await
        .unwrap();
    let mem_ci_check_resp = mem_service
        .query_ci_baselines(
            &parity_range,
            &CiBaselineFilter::default(),
            DEFAULT_MAX_RECENT_SAMPLES,
        )
        .await
        .unwrap();
    assert_eq!(backend_ci_check_resp, mem_ci_check_resp);
    assert_eq!(backend_ci_check_resp.groups.len(), 1);
    assert_eq!(backend_ci_check_resp.groups[0].check_name, "rust-test");
    assert_eq!(backend_ci_check_resp.groups[0].branch_context, "main");
    assert_eq!(
        backend_ci_check_resp.groups[0].distribution.p50_ms,
        Some(21_000.0)
    );

    let backend_ci_run_resp = backend_service
        .query_ci_baselines(
            &parity_range,
            &CiBaselineFilter {
                source: Some("ci_run".to_string()),
                ..Default::default()
            },
            DEFAULT_MAX_RECENT_SAMPLES,
        )
        .await
        .unwrap();
    let mem_ci_run_resp = mem_service
        .query_ci_baselines(
            &parity_range,
            &CiBaselineFilter {
                source: Some("ci_run".to_string()),
                ..Default::default()
            },
            DEFAULT_MAX_RECENT_SAMPLES,
        )
        .await
        .unwrap();
    assert_eq!(backend_ci_run_resp, mem_ci_run_resp);
    assert_eq!(backend_ci_run_resp.groups.len(), 1);
    assert_eq!(backend_ci_run_resp.groups[0].check_name, "CI");
    assert_eq!(backend_ci_run_resp.groups[0].branch_context, "pr");
    assert_eq!(
        backend_ci_run_resp.groups[0].distribution.p50_ms,
        Some(52_000.0)
    );
    assert_eq!(
        backend_ci_run_resp.groups[0].recent_samples[0]
            .conclusion
            .as_deref(),
        Some("failure")
    );

    // Verify `?agent=` filtering parity across direct `ingest_events`, in-memory
    // `TelemetryIngestionService::ingest_events`, and backend `reproject_events`
    // (which writes through `TelemetryStore::insert_execution_baselines`).
    for target_agent in [agent_a, agent_b] {
        let agent_range = TimeRangeQuery {
            agent: Some(target_agent.to_string()),
            from: Some(parity_ts),
            to: Some(parity_ts + Duration::seconds(45)),
            ..Default::default()
        };
        let mut expected_agent_rows: Vec<ExecutionBaselineRecord> = expected_rows
            .iter()
            .filter(|r| r.agent == target_agent)
            .cloned()
            .collect();
        expected_agent_rows.sort_by(|a, b| a.event_id.cmp(&b.event_id));
        assert_eq!(expected_agent_rows.len(), 2);

        let mut backend_agent_rows = store
            .query_execution_baselines(None, &agent_range)
            .await
            .unwrap();
        backend_agent_rows.sort_by(|a, b| a.event_id.cmp(&b.event_id));
        assert_eq!(backend_agent_rows, expected_agent_rows);

        let mut mem_agent_rows = mem_store
            .query_execution_baselines(None, &agent_range)
            .await
            .unwrap();
        mem_agent_rows.sort_by(|a, b| a.event_id.cmp(&b.event_id));
        assert_eq!(mem_agent_rows, expected_agent_rows);
    }

    // Reproject a fresh batch of events (distinct event_ids not previously passed to
    // `store.ingest_events`) so `reproject_events` exercises `insert_execution_baselines`
    // against the backend store and retains full `?agent=` filtering parity.
    let reproject_ts = parity_ts + Duration::minutes(10);
    let mut reproject_events =
        make_baseline_parity_events(repo_a, repo_b, agent_a, agent_b, reproject_ts);
    for ev in &mut reproject_events {
        ev.event_id = format!("reproj-{}", ev.event_id);
    }
    let backend_ingestion = TelemetryIngestionService::new(store.clone());
    backend_ingestion
        .reproject_events(&reproject_events)
        .await
        .unwrap();
    mem_ingest
        .reproject_events(&reproject_events)
        .await
        .unwrap();

    let mut expected_reproject_rows = project_execution_baselines(&reproject_events);
    expected_reproject_rows.sort_by(|a, b| a.event_id.cmp(&b.event_id));
    assert_eq!(expected_reproject_rows.len(), 4);

    for (target_agent, expected_cmd_groups, expected_ci_check_groups, expected_ci_run_groups) in [
        (agent_a, 2usize, 0usize, 0usize),
        (agent_b, 0usize, 1usize, 1usize),
    ] {
        let reproject_agent_range = TimeRangeQuery {
            agent: Some(target_agent.to_string()),
            from: Some(reproject_ts),
            ..Default::default()
        };
        let mut expected_for_agent: Vec<ExecutionBaselineRecord> = expected_reproject_rows
            .iter()
            .filter(|r| r.agent == target_agent)
            .cloned()
            .collect();
        expected_for_agent.sort_by(|a, b| a.event_id.cmp(&b.event_id));
        assert_eq!(expected_for_agent.len(), 2);

        let mut backend_reproj_rows = store
            .query_execution_baselines(None, &reproject_agent_range)
            .await
            .unwrap();
        backend_reproj_rows.sort_by(|a, b| a.event_id.cmp(&b.event_id));
        assert_eq!(backend_reproj_rows, expected_for_agent);

        let mut mem_reproj_rows = mem_store
            .query_execution_baselines(None, &reproject_agent_range)
            .await
            .unwrap();
        mem_reproj_rows.sort_by(|a, b| a.event_id.cmp(&b.event_id));
        assert_eq!(mem_reproj_rows, expected_for_agent);

        let backend_cmd_for_agent = backend_service
            .query_command_baselines(
                &reproject_agent_range,
                &CommandBaselineFilter::default(),
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        let mem_cmd_for_agent = mem_service
            .query_command_baselines(
                &reproject_agent_range,
                &CommandBaselineFilter::default(),
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(backend_cmd_for_agent, mem_cmd_for_agent);
        assert_eq!(backend_cmd_for_agent.groups.len(), expected_cmd_groups);

        let backend_ci_for_agent = backend_service
            .query_ci_baselines(
                &reproject_agent_range,
                &CiBaselineFilter::default(),
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        let mem_ci_for_agent = mem_service
            .query_ci_baselines(
                &reproject_agent_range,
                &CiBaselineFilter::default(),
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(backend_ci_for_agent, mem_ci_for_agent);
        assert_eq!(backend_ci_for_agent.groups.len(), expected_ci_check_groups);

        let backend_ci_run_for_agent = backend_service
            .query_ci_baselines(
                &reproject_agent_range,
                &CiBaselineFilter {
                    source: Some("ci_run".to_string()),
                    ..Default::default()
                },
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        let mem_ci_run_for_agent = mem_service
            .query_ci_baselines(
                &reproject_agent_range,
                &CiBaselineFilter {
                    source: Some("ci_run".to_string()),
                    ..Default::default()
                },
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(backend_ci_run_for_agent, mem_ci_run_for_agent);
        assert_eq!(
            backend_ci_run_for_agent.groups.len(),
            expected_ci_run_groups
        );
    }

    // -------------------------------------------------------------------------
    // 9. delete_issue_lifecycle scoping, atomic participant cleanup, and idempotency
    // -------------------------------------------------------------------------
    assert!(!store.delete_issue_lifecycle(repo_a, 9999).await.unwrap());

    let purge_a = make_lifecycle(repo_a, 99, IssueLifecycleStatus::Merged, None, t4);
    let keep_b = make_lifecycle(repo_b, 99, IssueLifecycleStatus::Open, None, t4);
    store.upsert_issue_lifecycle(&purge_a).await.unwrap();
    store.upsert_issue_lifecycle(&keep_b).await.unwrap();
    store
        .upsert_issue_participants(&[
            IssueParticipantRecord {
                repo: repo_a.to_string(),
                issue_number: 99,
                issue_trace_id: compute_issue_trace_id(repo_a, 99),
                agent: agent_a.to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: t3,
                last_seen_at: t4,
            },
            IssueParticipantRecord {
                repo: repo_a.to_string(),
                issue_number: 99,
                issue_trace_id: compute_issue_trace_id(repo_a, 99),
                agent: agent_b.to_string(),
                role: AgentIssueRole::Reviewer,
                first_seen_at: t3,
                last_seen_at: t4,
            },
            IssueParticipantRecord {
                repo: repo_b.to_string(),
                issue_number: 99,
                issue_trace_id: compute_issue_trace_id(repo_b, 99),
                agent: agent_a.to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: t3,
                last_seen_at: t4,
            },
        ])
        .await
        .unwrap();

    assert!(store.delete_issue_lifecycle(repo_a, 99).await.unwrap());
    assert!(
        store
            .get_issue_lifecycle(repo_a, 99)
            .await
            .unwrap()
            .is_none()
    );
    // Deleting the same row again returns false (idempotent).
    assert!(!store.delete_issue_lifecycle(repo_a, 99).await.unwrap());
    // Same issue_number in another repo and other issues in repo_a remain untouched.
    assert!(
        store
            .get_issue_lifecycle(repo_b, 99)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .get_issue_lifecycle(repo_a, 10)
            .await
            .unwrap()
            .is_some()
    );
    let remaining_repo_a = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    repo: Some(repo_a.to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .unwrap();
    assert!(remaining_repo_a.issues.iter().all(|i| i.issue_number != 99));

    // All issue_participants rows for (repo_a, 99) are atomically deleted, while
    // (repo_b, 99) and other repo_a issues remain untouched.
    let remaining_participants_a = store
        .list_issue_participants(
            &TimeRangeQuery {
                repo: Some(repo_a.to_string()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    assert!(
        remaining_participants_a
            .iter()
            .all(|p| p.issue_number != 99)
    );
    assert!(
        remaining_participants_a
            .iter()
            .any(|p| p.issue_number == 10)
    );
    let remaining_participants_b = store
        .list_issue_participants(
            &TimeRangeQuery {
                repo: Some(repo_b.to_string()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    assert!(
        remaining_participants_b
            .iter()
            .any(|p| p.issue_number == 99)
    );

    // Deleting an issue with only issue_participants rows (no issue_lifecycles row)
    // removes the participants and returns true on first call, false on repeat.
    store
        .upsert_issue_participants(&[IssueParticipantRecord {
            repo: repo_a.to_string(),
            issue_number: 100,
            issue_trace_id: compute_issue_trace_id(repo_a, 100),
            agent: agent_a.to_string(),
            role: AgentIssueRole::Author,
            first_seen_at: t3,
            last_seen_at: t4,
        }])
        .await
        .unwrap();
    assert!(store.delete_issue_lifecycle(repo_a, 100).await.unwrap());
    assert!(!store.delete_issue_lifecycle(repo_a, 100).await.unwrap());
    let after_participant_only = store
        .list_issue_participants(
            &TimeRangeQuery {
                repo: Some(repo_a.to_string()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    assert!(after_participant_only.iter().all(|p| p.issue_number != 100));

    // -------------------------------------------------------------------------
    // 10. Effective recency COALESCE(merged_at, closed_at, updated_at) ordering,
    //     time-window filtering, and keyset pagination
    // -------------------------------------------------------------------------
    let recency_repo = "octo/recency-order";
    let r_t1 = dt("2026-12-01T10:00:00Z");
    let r_t2 = dt("2026-12-02T10:00:00Z");
    let r_t3 = dt("2026-12-03T10:00:00Z");
    let r_t4 = dt("2026-12-04T10:00:00Z");
    let r_reconcile_now = dt("2026-12-13T10:00:00Z");

    // Older merged issue whose `updated_at` was bumped by a later reconciliation sweep.
    let mut older_merged_bumped = make_lifecycle(
        recency_repo,
        501,
        IssueLifecycleStatus::Merged,
        Some(agent_a),
        r_reconcile_now,
    );
    older_merged_bumped.merged_at = Some(r_t1);
    older_merged_bumped.closed_at = Some(r_t1);

    // Closed (unmerged) issue at r_t2 with bumped `updated_at`.
    let mut closed_issue = make_lifecycle(
        recency_repo,
        502,
        IssueLifecycleStatus::Closed,
        Some(agent_a),
        r_reconcile_now,
    );
    closed_issue.merged_at = None;
    closed_issue.closed_at = Some(r_t2);

    // Active issue with no merged_at/closed_at whose `updated_at` is r_t3.
    let mut active_issue = make_lifecycle(
        recency_repo,
        503,
        IssueLifecycleStatus::InProgress,
        Some(agent_a),
        r_t3,
    );
    active_issue.merged_at = None;
    active_issue.closed_at = None;

    // Most recently merged issue at r_t4 (earlier `updated_at` than r_reconcile_now).
    let mut newest_merged = make_lifecycle(
        recency_repo,
        504,
        IssueLifecycleStatus::Merged,
        Some(agent_a),
        r_t4,
    );
    newest_merged.merged_at = Some(r_t4);
    newest_merged.closed_at = Some(r_t4);

    for lc in [
        &older_merged_bumped,
        &closed_issue,
        &active_issue,
        &newest_merged,
    ] {
        store.upsert_issue_lifecycle(lc).await.unwrap();
    }

    // Paginate 1 item per page to validate keyset cursor encoding/decoding on effective recency.
    let mut ordered = Vec::new();
    let mut rec_cursor = None;
    loop {
        let page = store
            .list_issue_lifecycles(
                &IssuesQuery {
                    range: TimeRangeQuery {
                        repo: Some(recency_repo.to_string()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &PaginationQuery {
                    limit: Some(1),
                    cursor: rec_cursor,
                },
            )
            .await
            .unwrap();
        for item in page.issues {
            ordered.push(item.issue_number);
        }
        rec_cursor = page.next_cursor;
        if rec_cursor.is_none() {
            break;
        }
    }
    assert_eq!(ordered, vec![504, 503, 502, 501]);

    // Time-window [r_t2, r_t3] must match #503 (updated_at=r_t3) and #502 (closed_at=r_t2),
    // excluding #501 even though its `updated_at` is r_reconcile_now.
    let windowed = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    repo: Some(recency_repo.to_string()),
                    from: Some(r_t2),
                    to: Some(r_t3),
                    ..Default::default()
                },
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .unwrap();
    let windowed_nums: Vec<u64> = windowed.issues.iter().map(|i| i.issue_number).collect();
    assert_eq!(windowed_nums, vec![503, 502]);

    // -------------------------------------------------------------------------
    // 10b. Multi-status filtering on list_issue_lifecycles (ADR 0018 Section 3.4)
    // -------------------------------------------------------------------------
    let status_repo = "octo/status-filter-parity";
    let status_agent_a = "octo-agent-status-a[bot]";
    let status_agent_b = "octo-agent-status-b[bot]";
    let sf_t1 = dt("2026-12-12T10:00:00Z");
    let sf_t2 = dt("2026-12-12T11:00:00Z");
    let sf_t3 = dt("2026-12-12T12:00:00Z");
    let sf_t4 = dt("2026-12-12T13:00:00Z");

    for lc in [
        make_lifecycle(
            status_repo,
            601,
            IssueLifecycleStatus::InProgress,
            Some(status_agent_a),
            sf_t1,
        ),
        make_lifecycle(
            status_repo,
            602,
            IssueLifecycleStatus::AwaitingReview,
            Some(status_agent_a),
            sf_t2,
        ),
        make_lifecycle(
            status_repo,
            603,
            IssueLifecycleStatus::Escalated,
            Some(status_agent_b),
            sf_t3,
        ),
        make_lifecycle(
            status_repo,
            604,
            IssueLifecycleStatus::Merged,
            Some(status_agent_b),
            sf_t4,
        ),
    ] {
        store.upsert_issue_lifecycle(&lc).await.unwrap();
    }
    store
        .upsert_issue_participants(&[
            IssueParticipantRecord {
                repo: status_repo.to_string(),
                issue_number: 601,
                issue_trace_id: compute_issue_trace_id(status_repo, 601),
                agent: status_agent_a.to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: sf_t1,
                last_seen_at: sf_t1,
            },
            IssueParticipantRecord {
                repo: status_repo.to_string(),
                issue_number: 602,
                issue_trace_id: compute_issue_trace_id(status_repo, 602),
                agent: status_agent_a.to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: sf_t2,
                last_seen_at: sf_t2,
            },
            IssueParticipantRecord {
                repo: status_repo.to_string(),
                issue_number: 602,
                issue_trace_id: compute_issue_trace_id(status_repo, 602),
                agent: status_agent_b.to_string(),
                role: AgentIssueRole::Reviewer,
                first_seen_at: sf_t2,
                last_seen_at: sf_t2,
            },
            IssueParticipantRecord {
                repo: status_repo.to_string(),
                issue_number: 603,
                issue_trace_id: compute_issue_trace_id(status_repo, 603),
                agent: status_agent_b.to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: sf_t3,
                last_seen_at: sf_t3,
            },
        ])
        .await
        .unwrap();

    // Single status filter backwards compatibility.
    let single_escalated = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    repo: Some(status_repo.to_string()),
                    ..Default::default()
                },
                statuses: vec![IssueLifecycleStatus::Escalated],
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        single_escalated
            .issues
            .iter()
            .map(|i| i.issue_number)
            .collect::<Vec<_>>(),
        vec![603]
    );

    // Multi-status + duplicate tokens + cursor pagination (limit=1).
    let in_flight_q = IssuesQuery {
        range: TimeRangeQuery {
            repo: Some(status_repo.to_string()),
            ..Default::default()
        },
        statuses: vec![
            IssueLifecycleStatus::InProgress,
            IssueLifecycleStatus::AwaitingReview,
            IssueLifecycleStatus::InProgress,
        ],
        ..Default::default()
    };
    let mut in_flight_nums = Vec::new();
    let mut sf_cursor = None;
    loop {
        let page = store
            .list_issue_lifecycles(
                &in_flight_q,
                &PaginationQuery {
                    limit: Some(1),
                    cursor: sf_cursor,
                },
            )
            .await
            .unwrap();
        in_flight_nums.extend(page.issues.iter().map(|i| i.issue_number));
        sf_cursor = page.next_cursor;
        if sf_cursor.is_none() {
            break;
        }
    }
    assert_eq!(in_flight_nums, vec![602, 601]);

    // Multi-status combined with agent + role + time range.
    let combined = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    repo: Some(status_repo.to_string()),
                    agent: Some(status_agent_b.to_string()),
                    from: Some(sf_t2),
                    to: Some(sf_t3),
                },
                statuses: vec![
                    IssueLifecycleStatus::AwaitingReview,
                    IssueLifecycleStatus::Escalated,
                ],
                role: Some(AgentRoleFilter::Reviewer),
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        combined
            .issues
            .iter()
            .map(|i| i.issue_number)
            .collect::<Vec<_>>(),
        vec![602]
    );

    // -------------------------------------------------------------------------
    // 11. agent_fleet_state projection parity across SQLite/PostgreSQL direct
    //     ingest, TelemetryIngestionService wrapping the backend, in-memory
    //     TelemetryIngestionService, and fabrica-core::project_fleet_states
    // -------------------------------------------------------------------------
    Box::pin(run_fleet_projection_parity_suite(store.clone())).await;
    list_events_for_work_items_chunks_large_filter_sets_and_deduplicates_rows(store.as_ref()).await;
}

async fn list_events_for_work_items_chunks_large_filter_sets_and_deduplicates_rows(
    store: &dyn TelemetryStore,
) {
    let repo = "octo/chunk";
    let to = dt("2026-12-11T18:00:00Z");
    let make_ev = |id, issue, offset| {
        let mut record = make_event(
            id,
            events::COPILOT_COMPLETED,
            repo,
            "agent-a[bot]",
            to + Duration::seconds(offset),
            Some(issue),
            Some(Stage::Implementation),
        );
        record.pr_number = Some(1000 + issue);
        record
    };
    store
        .ingest_events(&[
            make_ev("chunk-hit-250", 250, 0),
            make_ev("chunk-hit-1", 1, 0),
            make_ev("chunk-unrelated", 9999, -20),
            make_ev("chunk-earlier", 249, -10),
            make_ev("chunk-later", 1, 1),
        ])
        .await
        .expect("ingest events");

    // PR 1001 matches in the first 200 keys, then issue 1 matches the same row again.
    let mut filters: Vec<_> = (1001..=1250)
        .map(|pr_number| EventWorkItemFilter::Pr {
            repo: repo.to_string(),
            pr_number,
        })
        .collect();
    filters.push(EventWorkItemFilter::Issue {
        repo: repo.to_string(),
        issue_number: 1,
    });
    let rows = store
        .list_events_for_work_items(&[events::COPILOT_COMPLETED], &filters, Some(to))
        .await
        .expect("chunked query");
    let ids: Vec<_> = rows.iter().map(|ev| ev.record.event_id.as_str()).collect();
    assert_eq!(ids, ["chunk-earlier", "chunk-hit-250", "chunk-hit-1"]);
}

#[allow(clippy::too_many_arguments)]
fn make_fleet_heartbeat_record(
    event_id: &str,
    repo: &str,
    agent: &str,
    run_id: &str,
    reported_state: RunnerState,
    stage: Option<Stage>,
    stage_started_at: Option<DateTime<Utc>>,
    issue_number: Option<u64>,
    issue_trace_id: Option<String>,
    active_issue_count: u32,
    last_error: Option<String>,
    ts: DateTime<Utc>,
) -> LogRecord {
    let corr = CorrelationContext {
        agent: agent.to_string(),
        repo: repo.to_string(),
        run_id: run_id.to_string(),
        stage: stage.map(Into::into),
        issue_number,
        issue_trace_id,
        ..Default::default()
    };
    let hb = RunnerHeartbeatFields {
        state: reported_state,
        runner_version: "0.2.0".to_string(),
        revision: None,
        host_profile: sample_host_profile(),
        stage_started_at,
        model: Some("gemini-4-neon".to_string()),
        active_issue_count,
        polling_interval_seconds: 60,
        heartbeat_interval_seconds: 30,
        max_active_backlog_items: Some(4),
        last_error,
    };
    let mut rec = LogRecord::new(
        LogLevel::Info,
        events::RUNNER_HEARTBEAT,
        &corr,
        ts,
        fields_from_serialize(&hb),
    );
    rec.event_id = event_id.to_string();
    rec
}

fn make_fleet_stopped_record(
    event_id: &str,
    repo: &str,
    agent: &str,
    run_id: &str,
    ts: DateTime<Utc>,
) -> LogRecord {
    let corr = CorrelationContext {
        agent: agent.to_string(),
        repo: repo.to_string(),
        run_id: run_id.to_string(),
        ..Default::default()
    };
    let stopped = RunnerStoppedFields {
        reason: RunnerStopReason::Signal,
        exit_code: 0,
        uptime_ms: 120_000,
    };
    let mut rec = LogRecord::new(
        LogLevel::Info,
        events::RUNNER_STOPPED,
        &corr,
        ts,
        fields_from_serialize(&stopped),
    );
    rec.event_id = event_id.to_string();
    rec
}

async fn ingest_fleet_batches<S: TelemetryStore + 'static>(
    store: &Arc<S>,
    mem_store: &Arc<InMemoryTelemetryStore>,
    direct_repo: &str,
    svc_repo: &str,
    batches: &[Vec<LogRecord>],
) {
    let backend_svc = TelemetryIngestionService::new(store.clone());
    let mem_svc = TelemetryIngestionService::new(mem_store.clone());

    for (batch_idx, batch) in batches.iter().enumerate() {
        let direct_batch: Vec<LogRecord> = batch
            .iter()
            .map(|r| {
                let mut cloned = r.clone();
                cloned.repo = direct_repo.to_string();
                cloned.event_id = format!("direct-{batch_idx}-{}", r.event_id);
                cloned
            })
            .collect();
        let svc_batch: Vec<LogRecord> = batch
            .iter()
            .map(|r| {
                let mut cloned = r.clone();
                cloned.repo = svc_repo.to_string();
                cloned.event_id = format!("svc-{batch_idx}-{}", r.event_id);
                cloned
            })
            .collect();

        store.ingest_events(&direct_batch).await.unwrap();
        backend_svc
            .ingest_events(IngestEventsRequest {
                events: svc_batch.clone(),
            })
            .await
            .unwrap();
        mem_svc
            .ingest_events(IngestEventsRequest { events: svc_batch })
            .await
            .unwrap();
    }
}

async fn assert_fleet_parity<S: TelemetryStore + 'static>(
    store: &Arc<S>,
    mem_store: &Arc<InMemoryTelemetryStore>,
    direct_repo: &str,
    svc_repo: &str,
    agent: &str,
) -> AgentFleetStateRecord {
    let mut direct = store
        .get_fleet_state(direct_repo, agent)
        .await
        .unwrap()
        .expect("direct backend fleet state");
    let backend_svc = store
        .get_fleet_state(svc_repo, agent)
        .await
        .unwrap()
        .expect("service backend fleet state");
    let mem = mem_store
        .get_fleet_state(svc_repo, agent)
        .await
        .unwrap()
        .expect("in-memory fleet state");

    assert_eq!(
        backend_svc, mem,
        "TelemetryIngestionService over backend must match in-memory store for {agent}"
    );
    // Normalize repo (and repo-derived issue_trace_id when issue_number is set) to compare direct vs svc.
    direct.repo = svc_repo.to_string();
    if let Some(n) = direct.issue_number
        && direct.issue_trace_id.as_deref() == Some(compute_issue_trace_id(direct_repo, n).as_str())
    {
        direct.issue_trace_id = Some(compute_issue_trace_id(svc_repo, n));
    }
    assert_eq!(
        direct, mem,
        "direct backend ingest_events projection must match in-memory store for {agent}"
    );
    mem
}

async fn run_fleet_projection_parity_suite<S: TelemetryStore + 'static>(store: Arc<S>) {
    let mem_store = Arc::new(InMemoryTelemetryStore::default());
    let direct_repo = "octo/fleet-parity-direct";
    let svc_repo = "octo/fleet-parity-svc";
    let base_ts = dt("2026-12-13T14:00:00Z");

    // Scenario A: Active heartbeat with missing issue_trace_id + oversized multiline last_error
    // followed by non-active heartbeat carrying stage_started_at -> stage_started_at cleared.
    let agent_hb = "fleet-parity-hb[bot]";
    let raw_err = format!(
        "panic:\n  {}\n  stack",
        "e".repeat(MAX_HEARTBEAT_ERROR_BYTES + 32)
    );
    let mut hb_active = make_fleet_heartbeat_record(
        "fp-hb-1",
        svc_repo,
        agent_hb,
        "run-1",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(base_ts - Duration::seconds(20)),
        Some(284),
        None,
        2,
        Some(raw_err.clone()),
        base_ts,
    );
    hb_active.fields.insert(
        "revision".into(),
        serde_json::json!({
            "build_sha": "aaaaaaaaaaaa",
            "mode": "auto",
            "observation": {
                "default_branch_sha": "b".repeat(40),
                "observed_at": base_ts,
                "previous_mismatch_at": base_ts - Duration::seconds(60),
                "restart_pending": false
            }
        }),
    );
    ingest_fleet_batches(
        &store,
        &mem_store,
        direct_repo,
        svc_repo,
        &[vec![hb_active.clone()]],
    )
    .await;
    let active_state =
        assert_fleet_parity(&store, &mem_store, direct_repo, svc_repo, agent_hb).await;
    assert_eq!(active_state.max_active_backlog_items, Some(4));
    assert_eq!(
        active_state.revision.as_ref().unwrap().build_sha.as_deref(),
        Some("aaaaaaaaaaaa")
    );
    assert_eq!(
        active_state.issue_trace_id,
        Some(compute_issue_trace_id(svc_repo, 284))
    );
    assert_eq!(
        active_state.stage_started_at,
        Some(base_ts - Duration::seconds(20))
    );
    assert_eq!(
        active_state.last_error,
        Some(truncate_error_for_heartbeat(&raw_err))
    );
    assert_eq!(
        project_fleet_states(&[hb_active]),
        vec![active_state.clone()]
    );

    let hb_idle = make_fleet_heartbeat_record(
        "fp-hb-2",
        svc_repo,
        agent_hb,
        "run-1",
        RunnerState::Idle,
        None,
        Some(base_ts),
        None,
        None,
        0,
        None,
        base_ts + Duration::seconds(10),
    );
    ingest_fleet_batches(&store, &mem_store, direct_repo, svc_repo, &[vec![hb_idle]]).await;
    let idle_state = assert_fleet_parity(&store, &mem_store, direct_repo, svc_repo, agent_hb).await;
    assert_eq!(idle_state.stage_started_at, None);
    assert_eq!(idle_state.reported_state, RunnerState::Idle);
    assert!(idle_state.revision.is_none());

    // Scenario B: Takeover grace window across separate batches (previously bypassed on SQLite/PG),
    // followed by takeover strictly past RUN_TAKEOVER_GRACE_SECONDS.
    let agent_grace = "fleet-parity-grace[bot]";
    let grace_run2 = make_fleet_heartbeat_record(
        "fp-grace-run2",
        svc_repo,
        agent_grace,
        "run-2",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(base_ts),
        Some(285),
        None,
        1,
        None,
        base_ts,
    );
    let grace_overlap_same_ts = make_fleet_heartbeat_record(
        "fp-grace-overlap-same",
        svc_repo,
        agent_grace,
        "run-1",
        RunnerState::Idle,
        None,
        None,
        None,
        None,
        0,
        None,
        base_ts,
    );
    let grace_overlap_in_window = make_fleet_heartbeat_record(
        "fp-grace-overlap-window",
        svc_repo,
        agent_grace,
        "run-1",
        RunnerState::Idle,
        None,
        None,
        None,
        None,
        0,
        None,
        base_ts + Duration::seconds(RUN_TAKEOVER_GRACE_SECONDS),
    );
    ingest_fleet_batches(
        &store,
        &mem_store,
        direct_repo,
        svc_repo,
        &[
            vec![grace_run2],
            vec![grace_overlap_same_ts],
            vec![grace_overlap_in_window],
        ],
    )
    .await;
    let grace_held =
        assert_fleet_parity(&store, &mem_store, direct_repo, svc_repo, agent_grace).await;
    assert_eq!(grace_held.run_id, "run-2");
    assert_eq!(grace_held.reported_state, RunnerState::Active);
    assert_eq!(grace_held.last_seen_at, base_ts);

    let grace_takeover = make_fleet_heartbeat_record(
        "fp-grace-takeover",
        svc_repo,
        agent_grace,
        "run-3",
        RunnerState::Idle,
        None,
        None,
        None,
        None,
        0,
        None,
        base_ts + Duration::seconds(RUN_TAKEOVER_GRACE_SECONDS + 1),
    );
    ingest_fleet_batches(
        &store,
        &mem_store,
        direct_repo,
        svc_repo,
        &[vec![grace_takeover]],
    )
    .await;
    let grace_after =
        assert_fleet_parity(&store, &mem_store, direct_repo, svc_repo, agent_grace).await;
    assert_eq!(grace_after.run_id, "run-3");
    assert_eq!(grace_after.reported_state, RunnerState::Idle);
    assert_eq!(
        grace_after.last_seen_at,
        base_ts + Duration::seconds(RUN_TAKEOVER_GRACE_SECONDS + 1)
    );

    // Scenario C: Single reversed-order batch within grace window stays arrival-order independent.
    let agent_reversed = "fleet-parity-reversed[bot]";
    let rev_later = make_fleet_heartbeat_record(
        "fp-rev-later",
        svc_repo,
        agent_reversed,
        "run-1",
        RunnerState::Idle,
        None,
        None,
        None,
        None,
        0,
        None,
        base_ts + Duration::seconds(3),
    );
    let rev_earlier = make_fleet_heartbeat_record(
        "fp-rev-earlier",
        svc_repo,
        agent_reversed,
        "run-2",
        RunnerState::Active,
        Some(Stage::Review),
        Some(base_ts),
        Some(286),
        None,
        1,
        None,
        base_ts,
    );
    ingest_fleet_batches(
        &store,
        &mem_store,
        direct_repo,
        svc_repo,
        &[vec![rev_later.clone(), rev_earlier.clone()]],
    )
    .await;
    let rev_state =
        assert_fleet_parity(&store, &mem_store, direct_repo, svc_repo, agent_reversed).await;
    assert_eq!(rev_state.run_id, "run-2");
    assert_eq!(rev_state.last_seen_at, base_ts);
    assert_eq!(
        project_fleet_states(&[rev_later, rev_earlier]),
        vec![rev_state]
    );

    // Scenario D: runner.stopped transitions, out-of-order same-run & different-run stops,
    // overlapping different-run stops inside vs. past RUN_TAKEOVER_GRACE_SECONDS,
    // simultaneous already-stopped tie-breaks, and same-timestamp non-resurrection.
    let agent_stop = "fleet-parity-stop[bot]";
    let stop_hb_ts = base_ts + Duration::seconds(30);
    let stop_hb = make_fleet_heartbeat_record(
        "fp-stop-hb",
        svc_repo,
        agent_stop,
        "run-10",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(base_ts),
        Some(287),
        None,
        3,
        None,
        stop_hb_ts,
    );
    let stale_same_run_stop = make_fleet_stopped_record(
        "fp-stop-stale-same-run",
        svc_repo,
        agent_stop,
        "run-10",
        base_ts + Duration::seconds(10),
    );
    let stale_other_run_stop = make_fleet_stopped_record(
        "fp-stop-stale-other-run",
        svc_repo,
        agent_stop,
        "run-09",
        base_ts + Duration::seconds(20),
    );
    // Overlapping different-run stops at t0, +1ms, and exact +RUN_TAKEOVER_GRACE_SECONDS
    // must be ignored so a draining old process cannot mark a restarted active run Offline.
    let overlap_same_ts_stop = make_fleet_stopped_record(
        "fp-stop-overlap-same-ts",
        svc_repo,
        agent_stop,
        "run-09",
        stop_hb_ts,
    );
    let overlap_1ms_stop = make_fleet_stopped_record(
        "fp-stop-overlap-1ms",
        svc_repo,
        agent_stop,
        "run-09",
        stop_hb_ts + Duration::milliseconds(1),
    );
    let overlap_grace_edge_stop = make_fleet_stopped_record(
        "fp-stop-overlap-grace-edge",
        svc_repo,
        agent_stop,
        "run-11",
        stop_hb_ts + Duration::seconds(RUN_TAKEOVER_GRACE_SECONDS),
    );
    ingest_fleet_batches(
        &store,
        &mem_store,
        direct_repo,
        svc_repo,
        &[
            vec![stop_hb],
            vec![stale_same_run_stop, stale_other_run_stop],
            vec![overlap_same_ts_stop],
            vec![overlap_1ms_stop],
            vec![overlap_grace_edge_stop],
        ],
    )
    .await;
    let still_active =
        assert_fleet_parity(&store, &mem_store, direct_repo, svc_repo, agent_stop).await;
    assert_eq!(still_active.stopped_at, None);
    assert_eq!(still_active.active_issue_count, 3);
    assert_eq!(still_active.run_id, "run-10");
    assert_eq!(still_active.stage, Some(Stage::Implementation.into()));
    assert_eq!(still_active.last_seen_at, stop_hb_ts);

    // Different-run runner.stopped strictly past RUN_TAKEOVER_GRACE_SECONDS transitions state,
    // resetting active_issue_count = 0 AND updating run_id = "run-11".
    let newer_stop_ts = stop_hb_ts + Duration::seconds(RUN_TAKEOVER_GRACE_SECONDS + 1);
    let newer_stop = make_fleet_stopped_record(
        "fp-stop-newer",
        svc_repo,
        agent_stop,
        "run-11",
        newer_stop_ts,
    );
    // Same-timestamp heartbeat for same stopped run-11 must NOT resurrect.
    let same_ts_hb_same_run = make_fleet_heartbeat_record(
        "fp-stop-same-ts-hb",
        svc_repo,
        agent_stop,
        "run-11",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(newer_stop_ts),
        Some(287),
        None,
        1,
        None,
        newer_stop_ts,
    );
    // Simultaneous already-stopped lower run_id is ignored; higher run_id wins tie-break.
    let sim_stopped_lower = make_fleet_stopped_record(
        "fp-stop-sim-lower",
        svc_repo,
        agent_stop,
        "run-10",
        newer_stop_ts,
    );
    let sim_stopped_higher = make_fleet_stopped_record(
        "fp-stop-sim-higher",
        svc_repo,
        agent_stop,
        "run-12",
        newer_stop_ts,
    );
    ingest_fleet_batches(
        &store,
        &mem_store,
        direct_repo,
        svc_repo,
        &[
            vec![newer_stop],
            vec![same_ts_hb_same_run],
            vec![sim_stopped_lower],
        ],
    )
    .await;
    let stopped_state =
        assert_fleet_parity(&store, &mem_store, direct_repo, svc_repo, agent_stop).await;
    assert_eq!(stopped_state.run_id, "run-11");
    assert_eq!(stopped_state.active_issue_count, 0);
    assert_eq!(stopped_state.reported_state, RunnerState::Idle);
    assert_eq!(stopped_state.stage, None);
    assert_eq!(stopped_state.stage_started_at, None);
    assert_eq!(stopped_state.stopped_at, Some(newer_stop_ts));
    assert_eq!(stopped_state.runner_version, "0.2.0");

    ingest_fleet_batches(
        &store,
        &mem_store,
        direct_repo,
        svc_repo,
        &[vec![sim_stopped_higher]],
    )
    .await;
    let tie_broken_stopped =
        assert_fleet_parity(&store, &mem_store, direct_repo, svc_repo, agent_stop).await;
    assert_eq!(tie_broken_stopped.run_id, "run-12");
    assert_eq!(tie_broken_stopped.stopped_at, Some(newer_stop_ts));

    // Within-batch reversed-order overlapping stop from run-19 inside RUN_TAKEOVER_GRACE_SECONDS
    // is ignored, while a same-run stop inside the grace window is accepted immediately.
    let agent_same_run_stop = "fleet-parity-same-run-stop[bot]";
    let same_run_hb = make_fleet_heartbeat_record(
        "fp-same-run-hb",
        svc_repo,
        agent_same_run_stop,
        "run-20",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(base_ts),
        Some(288),
        None,
        1,
        None,
        stop_hb_ts,
    );
    let same_run_overlap_stop = make_fleet_stopped_record(
        "fp-same-run-overlap-stop",
        svc_repo,
        agent_same_run_stop,
        "run-19",
        stop_hb_ts + Duration::seconds(2),
    );
    ingest_fleet_batches(
        &store,
        &mem_store,
        direct_repo,
        svc_repo,
        &[vec![same_run_overlap_stop.clone(), same_run_hb.clone()]],
    )
    .await;
    let same_run_active = assert_fleet_parity(
        &store,
        &mem_store,
        direct_repo,
        svc_repo,
        agent_same_run_stop,
    )
    .await;
    assert_eq!(same_run_active.run_id, "run-20");
    assert_eq!(same_run_active.stopped_at, None);
    assert_eq!(same_run_active.active_issue_count, 1);
    assert_eq!(
        project_fleet_states(&[same_run_overlap_stop, same_run_hb]),
        vec![same_run_active]
    );

    let same_run_stop_ts = stop_hb_ts + Duration::seconds(1);
    let same_run_stop = make_fleet_stopped_record(
        "fp-same-run-stop",
        svc_repo,
        agent_same_run_stop,
        "run-20",
        same_run_stop_ts,
    );
    ingest_fleet_batches(
        &store,
        &mem_store,
        direct_repo,
        svc_repo,
        &[vec![same_run_stop]],
    )
    .await;
    let same_run_stopped = assert_fleet_parity(
        &store,
        &mem_store,
        direct_repo,
        svc_repo,
        agent_same_run_stop,
    )
    .await;
    assert_eq!(same_run_stopped.run_id, "run-20");
    assert_eq!(same_run_stopped.stopped_at, Some(same_run_stop_ts));
    assert_eq!(same_run_stopped.active_issue_count, 0);
    assert_eq!(same_run_stopped.stage, None);

    // Scenario E: First-seen runner.stopped uses placeholder runner_version="unknown" and unknown_host_profile().
    let agent_first_stop = "fleet-parity-first-stop[bot]";
    let first_stop = make_fleet_stopped_record(
        "fp-first-stop",
        svc_repo,
        agent_first_stop,
        "run-first",
        base_ts + Duration::seconds(50),
    );
    ingest_fleet_batches(
        &store,
        &mem_store,
        direct_repo,
        svc_repo,
        &[vec![first_stop.clone()]],
    )
    .await;
    let first_stop_state =
        assert_fleet_parity(&store, &mem_store, direct_repo, svc_repo, agent_first_stop).await;
    assert_eq!(first_stop_state.runner_version, UNKNOWN_RUNNER_VERSION);
    assert_eq!(first_stop_state.runner_version, "unknown");
    assert_eq!(first_stop_state.host_profile, unknown_host_profile());
    assert_eq!(first_stop_state.active_issue_count, 0);
    assert_eq!(first_stop_state.max_active_backlog_items, None);
    assert_eq!(
        first_stop_state.stopped_at,
        Some(base_ts + Duration::seconds(50))
    );
    assert_eq!(project_fleet_states(&[first_stop]), vec![first_stop_state]);

    // -------------------------------------------------------------------------
    // 12. list_events_for_work_items PR-number matching & cross-repo isolation
    // -------------------------------------------------------------------------
    let wi_repo_a = "octo/wi-alpha";
    let wi_repo_b = "octo/wi-beta";
    let mut pr_ev_a = make_event(
        "conf-wi-pr-a",
        events::PR_OPENED,
        wi_repo_a,
        "agent-wi-a[bot]",
        base_ts + Duration::seconds(60),
        None,
        Some(Stage::Implementation),
    );
    pr_ev_a.pr_number = Some(777);
    let mut pr_ev_b = make_event(
        "conf-wi-pr-b",
        events::PR_OPENED,
        wi_repo_b,
        "agent-wi-b[bot]",
        base_ts + Duration::seconds(65),
        None,
        Some(Stage::Implementation),
    );
    pr_ev_b.pr_number = Some(777);
    store.ingest_events(&[pr_ev_a, pr_ev_b]).await.unwrap();

    let pr_hits = store
        .list_events_for_work_items(
            &[events::PR_OPENED],
            &[EventWorkItemFilter::Pr {
                repo: wi_repo_a.to_string(),
                pr_number: 777,
            }],
            None,
        )
        .await
        .unwrap();
    assert_eq!(pr_hits.len(), 1);
    assert_eq!(pr_hits[0].record.event_id, "conf-wi-pr-a");
}

async fn run_conwip_capacity_conformance_suite<S: TelemetryStore + 'static>(store: Arc<S>) {
    let now = dt("2026-12-14T12:00:00Z");

    // 1. octo/alpha: conflicting live caps (agent-a cap=2 newer than agent-b cap=5),
    //    mixed-version runner (agent-legacy cap=None, agent-zero cap=Some(0)),
    //    over-capacity (3 active CONWIP > 2 cap), plus 1 escalated excluded from CONWIP.
    for (issue, status, owner) in [
        (1, IssueLifecycleStatus::InProgress, "agent-a[bot]"),
        (2, IssueLifecycleStatus::AwaitingReview, "agent-b[bot]"),
        (3, IssueLifecycleStatus::AwaitingHumanMerge, "agent-a[bot]"),
        (4, IssueLifecycleStatus::Escalated, "agent-b[bot]"),
    ] {
        let lc = make_lifecycle("octo/alpha", issue, status, Some(owner), now);
        store.upsert_issue_lifecycle(&lc).await.unwrap();
    }

    let mut hb_a = make_fleet_heartbeat_record(
        "conwip-hb-a",
        "octo/alpha",
        "agent-a[bot]",
        "run-a",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(now - Duration::seconds(30)),
        Some(1),
        None,
        1,
        None,
        now - Duration::seconds(10),
    );
    hb_a.fields
        .insert("max_active_backlog_items".to_string(), json!(2));

    let mut hb_b = make_fleet_heartbeat_record(
        "conwip-hb-b",
        "octo/alpha",
        "agent-b[bot]",
        "run-b",
        RunnerState::Active,
        Some(Stage::Review),
        Some(now - Duration::seconds(40)),
        Some(2),
        None,
        1,
        None,
        now - Duration::seconds(20),
    );
    hb_b.fields
        .insert("max_active_backlog_items".to_string(), json!(5));

    let mut hb_legacy = make_fleet_heartbeat_record(
        "conwip-hb-legacy",
        "octo/alpha",
        "agent-legacy[bot]",
        "run-legacy",
        RunnerState::Idle,
        None,
        None,
        None,
        None,
        0,
        None,
        now - Duration::seconds(5),
    );
    hb_legacy.fields.remove("max_active_backlog_items");

    let mut hb_zero = make_fleet_heartbeat_record(
        "conwip-hb-zero",
        "octo/alpha",
        "agent-zero[bot]",
        "run-zero",
        RunnerState::Idle,
        None,
        None,
        None,
        None,
        0,
        None,
        now - Duration::seconds(3),
    );
    hb_zero
        .fields
        .insert("max_active_backlog_items".to_string(), json!(0));

    // 2. octo/beta: active lifecycle with stopped runner preserving cap=4 via offline fallback
    //    (cap_conflict must be false on offline-only fallback).
    let lc_beta = make_lifecycle(
        "octo/beta",
        10,
        IssueLifecycleStatus::AwaitingHumanMerge,
        Some("agent-c[bot]"),
        now,
    );
    store.upsert_issue_lifecycle(&lc_beta).await.unwrap();

    let mut hb_c = make_fleet_heartbeat_record(
        "conwip-hb-c",
        "octo/beta",
        "agent-c[bot]",
        "run-c",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(now - Duration::seconds(300)),
        Some(10),
        None,
        1,
        None,
        now - Duration::seconds(200),
    );
    hb_c.fields
        .insert("max_active_backlog_items".to_string(), json!(4));
    let stop_c = make_fleet_stopped_record(
        "conwip-stop-c",
        "octo/beta",
        "agent-c[bot]",
        "run-c",
        now - Duration::seconds(180),
    );

    // 3. octo/gamma: live older runner (no cap) with active_issue_count=1 and no lifecycles
    //    => fleet fallback sets active_conwip=1, max_active_backlog_items=None (partial aggregate).
    let mut hb_gamma = make_fleet_heartbeat_record(
        "conwip-hb-gamma",
        "octo/gamma",
        "agent-g[bot]",
        "run-g",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(now - Duration::seconds(20)),
        Some(20),
        None,
        1,
        None,
        now - Duration::seconds(5),
    );
    hb_gamma.fields.remove("max_active_backlog_items");

    store
        .ingest_events(&[hb_a, hb_b, hb_legacy, hb_zero, hb_c, stop_c, hb_gamma])
        .await
        .unwrap();

    // Verify stopped runner preserved max_active_backlog_items = Some(4) in the backend store.
    let stopped_c = store
        .get_fleet_state("octo/beta", "agent-c[bot]")
        .await
        .unwrap()
        .expect("stopped beta row");
    assert_eq!(stopped_c.max_active_backlog_items, Some(4));
    assert!(stopped_c.stopped_at.is_some());

    let kpis = KpisQueryService::new(store.clone());

    // All-repo summary: partial cap (2 of 3 repos capped -> aggregate cap is None).
    let all = kpis
        .get_kpis_summary(&TimeRangeQuery::default(), now)
        .await
        .unwrap();
    assert_eq!(all.conwip_capacity.repos_total, 3);
    assert_eq!(all.conwip_capacity.repos_with_cap, 2);
    assert_eq!(all.conwip_capacity.max_active_backlog_items, None);
    assert!(!all.conwip_capacity.over_capacity);
    assert_eq!(all.conwip_capacity.active_conwip, 5);
    assert_eq!(all.conwip_capacity.in_flight_count, 3);
    assert_eq!(all.conwip_capacity.awaiting_human_merge_count, 2);
    assert_eq!(all.conwip_capacity.escalated_count, 1);
    assert_eq!(
        all.conwip_capacity.repos,
        vec![
            RepoConwipCapacity {
                repo: "octo/alpha".to_string(),
                active_conwip: 3,
                in_flight_count: 2,
                awaiting_human_merge_count: 1,
                escalated_count: 1,
                max_active_backlog_items: Some(2),
                cap_conflict: true,
                over_capacity: true,
            },
            RepoConwipCapacity {
                repo: "octo/beta".to_string(),
                active_conwip: 1,
                in_flight_count: 0,
                awaiting_human_merge_count: 1,
                escalated_count: 0,
                max_active_backlog_items: Some(4),
                cap_conflict: false,
                over_capacity: false,
            },
            RepoConwipCapacity {
                repo: "octo/gamma".to_string(),
                active_conwip: 1,
                in_flight_count: 1,
                awaiting_human_merge_count: 0,
                escalated_count: 0,
                max_active_backlog_items: None,
                cap_conflict: false,
                over_capacity: false,
            },
        ]
    );

    // Single-repo + ?agent= ignores ?agent= for conwip_capacity while keeping active_conwip scoped.
    let alpha_agent_b = kpis
        .get_kpis_summary(
            &TimeRangeQuery {
                repo: Some("octo/alpha".to_string()),
                agent: Some("agent-b[bot]".to_string()),
                ..Default::default()
            },
            now,
        )
        .await
        .unwrap();
    assert_eq!(alpha_agent_b.active_conwip, 1);
    assert_eq!(alpha_agent_b.conwip_capacity.active_conwip, 3);
    assert_eq!(
        alpha_agent_b.conwip_capacity.max_active_backlog_items,
        Some(2)
    );
    assert!(alpha_agent_b.conwip_capacity.over_capacity);
}

/// Multi-backend conformance suite for ADR 0018 §3.3 Option A additive Rework phase-wait
/// sub-totals: verifies SQLite and PostgreSQL persistence (`upsert`, `get`, `batch`, `list`)
/// and `KpisQueryService` aggregation across both persisted rows and pre-migration fallback rows.
async fn run_option_a_phase_rework_conformance_suite<S: TelemetryStore + 'static>(store: Arc<S>) {
    let now = dt("2026-12-14T12:00:00Z");

    // 1. Persisted post-migration merged lifecycle with rework split across all 3 buckets.
    // lead = 1_800_000 (triage 120k, backlog 180k, active 720k [rework 240k],
    // ci 360k [rework 120k], review 240k [rework 60k], human 60k, unattributed 120k; rework = 420k).
    let mut lc_persisted = make_lifecycle(
        "octo/alpha",
        371,
        IssueLifecycleStatus::Merged,
        Some("agent-a[bot]"),
        dt("2026-12-14T10:30:00Z"),
    );
    lc_persisted.issue_created_at = Some(dt("2026-12-14T10:00:00Z"));
    lc_persisted.first_claimed_at = Some(dt("2026-12-14T10:05:00Z"));
    lc_persisted.merged_at = Some(dt("2026-12-14T10:30:00Z"));
    lc_persisted.closed_at = Some(dt("2026-12-14T10:30:00Z"));
    lc_persisted.lead_time_ms = Some(1_800_000);
    lc_persisted.cycle_time_ms = Some(1_500_000);
    lc_persisted.pre_claim_triage_wait_ms = 120_000;
    lc_persisted.pre_claim_backlog_wait_ms = 180_000;
    lc_persisted.active_agent_execution_ms = 720_000;
    lc_persisted.remote_ci_wait_ms = 360_000;
    lc_persisted.peer_review_queue_wait_ms = 240_000;
    lc_persisted.human_wait_ms = 60_000;
    lc_persisted.unattributed_gap_ms = 120_000;
    lc_persisted.rework_ms = 420_000;
    lc_persisted.rework_active_agent_execution_ms = 100_000;
    lc_persisted.rework_remote_ci_wait_ms = 50_000;
    lc_persisted.rework_peer_review_queue_wait_ms = 25_000;
    lc_persisted.rework_rounds = 1;
    store.upsert_issue_lifecycle(&lc_persisted).await.unwrap();

    // Verify ON CONFLICT DO UPDATE updates all three rework_*_ms columns cleanly.
    lc_persisted.rework_active_agent_execution_ms = 240_000;
    lc_persisted.rework_remote_ci_wait_ms = 120_000;
    lc_persisted.rework_peer_review_queue_wait_ms = 60_000;
    store.upsert_issue_lifecycle(&lc_persisted).await.unwrap();

    let fetched = store
        .get_issue_lifecycle("octo/alpha", 371)
        .await
        .unwrap()
        .expect("persisted lifecycle present");
    assert_eq!(fetched.rework_active_agent_execution_ms, 240_000);
    assert_eq!(fetched.rework_remote_ci_wait_ms, 120_000);
    assert_eq!(fetched.rework_peer_review_queue_wait_ms, 60_000);

    let batch = store
        .get_issue_lifecycles_batch(&[("octo/alpha".to_string(), 371)])
        .await
        .unwrap();
    let batch_entry = batch
        .get(&("octo/alpha".to_string(), 371))
        .expect("batch lifecycle present");
    assert_eq!(batch_entry.rework_active_agent_execution_ms, 240_000);
    assert_eq!(batch_entry.rework_remote_ci_wait_ms, 120_000);
    assert_eq!(batch_entry.rework_peer_review_queue_wait_ms, 60_000);

    let listed = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    repo: Some("octo/alpha".to_string()),
                    ..Default::default()
                },
                statuses: vec![IssueLifecycleStatus::Merged],
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .unwrap();
    assert_eq!(listed.issues.len(), 1);
    assert_eq!(listed.issues[0].rework_active_agent_execution_ms, 240_000);
    assert_eq!(listed.issues[0].rework_remote_ci_wait_ms, 120_000);
    assert_eq!(listed.issues[0].rework_peer_review_queue_wait_ms, 60_000);

    // 2. Pre-migration merged lifecycle (`rework_ms > 0`, all three `rework_*_ms == 0`) with
    // underlying runner events so `KpisQueryService` falls back to `resolve_lifecycle_phases`.
    // Timeline: created 11:00, claimed 11:05 (backlog 300k), merged 11:30 (lead 1_800_000, cycle 1_500_000).
    // First-pass: impl 11:05..11:10 (300k), ci 11:10..11:13 (180k), review_q 11:13..11:15 (120k).
    // Backward loop at 11:16 (request_changes): feedback 11:17..11:20 (180k), ci 11:20..11:22 (120k),
    // review_q 11:22..11:23 (60k). Remaining post-claim = unattributed 540k.
    // Raw totals: active=480k, ci=300k, review=180k, human=0, unattributed=540k, rework=360k.
    let mut lc_premigration = make_lifecycle(
        "octo/alpha",
        372,
        IssueLifecycleStatus::Merged,
        Some("agent-a[bot]"),
        dt("2026-12-14T11:30:00Z"),
    );
    lc_premigration.issue_created_at = Some(dt("2026-12-14T11:00:00Z"));
    lc_premigration.triage_completed_at = None;
    lc_premigration.first_claimed_at = Some(dt("2026-12-14T11:05:00Z"));
    lc_premigration.merged_at = Some(dt("2026-12-14T11:30:00Z"));
    lc_premigration.closed_at = Some(dt("2026-12-14T11:30:00Z"));
    lc_premigration.lead_time_ms = Some(1_800_000);
    lc_premigration.cycle_time_ms = Some(1_500_000);
    lc_premigration.pre_claim_triage_wait_ms = 0;
    lc_premigration.pre_claim_backlog_wait_ms = 300_000;
    lc_premigration.active_agent_execution_ms = 480_000;
    lc_premigration.remote_ci_wait_ms = 300_000;
    lc_premigration.peer_review_queue_wait_ms = 180_000;
    lc_premigration.human_wait_ms = 0;
    lc_premigration.unattributed_gap_ms = 540_000;
    lc_premigration.rework_ms = 360_000;
    lc_premigration.rework_active_agent_execution_ms = 0;
    lc_premigration.rework_remote_ci_wait_ms = 0;
    lc_premigration.rework_peer_review_queue_wait_ms = 0;
    lc_premigration.rework_rounds = 1;
    store
        .upsert_issue_lifecycle(&lc_premigration)
        .await
        .unwrap();

    let mut ev_claim = make_event(
        "opt-a-372-claim",
        events::WORK_CLAIMED,
        "octo/alpha",
        "agent-a[bot]",
        dt("2026-12-14T11:05:00Z"),
        Some(372),
        Some(Stage::Implementation),
    );
    ev_claim.pr_number = Some(472);

    let mut ev_impl = make_event(
        "opt-a-372-impl",
        events::COPILOT_COMPLETED,
        "octo/alpha",
        "agent-a[bot]",
        dt("2026-12-14T11:10:00Z"),
        Some(372),
        Some(Stage::Implementation),
    );
    ev_impl
        .fields
        .insert("duration_ms".to_string(), json!(300_000u64));

    let mut ev_ci1 = make_event(
        "opt-a-372-ci1",
        events::CI_RUN_COMPLETED,
        "octo/alpha",
        "agent-a[bot]",
        dt("2026-12-14T11:13:00Z"),
        Some(372),
        Some(Stage::Implementation),
    );
    ev_ci1
        .fields
        .insert("wait_ms".to_string(), json!(180_000u64));

    let mut ev_rq1 = make_event(
        "opt-a-372-rq1",
        events::WORK_CLAIMED,
        "octo/alpha",
        "agent-b[bot]",
        dt("2026-12-14T11:15:00Z"),
        Some(372),
        Some(Stage::Review),
    );
    ev_rq1.fields.insert("tier".to_string(), json!(2));
    ev_rq1.fields.insert("target_type".to_string(), json!("pr"));
    ev_rq1
        .fields
        .insert("queue_wait_ms".to_string(), json!(120_000u64));

    let mut ev_rev = make_event(
        "opt-a-372-rev",
        events::REVIEW_SUBMITTED,
        "octo/alpha",
        "agent-b[bot]",
        dt("2026-12-14T11:16:00Z"),
        Some(372),
        Some(Stage::Review),
    );
    ev_rev
        .fields
        .insert("verdict".to_string(), json!("request_changes"));

    let mut ev_fb = make_event(
        "opt-a-372-fb",
        events::COPILOT_COMPLETED,
        "octo/alpha",
        "agent-a[bot]",
        dt("2026-12-14T11:20:00Z"),
        Some(372),
        Some(Stage::Feedback),
    );
    ev_fb
        .fields
        .insert("duration_ms".to_string(), json!(180_000u64));

    let mut ev_ci2 = make_event(
        "opt-a-372-ci2",
        events::CI_RUN_COMPLETED,
        "octo/alpha",
        "agent-a[bot]",
        dt("2026-12-14T11:22:00Z"),
        Some(372),
        Some(Stage::Feedback),
    );
    ev_ci2
        .fields
        .insert("wait_ms".to_string(), json!(120_000u64));

    let mut ev_rq2 = make_event(
        "opt-a-372-rq2",
        events::WORK_CLAIMED,
        "octo/alpha",
        "agent-b[bot]",
        dt("2026-12-14T11:23:00Z"),
        Some(372),
        Some(Stage::Review),
    );
    ev_rq2.fields.insert("tier".to_string(), json!(2));
    ev_rq2.fields.insert("target_type".to_string(), json!("pr"));
    ev_rq2
        .fields
        .insert("queue_wait_ms".to_string(), json!(60_000u64));

    store
        .ingest_events(&[
            ev_claim, ev_impl, ev_ci1, ev_rq1, ev_rev, ev_fb, ev_ci2, ev_rq2,
        ])
        .await
        .unwrap();

    let kpis = KpisQueryService::new(store.clone());
    let summary = kpis
        .get_kpis_summary(&TimeRangeQuery::default(), now)
        .await
        .unwrap();
    let pb = &summary.phase_breakdown;

    // Raw 8 fields remain completely unchanged across the 2-issue cohort:
    // active=[720k, 480k]->600k, ci=[360k, 300k]->330k, review=[240k, 180k]->210k, rework=[420k, 360k]->390k
    assert_eq!(pb.active_agent_execution_ms.count, 2);
    assert!((pb.active_agent_execution_ms.mean_ms.unwrap() - 600_000.0).abs() < 1e-6);
    assert!((pb.remote_ci_wait_ms.mean_ms.unwrap() - 330_000.0).abs() < 1e-6);
    assert!((pb.peer_review_queue_wait_ms.mean_ms.unwrap() - 210_000.0).abs() < 1e-6);
    assert!((pb.rework_ms.mean_ms.unwrap() - 390_000.0).abs() < 1e-6);

    // Additive Option A sub-totals:
    // rework_active=[240k, 180k]->210k, rework_ci=[120k, 120k]->120k, rework_review=[60k, 60k]->60k
    assert_eq!(pb.rework_active_agent_execution_ms.count, 2);
    assert!((pb.rework_active_agent_execution_ms.mean_ms.unwrap() - 210_000.0).abs() < 1e-6);
    assert!((pb.rework_remote_ci_wait_ms.mean_ms.unwrap() - 120_000.0).abs() < 1e-6);
    assert!((pb.rework_peer_review_queue_wait_ms.mean_ms.unwrap() - 60_000.0).abs() < 1e-6);

    // first_pass_active=[480k, 300k]->390k, first_pass_ci=[240k, 180k]->210k, first_pass_review=[180k, 120k]->150k
    assert_eq!(pb.first_pass_active_agent_execution_ms.count, 2);
    assert!((pb.first_pass_active_agent_execution_ms.mean_ms.unwrap() - 390_000.0).abs() < 1e-6);
    assert!((pb.first_pass_remote_ci_wait_ms.mean_ms.unwrap() - 210_000.0).abs() < 1e-6);
    assert!((pb.first_pass_peer_review_queue_wait_ms.mean_ms.unwrap() - 150_000.0).abs() < 1e-6);

    // Exact Option A identities:
    let rework_sub_sum = pb.rework_active_agent_execution_ms.mean_ms.unwrap()
        + pb.rework_remote_ci_wait_ms.mean_ms.unwrap()
        + pb.rework_peer_review_queue_wait_ms.mean_ms.unwrap();
    assert!((rework_sub_sum - pb.rework_ms.mean_ms.unwrap()).abs() < 1e-6);

    let eight_bucket_mean_sum = pb.pre_claim_triage_wait_ms.mean_ms.unwrap()
        + pb.pre_claim_backlog_wait_ms.mean_ms.unwrap()
        + pb.first_pass_active_agent_execution_ms.mean_ms.unwrap()
        + pb.first_pass_remote_ci_wait_ms.mean_ms.unwrap()
        + pb.first_pass_peer_review_queue_wait_ms.mean_ms.unwrap()
        + pb.rework_ms.mean_ms.unwrap()
        + pb.human_wait_ms.mean_ms.unwrap()
        + pb.unattributed_gap_ms.mean_ms.unwrap();
    assert!((eight_bucket_mean_sum - summary.lead_time_ms.mean_ms.unwrap()).abs() < 1e-6);

    // Simulate an upgrade after the topology projection was already completed.
    let mut completed = topology_unit(372, now);
    completed.repo.clone_from(&lc_premigration.repo);
    completed
        .unit_key
        .clone_from(&lc_premigration.issue_trace_id);
    store
        .replace_unit_topology_projection(&completed, None)
        .await
        .unwrap();
    let (client, server) = serve_timeline(axum::Router::new()).await;
    let reconciler = fabrica_telemetry::GitHubTimelineReconciler::new(
        store.clone(),
        client,
        fabrica_telemetry::ReconcilerConfig::default(),
    );
    reconciler.backfill_topology(now, None).await.unwrap();
    server.abort();
    let stale =
        fabrica_core::telemetry_api::TopologyWrite::ReworkOnly(Box::new(lc_premigration.clone()));
    let mut unavailable = lc_premigration.clone();
    unavailable.rework_unavailable = true;
    assert!(
        !store
            .write_unit_topology_projection(&completed, Some(&unavailable), stale)
            .await
            .unwrap()
    );
    lc_premigration.rework_active_agent_execution_ms = 180_000;
    lc_premigration.rework_remote_ci_wait_ms = 120_000;
    lc_premigration.rework_peer_review_queue_wait_ms = 60_000;
    assert_eq!(
        store.get_issue_lifecycle("octo/alpha", 372).await.unwrap(),
        Some(lc_premigration)
    );
    let page = store
        .query_topology_projections(&TopologyQuery::default(), 10)
        .await
        .unwrap();
    assert_eq!(page.units, [completed]);
    assert_eq!(
        store.list_topology_backfill_units(None, 10).await.unwrap(),
        Vec::new()
    );

    let guarded = Arc::new(NoIssueReplay(store));
    let kpis = KpisQueryService::new(guarded);
    for _ in 0..2 {
        let after = kpis
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();
        assert_eq!(after.phase_breakdown, *pb);
    }
}

struct NoIssueReplay<S: ?Sized>(Arc<S>);

impl<S: TelemetryStore + ?Sized> TelemetryStore for NoIssueReplay<S> {
    fabrica_core::delegate_telemetry_store!(
        self => self.0, except: [get_issue_events, get_issue_github_timeline]
    );

    fn get_issue_events<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        panic!("unexpected runner replay after backfill")
    }

    fn get_issue_github_timeline<'a>(
        &'a self,
        _: &'a str,
        _: u64,
    ) -> BoxFuture<'a, Result<Vec<StoredGitHubTimelineEvent>, TelemetryStoreError>> {
        panic!("unexpected GitHub timeline replay after backfill")
    }
}

struct ProjectionCountingStore<S> {
    inner: Arc<S>,
    get_fleet_state_calls: std::sync::atomic::AtomicUsize,
    upsert_fleet_state_calls: std::sync::atomic::AtomicUsize,
    insert_execution_baselines_calls: std::sync::atomic::AtomicUsize,
    upsert_issue_participants_calls: std::sync::atomic::AtomicUsize,
}

impl<S> ProjectionCountingStore<S> {
    fn new(inner: Arc<S>) -> Self {
        Self {
            inner,
            get_fleet_state_calls: std::sync::atomic::AtomicUsize::new(0),
            upsert_fleet_state_calls: std::sync::atomic::AtomicUsize::new(0),
            insert_execution_baselines_calls: std::sync::atomic::AtomicUsize::new(0),
            upsert_issue_participants_calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn counts(&self) -> (usize, usize, usize, usize) {
        use std::sync::atomic::Ordering::SeqCst;
        (
            self.get_fleet_state_calls.load(SeqCst),
            self.upsert_fleet_state_calls.load(SeqCst),
            self.insert_execution_baselines_calls.load(SeqCst),
            self.upsert_issue_participants_calls.load(SeqCst),
        )
    }
}

impl<S: TelemetryStore> TelemetryStore for ProjectionCountingStore<S> {
    fabrica_core::delegate_telemetry_store!(
        self => self.inner,
        except: [
            get_fleet_state,
            upsert_fleet_state,
            upsert_issue_participants,
            insert_execution_baselines,
        ]
    );

    fn get_fleet_state<'a>(
        &'a self,
        repo: &'a str,
        agent: &'a str,
    ) -> BoxFuture<'a, Result<Option<AgentFleetStateRecord>, TelemetryStoreError>> {
        self.get_fleet_state_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.get_fleet_state(repo, agent)
    }

    fn upsert_fleet_state<'a>(
        &'a self,
        state: &'a AgentFleetStateRecord,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
        self.upsert_fleet_state_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.upsert_fleet_state(state)
    }

    fn upsert_issue_participants<'a>(
        &'a self,
        participants: &'a [IssueParticipantRecord],
    ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
        self.upsert_issue_participants_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.upsert_issue_participants(participants)
    }

    fn insert_execution_baselines<'a>(
        &'a self,
        baselines: &'a [ExecutionBaselineRecord],
    ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
        self.insert_execution_baselines_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.insert_execution_baselines(baselines)
    }
}

/// Multi-backend conformance suite verifying atomic `ingest_events` projection reporting,
/// zero redundant post-ingest DB writes via `TelemetryIngestionService`, accurate SSE
/// `fleet.updated` `seq` watermarks, and non-regression under interleaved same-timestamp
/// heartbeat/stop and higher-`run_id` ingestion.
async fn run_atomic_projection_conformance_suite<S: TelemetryStore + 'static>(store: Arc<S>) {
    let base_ts = dt("2026-12-14T13:00:00Z");
    let repo = "octo/atomic-proj";

    // 1. Direct store.ingest_events reports projections_applied == true and updated_fleet_states.
    let direct_hb1 = make_fleet_heartbeat_record(
        "ap-direct-hb1",
        repo,
        "agent-direct[bot]",
        "run-1",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(base_ts),
        Some(346),
        None,
        1,
        None,
        base_ts,
    );
    let direct_hb2 = make_fleet_heartbeat_record(
        "ap-direct-hb2",
        repo,
        "agent-direct[bot]",
        "run-1",
        RunnerState::Idle,
        None,
        None,
        None,
        None,
        0,
        None,
        base_ts + Duration::seconds(15),
    );
    let direct_outcome = store
        .ingest_events(&[direct_hb1, direct_hb2])
        .await
        .unwrap();
    assert!(direct_outcome.projections_applied);
    let expected_direct_seq = direct_outcome
        .accepted_event_seqs
        .iter()
        .map(|(_, seq)| *seq)
        .max();
    assert_eq!(direct_outcome.updated_fleet_states.len(), 1);
    assert_eq!(
        direct_outcome.updated_fleet_states[0].1,
        expected_direct_seq
    );
    assert_eq!(
        direct_outcome.updated_fleet_states[0].0.reported_state,
        RunnerState::Idle
    );

    // Out-of-order stale heartbeat does not change fleet state -> empty updated_fleet_states.
    let stale_direct = make_fleet_heartbeat_record(
        "ap-direct-stale",
        repo,
        "agent-direct[bot]",
        "run-1",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(base_ts),
        Some(346),
        None,
        1,
        None,
        base_ts + Duration::seconds(5),
    );
    let stale_outcome = store.ingest_events(&[stale_direct]).await.unwrap();
    assert!(stale_outcome.projections_applied);
    assert_eq!(stale_outcome.updated_fleet_states, Vec::new());

    // 2. TelemetryIngestionService skips all redundant post-ingest projection DB calls and
    //    publishes SSE fleet.updated directly from stored.updated_fleet_states.
    let counted = Arc::new(ProjectionCountingStore::new(store.clone()));
    let hub = TelemetryEventHub::new();
    let mut rx = hub.subscribe();
    let svc = TelemetryIngestionService::new(counted.clone()).with_event_hub(hub);

    let sse_hb1 = make_fleet_heartbeat_record(
        "ap-sse-hb1",
        repo,
        "agent-sse[bot]",
        "run-1",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(base_ts),
        Some(346),
        None,
        1,
        None,
        base_ts,
    );
    let sse_hb2 = make_fleet_heartbeat_record(
        "ap-sse-hb2",
        repo,
        "agent-sse[bot]",
        "run-1",
        RunnerState::Idle,
        None,
        None,
        None,
        None,
        0,
        None,
        base_ts + Duration::seconds(20),
    );
    let mut sse_cmd = make_event(
        "ap-sse-cmd",
        events::COMMAND_COMPLETED,
        repo,
        "agent-sse[bot]",
        base_ts + Duration::seconds(10),
        Some(346),
        Some(Stage::Implementation),
    );
    sse_cmd
        .fields
        .insert("command_fingerprint".to_string(), json!("cmd:ap-sse"));
    sse_cmd
        .fields
        .insert("cache_state".to_string(), json!("warm"));
    sse_cmd
        .fields
        .insert("host_profile".to_string(), json!(sample_host_profile()));
    sse_cmd
        .fields
        .insert("branch_context".to_string(), json!("pr"));
    sse_cmd
        .fields
        .insert(event_fields::DURATION_MS.to_string(), json!(900u64));
    sse_cmd.fields.insert("exit_code".to_string(), json!(0i32));

    let sse_claim = make_event(
        "ap-sse-claim",
        events::WORK_CLAIMED,
        repo,
        "agent-sse[bot]",
        base_ts + Duration::seconds(5),
        Some(346),
        Some(Stage::Implementation),
    );

    let svc_batch = vec![sse_hb1, sse_cmd, sse_claim, sse_hb2];
    let resp = svc
        .ingest_events(IngestEventsRequest {
            events: svc_batch.clone(),
        })
        .await
        .unwrap();
    assert_eq!(resp.accepted, 4);
    assert_eq!(
        counted.counts(),
        (0, 0, 0, 0),
        "atomic backend must not execute redundant post-ingest projection queries"
    );

    let mut last_hb_seq = None;
    let mut fleet_updates = Vec::new();
    while let Ok(notif) = rx.try_recv() {
        match notif {
            StreamNotification::TelemetryEvent(ev) => {
                if ev.record.event_id == "ap-sse-hb2" {
                    last_hb_seq = Some(ev.seq);
                }
            }
            StreamNotification::FleetUpdated { seq, view } => {
                fleet_updates.push((seq, view));
            }
            StreamNotification::LifecycleUpdated { .. } => {}
            StreamNotification::FleetResyncRequired { .. } => panic!("unexpected Fleet resync"),
        }
    }
    assert!(last_hb_seq.is_some());
    assert_eq!(fleet_updates.len(), 1);
    assert_eq!(fleet_updates[0].0, last_hb_seq);
    assert_eq!(fleet_updates[0].1.agent, "agent-sse[bot]");
    assert_eq!(fleet_updates[0].1.stage, None);
    assert_eq!(fleet_updates[0].1.active_issue_count, 0);
    assert_eq!(
        fleet_updates[0].1.last_seen_at,
        base_ts + Duration::seconds(20)
    );

    // Verify all three projections were persisted atomically by the backend.
    let persisted_fleet = store
        .get_fleet_state(repo, "agent-sse[bot]")
        .await
        .unwrap()
        .expect("fleet state persisted atomically");
    assert_eq!(persisted_fleet.reported_state, RunnerState::Idle);
    let persisted_baselines = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("command")),
            &TimeRangeQuery {
                repo: Some(repo.to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(persisted_baselines.len(), 1);
    let persisted_participants = store
        .list_issue_participants(
            &TimeRangeQuery {
                repo: Some(repo.to_string()),
                ..Default::default()
            },
            Some(AgentIssueRole::Author),
        )
        .await
        .unwrap();
    assert_eq!(persisted_participants.len(), 1);
    assert_eq!(persisted_participants[0].issue_number, 346);

    // 3. Interleaved same-timestamp heartbeat/stop and higher-run_id tie-breaks across
    //    independent service instances (no shared agent_locks) do not regress or resurrect.
    let svc_replica_a = TelemetryIngestionService::new(counted.clone());
    let svc_replica_b = TelemetryIngestionService::new(counted.clone());
    let same_ts = base_ts + Duration::seconds(60);

    let race_hb = make_fleet_heartbeat_record(
        "ap-race-hb",
        repo,
        "agent-race-stop[bot]",
        "run-1",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(same_ts),
        Some(346),
        None,
        2,
        None,
        same_ts,
    );
    let race_stop = make_fleet_stopped_record(
        "ap-race-stop",
        repo,
        "agent-race-stop[bot]",
        "run-1",
        same_ts,
    );
    let (r1, r2) = tokio::join!(
        svc_replica_a.ingest_events(IngestEventsRequest {
            events: vec![race_hb],
        }),
        svc_replica_b.ingest_events(IngestEventsRequest {
            events: vec![race_stop],
        }),
    );
    r1.unwrap();
    r2.unwrap();
    let stopped_row = store
        .get_fleet_state(repo, "agent-race-stop[bot]")
        .await
        .unwrap()
        .expect("race stop row");
    assert_eq!(stopped_row.stopped_at, Some(same_ts));
    assert_eq!(stopped_row.active_issue_count, 0);

    let tie_hb1 = make_fleet_heartbeat_record(
        "ap-tie-hb1",
        repo,
        "agent-race-tie[bot]",
        "run-1",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(same_ts),
        Some(346),
        None,
        1,
        None,
        same_ts,
    );
    let tie_hb2 = make_fleet_heartbeat_record(
        "ap-tie-hb2",
        repo,
        "agent-race-tie[bot]",
        "run-2",
        RunnerState::Idle,
        None,
        None,
        None,
        None,
        0,
        None,
        same_ts,
    );
    let (t1, t2) = tokio::join!(
        svc_replica_a.ingest_events(IngestEventsRequest {
            events: vec![tie_hb1],
        }),
        svc_replica_b.ingest_events(IngestEventsRequest {
            events: vec![tie_hb2],
        }),
    );
    t1.unwrap();
    t2.unwrap();
    let tie_row = store
        .get_fleet_state(repo, "agent-race-tie[bot]")
        .await
        .unwrap()
        .expect("race tie row");
    assert_eq!(tie_row.run_id, "run-2");
    assert_eq!(tie_row.reported_state, RunnerState::Idle);
    assert_eq!(counted.counts(), (0, 0, 0, 0));

    // 4. Crash-recovery reproject_events remains functional and idempotent on atomic backends.
    svc.reproject_events(&svc_batch).await.unwrap();
    let (get_calls, upsert_calls, baseline_calls, participant_calls) = counted.counts();
    assert_eq!(get_calls, 1);
    assert_eq!(upsert_calls, 1);
    assert_eq!(baseline_calls, 1);
    assert_eq!(participant_calls, 1);
}

/// Multi-backend conformance suite for `TelemetryStore::list_merged_issue_throughput_records`
/// and `KpisQueryService::get_kpis_throughput` (ADR 0018 §3.2 / Issue #372).
async fn run_throughput_conformance_suite<S: TelemetryStore + 'static>(store: Arc<S>) {
    use fabrica_core::telemetry_api::{ThroughputBucketUnit, ThroughputQuery};

    // Window spans Mon 2026-12-07T06:00:00Z through Wed 2026-12-16T18:00:00Z (9.5 days).
    let from = dt("2026-12-07T06:00:00Z");
    let to = dt("2026-12-16T18:00:00Z");

    // #101: outside [from, to] in leading boundary day/week bucket (Dec 7 02:00Z < 06:00Z) -> excluded
    let lc_before = make_lifecycle(
        "octo/tp-a",
        101,
        IssueLifecycleStatus::Merged,
        Some("octo-agent-alejandro[bot]"),
        dt("2026-12-07T02:00:00Z"),
    );
    // #102: autonomous bot merge in leading partial day/week (Dec 7 10:00Z); legacy (no telemetry_events)
    let lc_auto_legacy = make_lifecycle(
        "octo/tp-a",
        102,
        IssueLifecycleStatus::Merged,
        Some("octo-agent-alejandro[bot]"),
        dt("2026-12-07T10:00:00Z"),
    );
    // #103: human merge via handoff_at on Dec 9 14:00Z in feature_delivery workflow
    let mut lc_human_handoff = make_lifecycle(
        "octo/tp-a",
        103,
        IssueLifecycleStatus::Merged,
        Some("fabrica-agent-1"),
        dt("2026-12-09T14:00:00Z"),
    );
    lc_human_handoff.handoff_at = Some(dt("2026-12-09T12:00:00Z"));
    lc_human_handoff.merged_by = Some("fabrica-agent-1".to_string());
    // #104: autonomous GH_TOKEN machine-user peer merge on Dec 9 16:00Z (merged_by != owner_agent,
    //       pr.merged event emitted just after `to` -> still autonomous)
    let mut lc_machine_peer = make_lifecycle(
        "octo/tp-b",
        104,
        IssueLifecycleStatus::Merged,
        Some("fabrica-agent-1"),
        dt("2026-12-09T16:00:00Z"),
    );
    lc_machine_peer.merged_by = Some("fabrica-agent-2".to_string());
    // #105: manual human merge on Dec 15 09:00Z in custom workflow `security_review`
    //       with merged_at = None, closed_at = Some(Dec 15 09:00Z) to exercise COALESCE(merged_at, closed_at, updated_at)
    let mut lc_human_custom_wf = make_lifecycle(
        "octo/tp-b",
        105,
        IssueLifecycleStatus::Merged,
        Some("octo-agent-beatriz[bot]"),
        dt("2026-12-15T09:00:00Z"),
    );
    lc_human_custom_wf.merged_at = None;
    lc_human_custom_wf.closed_at = Some(dt("2026-12-15T09:00:00Z"));
    lc_human_custom_wf.updated_at = dt("2026-12-18T00:00:00Z"); // outside [from, to] if COALESCE didn't prefer closed_at
    lc_human_custom_wf.merged_by = Some("maintainer-alice".to_string());
    // #106: non-merged status inside window -> strictly excluded
    let lc_in_progress = make_lifecycle(
        "octo/tp-a",
        106,
        IssueLifecycleStatus::InProgress,
        Some("octo-agent-alejandro[bot]"),
        dt("2026-12-10T10:00:00Z"),
    );
    // #107: outside [from, to] in trailing boundary day/week (Dec 16 20:00Z > 18:00Z) -> excluded
    let lc_after = make_lifecycle(
        "octo/tp-a",
        107,
        IssueLifecycleStatus::Merged,
        Some("octo-agent-alejandro[bot]"),
        dt("2026-12-16T20:00:00Z"),
    );

    for lc in [
        &lc_before,
        &lc_auto_legacy,
        &lc_human_handoff,
        &lc_machine_peer,
        &lc_human_custom_wf,
        &lc_in_progress,
        &lc_after,
    ] {
        store.upsert_issue_lifecycle(lc).await.unwrap();
    }

    // Participant roles: beatriz is Reviewer on #102 (excluded by author filter) and Author on #103 (included)
    store
        .upsert_issue_participants(&[
            IssueParticipantRecord {
                repo: "octo/tp-a".to_string(),
                issue_number: 102,
                issue_trace_id: lc_auto_legacy.issue_trace_id.clone(),
                agent: "octo-agent-beatriz[bot]".to_string(),
                role: AgentIssueRole::Reviewer,
                first_seen_at: dt("2026-12-07T09:00:00Z"),
                last_seen_at: dt("2026-12-07T09:30:00Z"),
            },
            IssueParticipantRecord {
                repo: "octo/tp-a".to_string(),
                issue_number: 103,
                issue_trace_id: lc_human_handoff.issue_trace_id.clone(),
                agent: "octo-agent-beatriz[bot]".to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: dt("2026-12-09T10:00:00Z"),
                last_seen_at: dt("2026-12-09T11:00:00Z"),
            },
        ])
        .await
        .unwrap();

    // Match complete (repo, issue) pairs, not reviewers or a cross-product of the keys.
    let authors = store
        .list_issue_authors_for_keys(&BTreeSet::from([
            ("octo/tp-a".to_string(), 102),
            ("octo/tp-a".to_string(), 103),
        ]))
        .await
        .unwrap();
    assert_eq!(authors.len(), 1);
    assert_eq!(authors[0].issue_number, 103);
    assert_eq!(authors[0].agent, "octo-agent-beatriz[bot]");
    assert_eq!(authors[0].last_seen_at, dt("2026-12-09T11:00:00Z"));
    let unmatched = store
        .list_issue_authors_for_keys(&BTreeSet::from([
            ("octo/tp-a".to_string(), 102),
            ("octo/tp-b".to_string(), 103),
        ]))
        .await
        .unwrap();
    assert_eq!(unmatched.len(), 0);

    let ev_103 = make_event(
        "tp-ev-103-merged",
        events::PR_MERGED,
        "octo/tp-a",
        "fabrica-agent-1",
        dt("2026-12-09T14:00:00Z"),
        Some(103),
        None,
    );
    let mut ev_104 = make_event(
        "tp-ev-104-merged",
        events::PR_MERGED,
        "octo/tp-b",
        "fabrica-agent-2",
        dt("2026-12-16T18:00:05Z"),
        Some(104),
        None,
    );
    ev_104.pr_number = Some(204);
    let mut ev_105_sec = make_event(
        "tp-ev-105-sec",
        events::WORK_CLAIMED,
        "octo/tp-b",
        "octo-agent-beatriz[bot]",
        dt("2026-12-15T08:00:00Z"),
        Some(105),
        Some(Stage::Implementation),
    );
    ev_105_sec.workflow = WorkflowId::new("security_review").unwrap();
    store
        .ingest_events(&[ev_103, ev_104, ev_105_sec])
        .await
        .unwrap();

    // Direct store contract verification: strict boundary clipping + COALESCE(merged_at, closed_at, updated_at)
    let raw = store
        .list_merged_issue_throughput_records(None, None, None, from, to)
        .await
        .unwrap();
    let raw_nums: Vec<u64> = raw.iter().map(|r| r.issue_number).collect();
    assert_eq!(raw_nums, vec![105, 104, 103, 102]);
    assert_eq!(raw[0].effective_merged_at, dt("2026-12-15T09:00:00Z"));

    let service = KpisQueryService::new(store.clone());

    // 1. Default bucket for 9.5d -> Day (10 contiguous zero-filled UTC days, exact 9.5d denominator)
    let daily = service
        .get_kpis_throughput(
            &ThroughputQuery {
                from: Some(from),
                to: Some(to),
                ..Default::default()
            },
            to,
        )
        .await
        .unwrap();
    assert_eq!(daily.bucket, ThroughputBucketUnit::Day);
    assert_eq!(daily.buckets.len(), 10);
    assert!(daily.buckets[0].is_partial);
    assert!(!daily.buckets[1].is_partial);
    assert!(daily.buckets[9].is_partial);
    // In-range: #102(auto), #103(human), #104(auto), #105(human) => 4 total (2 auto, 2 human)
    assert_eq!(daily.total_merged_prs, 4);
    assert_eq!(daily.total_autonomous_merged_prs, 2);
    assert_eq!(daily.total_human_merged_prs, 2);
    let summary = service
        .get_kpis_summary(
            &TimeRangeQuery {
                from: Some(from),
                to: Some(to),
                ..Default::default()
            },
            to,
        )
        .await
        .unwrap();
    assert_eq!(summary.merged_prs, daily.total_merged_prs);
    assert_eq!(summary.human_merged_prs, daily.total_human_merged_prs);
    assert!((daily.rate_per_bucket - (4.0 / 9.5)).abs() < 1e-9);
    // Dec 7 (idx 0): 1 auto; Dec 8 (idx 1): 0; Dec 9 (idx 2): 1 auto + 1 human; Dec 15 (idx 8): 1 human
    assert_eq!(daily.buckets[0].autonomous_merged_prs, 1);
    assert_eq!(daily.buckets[1].merged_prs, 0);
    assert_eq!(daily.buckets[2].merged_prs, 2);
    assert_eq!(daily.buckets[2].autonomous_merged_prs, 1);
    assert_eq!(daily.buckets[2].human_merged_prs, 1);
    assert_eq!(daily.buckets[8].human_merged_prs, 1);

    // 2. ISO 8601 Monday week buckets (Dec 7 Mon and Dec 14 Mon -> 2 partial weeks)
    let weekly = service
        .get_kpis_throughput(
            &ThroughputQuery {
                from: Some(from),
                to: Some(to),
                bucket: Some(ThroughputBucketUnit::Week),
                ..Default::default()
            },
            to,
        )
        .await
        .unwrap();
    assert_eq!(weekly.buckets.len(), 2);
    assert_eq!(weekly.buckets[0].bucket_start, dt("2026-12-07T00:00:00Z"));
    assert_eq!(weekly.buckets[0].bucket_end, dt("2026-12-14T00:00:00Z"));
    assert_eq!(weekly.buckets[0].merged_prs, 3);
    assert_eq!(weekly.buckets[1].bucket_start, dt("2026-12-14T00:00:00Z"));
    assert_eq!(weekly.buckets[1].merged_prs, 1);

    // 3. Repo filter (octo/tp-a -> #102 auto, #103 human)
    let repo_a = service
        .get_kpis_throughput(
            &ThroughputQuery {
                repo: Some("octo/tp-a".to_string()),
                from: Some(from),
                to: Some(to),
                ..Default::default()
            },
            to,
        )
        .await
        .unwrap();
    assert_eq!(repo_a.total_merged_prs, 2);
    assert_eq!(repo_a.total_autonomous_merged_prs, 1);
    assert_eq!(repo_a.total_human_merged_prs, 1);

    // 4. Author agent filter (beatriz -> #105 owner + #103 author participant; excludes #102 reviewer)
    let agent_b = service
        .get_kpis_throughput(
            &ThroughputQuery {
                agent: Some("octo-agent-beatriz[bot]".to_string()),
                from: Some(from),
                to: Some(to),
                ..Default::default()
            },
            to,
        )
        .await
        .unwrap();
    assert_eq!(agent_b.total_merged_prs, 2);
    assert_eq!(agent_b.total_human_merged_prs, 2);

    // 5. Workflow filter: feature_delivery includes legacy #102 + #103 + #104, excludes security_review #105
    let wf_default = service
        .get_kpis_throughput(
            &ThroughputQuery {
                workflow: Some(WorkflowId::feature_delivery()),
                from: Some(from),
                to: Some(to),
                ..Default::default()
            },
            to,
        )
        .await
        .unwrap();
    assert_eq!(wf_default.total_merged_prs, 3);
    assert_eq!(wf_default.total_autonomous_merged_prs, 2);
    assert_eq!(wf_default.total_human_merged_prs, 1);

    let wf_sec = service
        .get_kpis_throughput(
            &ThroughputQuery {
                workflow: Some(WorkflowId::new("security_review").unwrap()),
                from: Some(from),
                to: Some(to),
                ..Default::default()
            },
            to,
        )
        .await
        .unwrap();
    assert_eq!(wf_sec.total_merged_prs, 1);
    assert_eq!(wf_sec.total_human_merged_prs, 1);

    // 6. Compare merges of the same machine user's PRs in tp-b. Only the peer
    // merge (#104) has a pr.merged event, outside both the author and time filters.
    for (issue, merged_at, merger) in [
        (108, "2026-12-10T12:00:00Z", "  Fabrica-Agent-1 "),
        (109, "2026-12-11T12:00:00Z", "maintainer-alice"),
    ] {
        let mut lc = make_lifecycle(
            "octo/tp-b",
            issue,
            IssueLifecycleStatus::Merged,
            Some("fabrica-agent-1"),
            dt(merged_at),
        );
        lc.merged_by = Some(merger.to_string());
        store.upsert_issue_lifecycle(&lc).await.unwrap();
    }
    let range = TimeRangeQuery {
        repo: Some("octo/tp-b".to_string()),
        agent: Some("fabrica-agent-1".to_string()),
        from: Some(from),
        to: Some(to),
    };
    let summary = service.get_kpis_summary(&range, to).await.unwrap();
    let series = service
        .get_kpis_throughput(
            &ThroughputQuery {
                repo: range.repo,
                agent: range.agent,
                from: range.from,
                to: range.to,
                ..Default::default()
            },
            to,
        )
        .await
        .unwrap();
    assert_eq!(series.total_merged_prs, 3);
    assert_eq!(series.buckets[2].autonomous_merged_prs, 1); // #104 peer
    assert_eq!(series.buckets[3].autonomous_merged_prs, 1); // #108 owner
    assert_eq!(series.buckets[4].human_merged_prs, 1); // #109 manual, no handoff
    assert_eq!(series.total_merged_prs, summary.merged_prs);
    assert_eq!(series.total_human_merged_prs, summary.human_merged_prs);
    assert_eq!(
        series.total_autonomous_merged_prs,
        summary.merged_prs - summary.human_merged_prs
    );
    // Owner-only lifecycles (without issue_participants rows) match Author/Any, not Reviewer.
    for (role, expected) in [
        (Some(AgentRoleFilter::Any), 3usize),
        (Some(AgentRoleFilter::Author), 3usize),
        (Some(AgentRoleFilter::Reviewer), 0usize),
    ] {
        let listed = store
            .list_issue_lifecycles(
                &IssuesQuery {
                    range: TimeRangeQuery {
                        repo: Some("octo/tp-b".to_string()),
                        agent: Some("fabrica-agent-1".to_string()),
                        from: Some(from),
                        to: Some(to),
                    },
                    role,
                    ..Default::default()
                },
                &PaginationQuery::default(),
            )
            .await
            .unwrap();
        assert_eq!(listed.issues.len(), expected);
    }

    // 7. Overflow (> 366 buckets) and inverted range fail with Validation error
    assert!(matches!(
        service
            .get_kpis_throughput(
                &ThroughputQuery {
                    from: Some(dt("2026-11-01T00:00:00Z")),
                    to: Some(dt("2026-12-01T00:00:00Z")),
                    bucket: Some(ThroughputBucketUnit::Hour),
                    ..Default::default()
                },
                to,
            )
            .await
            .unwrap_err(),
        TelemetryStoreError::Validation(_)
    ));
    assert!(matches!(
        store
            .list_merged_issue_throughput_records(None, None, None, to, from)
            .await
            .unwrap_err(),
        TelemetryStoreError::Validation(_)
    ));
}

fn topology_unit(number: u64, at: DateTime<Utc>) -> UnitTopologyProjection {
    let agent = Some("author".to_owned());
    let model = Some(format!("model-{number}"));
    let loop_id = "review_feedback".to_owned();
    let end = at + Duration::seconds(1);
    UnitTopologyProjection {
        repo: "test/topology".into(),
        workflow: WorkflowId::default(),
        unit_key: compute_issue_trace_id("test/topology", number),
        issue_number: Some(number),
        has_runner_telemetry: true,
        stage_executions: vec![WorkflowStageExecutionRecord {
            visit_index: 1,
            node_id: "feedback".into(),
            stage: Some(Stage::Feedback.into()),
            agent: agent.clone(),
            model: model.clone(),
            pass_kind: SpanPassKind::BackwardLoop,
            loop_id: Some(loop_id.clone()),
            loop_cycle: Some(1),
            started_at: at,
            ended_at: end,
            wall_clock_ms: 1000,
            active_duration_ms: 600,
            ai_credits: 0.125,
        }],
        transitions: vec![WorkflowTransitionItem {
            transition_index: 1,
            from_node: "review".into(),
            to_node: "feedback".into(),
            edge_kind: TopologyEdgeKind::BackwardLoop,
            loop_id: Some(loop_id.clone()),
            loop_cycle: Some(1),
            agent: Some("peer".into()),
            model: None,
            occurred_at: at,
        }],
        loop_cycles: vec![WorkflowLoopCycleItem {
            loop_id,
            loop_kind: TopologyLoopKind::Backward,
            cycle_number: 1,
            trigger_node: "review".into(),
            return_node: "feedback".into(),
            agent,
            model,
            started_at: at,
            ended_at: end,
            wall_clock_ms: 1000,
            active_duration_ms: 600,
        }],
    }
}

async fn topology_conformance(store: &dyn TelemetryStore) {
    let at = dt("2026-12-14T12:00:00Z");
    let repo = "test/topology";
    let mut first = topology_unit(1, at);
    let second = topology_unit(2, at + Duration::minutes(1));
    let mut summary = make_lifecycle(repo, 1, IssueLifecycleStatus::Merged, None, at);
    store.upsert_issue_lifecycle(&summary).await.unwrap();
    let pending = store
        .list_topology_backfill_units(Some(repo), 1)
        .await
        .unwrap();
    assert_eq!(pending[0].unit_key, first.unit_key);
    summary.has_runner_telemetry = true;
    summary.human_wait_ms = 20;
    summary.pre_claim_human_wait_ms = 10;
    summary.first_pass_ms = 2000;
    summary.backward_loop_ms = 1000;
    summary.intra_phase_loop_ms = 50;
    summary.backward_loop_cycles = 1;
    summary.intra_phase_loop_cycles = 2;
    summary.loop_breakdown.push(IssueLoopSummary {
        loop_id: "review_feedback".into(),
        kind: TopologyLoopKind::Backward,
        cycles: 1,
        wall_clock_ms: 1000,
    });
    for _ in 0..2 {
        store
            .replace_unit_topology_projection(&first, Some(&summary))
            .await
            .unwrap();
    }
    assert_eq!(
        store.get_issue_lifecycle(repo, 1).await.unwrap().as_ref(),
        Some(&summary)
    );
    assert_eq!(
        store
            .get_issue_lifecycles_batch(&[(repo.into(), 1)])
            .await
            .unwrap()
            .values()
            .next(),
        Some(&summary)
    );
    assert_eq!(
        store
            .list_issue_lifecycles(&IssuesQuery::default(), &PaginationQuery::default())
            .await
            .unwrap()
            .issues,
        std::slice::from_ref(&summary)
    );
    store
        .replace_unit_topology_projection(&second, None)
        .await
        .unwrap();
    let mut empty = topology_unit(3, at);
    empty.has_runner_telemetry = false;
    empty.stage_executions.clear();
    empty.transitions.clear();
    empty.loop_cycles.clear();
    let untracked = make_lifecycle(repo, 3, IssueLifecycleStatus::Open, None, at);
    store
        .replace_unit_topology_projection(&empty, Some(&untracked))
        .await
        .unwrap();
    assert_eq!(
        store.list_topology_backfill_units(None, 10).await.unwrap(),
        Vec::new()
    );
    let mut query = TopologyQuery::default();
    query.range.repo = Some(repo.into());
    let observed = store.list_observed_workflows(&query.range).await.unwrap();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].observed_unit_count, 3);
    assert_eq!(observed[0].last_activity_at, second.loop_cycles[0].ended_at);
    let page = store.query_topology_projections(&query, 1).await.unwrap();
    assert_eq!(page.units, std::slice::from_ref(&second));
    assert!(page.truncated);
    assert_eq!(page.untracked_units_excluded, 1);
    let zero = store.query_topology_projections(&query, 0).await.unwrap();
    assert_eq!(zero.units, Vec::new());
    assert!(zero.truncated);
    assert_eq!(zero.available_models, ["model-1", "model-2"]);
    let mut other_repo = second.clone();
    other_repo.repo = "test/other".into();
    store
        .replace_unit_topology_projection(&other_repo, None)
        .await
        .unwrap();
    let mut other_workflow = second.clone();
    other_workflow.workflow = WorkflowId::new("alternate").unwrap();
    store
        .replace_unit_topology_projection(&other_workflow, None)
        .await
        .unwrap();
    query.status = TopologyStatus::Active;
    assert_eq!(
        store
            .query_topology_projections(&query, 10)
            .await
            .unwrap()
            .units,
        std::slice::from_ref(&second)
    );
    query.status = TopologyStatus::All;
    query.model = Some("model-1".into());
    query.range.agent = Some("author".into());
    let page = store.query_topology_projections(&query, 1).await.unwrap();
    assert_eq!(page.available_models, ["model-1", "model-2"]);
    assert!(!page.truncated);
    let mut filtered = first.clone();
    filtered.transitions.clear();
    assert_eq!(page.units, [filtered]);
    query.model = None;
    query.range.agent = None;
    query.range.from = Some(at);
    query.range.to = Some(at);
    query.status = TopologyStatus::Completed;
    assert!(
        store
            .replace_unit_topology_projection(&second, Some(&summary))
            .await
            .is_err()
    );
    assert_eq!(
        store
            .query_topology_projections(&query, 1)
            .await
            .unwrap()
            .units,
        std::slice::from_ref(&first)
    );
    first.stage_executions.clear();
    first.loop_cycles.clear();
    first.transitions[0].transition_index = 2;
    store
        .replace_unit_topology_projection(&first, None)
        .await
        .unwrap();
    assert_eq!(
        store
            .query_topology_projections(&query, 1)
            .await
            .unwrap()
            .units,
        [first]
    );
    store.delete_issue_lifecycle(repo, 1).await.unwrap();
    assert_eq!(
        store
            .query_topology_projections(&query, 1)
            .await
            .unwrap()
            .units,
        Vec::new()
    );
}

async fn run_event_conformance(store: &dyn TelemetryStore) {
    let at = dt("2026-12-14T12:00:00Z");
    let mut end = make_event(
        "end",
        "security_review.completed",
        "test/runs",
        "agent",
        at,
        None,
        None,
    );
    end.workflow = WorkflowId::new("security_review").unwrap();
    end.fields.insert("workflow_run_id".into(), json!("r1"));
    store
        .ingest_events(std::slice::from_ref(&end))
        .await
        .unwrap();
    let mut start = end.clone();
    start.event_id = "start".into();
    start.event = "security_review.started".into();
    start.ts -= Duration::minutes(1);
    let mut tied = start.clone();
    tied.event_id = "also-start".into();
    let mut other = end.clone();
    other.event_id = "other".into();
    other.workflow = WorkflowId::new("custom").unwrap();
    let mut wrong_repo = end.clone();
    wrong_repo.event_id = "repo".into();
    wrong_repo.repo = "test/other".into();
    let mut wrong_run = end.clone();
    wrong_run.event_id = "run".into();
    wrong_run
        .fields
        .insert("workflow_run_id".into(), json!("r2"));
    store
        .ingest_events(&[start, tied, other, wrong_repo, wrong_run, end.clone()])
        .await
        .unwrap();
    let events = store
        .get_workflow_run_events(&end.repo, &end.workflow, "r1")
        .await
        .unwrap();
    assert_eq!(
        events
            .iter()
            .map(|e| e.record.event_id.as_str())
            .collect::<Vec<_>>(),
        ["start", "also-start", "end"]
    );
    let mut run = topology_unit(1, at);
    run.repo.clone_from(&end.repo);
    run.workflow.clone_from(&end.workflow);
    run.unit_key = "r1".into();
    run.issue_number = None;
    store
        .replace_unit_topology_projection(&run, None)
        .await
        .unwrap();
    let query = TopologyQuery {
        workflow: end.workflow,
        status: TopologyStatus::Completed,
        ..Default::default()
    };
    assert_eq!(
        store
            .query_topology_projections(&query, 10)
            .await
            .unwrap()
            .units,
        [run]
    );
    let pending = store
        .list_topology_backfill_units(Some(&end.repo), 2)
        .await
        .unwrap();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].workflow.as_str(), "custom");
    assert_eq!(pending[1].unit_key, "r2");
}

async fn escalation_conformance(store: Arc<dyn TelemetryStore>) -> EscalationSnapshot {
    use DiagnosticTarget::{Issue, Pr};
    use EscalationStatus::{Outstanding, Resolved, Unknown};

    let service = IssuesQueryService::new(Arc::clone(&store));
    let store = store.as_ref();
    let repo = "test/escalations";
    let at = |minute| dt("2026-12-14T12:00:00Z") + Duration::minutes(minute);
    let trigger = |id: &str, issue, pr, minute| {
        let mut event = make_event(
            id,
            events::ESCALATION_TRIGGERED,
            repo,
            "original",
            at(minute),
            issue,
            Some(Stage::Feedback),
        );
        event.pr_number = pr;
        event.fields.insert("label".into(), json!("needs-human"));
        event.fields.insert("reason_code".into(), json!("blocked"));
        event
    };
    let milestone =
        |kind: &str, number, id: &str, action: &str, minute| StoredGitHubTimelineEvent {
            repo: repo.into(),
            entity_type: kind.into(),
            entity_number: number,
            github_event_id: id.into(),
            event_type: action.into(),
            label_name: Some("needs-human".into()),
            occurred_at: at(minute),
            actor: None,
            pr_number: None,
            merge_commit_sha: None,
            state_reason: None,
        };
    let mut dual = trigger("dual", Some(1), Some(11), 2);
    dual.fields.insert("assigned_to".into(), json!("human"));
    dual.fields.insert(
        "diagnostic_comment".into(),
        json!({
            "target_kind": "pr", "target_number": 11, "comment_id": 42
        }),
    );
    dual.fields.insert(
        "checks".into(),
        json!([
            {"check_kind": "check_run", "check_id": 17, "workflow_run_id": 81},
            {"check_kind": "commit_status", "check_id": 18}
        ]),
    );
    let mut other = trigger("elsewhere", Some(1), None, 8);
    other.repo = "test/other".into();
    let records = [
        other,
        trigger("no-evidence", Some(3), None, 4),
        trigger("review", None, Some(12), 3),
        trigger("resolved", Some(2), None, 2),
        dual.clone(),
        dual,
    ];
    store.ingest_events(&records).await.unwrap();
    let mut stopped =
        make_fleet_state(repo, "original", "stopped", RunnerState::Idle, None, at(10));
    stopped.stopped_at = Some(at(10));
    store.upsert_fleet_state(&stopped).await.unwrap();
    for (scope, number, minute) in [
        (repo, 1, 10),
        (repo, 2, 12),
        (repo, 12, 13),
        ("test/other", 1, 9),
        ("test/other", 2, 14),
    ] {
        store
            .upsert_issue_lifecycle(&make_lifecycle(
                scope,
                number,
                IssueLifecycleStatus::InProgress,
                Some("replacement"),
                at(minute),
            ))
            .await
            .unwrap();
    }
    store
        .upsert_issue_participants(&[IssueParticipantRecord {
            repo: repo.into(),
            issue_number: 1,
            issue_trace_id: compute_issue_trace_id(repo, 1),
            agent: "peer".into(),
            role: AgentIssueRole::Reviewer,
            first_seen_at: at(1),
            last_seen_at: at(2),
        }])
        .await
        .unwrap();
    store
        .upsert_issue_lifecycle(&make_lifecycle(
            repo,
            3,
            IssueLifecycleStatus::Escalated,
            Some("replacement"),
            at(10),
        ))
        .await
        .unwrap();
    let timeline = [
        milestone("issue", 1, "clear-issue", "unlabeled", 5),
        milestone("pr", 11, "block-pr", "labeled", 1),
        milestone("pr", 12, "block-review", "labeled", 2),
        milestone("issue", 2, "clear", "unlabeled", 4),
        milestone("issue", 3, "old", "unlabeled", 1),
        StoredGitHubTimelineEvent {
            repo: "test/other".into(),
            ..milestone("issue", 1, "other-block", "labeled", 7)
        },
        StoredGitHubTimelineEvent {
            repo: "test/other".into(),
            ..milestone("issue", 3, "wrong-repo", "closed", 6)
        },
    ];
    store
        .upsert_github_timeline_events(&timeline)
        .await
        .unwrap();
    let snapshot = query_escalations(store, repo, None).await.unwrap();
    assert_eq!(snapshot.outstanding_count(), 2);
    assert_eq!(snapshot.items.len(), 4);
    let first = &snapshot.items[&Issue(1)].latest;
    assert_eq!(snapshot.items[&Issue(1)].previous.len(), 0);
    assert_eq!(first.status, Outstanding);
    assert_eq!(first.agent, "original");
    assert_eq!(first.stage, Some(Stage::Feedback.into()));
    assert_eq!(first.occurred_at, at(2));
    assert_eq!((first.issue_number, first.pr_number), (Some(1), Some(11)));
    assert_eq!(first.reason_code.as_deref(), Some("blocked"));
    assert_eq!(first.label.as_deref(), Some("needs-human"));
    assert_eq!(first.assigned_to.as_deref(), Some("human"));
    assert_eq!(first.diagnostic_comment.unwrap().target, Pr(11));
    assert_eq!(first.diagnostic_comment.unwrap().comment_id.get(), 42);
    assert_eq!(first.checks.len(), 2);
    assert_eq!(first.checks[0].workflow_run_id, Some(81));
    let review = &snapshot.items[&Pr(12)].latest;
    assert_eq!(review.status, Outstanding);
    assert_eq!(review.issue_number, None);
    assert_eq!(review.assigned_to, None);
    assert_eq!(review.diagnostic_comment, None);
    assert_eq!(
        snapshot.items[&Issue(2)].latest.status,
        Resolved { at: at(4) }
    );
    assert_eq!(snapshot.items[&Issue(3)].latest.status, Unknown);

    // Newer resolved, unknown, PR-only and unrelated work must not consume a page.
    let outstanding = Some(IssueEscalationFilter::Outstanding);
    let mut page = PaginationQuery {
        limit: Some(1),
        cursor: None,
    };
    for scope in [repo, "test/other"] {
        let result = service
            .list_issues_with_escalation(&IssuesQuery::default(), &page, outstanding)
            .await
            .unwrap();
        assert_eq!(result.issues.len(), 1);
        assert_eq!(result.issues[0].repo, scope);
        assert_eq!(result.issues[0].issue_number, 1);
        assert_eq!(result.next_cursor.is_some(), scope == repo);
        page.cursor = result.next_cursor;
    }
    let mut scoped = IssuesQuery {
        range: TimeRangeQuery {
            repo: Some(repo.into()),
            agent: Some("peer".into()),
            from: Some(at(10)),
            to: Some(at(10)),
        },
        statuses: vec![IssueLifecycleStatus::InProgress, IssueLifecycleStatus::Open],
        role: Some(AgentRoleFilter::Reviewer),
        ..Default::default()
    };
    let reviewed = service
        .list_issues_with_escalation(&scoped, &page, outstanding)
        .await
        .unwrap();
    assert_eq!(reviewed.issues.len(), 1);
    assert_eq!(reviewed.issues[0].issue_number, 1);
    scoped.role = Some(AgentRoleFilter::Author);
    assert_eq!(
        service
            .list_issues_with_escalation(&scoped, &page, outstanding)
            .await
            .unwrap(),
        IssuesListResponse::default()
    );

    let mut later = trigger("again", Some(2), None, 7);
    later.agent = "second".into();
    store
        .ingest_events(&[later, records[3].clone()])
        .await
        .unwrap();
    store
        .upsert_github_timeline_events(&[
            milestone("issue", 2, "recur", "labeled", 6),
            milestone("pr", 11, "clear-pr", "unlabeled", 8),
            timeline[1].clone(),
        ])
        .await
        .unwrap();
    store
        .upsert_issue_lifecycle(&make_lifecycle(
            repo,
            3,
            IssueLifecycleStatus::Merged,
            Some("replacement"),
            at(9),
        ))
        .await
        .unwrap();
    let snapshot = query_escalations(store, repo, None).await.unwrap();
    assert_eq!(snapshot.outstanding_count(), 2);
    assert_eq!(
        snapshot.items[&Issue(1)].latest.status,
        Resolved { at: at(8) }
    );
    assert_eq!(
        snapshot.items[&Issue(3)].latest.status,
        Resolved { at: at(9) }
    );
    let recurring = &snapshot.items[&Issue(2)];
    assert_eq!(recurring.latest.status, Outstanding);
    assert_eq!(recurring.previous.len(), 1);
    assert_eq!(recurring.previous[0].status, Resolved { at: at(4) });
    assert_eq!(recurring.previous[0].agent, "original");
    let query = IssuesQuery {
        range: TimeRangeQuery {
            repo: Some(repo.into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let recurring_page = service
        .list_issues_with_escalation(&query, &page, outstanding)
        .await
        .unwrap();
    assert_eq!(recurring_page.issues.len(), 1);
    assert_eq!(recurring_page.issues[0].issue_number, 2);
    assert_eq!(recurring_page.next_cursor, None);
    let original = query_escalations(store, repo, Some("original"))
        .await
        .unwrap();
    assert_eq!(original.outstanding_count(), 1);
    assert!(!original.items.contains_key(&Issue(2)));

    // Late arrivals and equal timestamps must not make ingestion order authoritative.
    let mut tied = trigger("tie-z", Some(4), None, 4);
    tied.fields.insert(
        "diagnostic_comment".into(),
        json!({"target_kind": "pr", "target_number": 11, "comment_id": 42}),
    );
    store
        .ingest_events(&[
            tied,
            trigger("tie-a", Some(4), None, 4),
            trigger("older", Some(4), None, 1),
            trigger("conflict", Some(5), None, 1),
        ])
        .await
        .unwrap();
    store
        .upsert_github_timeline_events(&[
            StoredGitHubTimelineEvent {
                pr_number: Some(12),
                ..milestone("issue", 99, "snapshot:pr:12:merged", "merged", 9)
            },
            milestone("issue", 5, "reopen", "reopened", 6),
            milestone("issue", 5, "close", "closed", 5),
            milestone("issue", 4, "remove-human", "unlabeled", 7),
            StoredGitHubTimelineEvent {
                label_name: Some("Needs-Clarification".into()),
                ..milestone("issue", 4, "clarify", "labeled", 5)
            },
        ])
        .await
        .unwrap();
    let snapshot = query_escalations(store, repo, None).await.unwrap();
    let tied = &snapshot.items[&Issue(4)];
    assert_eq!(tied.latest.event_id, "tie-z");
    assert_eq!(tied.latest.diagnostic_comment, None);
    assert_eq!(tied.previous[0].event_id, "older");
    assert_eq!(tied.previous[1].event_id, "tie-a");
    assert_eq!(tied.latest.status, Outstanding);
    assert_eq!(snapshot.items[&Issue(5)].latest.status, Unknown);
    assert_eq!(
        snapshot.items[&Pr(12)].latest.status,
        Resolved { at: at(9) }
    );
    assert_eq!(snapshot.items[&Pr(12)].latest.issue_number, None);

    store
        .upsert_github_timeline_events(&[StoredGitHubTimelineEvent {
            label_name: Some("needs-clarification".into()),
            ..milestone("issue", 4, "remove-clarification", "unlabeled", 8)
        }])
        .await
        .unwrap();
    store
        .ingest_events(&[make_event(
            "verified",
            events::ISSUE_COMPLETED_RECONCILED,
            repo,
            "reconciler",
            at(11),
            Some(2),
            None,
        )])
        .await
        .unwrap();
    let snapshot = query_escalations(store, repo, None).await.unwrap();
    assert_eq!(
        snapshot.items[&Issue(4)].latest.status,
        Resolved { at: at(8) }
    );
    assert_eq!(
        snapshot.items[&Issue(2)].latest.status,
        Resolved { at: at(11) }
    );
    assert_eq!(snapshot.outstanding_count(), 0);
    assert_eq!(
        service
            .list_issues_with_escalation(&query, &page, outstanding)
            .await
            .unwrap(),
        IssuesListResponse::default()
    );

    // Deliver evidence and triggers in reverse replay order, then replay duplicates.
    let completion = |id, n| {
        make_event(
            id,
            events::ISSUE_COMPLETED,
            repo,
            "closer",
            at(13),
            Some(n),
            None,
        )
    };
    let mut boundary = vec![
        trigger("b6", Some(6), None, 13),
        completion("a6", 6),
        completion("c7", 7),
        trigger("b7", Some(7), None, 13),
        trigger("b8", Some(8), None, 13),
        trigger("b9", Some(9), None, 13),
        trigger("b10", Some(10), None, 13),
        trigger("a10", Some(10), None, 13),
        trigger("first6", Some(6), None, 12),
        trigger("first7", Some(7), None, 12),
        trigger("first8", Some(8), None, 12),
        trigger("first9", Some(9), None, 12),
        trigger("first14", Some(14), None, 12),
        trigger("b14", Some(14), None, 13),
        trigger("b15", Some(15), Some(115), 13),
        trigger("b16", Some(16), None, 13),
    ];
    let mut timeline = vec![
        milestone("issue", 9, "c9", "unlabeled", 13),
        milestone("issue", 10, "b10", "unlabeled", 13),
        milestone("issue", 8, "a8", "unlabeled", 13),
        milestone("issue", 8, "block8", "labeled", 11),
        milestone("issue", 9, "block9", "labeled", 11),
        // Only the snapshot is redundant, not the two native closures.
        milestone("issue", 14, "a14", "closed", 13),
        milestone("issue", 14, "c14", "closed", 13),
        milestone("issue", 14, "snapshot:issue:14:closed", "closed", 13),
        milestone("pr", 115, "c15", "closed", 13),
        StoredGitHubTimelineEvent {
            pr_number: Some(116),
            ..milestone("issue", 15, "snapshot:pr:116:merged", "merged", 13)
        },
        milestone("issue", 16, "earlier", "closed", 12),
        milestone("issue", 16, "snapshot:issue:16:closed", "closed", 14),
    ];
    store
        .upsert_github_timeline_events(&timeline[..2])
        .await
        .unwrap();
    store.ingest_events(&boundary).await.unwrap();
    store
        .upsert_github_timeline_events(&timeline[2..])
        .await
        .unwrap();
    let snapshot = query_escalations(store, repo, None).await.unwrap();
    let resolved = Resolved { at: at(13) };
    for (n, before, after) in [
        (6, resolved, Unknown),
        (7, Unknown, resolved),
        (8, resolved, Unknown),
        (9, Outstanding, resolved),
        (10, Unknown, resolved),
        (14, resolved, resolved),
    ] {
        let history = &snapshot.items[&Issue(n)];
        assert_eq!(history.previous.len(), 1);
        assert_eq!(history.previous[0].status, before, "issue {n}");
        assert_eq!(history.latest.status, after, "issue {n}");
    }
    assert_eq!(snapshot.items[&Issue(15)].latest.status, Unknown);
    assert_eq!(
        snapshot.items[&Issue(16)].latest.status,
        Resolved { at: at(14) }
    );
    boundary.reverse();
    timeline.reverse();
    store
        .upsert_github_timeline_events(&timeline)
        .await
        .unwrap();
    store.ingest_events(&boundary).await.unwrap();
    assert_eq!(
        query_escalations(store, repo, None).await.unwrap(),
        snapshot
    );
    // Reconciliation can project the same completion without its event ID.
    for n in [6, 7] {
        let mut lifecycle = make_lifecycle(repo, n, IssueLifecycleStatus::Closed, None, at(13));
        lifecycle.closed_at = Some(at(13));
        store.upsert_issue_lifecycle(&lifecycle).await.unwrap();
    }
    assert_eq!(
        query_escalations(store, repo, None).await.unwrap(),
        snapshot
    );
    let fleet = store
        .list_fleet_escalations(Some(repo), None)
        .await
        .unwrap();
    assert_eq!(
        fleet[&(repo.into(), "original".into())],
        (snapshot.items[&Issue(9)].latest.clone().into(), 0)
    );

    // Put the recurrence between the native and snapshot IDs in both directions.
    // Issue-only triggers also need the PR timeline position, not just the snapshot.
    let mut replay = Vec::new();
    let mut expected = Vec::new();
    for (offset, native, recurrence, reverse, before, after) in [
        (0, "a", "m", false, resolved, Unknown),
        (1, "a", "m", true, resolved, Unknown),
        (2, "z", "t", false, Unknown, resolved),
        (3, "z", "t", true, Unknown, resolved),
    ] {
        for (issue, pr, trigger_pr) in [
            (20 + offset, None, None),
            (30 + offset, Some(130 + offset), Some(130 + offset)),
            (40 + offset, Some(140 + offset), None),
        ] {
            let agent = format!("agent-{issue}");
            let state = make_fleet_state(repo, &agent, "run", RunnerState::Idle, None, at(14));
            store.upsert_fleet_state(&state).await.unwrap();
            let mut triggers = [("first", 12), (recurrence, 13)].map(|(id, minute)| {
                let mut e = trigger(&format!("{id}-{issue}"), Some(issue), trigger_pr, minute);
                e.agent.clone_from(&agent);
                e
            });
            let (kind, number, action) = match pr {
                Some(p) => ("pr", p, "merged"),
                None => ("issue", issue, "closed"),
            };
            let id = format!("snapshot:{kind}:{number}:{action}");
            let mut facts = [
                milestone(kind, number, native, action, 13),
                StoredGitHubTimelineEvent {
                    pr_number: pr,
                    ..milestone("issue", issue, &id, action, 13)
                },
            ];
            if reverse {
                triggers.reverse();
                facts.reverse();
            }
            store.ingest_events(&triggers).await.unwrap();
            store
                .upsert_github_timeline_events(&facts[..1])
                .await
                .unwrap();
            if reverse {
                let fallback = query_escalations(store, repo, None).await.unwrap();
                let history = &fallback.items[&Issue(issue)];
                assert_eq!(
                    (history.previous[0].status, history.latest.status),
                    (after, before)
                );
            }
            store
                .upsert_github_timeline_events(&facts[1..])
                .await
                .unwrap();
            replay.extend(facts);
            expected.push((issue, agent, before, after));
        }
    }
    let snapshot = query_escalations(store, repo, None).await.unwrap();
    let fleet = store
        .list_fleet_escalations(Some(repo), None)
        .await
        .unwrap();
    for (issue, agent, before, after) in expected {
        let history = &snapshot.items[&Issue(issue)];
        assert_eq!(history.previous.len(), 1);
        assert_eq!(history.previous[0].status, before, "issue {issue}");
        assert_eq!(history.latest.status, after, "issue {issue}");
        assert_eq!(
            fleet[&(repo.into(), agent)],
            (history.latest.clone().into(), 0)
        );
    }
    replay.reverse();
    store.upsert_github_timeline_events(&replay).await.unwrap();
    assert_eq!(
        query_escalations(store, repo, None).await.unwrap(),
        snapshot
    );
    assert_eq!(
        store
            .list_fleet_escalations(Some(repo), None)
            .await
            .unwrap(),
        fleet
    );
    snapshot
}

async fn fleet_escalations(store: Arc<dyn TelemetryStore>) {
    let now = dt("2026-12-14T12:00:00Z");
    let repo = "test/fleet";
    let hub = TelemetryEventHub::new();
    let mut updates = hub.subscribe();
    let ingestion = TelemetryIngestionService::new(store.clone()).with_event_hub(hub);
    let fleet = FleetLivenessService::new(store.clone());
    let read = || async {
        let result = fleet.list_fleet_agents(None, None, now).await.unwrap();
        let agents = serde_json::to_value(result.agents).unwrap();
        assert_eq!(agents.as_array().unwrap().len(), 3);
        assert!(agents[1].get("escalation").is_none());
        assert!(agents[2].get("escalation").is_none());
        agents[0].clone()
    };
    for (r, agent) in [(repo, "a"), (repo, "b"), ("test/other", "a")] {
        let mut state = make_fleet_state(r, agent, "live", RunnerState::Idle, None, now);
        state.stopped_at = Some(now);
        store.upsert_fleet_state(&state).await.unwrap();
    }
    let label = |n, action: &str| StoredGitHubTimelineEvent {
        repo: repo.into(),
        entity_type: "pr".into(),
        entity_number: n,
        github_event_id: format!("{action}-{n}"),
        event_type: action.into(),
        label_name: Some("needs-human".into()),
        actor: None,
        pr_number: None,
        merge_commit_sha: None,
        state_reason: None,
        occurred_at: now - Duration::minutes(3),
    };
    store
        .upsert_github_timeline_events(&[label(1, "labeled"), label(2, "labeled")])
        .await
        .unwrap();
    let trigger = |id: &str, n, minutes| {
        let mut e = make_event(
            id,
            events::ESCALATION_TRIGGERED,
            repo,
            "a",
            now - Duration::minutes(minutes),
            None,
            Some(Stage::Review),
        );
        e.pr_number = Some(n);
        e.fields.insert("label".into(), json!("needs-human"));
        e
    };
    let mut latest = trigger("z", 2, 2);
    latest.fields.insert("assigned_to".into(), json!("human"));
    latest.fields.insert(
        "diagnostic_comment".into(),
        json!({
            "target_kind":"pr", "target_number":2, "comment_id":123, "body":"private"
        }),
    );
    latest.fields.insert(
        "checks".into(),
        json!([{
            "check_kind":"check_run", "check_id":4, "workflow_run_id":5, "description":"private"
        }]),
    );
    let mut legacy = trigger("legacy", 3, 1);
    legacy.fields.clear();
    let batch = vec![latest.clone(), trigger("a", 1, 2), legacy];
    ingestion
        .ingest_events(IngestEventsRequest {
            events: batch.clone(),
        })
        .await
        .unwrap();
    let first = read().await;
    assert_eq!(first["outstanding_escalation_count"], 2);
    let summary = &first["escalation"];
    assert_eq!(summary["event_id"], "z");
    assert_eq!(summary["state"], "outstanding");
    assert_eq!(summary["assigned_to"], "human");
    assert_eq!(summary["diagnostic_comment"]["comment_id"], 123);
    assert_eq!(summary["checks"][0]["workflow_run_id"], 5);
    assert!(summary.get("issue_number").is_none());
    assert!(!summary.to_string().contains("private"));
    let mut frames = Vec::new();
    while let Ok(notification) = updates.try_recv() {
        if let StreamNotification::FleetUpdated { view, .. } = notification {
            frames.push(serde_json::to_value(view).unwrap());
        }
    }
    assert_eq!(frames, std::slice::from_ref(&first));
    ingestion
        .ingest_events(IngestEventsRequest {
            events: vec![latest],
        })
        .await
        .unwrap();
    assert!(updates.try_recv().is_err());
    ingestion
        .ingest_events(IngestEventsRequest {
            events: vec![trigger("late", 2, 4)],
        })
        .await
        .unwrap();
    ingestion.reproject_events(&batch).await.unwrap();
    assert_eq!(read().await, first);
    assert!(matches!(
        updates.try_recv(),
        Ok(StreamNotification::TelemetryEvent(_))
    ));
    assert!(updates.try_recv().is_err());
    let complete = |n| {
        let mut e = make_event(
            &format!("merge-{n}"),
            events::PR_MERGED,
            repo,
            "b",
            now,
            None,
            None,
        );
        e.pr_number = Some(n);
        e
    };
    ingestion
        .ingest_events(IngestEventsRequest {
            events: vec![complete(2)],
        })
        .await
        .unwrap();
    let remaining = read().await;
    assert_eq!(remaining["outstanding_escalation_count"], 1);
    assert_eq!(remaining["escalation"]["pr_number"], 1);
    assert!(matches!(
        updates.try_recv(),
        Ok(StreamNotification::TelemetryEvent(_))
    ));
    let StreamNotification::FleetUpdated { view, .. } = updates.try_recv().unwrap() else {
        panic!("expected a Fleet update for the triggering agent");
    };
    assert_eq!(serde_json::to_value(view).unwrap(), remaining);
    ingestion
        .ingest_events(IngestEventsRequest {
            events: vec![complete(1)],
        })
        .await
        .unwrap();
    let fallback = read().await;
    assert_eq!(fallback["outstanding_escalation_count"], 0);
    assert_eq!(fallback["escalation"]["state"], "unknown");
    assert_eq!(fallback["escalation"]["event_id"], "legacy");
    assert!(fallback["escalation"].get("label").is_none());

    let mut transfer = trigger("transfer", 3, 0);
    transfer.agent = "b".into();
    ingestion
        .ingest_events(IngestEventsRequest {
            events: vec![transfer],
        })
        .await
        .unwrap();
    let scoped = fleet
        .list_fleet_agents(Some(repo), None, now)
        .await
        .unwrap();
    let agents = serde_json::to_value(scoped.agents).unwrap();
    assert_eq!(agents[0]["escalation"]["event_id"], "z");
    assert_eq!(agents[0]["escalation"]["state"], "resolved");
    assert_eq!(agents[0]["escalation"]["resolved_at"], json!(now));
    assert_eq!(agents[1]["escalation"]["event_id"], "transfer");
}

#[tokio::test]
async fn fleet_read_retry_preserves_sqlite_commit_and_original_counts() {
    use fabrica_core::escalations::FleetEscalations;
    use fabrica_core::telemetry_api::{IngestEventsOutcome, IngestResponse};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FaultyStore {
        inner: SqliteTelemetryStore,
        writes: AtomicUsize,
        reads: AtomicUsize,
    }

    impl TelemetryStore for FaultyStore {
        fabrica_core::delegate_telemetry_store!(
            self => self.inner, except: [ingest_events, list_fleet_escalations]
        );

        fn ingest_events<'a>(
            &'a self,
            events: &'a [LogRecord],
        ) -> BoxFuture<'a, Result<IngestEventsOutcome, TelemetryStoreError>> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            self.inner.ingest_events(events)
        }

        fn list_fleet_escalations<'a>(
            &'a self,
            repo: Option<&'a str>,
            agent: Option<&'a str>,
        ) -> BoxFuture<'a, Result<FleetEscalations, TelemetryStoreError>> {
            // The watch succeeds; only the first committed snapshot fails.
            if self.reads.fetch_add(1, Ordering::Relaxed) == 1 {
                return Box::pin(async { Err(TelemetryStoreError::Query("read failed".into())) });
            }
            self.inner.list_fleet_escalations(repo, agent)
        }
    }

    let store = Arc::new(FaultyStore {
        inner: SqliteTelemetryStore::open_in_memory().unwrap(),
        writes: AtomicUsize::new(0),
        reads: AtomicUsize::new(0),
    });
    let hub = TelemetryEventHub::new();
    let mut rx = hub.subscribe();
    let service = TelemetryIngestionService::new(store.clone()).with_event_hub(hub);
    let now = Utc::now();
    let repo = "test/fleet";
    let state = make_fleet_state(repo, "a", "run", RunnerState::Idle, None, now);
    store.upsert_fleet_state(&state).await.unwrap();
    let trigger = make_event(
        "trigger",
        events::ESCALATION_TRIGGERED,
        repo,
        "a",
        now,
        Some(1),
        None,
    );
    let mut invalid = trigger.clone();
    invalid.event_id.clear();
    let request = IngestEventsRequest {
        events: vec![trigger.clone(), trigger, invalid],
    };
    assert_eq!(
        service.ingest_events(request.clone()).await.unwrap(),
        IngestResponse {
            accepted: 1,
            duplicates: 1,
            rejected: 1
        }
    );
    assert_eq!(store.writes.load(Ordering::Relaxed), 1);
    assert_eq!(store.reads.load(Ordering::Relaxed), 3);
    assert!(matches!(
        rx.try_recv(),
        Ok(StreamNotification::TelemetryEvent(_))
    ));
    let StreamNotification::FleetUpdated { view, .. } = rx.try_recv().unwrap() else {
        panic!("expected committed escalation");
    };
    assert_eq!(view.escalation.unwrap().event_id, "trigger");
    assert_eq!(
        service.ingest_events(request).await.unwrap(),
        IngestResponse {
            accepted: 0,
            duplicates: 2,
            rejected: 1
        }
    );
    assert!(rx.is_empty());
}

#[tokio::test]
async fn fleet_ingest_commit_failure_rolls_back_without_notifying() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fleet.db");
    let store = Arc::new(SqliteTelemetryStore::open(&path).unwrap());
    // Fail at COMMIT, after the event and its projections have been written.
    rusqlite::Connection::open(&path).unwrap().execute_batch(
        "CREATE TABLE deferred_check (id INTEGER REFERENCES telemetry_events(seq) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER fail_commit AFTER INSERT ON telemetry_events
         BEGIN INSERT INTO deferred_check VALUES (-1); END;"
    ).unwrap();
    let hub = TelemetryEventHub::new();
    let rx = hub.subscribe();
    let service = TelemetryIngestionService::new(store.clone()).with_event_hub(hub);
    let event = make_event(
        "trigger",
        events::ESCALATION_TRIGGERED,
        "test/fleet",
        "a",
        Utc::now(),
        Some(1),
        None,
    );
    let error = service
        .ingest_events(IngestEventsRequest {
            events: vec![event],
        })
        .await
        .unwrap_err();
    assert!(matches!(error, TelemetryStoreError::Query(msg) if msg.contains("failed committing")));
    assert_eq!(store.latest_event_seq().await.unwrap(), 0);
    assert!(
        store
            .list_fleet_escalations(None, None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(rx.is_empty());
}

#[tokio::test]
async fn fleet_escalation_pages() {
    async fn check(store: Arc<dyn TelemetryStore>) {
        let now = dt("2026-12-14T12:00:00Z");
        let repo = "test/pages";
        for (r, agent) in [(repo, "a"), (repo, "b"), ("test/other", "a")] {
            let state = make_fleet_state(r, agent, "run", RunnerState::Idle, None, now);
            store.upsert_fleet_state(&state).await.unwrap();
        }
        let mut triggers = Vec::new();
        let mut labels = Vec::new();
        for (id, r, agent, issue, pr, minutes) in [
            ("z-old", repo, "a", None, Some(11), 4),
            ("c", repo, "a", Some(2), Some(12), 2),
            ("a", repo, "a", None, Some(13), 2),
            ("b", repo, "a", None, Some(14), 2),
            ("new", repo, "a", Some(5), None, 1),
            ("owner", repo, "b", None, Some(16), 1),
            ("previous", repo, "a", None, Some(16), 3),
            ("other", "test/other", "a", None, Some(11), 1),
            ("unknown", repo, "a", Some(7), None, 1),
            ("resolved", repo, "a", Some(8), None, 1),
        ] {
            let mut trigger = make_event(
                id,
                events::ESCALATION_TRIGGERED,
                r,
                agent,
                now - Duration::minutes(minutes),
                issue,
                None,
            );
            trigger.pr_number = pr;
            trigger.fields.insert("label".into(), json!("needs-human"));
            triggers.push(trigger);
            if !matches!(id, "unknown" | "previous") {
                labels.push(StoredGitHubTimelineEvent {
                    repo: r.into(),
                    entity_type: if issue.is_some() { "issue" } else { "pr" }.into(),
                    entity_number: issue.or(pr).unwrap(),
                    github_event_id: format!("label-{id}"),
                    event_type: "labeled".into(),
                    label_name: Some("needs-human".into()),
                    actor: None,
                    pr_number: None,
                    merge_commit_sha: None,
                    state_reason: None,
                    occurred_at: now - Duration::minutes(5),
                });
            }
        }
        store.ingest_events(&triggers).await.unwrap();
        store.upsert_github_timeline_events(&labels).await.unwrap();
        store
            .ingest_events(&[make_event(
                "closed",
                events::ISSUE_COMPLETED,
                repo,
                "b",
                now,
                Some(8),
                None,
            )])
            .await
            .unwrap();

        let fleet = FleetLivenessService::new(store.clone());
        let mut pagination = PaginationQuery {
            limit: Some(2),
            cursor: None,
        };
        let mut items = Vec::new();
        for expected in [2, 2, 1] {
            let page = fleet
                .page_fleet_escalations(repo, "a", &pagination)
                .await
                .unwrap();
            assert_eq!((page.total, page.issue_count), (5, 2));
            assert_eq!(page.items.len(), expected);
            items.extend(page.items);
            pagination.cursor = page.next_cursor;
            assert_eq!(pagination.cursor.is_some(), expected == 2);
        }
        let view = fleet
            .list_fleet_agents(Some(repo), Some("a"), now)
            .await
            .unwrap();
        assert_eq!(view.agents[0].outstanding_escalation_count, 5);
        assert_eq!(view.agents[0].escalation.as_ref(), items.first());
        assert_eq!(
            items
                .iter()
                .map(|item| item.event_id.as_str())
                .collect::<Vec<_>>(),
            ["new", "c", "b", "a", "z-old"]
        );
        assert_eq!(
            (items[1].issue_number, items[1].pr_number),
            (Some(2), Some(12))
        );
        assert!(items[2..].iter().all(|item| item.issue_number.is_none()));
        for (r, agent, id) in [(repo, "b", "owner"), ("test/other", "a", "other")] {
            let page = fleet
                .page_fleet_escalations(r, agent, &pagination)
                .await
                .unwrap();
            assert_eq!((page.total, page.issue_count), (1, 0));
            assert_eq!(page.items[0].event_id, id);
            assert!(page.next_cursor.is_none());
        }

        // A resolution between requests can empty the suffix, not the entire scope.
        pagination.limit = Some(4);
        pagination.cursor = fleet
            .page_fleet_escalations(repo, "a", &pagination)
            .await
            .unwrap()
            .next_cursor;
        let mut merged = make_event("merge", events::PR_MERGED, repo, "b", now, None, None);
        merged.pr_number = Some(11);
        store.ingest_events(&[merged]).await.unwrap();
        let tail = fleet
            .page_fleet_escalations(repo, "a", &pagination)
            .await
            .unwrap();
        assert_eq!(
            tail,
            FleetEscalationPage {
                total: 4,
                issue_count: 2,
                ..Default::default()
            }
        );
    }
    check(Arc::new(InMemoryTelemetryStore::default())).await;
    check(Arc::new(SqliteTelemetryStore::open_in_memory().unwrap())).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        check(Arc::new(env.store.clone())).await;
        env.teardown().await;
    }
}

#[tokio::test]
async fn fleet_escalation_delivery() {
    fleet_escalations(Arc::new(InMemoryTelemetryStore::default())).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fleet.db");
    fleet_escalations(Arc::new(SqliteTelemetryStore::open(&path).unwrap())).await;
    let fleet = FleetLivenessService::new(Arc::new(SqliteTelemetryStore::open(&path).unwrap()));
    let scoped = fleet
        .list_fleet_agents(Some("test/fleet"), Some("a"), Utc::now())
        .await
        .unwrap();
    assert_eq!(scoped.agents.len(), 1);
    assert_eq!(
        serde_json::to_value(scoped).unwrap()["agents"][0]["escalation"]["event_id"],
        "z"
    );
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        fleet_escalations(Arc::new(env.store.clone())).await;
        env.teardown().await;
    }
}

async fn serve_timeline(
    app: axum::Router,
) -> (
    Arc<fabrica_github::timeline::HttpGitHubTimelineClient>,
    tokio::task::JoinHandle<()>,
) {
    use fabrica_core::secret::{SecretRedactor, SecretString};
    use fabrica_github::timeline::HttpGitHubTimelineClient;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = HttpGitHubTimelineClient::from_read_only_token(
        SecretString::new("github_pat_readonly_test_123"),
        SecretRedactor::new(),
    )
    .unwrap()
    .with_api_base_url(format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (Arc::new(client), server)
}

#[tokio::test]
async fn same_time_pr_blocker_store_conformance() {
    use axum::{Json, Router, routing::get};
    use fabrica_core::telemetry_api::PhaseBucket;
    use fabrica_telemetry::{GitHubTimelineReconciler, ReconcilerConfig};

    let repo = "octo/demo";
    let start = dt("2026-12-11T10:00:00Z");
    let tied = start + Duration::minutes(2);
    let app = Router::new()
        .route(
            "/repos/octo/demo/issues/45",
            get(move || async move {
                Json(json!({"number":45,"state":"open","created_at":start,"updated_at":tied}))
            }),
        )
        .route(
            "/repos/octo/demo/issues/45/timeline",
            get(|| async { Json(json!([])) }),
        )
        .route(
            "/repos/octo/demo/pulls/71",
            get(move || async move {
                Json(json!({"number":71,"state":"open","created_at":start,"updated_at":tied}))
            }),
        );
    let (client, server) = serve_timeline(app).await;
    let check = async |store: Arc<dyn TelemetryStore>| {
        let label = |id: &str, action: &str, occurred_at| StoredGitHubTimelineEvent {
            repo: repo.into(),
            entity_type: "pr".into(),
            entity_number: 71,
            github_event_id: id.into(),
            event_type: action.into(),
            actor: None,
            label_name: Some("needs-human".into()),
            pr_number: Some(71),
            merge_commit_sha: None,
            state_reason: None,
            occurred_at,
        };
        let link = StoredGitHubTimelineEvent {
            entity_type: "issue".into(),
            entity_number: 45,
            label_name: None,
            ..label("10", "connected", tied)
        };
        // A one-minute wait, then a same-time pair that must not reopen the blocker.
        // The removal ("2") follows the reapplication ("10") lexically, not numerically.
        let reapply = label("10", "labeled", tied);
        let remove = label("2", "unlabeled", tied);
        store
            .upsert_github_timeline_events(&[
                label("8", "labeled", start + Duration::seconds(30)),
                label("9", "unlabeled", start + Duration::seconds(90)),
                remove.clone(),
                reapply.clone(),
                link.clone(),
            ])
            .await
            .unwrap();
        let reconciler = GitHubTimelineReconciler::new(
            store.clone(),
            client.clone(),
            ReconcilerConfig::default(),
        );
        let issues = IssuesQueryService::new(store.clone());
        for minute in [4, 5] {
            let now = start + Duration::minutes(minute);
            let outcome = reconciler
                .reconcile_issue(repo, 45, None, now)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(outcome.lifecycle.pr_number, Some(71));
            assert_eq!(outcome.lifecycle.human_wait_ms, 60_000);
            let timeline = issues
                .get_issue_timeline(repo, 45, now)
                .await
                .unwrap()
                .unwrap();
            let wait: u64 = timeline
                .phase_spans
                .iter()
                .filter(|span| span.bucket == PhaseBucket::HumanWait)
                .map(|span| span.duration_ms)
                .sum();
            assert_eq!(wait, 60_000);
        }
        let mut joined = store.get_issue_github_timeline(repo, 45).await.unwrap();
        joined.retain(|event| event.occurred_at == tied);
        assert_eq!(joined, [link, reapply, remove]);
    };
    check(Arc::new(SqliteTelemetryStore::open_in_memory().unwrap())).await;
    check(Arc::new(InMemoryTelemetryStore::default())).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        check(Arc::new(env.store.clone())).await;
        env.teardown().await;
    }
    server.abort();
}

#[tokio::test]
async fn synthetic_cross_reference_store_conformance() {
    check_cross_reference_replay(Arc::new(InMemoryTelemetryStore::default())).await;
    check_cross_reference_replay(Arc::new(SqliteTelemetryStore::open_in_memory().unwrap())).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        check_cross_reference_replay(Arc::new(env.store.clone())).await;
        env.teardown().await;
    }
}

async fn check_cross_reference_replay(store: Arc<dyn TelemetryStore>) {
    use axum::{
        Json, Router,
        extract::Query,
        routing::{get, post},
    };
    use fabrica_telemetry::{GitHubTimelineReconciler, ReconcilerConfig};
    use std::sync::atomic::{AtomicBool, Ordering};

    let repo = "octo/demo";
    let at = dt("2026-12-11T10:00:00Z");
    let legacy = StoredGitHubTimelineEvent {
        repo: repo.into(),
        entity_type: "issue".into(),
        entity_number: 45,
        github_event_id: format!("synthetic:connected:{}:author", at.timestamp_millis()),
        event_type: "connected".into(),
        actor: Some("author".into()),
        label_name: None,
        pr_number: Some(71),
        merge_commit_sha: None,
        state_reason: None,
        occurred_at: at,
    };
    let other = StoredGitHubTimelineEvent {
        entity_number: 46,
        ..legacy.clone()
    };
    store
        .upsert_github_timeline_events(&[legacy.clone(), other.clone()])
        .await
        .unwrap();

    let complete = Arc::new(AtomicBool::new(false));
    let available = Arc::clone(&complete);
    let closed = move |number| {
        json!({
            "number": number, "state": "closed",
            "created_at": at, "closed_at": at, "updated_at": at
        })
    };
    let app = Router::new()
        .route(
            "/repos/octo/demo/issues",
            get(
                move |Query(params): Query<BTreeMap<String, String>>| async move {
                    if dt(&params["since"]) < at {
                        Json(json!([closed(45), closed(47)]))
                    } else {
                        Json(json!([]))
                    }
                },
            ),
        )
        .route(
            "/repos/octo/demo/issues/45",
            get(move || async move { Json(closed(45)) }),
        )
        .route(
            "/repos/octo/demo/issues/47/timeline",
            get(|| async { Json(json!([])) }),
        )
        .route(
            "/repos/octo/demo/issues/45/timeline",
            get(move || async move {
                let xref = |number| {
                    json!({
                        "event":"cross-referenced", "created_at":at, "actor":{"login":"author"},
                        "source":{"issue":{"number":number,"body":"Closes #45","pull_request":{},
                            "repository":{"full_name":"octo/demo"}}}
                    })
                };
                Json(json!([xref(71), xref(72)]))
            }),
        )
        .route(
            "/graphql",
            post(move || async move {
                let empty = json!({"closingIssuesReferences":{
                    "totalCount":0,"pageInfo":{"hasNextPage":false},"nodes":[]
                }});
                let second = available.load(Ordering::SeqCst).then_some(&empty);
                Json(json!({"data":{"repository":{"pr71":empty,"pr72":second}}}))
            }),
        )
        .route(
            "/repos/octo/demo/pulls/{number}",
            get(
                move |axum::extract::Path(number): axum::extract::Path<u64>| async move {
                    Json(json!({"number":number,"state":"open","created_at":at,"updated_at":at}))
                },
            ),
        );
    let (client, server) = serve_timeline(app).await;
    let reconciler =
        GitHubTimelineReconciler::new(Arc::clone(&store), client, ReconcilerConfig::default());
    let timeline = || store.get_issue_github_timeline(repo, 45);
    let now = at + Duration::minutes(1);
    let sweep = reconciler
        .reconcile_sweep(repo, at - Duration::hours(1), now)
        .await
        .unwrap();
    assert_eq!(sweep.issues_reconciled, 2);
    assert_eq!(sweep.failed_issues, 0);
    let initial = store.get_issue_lifecycle(repo, 45).await.unwrap().unwrap();
    assert_eq!(initial.status, IssueLifecycleStatus::Closed);
    assert!(initial.pr_number.is_some());
    let partial = timeline().await.unwrap();
    assert!(
        partial.contains(&legacy),
        "partial lookup must not repair old keys"
    );
    assert!(partial.iter().any(|row| row.pr_number == Some(72)));

    let later = now + Duration::minutes(5);
    let next = reconciler
        .reconcile_sweep(repo, now - Duration::seconds(30), later)
        .await
        .unwrap();
    assert_eq!(next.issues_reconciled, 0);
    assert_eq!(next.failed_issues, 0);
    complete.store(true, Ordering::SeqCst);
    let retry = reconciler
        .reconcile_active_issues(repo, later)
        .await
        .unwrap();
    assert_eq!(retry.issues_reconciled, 1);
    assert_eq!(
        retry.failed_issues, 0,
        "do not poll unrelated closed issues"
    );
    let assert_repaired = async || {
        let lifecycle = store.get_issue_lifecycle(repo, 45).await.unwrap().unwrap();
        assert_eq!(lifecycle.status, IssueLifecycleStatus::Closed);
        assert_eq!(lifecycle.pr_number, None);
        assert_eq!(lifecycle.pr_opened_at, None);
        let events = timeline().await.unwrap();
        assert_eq!(
            events.len(),
            4,
            "creation, closure and two distinct references"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| e.event_type == "cross-referenced")
                .count(),
            2
        );
        assert!(events.iter().all(|e| e.pr_number.is_none()));
    };
    assert_repaired().await;
    let done = reconciler
        .reconcile_active_issues(repo, later + Duration::minutes(1))
        .await
        .unwrap();
    assert_eq!(done.issues_reconciled, 0, "a complete read needs no ETag");
    assert_eq!(done.failed_issues, 0);
    let poll = || reconciler.reconcile_issue(repo, 45, None, later + Duration::minutes(2));
    poll().await.unwrap();
    assert_repaired().await;
    assert_eq!(
        store.get_issue_github_timeline(repo, 46).await.unwrap(),
        [other]
    );

    // A matching former key alone cannot invalidate another PR or a native link.
    let collision = StoredGitHubTimelineEvent {
        pr_number: Some(73),
        ..legacy.clone()
    };
    let native = StoredGitHubTimelineEvent {
        github_event_id: "CE_native".into(),
        ..legacy
    };
    store
        .upsert_github_timeline_events(&[collision.clone(), native.clone()])
        .await
        .unwrap();
    poll().await.unwrap();
    let preserved = timeline().await.unwrap();
    assert!(preserved.contains(&collision));
    assert!(preserved.contains(&native));
    server.abort();
}

async fn followup_queries(store: Arc<dyn TelemetryStore>) {
    let repo = "test/delivery";
    let from = dt("2026-12-12T12:00:00Z");
    let to = from + Duration::hours(1);
    let query = TimeRangeQuery {
        repo: Some(repo.into()),
        agent: Some("author".into()),
        from: Some(from),
        to: Some(to),
    };
    let kpis = KpisQueryService::new(store.clone());
    let summary = async |range: &TimeRangeQuery| {
        let response = kpis.get_kpis_summary(range, to).await.unwrap();
        serde_json::to_value(response).unwrap()["followups"].clone()
    };
    let empty = summary(&query).await;
    assert_eq!(empty["completions"], 0);
    assert!(empty["mean_proposed"].is_null());
    assert!(empty["mean_filed"].is_null());
    assert!(empty["zero_proposal_fraction"].is_null());

    let completion = |id, number, at, fields: serde_json::Value| {
        let mut event = make_event(
            id,
            events::ISSUE_COMPLETED,
            repo,
            "author",
            at,
            Some(number),
            Some(Stage::Followup),
        );
        event.fields.clone_from(fields.as_object().unwrap());
        event
    };
    let zero = completion(
        "zero",
        1,
        from,
        json!({
            "outcome": "completed", "followup_proposals": 0, "followup_issues_filed": 0,
            "followup_issue_numbers": [], "followup_filing_outcome": "not_needed"
        }),
    );
    let mut partial = completion(
        "partial",
        2,
        to,
        json!({
            "outcome": "completed", "followup_proposals": 2, "followup_issues_filed": 1,
            "followup_issue_numbers": [21], "followup_filing_outcome": "partial"
        }),
    );
    partial.pr_number = Some(12);
    let mut duplicate = partial.clone();
    duplicate.event_id = "repeat".into();
    duplicate.pr_number = Some(13);
    let skipped = completion(
        "skip",
        3,
        from,
        json!({
            "outcome": "completed_followup_skipped", "followup_proposals": null,
            "followup_issues_filed": 0, "followup_filing_outcome": "not_attempted"
        }),
    );
    let unknown = completion("unknown", 4, to, json!({"outcome":"completed"}));
    let reconciled = |id, number| {
        make_event(
            id,
            events::ISSUE_COMPLETED_RECONCILED,
            repo,
            "reconciler",
            to,
            Some(number),
            None,
        )
    };
    let mut other_repo = completion("other-repo", 1, to, partial.fields.clone().into());
    other_repo.repo = "test/other".into();
    other_repo.issue_trace_id = Some(compute_issue_trace_id(&other_repo.repo, 1));
    let mut other_author = completion("other-author", 5, to, zero.fields.clone().into());
    other_author.agent = "other".into();
    let mut other_workflow = completion("other-workflow", 6, to, zero.fields.clone().into());
    other_workflow.workflow = WorkflowId::new("other").unwrap();
    store
        .ingest_events(&[
            zero,
            completion("less-evidence", 1, to, json!({"outcome":"completed"})),
            partial,
            duplicate,
            skipped,
            unknown,
            reconciled("later", 2),
            other_repo,
            other_author,
            other_workflow,
            completion("before", 7, from - Duration::seconds(1), json!({})),
            completion("after", 8, to + Duration::seconds(1), json!({})),
        ])
        .await
        .unwrap();
    assert_eq!(
        summary(&query).await,
        json!({
            "completions": 4, "measured_discoveries": 2, "measured_filings": 2,
            "total_proposed": 2, "total_filed": 1, "mean_proposed": 1.0, "mean_filed": 0.5,
            "zero_proposals": 1, "zero_proposal_fraction": 0.5,
            "skipped_or_failed": 1, "unknown_discoveries": 1
        })
    );
    let all = TimeRangeQuery {
        repo: None,
        agent: None,
        ..query.clone()
    };
    let combined = summary(&all).await;
    assert_eq!(combined["completions"], 6);
    assert_eq!(combined["total_proposed"], 4);

    let legacy = completion(
        "legacy",
        9,
        to,
        json!({
            "outcome": "completed", "followup_issues_filed": 2, "followup_issue_numbers": [31, 32]
        }),
    );
    let failed = completion(
        "failed",
        10,
        to,
        json!({
            "outcome": "completed", "followup_proposals": 1, "followup_issues_filed": 0,
            "followup_filing_outcome": "failed"
        }),
    );
    store
        .ingest_events(&[legacy, failed, reconciled("synthetic", 11)])
        .await
        .unwrap();
    let scoped = summary(&query).await;
    assert_eq!(scoped["measured_discoveries"], 3);
    assert_eq!(scoped["measured_filings"], 4);
    assert_eq!(scoped["total_filed"], 3);
    assert_eq!(scoped["mean_filed"], 0.75);
    assert_eq!(summary(&all).await["unknown_discoveries"], 3);

    let issues = IssuesQueryService::new(store.clone());
    let timeline = async |number| {
        let lifecycle = make_lifecycle(
            repo,
            number,
            IssueLifecycleStatus::Merged,
            Some("author"),
            from,
        );
        store.upsert_issue_lifecycle(&lifecycle).await.unwrap();
        let response = issues
            .get_issue_timeline(repo, number, to)
            .await
            .unwrap()
            .unwrap();
        serde_json::to_value(response).unwrap()["followups"].clone()
    };
    assert_eq!(timeline(1).await["proposed"], 0);
    assert_eq!(
        timeline(2).await,
        json!({
            "discovery_outcome": "measured", "proposed": 2, "filed": 1,
            "filing_outcome": "partial", "issue_numbers": [21]
        })
    );
    assert_eq!(timeline(3).await["discovery_outcome"], "skipped_or_failed");
    let old = timeline(9).await;
    assert_eq!(old["discovery_outcome"], "unknown");
    assert!(old["proposed"].is_null());
    assert_eq!(old["filed"], 2);
    assert_eq!(old["issue_numbers"], json!([31, 32]));
    assert_eq!(timeline(10).await["filing_outcome"], "failed");
    let synthetic = timeline(11).await;
    assert_eq!(synthetic["discovery_outcome"], "unknown");
    assert!(synthetic["filed"].is_null());
    let with_owner = summary(&query).await;
    assert_eq!(with_owner["unknown_discoveries"], 3);
    assert_eq!(with_owner["measured_filings"], 4);
}

#[tokio::test]
async fn followup_store_conformance() {
    followup_queries(Arc::new(InMemoryTelemetryStore::default())).await;
    followup_queries(Arc::new(SqliteTelemetryStore::open_in_memory().unwrap())).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        followup_queries(Arc::new(env.store.clone())).await;
        env.teardown().await;
    }
}

#[tokio::test]
async fn escalation_store_conformance() {
    let expected = escalation_conformance(Arc::new(InMemoryTelemetryStore::default())).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("escalations.db");
    assert_eq!(
        escalation_conformance(Arc::new(SqliteTelemetryStore::open(&path).unwrap())).await,
        expected
    );
    let reopened = SqliteTelemetryStore::open(&path).unwrap();
    assert_eq!(
        query_escalations(&reopened, "test/escalations", None)
            .await
            .unwrap(),
        expected
    );
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        assert_eq!(
            escalation_conformance(Arc::new(env.store.clone())).await,
            expected
        );
        env.teardown().await;
    }
}

#[tokio::test]
async fn topology_backfill_store_conformance() {
    use fabrica_core::telemetry_api::TopologyWrite;
    use fabrica_telemetry::{GitHubTimelineReconciler, ReconcilerConfig};

    let (client, server) = serve_timeline(axum::Router::new()).await;
    let check = async |open: &dyn Fn() -> Arc<dyn TelemetryStore>| {
        let repo = "test/topology";
        let at = dt("2026-12-14T12:00:00Z");
        let config = ReconcilerConfig {
            topology_backfill_limit: 2,
            ..ReconcilerConfig::for_repos([repo])
        };
        let store = open();
        let mut historical =
            make_lifecycle(repo, 1, IssueLifecycleStatus::Merged, Some("owner"), at);
        historical.issue_trace_id = "trace-a".into();
        historical.rework_ms = 1234;
        store.upsert_issue_lifecycle(&historical).await.unwrap();
        let mut empty = make_lifecycle(repo, 2, IssueLifecycleStatus::Closed, None, at);
        empty.issue_trace_id = "trace-b".into();
        empty.closed_at = Some(at);
        store.upsert_issue_lifecycle(&empty).await.unwrap();
        store
            .upsert_github_timeline_events(&[StoredGitHubTimelineEvent {
                repo: repo.into(),
                entity_type: "issue".into(),
                entity_number: 2,
                github_event_id: "123".into(),
                event_type: "labeled".into(),
                actor: None,
                label_name: Some("needs-human".into()),
                pr_number: None,
                merge_commit_sha: None,
                state_reason: None,
                occurred_at: at - Duration::minutes(1),
            }])
            .await
            .unwrap();
        let mut claim = make_event(
            "claim",
            events::WORK_CLAIMED,
            repo,
            "agent",
            at - Duration::minutes(10),
            Some(1),
            Some(Stage::Implementation),
        );
        claim.issue_trace_id = Some(historical.issue_trace_id.clone());
        let mut event_only = claim.clone();
        event_only.event_id = "event-only".into();
        event_only.issue_number = Some(4);
        event_only.issue_trace_id = Some("trace-c".into());
        let mut run = make_event(
            "first",
            events::STAGE_TRANSITION,
            repo,
            "agent",
            at,
            None,
            None,
        );
        run.workflow = WorkflowId::new("pipeline").unwrap();
        run.fields.insert("workflow_run_id".into(), json!("run"));
        run.fields.insert("to".into(), json!("gather"));
        let mut next = run.clone();
        next.event_id = "second".into();
        next.ts += Duration::minutes(1);
        next.fields.insert("to".into(), json!("publish"));
        let mut foreign = run.clone();
        foreign.event_id = "foreign".into();
        foreign.repo = "other/repo".into();
        store
            .ingest_events(&[claim, next, foreign, event_only])
            .await
            .unwrap();
        store
            .ingest_events(std::slice::from_ref(&run))
            .await
            .unwrap();
        let pending = store.list_topology_backfill_units(None, 10).await.unwrap();
        assert_eq!(
            pending
                .iter()
                .map(|u| u.unit_key.as_str())
                .collect::<Vec<_>>(),
            ["trace-a", "trace-b", "trace-c", "run", "run"]
        );
        let reconciler =
            GitHubTimelineReconciler::new(store.clone(), client.clone(), config.clone());
        let cursor = reconciler
            .backfill_topology(at, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cursor, pending[1]);
        assert_eq!(
            store
                .topology_backfill_batch(&config.repos, Some(&cursor), 2)
                .await
                .unwrap(),
            [pending[2].clone(), pending[4].clone()]
        );
        assert_eq!(
            store.list_topology_backfill_units(None, 10).await.unwrap(),
            pending[2..]
        );
        let summary = store.get_issue_lifecycle(repo, 1).await.unwrap().unwrap();
        historical.has_runner_telemetry = true;
        historical.first_pass_ms = 600_000;
        historical.rework_unavailable = true;
        assert_eq!(summary, historical);
        empty.pre_claim_human_wait_ms = 60_000;
        assert_eq!(
            store.get_issue_lifecycle(repo, 2).await.unwrap(),
            Some(empty)
        );
        let page = store
            .query_topology_projections(&TopologyQuery::default(), 10)
            .await
            .unwrap();
        assert_eq!(page.untracked_units_excluded, 1);
        assert_eq!(page.units.len(), 1);
        assert_eq!(page.units[0].unit_key, "trace-a");
        drop(reconciler);
        drop(store);

        let store = open();
        let reconciler = GitHubTimelineReconciler::new(store.clone(), client.clone(), config);
        let kpis = KpisQueryService::new(Arc::new(NoIssueReplay(store.clone())));
        let phases = kpis
            .get_kpis_summary(&TimeRangeQuery::default(), at)
            .await
            .unwrap()
            .phase_breakdown;
        assert_eq!(phases.rework_ms.mean_ms, Some(0.0));
        assert_eq!(phases.active_agent_execution_ms.mean_ms, Some(1_500_000.0));
        let query = TopologyQuery {
            workflow: run.workflow,
            ..Default::default()
        };
        for _ in 0..2 {
            assert!(
                reconciler
                    .backfill_topology(at, None)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                store.list_topology_backfill_units(None, 10).await.unwrap(),
                pending[3..4]
            );
            let trace = store.get_issue_lifecycle(repo, 4).await.unwrap().unwrap();
            assert_eq!(trace.issue_trace_id, "trace-c");
            assert!(trace.has_runner_telemetry);
            let page = store.query_topology_projections(&query, 10).await.unwrap();
            assert_eq!(page.units.len(), 1);
            let projected = &page.units[0];
            assert_eq!(projected.repo, repo);
            assert_eq!(projected.issue_number, None);
            assert_eq!(projected.stage_executions[0].wall_clock_ms, 60_000);
            assert_eq!(projected.transitions[0].to_node, "publish");
            let mut stale = projected.clone();
            stale.transitions.clear();
            assert!(
                !store
                    .write_unit_topology_projection(&stale, None, TopologyWrite::Backfill(None))
                    .await
                    .unwrap()
            );
        }

        let mut old = make_lifecycle(repo, 3, IssueLifecycleStatus::Open, None, at);
        let mut newer = old.clone();
        newer.owner_agent = Some("newer".into());
        store.upsert_issue_lifecycle(&newer).await.unwrap();
        let projection = topology_unit(3, at);
        let guard = TopologyWrite::Backfill(Some(Box::new(old.clone())));
        old.has_runner_telemetry = true;
        assert!(
            !store
                .write_unit_topology_projection(&projection, Some(&old), guard)
                .await
                .unwrap()
        );
        assert_eq!(
            store.get_issue_lifecycle(repo, 3).await.unwrap(),
            Some(newer)
        );
        assert_eq!(
            store
                .list_topology_backfill_units(Some(repo), 10)
                .await
                .unwrap()[0]
                .issue_number,
            Some(3)
        );
    };
    let memory = Arc::new(InMemoryTelemetryStore::default());
    check(&|| memory.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("backfill.db");
    check(&|| Arc::new(SqliteTelemetryStore::open(&path).unwrap())).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        check(&|| Arc::new(env.store.clone())).await;
        env.teardown().await;
    }
    server.abort();
}

async fn delivery_cost_conformance(store: &dyn TelemetryStore) {
    use fabrica_core::delivery_cost::{CostPass, DeliveryCostQuery};
    use fabrica_core::topology::{WorkflowUnitAttributionInput, attribute_workflow_unit};

    let repo = "test/topology";
    let from = dt("2026-05-01T00:00:00Z");
    let query = DeliveryCostQuery {
        repo: Some(repo.into()),
        author: Some("author".into()),
        from,
        to: from + Duration::days(7),
    };
    let mut records = Vec::new();
    for number in 1..=6 {
        let merge = if number == 5 {
            query.to
        } else {
            from + Duration::hours(2)
        };
        let mut lifecycle = make_lifecycle(
            repo,
            number,
            IssueLifecycleStatus::Merged,
            Some("author"),
            merge,
        );
        lifecycle.has_runner_telemetry = true;
        let start = records.len();
        match number {
            1 => {
                lifecycle.handoff_at = Some(from + Duration::hours(1));
                lifecycle.merged_by = Some("maintainer".into());
            }
            3 => {
                lifecycle.status = IssueLifecycleStatus::InProgress;
                lifecycle.merged_at = None;
            }
            4 => lifecycle.owner_agent = Some("peer".into()),
            6 => {
                lifecycle.workflow = WorkflowId::new("other").unwrap();
            }
            _ => {}
        }
        for (index, (stage, agent, credits)) in [
            (Stage::Implementation, "author", Some(4.0)),
            (Stage::Review, "peer", (number != 2).then_some(2.0)),
            (Stage::Feedback, "author", Some(2.0)),
        ]
        .into_iter()
        .enumerate()
        {
            let ts = from + Duration::minutes(i64::try_from(index).unwrap() * 10 - 5);
            let mut event = make_event(
                &format!("{number}-{index}"),
                events::COPILOT_COMPLETED,
                repo,
                agent,
                ts,
                Some(number),
                Some(stage),
            );
            event.workflow = lifecycle.workflow.clone();
            event.copilot_session_id = Some(event.event_id.clone());
            event.fields.insert("ai_credits".into(), json!(credits));
            event.fields.insert("duration_ms".into(), json!(60_000));
            event
                .fields
                .insert("model".into(), json!(format!("model-{agent}")));
            if index > 0 {
                event.pr_number = lifecycle.pr_number;
            }
            records.push(event);
        }
        for (minute, name, stage, fields) in [
            (
                -10,
                events::WORK_CLAIMED,
                Stage::Implementation,
                json!({"tier":3}),
            ),
            (
                6,
                events::REVIEW_SUBMITTED,
                Stage::Review,
                json!({"verdict":"REQUEST_CHANGES"}),
            ),
            (
                7,
                events::STAGE_TRANSITION,
                Stage::Feedback,
                json!({"to":"feedback"}),
            ),
            (
                14,
                events::COMMAND_COMPLETED,
                Stage::Feedback,
                json!({"source":"runner_gate","passed":false,"exit_code":1,"duration_ms":60000}),
            ),
            (
                16,
                events::COMMAND_COMPLETED,
                Stage::Feedback,
                json!({"source":"runner_gate","passed":true,"exit_code":0,"duration_ms":60000}),
            ),
            (
                20,
                events::REVIEW_SUBMITTED,
                Stage::Review,
                json!({"verdict":"APPROVE"}),
            ),
            (
                120,
                events::PR_MERGED_RECONCILED,
                Stage::Feedback,
                json!({}),
            ),
        ] {
            let mut event = make_event(
                &format!("{number}-at-{minute}"),
                name,
                repo,
                if stage == Stage::Review {
                    "peer"
                } else {
                    "author"
                },
                from + Duration::minutes(minute),
                Some(number),
                Some(stage),
            );
            event.fields.clone_from(fields.as_object().unwrap());
            event.pr_number = lifecycle.pr_number;
            records.push(event);
        }
        let unit = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: repo.into(),
            workflow: lifecycle.workflow.clone(),
            unit_key: lifecycle.issue_trace_id.clone(),
            issue_number: Some(number),
            merged_at: lifecycle.merged_at,
            closed_at: None,
            as_of: Some(merge),
            runner_events: records[start..].to_vec(),
            github_events: Vec::new(),
        });
        if number == 1 {
            assert!(
                unit.loop_cycles
                    .iter()
                    .any(|c| c.loop_id == "local_check_retry")
            );
            assert!(
                unit.loop_cycles
                    .iter()
                    .any(|c| c.loop_id == "review_feedback")
            );
        }
        store
            .replace_unit_topology_projection(&unit, Some(&lifecycle))
            .await
            .unwrap();
    }
    let mut replay = records[2].clone();
    replay.event_id = "retry-replay".into();
    records.push(replay);
    for (id, stage, time) in [
        ("followup", Stage::Followup, from),
        ("late", Stage::Feedback, query.to),
    ] {
        let mut other = records[0].clone();
        other.event_id = id.into();
        other.copilot_session_id = Some(id.into());
        other.stage = Some(stage.into());
        other.ts = time;
        records.push(other);
    }
    store.ingest_events(&records).await.unwrap();
    store.ingest_events(&records).await.unwrap();
    let snapshot = store.delivery_costs(&query).await.unwrap();
    let totals = snapshot.totals.unwrap();
    assert_eq!((totals.delivered, totals.measured), (2, 1));
    assert_eq!(totals.credits_per_change(), Some(8.0));
    assert_eq!((totals.invocations, totals.priced), (6, 5));
    assert!((totals.partial_credits - 6.0).abs() < f64::EPSILON);
    assert_eq!(totals.rework_share(), Some(0.25));
    assert!((totals.groups.values().sum::<f64>() - 8.0).abs() < f64::EPSILON);
    assert!(
        totals
            .groups
            .iter()
            .any(|(key, &credits)| key.pass == CostPass::Rework
                && key.stage.as_ref().unwrap().as_str() == "feedback"
                && (credits - 2.0).abs() < f64::EPSILON)
    );
    assert!(
        totals
            .groups
            .iter()
            .any(|(key, &credits)| key.model.as_deref() == Some("model-peer")
                && key.pass == CostPass::FirstPass
                && (credits - 2.0).abs() < f64::EPSILON)
    );
    let empty = DeliveryCostQuery {
        repo: Some("test/empty".into()),
        ..query
    };
    let totals = store.delivery_costs(&empty).await.unwrap().totals.unwrap();
    assert_eq!(totals.delivered, 0);
    assert_eq!(totals.credits_per_change(), None);
    assert_eq!(totals.rework_share(), None);
    let invalid = DeliveryCostQuery {
        to: from + Duration::days(91),
        ..empty
    };
    assert!(matches!(
        store.delivery_costs(&invalid).await,
        Err(TelemetryStoreError::Validation(_))
    ));
}

async fn delivery_cost_gaps(store: &dyn TelemetryStore) {
    use fabrica_core::delivery_cost::{CostPass, DeliveryCostQuery};
    let from = dt("2026-05-01T00:00:00Z");
    let repo = "test/gaps";
    let query = DeliveryCostQuery {
        repo: Some(repo.into()),
        author: None,
        from,
        to: from + Duration::days(1),
    };
    for number in 1..=6 {
        let mut lc = make_lifecycle(repo, number, IssueLifecycleStatus::Merged, None, from);
        lc.has_runner_telemetry = number != 6;
        if number == 4 {
            lc.pr_number = Some(103);
        }
        store.upsert_issue_lifecycle(&lc).await.unwrap();
    }
    let mut zero = make_event(
        "zero",
        events::COPILOT_COMPLETED,
        repo,
        "agent",
        from,
        Some(1),
        Some(Stage::Implementation),
    );
    zero.fields.insert("ai_credits".into(), json!(0));
    let mut invoked = make_event(
        "start",
        events::COPILOT_INVOKED,
        repo,
        "agent",
        from,
        Some(2),
        Some(Stage::Implementation),
    );
    invoked.copilot_session_id = Some("session".into());
    store.ingest_events(&[zero, invoked.clone()]).await.unwrap();
    let totals = store.delivery_costs(&query).await.unwrap().totals.unwrap();
    assert_eq!(
        (totals.delivered, totals.measured, totals.ambiguous),
        (5, 1, 1)
    );
    assert_eq!((totals.no_invocations, totals.backfilling), (1, 1));
    assert_eq!((totals.invocations, totals.priced), (2, 1));
    assert_eq!(totals.credits_per_change(), Some(0.0));
    assert_eq!(totals.rework_share(), None);

    let mut late = invoked;
    late.event = events::COPILOT_COMPLETED.into();
    late.event_id = "late-usage".into();
    late.fields.insert("ai_credits".into(), json!(6));
    store.ingest_events(&[late.clone()]).await.unwrap();
    let totals = store.delivery_costs(&query).await.unwrap().totals.unwrap();
    assert_eq!(totals.credits_per_change(), Some(3.0));
    assert_eq!(totals.attributed_changes, 0);
    assert!(
        totals
            .groups
            .keys()
            .all(|g| g.pass == CostPass::Unattributed && g.model.is_none())
    );

    late.event_id = "conflict".into();
    late.fields.insert("ai_credits".into(), json!(8));
    store.ingest_events(&[late]).await.unwrap();
    let totals = store.delivery_costs(&query).await.unwrap().totals.unwrap();
    assert_eq!(totals.conflicted_invocations, 1);
    assert_eq!(totals.measured, 1);
}

#[tokio::test]
async fn delivery_cost_overflow_withholds_the_entire_aggregate() {
    use fabrica_core::delivery_cost::DeliveryCostQuery;
    use fabrica_core::telemetry_api::MAX_TOPOLOGY_UNITS;

    let from = dt("2026-05-01T00:00:00Z");
    let store = InMemoryTelemetryStore::default();
    for n in 1..=u64::try_from(MAX_TOPOLOGY_UNITS + 1).unwrap() {
        let lifecycle = make_lifecycle("test/large", n, IssueLifecycleStatus::Merged, None, from);
        store.upsert_issue_lifecycle(&lifecycle).await.unwrap();
    }
    let result = store
        .delivery_costs(&DeliveryCostQuery {
            repo: None,
            author: None,
            from,
            to: from + Duration::days(1),
        })
        .await
        .unwrap();
    assert_eq!(result.lifecycle_rows, MAX_TOPOLOGY_UNITS + 1);
    assert_eq!(result.evidence_rows, 0);
    assert!(result.totals.is_none());
}

#[tokio::test]
async fn delivery_cost_store_conformance() {
    let memory = InMemoryTelemetryStore::default();
    let sqlite = SqliteTelemetryStore::open_in_memory().unwrap();
    for store in [&memory as &dyn TelemetryStore, &sqlite] {
        delivery_cost_conformance(store).await;
        delivery_cost_gaps(store).await;
    }
    if let Some(env) = IsolatedPostgresSchema::empty(1).await {
        env.store.migrate().await.unwrap();
        delivery_cost_conformance(&env.store).await;
        delivery_cost_gaps(&env.store).await;
        env.teardown().await;
    }
}

#[tokio::test]
async fn topology_store_conformance() {
    let memory = InMemoryTelemetryStore::default();
    topology_conformance(&memory).await;
    run_event_conformance(&memory).await;
    let sqlite = SqliteTelemetryStore::open_in_memory().unwrap();
    topology_conformance(&sqlite).await;
    run_event_conformance(&sqlite).await;
    if let Some(env) = IsolatedPostgresSchema::empty(1).await {
        assert_eq!(env.store.migrate().await.unwrap(), PG_LATEST_SCHEMA_VERSION);
        topology_conformance(&env.store).await;
        run_event_conformance(&env.store).await;
        env.teardown().await;
    }
}

const LEGACY_TOPOLOGY: &str = r#"
    INSERT INTO issue_lifecycles (repo, issue_number, issue_trace_id, status, updated_at,
        pre_claim_triage_wait_ms, pre_claim_backlog_wait_ms, active_agent_execution_ms, remote_ci_wait_ms,
        peer_review_queue_wait_ms, human_wait_ms, unattributed_gap_ms, rework_ms, rework_rounds,
        review_rounds, escalation_count, total_ai_credits, total_input_tokens, total_output_tokens)
    VALUES ('test/topology', 1, 'trace-1', 'open', '2026-12-14T12:00:00.000000000Z',
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    INSERT INTO telemetry_events (event_id, telemetry_schema_version, ts, level, event, agent, repo,
        run_id, workflow, issue_number, issue_trace_id, fields_json)
    VALUES ('legacy-run', 1, '2026-12-14T12:00:00.000000000Z', 'info', 'security_review.failed',
        'agent', 'test/topology', 'runner', 'security_review', NULL, NULL, '{"workflow_run_id":"run-1"}'),
        ('legacy-issue', 1, '2026-12-14T12:00:00.000000000Z', 'info', 'issue.claimed',
        'agent', 'test/topology', 'runner', 'feature_delivery', 2, 'trace-2', '{}');
"#;

async fn check_topology_upgrade(store: &dyn TelemetryStore) {
    let repo = "test/topology";
    let mut summary = store.get_issue_lifecycle(repo, 1).await.unwrap().unwrap();
    assert_eq!(summary.workflow, WorkflowId::default());
    assert!(!summary.has_runner_telemetry);
    assert_eq!(summary.loop_breakdown, Vec::new());
    let pending = store.list_topology_backfill_units(None, 10).await.unwrap();
    assert_eq!(
        pending
            .iter()
            .map(|u| (u.unit_key.as_str(), u.issue_number))
            .collect::<Vec<_>>(),
        [("trace-1", Some(1)), ("trace-2", Some(2)), ("run-1", None)]
    );
    let events = store
        .get_workflow_run_events(repo, &pending[2].workflow, "run-1")
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].record.event_id, "legacy-run");
    let mut unit = topology_unit(1, summary.updated_at);
    unit.unit_key.clone_from(&summary.issue_trace_id);
    unit.workflow = WorkflowId::new("custom").unwrap();
    summary.workflow.clone_from(&unit.workflow);
    summary.has_runner_telemetry = true;
    store
        .replace_unit_topology_projection(&unit, Some(&summary))
        .await
        .unwrap();

    // Fail while binding the lifecycle, after replacing all three child row sets.
    let mut bad_summary = summary.clone();
    bad_summary.first_pass_ms = u64::MAX;
    let mut revised = unit.clone();
    revised.transitions.clear();
    assert!(
        store
            .replace_unit_topology_projection(&revised, Some(&bad_summary))
            .await
            .is_err()
    );
    assert_eq!(
        store.get_issue_lifecycle(repo, 1).await.unwrap(),
        Some(summary)
    );
    let query = TopologyQuery {
        workflow: unit.workflow.clone(),
        status: TopologyStatus::Active,
        ..Default::default()
    };
    assert_eq!(
        store
            .query_topology_projections(&query, 10)
            .await
            .unwrap()
            .units,
        [unit]
    );
}

fn check_topology_indexes(definitions: &[String]) {
    let indexes = definitions.join("\n").to_lowercase().replace(
        "(coalesce(merged_at, closed_at, updated_at))",
        "coalesce(merged_at, closed_at, updated_at)",
    );
    for columns in [
        "workflow, coalesce(merged_at, closed_at, updated_at) desc, repo, issue_number desc",
        "repo, workflow, status, coalesce(merged_at, closed_at, updated_at) desc",
        "workflow, backward_loop_ms desc, repo, issue_number desc",
        "workflow, cycle_time_ms desc, repo, issue_number desc",
        "workflow, lead_time_ms desc, repo, issue_number desc",
        "workflow, backward_loop_cycles desc, repo, issue_number desc",
        "repo, workflow, workflow_run_id, ts",
    ] {
        assert!(
            indexes.contains(columns),
            "missing index on {columns}: {indexes}"
        );
    }
}

fn init_sqlite_schema(conn: &rusqlite::Connection, version: u32) {
    conn.execute_batch(
        "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
    )
    .unwrap();
    for migration in fabrica_telemetry_sqlite::MIGRATIONS
        .iter()
        .filter(|m| m.version <= version)
    {
        conn.execute_batch(migration.sql).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations VALUES (?1, CURRENT_TIMESTAMP)",
            [migration.version],
        )
        .unwrap();
    }
}

async fn init_postgres_schema(pool: &PgPool, version: u32) {
    // Like the production migrator, keep transaction-scoped locks (0010) valid.
    let mut tx = pool.begin().await.unwrap();
    for migration in fabrica_telemetry_postgres::MIGRATIONS
        .iter()
        .filter(|m| m.version <= version)
    {
        tx.execute(migration.sql).await.unwrap();
        sqlx_core::query::query("INSERT INTO schema_migrations (version) VALUES ($1)")
            .bind(i32::try_from(migration.version).unwrap())
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn fleet_escalation_upgrade() {
    const LEGACY: &str = "
        INSERT INTO issue_lifecycles (repo, issue_number, issue_trace_id, status, updated_at,
            pre_claim_triage_wait_ms, pre_claim_backlog_wait_ms, active_agent_execution_ms, remote_ci_wait_ms,
            peer_review_queue_wait_ms, human_wait_ms, unattributed_gap_ms, rework_ms, rework_rounds,
            review_rounds, escalation_count, total_ai_credits, total_input_tokens, total_output_tokens)
        VALUES ('test/legacy', 1, 'trace-1', 'escalated', '2026-12-14T12:01:00.000000000Z',
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0);
        INSERT INTO telemetry_events (event_id, telemetry_schema_version, ts, level, event, agent,
            repo, run_id, workflow, issue_number, pr_number, fields_json)
        VALUES ('older', 1, '2026-12-14T12:00:00.000000000Z', 'info', 'escalation.triggered',
            'a','test/legacy','run','feature_delivery',1,2,'{}'),
            ('newer', 1, '2026-12-14T12:01:00.000000000Z', 'info', 'escalation.triggered',
            'b','test/legacy','run','feature_delivery',1,2,'{}');
        INSERT INTO github_timeline_events (repo, entity_type, entity_number, github_event_id,
            event_type, label_name, occurred_at)
        VALUES ('test/legacy','pr',2,'label','labeled','needs-human','2026-12-14T11:59:00.000000000Z');";
    async fn check(store: &dyn TelemetryStore) {
        let repo = "test/legacy";
        for agent in ["a", "b"] {
            store
                .upsert_fleet_state(&make_fleet_state(
                    repo,
                    agent,
                    "run",
                    RunnerState::Idle,
                    None,
                    dt("2026-12-14T12:02:00Z"),
                ))
                .await
                .unwrap();
        }
        let work = store.list_fleet_escalations(None, None).await.unwrap();
        assert_eq!(work.len(), 1);
        let (summary, count) = &work[&(repo.into(), "b".into())];
        assert_eq!(summary.event_id, "newer");
        assert_eq!(*count, 1);
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        init_sqlite_schema(&conn, 7);
        conn.execute_batch(LEGACY).unwrap();
    }
    check(&SqliteTelemetryStore::open(&path).unwrap()).await;
    if let Some(env) = IsolatedPostgresSchema::empty(1).await {
        init_postgres_schema(env.store.pool(), 7).await;
        env.store.pool().execute(LEGACY).await.unwrap();
        env.store.migrate().await.unwrap();
        check(&env.store).await;
        env.teardown().await;
    }
}

#[tokio::test]
async fn fleet_escalation_replay_upgrade() {
    // Issue 1 completed after its trigger. Issue 2's native close precedes the
    // recurrence; its snapshot must not resolve the same work a second time.
    const STALE: &str = r#"
        INSERT INTO telemetry_events (event_id, telemetry_schema_version, ts, level, event, agent,
            repo, run_id, workflow, issue_number, fields_json)
        VALUES ('b',1,'2026-12-14T12:01:00.000000000Z','info','escalation.triggered',
                'one','test/replay','run','feature_delivery',1,'{}'),
               ('c',1,'2026-12-14T12:01:00.000000000Z','info','issue.completed',
                'closer','test/replay','run','feature_delivery',1,'{}'),
               ('first',1,'2026-12-14T12:00:00.000000000Z','info','escalation.triggered',
                'two','test/replay','run','feature_delivery',2,'{}'),
               ('m',1,'2026-12-14T12:01:00.000000000Z','info','escalation.triggered',
                'two','test/replay','run','feature_delivery',2,'{}');
        INSERT INTO github_timeline_events (repo, entity_type, entity_number, github_event_id,
            event_type, label_name, occurred_at)
        VALUES ('test/replay','issue',1,'block','labeled','needs-human','2026-12-14T12:00:00.000000000Z'),
               ('test/replay','issue',2,'a','closed',NULL,'2026-12-14T12:01:00.000000000Z'),
               ('test/replay','issue',2,'k','labeled','needs-human','2026-12-14T12:01:00.000000000Z'),
               ('test/replay','issue',2,'snapshot:issue:2:closed','closed',NULL,'2026-12-14T12:01:00.000000000Z');
        INSERT INTO agent_fleet_state (repo, agent, run_id, runner_version, host_profile_json,
            reported_state, active_issue_count, polling_interval_seconds, heartbeat_interval_seconds, last_seen_at)
        VALUES ('test/replay','one','run','1','{}','idle',0,60,30,'2026-12-14T12:02:00.000000000Z'),
               ('test/replay','two','run','1','{}','idle',0,60,30,'2026-12-14T12:02:00.000000000Z');
        INSERT INTO fleet_escalations (repo, work_key, issue_number, agent, occurred_at, event_id, outstanding, summary)
        VALUES ('test/replay',1,1,'one','2026-12-14T12:01:00.000000000Z','b',TRUE,
                '{"event_id":"b","occurred_at":"2026-12-14T12:01:00Z","issue_number":1,"state":"outstanding"}'),
               ('test/replay',2,2,'two','2026-12-14T12:01:00.000000000Z','m',FALSE,
                '{"event_id":"m","occurred_at":"2026-12-14T12:01:00Z","issue_number":2,"state":"resolved","resolved_at":"2026-12-14T12:01:00Z"}');
    "#;

    async fn check(store: &dyn TelemetryStore) {
        use DiagnosticTarget::Issue;
        use EscalationStatus::{Outstanding, Resolved};

        let repo = "test/replay";
        let fleet = store
            .list_fleet_escalations(Some(repo), None)
            .await
            .unwrap();
        let history = query_escalations(store, repo, None).await.unwrap();
        let resolved = Resolved {
            at: dt("2026-12-14T12:01:00Z"),
        };
        assert_eq!(history.items[&Issue(1)].latest.status, resolved);
        assert_eq!(history.items[&Issue(2)].previous[0].status, resolved);
        assert_eq!(history.items[&Issue(2)].latest.status, Outstanding);
        for (issue, agent, count) in [(1, "one", 0), (2, "two", 1)] {
            assert_eq!(
                fleet[&(repo.into(), agent.into())],
                (history.items[&Issue(issue)].latest.clone().into(), count)
            );
        }
    }

    for version in [8, 9] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replay.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            init_sqlite_schema(&conn, version);
            conn.execute_batch(STALE).unwrap();
        }
        check(&SqliteTelemetryStore::open(&path).unwrap()).await;
        // Identical results alone would not catch an unnecessary second rebuild.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_rebuild BEFORE UPDATE ON fleet_escalations
                 BEGIN SELECT RAISE(ABORT, 'unexpected projection rebuild'); END;",
            )
            .unwrap();
        let reopened = SqliteTelemetryStore::open(&path).unwrap();
        assert_eq!(
            reopened.schema_version().await.unwrap(),
            fabrica_telemetry_sqlite::LATEST_SCHEMA_VERSION
        );
        check(&reopened).await;

        if let Some(env) = IsolatedPostgresSchema::empty(1).await {
            init_postgres_schema(env.store.pool(), version).await;
            env.store.pool().execute(STALE).await.unwrap();
            for _ in 0..2 {
                assert_eq!(env.store.migrate().await.unwrap(), PG_LATEST_SCHEMA_VERSION);
                check(&env.store).await;
            }
            env.teardown().await;
        }
    }
}

#[tokio::test]
async fn topology_upgrade_conformance() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        init_sqlite_schema(&conn, 5);
        conn.execute_batch(LEGACY_TOPOLOGY).unwrap();
    }
    let sqlite = SqliteTelemetryStore::open(&path).unwrap();
    assert_eq!(sqlite.run_migrations().unwrap(), 0);
    let indexes = rusqlite::Connection::open(&path)
        .unwrap()
        .prepare(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL
                  AND tbl_name IN ('issue_lifecycles', 'telemetry_events')",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<String>, _>>()
        .unwrap();
    check_topology_indexes(&indexes);
    check_topology_upgrade(&sqlite).await;

    if let Some(env) = IsolatedPostgresSchema::empty(1).await {
        let pool = env.store.pool();
        init_postgres_schema(pool, 5).await;
        pool.execute(LEGACY_TOPOLOGY).await.unwrap();
        assert_eq!(env.store.migrate().await.unwrap(), PG_LATEST_SCHEMA_VERSION);
        assert_eq!(env.store.migrate().await.unwrap(), PG_LATEST_SCHEMA_VERSION);
        let indexes = sqlx_core::query_scalar::query_scalar(
            "SELECT indexdef FROM pg_indexes WHERE schemaname = current_schema()
             AND tablename IN ('issue_lifecycles', 'telemetry_events')",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        check_topology_indexes(&indexes);
        check_topology_upgrade(&env.store).await;
        env.teardown().await;
    }
}

const CI_BASELINE_CONTEXTS: &str = "
    INSERT INTO execution_baselines (event_id, repo, source, check_name, branch_context, duration_ms, ts)
    VALUES ('pr', 'test/ci', 'ci_run', 'CI', 'pr', 10, '2026-12-14T12:00:00Z'),
           ('main', 'test/ci', 'ci_run', 'CI', 'main', 20, '2026-12-14T12:00:00Z'),
           ('legacy', 'test/ci', 'ci_run', 'CI', NULL, 30, '2026-12-14T12:00:00Z'),
           ('poll', 'test/ci', 'ci_run', 'CI', 'main_baseline', 40, '2026-12-14T12:00:00Z'),
           ('unknown', 'test/ci', 'ci_run', 'CI', 'unknown', 50, '2026-12-14T12:00:00Z'),
           ('future', 'test/ci', 'ci_run', 'CI', 'future', 60, '2026-12-14T12:00:00Z'),
           ('check', 'test/ci', 'ci_check', 'CI', 'main_baseline', 70, '2026-12-14T12:00:00Z'),
           ('other', 'test/ci', 'ci', 'CI', 'future', 80, '2026-12-14T12:00:00Z')";

async fn check_ci_baseline_contexts(store: Arc<dyn TelemetryStore>, upgraded: bool) {
    let range = TimeRangeQuery::default();
    let stored = store.query_execution_baselines(None, &range).await.unwrap();
    let rows: BTreeMap<_, _> = stored
        .iter()
        .map(|row| {
            (
                row.event_id.as_str(),
                (row.source.as_str(), row.branch_context.as_deref()),
            )
        })
        .collect();
    let mut expected = BTreeMap::from([
        ("pr", ("ci_run", Some("pr"))),
        ("main", ("ci_run", Some("main"))),
        ("legacy", ("ci_run", None)),
        ("unknown", ("ci_run", Some("unknown"))),
        ("future", ("ci_run", Some("future"))),
        ("check", ("ci_check", Some("main_baseline"))),
        ("other", ("ci", Some("future"))),
    ]);
    if !upgraded {
        expected.insert("poll", ("ci_run", Some("main_baseline")));
    }
    assert_eq!(rows, expected);

    // NULL and the literal "unknown" would share a group if filtering happened too late.
    let service = BaselineProjectorService::new(store);
    for (source, context, expected) in [
        (
            "ci_run",
            None,
            vec![("main", 20), ("pr", 10), ("unknown", 30)],
        ),
        ("ci_run", Some("pr"), vec![("pr", 10)]),
        ("ci_run", Some("main_baseline"), vec![]),
        ("ci_run", Some("unknown"), vec![]),
        ("ci_run", Some("future"), vec![]),
        (
            "ci_check",
            Some("main_baseline"),
            vec![("main_baseline", 70)],
        ),
        ("ci", Some("future"), vec![("future", 80)]),
    ] {
        let filter = CiBaselineFilter {
            source: Some(source.into()),
            branch_context: context.map(str::to_owned),
            ..Default::default()
        };
        let response = service
            .query_ci_baselines(&range, &filter, DEFAULT_MAX_RECENT_SAMPLES)
            .await
            .unwrap();
        let groups: Vec<_> = response
            .groups
            .iter()
            .map(|group| {
                assert_eq!(group.distribution.count, 1, "{filter:?}");
                (
                    group.branch_context.as_str(),
                    group.recent_samples[0].duration_ms,
                )
            })
            .collect();
        assert_eq!(groups, expected, "{filter:?}");
    }
}

#[tokio::test]
async fn ci_baseline_contexts_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fresh.db");
    let sqlite = SqliteTelemetryStore::open(&path).unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(CI_BASELINE_CONTEXTS)
        .unwrap();
    assert_eq!(sqlite.run_migrations().unwrap(), 0);
    check_ci_baseline_contexts(Arc::new(sqlite), false).await;

    if let Some(env) = IsolatedPostgresSchema::empty(1).await {
        assert_eq!(env.store.migrate().await.unwrap(), PG_LATEST_SCHEMA_VERSION);
        env.store
            .pool()
            .execute(CI_BASELINE_CONTEXTS)
            .await
            .unwrap();
        assert_eq!(env.store.migrate().await.unwrap(), PG_LATEST_SCHEMA_VERSION);
        check_ci_baseline_contexts(Arc::new(env.store.clone()), false).await;
        env.teardown().await;
    }
}

#[tokio::test]
async fn ci_baseline_contexts_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        init_sqlite_schema(&conn, 6);
        conn.execute_batch(CI_BASELINE_CONTEXTS).unwrap();
    }
    let sqlite = SqliteTelemetryStore::open(&path).unwrap();
    assert_eq!(sqlite.run_migrations().unwrap(), 0);
    check_ci_baseline_contexts(Arc::new(sqlite), true).await;

    if let Some(env) = IsolatedPostgresSchema::empty(1).await {
        init_postgres_schema(env.store.pool(), 6).await;
        env.store
            .pool()
            .execute(CI_BASELINE_CONTEXTS)
            .await
            .unwrap();
        assert_eq!(env.store.migrate().await.unwrap(), PG_LATEST_SCHEMA_VERSION);
        check_ci_baseline_contexts(Arc::new(env.store.clone()), true).await;
        env.teardown().await;
    }
}

#[tokio::test]
async fn sqlite_store_conformance() {
    let store =
        Arc::new(SqliteTelemetryStore::open_in_memory().expect("open in-memory sqlite store"));
    Box::pin(run_conformance_suite(store, "sqlite")).await;

    let conwip_store = Arc::new(
        SqliteTelemetryStore::open_in_memory().expect("open fresh sqlite store for conwip suite"),
    );
    run_conwip_capacity_conformance_suite(conwip_store).await;

    let option_a_store = Arc::new(
        SqliteTelemetryStore::open_in_memory().expect("open fresh sqlite store for option A suite"),
    );
    run_option_a_phase_rework_conformance_suite(option_a_store).await;

    let atomic_store = Arc::new(
        SqliteTelemetryStore::open_in_memory()
            .expect("open fresh sqlite store for atomic projection suite"),
    );
    run_atomic_projection_conformance_suite(atomic_store).await;

    let throughput_store = Arc::new(
        SqliteTelemetryStore::open_in_memory()
            .expect("open fresh sqlite store for throughput suite"),
    );
    run_throughput_conformance_suite(throughput_store).await;
}

struct IsolatedPostgresSchema {
    admin_pool: PgPool,
    schema_name: String,
    store: PostgresTelemetryStore,
}

impl IsolatedPostgresSchema {
    async fn setup() -> Option<Self> {
        let env = Self::empty(8).await?;
        let version = env.store.migrate().await.expect("run postgres migrations");
        assert_eq!(version, PG_LATEST_SCHEMA_VERSION);
        Some(env)
    }

    async fn empty(max_connections: u32) -> Option<Self> {
        let Ok(url) = std::env::var(TEST_POSTGRES_URL_ENV) else {
            eprintln!("skipping postgres conformance test ({TEST_POSTGRES_URL_ENV} not set)");
            return None;
        };
        if url.trim().is_empty() {
            eprintln!("skipping postgres conformance test ({TEST_POSTGRES_URL_ENV} is empty)");
            return None;
        }

        let schema_name = format!("fabrica_conf_{}", Uuid::new_v4().simple());
        let base_opts = PgConnectOptions::from_str(&url).expect("valid FABRICA_TEST_POSTGRES_URL");

        let admin_pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(base_opts.clone())
            .await
            .expect("connect admin pool");

        admin_pool
            .execute(format!("CREATE SCHEMA \"{schema_name}\"").as_str())
            .await
            .expect("create isolated conformance schema");

        let schema_for_hook = schema_name.clone();
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .after_connect(move |conn, _meta| {
                let schema = schema_for_hook.clone();
                Box::pin(async move {
                    conn.execute(format!("SET search_path TO \"{schema}\"").as_str())
                        .await?;
                    Ok(())
                })
            })
            .connect_with(base_opts)
            .await
            .expect("connect isolated conformance pool");

        let store = PostgresTelemetryStore::from_pool(pool);

        Some(Self {
            admin_pool,
            schema_name,
            store,
        })
    }

    async fn teardown(self) {
        self.store.pool().close().await;
        let _ = self
            .admin_pool
            .execute(format!("DROP SCHEMA IF EXISTS \"{}\" CASCADE", self.schema_name).as_str())
            .await;
        self.admin_pool.close().await;
    }
}

#[tokio::test]
async fn postgres_store_conformance() {
    let Some(env) = IsolatedPostgresSchema::setup().await else {
        return;
    };

    Box::pin(run_conformance_suite(
        Arc::new(env.store.clone()),
        "postgres",
    ))
    .await;

    if let Some(conwip_env) = IsolatedPostgresSchema::setup().await {
        run_conwip_capacity_conformance_suite(Arc::new(conwip_env.store.clone())).await;
        conwip_env.teardown().await;
    }

    if let Some(option_a_env) = IsolatedPostgresSchema::setup().await {
        run_option_a_phase_rework_conformance_suite(Arc::new(option_a_env.store.clone())).await;
        option_a_env.teardown().await;
    }

    if let Some(atomic_env) = IsolatedPostgresSchema::setup().await {
        run_atomic_projection_conformance_suite(Arc::new(atomic_env.store.clone())).await;
        atomic_env.teardown().await;
    }

    if let Some(throughput_env) = IsolatedPostgresSchema::setup().await {
        run_throughput_conformance_suite(Arc::new(throughput_env.store.clone())).await;
        throughput_env.teardown().await;
    }

    // PostgreSQL-specific commit-safe seq watermark visibility check:
    // Hold the ingest seq lock in a transaction, spawn a concurrent ingest_events call,
    // verify readers do not observe a skipped/future seq while the lock is held, then
    // release the lock and confirm all newly committed events appear strictly in seq order.
    let baseline = env
        .store
        .list_events_after_seq(None, None, 0, 100)
        .await
        .unwrap();
    let high_water = baseline.last().map_or(0, |e| e.seq);

    let mut holder_tx = env.store.pool().begin().await.unwrap();
    acquire_ingest_seq_lock(&mut holder_tx).await.unwrap();

    let store_arc = Arc::new(env.store.clone());
    let writer_store = Arc::clone(&store_arc);
    let writer = tokio::spawn(async move {
        let ev = make_event(
            "conf-pg-watermark-1",
            events::WORK_CLAIMED,
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            dt("2026-12-12T10:10:00Z"),
            Some(99),
            Some(Stage::Implementation),
        );
        writer_store.ingest_events(&[ev]).await.unwrap()
    });

    tokio::time::sleep(std::time::Duration::from_millis(75)).await;
    let while_locked = store_arc
        .list_events_after_seq(None, None, high_water, 100)
        .await
        .unwrap();
    assert_eq!(
        while_locked.len(),
        0,
        "uncommitted ingest must not leak past seq watermark"
    );

    holder_tx.commit().await.unwrap();
    let outcome = writer.await.unwrap();
    assert_eq!(outcome.response.accepted, 1);

    let after_commit = store_arc
        .list_events_after_seq(None, None, high_water, 100)
        .await
        .unwrap();
    assert_eq!(after_commit.len(), 1);
    assert_eq!(after_commit[0].record.event_id, "conf-pg-watermark-1");
    assert!(after_commit[0].seq > high_water);

    env.teardown().await;
}
