//! Live PostgreSQL 16+ integration tests for `fabrica-telemetry-postgres`.
//!
//! These tests are automatically enabled when `FABRICA_TEST_POSTGRES_URL` is set
//! (for example: `postgres://postgres:postgres@127.0.0.1:5432/fabrica_test`).
//! When unset, each test returns early with an informational message so `cargo test`
//! succeeds on machines without a local PostgreSQL instance.

use chrono::{DateTime, Duration, Utc};
use fabrica_core::config::LogLevel;
use fabrica_core::stage::Stage;
use fabrica_core::telemetry::{
    CorrelationContext, HostProfile, LogRecord, MetricRecord, RunnerHeartbeatFields, RunnerState,
    RunnerStopReason, RunnerStoppedFields, compute_issue_trace_id, events, fields_from_serialize,
};
use fabrica_core::telemetry_api::{
    AgentIssueRole, AgentRoleFilter, BaselineSourceFilter, IssueLifecycleStatus,
    IssueLifecycleSummary, IssueParticipantRecord, IssuesQuery, PaginationQuery,
    StoredGitHubTimelineEvent, TelemetryStore, TimeRangeQuery,
};
use fabrica_telemetry_postgres::{
    LATEST_SCHEMA_VERSION, MIGRATIONS, PostgresTelemetryStore, acquire_ingest_seq_lock,
    migrations::split_sql_statements,
    query::{
        IssuesCursor, push_list_issue_lifecycles_query,
        push_list_merged_issue_throughput_records_query,
    },
};
use serde_json::{Map, json};
use sqlx_core::{executor::Executor, query_builder::QueryBuilder, row::Row};
use sqlx_postgres::{PgConnectOptions, PgPool, PgPoolOptions, Postgres};
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::Arc;
use uuid::Uuid;

const TEST_URL_ENV: &str = "FABRICA_TEST_POSTGRES_URL";

struct IsolatedSchema {
    admin_pool: PgPool,
    schema_name: String,
    store: PostgresTelemetryStore,
}

impl IsolatedSchema {
    async fn setup() -> Option<Self> {
        let Ok(url) = std::env::var(TEST_URL_ENV) else {
            eprintln!("skipping postgres integration test ({TEST_URL_ENV} not set)");
            return None;
        };
        if url.trim().is_empty() {
            eprintln!("skipping postgres integration test ({TEST_URL_ENV} is empty)");
            return None;
        }

        let schema_name = format!("fabrica_test_{}", Uuid::new_v4().simple());
        let base_opts = PgConnectOptions::from_str(&url).expect("valid FABRICA_TEST_POSTGRES_URL");

        let admin_pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(base_opts.clone())
            .await
            .expect("connect admin pool");

        admin_pool
            .execute(format!("CREATE SCHEMA \"{schema_name}\"").as_str())
            .await
            .expect("create isolated test schema");

        let schema_for_hook = schema_name.clone();
        let pool = PgPoolOptions::new()
            .max_connections(8)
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
            .expect("connect isolated pool");

        let store = PostgresTelemetryStore::from_pool(pool);
        let version = store.migrate().await.expect("run embedded migrations");
        assert_eq!(version, LATEST_SCHEMA_VERSION);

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

fn dt(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .with_timezone(&Utc)
}

#[tokio::test]
async fn exercises_full_telemetry_store_multi_repo_and_per_agent_contract() {
    let Some(env) = IsolatedSchema::setup().await else {
        return;
    };
    let store = &env.store;

    assert_eq!(store.backend_name(), "postgres");
    assert_eq!(store.schema_version().await.unwrap(), LATEST_SCHEMA_VERSION);
    // Migrations are idempotent
    assert_eq!(store.migrate().await.unwrap(), LATEST_SCHEMA_VERSION);

    let t0 = dt("2026-12-11T10:00:00Z");
    let t1 = t0 + Duration::minutes(1);
    let t2 = t0 + Duration::minutes(2);
    let t3 = t0 + Duration::minutes(3);

    // 1. Ingest heartbeats across two repos and two agents + stopped event + work/review/baseline events
    let hb_alpha_a = LogRecord::new(
        LogLevel::Info,
        events::RUNNER_HEARTBEAT,
        &CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/repo-a".to_string(),
            run_id: "run-a1".to_string(),
            stage: Some(Stage::Implementation.into()),
            issue_number: Some(10),
            ..Default::default()
        },
        t0,
        fields_from_serialize(&RunnerHeartbeatFields {
            state: RunnerState::Active,
            runner_version: "0.1.0".to_string(),
            revision: None,
            host_profile: HostProfile {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                cpu_count: 4,
                containerized: true,
            },
            stage_started_at: Some(t0),
            model: Some("gemini-4-neon".to_string()),
            active_issue_count: 1,
            polling_interval_seconds: 60,
            heartbeat_interval_seconds: 30,
            max_active_backlog_items: Some(3),
            last_error: None,
        }),
    );

    let hb_alpha_b = LogRecord::new(
        LogLevel::Info,
        events::RUNNER_HEARTBEAT,
        &CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/repo-b".to_string(),
            run_id: "run-b1".to_string(),
            ..Default::default()
        },
        t1,
        fields_from_serialize(&RunnerHeartbeatFields {
            state: RunnerState::Idle,
            runner_version: "0.1.0".to_string(),
            revision: None,
            host_profile: HostProfile {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                cpu_count: 4,
                containerized: true,
            },
            stage_started_at: None,
            model: None,
            active_issue_count: 0,
            polling_interval_seconds: 60,
            heartbeat_interval_seconds: 30,
            max_active_backlog_items: Some(5),
            last_error: None,
        }),
    );

