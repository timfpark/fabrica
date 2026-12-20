use super::*;
use crate::test_support::InMemoryTelemetryStore;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use fabrica_core::config::LogLevel;
use fabrica_core::stage::{Stage, StageId};
use fabrica_core::telemetry::{
    CorrelationContext, LogRecord, WorkflowId, compute_issue_trace_id, event_fields, events,
};
use fabrica_core::telemetry_api::{
    BoxFuture, IssueLifecycleKey, IssueLifecycleMap, IssueLifecycleStatus, IssuesListResponse,
    IssuesQuery, PaginationQuery, RepoSyncStatus, StoredGitHubTimelineEvent, TimeRangeQuery,
    TopologyQuery,
};
use serde_json::Map;
use std::sync::Mutex;
use tokio::sync::watch;

mod projection;

#[tokio::test]
async fn rework_backfill_shares_the_page_and_preserves_completed_topology_without_github() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let repo = "octo/demo";
    let now = dt("2026-12-04T00:00:00Z");
    let reconciler = GitHubTimelineReconciler::new(
        store.clone(),
        Arc::new(MockGitHubTimelineClient::default()),
        ReconcilerConfig {
            topology_backfill_limit: 1,
            ..ReconcilerConfig::for_repos([repo])
        },
    );
    let mut legacy = pre_seeded_backlog_lifecycle(repo, 1);
    legacy.closed_at = legacy.merged_at;
    legacy.rework_ms = 60_000;
    legacy.active_agent_execution_ms = 60_000;
    store.upsert_issue_lifecycle(&legacy).await.unwrap();
    let event = |name, stage, minute, fields| {
        make_runner_event(
            name,
            "agent",
            Some(stage),
            1,
            legacy.pr_number,
            dt("2026-12-02T00:00:00Z") + ChronoDuration::minutes(minute),
            fields,
        )
    };
    store
        .ingest_events(&[
            event(events::WORK_CLAIMED, Stage::Implementation, 0, Map::new()),
            event(
                events::REVIEW_SUBMITTED,
                Stage::Review,
                1,
                Map::from_iter([("verdict".into(), json!("request_changes"))]),
            ),
            event(
                events::COPILOT_COMPLETED,
                Stage::Feedback,
                2,
                Map::from_iter([("duration_ms".into(), json!(60_000))]),
            ),
        ])
        .await
        .unwrap();
    reconciler.backfill_topology(now, None).await.unwrap();
    let repaired = store.get_issue_lifecycle(repo, 1).await.unwrap().unwrap();
    assert_eq!(repaired.rework_active_agent_execution_ms, 60_000);
    assert!(repaired.has_runner_telemetry);
    assert_eq!(
        store.list_topology_backfill_units(None, 2).await.unwrap(),
        Vec::new()
    );

    // A different legacy trace has completed topology, but its raw history was pruned.
    let mut pruned = pre_seeded_backlog_lifecycle(repo, 2);
    pruned.issue_trace_id = "b".into();
    store.upsert_issue_lifecycle(&pruned).await.unwrap();
    reconciler.backfill_topology(now, None).await.unwrap();
    pruned.rework_ms = 123;
    pruned.first_pass_ms = 456;
    store.upsert_issue_lifecycle(&pruned).await.unwrap();
    let mut pending = pre_seeded_backlog_lifecycle(repo, 3);
    pending.issue_trace_id = "c".into();
    store.upsert_issue_lifecycle(&pending).await.unwrap();

    let cursor = reconciler
        .backfill_topology(now, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cursor.issue_number, Some(2));
    let row = store.get_issue_lifecycle(repo, 2).await.unwrap().unwrap();
    assert_eq!((row.rework_ms, row.first_pass_ms), (123, 456));
    assert!(row.rework_unavailable);
    let left = store.list_topology_backfill_units(None, 3).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].issue_number, Some(3));
    reconciler
        .backfill_topology(now, Some(&cursor))
        .await
        .unwrap();
    assert_eq!(
        store.list_topology_backfill_units(None, 3).await.unwrap(),
        Vec::new()
    );
    assert_eq!(reconciler.client.state.lock().unwrap().calls, 0);
}

#[tokio::test]
async fn topology_backfill_advances_past_failed_pages_and_retries_without_github() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let now = dt("2026-12-04T00:00:00Z");
    for n in 1..=3 {
        let mut summary = pre_seeded_backlog_lifecycle("octo/demo", n);
        summary.issue_trace_id = format!("trace-{n}");
        store.upsert_issue_lifecycle(&summary).await.unwrap();
    }
    let mut reconciler = GitHubTimelineReconciler::new(
        store.clone(),
        Arc::new(MockGitHubTimelineClient::default()),
        ReconcilerConfig {
            topology_backfill_limit: 1,
            ..Default::default()
        },
    );
    let errors = Arc::new(Mutex::new(Vec::new()));
    let sink = errors.clone();
    reconciler.diagnostic_sink = Box::new(move |value| sink.lock().unwrap().push(value));
    let pending = store.list_topology_backfill_units(None, 10).await.unwrap();
    store.fail_next_lifecycle_upsert("transient write failure");
    let after = reconciler.backfill_topology(now, None).await.unwrap();
    assert_eq!(
        store.list_topology_backfill_units(None, 10).await.unwrap(),
        pending
    );
    assert_eq!(errors.lock().unwrap()[0]["operation"], "topology_backfill");
    let after = reconciler
        .backfill_topology(now, after.as_ref())
        .await
        .unwrap();
    assert_eq!(
        store.list_topology_backfill_units(None, 10).await.unwrap(),
        [pending[0].clone(), pending[2].clone()]
    );
    assert!(
        reconciler
            .backfill_topology(now, after.as_ref())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.list_topology_backfill_units(None, 10).await.unwrap(),
        pending[..1]
    );
    reconciler.config.topology_backfill_limit = 2;
    let mut fourth = pre_seeded_backlog_lifecycle("octo/demo", 4);
    fourth.issue_trace_id = "trace-0".into();
    store.upsert_issue_lifecycle(&fourth).await.unwrap();
    store.fail_next_lifecycle_upsert("transient write failure");
    reconciler.backfill_topology(now, None).await.unwrap();
    let left = store.list_topology_backfill_units(None, 10).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].issue_number, Some(4));
    reconciler.backfill_topology(now, None).await.unwrap();
    assert_eq!(
        store.list_topology_backfill_units(None, 10).await.unwrap(),
        Vec::new()
    );
    assert_eq!(reconciler.client.state.lock().unwrap().calls, 0);
}

#[tokio::test]
async fn topology_backfill_shares_one_background_budget_across_repos() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());
    let repos = ["octo/one", "octo/two"];
    for repo in repos {
        client.set_recent_issues(repo, vec![], "empty");
        let mut run = make_runner_event(
            events::STAGE_TRANSITION,
            "agent",
            None,
            1,
            None,
            dt("2026-12-04T00:00:00Z"),
            Map::from_iter([("workflow_run_id".into(), json!("run"))]),
        );
        run.repo = repo.into();
        run.workflow = WorkflowId::new("pipeline").unwrap();
        run.issue_number = None;
        run.issue_trace_id = None;
        store.ingest_events(&[run]).await.unwrap();
    }
    let mut reconciler = GitHubTimelineReconciler::new(
        store.clone(),
        client,
        ReconcilerConfig {
            topology_backfill_limit: 1,
            ..ReconcilerConfig::for_repos(repos)
        },
    );
    let (tx, rx) = watch::channel(false);
    reconciler.diagnostic_sink = Box::new(move |record| {
        if record["event"] == "telemetry.rest_sweep" {
            tx.send(true).unwrap();
        }
    });
    tokio::time::timeout(
        Duration::from_secs(2),
        Arc::new(reconciler).run_until_shutdown(rx),
    )
    .await
    .unwrap();
    let pending = store.list_topology_backfill_units(None, 10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].repo, "octo/two");
}

fn dt(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .with_timezone(&Utc)
}

#[derive(Default)]
struct LifecycleStoreSpy {
    inner: InMemoryTelemetryStore,
    pages: Mutex<HashMap<Option<String>, Result<IssuesListResponse, TelemetryStoreError>>>,
    singles: Mutex<Vec<IssueLifecycleKey>>,
    batches: Mutex<Vec<Vec<IssueLifecycleKey>>>,
}

impl TelemetryStore for LifecycleStoreSpy {
    fabrica_core::delegate_telemetry_store!(
        self => self.inner,
        except: [list_issue_lifecycles, get_issue_lifecycle, get_issue_lifecycles_batch]
    );

    fn list_issue_lifecycles<'a>(
        &'a self,
        query: &'a IssuesQuery,
        pagination: &'a PaginationQuery,
    ) -> BoxFuture<'a, Result<IssuesListResponse, TelemetryStoreError>> {
        assert!(matches!(pagination.limit, Some(1..=100)));
        let mut page = self
            .pages
            .lock()
            .unwrap()
            .remove(&pagination.cursor)
            .expect("unexpected lifecycle page request");
        if let Ok(page) = &mut page
            && let Some(repo) = &query.range.repo
        {
            page.issues.retain(|lc| lc.repo == *repo);
        }
        Box::pin(async move { page })
    }

    fn get_issue_lifecycle<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Option<IssueLifecycleSummary>, TelemetryStoreError>> {
        self.singles
            .lock()
            .unwrap()
            .push((repo.into(), issue_number));
        self.inner.get_issue_lifecycle(repo, issue_number)
    }

    fn get_issue_lifecycles_batch<'a>(
        &'a self,
        keys: &'a [IssueLifecycleKey],
    ) -> BoxFuture<'a, Result<IssueLifecycleMap, TelemetryStoreError>> {
        self.batches.lock().unwrap().push(keys.to_vec());
        self.inner.get_issue_lifecycles_batch(keys)
    }
}

#[derive(Default)]
struct MockGitHubState {
    issue_snapshots: HashMap<(String, u64), (GitHubIssueSnapshot, String)>,
    issue_errors: HashMap<(String, u64), GitHubTimelineClientError>,
    pr_snapshots: HashMap<(String, u64), (GitHubPrSnapshot, String)>,
    pr_not_modified: usize,
    timelines: HashMap<(String, u64), (Vec<StoredGitHubTimelineEvent>, String)>,
    covered_before: Option<DateTime<Utc>>,
    timeline_not_modified: bool,
    incomplete_linkage: bool,
    timeline_errors: HashMap<(String, u64), GitHubTimelineClientError>,
    recent_issues: HashMap<String, (Vec<GitHubIssueSnapshot>, String)>,
    sweep_requests: HashMap<String, Vec<DateTime<Utc>>>,
    issue_snapshot_calls: HashMap<(String, u64), usize>,
    calls: usize,
}

#[derive(Default)]
struct MockGitHubTimelineClient {
    state: Mutex<MockGitHubState>,
    timeline_gate: Option<tokio::sync::Barrier>,
}

impl MockGitHubTimelineClient {
    fn set_issue_snapshot(&self, repo: &str, snap: GitHubIssueSnapshot, etag: &str) {
        self.state
            .lock()
            .unwrap()
            .issue_snapshots
            .insert((repo.to_string(), snap.number), (snap, etag.to_string()));
    }

    fn set_issue_error(&self, repo: &str, issue_number: u64, err: GitHubTimelineClientError) {
        self.state
            .lock()
            .unwrap()
            .issue_errors
            .insert((repo.to_string(), issue_number), err);
    }

    fn set_timeline_error(&self, repo: &str, issue_number: u64, err: GitHubTimelineClientError) {
        self.state
            .lock()
            .unwrap()
            .timeline_errors
            .insert((repo.to_string(), issue_number), err);
    }

    fn set_pr_snapshot(&self, repo: &str, snap: GitHubPrSnapshot, etag: &str) {
        self.state
            .lock()
            .unwrap()
            .pr_snapshots
            .insert((repo.to_string(), snap.number), (snap, etag.to_string()));
    }

    fn set_timeline(
        &self,
        repo: &str,
        issue_number: u64,
        events: Vec<StoredGitHubTimelineEvent>,
        etag: &str,
    ) {
        self.state
            .lock()
            .unwrap()
            .timelines
            .insert((repo.to_string(), issue_number), (events, etag.to_string()));
    }

    fn set_recent_issues(&self, repo: &str, issues: Vec<GitHubIssueSnapshot>, etag: &str) {
        self.state
            .lock()
            .unwrap()
            .recent_issues
            .insert(repo.to_string(), (issues, etag.to_string()));
    }

    fn issue_snapshot_calls(&self, repo: &str, issue_number: u64) -> usize {
        self.state
            .lock()
            .unwrap()
            .issue_snapshot_calls
            .get(&(repo.to_string(), issue_number))
            .copied()
            .unwrap_or(0)
    }
}

impl GitHubTimelineClient for MockGitHubTimelineClient {
    fn fetch_timeline<'a>(
        &'a self,
        repo: &'a str,
        target: GitHubTimelineTarget,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubTimelineBatch>, GitHubTimelineClientError>>
    {
        Box::pin(async move {
            let issue_number = target.number();
            if let Some(gate) = &self.timeline_gate {
                gate.wait().await;
                gate.wait().await;
            }
            let mut st = self.state.lock().unwrap();
            st.calls += 1;
            if let Some(err) = st.timeline_errors.get(&(repo.to_string(), issue_number)) {
                return Err(err.clone());
            }
            let Some((events, current_etag)) = st.timelines.get(&(repo.to_string(), issue_number))
            else {
                return Ok(ConditionalResponse::Modified {
                    value: GitHubTimelineBatch::default(),
                    etag: None,
                });
            };
            if st.timeline_not_modified || etag == Some(current_etag.as_str()) {
                return Ok(ConditionalResponse::NotModified);
            }
            Ok(ConditionalResponse::Modified {
                value: GitHubTimelineBatch {
                    events: events.clone(),
                    coverage: st.covered_before.map(|before| {
                        fabrica_core::telemetry_api::GitHubTimelineCoverage {
                            repo: repo.into(),
                            target,
                            before,
                        }
                    }),
                    incomplete_linkage: st.incomplete_linkage,
                    ..Default::default()
                },
                etag: Some(current_etag.clone()),
            })
        })
    }

    fn fetch_issue_snapshot<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubIssueSnapshot>, GitHubTimelineClientError>>
    {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.calls += 1;
            *st.issue_snapshot_calls
                .entry((repo.to_string(), issue_number))
                .or_insert(0) += 1;
            if let Some(err) = st.issue_errors.get(&(repo.to_string(), issue_number)) {
                return Err(err.clone());
            }
            let Some((snap, current_etag)) =
                st.issue_snapshots.get(&(repo.to_string(), issue_number))
            else {
                return Err(GitHubTimelineClientError::Request("not found".to_string()));
            };
            if etag == Some(current_etag.as_str()) {
                return Ok(ConditionalResponse::NotModified);
            }
            Ok(ConditionalResponse::Modified {
                value: snap.clone(),
                etag: Some(current_etag.clone()),
            })
        })
    }

    fn fetch_pr_snapshot<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubPrSnapshot>, GitHubTimelineClientError>>
    {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.calls += 1;
            let Some((snap, current_etag)) = st.pr_snapshots.get(&(repo.to_string(), pr_number))
            else {
                return Err(GitHubTimelineClientError::Request("not found".to_string()));
            };
            if etag == Some(current_etag.as_str()) {
                st.pr_not_modified += 1;
                return Ok(ConditionalResponse::NotModified);
            }
            Ok(ConditionalResponse::Modified {
                value: snap.clone(),
                etag: Some(current_etag.clone()),
            })
        })
    }

    fn list_recently_updated_issues<'a>(
        &'a self,
        repo: &'a str,
        since: DateTime<Utc>,
        etag: Option<&'a str>,
    ) -> BoxFuture<
        'a,
        Result<ConditionalResponse<Vec<GitHubIssueSnapshot>>, GitHubTimelineClientError>,
    > {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            st.calls += 1;
            st.sweep_requests
                .entry(repo.to_owned())
                .or_default()
                .push(since);
            let Some((issues, current_etag)) = st.recent_issues.get(repo) else {
                return Ok(ConditionalResponse::Modified {
                    value: Vec::new(),
                    etag: None,
                });
            };
            if etag == Some(current_etag.as_str()) {
                return Ok(ConditionalResponse::NotModified);
            }
            Ok(ConditionalResponse::Modified {
                value: issues
                    .iter()
                    .filter(|issue| issue.updated_at > since)
                    .cloned()
                    .collect(),
                etag: Some(current_etag.clone()),
            })
        })
    }
}

fn make_runner_event(
    event: &str,
    agent: &str,
    stage: Option<Stage>,
    issue_number: u64,
    pr_number: Option<u64>,
    ts: DateTime<Utc>,
    fields: Map<String, Value>,
) -> LogRecord {
    let corr = CorrelationContext {
        agent: agent.to_string(),
        repo: "octo/demo".to_string(),
        run_id: "run-1".to_string(),
        workflow: None,
        stage: stage.map(Into::into),
        issue_number: Some(issue_number),
        issue_trace_id: Some(compute_issue_trace_id("octo/demo", issue_number)),
        pr_number,
        base_sha: None,
        head_sha: None,
        merge_commit_sha: None,
        copilot_session_id: None,
    };
    LogRecord::new(LogLevel::Info, event, &corr, ts, fields)
}

