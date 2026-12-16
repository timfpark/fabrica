use chrono::{DateTime, Duration, Utc};
use fabrica_core::config::LogLevel;
use fabrica_core::stage::{Stage, StageId};
use fabrica_core::telemetry::{
    CorrelationContext, HostProfile, LogRecord, MetricRecord, RunnerHeartbeatFields, RunnerState,
    RunnerStopReason, RunnerStoppedFields, WorkflowId, compute_issue_trace_id, event_fields,
    events, fields_from_serialize,
};
use fabrica_core::telemetry_api::{
    AgentFleetStateRecord, AgentIssueRole, AgentRoleFilter, BaselineSourceFilter,
    ExecutionBaselineRecord, IssueLifecycleStatus, IssueLifecycleSummary, IssueParticipantRecord,
    IssuesQuery, PaginationQuery, StoredGitHubTimelineEvent, TelemetryStore, TelemetryStoreError,
    TimeRangeQuery,
};
use fabrica_telemetry_sqlite::{
    SqliteStoreConfig, SqliteTelemetryStore, compute_host_profile_hash,
};
use serde_json::{Map, json};
use std::collections::BTreeMap;

fn dt(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .expect("valid rfc3339")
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

#[allow(clippy::too_many_arguments)]
fn make_heartbeat_event(
    event_id: &str,
    repo: &str,
    agent: &str,
    run_id: &str,
    runner_state: RunnerState,
    active_stage: Option<Stage>,
    issue_number: Option<u64>,
    ts: DateTime<Utc>,
) -> LogRecord {
    let hb = RunnerHeartbeatFields {
        state: runner_state,
        runner_version: "0.1.0".to_string(),
        host_profile: sample_host_profile(),
        stage_started_at: active_stage.map(|_| ts - Duration::seconds(10)),
        model: Some("gemini-4-neon".to_string()),
        active_issue_count: u32::from(issue_number.is_some()),
        polling_interval_seconds: 60,
        heartbeat_interval_seconds: 30,
        max_active_backlog_items: Some(3),
        last_error: None,
    };
    let corr = CorrelationContext {
        agent: agent.to_string(),
        repo: repo.to_string(),
        run_id: run_id.to_string(),
        stage: active_stage.map(Into::into),
        issue_number,
        ..Default::default()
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

fn make_stopped_event(
    event_id: &str,
    repo: &str,
    agent: &str,
    run_id: &str,
    ts: DateTime<Utc>,
) -> LogRecord {
    let stopped = RunnerStoppedFields {
        reason: RunnerStopReason::Signal,
        exit_code: 0,
        uptime_ms: 120_000,
    };
    let corr = CorrelationContext {
        agent: agent.to_string(),
        repo: repo.to_string(),
        run_id: run_id.to_string(),
        ..Default::default()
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

fn make_lifecycle(
    repo: &str,
    issue_number: u64,
    status: IssueLifecycleStatus,
    owner_agent: Option<&str>,
    pr_number: Option<u64>,
    updated_at: DateTime<Utc>,
) -> IssueLifecycleSummary {
    IssueLifecycleSummary {
        repo: repo.to_string(),
        issue_number,
        issue_trace_id: compute_issue_trace_id(repo, issue_number),
        status,
        owner_agent: owner_agent.map(ToOwned::to_owned),
        pr_number,
        issue_created_at: Some(updated_at - Duration::hours(2)),
        triage_completed_at: Some(updated_at - Duration::hours(1)),
        first_claimed_at: Some(updated_at - Duration::minutes(45)),
        pr_opened_at: pr_number.map(|_| updated_at - Duration::minutes(20)),
        handoff_at: None,
        merged_at: (status == IssueLifecycleStatus::Merged).then_some(updated_at),
        closed_at: (status == IssueLifecycleStatus::Merged).then_some(updated_at),
        merged_by: (status == IssueLifecycleStatus::Merged).then(|| "agent-a[bot]".to_string()),
        lead_time_ms: Some(7_200_000),
        cycle_time_ms: Some(2_700_000),
        pre_claim_triage_wait_ms: 3_600_000,
        pre_claim_backlog_wait_ms: 900_000,
        active_agent_execution_ms: 1_200_000,
        remote_ci_wait_ms: 600_000,
        peer_review_queue_wait_ms: 300_000,
        human_wait_ms: 0,
        unattributed_gap_ms: 600_000,
        rework_ms: 0,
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
        total_input_tokens: 10_000,
        total_output_tokens: 2_500,
        updated_at,
    }
}

#[tokio::test]
async fn startup_migrations_are_idempotent_and_enforce_wal_pragmas() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("nested").join("telemetry.db");

    // Open without auto_migrate first to verify version 0 -> 1 transition.
    let store = SqliteTelemetryStore::open_with_config(
        &SqliteStoreConfig::new(&db_path).with_auto_migrate(false),
    )
    .expect("open without auto_migrate");
    assert_eq!(store.backend_name(), "sqlite");
    assert_eq!(store.schema_version().await.expect("version 0"), 0);

    let applied_first = store.run_migrations().expect("run migrations");
    assert_eq!(applied_first, fabrica_telemetry_sqlite::MIGRATIONS.len());
    assert_eq!(
        store.schema_version().await.expect("latest version"),
        fabrica_telemetry_sqlite::LATEST_SCHEMA_VERSION
    );

    // Re-running migrations on the same handle is a no-op.
    let applied_second = store.run_migrations().expect("idempotent rerun");
    assert_eq!(applied_second, 0);

    // Verify required SQLite PRAGMAs on file-backed DB.
    let pragmas = store.pragma_state().expect("pragma state");
    assert_eq!(pragmas.journal_mode, "wal");
    assert_eq!(pragmas.synchronous, 1); // NORMAL
    assert_eq!(pragmas.busy_timeout_ms, 5000);
    assert!(pragmas.foreign_keys);

    drop(store);

    // Reopening existing DB with auto_migrate=true stays idempotent and keeps WAL.
    let reopened = SqliteTelemetryStore::open(&db_path).expect("reopen existing db");
    assert_eq!(
        reopened.schema_version().await.expect("latest version"),
        fabrica_telemetry_sqlite::LATEST_SCHEMA_VERSION
    );
    let reopened_pragmas = reopened.pragma_state().expect("reopened pragmas");
    assert_eq!(reopened_pragmas.journal_mode, "wal");
    assert!(reopened_pragmas.foreign_keys);
}

#[tokio::test]
async fn ingest_events_and_metrics_suppress_duplicates_and_reject_invalid_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteTelemetryStore::open(dir.path().join("telemetry.db")).expect("open");

    let t0 = dt("2026-12-11T10:00:00Z");
    let corr = CorrelationContext {
        agent: "agent-alpha[bot]".to_string(),
        repo: "octo/alpha".to_string(),
        run_id: "run-1".to_string(),
        stage: Some(Stage::Implementation.into()),
        issue_number: Some(48),
        ..Default::default()
    };

    let mut ev1 = LogRecord::new(LogLevel::Info, events::WORK_CLAIMED, &corr, t0, Map::new());
    ev1.event_id = "ev-1".to_string();

    let mut ev2 = LogRecord::new(
        LogLevel::Info,
        events::PR_OPENED,
        &corr,
        t0 + Duration::seconds(30),
        Map::new(),
    );
    ev2.event_id = "ev-2".to_string();

    let mut invalid_ev = LogRecord::new(LogLevel::Info, events::PR_OPENED, &corr, t0, Map::new());
    invalid_ev.event_id = "   ".to_string();

    let first = store
        .ingest_events(&[ev1.clone(), ev2.clone(), invalid_ev])
        .await
        .expect("first ingest");
    assert_eq!(first.response.accepted, 2);
    assert_eq!(first.response.duplicates, 0);
    assert_eq!(first.response.rejected, 1);
    assert_eq!(
        first.accepted_event_ids,
        vec!["ev-1".to_string(), "ev-2".to_string()]
    );

    // Re-ingest overlapping batch with duplicate ev1 and new ev3.
    let mut ev3 = LogRecord::new(
        LogLevel::Info,
        events::PR_MERGED,
        &corr,
        t0 + Duration::seconds(60),
        Map::new(),
    );
    ev3.event_id = "ev-3".to_string();

    let second = store
        .ingest_events(&[ev1, ev3])
        .await
        .expect("second ingest");
    assert_eq!(second.response.accepted, 1);
    assert_eq!(second.response.duplicates, 1);
    assert_eq!(second.response.rejected, 0);
    assert_eq!(second.accepted_event_ids, vec!["ev-3".to_string()]);

    // Metrics duplicate suppression & NaN rejection.
    let mut labels = BTreeMap::new();
    labels.insert("repo".to_string(), "octo/alpha".to_string());
    labels.insert("agent".to_string(), "agent-alpha[bot]".to_string());

    let mut m1 = MetricRecord::counter("fabrica.pr.merged.count", 1.0, labels.clone(), t0);
    m1.event_id = "metric-1".to_string();
    let mut m_nan = MetricRecord::histogram("fabrica.stage.duration_ms", f64::NAN, labels, t0);
    m_nan.event_id = "metric-nan".to_string();

    let m_first = store
        .ingest_metrics(&[m1.clone(), m_nan])
        .await
        .expect("metrics first");
    assert_eq!(m_first.accepted, 1);
    assert_eq!(m_first.duplicates, 0);
    assert_eq!(m_first.rejected, 1);

    let m_second = store.ingest_metrics(&[m1]).await.expect("metrics second");
    assert_eq!(m_second.accepted, 0);
    assert_eq!(m_second.duplicates, 1);
    assert_eq!(m_second.rejected, 0);
}

#[tokio::test]
async fn fleet_state_tracks_multi_repo_agents_out_of_order_guards_and_restarts() {
    let store = SqliteTelemetryStore::open_in_memory().expect("in-memory");
    let t0 = dt("2026-12-11T10:00:00Z");

    let hb_a_alpha = make_heartbeat_event(
        "hb-1",
        "octo/alpha",
        "agent-a[bot]",
        "run-1",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(10),
        t0,
    );
    let hb_a_beta = make_heartbeat_event(
        "hb-2",
        "octo/beta",
        "agent-a[bot]",
        "run-2",
        RunnerState::Idle,
        None,
        None,
        t0 + Duration::seconds(5),
    );
    let second_agent_alpha = make_heartbeat_event(
        "hb-3",
        "octo/alpha",
        "agent-b[bot]",
        "run-3",
        RunnerState::Active,
        Some(Stage::Review),
        Some(10),
        t0 + Duration::seconds(10),
    );

    store
        .ingest_events(&[hb_a_alpha, hb_a_beta, second_agent_alpha])
        .await
        .expect("ingest heartbeats");

    // All repos, all agents
    let all = store
        .list_fleet_agents(None, None)
        .await
        .expect("all fleet");
    assert_eq!(all.len(), 3);

    // Single repo
    let alpha_only = store
        .list_fleet_agents(Some("octo/alpha"), None)
        .await
        .expect("alpha fleet");
    assert_eq!(alpha_only.len(), 2);

    // Cross-repo single agent
    let agent_a = store
        .list_fleet_agents(None, Some("agent-a[bot]"))
        .await
        .expect("agent-a fleet");
    assert_eq!(agent_a.len(), 2);
    assert!(agent_a.iter().any(|r| r.repo == "octo/alpha"));
    assert!(agent_a.iter().any(|r| r.repo == "octo/beta"));

    // Out-of-order older heartbeat must NOT overwrite newer state
    let stale_hb = make_heartbeat_event(
        "hb-old",
        "octo/alpha",
        "agent-a[bot]",
        "run-0",
        RunnerState::Idle,
        None,
        None,
        t0 - Duration::seconds(30),
    );
    store
        .ingest_events(&[stale_hb])
        .await
        .expect("ingest stale hb");
    let a_alpha = store
        .list_fleet_agents(Some("octo/alpha"), Some("agent-a[bot]"))
        .await
        .expect("agent-a alpha");
    assert_eq!(a_alpha.len(), 1);
    assert_eq!(a_alpha[0].run_id, "run-1");
    assert_eq!(a_alpha[0].reported_state, RunnerState::Active);

    // runner.stopped sets stopped_at; subsequent restart heartbeat clears stopped_at
    let stop_ev = make_stopped_event(
        "stop-1",
        "octo/alpha",
        "agent-a[bot]",
        "run-1",
        t0 + Duration::seconds(60),
    );
    store.ingest_events(&[stop_ev]).await.expect("ingest stop");
    let stopped = store
        .list_fleet_agents(Some("octo/alpha"), Some("agent-a[bot]"))
        .await
        .expect("stopped row");
    assert_eq!(stopped[0].stopped_at, Some(t0 + Duration::seconds(60)));
    assert_eq!(stopped[0].stage, None);

    let restart_hb = make_heartbeat_event(
        "hb-restart",
        "octo/alpha",
        "agent-a[bot]",
        "run-4",
        RunnerState::Idle,
        None,
        None,
        t0 + Duration::seconds(90),
    );
    store
        .ingest_events(&[restart_hb])
        .await
        .expect("ingest restart");
    let restarted = store
        .list_fleet_agents(Some("octo/alpha"), Some("agent-a[bot]"))
        .await
        .expect("restarted row");
    assert_eq!(restarted[0].run_id, "run-4");
    assert_eq!(restarted[0].stopped_at, None);
}

#[tokio::test]
async fn issue_participants_and_lifecycle_queries_support_all_repo_and_role_filtering() {
    let store = SqliteTelemetryStore::open_in_memory().expect("in-memory");
    let t0 = dt("2026-12-11T10:00:00Z");

    // Auto-project participants via ingest_events:
    // agent-a authored octo/alpha#1 and reviewed octo/beta#10
    let author_corr = CorrelationContext {
        agent: "agent-a[bot]".to_string(),
        repo: "octo/alpha".to_string(),
        run_id: "run-1".to_string(),
        stage: Some(Stage::Implementation.into()),
        issue_number: Some(1),
        ..Default::default()
    };
    let mut ev_author = LogRecord::new(
        LogLevel::Info,
        events::WORK_CLAIMED,
        &author_corr,
        t0,
        Map::new(),
    );
    ev_author.event_id = "part-ev-1".to_string();

    let reviewer_corr = CorrelationContext {
        agent: "agent-a[bot]".to_string(),
        repo: "octo/beta".to_string(),
        run_id: "run-2".to_string(),
        stage: Some(Stage::Review.into()),
        issue_number: Some(10),
        pr_number: Some(101),
        ..Default::default()
    };
    let mut ev_review = LogRecord::new(
        LogLevel::Info,
        events::REVIEW_SUBMITTED,
        &reviewer_corr,
        t0 + Duration::minutes(5),
        Map::new(),
    );
    ev_review.event_id = "part-ev-2".to_string();

    store
        .ingest_events(&[ev_author, ev_review])
        .await
        .expect("ingest participant events");

    // Direct upsert widens [first_seen_at, last_seen_at] bounds idempotently.
    let direct = vec![
        IssueParticipantRecord {
            repo: "octo/alpha".to_string(),
            issue_number: 1,
            issue_trace_id: compute_issue_trace_id("octo/alpha", 1),
            agent: "agent-a[bot]".to_string(),
            role: AgentIssueRole::Author,
            first_seen_at: t0 - Duration::minutes(2),
            last_seen_at: t0 + Duration::minutes(10),
        },
        IssueParticipantRecord {
            repo: "octo/beta".to_string(),
            issue_number: 10,
            issue_trace_id: compute_issue_trace_id("octo/beta", 10),
            agent: "agent-b[bot]".to_string(),
            role: AgentIssueRole::Author,
            first_seen_at: t0,
            last_seen_at: t0 + Duration::minutes(15),
        },
    ];
    let upserted = store
        .upsert_issue_participants(&direct)
        .await
        .expect("upsert participants");
    assert_eq!(upserted, 2);

    // Query participants across all repos for agent-a
    let a_all = store
        .list_issue_participants(
            &TimeRangeQuery {
                agent: Some("agent-a[bot]".to_string()),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("list agent-a participants");
    assert_eq!(a_all.len(), 2);
    let a_author = a_all
        .iter()
        .find(|p| p.role == AgentIssueRole::Author)
        .expect("author row");
    assert_eq!(a_author.first_seen_at, t0 - Duration::minutes(2));
    assert_eq!(a_author.last_seen_at, t0 + Duration::minutes(10));

    // Filter participants strictly by reviewer role
    let a_reviews = store
        .list_issue_participants(
            &TimeRangeQuery {
                agent: Some("agent-a[bot]".to_string()),
                ..Default::default()
            },
            Some(AgentIssueRole::Reviewer),
        )
        .await
        .expect("list reviewer participants");
    assert_eq!(a_reviews.len(), 1);
    assert_eq!(a_reviews[0].repo, "octo/beta");
    assert_eq!(a_reviews[0].issue_number, 10);

    // Upsert lifecycles across two repos
    let l1 = make_lifecycle(
        "octo/alpha",
        1,
        IssueLifecycleStatus::Merged,
        Some("agent-a[bot]"),
        Some(50),
        t0 + Duration::minutes(10),
    );
    let l2 = make_lifecycle(
        "octo/alpha",
        2,
        IssueLifecycleStatus::InProgress,
        Some("agent-b[bot]"),
        None,
        t0 + Duration::minutes(20),
    );
    let l3 = make_lifecycle(
        "octo/beta",
        10,
        IssueLifecycleStatus::Merged,
        Some("agent-b[bot]"),
        Some(101),
        t0 + Duration::minutes(30),
    );
    for lifecycle in [&l1, &l2, &l3] {
        store
            .upsert_issue_lifecycle(lifecycle)
            .await
            .expect("upsert lifecycle");
    }

    // All-repo listing ordered by updated_at DESC
    let all_issues = store
        .list_issue_lifecycles(&IssuesQuery::default(), &PaginationQuery::default())
        .await
        .expect("all lifecycles");
    assert_eq!(all_issues.issues.len(), 3);
    assert_eq!(all_issues.issues[0].issue_number, 10);
    assert_eq!(all_issues.issues[1].issue_number, 2);
    assert_eq!(all_issues.issues[2].issue_number, 1);

    // Single-repo filter
    let alpha_issues = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    repo: Some("octo/alpha".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .expect("alpha lifecycles");
    assert_eq!(alpha_issues.issues.len(), 2);

    // Agent filter across repos with role=Any returns both authored (#1) and reviewed (#10)
    let a_any = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    agent: Some("agent-a[bot]".to_string()),
                    ..Default::default()
                },
                role: Some(AgentRoleFilter::Any),
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .expect("agent-a any");
    assert_eq!(a_any.issues.len(), 2);

    // Agent filter with role=Reviewer returns ONLY octo/beta#10
    let a_rev = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    agent: Some("agent-a[bot]".to_string()),
                    ..Default::default()
                },
                role: Some(AgentRoleFilter::Reviewer),
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .expect("agent-a reviewer");
    assert_eq!(a_rev.issues.len(), 1);
    assert_eq!(a_rev.issues[0].repo, "octo/beta");
    assert_eq!(a_rev.issues[0].issue_number, 10);

    // Agent filter with role=Author returns ONLY octo/alpha#1
    let a_auth = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    agent: Some("agent-a[bot]".to_string()),
                    ..Default::default()
                },
                role: Some(AgentRoleFilter::Author),
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .expect("agent-a author");
    assert_eq!(a_auth.issues.len(), 1);
    assert_eq!(a_auth.issues[0].repo, "octo/alpha");
    assert_eq!(a_auth.issues[0].issue_number, 1);

    // Cursor pagination (limit=1) traverses all 3 items without duplicates
    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let page = store
            .list_issue_lifecycles(
                &IssuesQuery::default(),
                &PaginationQuery {
                    limit: Some(1),
                    cursor: cursor.clone(),
                },
            )
            .await
            .expect("paged lifecycles");
        for item in page.issues {
            seen.push((item.repo, item.issue_number));
        }
        if page.next_cursor.is_none() {
            break;
        }
        cursor = page.next_cursor;
    }
    assert_eq!(
        seen,
        vec![
            ("octo/beta".to_string(), 10),
            ("octo/alpha".to_string(), 2),
            ("octo/alpha".to_string(), 1),
        ]
    );

    // Invalid cursor returns Validation error
    let err = store
        .list_issue_lifecycles(
            &IssuesQuery::default(),
            &PaginationQuery {
                limit: Some(10),
                cursor: Some("not-a-valid-cursor".to_string()),
            },
        )
        .await
        .expect_err("invalid cursor should fail");
    assert!(matches!(err, TelemetryStoreError::Validation(_)));

    // Add awaiting_review and escalated lifecycles to verify single/multi/duplicate status IN(...) filtering + pagination.
    let l4 = make_lifecycle(
        "octo/alpha",
        3,
        IssueLifecycleStatus::AwaitingReview,
        Some("agent-a[bot]"),
        Some(52),
        t0 + Duration::minutes(25),
    );
    let l5 = make_lifecycle(
        "octo/beta",
        11,
        IssueLifecycleStatus::Escalated,
        Some("agent-b[bot]"),
        None,
        t0 + Duration::minutes(35),
    );
    store.upsert_issue_lifecycle(&l4).await.expect("upsert l4");
    store.upsert_issue_lifecycle(&l5).await.expect("upsert l5");

    // Single status
    let escalated = store
        .list_issue_lifecycles(
            &IssuesQuery {
                statuses: vec![IssueLifecycleStatus::Escalated],
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .expect("single status");
    assert_eq!(
        escalated
            .issues
            .iter()
            .map(|i| i.issue_number)
            .collect::<Vec<_>>(),
        vec![11]
    );

    // Multi-status + duplicate status tokens + cursor pagination (limit=1)
    let in_flight_query = IssuesQuery {
        statuses: vec![
            IssueLifecycleStatus::InProgress,
            IssueLifecycleStatus::AwaitingReview,
            IssueLifecycleStatus::InProgress,
        ],
        ..Default::default()
    };
    let p1 = store
        .list_issue_lifecycles(
            &in_flight_query,
            &PaginationQuery {
                limit: Some(1),
                cursor: None,
            },
        )
        .await
        .expect("in-flight page 1");
    assert_eq!(p1.issues.len(), 1);
    assert_eq!(p1.issues[0].issue_number, 3);
    let p2 = store
        .list_issue_lifecycles(
            &in_flight_query,
            &PaginationQuery {
                limit: Some(1),
                cursor: p1.next_cursor,
            },
        )
        .await
        .expect("in-flight page 2");
    assert_eq!(p2.issues.len(), 1);
    assert_eq!(p2.issues[0].issue_number, 2);
    assert!(p2.next_cursor.is_none());
}

#[tokio::test]
async fn seq_replay_and_agent_event_feed_respect_ordering_and_optional_filters() {
    let store = SqliteTelemetryStore::open_in_memory().expect("in-memory");
    let t0 = dt("2026-12-11T12:00:00Z");

    let specs = [
        ("seq-1", "octo/alpha", "agent-a[bot]", 1u64, 0i64),
        ("seq-2", "octo/beta", "agent-a[bot]", 2u64, 10i64),
        ("seq-3", "octo/alpha", "agent-b[bot]", 1u64, 20i64),
        ("seq-4", "octo/beta", "agent-b[bot]", 3u64, 30i64),
    ];

    let batch: Vec<LogRecord> = specs
        .iter()
        .map(|(id, repo, agent, issue, offset_secs)| {
            let corr = CorrelationContext {
                agent: (*agent).to_string(),
                repo: (*repo).to_string(),
                run_id: "run-1".to_string(),
                issue_number: Some(*issue),
                ..Default::default()
            };
            let mut rec = LogRecord::new(
                LogLevel::Info,
                events::STAGE_TRANSITION,
                &corr,
                t0 + Duration::seconds(*offset_secs),
                Map::new(),
            );
            rec.event_id = (*id).to_string();
            rec
        })
        .collect();

    store.ingest_events(&batch).await.expect("ingest batch");

    // Full replay from seq 0
    let all = store
        .list_events_after_seq(None, None, 0, 10)
        .await
        .expect("replay all");
    assert_eq!(all.len(), 4);
    assert!(all.windows(2).all(|w| w[0].seq < w[1].seq));

    // Resume after 2nd event
    let resumed = store
        .list_events_after_seq(None, None, all[1].seq, 10)
        .await
        .expect("resume replay");
    assert_eq!(resumed.len(), 2);
    assert_eq!(resumed[0].record.event_id, "seq-3");
    assert_eq!(resumed[1].record.event_id, "seq-4");

    // Filter by repo only
    let alpha = store
        .list_events_after_seq(Some("octo/alpha"), None, 0, 10)
        .await
        .expect("replay alpha");
    assert_eq!(alpha.len(), 2);
    assert_eq!(alpha[0].record.event_id, "seq-1");
    assert_eq!(alpha[1].record.event_id, "seq-3");

    // Filter by agent only (cross-repo)
    let agent_a = store
        .list_events_after_seq(None, Some("agent-a[bot]"), 0, 10)
        .await
        .expect("replay agent-a");
    assert_eq!(agent_a.len(), 2);
    assert_eq!(agent_a[0].record.event_id, "seq-1");
    assert_eq!(agent_a[1].record.event_id, "seq-2");

    // Filter by both repo and agent
    let both = store
        .list_events_after_seq(Some("octo/beta"), Some("agent-b[bot]"), 0, 10)
        .await
        .expect("replay both");
    assert_eq!(both.len(), 1);
    assert_eq!(both[0].record.event_id, "seq-4");

    // Cursor-paginated agent event feed (descending seq)
    let page1 = store
        .list_agent_events(
            &TimeRangeQuery {
                agent: Some("agent-a[bot]".to_string()),
                ..Default::default()
            },
            &PaginationQuery {
                limit: Some(1),
                cursor: None,
            },
        )
        .await
        .expect("agent feed page 1");
    assert_eq!(page1.events.len(), 1);
    assert_eq!(page1.events[0].record.event_id, "seq-2");
    assert!(page1.next_cursor.is_some());

    let page2 = store
        .list_agent_events(
            &TimeRangeQuery {
                agent: Some("agent-a[bot]".to_string()),
                ..Default::default()
            },
            &PaginationQuery {
                limit: Some(1),
                cursor: page1.next_cursor,
            },
        )
        .await
        .expect("agent feed page 2");
    assert_eq!(page2.events.len(), 1);
    assert_eq!(page2.events[0].record.event_id, "seq-1");
    assert_eq!(page2.next_cursor, None);

    // get_issue_events joins multi-agent events for the same (repo, issue_trace_id)
    let trace_id = compute_issue_trace_id("octo/alpha", 1);
    let issue_evs = store
        .get_issue_events("octo/alpha", &trace_id)
        .await
        .expect("issue events");
    assert_eq!(issue_evs.len(), 2);
    assert_eq!(issue_evs[0].record.agent, "agent-a[bot]");
    assert_eq!(issue_evs[1].record.agent, "agent-b[bot]");
}

#[tokio::test]
async fn github_timeline_and_execution_baselines_round_trip_cleanly() {
    let store = SqliteTelemetryStore::open_in_memory().expect("in-memory");
    let t0 = dt("2026-12-11T14:00:00Z");

    // Link issue #48 to PR #148 in issue_lifecycles
    store
        .upsert_issue_lifecycle(&make_lifecycle(
            "octo/alpha",
            48,
            IssueLifecycleStatus::Merged,
            Some("agent-a[bot]"),
            Some(148),
            t0 + Duration::minutes(30),
        ))
        .await
        .expect("upsert lifecycle");

    let gh_events = vec![
        StoredGitHubTimelineEvent {
            repo: "octo/alpha".to_string(),
            entity_type: "issue".to_string(),
            entity_number: 48,
            github_event_id: "gh-1".to_string(),
            event_type: "unlabeled".to_string(),
            actor: Some("maintainer".to_string()),
            label_name: Some("needs-triage".to_string()),
            pr_number: None,
            merge_commit_sha: None,
            state_reason: None,
            occurred_at: t0,
        },
        StoredGitHubTimelineEvent {
            repo: "octo/alpha".to_string(),
            entity_type: "pr".to_string(),
            entity_number: 148,
            github_event_id: "gh-2".to_string(),
            event_type: "merged".to_string(),
            actor: Some("maintainer".to_string()),
            label_name: None,
            pr_number: Some(148),
            merge_commit_sha: Some("deadbeef".repeat(5)),
            state_reason: None,
            occurred_at: t0 + Duration::minutes(30),
        },
    ];
    let upserted = store
        .upsert_github_timeline_events(&gh_events)
        .await
        .expect("upsert gh timeline");
    assert_eq!(upserted, 2);

    // Re-upsert same event id updates without creating duplicates
    store
        .upsert_github_timeline_events(&gh_events[..1])
        .await
        .expect("idempotent gh timeline");

    let timeline = store
        .get_issue_github_timeline("octo/alpha", 48)
        .await
        .expect("get gh timeline");
    assert_eq!(timeline.len(), 2);
    assert_eq!(timeline[0].event_type, "unlabeled");
    assert_eq!(timeline[1].event_type, "merged");

    // Execution baselines projected from command.completed, ci.check.completed, ci.run.completed
    let corr_a = CorrelationContext {
        agent: "agent-a[bot]".to_string(),
        repo: "octo/alpha".to_string(),
        run_id: "run-1".to_string(),
        issue_number: Some(48),
        pr_number: Some(148),
        head_sha: Some("1111111111111111111111111111111111111111".to_string()),
        ..Default::default()
    };
    let mut cmd_fields = Map::new();
    cmd_fields.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
    cmd_fields.insert("category".to_string(), json!("check"));
    cmd_fields.insert("command_fingerprint".to_string(), json!("cmd:1234abcd"));
    cmd_fields.insert("cache_state".to_string(), json!("warm"));
    cmd_fields.insert("host_profile".to_string(), json!(sample_host_profile()));
    cmd_fields.insert("exit_code".to_string(), json!(0));
    cmd_fields.insert("passed".to_string(), json!(true));
    cmd_fields.insert(event_fields::DURATION_MS.to_string(), json!(12_500u64));
    let mut cmd_ev = LogRecord::new(
        LogLevel::Info,
        events::COMMAND_COMPLETED,
        &corr_a,
        t0,
        cmd_fields,
    );
    cmd_ev.event_id = "base-cmd-1".to_string();

    let corr_b = CorrelationContext {
        agent: "agent-b[bot]".to_string(),
        repo: "octo/beta".to_string(),
        run_id: "run-2".to_string(),
        pr_number: Some(200),
        ..Default::default()
    };
    let mut ci_check_fields = Map::new();
    ci_check_fields.insert("check_name".to_string(), json!("Rust Test"));
    ci_check_fields.insert("runner_label".to_string(), json!("ubuntu-latest"));
    ci_check_fields.insert("branch_context".to_string(), json!("pr"));
    ci_check_fields.insert("conclusion".to_string(), json!("success"));
    ci_check_fields.insert(event_fields::DURATION_MS.to_string(), json!(45_000u64));
    let mut ci_check_ev = LogRecord::new(
        LogLevel::Info,
        events::CI_CHECK_COMPLETED,
        &corr_b,
        t0 + Duration::seconds(10),
        ci_check_fields,
    );
    ci_check_ev.event_id = "base-ci-check-1".to_string();

    let mut ci_run_fields = Map::new();
    ci_run_fields.insert("branch_context".to_string(), json!("pr"));
    ci_run_fields.insert("outcome".to_string(), json!("passed"));
    ci_run_fields.insert(event_fields::WAIT_MS.to_string(), json!(90_000u64));
    let mut ci_run_ev = LogRecord::new(
        LogLevel::Info,
        events::CI_RUN_COMPLETED,
        &corr_b,
        t0 + Duration::seconds(20),
        ci_run_fields,
    );
    ci_run_ev.event_id = "base-ci-run-1".to_string();

    store
        .ingest_events(&[cmd_ev, ci_check_ev, ci_run_ev])
        .await
        .expect("ingest baseline events");

    // Command-family vs. exact-source baselines query
    let cmd_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::CommandFamily),
            &TimeRangeQuery::default(),
        )
        .await
        .expect("command family baselines");
    assert_eq!(cmd_rows.len(), 1);
    assert_eq!(cmd_rows[0].source, "runner_gate");
    assert_eq!(cmd_rows[0].duration_ms, 12_500);
    assert_eq!(cmd_rows[0].branch_context.as_deref(), Some("pr"));
    assert_eq!(cmd_rows[0].exit_code, Some(0));
    assert_eq!(cmd_rows[0].conclusion.as_deref(), Some("passed"));
    assert_eq!(
        cmd_rows[0].host_profile_hash.as_deref(),
        Some(compute_host_profile_hash(&sample_host_profile()).as_str())
    );

    // Exact("command") does not expand to "runner_gate"
    let exact_cmd_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("command")),
            &TimeRangeQuery::default(),
        )
        .await
        .expect("exact command baselines");
    assert_eq!(exact_cmd_rows, Vec::new());

    let exact_gate_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("runner_gate")),
            &TimeRangeQuery::default(),
        )
        .await
        .expect("exact runner_gate baselines");
    assert_eq!(exact_gate_rows.len(), 1);
    assert_eq!(exact_gate_rows[0].event_id, "base-cmd-1");

    // CI-family vs. exact-source baselines query across all repos vs. single agent
    let ci_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::CiFamily),
            &TimeRangeQuery::default(),
        )
        .await
        .expect("ci family baselines");
    assert_eq!(ci_rows.len(), 2);

    let exact_ci_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("ci")),
            &TimeRangeQuery::default(),
        )
        .await
        .expect("exact ci baselines");
    assert_eq!(exact_ci_rows, Vec::new());

    let exact_ci_check_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("ci_check")),
            &TimeRangeQuery::default(),
        )
        .await
        .expect("exact ci_check baselines");
    assert_eq!(exact_ci_check_rows.len(), 1);
    assert_eq!(exact_ci_check_rows[0].event_id, "base-ci-check-1");

    let exact_ci_run_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("ci_run")),
            &TimeRangeQuery::default(),
        )
        .await
        .expect("exact ci_run baselines");
    assert_eq!(exact_ci_run_rows.len(), 1);
    assert_eq!(exact_ci_run_rows[0].event_id, "base-ci-run-1");

    let all_rows = store
        .query_execution_baselines(None, &TimeRangeQuery::default())
        .await
        .expect("all baselines");
    assert_eq!(all_rows.len(), 3);

    let agent_a_rows = store
        .query_execution_baselines(
            None,
            &TimeRangeQuery {
                agent: Some("agent-a[bot]".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("agent-a baselines");
    assert_eq!(agent_a_rows.len(), 1);
    assert_eq!(agent_a_rows[0].event_id, "base-cmd-1");
    assert_eq!(agent_a_rows[0].repo, "octo/alpha");
}

#[tokio::test]
async fn get_and_upsert_fleet_state_enforce_monotonic_last_seen_at() {
    let store = SqliteTelemetryStore::open_in_memory().expect("in-memory");
    let t0 = dt("2026-12-11T15:00:00Z");

    assert_eq!(
        store
            .get_fleet_state("octo/alpha", "agent-a[bot]")
            .await
            .expect("missing fleet state"),
        None
    );

    let initial = AgentFleetStateRecord {
        repo: "octo/alpha".to_string(),
        agent: "agent-a[bot]".to_string(),
        run_id: "run-2".to_string(),
        runner_version: "0.1.0".to_string(),
        host_profile: sample_host_profile(),
        reported_state: RunnerState::Active,
        workflow: WorkflowId::feature_delivery(),
        stage: Some(Stage::Implementation.into()),
        stage_started_at: Some(t0 - Duration::seconds(15)),
        issue_number: Some(48),
        issue_trace_id: Some(compute_issue_trace_id("octo/alpha", 48)),
        pr_number: Some(69),
        model: Some("gemini-4-neon".to_string()),
        active_issue_count: 1,
        polling_interval_seconds: 60,
        heartbeat_interval_seconds: 30,
        max_active_backlog_items: Some(4),
        last_error: None,
        last_seen_at: t0,
        stopped_at: None,
    };
    store
        .upsert_fleet_state(&initial)
        .await
        .expect("upsert initial");

    let fetched = store
        .get_fleet_state("octo/alpha", "agent-a[bot]")
        .await
        .expect("get initial")
        .expect("present");
    assert_eq!(fetched, initial);

    // Older last_seen_at must not overwrite newer snapshot.
    let stale = AgentFleetStateRecord {
        run_id: "run-1".to_string(),
        reported_state: RunnerState::Idle,
        last_seen_at: t0 - Duration::seconds(10),
        ..initial.clone()
    };
    store
        .upsert_fleet_state(&stale)
        .await
        .expect("upsert stale");
    let after_stale = store
        .get_fleet_state("octo/alpha", "agent-a[bot]")
        .await
        .expect("get after stale")
        .expect("present");
    assert_eq!(after_stale.run_id, "run-2");
    assert_eq!(after_stale.reported_state, RunnerState::Active);

    // Newer last_seen_at overwrites cleanly.
    let newer = AgentFleetStateRecord {
        run_id: "run-3".to_string(),
        reported_state: RunnerState::Idle,
        stage: None,
        stopped_at: Some(t0 + Duration::seconds(30)),
        last_seen_at: t0 + Duration::seconds(30),
        ..initial
    };
    store
        .upsert_fleet_state(&newer)
        .await
        .expect("upsert newer");
    let after_newer = store
        .get_fleet_state("octo/alpha", "agent-a[bot]")
        .await
        .expect("get after newer")
        .expect("present");
    assert_eq!(after_newer, newer);
}

#[tokio::test]
async fn insert_execution_baselines_deduplicates_by_event_id() {
    let store = SqliteTelemetryStore::open_in_memory().expect("in-memory");
    let t0 = dt("2026-12-11T16:00:00Z");

    let rec = ExecutionBaselineRecord {
        event_id: "baseline-evt-1".to_string(),
        repo: "octo/alpha".to_string(),
        agent: "agent-a[bot]".to_string(),
        source: "runner_gate".to_string(),
        category: Some("check".to_string()),
        command_fingerprint: Some("cmd:abcd1234".to_string()),
        check_name: None,
        cache_state: Some("warm".to_string()),
        host_profile_hash: Some(compute_host_profile_hash(&sample_host_profile())),
        runner_label: None,
        branch_context: Some("pr".to_string()),
        base_sha: None,
        head_sha: Some("2222222222222222222222222222222222222222".to_string()),
        merge_commit_sha: None,
        duration_ms: 8_500,
        exit_code: Some(0),
        conclusion: Some("passed".to_string()),
        ts: t0,
    };

    let inserted_first = store
        .insert_execution_baselines(std::slice::from_ref(&rec))
        .await
        .expect("first insert");
    assert_eq!(inserted_first, 1);

    let inserted_dup = store
        .insert_execution_baselines(std::slice::from_ref(&rec))
        .await
        .expect("duplicate insert");
    assert_eq!(inserted_dup, 0);

    let rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::CommandFamily),
            &TimeRangeQuery {
                agent: Some("agent-a[bot]".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("query inserted baseline");
    assert_eq!(rows, vec![rec]);

    let wrong_agent_rows = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::CommandFamily),
            &TimeRangeQuery {
                agent: Some("agent-b[bot]".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("query wrong agent baseline");
    assert_eq!(wrong_agent_rows, Vec::new());
}

#[tokio::test]
async fn custom_stage_and_workflow_roundtrip_across_events_and_fleet_state() {
    let store = SqliteTelemetryStore::open_in_memory().expect("in-memory");
    let t0 = dt("2026-12-11T17:00:00Z");

    let custom_wf = WorkflowId::new("security_audit").expect("valid workflow");
    let custom_stage = StageId::new("security_scan").expect("valid stage");
    let corr = CorrelationContext {
        agent: "agent-sec[bot]".to_string(),
        repo: "octo/alpha".to_string(),
        run_id: "run-sec-1".to_string(),
        workflow: Some(custom_wf.clone()),
        stage: Some(custom_stage.clone()),
        issue_number: Some(127),
        ..Default::default()
    };

    let hb = RunnerHeartbeatFields {
        state: RunnerState::Active,
        runner_version: "0.2.0".to_string(),
        host_profile: sample_host_profile(),
        stage_started_at: Some(t0 - Duration::seconds(5)),
        model: Some("gemini-4-neon".to_string()),
        active_issue_count: 1,
        polling_interval_seconds: 60,
        heartbeat_interval_seconds: 30,
        max_active_backlog_items: Some(3),
        last_error: None,
    };
    let mut hb_rec = LogRecord::new(
        LogLevel::Info,
        events::RUNNER_HEARTBEAT,
        &corr,
        t0,
        fields_from_serialize(&hb),
    );
    hb_rec.event_id = "sec-hb-1".to_string();

    let mut stage_rec = LogRecord::new(
        LogLevel::Info,
        events::WORK_CLAIMED,
        &corr,
        t0 + Duration::seconds(1),
        Map::new(),
    );
    stage_rec.event_id = "sec-stage-1".to_string();
    stage_rec.stage = Some(StageId::new("design_critique").expect("valid stage"));

    let outcome = store
        .ingest_events(&[hb_rec.clone(), stage_rec.clone()])
        .await
        .expect("ingest custom stage/workflow");
    assert_eq!(outcome.response.accepted, 2);

    let stored = store
        .list_events_after_seq(Some("octo/alpha"), Some("agent-sec[bot]"), 0, 10)
        .await
        .expect("list events");
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0].record.workflow, custom_wf);
    assert_eq!(stored[0].record.stage, Some(custom_stage.clone()));
    assert_eq!(stored[1].record.workflow, custom_wf);
    assert_eq!(
        stored[1].record.stage.as_ref().map(StageId::as_str),
        Some("design_critique")
    );

    let fleet = store
        .get_fleet_state("octo/alpha", "agent-sec[bot]")
        .await
        .expect("get fleet")
        .expect("fleet row present");
    assert_eq!(fleet.workflow, custom_wf);
    assert_eq!(fleet.stage, Some(custom_stage));
}

#[tokio::test]
async fn migration_0002_workflow_backfills_legacy_rows_to_feature_delivery() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("legacy_v1.db");

    // Seed a database at schema version 1 with pre-existing telemetry_events & agent_fleet_state rows.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
        )
        .expect("create schema_migrations");
        conn.execute_batch(include_str!("../migrations/0001_init.sql"))
            .expect("apply 0001_init");
        conn.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (1, '2026-12-10T00:00:00.000000000Z')",
            [],
        )
        .expect("record v1");
        conn.execute(
            "INSERT INTO telemetry_events (
                event_id, telemetry_schema_version, ts, level, event, agent, repo,
                run_id, stage, issue_number, issue_trace_id, pr_number,
                base_sha, head_sha, merge_commit_sha, copilot_session_id, fields_json
            ) VALUES (
                'legacy-ev-1', 1, '2026-12-10T10:00:00.000000000Z', 'info', 'work.claimed',
                'agent-legacy[bot]', 'octo/alpha', 'run-legacy', 'implementation',
                42, 'trace-42', NULL, NULL, NULL, NULL, NULL, '{}'
            )",
            [],
        )
        .expect("insert legacy event");
        conn.execute(
            "INSERT INTO agent_fleet_state (
                repo, agent, run_id, runner_version, host_profile_json, reported_state,
                stage, stage_started_at, issue_number, issue_trace_id, pr_number, model,
                active_issue_count, polling_interval_seconds, heartbeat_interval_seconds,
                last_error, last_seen_at, stopped_at
            ) VALUES (
                'octo/alpha', 'agent-legacy[bot]', 'run-legacy', '0.1.0',
                '{\"os\":\"linux\",\"arch\":\"x86_64\",\"cpu_count\":4,\"containerized\":true}',
                'active', 'implementation', '2026-12-10T10:00:00.000000000Z',
                42, 'trace-42', NULL, 'gemini-4-neon', 1, 60, 30, NULL,
                '2026-12-10T10:00:00.000000000Z', NULL
            )",
            [],
        )
        .expect("insert legacy fleet row");
    }

    // Reopen through SqliteTelemetryStore to auto-apply remaining forward-only migrations.
    let store = SqliteTelemetryStore::open(&db_path).expect("upgrade legacy db");
    assert_eq!(
        store.schema_version().await.expect("latest version"),
        fabrica_telemetry_sqlite::LATEST_SCHEMA_VERSION
    );

    let events = store
        .list_events_after_seq(Some("octo/alpha"), Some("agent-legacy[bot]"), 0, 10)
        .await
        .expect("read legacy event");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].record.workflow, WorkflowId::feature_delivery());
    assert_eq!(events[0].record.stage, Some(Stage::Implementation.into()));

    let fleet = store
        .get_fleet_state("octo/alpha", "agent-legacy[bot]")
        .await
        .expect("read legacy fleet")
        .expect("legacy fleet present");
    assert_eq!(fleet.workflow, WorkflowId::feature_delivery());
    assert_eq!(fleet.stage, Some(Stage::Implementation.into()));
    assert_eq!(fleet.max_active_backlog_items, None);
}