    let stopped_alpha_b = LogRecord::new(
        LogLevel::Info,
        events::RUNNER_STOPPED,
        &CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/repo-b".to_string(),
            run_id: "run-b1".to_string(),
            ..Default::default()
        },
        t2,
        fields_from_serialize(&RunnerStoppedFields {
            reason: RunnerStopReason::CompletedOnce,
            exit_code: 0,
            uptime_ms: 60_000,
        }),
    );

    let work_author = LogRecord::new(
        LogLevel::Info,
        events::PR_OPENED,
        &CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/repo-a".to_string(),
            run_id: "run-a1".to_string(),
            stage: Some(Stage::Implementation.into()),
            issue_number: Some(10),
            pr_number: Some(100),
            head_sha: Some("abc123".to_string()),
            ..Default::default()
        },
        t1,
        Map::new(),
    );

    let review_peer = LogRecord::new(
        LogLevel::Info,
        events::REVIEW_SUBMITTED,
        &CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            repo: "octo/repo-a".to_string(),
            run_id: "run-r1".to_string(),
            stage: Some(Stage::Review.into()),
            issue_number: Some(10),
            pr_number: Some(100),
            ..Default::default()
        },
        t2,
        Map::new(),
    );

    let mut cmd_fields = Map::new();
    cmd_fields.insert("source".to_string(), json!("runner_gate"));
    cmd_fields.insert("category".to_string(), json!("check"));
    cmd_fields.insert("command_fingerprint".to_string(), json!("cmd:check"));
    cmd_fields.insert("cache_state".to_string(), json!("warm"));
    cmd_fields.insert("duration_ms".to_string(), json!(1500));
    cmd_fields.insert("exit_code".to_string(), json!(0));
    let cmd_ev = LogRecord::new(
        LogLevel::Info,
        events::COMMAND_COMPLETED,
        &CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/repo-a".to_string(),
            run_id: "run-a1".to_string(),
            stage: Some(Stage::Implementation.into()),
            issue_number: Some(10),
            pr_number: Some(100),
            head_sha: Some("abc123".to_string()),
            ..Default::default()
        },
        t3,
        cmd_fields,
    );

    let batch = vec![
        hb_alpha_a.clone(),
        hb_alpha_b,
        stopped_alpha_b,
        work_author.clone(),
        review_peer,
        cmd_ev,
    ];
    let outcome1 = store.ingest_events(&batch).await.unwrap();
    assert_eq!(outcome1.response.accepted, 6);
    assert_eq!(outcome1.response.duplicates, 0);
    assert_eq!(outcome1.response.rejected, 0);
    assert_eq!(outcome1.accepted_event_ids.len(), 6);

    // Re-ingesting the same batch is strictly idempotent
    let outcome2 = store.ingest_events(&batch).await.unwrap();
    assert_eq!(outcome2.response.accepted, 0);
    assert_eq!(outcome2.response.duplicates, 6);
    assert_eq!(outcome2.accepted_event_ids, Vec::<String>::new());

    // 2. Metrics ingestion idempotency
    let mut labels = BTreeMap::new();
    labels.insert("repo".to_string(), "octo/repo-a".to_string());
    labels.insert("agent".to_string(), "octo-agent-alejandro[bot]".to_string());
    let metric = MetricRecord::counter("fabrica.pr.merged.count", 1.0, labels, t3);
    let m1 = store
        .ingest_metrics(std::slice::from_ref(&metric))
        .await
        .unwrap();
    assert_eq!(m1.accepted, 1);
    let m2 = store.ingest_metrics(&[metric]).await.unwrap();
    assert_eq!(m2.duplicates, 1);

    // 3. Fleet queries: all repos vs single repo vs agent + get/upsert_fleet_state
    let all_fleet = store.list_fleet_agents(None, None).await.unwrap();
    assert_eq!(all_fleet.len(), 2);
    let repo_b_fleet = store
        .list_fleet_agents(Some("octo/repo-b"), None)
        .await
        .unwrap();
    assert_eq!(repo_b_fleet.len(), 1);
    assert_eq!(repo_b_fleet[0].stopped_at, Some(t2));
    assert_eq!(repo_b_fleet[0].max_active_backlog_items, Some(5));

    let fetched_b = store
        .get_fleet_state("octo/repo-b", "octo-agent-alejandro[bot]")
        .await
        .unwrap()
        .expect("repo-b fleet state");
    assert_eq!(fetched_b.stopped_at, Some(t2));
    assert_eq!(fetched_b.max_active_backlog_items, Some(5));
    // Older snapshot must not regress newer last_seen_at
    let mut stale_b = fetched_b.clone();
    stale_b.last_seen_at = t0;
    stale_b.stopped_at = None;
    store.upsert_fleet_state(&stale_b).await.unwrap();
    let after_stale = store
        .get_fleet_state("octo/repo-b", "octo-agent-alejandro[bot]")
        .await
        .unwrap()
        .expect("repo-b fleet state after stale write");
    assert_eq!(after_stale.last_seen_at, t2);
    assert_eq!(after_stale.stopped_at, Some(t2));

    // 4. Issue participants (auto-projected + explicit upsert)
    let participants = store
        .list_issue_participants(&TimeRangeQuery::default(), None)
        .await
        .unwrap();
    assert_eq!(participants.len(), 2);

    let explicit_participant = IssueParticipantRecord {
        repo: "octo/repo-b".to_string(),
        issue_number: 20,
        issue_trace_id: compute_issue_trace_id("octo/repo-b", 20),
        agent: "octo-agent-beatriz[bot]".to_string(),
        role: AgentIssueRole::Author,
        first_seen_at: t0,
        last_seen_at: t2,
    };
    assert_eq!(
        store
            .upsert_issue_participants(&[explicit_participant])
            .await
            .unwrap(),
        1
    );

    let reviewer_only = store
        .list_issue_participants(
            &TimeRangeQuery {
                agent: Some("octo-agent-beatriz[bot]".to_string()),
                ..Default::default()
            },
            Some(AgentIssueRole::Reviewer),
        )
        .await
        .unwrap();
    assert_eq!(reviewer_only.len(), 1);
    assert_eq!(reviewer_only[0].repo, "octo/repo-a");
    assert_eq!(reviewer_only[0].issue_number, 10);

    // 5. Issue lifecycles + multi-repo agent/role filtering + cursor pagination
    let lifecycle_a = IssueLifecycleSummary {
        repo: "octo/repo-a".to_string(),
        issue_number: 10,
        issue_trace_id: compute_issue_trace_id("octo/repo-a", 10),
        status: IssueLifecycleStatus::Merged,
        owner_agent: Some("octo-agent-alejandro[bot]".to_string()),
        pr_number: Some(100),
        issue_created_at: Some(t0),
        triage_completed_at: None,
        first_claimed_at: Some(t0),
        pr_opened_at: Some(t1),
        handoff_at: None,
        merged_at: Some(t3),
        closed_at: Some(t3),
        merged_by: Some("octo-agent-alejandro[bot]".to_string()),
        lead_time_ms: Some(180_000),
        cycle_time_ms: Some(180_000),
        pre_claim_triage_wait_ms: 0,
        pre_claim_backlog_wait_ms: 0,
        active_agent_execution_ms: 120_000,
        remote_ci_wait_ms: 30_000,
        peer_review_queue_wait_ms: 15_000,
        human_wait_ms: 0,
        unattributed_gap_ms: 15_000,
        rework_ms: 45_000,
        rework_unavailable: false,
        rework_active_agent_execution_ms: 25_000,
        rework_remote_ci_wait_ms: 15_000,
        rework_peer_review_queue_wait_ms: 5_000,
        workflow: fabrica_core::telemetry::WorkflowId::default(),
        has_runner_telemetry: false,
        pre_claim_human_wait_ms: 0,
        first_pass_ms: 0,
        backward_loop_ms: 0,
        intra_phase_loop_ms: 0,
        backward_loop_cycles: 0,
        intra_phase_loop_cycles: 0,
        loop_breakdown: Vec::new(),
        rework_rounds: 1,
        review_rounds: 1,
        escalation_count: 0,
        total_ai_credits: 2.5,
        total_input_tokens: 1000,
        total_output_tokens: 500,
        updated_at: t3,
    };
    let mut lifecycle_b = lifecycle_a.clone();
    lifecycle_b.repo = "octo/repo-b".to_string();
    lifecycle_b.issue_number = 20;
    lifecycle_b.issue_trace_id = compute_issue_trace_id("octo/repo-b", 20);
    lifecycle_b.owner_agent = Some("octo-agent-beatriz[bot]".to_string());
    lifecycle_b.updated_at = t2;

    store.upsert_issue_lifecycle(&lifecycle_a).await.unwrap();
    store.upsert_issue_lifecycle(&lifecycle_b).await.unwrap();

    // Beatriz participated in both repos (Reviewer on repo-a#10, Author on repo-b#20)
    let beatriz_any = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    agent: Some("octo-agent-beatriz[bot]".to_string()),
                    ..Default::default()
                },
                role: Some(AgentRoleFilter::Any),
                ..Default::default()
            },
            &PaginationQuery {
                limit: Some(1),
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(beatriz_any.issues.len(), 1);
    assert!(beatriz_any.next_cursor.is_some());

    let beatriz_page2 = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    agent: Some("octo-agent-beatriz[bot]".to_string()),
                    ..Default::default()
                },
                role: Some(AgentRoleFilter::Any),
                ..Default::default()
            },
            &PaginationQuery {
                limit: Some(1),
                cursor: beatriz_any.next_cursor,
            },
        )
        .await
        .unwrap();
    assert_eq!(beatriz_page2.issues.len(), 1);
    assert_eq!(beatriz_page2.next_cursor, None);

    let beatriz_reviewer = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    agent: Some("octo-agent-beatriz[bot]".to_string()),
                    ..Default::default()
                },
                statuses: vec![IssueLifecycleStatus::Merged],
                role: Some(AgentRoleFilter::Reviewer),
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .unwrap();
    assert_eq!(beatriz_reviewer.issues.len(), 1);
    assert_eq!(beatriz_reviewer.issues[0].repo, "octo/repo-a");

    let multi_status = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    agent: Some("octo-agent-beatriz[bot]".to_string()),
                    ..Default::default()
                },
                statuses: vec![
                    IssueLifecycleStatus::Merged,
                    IssueLifecycleStatus::InProgress,
                    IssueLifecycleStatus::Merged,
                ],
                role: Some(AgentRoleFilter::Any),
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .unwrap();
    assert_eq!(multi_status.issues.len(), 2);

    // 6. GitHub timeline events, issue events, agent events pagination, baselines
    let gh_ev = StoredGitHubTimelineEvent {
        repo: "octo/repo-a".to_string(),
        entity_type: "issue".to_string(),
        entity_number: 10,
        github_event_id: "gh-1".to_string(),
        event_type: "unlabeled".to_string(),
        actor: Some("maintainer".to_string()),
        label_name: Some("needs-triage".to_string()),
        pr_number: None,
        merge_commit_sha: None,
        state_reason: None,
        occurred_at: t0,
    };
    assert_eq!(
        store.upsert_github_timeline_events(&[gh_ev]).await.unwrap(),
        1
    );
    let gh_timeline = store
        .get_issue_github_timeline("octo/repo-a", 10)
        .await
        .unwrap();
    assert_eq!(gh_timeline.len(), 1);

    let trace_id = compute_issue_trace_id("octo/repo-a", 10);
    let issue_events = store
        .get_issue_events("octo/repo-a", &trace_id)
        .await
        .unwrap();
    assert_eq!(issue_events.len(), 4);

    let page1 = store
        .list_agent_events(
            &TimeRangeQuery {
                agent: Some("octo-agent-alejandro[bot]".to_string()),
                ..Default::default()
            },
            &PaginationQuery {
                limit: Some(2),
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(page1.events.len(), 2);
    assert!(page1.next_cursor.is_some());

    let baselines = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("runner_gate")),
            &TimeRangeQuery {
                repo: Some("octo/repo-a".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(baselines.len(), 1);
    assert_eq!(baselines[0].agent, "octo-agent-alejandro[bot]");
    assert_eq!(baselines[0].duration_ms, 1500);

    let cmd_family_baselines = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::CommandFamily),
            &TimeRangeQuery {
                repo: Some("octo/repo-a".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(cmd_family_baselines, baselines);

    let exact_command_baselines = store
        .query_execution_baselines(
            Some(BaselineSourceFilter::Exact("command")),
            &TimeRangeQuery {
                repo: Some("octo/repo-a".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(exact_command_baselines, Vec::new());
    // Explicit baseline insert deduplicates by event_id
    assert_eq!(
        store
            .insert_execution_baselines(std::slice::from_ref(&baselines[0]))
            .await
            .unwrap(),
        0
    );

    env.teardown().await;
}

#[tokio::test]
async fn advisory_lock_serializes_concurrent_ingest_until_commit() {
    let Some(env) = IsolatedSchema::setup().await else {
        return;
    };
    let store = Arc::new(env.store.clone());
    let pool = store.pool();

    let now = Utc::now();

    // T1 acquires the ingest seq advisory lock and inserts a first event without committing.
    let mut tx1 = pool.begin().await.unwrap();
    acquire_ingest_seq_lock(&mut tx1).await.unwrap();
    let seq_a1: i64 = sqlx_core::query_scalar::query_scalar(
        "INSERT INTO telemetry_events (
            event_id, telemetry_schema_version, ts, level, event, agent, repo, run_id, fields_json
         ) VALUES ('ev-a1', 1, $1, 'info', 'work.claimed', 'bot-a', 'octo/demo', 'run-1', '{}'::jsonb)
         RETURNING seq",
    )
    .bind(now)
    .fetch_one(&mut *tx1)
    .await
    .unwrap();

    // T2 attempts a concurrent multi-row ingest_events call; it must wait on the advisory
    // lock rather than committing ahead of T1 or interleaving seq values with T1.
    let store_t2 = Arc::clone(&store);
    let t2_handle = tokio::spawn(async move {
        let b1 = LogRecord::new(
            LogLevel::Info,
            events::PR_OPENED,
            &CorrelationContext {
                agent: "bot-b".to_string(),
                repo: "octo/demo".to_string(),
                run_id: "run-2".to_string(),
                ..Default::default()
            },
            now + Duration::seconds(1),
            Map::new(),
        );
        let b2 = LogRecord::new(
            LogLevel::Info,
            events::REVIEW_SUBMITTED,
            &CorrelationContext {
                agent: "bot-b".to_string(),
                repo: "octo/demo".to_string(),
                run_id: "run-2".to_string(),
                ..Default::default()
            },
            now + Duration::seconds(2),
            Map::new(),
        );
        store_t2.ingest_events(&[b1, b2]).await.unwrap()
    });

    tokio::time::sleep(std::time::Duration::from_millis(75)).await;
    assert!(
        !t2_handle.is_finished(),
        "concurrent ingest_events must block on the advisory lock until T1 commits"
    );

    // While T1 is still open, nothing from T1 or T2 is visible to an SSE consumer.
    let visible_before_commit = store
        .list_events_after_seq(Some("octo/demo"), None, 0, 100)
        .await
        .unwrap();
    assert_eq!(visible_before_commit, Vec::new());

    // T1 inserts a second row in the same multi-row transaction and commits.
    let seq_a2: i64 = sqlx_core::query_scalar::query_scalar(
        "INSERT INTO telemetry_events (
            event_id, telemetry_schema_version, ts, level, event, agent, repo, run_id, fields_json
         ) VALUES ('ev-a2', 1, $1, 'info', 'stage.started', 'bot-a', 'octo/demo', 'run-1', '{}'::jsonb)
         RETURNING seq",
    )
    .bind(now + Duration::milliseconds(500))
    .fetch_one(&mut *tx1)
    .await
    .unwrap();
    tx1.commit().await.unwrap();

    // T2 now unblocks and commits its batch with strictly higher seq values.
    let t2_outcome = t2_handle.await.unwrap();
    assert_eq!(t2_outcome.response.accepted, 2);

    let visible_after_commit = store
        .list_events_after_seq(Some("octo/demo"), None, 0, 100)
        .await
        .unwrap();
    assert_eq!(visible_after_commit.len(), 4);
    assert_eq!(visible_after_commit[0].seq, seq_a1);
    assert_eq!(visible_after_commit[1].seq, seq_a2);
    assert!(visible_after_commit[2].seq > seq_a2);
    assert!(visible_after_commit[3].seq > visible_after_commit[2].seq);

    env.teardown().await;
}

#[tokio::test]
async fn advisory_lock_watermark_prevents_skips_under_concurrent_writers() {
    let Some(env) = IsolatedSchema::setup().await else {
        return;
    };
    let store = Arc::new(env.store.clone());

    let writer_count = 4usize;
    let batches_per_writer = 5usize;
    let events_per_batch = 3usize;
    let expected_total = writer_count * batches_per_writer * events_per_batch;

    let mut handles = Vec::new();
    for w in 0..writer_count {
        let s = Arc::clone(&store);
        handles.push(tokio::spawn(async move {
            for b in 0..batches_per_writer {
                let batch: Vec<LogRecord> = (0..events_per_batch)
                    .map(|i| {
                        LogRecord::new(
                            LogLevel::Info,
                            events::WORK_CLAIMED,
                            &CorrelationContext {
                                agent: format!("bot-{w}"),
                                repo: "octo/concurrent".to_string(),
                                run_id: format!("run-{w}-{b}-{i}"),
                                ..Default::default()
                            },
                            Utc::now(),
                            Map::new(),
                        )
                    })
                    .collect();
                s.ingest_events(&batch).await.unwrap();
            }
        }));
    }

    // Concurrently tail `list_events_after_seq` advancing `last_seq` like an SSE consumer.
    let mut seen_ids = BTreeSet::new();
    let mut last_seq = 0i64;
    while seen_ids.len() < expected_total {
        let batch = store
            .list_events_after_seq(Some("octo/concurrent"), None, last_seq, 25)
            .await
            .unwrap();
        for ev in batch {
            assert!(ev.seq > last_seq);
            last_seq = ev.seq;
            assert!(seen_ids.insert(ev.record.event_id));
        }
        if handles.iter().all(tokio::task::JoinHandle::is_finished)
            && seen_ids.len() < expected_total
        {
            // One final drain after all writers complete
            let tail = store
                .list_events_after_seq(Some("octo/concurrent"), None, last_seq, 200)
                .await
                .unwrap();
            for ev in tail {
                assert!(ev.seq > last_seq);
                last_seq = ev.seq;
                assert!(seen_ids.insert(ev.record.event_id));
            }
            break;
        }
        tokio::task::yield_now().await;
    }

    for h in handles {
        h.await.unwrap();
    }

    assert_eq!(seen_ids.len(), expected_total);

    env.teardown().await;
}

#[tokio::test]
async fn round_trips_custom_stage_and_workflow_identifiers() {
    let Some(env) = IsolatedSchema::setup().await else {
        return;
    };
    let store = &env.store;
    let t0 = dt("2026-12-12T10:00:00Z");
    let t1 = t0 + Duration::seconds(30);

    let security_stage = fabrica_core::stage::StageId::new("security_scan").unwrap();
    let critique_stage = fabrica_core::stage::StageId::new("design_critique").unwrap();
    let security_wf = fabrica_core::telemetry::WorkflowId::new("security-review").unwrap();

    let hb_custom = LogRecord::new(
        LogLevel::Info,
        events::RUNNER_HEARTBEAT,
        &CorrelationContext {
            agent: "octo-agent-sec[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-sec-1".to_string(),
            workflow: Some(security_wf.clone()),
            stage: Some(security_stage.clone()),
            issue_number: Some(42),
            ..Default::default()
        },
        t0,
        fields_from_serialize(&RunnerHeartbeatFields {
            state: RunnerState::Active,
            runner_version: "0.1.0".to_string(),
            revision: None,
            host_profile: HostProfile {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                cpu_count: 4,
                containerized: true,
            },
            stage_started_at: Some(t0),
            model: Some("gemini-4-neon".to_string()),
            active_issue_count: 1,
            polling_interval_seconds: 60,
            heartbeat_interval_seconds: 30,
            max_active_backlog_items: Some(2),
            last_error: None,
        }),
    );

    let ev_default_wf = LogRecord::new(
        LogLevel::Info,
        events::STAGE_TRANSITION,
        &CorrelationContext {
            agent: "octo-agent-sec[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-sec-1".to_string(),
            workflow: None,
            stage: Some(critique_stage.clone()),
            issue_number: Some(42),
            ..Default::default()
        },
        t1,
        Map::new(),
    );

    let outcome = store
        .ingest_events(&[hb_custom.clone(), ev_default_wf.clone()])
        .await
        .unwrap();
    assert_eq!(outcome.response.accepted, 2);

    let events_out = store
        .list_events_after_seq(Some("octo/demo"), None, 0, 10)
        .await
        .unwrap();
    assert_eq!(events_out.len(), 2);
    assert_eq!(events_out[0].record.workflow, security_wf);
    assert_eq!(events_out[0].record.stage, Some(security_stage.clone()));
    assert_eq!(
        events_out[1].record.workflow,
        fabrica_core::telemetry::WorkflowId::default()
    );
    assert_eq!(events_out[1].record.stage, Some(critique_stage));

    let fleet = store
        .get_fleet_state("octo/demo", "octo-agent-sec[bot]")
        .await
        .unwrap()
        .expect("fleet state row must exist");
    assert_eq!(fleet.workflow, security_wf);
    assert_eq!(fleet.stage, Some(security_stage));

    env.teardown().await;
}

#[tokio::test]
async fn migration_0005_upgrades_v4_schema_and_indexes_list_issue_lifecycles_queries() {
    struct PlanCase<'a> {
        label: &'a str,
        query: IssuesQuery,
        cursor: Option<&'a IssuesCursor>,
        expected_indexes: &'a [&'a str],
        allow_sort: bool,
    }

    let Ok(url) = std::env::var(TEST_URL_ENV) else {
        eprintln!("skipping postgres integration test ({TEST_URL_ENV} not set)");
        return;
    };
    if url.trim().is_empty() {
        eprintln!("skipping postgres integration test ({TEST_URL_ENV} is empty)");
        return;
    }

    let schema_name = format!("fabrica_test_{}", Uuid::new_v4().simple());
    let base_opts = PgConnectOptions::from_str(&url).expect("valid FABRICA_TEST_POSTGRES_URL");

    let admin_pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(base_opts.clone())
        .await
        .expect("connect admin pool");

    admin_pool
        .execute(format!("CREATE SCHEMA \"{schema_name}\"").as_str())
        .await
        .expect("create isolated test schema");

    let schema_for_hook = schema_name.clone();
    let pool = PgPoolOptions::new()
        .max_connections(4)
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
        .expect("connect isolated pool");

    // 1. Seed schema at version 4 (migrations 0001..=0004) with pre-existing rows.
    for m in MIGRATIONS.iter().filter(|m| m.version <= 4) {
        for stmt in split_sql_statements(m.sql) {
            pool.execute(stmt.as_str())
                .await
                .unwrap_or_else(|e| panic!("failed applying {}: {e}", m.name));
        }
        sqlx_core::query::query(
            "INSERT INTO schema_migrations (version, applied_at) VALUES ($1, NOW())",
        )
        .bind(i32::try_from(m.version).unwrap())
        .execute(&pool)
        .await
        .expect("record migration");
    }

    // Seed 20,000 rows across 5 repos and 6 statuses with deterministically permuted
    // timestamps (gcd(7919, 20000) = 1). This matches production heap layout where lifecycle
    // updates arrive asynchronously out of insert order (avoiding artificial correlation = 1.0
    // on the recency expression) and is large enough for Postgres's cost model to prefer
    // ordered Index Scans over Bitmap Heap Scan + Sort while remaining under the default
    // ANALYZE sample threshold (30,000 rows) for 100% deterministic statistics.
    pool.execute(
        "INSERT INTO issue_lifecycles (
            repo, issue_number, issue_trace_id, status, owner_agent, pr_number,
            merged_at, closed_at, updated_at
         )
         SELECT
            (ARRAY['octo/alpha', 'octo/beta', 'octo/gamma', 'octo/delta', 'octo/epsilon'])[(g % 5) + 1],
            g::bigint,
            'trace-' || g::text,
            (ARRAY['merged', 'in_progress', 'awaiting_review', 'awaiting_human_merge', 'closed', 'escalated'])[((g / 5) % 6) + 1],
            'agent-a[bot]',
            (g + 10000)::bigint,
            CASE WHEN ((g / 5) % 6) = 0 THEN TIMESTAMPTZ '2026-12-01T00:00:00Z' + (((g * 7919) % 20000) || ' minutes')::interval ELSE NULL END,
            CASE WHEN ((g / 5) % 6) = 4 THEN TIMESTAMPTZ '2026-12-01T00:00:00Z' + (((g * 7919) % 20000) || ' minutes')::interval ELSE NULL END,
            TIMESTAMPTZ '2026-12-01T00:00:00Z' + (((g * 7919) % 20000) || ' minutes')::interval
         FROM generate_series(1, 20000) AS g",
    )
    .await
    .expect("seed issue_lifecycles");

    // 2. Apply v4 -> v5 upgrade via PostgresTelemetryStore::migrate().
    let store = PostgresTelemetryStore::from_pool(pool);
    assert_eq!(store.migrate().await.unwrap(), LATEST_SCHEMA_VERSION);
    assert_eq!(store.schema_version().await.unwrap(), LATEST_SCHEMA_VERSION);

    store
        .pool()
        .execute("ANALYZE issue_lifecycles")
        .await
        .expect("analyze issue_lifecycles");

    let from = dt("2026-12-03T00:00:00Z");
    let to = dt("2026-12-10T00:00:00Z");
    let throughput_to = dt("2026-12-04T00:00:00Z");
    let cursor = IssuesCursor {
        updated_at: dt("2026-12-08T00:00:00Z"),
        repo: "octo/alpha".to_string(),
        issue_number: 700,
    };

    let cases = vec![
        PlanCase {
            label: "unfiltered",
            query: IssuesQuery::default(),
            cursor: None,
            expected_indexes: &["idx_issue_lifecycles_recency"],
            allow_sort: false,
        },
        PlanCase {
            label: "unfiltered + time bounds",
            query: IssuesQuery {
                range: TimeRangeQuery {
                    from: Some(from),
                    to: Some(to),
                    ..Default::default()
                },
                ..Default::default()
            },
            cursor: None,
            expected_indexes: &["idx_issue_lifecycles_recency"],
            allow_sort: false,
        },
        PlanCase {
            label: "unfiltered + cursor",
            query: IssuesQuery::default(),
            cursor: Some(&cursor),
            expected_indexes: &["idx_issue_lifecycles_recency"],
            allow_sort: false,
        },
        PlanCase {
            label: "status=merged (default /issues)",
            query: IssuesQuery {
                statuses: vec![IssueLifecycleStatus::Merged],
                ..Default::default()
            },
            cursor: None,
            expected_indexes: &["idx_issue_lifecycles_status_recency"],
            allow_sort: false,
        },
        PlanCase {
            label: "status=merged + time bounds + cursor",
            query: IssuesQuery {
                range: TimeRangeQuery {
                    from: Some(from),
                    to: Some(to),
                    ..Default::default()
                },
                statuses: vec![IssueLifecycleStatus::Merged],
                ..Default::default()
            },
            cursor: Some(&cursor),
            expected_indexes: &["idx_issue_lifecycles_status_recency"],
            allow_sort: false,
        },
        PlanCase {
            label: "repo + status=merged",
            query: IssuesQuery {
                range: TimeRangeQuery {
                    repo: Some("octo/alpha".to_string()),
                    ..Default::default()
                },
                statuses: vec![IssueLifecycleStatus::Merged],
                ..Default::default()
            },
            cursor: None,
            expected_indexes: &["idx_issue_lifecycles_repo_status_recency"],
            allow_sort: false,
        },
        PlanCase {
            label: "repo + status=merged + time bounds + cursor",
            query: IssuesQuery {
                range: TimeRangeQuery {
                    repo: Some("octo/alpha".to_string()),
                    from: Some(from),
                    to: Some(to),
                    ..Default::default()
                },
                statuses: vec![IssueLifecycleStatus::Merged],
                ..Default::default()
            },
            cursor: Some(&cursor),
            expected_indexes: &["idx_issue_lifecycles_repo_status_recency"],
            allow_sort: false,
        },
        PlanCase {
            label: "repo unfiltered (all statuses) + time bounds + cursor",
            query: IssuesQuery {
                range: TimeRangeQuery {
                    repo: Some("octo/alpha".to_string()),
                    from: Some(from),
                    to: Some(to),
                    ..Default::default()
                },
                ..Default::default()
            },
            cursor: Some(&cursor),
            expected_indexes: &["idx_issue_lifecycles_repo_recency"],
            allow_sort: false,
        },
        PlanCase {
            label: "multi-status (in_progress, awaiting_review) + time bounds",
            query: IssuesQuery {
                range: TimeRangeQuery {
                    from: Some(from),
                    to: Some(to),
                    ..Default::default()
                },
                statuses: vec![
                    IssueLifecycleStatus::InProgress,
                    IssueLifecycleStatus::AwaitingReview,
                ],
                ..Default::default()
            },
            cursor: None,
            expected_indexes: &[
                "idx_issue_lifecycles_recency",
                "idx_issue_lifecycles_status_recency",
            ],
            allow_sort: true,
        },
    ];

    let mut tx = store.pool().begin().await.expect("begin explain tx");
    tx.execute("SET LOCAL enable_seqscan = off")
        .await
        .expect("disable seqscan in explain tx");

    for case in cases {
        let mut qb = QueryBuilder::<Postgres>::new("EXPLAIN ");
        push_list_issue_lifecycles_query(&mut qb, &case.query, case.cursor, 51, None);
        let rows = qb
            .build()
            .fetch_all(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("EXPLAIN failed for '{}': {e}", case.label));
        let plan = rows
            .iter()
            .map(|r| r.try_get::<String, _>(0).expect("plan text"))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            case.expected_indexes.iter().any(|idx| plan.contains(idx)),
            "case '{}' expected one of {:?}, got plan:\n{plan}",
            case.label,
            case.expected_indexes
        );
        assert!(
            !plan.contains("Seq Scan"),
            "case '{}' unexpectedly used Seq Scan:\n{plan}",
            case.label
        );
        if !case.allow_sort {
            assert!(
                !plan.contains("Sort  ("),
                "case '{}' unexpectedly introduced a Sort node:\n{plan}",
                case.label
            );
        }
        if case.cursor.is_some() || case.query.range.from.is_some() || case.query.range.to.is_some()
        {
            assert!(
                plan.contains("Index Cond:"),
                "case '{}' expected Index Cond range seek, got plan:\n{plan}",
                case.label
            );
        }
    }

    // ADR 0018 §3.2 GET /v1/kpis/throughput production SQL access patterns (all-repo and repo-scoped)
    let mut tp_all_qb = QueryBuilder::<Postgres>::new("EXPLAIN ");
    push_list_merged_issue_throughput_records_query(
        &mut tp_all_qb,
        None,
        None,
        None,
        from,
        throughput_to,
    );
    let tp_all_rows = tp_all_qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .expect("EXPLAIN all-repo throughput");
    let tp_all_plan = tp_all_rows
        .iter()
        .map(|r| r.try_get::<String, _>(0).expect("plan text"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        tp_all_plan.contains("idx_issue_lifecycles_status_recency"),
        "all-repo throughput query should use idx_issue_lifecycles_status_recency, got:\n{tp_all_plan}"
    );
    assert!(
        tp_all_plan.contains("Index Cond:"),
        "all-repo throughput query should use Index Cond, got:\n{tp_all_plan}"
    );

    let mut tp_repo_qb = QueryBuilder::<Postgres>::new("EXPLAIN ");
    push_list_merged_issue_throughput_records_query(
        &mut tp_repo_qb,
        Some("octo/alpha"),
        None,
        None,
        from,
        throughput_to,
    );
    let tp_repo_rows = tp_repo_qb
        .build()
        .fetch_all(&mut *tx)
        .await
        .expect("EXPLAIN repo-scoped throughput");
    let tp_repo_plan = tp_repo_rows
        .iter()
        .map(|r| r.try_get::<String, _>(0).expect("plan text"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        tp_repo_plan.contains("idx_issue_lifecycles_repo_status_recency"),
        "repo-scoped throughput query should use idx_issue_lifecycles_repo_status_recency, got:\n{tp_repo_plan}"
    );
    assert!(
        tp_repo_plan.contains("Index Cond:"),
        "repo-scoped throughput query should use Index Cond, got:\n{tp_repo_plan}"
    );

    tx.rollback().await.expect("rollback explain tx");

    store.pool().close().await;
    let _ = admin_pool
        .execute(format!("DROP SCHEMA IF EXISTS \"{schema_name}\" CASCADE").as_str())
        .await;
    admin_pool.close().await;
}