#[tokio::test]
async fn copilot_usage_matches_across_services_and_falls_back_only_without_completions() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let start = dt("2026-12-11T10:00:00Z");
    let missing = start + ChronoDuration::minutes(1);
    let merged = missing + ChronoDuration::minutes(1);
    let record = |event, ts, fields: Value| {
        make_runner_event(
            event,
            "agent",
            Some(Stage::Implementation),
            45,
            Some(90),
            ts,
            fields.as_object().unwrap().clone(),
        )
    };
    let completed = events::COPILOT_COMPLETED;
    let records = [
        record(
            completed,
            start,
            json!({"credits": 0.25, "input_tokens": 7}),
        ),
        record(
            completed,
            start,
            json!({"ai_credits": 1.5, "credits": 9, "output_tokens": 3}),
        ),
        record(
            completed,
            start,
            json!({"ai_credits": 0, "input_tokens": 0}),
        ),
        record(
            completed,
            start,
            json!({"ai_credits": -1, "credits": 8, "output_tokens": -2}),
        ),
        record(completed, missing, json!({})),
        record(events::PR_MERGED, merged, json!({"credits": 20})),
    ];
    let (lifecycle, _) = materialize_issue_projection(
        "octo/demo",
        45,
        &compute_issue_trace_id("octo/demo", 45),
        IssueEvidence {
            runner_events: &records,
            ..Default::default()
        },
        merged,
    );
    assert!((lifecycle.total_ai_credits - 1.75).abs() < f64::EPSILON);
    assert_eq!(lifecycle.total_input_tokens, 7);
    assert_eq!(lifecycle.total_output_tokens, 3);
    let stages = crate::build_stage_breakdown(&records);
    let stage = &stages[0];
    assert_eq!(stage.invocations, 5);
    assert_eq!(stage.measured_ai_credits, 3);
    assert_eq!(stage.measured_input_tokens, 2);
    assert_eq!(stage.measured_output_tokens, 1);
    assert!((stage.total_ai_credits - lifecycle.total_ai_credits).abs() < f64::EPSILON);
    assert_eq!(stage.total_input_tokens, lifecycle.total_input_tokens);
    assert_eq!(stage.total_output_tokens, lifecycle.total_output_tokens);

    store.ingest_events(&records).await.unwrap();
    store.upsert_issue_lifecycle(&lifecycle).await.unwrap();
    let agents = crate::AgentAnalyticsService::new(store.clone());
    let all = TimeRangeQuery::default();
    let roster = agents.list_agents(&all, merged).await.unwrap();
    let activity = agents
        .get_agent_activity("agent", &all, &PaginationQuery::default(), merged)
        .await
        .unwrap();
    assert!((roster.agents[0].total_ai_credits - lifecycle.total_ai_credits).abs() < f64::EPSILON);
    assert!((activity.totals.total_ai_credits - lifecycle.total_ai_credits).abs() < f64::EPSILON);
    assert_eq!(
        activity.totals.total_input_tokens,
        lifecycle.total_input_tokens
    );
    assert_eq!(
        activity.totals.total_output_tokens,
        lifecycle.total_output_tokens
    );

    let kpis = crate::KpisQueryService::new(store);
    for (from, credits, tokens) in [
        (start, 1.75, 10.0),
        (missing, 0.0, 0.0),
        (merged, 1.75, 10.0),
    ] {
        let query = TimeRangeQuery {
            from: Some(from),
            ..Default::default()
        };
        let summary = kpis.get_kpis_summary(&query, merged).await.unwrap();
        assert!((summary.total_ai_credits - credits).abs() < f64::EPSILON);
        assert_eq!(summary.tokens_per_merge, Some(tokens));
    }
}

#[tokio::test]
async fn human_merge_close_out_transitions_awaiting_human_merge_and_deduplicates() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    // Seed runner events up to Stage 6 pr.handoff_human_merge
    let mut impl_fields = Map::new();
    impl_fields.insert(event_fields::DURATION_MS.to_string(), json!(600_000)); // 10m
    impl_fields.insert("ai_credits".to_string(), json!(2.5));
    impl_fields.insert("input_tokens".to_string(), json!(12_000));
    impl_fields.insert("output_tokens".to_string(), json!(3_000));

    let runner_events = vec![
        make_runner_event(
            events::WORK_CLAIMED,
            "agent-a[bot]",
            Some(Stage::Implementation),
            45,
            None,
            dt("2026-12-11T10:20:00Z"),
            Map::new(),
        ),
        make_runner_event(
            events::COPILOT_COMPLETED,
            "agent-a[bot]",
            Some(Stage::Implementation),
            45,
            Some(90),
            dt("2026-12-11T10:30:00Z"),
            impl_fields,
        ),
        make_runner_event(
            events::PR_OPENED,
            "agent-a[bot]",
            Some(Stage::Implementation),
            45,
            Some(90),
            dt("2026-12-11T10:31:00Z"),
            Map::new(),
        ),
        make_runner_event(
            events::PR_HANDOFF_HUMAN_MERGE,
            "agent-a[bot]",
            None,
            45,
            Some(90),
            dt("2026-12-11T10:40:00Z"),
            Map::new(),
        ),
    ];
    store.ingest_events(&runner_events).await.unwrap();

    // Phase 1: PR is still open (awaiting human merge)
    client.set_issue_snapshot(
        "octo/demo",
        GitHubIssueSnapshot {
            number: 45,
            state: "open".to_string(),
            state_reason: None,
            labels: vec!["require-human-merge".to_string()],
            created_at: dt("2026-12-11T10:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:40:00Z"),
        },
        "\"iss-v1\"",
    );
    client.set_pr_snapshot(
        "octo/demo",
        GitHubPrSnapshot {
            number: 90,
            state: "open".to_string(),
            created_at: dt("2026-12-11T10:31:00Z"),
            merged_at: None,
            merged_by: None,
            merge_commit_sha: None,
            closed_at: None,
            updated_at: dt("2026-12-11T10:40:00Z"),
        },
        "\"pr-v1\"",
    );
    client.set_timeline(
        "octo/demo",
        45,
        vec![StoredGitHubTimelineEvent {
            repo: "octo/demo".to_string(),
            entity_type: "issue".to_string(),
            entity_number: 45,
            github_event_id: "1001".to_string(),
            event_type: "unlabeled".to_string(),
            actor: Some("maintainer".to_string()),
            label_name: Some("needs-triage".to_string()),
            pr_number: None,
            merge_commit_sha: None,
            state_reason: None,
            occurred_at: dt("2026-12-11T10:10:00Z"),
        }],
        "\"tl-v1\"",
    );

    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    );

    let before_merge = reconciler
        .reconcile_issue("octo/demo", 45, None, dt("2026-12-11T10:50:00Z"))
        .await
        .unwrap()
        .expect("non-backlog issue reconciled");
    assert_eq!(
        before_merge.lifecycle.status,
        IssueLifecycleStatus::AwaitingHumanMerge
    );
    assert_eq!(before_merge.lifecycle.lead_time_ms, None);
    assert_eq!(before_merge.emitted_reconciled_events, Vec::<String>::new());

    // Phase 2: Human merges PR #90 and GitHub closes Issue #45 at 11:00:00Z
    client.set_issue_snapshot(
        "octo/demo",
        GitHubIssueSnapshot {
            number: 45,
            state: "closed".to_string(),
            state_reason: Some("completed".to_string()),
            labels: vec![],
            created_at: dt("2026-12-11T10:00:00Z"),
            closed_at: Some(dt("2026-12-11T11:00:00Z")),
            updated_at: dt("2026-12-11T11:00:00Z"),
        },
        "\"iss-v2\"",
    );
    client.set_pr_snapshot(
        "octo/demo",
        GitHubPrSnapshot {
            number: 90,
            state: "closed".to_string(),
            created_at: dt("2026-12-11T10:31:00Z"),
            merged_at: Some(dt("2026-12-11T11:00:00Z")),
            merged_by: Some("maintainer".to_string()),
            merge_commit_sha: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string()),
            closed_at: Some(dt("2026-12-11T11:00:00Z")),
            updated_at: dt("2026-12-11T11:00:00Z"),
        },
        "\"pr-v2\"",
    );

    let after_merge = reconciler
        .reconcile_issue("octo/demo", 45, None, dt("2026-12-11T11:01:00Z"))
        .await
        .unwrap()
        .expect("non-backlog issue reconciled");
    assert_eq!(after_merge.lifecycle.status, IssueLifecycleStatus::Merged);
    assert_eq!(
        after_merge.lifecycle.merged_by.as_deref(),
        Some("maintainer")
    );
    // Lead time: 10:00 -> 11:00 = 60m = 3_600_000 ms
    assert_eq!(after_merge.lifecycle.lead_time_ms, Some(3_600_000));
    // Cycle time: 10:20 -> 11:00 = 40m = 2_400_000 ms
    assert_eq!(after_merge.lifecycle.cycle_time_ms, Some(2_400_000));
    // Pre-claim triage: 10:00 -> 10:10 = 10m = 600_000 ms
    assert_eq!(after_merge.lifecycle.pre_claim_triage_wait_ms, 600_000);
    // Pre-claim backlog: 10:10 -> 10:20 = 10m = 600_000 ms
    assert_eq!(after_merge.lifecycle.pre_claim_backlog_wait_ms, 600_000);
    // Human wait: 10:40 handoff -> 11:00 merge = 20m = 1_200_000 ms
    assert_eq!(after_merge.lifecycle.human_wait_ms, 1_200_000);
    // Active execution: 10:20 -> 10:30 = 10m = 600_000 ms
    assert_eq!(after_merge.lifecycle.active_agent_execution_ms, 600_000);
    assert_eq!(after_merge.lifecycle.total_input_tokens, 12_000);
    assert_eq!(after_merge.lifecycle.total_output_tokens, 3_000);
    assert!((after_merge.lifecycle.total_ai_credits - 2.5).abs() < 1e-6);

    assert_eq!(
        after_merge.emitted_reconciled_events,
        vec![
            events::PR_MERGED_RECONCILED.to_string(),
            events::ISSUE_COMPLETED_RECONCILED.to_string()
        ]
    );
    let query = TopologyQuery::default();
    let merged = store.query_topology_projections(&query, 1).await.unwrap();

    // Phase 3: Re-reconciling with unchanged ETags (304 Not Modified) is idempotent
    let repeat = reconciler
        .reconcile_issue("octo/demo", 45, None, dt("2026-12-11T11:02:00Z"))
        .await
        .unwrap()
        .expect("non-backlog issue reconciled");
    assert_eq!(repeat.inserted_github_events, 0);
    assert_eq!(repeat.emitted_reconciled_events, Vec::<String>::new());
    assert_eq!(repeat.lifecycle.status, IssueLifecycleStatus::Merged);
    assert_eq!(repeat.lifecycle.lead_time_ms, Some(3_600_000));
    assert_eq!(repeat.lifecycle.human_wait_ms, 1_200_000);
    assert_eq!(
        store.query_topology_projections(&query, 1).await.unwrap(),
        merged
    );
}

#[tokio::test]
async fn label_pause_intervals_and_rework_attribution_are_materialized_accurately() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    let mut impl_fields = Map::new();
    impl_fields.insert(event_fields::DURATION_MS.to_string(), json!(300_000)); // 5m
    let mut review_fields = Map::new();
    review_fields.insert(event_fields::VERDICT.to_string(), json!("request_changes"));
    let mut feedback_fields = Map::new();
    feedback_fields.insert(event_fields::DURATION_MS.to_string(), json!(300_000)); // 5m

    let runner_events = vec![
        make_runner_event(
            events::WORK_CLAIMED,
            "agent-a[bot]",
            Some(Stage::Implementation),
            50,
            None,
            dt("2026-12-11T10:10:00Z"),
            Map::new(),
        ),
        make_runner_event(
            events::COPILOT_COMPLETED,
            "agent-a[bot]",
            Some(Stage::Implementation),
            50,
            Some(95),
            dt("2026-12-11T10:15:00Z"),
            impl_fields,
        ),
        make_runner_event(
            events::REVIEW_SUBMITTED,
            "agent-b[bot]",
            Some(Stage::Review),
            50,
            Some(95),
            dt("2026-12-11T10:20:00Z"),
            review_fields,
        ),
        make_runner_event(
            events::COPILOT_COMPLETED,
            "agent-a[bot]",
            Some(Stage::Feedback),
            50,
            Some(95),
            dt("2026-12-11T10:25:00Z"),
            feedback_fields,
        ),
        make_runner_event(
            events::PR_MERGED,
            "agent-a[bot]",
            None,
            50,
            Some(95),
            dt("2026-12-11T10:45:00Z"),
            Map::new(),
        ),
    ];
    store.ingest_events(&runner_events).await.unwrap();

    client.set_issue_snapshot(
        "octo/demo",
        GitHubIssueSnapshot {
            number: 50,
            state: "closed".to_string(),
            state_reason: Some("completed".to_string()),
            labels: vec![],
            created_at: dt("2026-12-11T10:00:00Z"),
            closed_at: Some(dt("2026-12-11T10:45:00Z")),
            updated_at: dt("2026-12-11T10:45:00Z"),
        },
        "\"iss-50\"",
    );
    client.set_pr_snapshot(
        "octo/demo",
        GitHubPrSnapshot {
            number: 95,
            state: "closed".to_string(),
            created_at: dt("2026-12-11T10:15:00Z"),
            merged_at: Some(dt("2026-12-11T10:45:00Z")),
            merged_by: Some("agent-a[bot]".to_string()),
            merge_commit_sha: Some("cccccccccccccccccccccccccccccccccccccccc".to_string()),
            closed_at: Some(dt("2026-12-11T10:45:00Z")),
            updated_at: dt("2026-12-11T10:45:00Z"),
        },
        "\"pr-95\"",
    );
    // Human pause via needs-human label: 10:30 -> 10:40 = 10m = 600_000 ms
    client.set_timeline(
        "octo/demo",
        50,
        vec![
            StoredGitHubTimelineEvent {
                repo: "octo/demo".to_string(),
                entity_type: "issue".to_string(),
                entity_number: 50,
                github_event_id: "3001".to_string(),
                event_type: "labeled".to_string(),
                actor: Some("agent-a[bot]".to_string()),
                label_name: Some("needs-human".to_string()),
                pr_number: None,
                merge_commit_sha: None,
                state_reason: None,
                occurred_at: dt("2026-12-11T10:30:00Z"),
            },
            StoredGitHubTimelineEvent {
                repo: "octo/demo".to_string(),
                entity_type: "issue".to_string(),
                entity_number: 50,
                github_event_id: "3002".to_string(),
                event_type: "unlabeled".to_string(),
                actor: Some("maintainer".to_string()),
                label_name: Some("needs-human".to_string()),
                pr_number: None,
                merge_commit_sha: None,
                state_reason: None,
                occurred_at: dt("2026-12-11T10:40:00Z"),
            },
        ],
        "\"tl-50\"",
    );

    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    );

    let outcome = reconciler
        .reconcile_issue("octo/demo", 50, None, dt("2026-12-11T10:46:00Z"))
        .await
        .unwrap()
        .expect("non-backlog issue reconciled");
    let lc = outcome.lifecycle;

    assert_eq!(lc.status, IssueLifecycleStatus::Merged);
    assert_eq!(lc.human_wait_ms, 600_000);
    assert_eq!(lc.rework_rounds, 1);
    assert_eq!(lc.rework_ms, 300_000);
    assert_eq!(lc.rework_active_agent_execution_ms, 300_000);
    assert_eq!(lc.rework_remote_ci_wait_ms, 0);
    assert_eq!(lc.rework_peer_review_queue_wait_ms, 0);
    assert_eq!(lc.review_rounds, 1);
    assert_eq!(lc.active_agent_execution_ms, 600_000);
    // No handoff happened, so no synthetic reconciled events should be emitted
    assert_eq!(outcome.emitted_reconciled_events, Vec::<String>::new());

    // Verify phase buckets sum exactly to lead_time_ms
    let sum = lc.pre_claim_triage_wait_ms
        + lc.pre_claim_backlog_wait_ms
        + lc.active_agent_execution_ms
        + lc.remote_ci_wait_ms
        + lc.peer_review_queue_wait_ms
        + lc.human_wait_ms
        + lc.unattributed_gap_ms;
    assert_eq!(Some(sum), lc.lead_time_ms);

    let query = TopologyQuery::default();
    let initial = store.query_topology_projections(&query, 1).await.unwrap();
    let unit = &initial.units[0];
    unit.validate_lifecycle(&lc).unwrap();
    assert!(unit.has_runner_telemetry && lc.has_runner_telemetry);
    assert!(
        unit.stage_executions
            .iter()
            .any(|v| v.node_id == "feedback")
    );
    assert!(unit.transitions.iter().any(|t| t.to_node == "merge"));
    assert_eq!(unit.loop_cycles.len(), 1);
    assert_eq!(unit.loop_cycles[0].loop_id, "review_feedback");
    assert_eq!(lc.backward_loop_cycles, 1);
    assert_eq!(lc.backward_loop_ms, 1_500_000);
    assert_eq!(lc.first_pass_ms, 600_000);

    // Late runner events must replace the projection even on a GitHub 304.
    let gate = |at, passed| {
        make_runner_event(
            events::COMMAND_COMPLETED,
            "agent-a[bot]",
            Some(Stage::Implementation),
            50,
            None,
            dt(at),
            Map::from_iter([
                ("source".into(), json!("runner_gate")),
                ("passed".into(), json!(passed)),
                ("duration_ms".into(), json!(60_000)),
            ]),
        )
    };
    store
        .ingest_events(&[
            gate("2026-12-11T10:16:00Z", false),
            gate("2026-12-11T10:17:00Z", true),
        ])
        .await
        .unwrap();
    for _ in 0..2 {
        let updated = reconciler
            .reconcile_issue("octo/demo", 50, None, dt("2026-12-11T10:47:00Z"))
            .await
            .unwrap()
            .unwrap()
            .lifecycle;
        let page = store.query_topology_projections(&query, 2).await.unwrap();
        assert_eq!(page.units.len(), 1);
        let unit = &page.units[0];
        assert_eq!(unit.loop_cycles.len(), 2);
        assert!(
            unit.loop_cycles
                .iter()
                .any(|c| c.loop_id == "local_check_retry")
        );
        assert_eq!(updated.loop_breakdown.len(), 2);
        assert_eq!(updated.intra_phase_loop_cycles, 1);
        assert_eq!(updated.intra_phase_loop_ms, 120_000);
        assert_eq!(updated.first_pass_ms, 480_000);
        assert_eq!(updated.backward_loop_ms, lc.backward_loop_ms);
        assert_eq!(updated.cycle_time_ms, lc.cycle_time_ms);
        assert_eq!(updated.lead_time_ms, lc.lead_time_ms);
        assert_eq!(
            store.get_issue_lifecycle("octo/demo", 50).await.unwrap(),
            Some(updated)
        );
    }
}