#[tokio::test]
async fn migration_0003_conwip_cap_upgrades_v2_fleet_rows_and_preserves_cap_on_stop() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("legacy_v2.db");

    // Seed a database at schema version 2 (0001_init + 0002_workflow) with an existing fleet row.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
        )
        .expect("create schema_migrations");
        conn.execute_batch(include_str!("../migrations/0001_init.sql"))
            .expect("apply 0001_init");
        conn.execute_batch(include_str!("../migrations/0002_workflow.sql"))
            .expect("apply 0002_workflow");
        conn.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (2, '2026-12-12T00:00:00.000000000Z')",
            [],
        )
        .expect("record v2");
        conn.execute(
            "INSERT INTO agent_fleet_state (
                repo, agent, run_id, runner_version, host_profile_json, reported_state,
                workflow, stage, stage_started_at, issue_number, issue_trace_id, pr_number, model,
                active_issue_count, polling_interval_seconds, heartbeat_interval_seconds,
                last_error, last_seen_at, stopped_at
            ) VALUES (
                'octo/alpha', 'agent-v2[bot]', 'run-v2', '0.2.0',
                '{\"os\":\"linux\",\"arch\":\"x86_64\",\"cpu_count\":4,\"containerized\":true}',
                'idle', 'feature_delivery', NULL, NULL, NULL, NULL, NULL, NULL,
                0, 60, 30, NULL, '2026-12-12T10:00:00.000000000Z', NULL
            )",
            [],
        )
        .expect("insert v2 fleet row");
    }

    let store = SqliteTelemetryStore::open(&db_path).expect("upgrade v2 db");
    assert_eq!(
        store.schema_version().await.expect("version 3"),
        fabrica_telemetry_sqlite::LATEST_SCHEMA_VERSION
    );

    let pre = store
        .get_fleet_state("octo/alpha", "agent-v2[bot]")
        .await
        .expect("read v2 row")
        .expect("v2 row present");
    assert_eq!(pre.max_active_backlog_items, None);

    let t1 = dt("2026-12-12T10:05:00Z");
    let t2 = dt("2026-12-12T10:06:00Z");
    let mut hb = make_heartbeat_event(
        "mig-v3-hb",
        "octo/alpha",
        "agent-v2[bot]",
        "run-v3",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(99),
        t1,
    );
    hb.fields
        .insert("max_active_backlog_items".to_string(), json!(6));
    let stop = make_stopped_event("mig-v3-stop", "octo/alpha", "agent-v2[bot]", "run-v3", t2);

    store
        .ingest_events(&[hb, stop])
        .await
        .expect("ingest hb + stop");

    let post = store
        .get_fleet_state("octo/alpha", "agent-v2[bot]")
        .await
        .expect("read stopped row")
        .expect("stopped row present");
    assert_eq!(post.max_active_backlog_items, Some(6));
    assert_eq!(post.stopped_at, Some(t2));
    assert_eq!(post.active_issue_count, 0);
}