#[tokio::test]
async fn empty_issue_replaces_stale_topology_and_reuses_the_stored_trace() {
    let r = spy_reconciler();
    let repo = "octo/demo";
    let now = dt("2026-12-11T10:00:00Z");
    let store = &r.store.inner;
    let end = now + ChronoDuration::minutes(1);
    let mut transition = make_runner_event(
        events::STAGE_TRANSITION,
        "author",
        Some(Stage::Implementation),
        52,
        None,
        now,
        Map::from_iter([("to".into(), json!("implementation"))]),
    );
    transition.issue_trace_id = Some("stored-trace".into());
    transition.workflow = WorkflowId::new("custom").unwrap();
    let (previous, stale) = materialize_issue_projection(
        repo,
        52,
        "stored-trace",
        IssueEvidence {
            runner_events: std::slice::from_ref(&transition),
            issue_snapshot: Some(&open_snapshot(52)),
            ..Default::default()
        },
        end,
    );
    assert!(stale.has_rows());
    store
        .replace_unit_topology_projection(&stale, Some(&previous))
        .await
        .unwrap();
    r.client.set_issue_snapshot(repo, open_snapshot(52), "open");
    let query = TopologyQuery {
        workflow: transition.workflow.clone(),
        ..Default::default()
    };
    let untracked = r
        .reconcile_issue(repo, 52, None, now)
        .await
        .unwrap()
        .unwrap()
        .lifecycle;
    assert!(!untracked.has_runner_telemetry);
    assert_eq!(untracked.issue_trace_id, "stored-trace");
    assert_eq!(untracked.workflow, transition.workflow);
    let page = store.query_topology_projections(&query, 1).await.unwrap();
    assert_eq!(page.units, Vec::new());
    assert_eq!(page.untracked_units_excluded, 1);

    store.ingest_events(&[transition]).await.unwrap();
    let tracked = r
        .reconcile_issue(repo, 52, None, end)
        .await
        .unwrap()
        .unwrap()
        .lifecycle;
    assert!(tracked.has_runner_telemetry);
    let page = store.query_topology_projections(&query, 1).await.unwrap();
    assert_eq!(page.untracked_units_excluded, 0);
    assert_eq!(page.units, [stale]);
}

#[tokio::test]
async fn sweep_uses_etag_caching_updates_sync_status_and_background_loop_shuts_down() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    let snap = GitHubIssueSnapshot {
        number: 60,
        state: "open".to_string(),
        state_reason: None,
        labels: vec!["needs-triage".to_string()],
        created_at: dt("2026-12-11T09:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T09:30:00Z"),
    };
    client.set_recent_issues("octo/demo", vec![snap.clone()], "\"sweep-1\"");
    client.set_timeline("octo/demo", 60, vec![], "\"tl-60\"");

    let reconciler = Arc::new(GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig {
            repos: vec!["octo/demo".to_string()],
            active_poll_interval: Duration::from_millis(20),
            sweep_interval: Duration::from_millis(20),
            ..ReconcilerConfig::default()
        },
    ));

    let first = reconciler
        .reconcile_sweep(
            "octo/demo",
            dt("2026-12-11T08:00:00Z"),
            dt("2026-12-11T10:00:00Z"),
        )
        .await
        .unwrap();
    assert!(!first.not_modified);
    assert_eq!(first.issues_reconciled, 1);

    let second = reconciler
        .reconcile_sweep(
            "octo/demo",
            dt("2026-12-11T09:59:30Z"),
            dt("2026-12-11T10:05:00Z"),
        )
        .await
        .unwrap();
    assert!(second.not_modified);
    assert_eq!(second.issues_reconciled, 0);

    let statuses = reconciler.repo_sync_statuses();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].repo, "octo/demo");
    assert_eq!(statuses[0].last_synced_at, Some(dt("2026-12-11T10:05:00Z")));

    // Verify background loop runs and exits cleanly on shutdown signal
    let (tx, rx) = watch::channel(false);
    let handle = tokio::spawn(Arc::clone(&reconciler).run_until_shutdown(rx));
    tokio::time::sleep(Duration::from_millis(35)).await;
    tx.send(true).unwrap();
    handle.await.unwrap();
}

fn spy_reconciler() -> GitHubTimelineReconciler<LifecycleStoreSpy, MockGitHubTimelineClient> {
    GitHubTimelineReconciler::new(
        Arc::new(LifecycleStoreSpy::default()),
        Arc::new(MockGitHubTimelineClient::default()),
        ReconcilerConfig::default(),
    )
}

fn open_snapshot(number: u64) -> GitHubIssueSnapshot {
    GitHubIssueSnapshot {
        number,
        state: "open".into(),
        state_reason: None,
        labels: vec![],
        created_at: dt("2026-12-01T00:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    }
}

#[tokio::test]
async fn provisional_repair_bypasses_validators_until_a_complete_write() {
    let repo = "octo/demo";
    let now = dt("2026-12-11T10:00:00Z");
    let reconciler = spy_reconciler();
    let (store, client) = (&reconciler.store, &reconciler.client);
    client.set_issue_snapshot(repo, open_snapshot(1), "snapshot");
    client.set_timeline(repo, 1, vec![], "unchanged");
    let poll = || reconciler.reconcile_issue(repo, 1, None, now);
    poll().await.unwrap();
    let interim = StoredGitHubTimelineEvent {
        repo: repo.into(),
        entity_type: "issue".into(),
        entity_number: 1,
        github_event_id: "provisional:7:00000000-0000-0000-0000-000000000001:0".into(),
        event_type: "labeled".into(),
        label_name: Some("needs-human".into()),
        actor: None,
        pr_number: None,
        merge_commit_sha: None,
        state_reason: None,
        occurred_at: now - ChronoDuration::minutes(1),
    };
    store
        .upsert_github_timeline_events(std::slice::from_ref(&interim))
        .await
        .unwrap();
    client.state.lock().unwrap().timeline_not_modified = true;
    let waiting = poll().await.unwrap().unwrap().lifecycle;
    assert!(!waiting.has_runner_telemetry);
    assert_eq!(waiting.pre_claim_human_wait_ms, 60_000);
    client.state.lock().unwrap().timeline_not_modified = false;
    client.set_timeline_error(
        repo,
        1,
        GitHubTimelineClientError::Request("page failed".into()),
    );
    assert!(poll().await.is_err());
    client.state.lock().unwrap().timeline_errors.clear();
    let ambiguous = StoredGitHubTimelineEvent {
        github_event_id: "synthetic:labeled:123:needs-human".into(),
        ..interim.clone()
    };
    client.set_timeline(repo, 1, vec![ambiguous], "unchanged");
    poll().await.unwrap();
    assert!(
        store
            .get_issue_github_timeline(repo, 1)
            .await
            .unwrap()
            .contains(&interim)
    );
    client.set_timeline(repo, 1, vec![], "unchanged");
    client.state.lock().unwrap().covered_before = Some(now);
    store.inner.fail_next_github_timeline_upsert("interrupted");
    assert!(poll().await.is_err());
    assert_eq!(
        store.pending_timeline_repairs(repo).await.unwrap(),
        [GitHubTimelineTarget::Issue(1)].into()
    );
    let outcome = poll().await.unwrap().unwrap();
    assert_eq!(outcome.lifecycle.human_wait_ms, 0);
    assert_eq!(outcome.lifecycle.pre_claim_human_wait_ms, 0);
    assert!(
        store
            .pending_timeline_repairs(repo)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .get_issue_github_timeline(repo, 1)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn provisional_pr_blocker_removal_rebuilds_the_linked_terminal_issue() {
    let repo = "octo/demo";
    let now = dt("2026-12-11T11:05:00Z");
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());
    let reconciler =
        GitHubTimelineReconciler::new(store.clone(), client.clone(), ReconcilerConfig::default());
    let pr = merged_pr_snapshot();
    client.set_issue_snapshot(
        repo,
        GitHubIssueSnapshot {
            state: "closed".into(),
            closed_at: pr.merged_at,
            ..open_snapshot(61)
        },
        "closed",
    );
    client.set_pr_snapshot(repo, pr.clone(), "merged");
    client.set_timeline(repo, pr.number, vec![], "pr");
    store
        .ingest_events(&[make_runner_event(
            events::ESCALATION_TRIGGERED,
            "agent",
            None,
            61,
            Some(pr.number),
            pr.created_at,
            Map::new(),
        )])
        .await
        .unwrap();
    store
        .upsert_github_timeline_events(&[StoredGitHubTimelineEvent {
            repo: repo.into(),
            entity_type: "pr".into(),
            entity_number: pr.number,
            github_event_id: "provisional:7:00000000-0000-0000-0000-000000000002:0".into(),
            event_type: "labeled".into(),
            label_name: Some("needs-human".into()),
            actor: None,
            pr_number: Some(pr.number),
            merge_commit_sha: None,
            state_reason: None,
            occurred_at: pr.created_at + ChronoDuration::minutes(15),
        }])
        .await
        .unwrap();
    let poll = || reconciler.reconcile_active_issues(repo, now);
    let lifecycle = || store.get_issue_lifecycle(repo, 61);
    poll().await.unwrap();
    assert!(lifecycle().await.unwrap().unwrap().human_wait_ms > 0);
    client.state.lock().unwrap().covered_before = Some(now);
    assert_eq!(poll().await.unwrap().issues_reconciled, 1);
    assert_eq!(lifecycle().await.unwrap().unwrap().human_wait_ms, 0);
}

#[tokio::test]
async fn reconciled_snapshots_do_not_resolve_a_recurrence_after_the_native_event() {
    use fabrica_core::escalations::EscalationStatus::{Resolved, Unknown};
    use fabrica_core::telemetry::DiagnosticTarget::Issue;

    let repo = "octo/demo";
    let at = dt("2026-12-11T10:00:00Z");
    for pr in [None, Some(22)] {
        let reconciler = spy_reconciler();
        let (store, client) = (&reconciler.store, &reconciler.client);
        let mut first = make_runner_event(
            events::ESCALATION_TRIGGERED,
            "agent",
            None,
            1,
            pr,
            at - chrono::Duration::minutes(1),
            Map::new(),
        );
        first.event_id = "first".into();
        let mut next = first.clone();
        next.ts = at;
        next.event_id = "recurrence".into();
        store.ingest_events(&[next, first]).await.unwrap();
        let mut issue = open_snapshot(1);
        let action = if let Some(number) = pr {
            client.set_pr_snapshot(
                repo,
                GitHubPrSnapshot {
                    number,
                    state: "closed".into(),
                    created_at: issue.created_at,
                    merged_at: Some(at),
                    merged_by: None,
                    merge_commit_sha: None,
                    closed_at: Some(at),
                    updated_at: at,
                },
                "pr",
            );
            "merged"
        } else {
            issue.state = "closed".into();
            issue.closed_at = Some(at);
            "closed"
        };
        client.set_issue_snapshot(repo, issue, "issue");
        let number = pr.unwrap_or(1);
        client.set_timeline(
            repo,
            number,
            vec![StoredGitHubTimelineEvent {
                repo: repo.into(),
                entity_type: if pr.is_some() { "pr" } else { "issue" }.into(),
                entity_number: number,
                github_event_id: "native".into(),
                event_type: action.into(),
                actor: None,
                label_name: None,
                pr_number: pr,
                merge_commit_sha: None,
                state_reason: None,
                occurred_at: at,
            }],
            "timeline",
        );
        if let Some(pr) = pr {
            reconciler
                .reconcile_escalation_pr(repo, pr, None)
                .await
                .unwrap();
        }
        for _ in 0..2 {
            reconciler
                .reconcile_issue(repo, 1, None, at)
                .await
                .unwrap()
                .unwrap();
            let facts = store.get_issue_github_timeline(repo, 1).await.unwrap();
            assert_eq!(facts.iter().filter(|e| e.event_type == action).count(), 2);
            let snapshot = crate::query_escalations(store.as_ref(), repo, None)
                .await
                .unwrap();
            let history = &snapshot.items[&Issue(1)];
            assert_eq!(history.previous[0].status, Resolved { at });
            assert_eq!(history.latest.status, Unknown);
        }
    }
}

#[tokio::test]
async fn direct_and_sweep_reads_are_keyed_and_preserve_stored_evidence() {
    let repo = "octo/demo";
    let reconciler = spy_reconciler();
    let (store, client) = (&reconciler.store, &reconciler.client);
    let now = dt("2026-12-11T11:00:00Z");
    client.set_issue_snapshot(repo, open_snapshot(1), "issue");
    client.set_timeline(repo, 1, vec![], "timeline");
    let mut stored = reconciler
        .reconcile_issue(repo, 1, None, now)
        .await
        .unwrap()
        .unwrap()
        .lifecycle;
    stored.owner_agent = Some("previous-agent".into());
    store.upsert_issue_lifecycle(&stored).await.unwrap();

    // Both conditional requests return Not Modified; only the stored row has the owner.
    let outcome = reconciler
        .reconcile_issue(repo, 1, None, now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.lifecycle.owner_agent, stored.owner_agent);
    assert_eq!(*store.singles.lock().unwrap(), vec![(repo.into(), 1); 2]);
    assert!(store.batches.lock().unwrap().is_empty());

    let mut backlog = open_snapshot(3);
    backlog.labels.push(DEFAULT_BACKLOG_LABEL.into());
    client.set_recent_issues(
        repo,
        vec![open_snapshot(1), open_snapshot(2), backlog],
        "recent",
    );
    let since = dt("2026-12-11T09:00:00Z");
    let pass = reconciler.reconcile_sweep(repo, since, now).await.unwrap();
    assert_eq!(pass.issues_reconciled, 2);
    assert_eq!(
        store
            .inner
            .get_issue_lifecycle(repo, 1)
            .await
            .unwrap()
            .unwrap()
            .owner_agent,
        stored.owner_agent
    );
    assert!(
        reconciler
            .reconcile_sweep(repo, since, now)
            .await
            .unwrap()
            .not_modified
    );
    client.set_recent_issues(repo, vec![], "empty");
    assert_eq!(
        reconciler
            .reconcile_sweep(repo, since, now)
            .await
            .unwrap()
            .issues_reconciled,
        0
    );
    assert_eq!(store.singles.lock().unwrap().len(), 2);
    assert_eq!(
        *store.batches.lock().unwrap(),
        [vec![(repo.into(), 1), (repo.into(), 2)]]
    );
    assert_eq!(client.state.lock().unwrap().calls, 9);
}

#[tokio::test]
async fn discovery_and_active_poll_reach_lifecycles_after_twenty_thousand_rows() {
    let repo = "octo/demo";
    let now = dt("2026-12-11T11:00:00Z");
    let reconciler = spy_reconciler();
    let (store, client) = (&reconciler.store, &reconciler.client);
    let event = make_runner_event(
        events::WORK_CLAIMED,
        "agent",
        Some(Stage::Implementation),
        2,
        None,
        now,
        Map::new(),
    );
    let participant = fabrica_core::telemetry_api::derive_issue_participant(&event).unwrap();
    store
        .upsert_issue_participants(&[participant])
        .await
        .unwrap();
    client.set_issue_snapshot(repo, open_snapshot(1), "open");
    client.set_issue_snapshot(repo, open_snapshot(3), "merged");

    let seed_pages = || {
        let mut pages = store.pages.lock().unwrap();
        let mut terminal = pre_seeded_backlog_lifecycle(repo, 4);
        terminal.closed_at = terminal.merged_at;
        let mut cursor = None;
        for page in 0..200 {
            let issues = (0..100)
                .map(|offset| {
                    let issue_number = 20_003 - page * 100 - offset;
                    IssueLifecycleSummary {
                        issue_number,
                        issue_trace_id: compute_issue_trace_id(repo, issue_number),
                        ..terminal.clone()
                    }
                })
                .collect();
            let next_cursor = Some(format!("page-{}", page + 1));
            pages.insert(
                cursor,
                Ok(IssuesListResponse {
                    issues,
                    next_cursor: next_cursor.clone(),
                }),
            );
            cursor = next_cursor;
        }
        let mut open = pre_seeded_backlog_lifecycle(repo, 1);
        open.status = IssueLifecycleStatus::Open;
        open.merged_at = None;
        let mut closed = pre_seeded_backlog_lifecycle(repo, 2);
        closed.status = IssueLifecycleStatus::Closed;
        closed.closed_at = Some(now);
        pages.insert(
            cursor,
            Ok(IssuesListResponse {
                issues: vec![
                    open,
                    closed,
                    pre_seeded_backlog_lifecycle(repo, 3),
                    pre_seeded_backlog_lifecycle("octo/other", 5),
                ],
                next_cursor: None,
            }),
        );
    };
    seed_pages();
    assert_eq!(
        reconciler.discover_target_repos().await.unwrap(),
        ["octo/demo", "octo/other"]
    );
    seed_pages();
    let pass = reconciler.reconcile_active_issues(repo, now).await.unwrap();
    assert_eq!(pass.issues_reconciled, 2);
    assert_eq!(client.issue_snapshot_calls(repo, 1), 1);
    assert_eq!(client.issue_snapshot_calls(repo, 2), 0);
    assert_eq!(client.issue_snapshot_calls(repo, 3), 1);
    assert_eq!(client.state.lock().unwrap().calls, 4);
    assert!(store.pages.lock().unwrap().is_empty());
}

#[tokio::test]
async fn incomplete_lifecycle_pages_abort_before_polling_or_recording_sync() {
    let reconciler = spy_reconciler();
    let (store, client) = (&reconciler.store, &reconciler.client);
    let page = |cursor: &str| {
        Ok(IssuesListResponse {
            issues: vec![pre_seeded_backlog_lifecycle("octo/demo", 1)],
            next_cursor: Some(cursor.into()),
        })
    };
    for last in [
        page("b"),
        page("a"),
        page(""),
        Err(TelemetryStoreError::Connection("offline".into())),
    ] {
        let pages = [
            (None, page("a")),
            (Some("a".into()), page("b")),
            (Some("b".into()), last.clone()),
        ];
        store.pages.lock().unwrap().extend(pages.clone());
        let error = reconciler.discover_target_repos().await.unwrap_err();
        if let Err(expected) = last {
            assert_eq!(error, expected);
        } else {
            assert!(matches!(error, TelemetryStoreError::Query(_)));
        }
        store.pages.lock().unwrap().extend(pages);
        let result = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T11:00:00Z"))
            .await;
        assert_eq!(result, Err(ReconcilerError::Store(error)));
        assert!(store.pages.lock().unwrap().is_empty());
    }
    assert_eq!(
        reconciler.repo_sync_statuses(),
        Vec::<RepoSyncStatus>::new()
    );
    assert_eq!(client.state.lock().unwrap().calls, 0);
}

#[tokio::test]
async fn empty_lifecycle_list_needs_no_follow_up_requests() {
    let reconciler = spy_reconciler();
    let empty = || {
        reconciler
            .store
            .pages
            .lock()
            .unwrap()
            .insert(None, Ok(IssuesListResponse::default()));
    };
    empty();
    assert_eq!(
        reconciler.discover_target_repos().await.unwrap(),
        Vec::<String>::new()
    );
    empty();
    let pass = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T11:00:00Z"))
        .await
        .unwrap();
    assert_eq!(pass.issues_reconciled, 0);
    assert_eq!(reconciler.client.state.lock().unwrap().calls, 0);
}

#[tokio::test]
async fn partial_initial_sweep_retries_the_original_lookback() {
    check_partial_sweep_retry(None, dt("2026-12-11T09:31:00Z")).await;
}

#[tokio::test]
async fn partial_incremental_sweep_retries_from_the_last_success() {
    check_partial_sweep_retry(Some(dt("2026-12-11T10:25:00Z")), dt("2026-12-11T10:25:00Z")).await;
}

async fn check_partial_sweep_retry(previous: Option<DateTime<Utc>>, updated_at: DateTime<Utc>) {
    let repo = "octo/demo";
    let other = "octo/other";
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());
    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos([repo, other]),
    );
    let sweep = async |repo: &str, now| {
        let since = reconciler.initial_sweep_since(now);
        reconciler.reconcile_sweep(repo, since, now).await.unwrap()
    };
    if let Some(now) = previous {
        client.set_recent_issues(repo, vec![], "\"before\"");
        sweep(repo, now).await;
    }

    let issues = [30, 31].map(|number| GitHubIssueSnapshot {
        number,
        state: "open".into(),
        state_reason: None,
        labels: vec![],
        created_at: dt("2026-12-11T09:00:00Z"),
        closed_at: None,
        updated_at,
    });
    client.set_recent_issues(repo, issues.into(), "\"changed\"");
    store.fail_next_lifecycle_upsert("transient write failure");
    let now = dt("2026-12-11T10:30:00Z");
    let partial = sweep(repo, now).await;
    assert_eq!(partial.failed_issues, 1);
    assert_eq!(reconciler.repo_sync_statuses()[0].last_synced_at, previous);
    assert_eq!(partial.issues_reconciled, 1);
    assert!(store.get_issue_lifecycle(repo, 30).await.unwrap().is_none());
    assert!(store.get_issue_lifecycle(repo, 31).await.unwrap().is_some());
    sweep(other, now).await;

    let retry_at = dt("2026-12-11T10:35:00Z");
    sweep(other, retry_at).await;
    let retry = sweep(repo, retry_at).await;
    assert_eq!(retry.failed_issues, 0);
    assert_eq!(retry.issues_reconciled, 2);
    assert_eq!(retry.inserted_github_events, 0);
    for number in [30, 31] {
        assert!(
            store
                .get_issue_lifecycle(repo, number)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            store
                .get_issue_github_timeline(repo, number)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    assert!(sweep(repo, dt("2026-12-11T10:40:00Z")).await.not_modified);
    assert!(sweep(repo, dt("2026-12-11T10:45:00Z")).await.not_modified);
    let state = client.state.lock().unwrap();
    let requests = &state.sweep_requests[repo];
    let start = usize::from(previous.is_some());
    let since = if previous.is_some() {
        dt("2026-12-11T10:24:30Z")
    } else {
        dt("2026-12-11T09:30:00Z")
    };
    assert_eq!(
        &requests[start..],
        &[
            since,
            since,
            dt("2026-12-11T10:34:30Z"),
            dt("2026-12-11T10:39:30Z")
        ]
    );
    assert_eq!(state.sweep_requests[other][1], dt("2026-12-11T10:29:30Z"));
}

#[tokio::test]
async fn active_poll_discovers_participants_and_skips_terminal_issues() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    let ev = make_runner_event(
        events::WORK_CLAIMED,
        "agent-a[bot]",
        Some(Stage::Implementation),
        61,
        None,
        dt("2026-12-11T10:05:00Z"),
        Map::new(),
    );
    let participant = fabrica_core::telemetry_api::derive_issue_participant(&ev).unwrap();
    store.ingest_events(&[ev]).await.unwrap();
    store
        .upsert_issue_participants(&[participant])
        .await
        .unwrap();

    client.set_issue_snapshot(
        "octo/demo",
        GitHubIssueSnapshot {
            number: 61,
            state: "closed".to_string(),
            state_reason: Some("completed".to_string()),
            labels: vec![],
            created_at: dt("2026-12-11T10:00:00Z"),
            closed_at: Some(dt("2026-12-11T10:20:00Z")),
            updated_at: dt("2026-12-11T10:20:00Z"),
        },
        "\"iss-61\"",
    );
    client.set_timeline("octo/demo", 61, vec![], "\"tl-61\"");

    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    );

    let first = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:21:00Z"))
        .await
        .unwrap();
    assert_eq!(first.issues_reconciled, 1);

    // Once closed, subsequent active polls skip the terminal issue
    let second = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:22:00Z"))
        .await
        .unwrap();
    assert_eq!(second.issues_reconciled, 0);
}

#[tokio::test]
async fn delayed_pr_blockers_refresh_only_current_terminal_links() {
    use crate::issues::IssuesQueryService;
    use crate::stream::StreamNotification;
    use fabrica_core::telemetry_api::PhaseBucket;

    let repo = "octo/demo";
    let now = dt("2026-12-11T11:05:00Z");
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());
    let hub = TelemetryEventHub::new();
    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::default(),
    )
    .with_event_hub(hub.clone());
    let poll = || reconciler.reconcile_active_issues(repo, now);
    let issues = IssuesQueryService::new(Arc::clone(&store));
    let timeline = || issues.get_issue_timeline(repo, 61, now);
    let pr = merged_pr_snapshot();
    for issue in [61, 62] {
        client.set_issue_snapshot(
            repo,
            GitHubIssueSnapshot {
                state: "closed".into(),
                closed_at: pr.merged_at,
                ..open_snapshot(issue)
            },
            "closed",
        );
        store
            .ingest_events(&[make_runner_event(
                events::ESCALATION_TRIGGERED,
                "agent",
                None,
                issue,
                Some(pr.number),
                pr.created_at,
                Map::new(),
            )])
            .await
            .unwrap();
    }
    // The second issue moved to another PR after the original escalation.
    store
        .ingest_events(&[make_runner_event(
            events::PR_OPENED,
            "agent",
            None,
            62,
            Some(224),
            pr.created_at + ChronoDuration::minutes(1),
            Map::new(),
        )])
        .await
        .unwrap();
    client.set_pr_snapshot(repo, pr.clone(), "merged");
    client.set_pr_snapshot(
        repo,
        GitHubPrSnapshot {
            number: 224,
            ..pr.clone()
        },
        "other",
    );
    client.set_timeline_error(
        repo,
        pr.number,
        GitHubTimelineClientError::Request("temporary".into()),
    );
    let first = poll().await.unwrap();
    assert_eq!((first.failed_issues, first.issues_reconciled), (1, 2));
    let initial = timeline().await.unwrap().unwrap().summary;
    assert_eq!(initial.status, IssueLifecycleStatus::Merged);
    assert!(initial.closed_at.is_some());
    assert_eq!(initial.human_wait_ms, 0);
    let other = store.get_issue_lifecycle(repo, 62).await.unwrap().unwrap();
    assert_eq!(other.pr_number, Some(224));

    let mut rx = hub.subscribe();
    client.state.lock().unwrap().timeline_errors.clear();
    let label = |id: &str, action: &str, minute| StoredGitHubTimelineEvent {
        repo: repo.into(),
        entity_type: "pr".into(),
        entity_number: pr.number,
        github_event_id: id.into(),
        event_type: action.into(),
        actor: None,
        label_name: Some("needs-human".into()),
        pr_number: Some(pr.number),
        merge_commit_sha: None,
        state_reason: None,
        occurred_at: pr.created_at + ChronoDuration::minutes(minute),
    };
    // At the same instant "10" precedes "2" lexically, leaving the blocker cleared.
    let mut rows = vec![
        label("2", "unlabeled", 15),
        label("10", "labeled", 15),
        label("1", "labeled", 10),
    ];
    client.set_timeline(repo, pr.number, rows.clone(), "recovered");
    let recovered = poll().await.unwrap();
    assert_eq!(
        (recovered.failed_issues, recovered.issues_reconciled),
        (0, 1)
    );
    let corrected = timeline().await.unwrap().unwrap();
    let wait: u64 = corrected
        .phase_spans
        .iter()
        .filter(|span| span.bucket == PhaseBucket::HumanWait)
        .map(|span| span.duration_ms)
        .sum();
    assert_eq!(wait, 300_000);
    assert_eq!(corrected.summary.human_wait_ms, wait);
    assert!(
        matches!(rx.try_recv().unwrap(), StreamNotification::LifecycleUpdated { lifecycle, .. } if lifecycle == corrected.summary)
    );
    assert_eq!(
        store.get_issue_lifecycle(repo, 62).await.unwrap().unwrap(),
        other
    );

    assert_eq!(poll().await.unwrap().issues_reconciled, 0, "304");
    rows.reverse();
    client.set_timeline(repo, pr.number, rows.clone(), "replay");
    assert_eq!(
        poll().await.unwrap().issues_reconciled,
        0,
        "identical facts"
    );
    let mut unrelated = label("3", "labeled", 70);
    unrelated.label_name = Some("documentation".into());
    rows.push(unrelated);
    client.set_timeline(repo, pr.number, rows.clone(), "unrelated");
    assert_eq!(poll().await.unwrap().issues_reconciled, 0);

    // A corrected timestamp updates an existing key without inserting a row.
    rows[0].occurred_at += ChronoDuration::minutes(2);
    client.set_timeline(repo, pr.number, rows, "correction");
    store.fail_next_lifecycle_upsert("transient write failure");
    assert_eq!(poll().await.unwrap().failed_issues, 1);
    assert!(rx.is_empty());
    assert_eq!(poll().await.unwrap().issues_reconciled, 1);
    assert_eq!(
        timeline().await.unwrap().unwrap().summary.human_wait_ms,
        180_000
    );
    assert_eq!(poll().await.unwrap().issues_reconciled, 0);
    assert_eq!(client.issue_snapshot_calls(repo, 61), 1);
    assert_eq!(client.issue_snapshot_calls(repo, 62), 1);
}

#[tokio::test]
async fn linkage_retry_survives_merge_and_failed_lifecycle_write() {
    let repo = "octo/demo";
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());
    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos([repo]),
    );
    let now = dt("2026-12-11T10:30:00Z");
    client.set_issue_snapshot(repo, open_snapshot(1), "open");
    client.set_timeline(repo, 1, vec![], "unchanged");
    client.state.lock().unwrap().incomplete_linkage = true;
    reconciler
        .reconcile_issue(repo, 1, None, now)
        .await
        .unwrap();

    // Another writer closes the lifecycle before the next active pass.
    let mut merged = pre_seeded_backlog_lifecycle(repo, 1);
    merged.closed_at = merged.merged_at;
    store.upsert_issue_lifecycle(&merged).await.unwrap();
    client.set_issue_snapshot(
        repo,
        GitHubIssueSnapshot {
            state: "closed".into(),
            closed_at: merged.closed_at,
            ..open_snapshot(1)
        },
        "closed",
    );
    client.state.lock().unwrap().incomplete_linkage = false;
    store.fail_next_lifecycle_upsert("transient write failure");
    let poll = || reconciler.reconcile_active_issues(repo, now);
    assert_eq!(poll().await.unwrap().failed_issues, 1);
    assert_eq!(poll().await.unwrap().issues_reconciled, 1);
    assert_eq!(poll().await.unwrap().issues_reconciled, 0);
}

#[tokio::test]
async fn terminal_linkage_retries_are_bounded_per_pass_and_per_issue() {
    let repo = "octo/demo";
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());
    let reconciler = GitHubTimelineReconciler::new(
        store,
        Arc::clone(&client),
        ReconcilerConfig::for_repos([repo]),
    );
    let now = dt("2026-12-11T10:30:00Z");
    client.state.lock().unwrap().incomplete_linkage = true;
    let count = MAX_LINKAGE_RETRIES_PER_PASS + 1;
    for number in 1..=count as u64 {
        let snapshot = GitHubIssueSnapshot {
            state: "closed".into(),
            closed_at: Some(now),
            ..open_snapshot(number)
        };
        client.set_issue_snapshot(repo, snapshot, "issue");
        client.set_timeline(repo, number, vec![], "timeline");
        reconciler
            .reconcile_issue(repo, number, None, now)
            .await
            .unwrap();
    }

    let mut total = 0;
    for _ in 0..=count * usize::from(MAX_LINKAGE_RETRIES_PER_ISSUE) {
        let pass = reconciler.reconcile_active_issues(repo, now).await.unwrap();
        assert_eq!(pass.failed_issues, 0);
        assert!(pass.issues_reconciled <= MAX_LINKAGE_RETRIES_PER_PASS);
        if pass.issues_reconciled == 0 {
            break;
        }
        total += pass.issues_reconciled;
    }
    assert_eq!(total, count * usize::from(MAX_LINKAGE_RETRIES_PER_ISSUE));
    for number in 1..=count as u64 {
        assert_eq!(
            client.issue_snapshot_calls(repo, number),
            1 + usize::from(MAX_LINKAGE_RETRIES_PER_ISSUE)
        );
    }
}

#[tokio::test]
async fn active_and_sweep_isolate_per_issue_errors_and_abort_on_rate_limit_or_auth() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    // Seed two participant issues: #10 will fail with 404, #20 must still reconcile
    for issue_num in [10u64, 20u64] {
        let ev = make_runner_event(
            events::WORK_CLAIMED,
            "agent-a[bot]",
            Some(Stage::Implementation),
            issue_num,
            None,
            dt("2026-12-11T10:05:00Z"),
            Map::new(),
        );
        let participant = fabrica_core::telemetry_api::derive_issue_participant(&ev).unwrap();
        store.ingest_events(&[ev]).await.unwrap();
        store
            .upsert_issue_participants(&[participant])
            .await
            .unwrap();
    }

    client.set_issue_error(
        "octo/demo",
        10,
        GitHubTimelineClientError::Request("HTTP 404 Not Found".to_string()),
    );
    client.set_issue_snapshot(
        "octo/demo",
        GitHubIssueSnapshot {
            number: 20,
            state: "closed".to_string(),
            state_reason: Some("completed".to_string()),
            labels: vec![],
            created_at: dt("2026-12-11T10:00:00Z"),
            closed_at: Some(dt("2026-12-11T10:20:00Z")),
            updated_at: dt("2026-12-11T10:20:00Z"),
        },
        "\"iss-20\"",
    );
    client.set_timeline("octo/demo", 20, vec![], "\"tl-20\"");

    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    );

    let active_summary = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:25:00Z"))
        .await
        .unwrap();
    assert_eq!(active_summary.failed_issues, 1);
    assert_eq!(active_summary.issues_reconciled, 1);
    assert_eq!(reconciler.repo_sync_statuses()[0].last_synced_at, None);

    // Sweep also isolates a per-issue timeline failure and does not cache sweep ETag
    let snap_fail = GitHubIssueSnapshot {
        number: 30,
        state: "open".to_string(),
        state_reason: None,
        labels: vec![],
        created_at: dt("2026-12-11T10:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:25:00Z"),
    };
    let snap_ok = GitHubIssueSnapshot {
        number: 31,
        state: "open".to_string(),
        state_reason: None,
        labels: vec![],
        created_at: dt("2026-12-11T10:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:25:00Z"),
    };
    client.set_recent_issues("octo/demo", vec![snap_fail, snap_ok], "\"sweep-partial\"");
    client.set_timeline_error(
        "octo/demo",
        30,
        GitHubTimelineClientError::Request("HTTP 500".to_string()),
    );
    client.set_timeline("octo/demo", 31, vec![], "\"tl-31\"");

    let sweep_summary = reconciler
        .reconcile_sweep(
            "octo/demo",
            dt("2026-12-11T09:00:00Z"),
            dt("2026-12-11T10:30:00Z"),
        )
        .await
        .unwrap();
    assert_eq!(sweep_summary.failed_issues, 1);
    assert_eq!(sweep_summary.issues_reconciled, 1);
    assert!(!sweep_summary.not_modified);

    // Pass-wide RateLimited and Auth errors still abort the pass immediately
    client.set_issue_error(
        "octo/demo",
        10,
        GitHubTimelineClientError::RateLimited("retry after 60s".to_string()),
    );
    let rate_err = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:35:00Z"))
        .await
        .unwrap_err();
    assert!(matches!(
        rate_err,
        ReconcilerError::GitHub(GitHubTimelineClientError::RateLimited(_))
    ));

    client.set_issue_error(
        "octo/demo",
        10,
        GitHubTimelineClientError::Auth("bad credentials".to_string()),
    );
    let auth_err = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:36:00Z"))
        .await
        .unwrap_err();
    assert!(matches!(
        auth_err,
        ReconcilerError::GitHub(GitHubTimelineClientError::Auth(_))
    ));
}