#[tokio::test]
async fn migration_0004_phase_rework_subtotals_upgrades_v3_lifecycle_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("legacy_v3.db");

    // Seed a database at schema version 3 (0001_init + 0002_workflow + 0003_conwip_cap)
    // containing a pre-migration issue_lifecycles row with rework_ms > 0.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
        )
        .expect("create schema_migrations");
        conn.execute_batch(include_str!("../migrations/0001_init.sql"))
            .expect("apply 0001_init");
        conn.execute_batch(include_str!("../migrations/0002_workflow.sql"))
            .expect("apply 0002_workflow");
        conn.execute_batch(include_str!("../migrations/0003_conwip_cap.sql"))
            .expect("apply 0003_conwip_cap");
        conn.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (3, '2026-12-13T00:00:00.000000000Z')",
            [],
        )
        .expect("record v3");
        conn.execute(
            "INSERT INTO issue_lifecycles (
                repo, issue_number, issue_trace_id, status, owner_agent, pr_number,
                issue_created_at, triage_completed_at, first_claimed_at, pr_opened_at,
                handoff_at, merged_at, closed_at, merged_by,
                lead_time_ms, cycle_time_ms,
                pre_claim_triage_wait_ms, pre_claim_backlog_wait_ms,
                active_agent_execution_ms, remote_ci_wait_ms,
                peer_review_queue_wait_ms, human_wait_ms, unattributed_gap_ms,
                rework_ms, rework_rounds, review_rounds, escalation_count,
                total_ai_credits, total_input_tokens, total_output_tokens, updated_at
            ) VALUES (
                'octo/alpha', 77, 'trace-77', 'merged', 'agent-v3[bot]', 177,
                '2026-12-13T10:00:00.000000000Z', NULL, '2026-12-13T10:10:00.000000000Z', NULL,
                NULL, '2026-12-13T11:00:00.000000000Z', '2026-12-13T11:00:00.000000000Z', 'agent-v3[bot]',
                3600000, 3000000,
                0, 600000, 1500000, 600000, 300000, 0, 600000,
                450000, 1, 2, 0,
                3.5, 9000, 1500, '2026-12-13T11:00:00.000000000Z'
            )",
            [],
        )
        .expect("insert v3 lifecycle row");
    }

    let store = SqliteTelemetryStore::open(&db_path).expect("upgrade v3 db");
    assert_eq!(
        store.schema_version().await.expect("version 4"),
        fabrica_telemetry_sqlite::LATEST_SCHEMA_VERSION
    );

    let pre = store
        .get_issue_lifecycle("octo/alpha", 77)
        .await
        .expect("read v3 row")
        .expect("v3 row present");
    assert_eq!(pre.rework_ms, 450_000);
    assert_eq!(pre.rework_active_agent_execution_ms, 0);
    assert_eq!(pre.rework_remote_ci_wait_ms, 0);
    assert_eq!(pre.rework_peer_review_queue_wait_ms, 0);

    let mut updated = pre;
    updated.rework_active_agent_execution_ms = 240_000;
    updated.rework_remote_ci_wait_ms = 120_000;
    updated.rework_peer_review_queue_wait_ms = 90_000;
    store
        .upsert_issue_lifecycle(&updated)
        .await
        .expect("upsert v4 rework subtotals");

    let fetched = store
        .get_issue_lifecycle("octo/alpha", 77)
        .await
        .expect("get_issue_lifecycle")
        .expect("present");
    assert_eq!(fetched.rework_active_agent_execution_ms, 240_000);
    assert_eq!(fetched.rework_remote_ci_wait_ms, 120_000);
    assert_eq!(fetched.rework_peer_review_queue_wait_ms, 90_000);

    let batch = store
        .get_issue_lifecycles_batch(&[("octo/alpha".to_string(), 77)])
        .await
        .expect("get_issue_lifecycles_batch");
    let batch_entry = batch
        .get(&("octo/alpha".to_string(), 77))
        .expect("batch lifecycle present");
    assert_eq!(batch_entry.rework_active_agent_execution_ms, 240_000);
    assert_eq!(batch_entry.rework_remote_ci_wait_ms, 120_000);
    assert_eq!(batch_entry.rework_peer_review_queue_wait_ms, 90_000);

    let listed = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    repo: Some("octo/alpha".to_string()),
                    ..Default::default()
                },
                statuses: Vec::new(),
                role: None,
            },
            &PaginationQuery::default(),
        )
        .await
        .expect("list_issue_lifecycles");
    assert_eq!(listed.issues.len(), 1);
    assert_eq!(listed.issues[0].rework_active_agent_execution_ms, 240_000);
    assert_eq!(listed.issues[0].rework_remote_ci_wait_ms, 120_000);
    assert_eq!(listed.issues[0].rework_peer_review_queue_wait_ms, 90_000);
}