enum InterveningUpdate {
    NewerTrigger,
    Resync,
    CountOnlyHeartbeat,
}

#[tokio::test]
async fn overlapping_fleet_reconciliation_corrects_a_resynced_snapshot() {
    check_overlapping_fleet_watch(InterveningUpdate::Resync, true).await;
}

#[tokio::test]
async fn overlapping_fleet_reconciliation_restores_the_streamed_view() {
    check_overlapping_fleet_watch(InterveningUpdate::NewerTrigger, true).await;
}

#[tokio::test]
async fn overlapping_fleet_reconciliation_corrects_a_count_only_heartbeat() {
    check_overlapping_fleet_watch(InterveningUpdate::CountOnlyHeartbeat, true).await;
}

#[tokio::test]
async fn overlapping_fleet_reconciliation_skips_an_already_published_view() {
    check_overlapping_fleet_watch(InterveningUpdate::NewerTrigger, false).await;
}

async fn check_overlapping_fleet_watch(update: InterveningUpdate, close_issue: bool) {
    use crate::stream::StreamNotification;
    use crate::test_support::sample_heartbeat_event;
    use crate::{FleetLivenessService, TelemetryIngestionService};
    use fabrica_core::telemetry::RunnerState;
    use fabrica_core::telemetry_api::IngestEventsRequest;

    let repo = "octo/demo";
    let agent = "agent-a";
    let now = dt("2026-12-11T10:00:00Z");
    let store = Arc::new(InMemoryTelemetryStore::new());
    let hub = TelemetryEventHub::new();
    let mut rx = hub.subscribe();
    let ingestion = TelemetryIngestionService::new(store.clone()).with_event_hub(hub.clone());
    let client = Arc::new(MockGitHubTimelineClient {
        timeline_gate: Some(tokio::sync::Barrier::new(2)),
        ..Default::default()
    });
    let reconciler = GitHubTimelineReconciler::new(
        store.clone(),
        client.clone(),
        ReconcilerConfig::for_repos([repo]),
    )
    .with_event_hub(hub);
    let label = |n| StoredGitHubTimelineEvent {
        repo: repo.into(),
        entity_type: "issue".into(),
        entity_number: n,
        github_event_id: format!("label-{n}"),
        event_type: "labeled".into(),
        label_name: Some("needs-human".into()),
        actor: None,
        pr_number: None,
        merge_commit_sha: None,
        state_reason: None,
        occurred_at: now - ChronoDuration::minutes(5),
    };
    store
        .upsert_github_timeline_events(&[label(1), label(2)])
        .await
        .unwrap();
    let trigger = |n, minutes| {
        make_runner_event(
            events::ESCALATION_TRIGGERED,
            agent,
            None,
            n,
            None,
            now - ChronoDuration::minutes(minutes),
            Map::from_iter([("label".into(), json!("needs-human"))]),
        )
    };
    let heartbeat = |id, repo, ts| {
        sample_heartbeat_event(
            id,
            repo,
            agent,
            "run-1",
            RunnerState::Idle,
            None,
            None,
            0,
            ts,
        )
    };
    ingestion
        .ingest_events(IngestEventsRequest {
            events: vec![
                heartbeat("initial", repo, now - ChronoDuration::minutes(1)),
                trigger(1, 3),
            ],
        })
        .await
        .unwrap();
    let snapshot = GitHubIssueSnapshot {
        number: 2,
        state: if close_issue { "closed" } else { "open" }.into(),
        state_reason: None,
        labels: vec!["needs-human".into()],
        created_at: now - ChronoDuration::minutes(6),
        closed_at: close_issue.then_some(now),
        updated_at: now,
    };
    let during_fetch = async {
        let gate = client.timeline_gate.as_ref().unwrap();
        gate.wait().await;
        let event = match update {
            InterveningUpdate::NewerTrigger => trigger(2, 2),
            InterveningUpdate::Resync => {
                store.fail_fleet_agent_reads(2);
                trigger(2, 2)
            }
            InterveningUpdate::CountOnlyHeartbeat => {
                // The trigger committed, but only a heartbeat has published its count.
                store.ingest_events(&[trigger(2, 4)]).await.unwrap();
                heartbeat("next", repo, now)
            }
        };
        ingestion
            .ingest_events(IngestEventsRequest {
                events: vec![event, heartbeat("other", "octo/other", now)],
            })
            .await
            .unwrap();
        if matches!(update, InterveningUpdate::Resync) {
            let snapshot = store
                .list_fleet_escalations(Some(repo), Some(agent))
                .await
                .unwrap();
            assert_eq!(snapshot.values().next().unwrap().1, 2);
        }
        gate.wait().await;
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let (result, ()) = tokio::join!(
            reconciler.reconcile_issue(repo, 2, Some(&snapshot), now),
            during_fetch
        );
        result.unwrap();
    })
    .await
    .expect("ingestion must publish while the GitHub request is pending");

    let mut views = Vec::new();
    let mut resyncs = 0;
    while let Ok(notification) = rx.try_recv() {
        match notification {
            StreamNotification::FleetUpdated { view, .. } => views.push(*view),
            StreamNotification::FleetResyncRequired {
                repo: target,
                agents,
                ..
            } => {
                assert_eq!(target, repo);
                assert_eq!(
                    agents.unwrap().as_ref(),
                    &BTreeSet::from([agent.to_owned()])
                );
                resyncs += 1;
            }
            _ => {}
        }
    }
    assert_eq!(
        resyncs,
        usize::from(matches!(update, InterveningUpdate::Resync))
    );
    let mut expected = vec![(repo, Some(1), 1)];
    match update {
        InterveningUpdate::NewerTrigger => expected.push((repo, Some(2), 2)),
        InterveningUpdate::CountOnlyHeartbeat => expected.push((repo, Some(1), 2)),
        InterveningUpdate::Resync => {}
    }
    expected.push(("octo/other", None, 0));
    if close_issue {
        expected.push((repo, Some(1), 1));
    }
    assert_eq!(
        views
            .iter()
            .map(|view| (
                view.repo.as_str(),
                view.escalation.as_ref().and_then(|e| e.issue_number),
                view.outstanding_escalation_count,
            ))
            .collect::<Vec<_>>(),
        expected
    );
    let rest = FleetLivenessService::new(store)
        .list_fleet_agents(Some(repo), None, now)
        .await
        .unwrap();
    assert_eq!(views.iter().rfind(|v| v.repo == repo), rest.agents.first());
}

#[tokio::test]
async fn reconcile_issue_publishes_lifecycle_and_reconciled_events_to_event_hub() {
    use crate::stream::{StreamNotification, TelemetryEventHub};

    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());
    let hub = TelemetryEventHub::new();
    let mut rx = hub.subscribe();

    let t0 = dt("2026-12-11T10:00:00Z");
    let t1 = dt("2026-12-11T10:15:00Z");
    client.set_issue_snapshot(
        "octo/demo",
        GitHubIssueSnapshot {
            number: 77,
            state: "open".to_string(),
            state_reason: None,
            labels: vec![],
            created_at: t0,
            closed_at: None,
            updated_at: t1,
        },
        "\"iss-77\"",
    );
    client.set_timeline("octo/demo", 77, vec![], "\"tl-77\"");

    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    )
    .with_event_hub(hub);

    let outcome = reconciler
        .reconcile_issue("octo/demo", 77, None, t1)
        .await
        .unwrap()
        .expect("non-backlog issue reconciled");
    assert_eq!(outcome.lifecycle.issue_number, 77);

    let notif = rx.try_recv().expect("lifecycle.updated notification");
    match notif {
        StreamNotification::LifecycleUpdated { lifecycle, .. } => {
            assert_eq!(lifecycle.repo, "octo/demo");
            assert_eq!(lifecycle.issue_number, 77);
        }
        other => panic!("expected LifecycleUpdated, got {other:?}"),
    }
}

#[tokio::test]
async fn human_merge_publishes_committed_progress_in_order_even_if_projection_fails() {
    use crate::stream::StreamNotification;
    use crate::test_support::sample_heartbeat_event;
    use fabrica_core::telemetry::RunnerState;
    use fabrica_core::telemetry_api::IngestEventsRequest;

    let repo = "octo/demo";
    let pr = merged_pr_snapshot();
    let now = pr.merged_at.unwrap();
    let agent = "agent-a";
    for fail_projection in [false, true] {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());
        let hub = TelemetryEventHub::new();
        let mut rx = hub.subscribe();
        let reconciler = GitHubTimelineReconciler::new(
            store.clone(),
            client.clone(),
            ReconcilerConfig::default(),
        )
        .with_event_hub(hub);
        let handoff = now - ChronoDuration::minutes(10);
        crate::TelemetryIngestionService::new(store.clone())
            .ingest_events(IngestEventsRequest {
                events: vec![
                    sample_heartbeat_event(
                        "heartbeat",
                        repo,
                        agent,
                        "run-1",
                        RunnerState::Idle,
                        None,
                        None,
                        60,
                        handoff,
                    ),
                    make_runner_event(
                        events::ESCALATION_TRIGGERED,
                        agent,
                        None,
                        45,
                        None,
                        handoff - ChronoDuration::minutes(1),
                        Map::from_iter([("label".into(), json!("needs-human"))]),
                    ),
                    make_runner_event(
                        events::PR_HANDOFF_HUMAN_MERGE,
                        agent,
                        None,
                        45,
                        Some(pr.number),
                        handoff,
                        Map::new(),
                    ),
                ],
            })
            .await
            .unwrap();
        client.set_issue_snapshot(
            repo,
            GitHubIssueSnapshot {
                state: "closed".into(),
                closed_at: Some(now),
                updated_at: now,
                ..open_snapshot(45)
            },
            "issue",
        );
        client.set_timeline(repo, 45, vec![], "timeline");
        client.set_pr_snapshot(repo, pr.clone(), "pr");
        if fail_projection {
            store.fail_next_lifecycle_upsert("projection interrupted");
        }
        let seeded = store.stored_events().len();
        let poll = || reconciler.reconcile_issue(repo, 45, None, now);
        let result = poll().await;
        let committed = store.stored_events();
        let milestones = &committed[seeded..];
        assert_eq!(milestones.len(), 2);
        assert_eq!(
            milestones[0].record.event_id,
            "reconciled:octo/demo:issue:45:pr:223:merged"
        );
        assert_eq!(
            milestones[1].record.event_id,
            "reconciled:octo/demo:issue:45:completed"
        );
        for stored in milestones {
            assert!(
                matches!(rx.try_recv().unwrap(), StreamNotification::TelemetryEvent(event) if event == *stored)
            );
        }
        let last_seq = Some(milestones[1].seq);
        let persisted = store.get_issue_lifecycle(repo, 45).await.unwrap();
        if fail_projection {
            assert!(matches!(result, Err(ReconcilerError::Store(_))));
            assert!(persisted.is_none());
        } else {
            let outcome = result.unwrap().unwrap();
            assert_eq!(persisted.as_ref(), Some(&outcome.lifecycle));
            assert!(
                matches!(rx.try_recv().unwrap(), StreamNotification::LifecycleUpdated { seq, lifecycle } if seq == last_seq && lifecycle == outcome.lifecycle)
            );
        }
        assert!(
            matches!(rx.try_recv().unwrap(), StreamNotification::FleetUpdated { seq, view }
            if seq == last_seq && view.agent == agent && view.outstanding_escalation_count == 0)
        );
        assert!(rx.is_empty());

        // A failed projection needs a fresh read; the next successful pass permits a 304.
        let repeat_count = if fail_projection { 2 } else { 1 };
        for _ in 0..repeat_count {
            let repeat = poll().await.unwrap().unwrap();
            assert_eq!(repeat.emitted_reconciled_events, Vec::<String>::new());
            assert_merged_pr(&repeat.lifecycle);
            assert_eq!(
                store.get_issue_lifecycle(repo, 45).await.unwrap().as_ref(),
                Some(&repeat.lifecycle)
            );
            assert!(
                matches!(rx.try_recv().unwrap(), StreamNotification::LifecycleUpdated { seq: None, lifecycle } if lifecycle == repeat.lifecycle)
            );
            assert!(rx.is_empty());
        }
        assert_eq!(client.state.lock().unwrap().pr_not_modified, 1);
        assert_eq!(store.stored_events(), committed);
    }
}

#[tokio::test]
async fn store_failure_does_not_cache_etags_so_next_pass_closes_out_human_merge() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    let runner_events = vec![
        make_runner_event(
            events::WORK_CLAIMED,
            "agent-a[bot]",
            Some(Stage::Implementation),
            75,
            None,
            dt("2026-12-11T10:10:00Z"),
            Map::new(),
        ),
        make_runner_event(
            events::PR_OPENED,
            "agent-a[bot]",
            Some(Stage::Implementation),
            75,
            Some(175),
            dt("2026-12-11T10:20:00Z"),
            Map::new(),
        ),
        make_runner_event(
            events::PR_HANDOFF_HUMAN_MERGE,
            "agent-a[bot]",
            None,
            75,
            Some(175),
            dt("2026-12-11T10:30:00Z"),
            Map::new(),
        ),
    ];
    store.ingest_events(&runner_events).await.unwrap();

    // Phase 1: PR is open (awaiting human merge)
    client.set_issue_snapshot(
        "octo/demo",
        GitHubIssueSnapshot {
            number: 75,
            state: "open".to_string(),
            state_reason: None,
            labels: vec!["require-human-merge".to_string()],
            created_at: dt("2026-12-11T10:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:30:00Z"),
        },
        "\"iss-75-v1\"",
    );
    client.set_pr_snapshot(
        "octo/demo",
        GitHubPrSnapshot {
            number: 175,
            state: "open".to_string(),
            created_at: dt("2026-12-11T10:20:00Z"),
            merged_at: None,
            merged_by: None,
            merge_commit_sha: None,
            closed_at: None,
            updated_at: dt("2026-12-11T10:30:00Z"),
        },
        "\"pr-175-v1\"",
    );
    client.set_timeline("octo/demo", 75, vec![], "\"tl-75-v1\"");

    let hub = TelemetryEventHub::new();
    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    )
    .with_event_hub(hub.clone());

    let before = reconciler
        .reconcile_issue("octo/demo", 75, None, dt("2026-12-11T10:35:00Z"))
        .await
        .unwrap()
        .expect("non-backlog issue reconciled");
    assert_eq!(
        before.lifecycle.status,
        IssueLifecycleStatus::AwaitingHumanMerge
    );
    let mut rx = hub.subscribe();
    let query = TopologyQuery::default();
    let original = store.query_topology_projections(&query, 1).await.unwrap();
    assert_eq!(original.units.len(), 1);
    let validators = reconciler.etags.read().unwrap().clone();

    // Phase 2: Human merges PR #175 and closes Issue #75, but store write fails transiently
    client.set_issue_snapshot(
        "octo/demo",
        GitHubIssueSnapshot {
            number: 75,
            state: "closed".to_string(),
            state_reason: Some("completed".to_string()),
            labels: vec![],
            created_at: dt("2026-12-11T10:00:00Z"),
            closed_at: Some(dt("2026-12-11T10:45:00Z")),
            updated_at: dt("2026-12-11T10:45:00Z"),
        },
        "\"iss-75-v2\"",
    );
    client.set_pr_snapshot(
        "octo/demo",
        GitHubPrSnapshot {
            number: 175,
            state: "closed".to_string(),
            created_at: dt("2026-12-11T10:20:00Z"),
            merged_at: Some(dt("2026-12-11T10:45:00Z")),
            merged_by: Some("maintainer".to_string()),
            merge_commit_sha: Some("dddddddddddddddddddddddddddddddddddddddd".to_string()),
            closed_at: Some(dt("2026-12-11T10:45:00Z")),
            updated_at: dt("2026-12-11T10:45:00Z"),
        },
        "\"pr-175-v2\"",
    );

    client.set_timeline("octo/demo", 75, vec![], "\"tl-75-v2\"");
    // Inject failure on PR merge milestone upsert (before lifecycle upsert)
    store.fail_next_github_timeline_upsert("simulated sqlite busy");
    let failed_pass = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:46:00Z"))
        .await
        .unwrap();
    assert_eq!(failed_pass.failed_issues, 1);
    assert_eq!(failed_pass.issues_reconciled, 0);

    // Inject failure on lifecycle upsert on the next attempt as well
    store.fail_next_lifecycle_upsert("simulated postgres disconnect");
    let failed_lifecycle = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:47:00Z"))
        .await
        .unwrap();
    assert_eq!(failed_lifecycle.failed_issues, 1);
    assert_eq!(failed_lifecycle.issues_reconciled, 0);
    assert_eq!(reconciler.repo_sync_statuses()[0].last_synced_at, None);
    assert_eq!(
        store.get_issue_lifecycle("octo/demo", 75).await.unwrap(),
        Some(before.lifecycle)
    );
    assert_eq!(
        store.query_topology_projections(&query, 1).await.unwrap(),
        original
    );
    assert_eq!(*reconciler.etags.read().unwrap(), validators);
    while let Ok(notification) = rx.try_recv() {
        assert!(!matches!(
            notification,
            crate::stream::StreamNotification::LifecycleUpdated { .. }
        ));
    }

    // Phase 3: Store recovers; because ETags were not cached on failed attempts,
    // the next pass re-fetches and closes out the human merge.
    let recovered = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:48:00Z"))
        .await
        .unwrap();
    assert_eq!(recovered.failed_issues, 0);
    assert_eq!(recovered.issues_reconciled, 1);

    let lifecycles = store
        .list_issue_lifecycles(
            &IssuesQuery {
                range: TimeRangeQuery {
                    repo: Some("octo/demo".to_string()),
                    ..TimeRangeQuery::default()
                },
                ..Default::default()
            },
            &PaginationQuery::default(),
        )
        .await
        .unwrap();
    let lc = lifecycles
        .issues
        .into_iter()
        .find(|i| i.issue_number == 75)
        .unwrap();
    assert_eq!(lc.status, IssueLifecycleStatus::Merged);
    assert_eq!(lc.merged_by.as_deref(), Some("maintainer"));
    assert_eq!(lc.human_wait_ms, 900_000);
    let page = store.query_topology_projections(&query, 1).await.unwrap();
    assert!(
        page.units[0]
            .transitions
            .iter()
            .any(|t| t.to_node == "merge")
    );
    assert!(
        matches!(rx.try_recv().unwrap(), crate::stream::StreamNotification::LifecycleUpdated { lifecycle, .. } if lifecycle == lc)
    );

    let stored_event_names: Vec<String> = store
        .stored_events()
        .into_iter()
        .map(|e| e.record.event)
        .collect();
    assert!(stored_event_names.contains(&events::PR_MERGED_RECONCILED.to_string()));
    assert!(stored_event_names.contains(&events::ISSUE_COMPLETED_RECONCILED.to_string()));
}

#[tokio::test]
async fn run_until_shutdown_cancels_in_flight_pass_promptly() {
    struct HangingGitHubTimelineClient {
        entered: Arc<tokio::sync::Notify>,
    }

    impl GitHubTimelineClient for HangingGitHubTimelineClient {
        fn fetch_timeline<'a>(
            &'a self,
            _repo: &'a str,
            _target: GitHubTimelineTarget,
            _etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<GitHubTimelineBatch>, GitHubTimelineClientError>,
        > {
            Box::pin(async move {
                self.entered.notify_waiters();
                std::future::pending().await
            })
        }

        fn fetch_issue_snapshot<'a>(
            &'a self,
            _repo: &'a str,
            _issue_number: u64,
            _etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<GitHubIssueSnapshot>, GitHubTimelineClientError>,
        > {
            Box::pin(async move {
                self.entered.notify_waiters();
                std::future::pending().await
            })
        }

        fn fetch_pr_snapshot<'a>(
            &'a self,
            _repo: &'a str,
            _pr_number: u64,
            _etag: Option<&'a str>,
        ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubPrSnapshot>, GitHubTimelineClientError>>
        {
            Box::pin(async move {
                self.entered.notify_waiters();
                std::future::pending().await
            })
        }

        fn list_recently_updated_issues<'a>(
            &'a self,
            _repo: &'a str,
            _since: DateTime<Utc>,
            _etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<Vec<GitHubIssueSnapshot>>, GitHubTimelineClientError>,
        > {
            Box::pin(async move {
                self.entered.notify_waiters();
                std::future::pending().await
            })
        }
    }

    let store = Arc::new(InMemoryTelemetryStore::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let client = Arc::new(HangingGitHubTimelineClient {
        entered: Arc::clone(&entered),
    });

    // Seed an active issue so the active pass immediately invokes the hanging client.
    let ev = make_runner_event(
        events::WORK_CLAIMED,
        "agent-a[bot]",
        Some(Stage::Implementation),
        42,
        None,
        dt("2026-12-11T10:05:00Z"),
        Map::new(),
    );
    let participant = fabrica_core::telemetry_api::derive_issue_participant(&ev).unwrap();
    store.ingest_events(&[ev]).await.unwrap();
    store
        .upsert_issue_participants(&[participant])
        .await
        .unwrap();

    let mut config = ReconcilerConfig::for_repos(["octo/demo"]);
    config.active_poll_interval = Duration::from_millis(20);
    config.sweep_interval = Duration::from_secs(3600);

    let reconciler = Arc::new(GitHubTimelineReconciler::new(store, client, config));
    let (tx, rx) = watch::channel(false);

    let notified = entered.notified();
    let handle = tokio::spawn(Arc::clone(&reconciler).run_until_shutdown(rx));

    // Wait until the reconciler pass is blocked inside the hanging client call.
    tokio::time::timeout(Duration::from_secs(2), notified)
        .await
        .expect("reconciler should enter hanging client call");

    tx.send(true).unwrap();

    // Shutdown must cancel the in-flight pass and exit promptly.
    tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("run_until_shutdown must exit promptly on shutdown")
        .expect("reconciler task should not panic");
}

#[tokio::test]
async fn discover_target_repos_uses_allowlist_when_configured_else_discovers_from_store() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    // Seed participant in octo/demo
    let ev = make_runner_event(
        events::WORK_CLAIMED,
        "agent-a[bot]",
        Some(Stage::Implementation),
        88,
        None,
        dt("2026-12-11T10:05:00Z"),
        Map::new(),
    );
    let participant = fabrica_core::telemetry_api::derive_issue_participant(&ev).unwrap();
    store.ingest_events(&[ev]).await.unwrap();
    store
        .upsert_issue_participants(&[participant])
        .await
        .unwrap();

    // Dynamic mode (empty allowlist) discovers octo/demo from store
    let dyn_reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::default(),
    );
    let discovered = dyn_reconciler.discover_target_repos().await.unwrap();
    assert_eq!(discovered, vec!["octo/demo".to_string()]);

    // Explicit allowlist overrides dynamic discovery
    let allow_reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/pinned"]),
    );
    let allowed = allow_reconciler.discover_target_repos().await.unwrap();
    assert_eq!(allowed, vec!["octo/pinned".to_string()]);
}