#[tokio::test]
async fn migration_0005_issue_lifecycle_recency_indexes_upgrades_v4_db() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("legacy_v4.db");

    // Seed a database at schema version 4 (0001..=0004) with existing issue_lifecycles rows.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
        )
        .expect("create schema_migrations");
        conn.execute_batch(include_str!("../migrations/0001_init.sql"))
            .expect("apply 0001_init");
        conn.execute_batch(include_str!("../migrations/0002_workflow.sql"))
            .expect("apply 0002_workflow");
        conn.execute_batch(include_str!("../migrations/0003_conwip_cap.sql"))
            .expect("apply 0003_conwip_cap");
        conn.execute_batch(include_str!(
            "../migrations/0004_phase_rework_subtotals.sql"
        ))
        .expect("apply 0004_phase_rework_subtotals");
        conn.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (4, '2026-12-14T00:00:00.000000000Z')",
            [],
        )
        .expect("record v4");
        conn.execute(
            "INSERT INTO issue_lifecycles (
                repo, issue_number, issue_trace_id, status, owner_agent, pr_number,
                merged_at, closed_at,
                pre_claim_triage_wait_ms, pre_claim_backlog_wait_ms,
                active_agent_execution_ms, remote_ci_wait_ms,
                peer_review_queue_wait_ms, human_wait_ms, unattributed_gap_ms,
                rework_ms, rework_rounds, review_rounds, escalation_count,
                total_ai_credits, total_input_tokens, total_output_tokens, updated_at
            ) VALUES (
                'octo/alpha', 88, 'trace-88', 'merged', 'agent-v4[bot]', 188,
                '2026-12-13T11:00:00.000000000Z', '2026-12-13T11:00:00.000000000Z',
                0, 0, 1000, 500, 200, 0, 0,
                0, 0, 1, 0, 1.0, 100, 50, '2026-12-14T01:00:00.000000000Z'
            )",
            [],
        )
        .expect("insert v4 lifecycle row");
    }

    let store = SqliteTelemetryStore::open(&db_path).expect("upgrade v4 db");
    assert_eq!(
        store.schema_version().await.expect("version 5"),
        fabrica_telemetry_sqlite::LATEST_SCHEMA_VERSION
    );

    // Verify all four expression indexes exist in sqlite_master.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("inspect upgraded db");
        for index_name in [
            "idx_issue_lifecycles_recency",
            "idx_issue_lifecycles_status_recency",
            "idx_issue_lifecycles_repo_status_recency",
            "idx_issue_lifecycles_repo_recency",
        ] {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
                    [index_name],
                    |row| row.get(0),
                )
                .expect("query sqlite_master");
            assert!(
                exists,
                "expected index {index_name} to exist after v4 -> v5 upgrade"
            );
        }
    }

    // Verify existing rows remain queryable by merged_at recency via the new indexes.
    let listed = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    repo: Some("octo/alpha".to_string()),
                    from: Some(dt("2026-12-13T10:00:00Z")),
                    to: Some(dt("2026-12-13T12:00:00Z")),
                    ..Default::default()
                },
                statuses: vec![IssueLifecycleStatus::Merged],
                role: None,
            },
            &PaginationQuery::default(),
        )
        .await
        .expect("list upgraded lifecycles");
    assert_eq!(listed.issues.len(), 1);
    assert_eq!(listed.issues[0].issue_number, 88);
}

#[tokio::test]
async fn list_events_for_work_items_chunks_large_filter_sets_and_deduplicates_rows() {
    use fabrica_core::telemetry_api::EventWorkItemFilter;

    let store = SqliteTelemetryStore::open_in_memory().expect("in-memory");
    let t0 = dt("2026-12-11T18:00:00Z");

    // Ingest 3 events: two targeted across distinct chunks and one unrelated historical row.
    let make_ev = |id: &str, issue: u64, pr: u64, offset_secs: i64| {
        let corr = CorrelationContext {
            agent: "agent-a[bot]".to_string(),
            repo: "octo/alpha".to_string(),
            run_id: format!("run-{id}"),
            stage: Some(Stage::Implementation.into()),
            issue_number: Some(issue),
            issue_trace_id: Some(compute_issue_trace_id("octo/alpha", issue)),
            pr_number: Some(pr),
            ..Default::default()
        };
        let mut rec = LogRecord::new(
            LogLevel::Info,
            events::COPILOT_COMPLETED,
            &corr,
            t0 + Duration::seconds(offset_secs),
            Map::new(),
        );
        rec.event_id = id.to_string();
        rec
    };

    store
        .ingest_events(&[
            make_ev("chunk-hit-1", 1, 1001, 10),
            make_ev("chunk-unrelated", 9999, 19999, 20),
            make_ev("chunk-hit-2", 250, 1250, 30),
        ])
        .await
        .expect("ingest events");

    // Build > 200 filters so multiple SQL batches execute, with `chunk-hit-1` matching both a
    // `Pr` filter in batch 1 and an `Issue` filter in a later batch.
    let mut filters: Vec<EventWorkItemFilter> = (1u64..=250)
        .map(|n| EventWorkItemFilter::Pr {
            repo: "octo/alpha".to_string(),
            pr_number: 1000 + n,
        })
        .collect();
    filters.push(EventWorkItemFilter::Issue {
        repo: "octo/alpha".to_string(),
        issue_number: 1,
    });

    let rows = store
        .list_events_for_work_items(&[events::COPILOT_COMPLETED], &filters, None)
        .await
        .expect("chunked query");

    let ids: Vec<&str> = rows.iter().map(|ev| ev.record.event_id.as_str()).collect();
    assert_eq!(ids, vec!["chunk-hit-1", "chunk-hit-2"]);
}