#[tokio::test]
async fn excludes_backlog_issue_from_sweep_active_and_direct_reconciliation() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    let backlog_snap = GitHubIssueSnapshot {
        number: 1,
        state: "open".to_string(),
        state_reason: None,
        labels: vec!["fabrica:backlog".to_string()],
        created_at: dt("2026-12-01T00:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };
    let work_snap = GitHubIssueSnapshot {
        number: 42,
        state: "open".to_string(),
        state_reason: None,
        labels: vec![],
        created_at: dt("2026-12-11T09:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };

    client.set_issue_snapshot("octo/demo", backlog_snap.clone(), "\"backlog-v1\"");
    client.set_issue_snapshot("octo/demo", work_snap.clone(), "\"iss-42-v1\"");
    client.set_timeline("octo/demo", 42, vec![], "\"tl-42\"");
    client.set_recent_issues(
        "octo/demo",
        vec![backlog_snap.clone(), work_snap],
        "\"sweep-backlog\"",
    );

    // Even if a participant record exists for #1, active reconciliation must skip it.
    let ev = make_runner_event(
        events::WORK_CLAIMED,
        "agent-a[bot]",
        Some(Stage::Implementation),
        1,
        None,
        dt("2026-12-11T09:30:00Z"),
        Map::new(),
    );
    let participant = fabrica_core::telemetry_api::derive_issue_participant(&ev).unwrap();
    store.ingest_events(&[ev]).await.unwrap();
    store
        .upsert_issue_participants(&[participant])
        .await
        .unwrap();

    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    );

    // 1. Direct reconcile_issue skips #1 (both with prefetched snapshot and fetched snapshot).
    assert_eq!(
        reconciler
            .reconcile_issue(
                "octo/demo",
                1,
                Some(&backlog_snap),
                dt("2026-12-11T10:01:00Z")
            )
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        reconciler
            .reconcile_issue("octo/demo", 1, None, dt("2026-12-11T10:02:00Z"))
            .await
            .unwrap(),
        None
    );
    // Repeat direct call hitting 304 Not Modified on snapshot still skips #1.
    assert_eq!(
        reconciler
            .reconcile_issue("octo/demo", 1, None, dt("2026-12-11T10:03:00Z"))
            .await
            .unwrap(),
        None
    );

    // 2. Sweep reconciles #42 and skips #1.
    let sweep = reconciler
        .reconcile_sweep(
            "octo/demo",
            dt("2026-12-11T08:00:00Z"),
            dt("2026-12-11T10:04:00Z"),
        )
        .await
        .unwrap();
    assert_eq!(sweep.issues_reconciled, 1);
    assert_eq!(sweep.failed_issues, 0);

    // 3. Active pass skips #1 and reconciles only #42.
    let active = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:05:00Z"))
        .await
        .unwrap();
    assert_eq!(active.issues_reconciled, 1);
    assert_eq!(active.failed_issues, 0);

    let lifecycles = store
        .list_issue_lifecycles(&IssuesQuery::default(), &PaginationQuery::default())
        .await
        .unwrap();
    let issue_numbers: Vec<u64> = lifecycles.issues.iter().map(|i| i.issue_number).collect();
    assert_eq!(issue_numbers, vec![42]);
}

#[tokio::test]
async fn cross_referenced_pr_mentions_do_not_link_unrelated_open_issues_or_poison_re_reconciliation()
 {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    // PR #223 implements #21 and incidentally mentions #157 and #158.
    client.set_pr_snapshot(
        "octo/demo",
        GitHubPrSnapshot {
            number: 223,
            state: "closed".to_string(),
            created_at: dt("2026-12-11T10:00:00Z"),
            merged_at: Some(dt("2026-12-11T11:00:00Z")),
            merged_by: Some("maintainer".to_string()),
            merge_commit_sha: Some("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_string()),
            closed_at: Some(dt("2026-12-11T11:00:00Z")),
            updated_at: dt("2026-12-11T11:00:00Z"),
        },
        "\"pr-223\"",
    );

    for issue_num in [157u64, 158u64] {
        client.set_issue_snapshot(
            "octo/demo",
            GitHubIssueSnapshot {
                number: issue_num,
                state: "open".to_string(),
                state_reason: None,
                labels: vec![],
                created_at: dt("2026-12-11T09:00:00Z"),
                closed_at: None,
                updated_at: dt("2026-12-11T10:30:00Z"),
            },
            &format!("\"iss-{issue_num}\""),
        );
        // Simulate even legacy/unfiltered `cross-referenced` rows carrying `pr_number: Some(223)`.
        client.set_timeline(
            "octo/demo",
            issue_num,
            vec![StoredGitHubTimelineEvent {
                repo: "octo/demo".to_string(),
                entity_type: "issue".to_string(),
                entity_number: issue_num,
                github_event_id: format!("xref-{issue_num}-223"),
                event_type: "cross-referenced".to_string(),
                actor: Some("agent-a[bot]".to_string()),
                label_name: None,
                pr_number: Some(223),
                merge_commit_sha: None,
                state_reason: None,
                occurred_at: dt("2026-12-11T10:00:00Z"),
            }],
            &format!("\"tl-{issue_num}\""),
        );
    }

    // The stale link on #158 must not carry over PR #223's merge or human wait.
    store
        .upsert_github_timeline_events(&[StoredGitHubTimelineEvent {
            repo: "octo/demo".to_string(),
            entity_type: "pr".to_string(),
            entity_number: 223,
            github_event_id: "label-223".to_string(),
            event_type: "labeled".to_string(),
            actor: None,
            label_name: Some("needs-human".to_string()),
            pr_number: Some(223),
            merge_commit_sha: None,
            state_reason: None,
            occurred_at: dt("2026-12-11T10:30:00Z"),
        }])
        .await
        .unwrap();
    store
        .upsert_github_timeline_events(&[StoredGitHubTimelineEvent {
            repo: "octo/demo".to_string(),
            entity_type: "issue".to_string(),
            entity_number: 158,
            github_event_id: "snapshot:pr:223:merged".to_string(),
            event_type: "merged".to_string(),
            actor: Some("maintainer".to_string()),
            label_name: None,
            pr_number: Some(223),
            merge_commit_sha: Some("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_string()),
            state_reason: None,
            occurred_at: dt("2026-12-11T11:00:00Z"),
        }])
        .await
        .unwrap();
    store
        .upsert_issue_lifecycle(&IssueLifecycleSummary {
            repo: "octo/demo".to_string(),
            issue_number: 158,
            issue_trace_id: compute_issue_trace_id("octo/demo", 158),
            status: IssueLifecycleStatus::AwaitingReview,
            owner_agent: None,
            pr_number: Some(223),
            issue_created_at: Some(dt("2026-12-11T09:00:00Z")),
            triage_completed_at: None,
            first_claimed_at: None,
            pr_opened_at: Some(dt("2026-12-11T10:00:00Z")),
            handoff_at: None,
            merged_at: Some(dt("2026-12-11T11:00:00Z")),
            closed_at: None,
            merged_by: Some("maintainer".to_string()),
            lead_time_ms: Some(7_200_000),
            cycle_time_ms: None,
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: 0,
            active_agent_execution_ms: 0,
            remote_ci_wait_ms: 0,
            peer_review_queue_wait_ms: 0,
            human_wait_ms: 0,
            unattributed_gap_ms: 0,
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
            review_rounds: 0,
            escalation_count: 0,
            total_ai_credits: 0.0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            updated_at: dt("2026-12-11T11:01:00Z"),
        })
        .await
        .unwrap();

    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    );

    let out_157 = reconciler
        .reconcile_issue("octo/demo", 157, None, dt("2026-12-11T11:05:00Z"))
        .await
        .unwrap()
        .expect("issue 157 reconciled");
    assert_eq!(out_157.lifecycle.status, IssueLifecycleStatus::Open);
    assert_eq!(out_157.lifecycle.pr_number, None);
    assert_eq!(out_157.lifecycle.pr_opened_at, None);
    assert_eq!(out_157.lifecycle.merged_at, None);
    assert_eq!(out_157.lifecycle.merged_by, None);

    let out_158 = reconciler
        .reconcile_issue("octo/demo", 158, None, dt("2026-12-11T11:05:00Z"))
        .await
        .unwrap()
        .expect("issue 158 reconciled");
    assert_eq!(out_158.lifecycle.status, IssueLifecycleStatus::Open);
    assert_eq!(out_158.lifecycle.pr_number, None);
    assert_eq!(out_158.lifecycle.pr_opened_at, None);
    assert_eq!(out_158.lifecycle.merged_at, None);
    assert_eq!(out_158.lifecycle.merged_by, None);
    assert_eq!(out_158.lifecycle.human_wait_ms, 0);
}

#[tokio::test]
async fn authoritative_connected_pr_reconciles_merge_without_runner_events() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    client.set_issue_snapshot(
        "octo/demo",
        GitHubIssueSnapshot {
            number: 21,
            state: "closed".to_string(),
            state_reason: Some("completed".to_string()),
            labels: vec![],
            created_at: dt("2026-12-11T09:00:00Z"),
            closed_at: Some(dt("2026-12-11T11:00:00Z")),
            updated_at: dt("2026-12-11T11:00:00Z"),
        },
        "\"iss-21\"",
    );
    client.set_timeline(
        "octo/demo",
        21,
        vec![StoredGitHubTimelineEvent {
            repo: "octo/demo".to_string(),
            entity_type: "issue".to_string(),
            entity_number: 21,
            github_event_id: "conn-21-223".to_string(),
            event_type: "connected".to_string(),
            actor: Some("agent-a[bot]".to_string()),
            label_name: None,
            pr_number: Some(223),
            merge_commit_sha: None,
            state_reason: None,
            occurred_at: dt("2026-12-11T10:00:00Z"),
        }],
        "\"tl-21\"",
    );
    client.set_pr_snapshot("octo/demo", merged_pr_snapshot(), "\"pr-223\"");

    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    );

    let first = reconciler
        .reconcile_issue("octo/demo", 21, None, dt("2026-12-11T11:05:00Z"))
        .await
        .unwrap()
        .expect("issue 21 reconciled");
    assert_eq!(first.lifecycle.status, IssueLifecycleStatus::Merged);
    assert_eq!(first.lifecycle.pr_number, Some(223));
    assert_eq!(
        first.lifecycle.pr_opened_at,
        Some(dt("2026-12-11T10:00:00Z"))
    );
    assert_eq!(first.lifecycle.merged_at, Some(dt("2026-12-11T11:00:00Z")));
    assert_eq!(first.lifecycle.merged_by.as_deref(), Some("maintainer"));

    // Subsequent 304 Not Modified poll preserves reconciled PR fields.
    let second = reconciler
        .reconcile_issue("octo/demo", 21, None, dt("2026-12-11T11:06:00Z"))
        .await
        .unwrap()
        .expect("issue 21 re-reconciled");
    assert_eq!(second.lifecycle.status, IssueLifecycleStatus::Merged);
    assert_eq!(second.lifecycle.pr_number, Some(223));
    assert_eq!(
        second.lifecycle.pr_opened_at,
        Some(dt("2026-12-11T10:00:00Z"))
    );
    assert_eq!(second.lifecycle.merged_at, Some(dt("2026-12-11T11:00:00Z")));
    assert_eq!(second.lifecycle.merged_by.as_deref(), Some("maintainer"));
}

fn merged_pr_snapshot() -> GitHubPrSnapshot {
    let merged = dt("2026-12-11T11:00:00Z");
    GitHubPrSnapshot {
        number: 223,
        state: "closed".into(),
        created_at: dt("2026-12-11T10:00:00Z"),
        merged_at: Some(merged),
        merged_by: Some("maintainer".into()),
        merge_commit_sha: Some("f".repeat(40)),
        closed_at: Some(merged),
        updated_at: merged,
    }
}

async fn reconcile_link(
    reconciler: &GitHubTimelineReconciler<LifecycleStoreSpy, MockGitHubTimelineClient>,
    issue: u64,
    pr: Option<u64>,
) -> IssueLifecycleSummary {
    let repo = "octo/demo";
    let link = StoredGitHubTimelineEvent {
        repo: repo.into(),
        entity_type: "issue".into(),
        entity_number: issue,
        github_event_id: format!("xref-{issue}"),
        event_type: if pr.is_some() {
            "connected".into()
        } else {
            "cross-referenced".into()
        },
        actor: None,
        label_name: None,
        pr_number: pr,
        merge_commit_sha: None,
        state_reason: None,
        occurred_at: dt("2026-12-11T10:30:00Z"),
    };
    reconciler
        .client
        .set_timeline(repo, issue, vec![link], &format!("timeline-{pr:?}"));
    reconciler
        .reconcile_issue(
            repo,
            issue,
            Some(&open_snapshot(issue)),
            dt("2026-12-11T11:05:00Z"),
        )
        .await
        .unwrap()
        .unwrap()
        .lifecycle
}

fn assert_merged_pr(lifecycle: &IssueLifecycleSummary) {
    let pr = merged_pr_snapshot();
    assert_eq!(lifecycle.pr_number, Some(pr.number));
    assert_eq!(lifecycle.pr_opened_at, Some(pr.created_at));
    assert_eq!(lifecycle.merged_at, pr.merged_at);
    assert_eq!(lifecycle.merged_by, pr.merged_by);
    assert_eq!(lifecycle.status, IssueLifecycleStatus::Merged);
}

#[tokio::test]
async fn cached_pr_snapshot_populates_each_linked_issue_and_keeps_conditional_polling() {
    let reconciler = spy_reconciler();
    reconciler
        .client
        .set_pr_snapshot("octo/demo", merged_pr_snapshot(), "merged");
    for issue in [21, 22, 22] {
        assert_merged_pr(&reconcile_link(&reconciler, issue, Some(223)).await);
    }
    assert!(reconciler.client.state.lock().unwrap().pr_not_modified > 0);
}

#[tokio::test]
async fn cached_pr_snapshot_restores_a_previously_rejected_link() {
    let reconciler = spy_reconciler();
    reconciler
        .client
        .set_pr_snapshot("octo/demo", merged_pr_snapshot(), "merged");
    assert_merged_pr(&reconcile_link(&reconciler, 21, Some(223)).await);

    let rejected = reconcile_link(&reconciler, 21, None).await;
    assert_eq!(rejected.pr_number, None);
    assert_eq!(rejected.pr_opened_at, None);
    assert_eq!(rejected.merged_at, None);
    assert_eq!(rejected.merged_by, None);
    assert_eq!(rejected.status, IssueLifecycleStatus::Open);

    assert_merged_pr(&reconcile_link(&reconciler, 21, Some(223)).await);
}

#[tokio::test]
async fn cached_pr_snapshot_advances_independently_for_each_issue() {
    let reconciler = spy_reconciler();
    let repo = "octo/demo";
    let opened = dt("2026-12-11T09:30:00Z");
    let open = GitHubPrSnapshot {
        number: 223,
        state: "open".into(),
        created_at: merged_pr_snapshot().created_at,
        merged_at: None,
        merged_by: None,
        merge_commit_sha: None,
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };
    reconciler
        .client
        .set_pr_snapshot(repo, open.clone(), "open");
    let lifecycle = reconcile_link(&reconciler, 22, Some(223)).await;
    assert_eq!(lifecycle.status, IssueLifecycleStatus::AwaitingReview);

    // Issue 21 observes the merge before issue 22 refreshes its open PR.
    reconciler
        .client
        .set_pr_snapshot(repo, merged_pr_snapshot(), "merged");
    for issue in [21, 22] {
        assert_merged_pr(&reconcile_link(&reconciler, issue, Some(223)).await);
    }

    reconciler.client.set_pr_snapshot(
        repo,
        GitHubPrSnapshot {
            number: 224,
            created_at: opened,
            ..open
        },
        "open",
    );
    let changed = reconcile_link(&reconciler, 22, Some(224)).await;
    assert_eq!(changed.pr_number, Some(224));
    assert_eq!(changed.pr_opened_at, Some(opened));
    assert_eq!(changed.merged_at, None);
    assert_eq!(changed.merged_by, None);
    assert_eq!(changed.status, IssueLifecycleStatus::AwaitingReview);
}

fn pre_seeded_backlog_lifecycle(repo: &str, issue_number: u64) -> IssueLifecycleSummary {
    IssueLifecycleSummary {
        repo: repo.to_string(),
        issue_number,
        issue_trace_id: compute_issue_trace_id(repo, issue_number),
        status: IssueLifecycleStatus::Merged,
        owner_agent: None,
        pr_number: Some(99),
        issue_created_at: Some(dt("2026-12-01T00:00:00Z")),
        triage_completed_at: None,
        first_claimed_at: None,
        pr_opened_at: Some(dt("2026-12-02T00:00:00Z")),
        handoff_at: None,
        merged_at: Some(dt("2026-12-03T00:00:00Z")),
        closed_at: None,
        merged_by: Some("maintainer".to_string()),
        lead_time_ms: Some(172_800_000),
        cycle_time_ms: None,
        pre_claim_triage_wait_ms: 0,
        pre_claim_backlog_wait_ms: 0,
        active_agent_execution_ms: 0,
        remote_ci_wait_ms: 0,
        peer_review_queue_wait_ms: 0,
        human_wait_ms: 0,
        unattributed_gap_ms: 0,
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
        review_rounds: 0,
        escalation_count: 0,
        total_ai_credits: 0.0,
        total_input_tokens: 0,
        total_output_tokens: 0,
        updated_at: dt("2026-12-03T00:01:00Z"),
    }
}

#[tokio::test]
async fn purges_pre_seeded_backlog_issue_row_on_sweep_and_retries_after_store_error() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    let backlog_snap = GitHubIssueSnapshot {
        number: 1,
        state: "open".to_string(),
        state_reason: None,
        labels: vec!["fabrica:backlog".to_string()],
        created_at: dt("2026-12-01T00:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };
    let work_snap = GitHubIssueSnapshot {
        number: 42,
        state: "open".to_string(),
        state_reason: None,
        labels: vec![],
        created_at: dt("2026-12-11T09:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };

    client.set_issue_snapshot("octo/demo", backlog_snap.clone(), "\"backlog-v1\"");
    client.set_issue_snapshot("octo/demo", work_snap.clone(), "\"iss-42-v1\"");
    client.set_timeline("octo/demo", 42, vec![], "\"tl-42\"");
    client.set_recent_issues(
        "octo/demo",
        vec![backlog_snap, work_snap],
        "\"sweep-backlog-purge\"",
    );

    store
        .upsert_issue_lifecycle(&pre_seeded_backlog_lifecycle("octo/demo", 1))
        .await
        .unwrap();

    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    );

    // Transient delete failure leaves sweep ETag uncached so the next sweep retries.
    store.fail_next_lifecycle_delete("transient delete failure");
    let first_sweep = reconciler
        .reconcile_sweep(
            "octo/demo",
            dt("2026-12-11T08:00:00Z"),
            dt("2026-12-11T10:01:00Z"),
        )
        .await
        .unwrap();
    assert_eq!(first_sweep.failed_issues, 1);
    assert_eq!(first_sweep.issues_reconciled, 1);
    assert!(
        store
            .get_issue_lifecycle("octo/demo", 1)
            .await
            .unwrap()
            .is_some()
    );

    // Retry purges #1 and caches the sweep ETag.
    let second_sweep = reconciler
        .reconcile_sweep(
            "octo/demo",
            dt("2026-12-11T08:00:00Z"),
            dt("2026-12-11T10:02:00Z"),
        )
        .await
        .unwrap();
    assert!(!second_sweep.not_modified);
    assert_eq!(second_sweep.failed_issues, 0);
    assert_eq!(second_sweep.issues_reconciled, 1);
    assert!(
        store
            .get_issue_lifecycle("octo/demo", 1)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_issue_lifecycle("octo/demo", 42)
            .await
            .unwrap()
            .is_some()
    );

    // Subsequent sweep hits cached ETag.
    let third_sweep = reconciler
        .reconcile_sweep(
            "octo/demo",
            dt("2026-12-11T08:00:00Z"),
            dt("2026-12-11T10:03:00Z"),
        )
        .await
        .unwrap();
    assert!(third_sweep.not_modified);
}

#[tokio::test]
async fn purges_pre_seeded_backlog_issue_row_on_active_reconciliation_and_stops_polling() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    let backlog_snap = GitHubIssueSnapshot {
        number: 1,
        state: "open".to_string(),
        state_reason: None,
        labels: vec!["fabrica:backlog".to_string()],
        created_at: dt("2026-12-01T00:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };
    let work_snap = GitHubIssueSnapshot {
        number: 42,
        state: "open".to_string(),
        state_reason: None,
        labels: vec![],
        created_at: dt("2026-12-11T09:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };

    client.set_issue_snapshot("octo/demo", backlog_snap, "\"backlog-v1\"");
    client.set_issue_snapshot("octo/demo", work_snap, "\"iss-42-v1\"");
    client.set_timeline("octo/demo", 42, vec![], "\"tl-42\"");

    // Pre-seed #1 as status=Merged with closed_at=None (needs_poll=true) plus active #42.
    store
        .upsert_issue_lifecycle(&pre_seeded_backlog_lifecycle("octo/demo", 1))
        .await
        .unwrap();
    let mut active_42 = pre_seeded_backlog_lifecycle("octo/demo", 42);
    active_42.status = IssueLifecycleStatus::Open;
    active_42.pr_number = None;
    active_42.pr_opened_at = None;
    active_42.merged_at = None;
    active_42.merged_by = None;
    active_42.lead_time_ms = None;
    store.upsert_issue_lifecycle(&active_42).await.unwrap();

    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    );

    // Transient delete failure leaves #1's snapshot ETag uncached and retries next pass.
    store.fail_next_lifecycle_delete("transient delete failure");
    let first_active = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:01:00Z"))
        .await
        .unwrap();
    assert_eq!(first_active.failed_issues, 1);
    assert_eq!(first_active.issues_reconciled, 1);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);
    assert!(
        store
            .get_issue_lifecycle("octo/demo", 1)
            .await
            .unwrap()
            .is_some()
    );

    // Second active pass purges #1 from issue_lifecycles.
    let second_active = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:02:00Z"))
        .await
        .unwrap();
    assert_eq!(second_active.failed_issues, 0);
    assert_eq!(second_active.issues_reconciled, 1);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 2);
    assert!(
        store
            .get_issue_lifecycle("octo/demo", 1)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_issue_lifecycle("octo/demo", 42)
            .await
            .unwrap()
            .is_some()
    );

    // Third active pass must no longer poll #1 at all, while continuing to poll #42.
    let third_active = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:03:00Z"))
        .await
        .unwrap();
    assert_eq!(third_active.failed_issues, 0);
    assert_eq!(third_active.issues_reconciled, 1);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 2);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 42), 3);
}

#[tokio::test]
async fn purges_pre_existing_row_on_direct_reconcile_when_issue_later_labeled_backlog() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    let initial_snap = GitHubIssueSnapshot {
        number: 55,
        state: "open".to_string(),
        state_reason: None,
        labels: vec![],
        created_at: dt("2026-12-11T09:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };
    client.set_issue_snapshot("octo/demo", initial_snap, "\"iss-55-v1\"");
    client.set_timeline("octo/demo", 55, vec![], "\"tl-55\"");

    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    );

    // Reconcile #55 before it carries the backlog label.
    assert!(
        reconciler
            .reconcile_issue("octo/demo", 55, None, dt("2026-12-11T10:01:00Z"))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .get_issue_lifecycle("octo/demo", 55)
            .await
            .unwrap()
            .is_some()
    );

    // Later adding the backlog label causes direct fetched reconcile_issue to purge #55.
    let labeled_snap = GitHubIssueSnapshot {
        number: 55,
        state: "open".to_string(),
        state_reason: None,
        labels: vec!["fabrica:backlog".to_string()],
        created_at: dt("2026-12-11T09:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:05:00Z"),
    };
    client.set_issue_snapshot("octo/demo", labeled_snap.clone(), "\"iss-55-v2\"");

    assert_eq!(
        reconciler
            .reconcile_issue("octo/demo", 55, None, dt("2026-12-11T10:06:00Z"))
            .await
            .unwrap(),
        None
    );
    assert!(
        store
            .get_issue_lifecycle("octo/demo", 55)
            .await
            .unwrap()
            .is_none()
    );

    // Direct reconcile_issue with a prefetched backlog snapshot also purges a pre-seeded row.
    store
        .upsert_issue_lifecycle(&pre_seeded_backlog_lifecycle("octo/demo", 55))
        .await
        .unwrap();
    assert_eq!(
        reconciler
            .reconcile_issue(
                "octo/demo",
                55,
                Some(&labeled_snap),
                dt("2026-12-11T10:07:00Z")
            )
            .await
            .unwrap(),
        None
    );
    assert!(
        store
            .get_issue_lifecycle("octo/demo", 55)
            .await
            .unwrap()
            .is_none()
    );

    // Repeat direct call hitting 304 Not Modified on an excluded backlog issue also purges
    // any lingering stale row.
    store
        .upsert_issue_lifecycle(&pre_seeded_backlog_lifecycle("octo/demo", 55))
        .await
        .unwrap();
    assert_eq!(
        reconciler
            .reconcile_issue("octo/demo", 55, None, dt("2026-12-11T10:08:00Z"))
            .await
            .unwrap(),
        None
    );
    assert!(
        store
            .get_issue_lifecycle("octo/demo", 55)
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
fn human_merge_completion_requires_matching_github_closure_on_replay() {
    use super::milestones::{build_human_merge_reconciled_events, issue_snapshot_events};

    let mut lifecycle = pre_seeded_backlog_lifecycle("octo/demo", 45);
    let merged_at = lifecycle.merged_at.unwrap();
    lifecycle.handoff_at = Some(merged_at - ChronoDuration::minutes(10));
    lifecycle.closed_at = Some(merged_at + ChronoDuration::minutes(1));
    let build = |runner: &[LogRecord], closed_at| {
        let snapshot = GitHubIssueSnapshot {
            state: "closed".into(),
            closed_at: Some(closed_at),
            state_reason: Some("completed".into()),
            ..open_snapshot(45)
        };
        build_human_merge_reconciled_events(
            DEFAULT_RECONCILER_AGENT,
            &lifecycle,
            runner,
            &issue_snapshot_events(&lifecycle.repo, 45, &snapshot),
        )
    };
    let mut records = build(&[], merged_at);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].event, events::PR_MERGED_RECONCILED);
    let closed_at = lifecycle.closed_at.unwrap();
    let completion = build(&records, closed_at);
    assert_eq!(completion.len(), 1);
    assert_eq!(completion[0].event, events::ISSUE_COMPLETED_RECONCILED);
    assert_eq!(completion[0].fields["state_reason"], "completed");
    records.extend(completion);
    assert_eq!(build(&records, closed_at), Vec::<LogRecord>::new());
}

#[test]
fn repaired_history_only_invalidates_cached_milestones_before_coverage_boundary() {
    let repo = "octo/demo";
    let before = dt("2026-12-11T10:00:00Z");
    let mut previous = pre_seeded_backlog_lifecycle(repo, 45);
    previous.triage_completed_at = Some(before - ChronoDuration::minutes(1));
    previous.closed_at = Some(before);
    let replay = |coverage_before| {
        materialize_issue_projection(
            repo,
            45,
            &previous.issue_trace_id,
            IssueEvidence {
                existing: Some(&previous),
                coverage_before,
                ..Default::default()
            },
            before + ChronoDuration::hours(1),
        )
        .0
    };
    let unchanged = replay(None);
    assert_eq!(unchanged.triage_completed_at, previous.triage_completed_at);
    let repaired = replay(Some(before));
    assert_eq!(repaired.triage_completed_at, None);
    assert_eq!(repaired.closed_at, Some(before));
    assert_eq!(repaired.status, IssueLifecycleStatus::Closed);
    assert_eq!(
        replay(Some(before + ChronoDuration::seconds(1))).closed_at,
        None
    );
}