#[tokio::test]
async fn get_issue_lifecycles_batch_chunks_large_key_sets_and_enforces_repo_isolation() {
    let store = SqliteTelemetryStore::open_in_memory().expect("in-memory");
    let t0 = dt("2026-12-11T19:00:00Z");

    let make_lc =
        |repo: &str, issue_number: u64, status: IssueLifecycleStatus| IssueLifecycleSummary {
            repo: repo.to_string(),
            issue_number,
            issue_trace_id: compute_issue_trace_id(repo, issue_number),
            status,
            owner_agent: Some("agent-a[bot]".to_string()),
            pr_number: Some(issue_number + 1000),
            issue_created_at: None,
            triage_completed_at: None,
            first_claimed_at: None,
            pr_opened_at: None,
            handoff_at: None,
            merged_at: (status == IssueLifecycleStatus::Merged).then_some(t0),
            closed_at: None,
            merged_by: None,
            lead_time_ms: None,
            cycle_time_ms: None,
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: 0,
            active_agent_execution_ms: 0,
            remote_ci_wait_ms: 0,
            peer_review_queue_wait_ms: 0,
            human_wait_ms: 0,
            unattributed_gap_ms: 0,
            rework_ms: 0,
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
            review_rounds: 0,
            escalation_count: 0,
            total_ai_credits: 0.0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            updated_at: t0,
        };

    let lc_alpha_1 = make_lc("octo/alpha", 1, IssueLifecycleStatus::Merged);
    let lc_alpha_250 = make_lc("octo/alpha", 250, IssueLifecycleStatus::InProgress);
    let lc_beta_1 = make_lc("octo/beta", 1, IssueLifecycleStatus::AwaitingReview);
    let lc_beta_999 = make_lc("octo/beta", 999, IssueLifecycleStatus::Open);

    for lc in [&lc_alpha_1, &lc_alpha_250, &lc_beta_1, &lc_beta_999] {
        store.upsert_issue_lifecycle(lc).await.expect("upsert lc");
    }

    // Build > 200 unique keys across multiple chunks plus duplicates and wrong-repo keys.
    let mut keys: Vec<(String, u64)> = (1u64..=250)
        .map(|n| ("octo/alpha".to_string(), n))
        .collect();
    keys.push(("octo/alpha".to_string(), 1)); // duplicate
    keys.push(("octo/beta".to_string(), 1)); // matching repo-b key
    keys.push(("octo/alpha".to_string(), 999)); // wrong repo for beta's #999

    let result = store
        .get_issue_lifecycles_batch(&keys)
        .await
        .expect("batch lookup");

    assert_eq!(result.len(), 3);
    assert_eq!(
        result.get(&("octo/alpha".to_string(), 1)),
        Some(&lc_alpha_1)
    );
    assert_eq!(
        result.get(&("octo/alpha".to_string(), 250)),
        Some(&lc_alpha_250)
    );
    assert_eq!(result.get(&("octo/beta".to_string(), 1)), Some(&lc_beta_1));
    assert!(!result.contains_key(&("octo/beta".to_string(), 999)));
    assert!(!result.contains_key(&("octo/alpha".to_string(), 999)));
}