#[test]
fn materialize_issue_lifecycle_derives_updated_at_from_actual_activity_not_reconciliation_now() {
    let created = dt("2026-12-10T08:00:00Z");
    let claimed = dt("2026-12-10T09:00:00Z");
    let merged = dt("2026-12-10T10:30:00Z");
    let later_now = dt("2026-12-13T18:00:00Z");
    let much_later_now = dt("2026-12-14T22:00:00Z");

    let corr = CorrelationContext {
        agent: "octo-agent-alejandro[bot]".to_string(),
        repo: "octo/demo".to_string(),
        run_id: "run-318".to_string(),
        stage: Some(StageId::from(Stage::Implementation)),
        issue_number: Some(318),
        pr_number: Some(400),
        ..Default::default()
    };
    let runner_events = vec![LogRecord::new(
        LogLevel::Info,
        events::WORK_CLAIMED,
        &corr,
        claimed,
        Map::new(),
    )];
    let pr_snap = GitHubPrSnapshot {
        number: 400,
        state: "closed".to_string(),
        created_at: dt("2026-12-10T10:00:00Z"),
        merged_at: Some(merged),
        closed_at: Some(merged),
        merged_by: Some("octo-agent-alejandro[bot]".to_string()),
        merge_commit_sha: Some("sha-400".to_string()),
        updated_at: merged,
    };
    let issue_snap = GitHubIssueSnapshot {
        number: 318,
        state: "closed".to_string(),
        state_reason: Some("completed".to_string()),
        labels: vec![],
        created_at: created,
        closed_at: Some(merged),
        updated_at: merged,
    };

    let evidence = IssueEvidence {
        runner_events: &runner_events,
        issue_snapshot: Some(&issue_snap),
        pr_snapshot: Some(&pr_snap),
        ..Default::default()
    };
    let (first, _) =
        materialize_issue_projection("octo/demo", 318, "trace-octo-demo-318", evidence, later_now);
    assert_eq!(first.updated_at, merged);
    assert!(first.has_runner_telemetry);
    assert_eq!(first.first_pass_ms, 90 * 60 * 1000);

    // Re-reconciling the unchanged issue at a later `now` must not advance `updated_at`.
    let (second, _) = materialize_issue_projection(
        "octo/demo",
        318,
        "trace-octo-demo-318",
        IssueEvidence {
            existing: Some(&first),
            ..evidence
        },
        much_later_now,
    );
    assert_eq!(second.updated_at, merged);

    // A later reconciled GitHub timeline event advances `updated_at` to that event's timestamp.
    let gh_follow = dt("2026-12-10T11:00:00Z");
    let gh_events = vec![StoredGitHubTimelineEvent {
        repo: "octo/demo".to_string(),
        entity_type: "issue".to_string(),
        entity_number: 318,
        pr_number: Some(400),
        github_event_id: "gh-ev-1".to_string(),
        event_type: "commented".to_string(),
        actor: Some("timfpark".to_string()),
        label_name: None,
        merge_commit_sha: None,
        state_reason: None,
        occurred_at: gh_follow,
    }];
    let (third, _) = materialize_issue_projection(
        "octo/demo",
        318,
        "trace-octo-demo-318",
        IssueEvidence {
            github_events: &gh_events,
            existing: Some(&second),
            ..evidence
        },
        much_later_now,
    );
    assert_eq!(third.updated_at, gh_follow);

    // When no lifecycle or event timestamps exist at all, fall back to `now`.
    let (fallback, _) = materialize_issue_projection(
        "octo/demo",
        999,
        "trace-octo-demo-999",
        IssueEvidence::default(),
        later_now,
    );
    assert_eq!(fallback.updated_at, later_now);
}

#[tokio::test]
async fn purges_backlog_issue_participants_stops_active_polling_and_hides_from_agent_analytics() {
    use crate::agents::AgentAnalyticsService;
    use fabrica_core::telemetry_api::{AgentIssueRole, IssueParticipantRecord};

    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    let backlog_snap = GitHubIssueSnapshot {
        number: 1,
        state: "open".to_string(),
        state_reason: None,
        labels: vec!["fabrica:backlog".to_string()],
        created_at: dt("2026-12-01T00:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };
    let work_snap = GitHubIssueSnapshot {
        number: 42,
        state: "open".to_string(),
        state_reason: None,
        labels: vec![],
        created_at: dt("2026-12-11T09:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };

    client.set_issue_snapshot("octo/demo", backlog_snap, "\"backlog-v1\"");
    client.set_issue_snapshot("octo/demo", work_snap, "\"iss-42-v1\"");
    client.set_timeline("octo/demo", 42, vec![], "\"tl-42\"");

    // Seed both issue_lifecycles and issue_participants for backlog issue #1 and active #42.
    store
        .upsert_issue_lifecycle(&pre_seeded_backlog_lifecycle("octo/demo", 1))
        .await
        .unwrap();
    let mut active_42 = pre_seeded_backlog_lifecycle("octo/demo", 42);
    active_42.status = IssueLifecycleStatus::Open;
    active_42.pr_number = None;
    active_42.pr_opened_at = None;
    active_42.merged_at = None;
    active_42.merged_by = None;
    active_42.lead_time_ms = None;
    store.upsert_issue_lifecycle(&active_42).await.unwrap();

    let backlog_author = IssueParticipantRecord {
        repo: "octo/demo".to_string(),
        issue_number: 1,
        issue_trace_id: compute_issue_trace_id("octo/demo", 1),
        agent: "agent-a[bot]".to_string(),
        role: AgentIssueRole::Author,
        first_seen_at: dt("2026-12-11T09:30:00Z"),
        last_seen_at: dt("2026-12-11T09:45:00Z"),
    };
    let backlog_reviewer = IssueParticipantRecord {
        repo: "octo/demo".to_string(),
        issue_number: 1,
        issue_trace_id: compute_issue_trace_id("octo/demo", 1),
        agent: "agent-b[bot]".to_string(),
        role: AgentIssueRole::Reviewer,
        first_seen_at: dt("2026-12-11T09:50:00Z"),
        last_seen_at: dt("2026-12-11T09:55:00Z"),
    };
    let work_author = IssueParticipantRecord {
        repo: "octo/demo".to_string(),
        issue_number: 42,
        issue_trace_id: compute_issue_trace_id("octo/demo", 42),
        agent: "agent-a[bot]".to_string(),
        role: AgentIssueRole::Author,
        first_seen_at: dt("2026-12-11T09:30:00Z"),
        last_seen_at: dt("2026-12-11T09:45:00Z"),
    };
    store
        .upsert_issue_participants(&[
            backlog_author.clone(),
            backlog_reviewer.clone(),
            work_author,
        ])
        .await
        .unwrap();

    let analytics = AgentAnalyticsService::new(Arc::clone(&store));
    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    );

    // Before reconciliation, AgentAnalyticsService counts both #1 and #42.
    let before_roster = analytics
        .list_agents(&TimeRangeQuery::default(), dt("2026-12-11T10:00:00Z"))
        .await
        .unwrap();
    let before_agent_a = before_roster
        .agents
        .iter()
        .find(|a| a.agent == "agent-a[bot]")
        .expect("agent-a[bot] in roster");
    assert_eq!(before_agent_a.authored_issues, 2);

    // Pass 1 purges both issue_lifecycles and issue_participants for #1.
    let pass1 = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:01:00Z"))
        .await
        .unwrap();
    assert_eq!(pass1.failed_issues, 0);
    assert_eq!(pass1.issues_reconciled, 1);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);
    assert!(
        store
            .get_issue_lifecycle("octo/demo", 1)
            .await
            .unwrap()
            .is_none()
    );
    let remaining_participants = store
        .list_issue_participants(&TimeRangeQuery::default(), None)
        .await
        .unwrap();
    assert!(remaining_participants.iter().all(|p| p.issue_number != 1));
    assert!(remaining_participants.iter().any(|p| p.issue_number == 42));

    // AgentAnalyticsService no longer reports #1 in roster or per-agent activity.
    let after_roster = analytics
        .list_agents(&TimeRangeQuery::default(), dt("2026-12-11T10:01:30Z"))
        .await
        .unwrap();
    let after_agent_a = after_roster
        .agents
        .iter()
        .find(|a| a.agent == "agent-a[bot]")
        .expect("agent-a[bot] in roster");
    assert_eq!(after_agent_a.authored_issues, 1);
    assert!(
        after_roster
            .agents
            .iter()
            .all(|a| a.agent != "agent-b[bot]"),
        "agent-b[bot] had only the excluded backlog issue participant row"
    );

    let activity_a = analytics
        .get_agent_activity(
            "agent-a[bot]",
            &TimeRangeQuery::default(),
            &PaginationQuery::default(),
            dt("2026-12-11T10:01:30Z"),
        )
        .await
        .unwrap();
    assert_eq!(activity_a.totals.authored_issues, 1);
    assert_eq!(activity_a.recent_issues.len(), 1);
    assert_eq!(activity_a.recent_issues[0].issue_number, 42);

    // Pass 2 must not issue any fetch_issue_snapshot calls for #1.
    let pass2 = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:02:00Z"))
        .await
        .unwrap();
    assert_eq!(pass2.failed_issues, 0);
    assert_eq!(pass2.issues_reconciled, 1);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 42), 2);

    // Even if historical reprojection rebuilds issue_participants rows for #1,
    // active polling purges them locally without fetching the GitHub snapshot
    // so AgentAnalyticsService continues to omit the excluded Backlog Issue.
    store
        .upsert_issue_participants(&[backlog_author, backlog_reviewer])
        .await
        .unwrap();
    let pass3 = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:03:00Z"))
        .await
        .unwrap();
    assert_eq!(pass3.failed_issues, 0);
    assert_eq!(pass3.issues_reconciled, 1);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 42), 3);

    let post_reproject_participants = store
        .list_issue_participants(&TimeRangeQuery::default(), None)
        .await
        .unwrap();
    assert!(
        post_reproject_participants
            .iter()
            .all(|p| p.issue_number != 1)
    );
    assert!(
        post_reproject_participants
            .iter()
            .any(|p| p.issue_number == 42)
    );

    let post_reproject_roster = analytics
        .list_agents(&TimeRangeQuery::default(), dt("2026-12-11T10:03:30Z"))
        .await
        .unwrap();
    let post_reproject_agent_a = post_reproject_roster
        .agents
        .iter()
        .find(|a| a.agent == "agent-a[bot]")
        .expect("agent-a[bot] in roster");
    assert_eq!(post_reproject_agent_a.authored_issues, 1);
    assert!(
        post_reproject_roster
            .agents
            .iter()
            .all(|a| a.agent != "agent-b[bot]"),
        "agent-b[bot] had only the re-projected excluded backlog issue participant row"
    );

    let post_reproject_activity_a = analytics
        .get_agent_activity(
            "agent-a[bot]",
            &TimeRangeQuery::default(),
            &PaginationQuery::default(),
            dt("2026-12-11T10:03:30Z"),
        )
        .await
        .unwrap();
    assert_eq!(post_reproject_activity_a.totals.authored_issues, 1);
    assert_eq!(post_reproject_activity_a.recent_issues.len(), 1);
    assert_eq!(post_reproject_activity_a.recent_issues[0].issue_number, 42);
}

#[tokio::test]
async fn reconcile_active_issues_retries_excluded_backlog_participant_purge_after_store_error() {
    use fabrica_core::telemetry_api::{AgentIssueRole, IssueParticipantRecord};

    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    let backlog_snap = GitHubIssueSnapshot {
        number: 1,
        state: "open".to_string(),
        state_reason: None,
        labels: vec!["fabrica:backlog".to_string()],
        created_at: dt("2026-12-01T00:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };
    let work_snap = GitHubIssueSnapshot {
        number: 42,
        state: "open".to_string(),
        state_reason: None,
        labels: vec![],
        created_at: dt("2026-12-11T09:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };

    client.set_issue_snapshot("octo/demo", backlog_snap, "\"backlog-v1\"");
    client.set_issue_snapshot("octo/demo", work_snap, "\"iss-42-v1\"");
    client.set_timeline("octo/demo", 42, vec![], "\"tl-42\"");

    store
        .upsert_issue_lifecycle(&pre_seeded_backlog_lifecycle("octo/demo", 1))
        .await
        .unwrap();
    let mut active_42 = pre_seeded_backlog_lifecycle("octo/demo", 42);
    active_42.status = IssueLifecycleStatus::Open;
    active_42.pr_number = None;
    active_42.pr_opened_at = None;
    active_42.merged_at = None;
    active_42.merged_by = None;
    active_42.lead_time_ms = None;
    store.upsert_issue_lifecycle(&active_42).await.unwrap();

    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    );

    // First active pass discovers and excludes backlog issue #1.
    let initial = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:01:00Z"))
        .await
        .unwrap();
    assert_eq!(initial.failed_issues, 0);
    assert_eq!(initial.issues_reconciled, 1);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);

    // Simulate historical reprojection inserting multiple participant rows for #1.
    store
        .upsert_issue_participants(&[
            IssueParticipantRecord {
                repo: "octo/demo".to_string(),
                issue_number: 1,
                issue_trace_id: compute_issue_trace_id("octo/demo", 1),
                agent: "agent-a[bot]".to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: dt("2026-12-11T09:30:00Z"),
                last_seen_at: dt("2026-12-11T09:45:00Z"),
            },
            IssueParticipantRecord {
                repo: "octo/demo".to_string(),
                issue_number: 1,
                issue_trace_id: compute_issue_trace_id("octo/demo", 1),
                agent: "agent-b[bot]".to_string(),
                role: AgentIssueRole::Reviewer,
                first_seen_at: dt("2026-12-11T09:50:00Z"),
                last_seen_at: dt("2026-12-11T09:55:00Z"),
            },
        ])
        .await
        .unwrap();

    // A transient store delete failure is counted once per deduplicated issue without
    // polling GitHub for #1 or aborting reconciliation of active issue #42.
    store.fail_next_lifecycle_delete("transient delete failure");
    let failed_pass = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:02:00Z"))
        .await
        .unwrap();
    assert_eq!(failed_pass.failed_issues, 1);
    assert_eq!(failed_pass.issues_reconciled, 1);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 42), 2);
    let remaining_after_failure = store
        .list_issue_participants(&TimeRangeQuery::default(), None)
        .await
        .unwrap();
    assert_eq!(
        remaining_after_failure
            .iter()
            .filter(|p| p.issue_number == 1)
            .count(),
        2,
        "deduplicated single delete call failed, leaving both participant rows for retry"
    );

    // Subsequent active pass retries the local purge and clears both participant rows.
    let retry_pass = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:03:00Z"))
        .await
        .unwrap();
    assert_eq!(retry_pass.failed_issues, 0);
    assert_eq!(retry_pass.issues_reconciled, 1);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 42), 3);
    let remaining_after_retry = store
        .list_issue_participants(&TimeRangeQuery::default(), None)
        .await
        .unwrap();
    assert_eq!(remaining_after_retry, Vec::new());
}

#[tokio::test]
async fn purges_participant_only_backlog_issue_on_sweep_and_active_reconciliation() {
    use fabrica_core::telemetry_api::{AgentIssueRole, IssueParticipantRecord};

    let store = Arc::new(InMemoryTelemetryStore::new());
    let client = Arc::new(MockGitHubTimelineClient::default());

    let backlog_snap_1 = GitHubIssueSnapshot {
        number: 1,
        state: "open".to_string(),
        state_reason: None,
        labels: vec!["fabrica:backlog".to_string()],
        created_at: dt("2026-12-01T00:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };
    let backlog_snap_2 = GitHubIssueSnapshot {
        number: 2,
        state: "open".to_string(),
        state_reason: None,
        labels: vec!["fabrica:backlog".to_string()],
        created_at: dt("2026-12-01T00:00:00Z"),
        closed_at: None,
        updated_at: dt("2026-12-11T10:00:00Z"),
    };

    client.set_issue_snapshot("octo/demo", backlog_snap_1.clone(), "\"backlog-1-v1\"");
    client.set_issue_snapshot("octo/demo", backlog_snap_2.clone(), "\"backlog-2-v1\"");
    client.set_recent_issues("octo/demo", vec![backlog_snap_1], "\"sweep-p-only\"");

    // Seed only issue_participants (no issue_lifecycles rows) for #1 (via sweep) and #2 (via active).
    store
        .upsert_issue_participants(&[
            IssueParticipantRecord {
                repo: "octo/demo".to_string(),
                issue_number: 1,
                issue_trace_id: compute_issue_trace_id("octo/demo", 1),
                agent: "agent-a[bot]".to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: dt("2026-12-11T09:30:00Z"),
                last_seen_at: dt("2026-12-11T09:45:00Z"),
            },
            IssueParticipantRecord {
                repo: "octo/demo".to_string(),
                issue_number: 2,
                issue_trace_id: compute_issue_trace_id("octo/demo", 2),
                agent: "agent-a[bot]".to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: dt("2026-12-11T09:30:00Z"),
                last_seen_at: dt("2026-12-11T09:45:00Z"),
            },
        ])
        .await
        .unwrap();

    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client),
        ReconcilerConfig::for_repos(["octo/demo"]),
    );

    let sweep = reconciler
        .reconcile_sweep(
            "octo/demo",
            dt("2026-12-11T08:00:00Z"),
            dt("2026-12-11T10:01:00Z"),
        )
        .await
        .unwrap();
    assert_eq!(sweep.failed_issues, 0);

    let active = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:02:00Z"))
        .await
        .unwrap();
    assert_eq!(active.failed_issues, 0);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 0);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 2), 1);

    let remaining = store
        .list_issue_participants(&TimeRangeQuery::default(), None)
        .await
        .unwrap();
    assert_eq!(remaining, Vec::new());

    // Next active pass polls neither #1 nor #2.
    let active2 = reconciler
        .reconcile_active_issues("octo/demo", dt("2026-12-11T10:03:00Z"))
        .await
        .unwrap();
    assert_eq!(active2.failed_issues, 0);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 0);
    assert_eq!(client.issue_snapshot_calls("octo/demo", 2), 1);
}
