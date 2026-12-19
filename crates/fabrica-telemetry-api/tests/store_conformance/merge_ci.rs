use super::*;
use axum::{
    Json, Router,
    extract::{Path, Query},
    routing::get,
};
use fabrica_core::merge_ci::{CiOutcome, CiReadFailure, MergeCi, MergeCiUpdate, MergeKey};
use fabrica_telemetry::{GitHubTimelineReconciler, ReconcilerConfig};
use std::sync::atomic::{AtomicUsize, Ordering};

const REPO: &str = "sample/widget";
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PARENT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[path = "regressions.rs"]
mod regressions;
#[path = "reversals.rs"]
mod reversals;

#[tokio::test]
async fn merge_ci_queues_human_merges_without_handoff() {
    async fn check(store: &dyn TelemetryStore) {
        let at = dt("2025-01-01T10:00:00Z");
        let mut human = make_lifecycle(REPO, 1, IssueLifecycleStatus::Escalated, None, at);
        human.pr_number = Some(7);
        store.upsert_issue_lifecycle(&human).await.unwrap();
        let mut other = make_lifecycle(REPO, 2, IssueLifecycleStatus::Merged, None, at);
        other.workflow = WorkflowId::new("alternate").unwrap();
        store.upsert_issue_lifecycle(&other).await.unwrap();
        assert_eq!(store.due_merge_ci(&[], at).await.unwrap(), []);

        human.status = IssueLifecycleStatus::Merged;
        human.merged_at = Some(at);
        human.merged_by = Some("operator".into());
        store.upsert_issue_lifecycle(&human).await.unwrap();
        let key = MergeKey {
            repo: REPO.into(),
            pr_number: 7,
        };
        assert_eq!(
            store.due_merge_ci(&[], at).await.unwrap(),
            std::slice::from_ref(&key)
        );
        store
            .record_merge_ci(MergeCiUpdate {
                key,
                checked_at: at,
                next_check: None,
                evidence: MergeCi::default(),
            })
            .await
            .unwrap();
        store.upsert_issue_lifecycle(&human).await.unwrap();
        let mut event = make_event(
            "late",
            events::PR_MERGED_RECONCILED,
            REPO,
            "bot",
            at,
            Some(1),
            None,
        );
        event.pr_number = human.pr_number;
        store.ingest_events(&[event]).await.unwrap();
        assert_eq!(store.due_merge_ci(&[], at).await.unwrap(), []);

        let unit = topology_unit(3, at);
        let mut projected = make_lifecycle(&unit.repo, 3, IssueLifecycleStatus::Merged, None, at);
        projected.has_runner_telemetry = true;
        projected.pr_number = Some(8);
        store
            .replace_unit_topology_projection(&unit, Some(&projected))
            .await
            .unwrap();
        assert_eq!(
            store.due_merge_ci(&[], at).await.unwrap(),
            [MergeKey {
                repo: unit.repo,
                pr_number: 8
            }]
        );
    }
    check(&InMemoryTelemetryStore::default()).await;
    check(&SqliteTelemetryStore::open_in_memory().unwrap()).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        check(&env.store).await;
        env.teardown().await;
    }
}

#[tokio::test]
async fn merge_ci_replay_and_late_attempts() {
    exercise(Arc::new(InMemoryTelemetryStore::default())).await;
    exercise(Arc::new(SqliteTelemetryStore::open_in_memory().unwrap())).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        exercise(Arc::new(env.store.clone())).await;
        env.teardown().await;
    }
}

async fn exercise(store: Arc<dyn TelemetryStore>) {
    let start = dt("2025-01-01T10:00:00Z");
    let key = MergeKey {
        repo: REPO.into(),
        pr_number: 7,
    };
    let mut merged = make_event("auto", events::PR_MERGED, REPO, "bot", start, Some(1), None);
    merged.pr_number = Some(7);
    merged.merge_commit_sha = Some(SHA.into());
    let mut human = merged.clone();
    human.event_id = "human".into();
    human.event = events::PR_MERGED_RECONCILED.into();
    let mut other = human.clone();
    other.event_id = "other".into();
    other.repo = "sample/other".into();
    let records = [merged, human, other];
    store.ingest_events(&records).await.unwrap();
    store.ingest_events(&records).await.unwrap();
    assert_eq!(store.due_merge_ci(&[], start).await.unwrap().len(), 2);
    let phase = Arc::new(AtomicUsize::new(0));
    let (client, server) = serve_timeline(fixture(phase.clone(), start)).await;
    for (i, outcome) in [
        CiOutcome::Missing,
        CiOutcome::Pending,
        CiOutcome::Failed,
        CiOutcome::Failed,
        CiOutcome::Failed,
        CiOutcome::Cancelled,
        CiOutcome::Passed,
    ]
    .into_iter()
    .enumerate()
    {
        phase.store(i, Ordering::SeqCst);
        let now = start + Duration::hours([1, 2, 3, 24, 192, 360, 528][i]);
        let worker = GitHubTimelineReconciler::new(
            store.clone(),
            client.clone(),
            ReconcilerConfig::for_repos([REPO]),
        );
        worker.reconcile_merge_ci(now).await.unwrap();
        let evidence = store.merge_ci(&key).await.unwrap().unwrap();
        let identity = evidence.delivery.as_ref().unwrap();
        assert_eq!(identity.default_branch, "stable");
        assert_eq!(identity.sha, SHA);
        assert_eq!(identity.first_parent, PARENT);
        assert_eq!(evidence.outcome(), outcome);
        if matches!(i, 3 | 4) {
            assert!(evidence.recovered());
            assert_eq!(evidence.jobs.len(), 4);
            assert_eq!(evidence.jobs[0].attempt, 1);
            assert!(evidence.measured_at(now));
        }
        assert_eq!(store.due_merge_ci(&[REPO.into()], now).await.unwrap(), []);
        assert_eq!(store.due_merge_ci(&[], now).await.unwrap().len(), 1);
    }
    let last = store.merge_ci(&key).await.unwrap().unwrap();
    store
        .record_merge_ci(MergeCiUpdate {
            key: key.clone(),
            checked_at: start,
            next_check: None,
            evidence: MergeCi::default(),
        })
        .await
        .unwrap();
    assert_eq!(store.merge_ci(&key).await.unwrap(), Some(last.clone()));
    phase.store(7, Ordering::SeqCst);
    let worker =
        GitHubTimelineReconciler::new(store.clone(), client, ReconcilerConfig::for_repos([REPO]));
    worker
        .reconcile_merge_ci(start + Duration::days(30))
        .await
        .unwrap();
    let incomplete = store.merge_ci(&key).await.unwrap().unwrap();
    assert_eq!(incomplete.outcome(), CiOutcome::Incomplete);
    assert_eq!(incomplete.jobs, last.jobs);
    assert_eq!(incomplete.read_failure, Some(CiReadFailure::Unavailable));
    phase.store(8, Ordering::SeqCst);
    worker
        .reconcile_merge_ci(start + Duration::days(31))
        .await
        .unwrap();
    let batch = store.merge_ci(&key).await.unwrap().unwrap();
    assert_eq!(batch.outcome(), CiOutcome::Incomplete);
    assert!(batch.delivery.is_none());
    assert!(batch.run.is_none());
    server.abort();
}

#[tokio::test]
async fn merge_ci_upgrade_and_restart() {
    const OLD_EVENTS: &str = "
        INSERT INTO telemetry_events (event_id, telemetry_schema_version, ts, level, event, agent,
            repo, run_id, pr_number, workflow, fields_json)
        VALUES ('a',1,'2025-01-01T00:00:00Z','info','pr.merged','bot','sample/widget','r',7,'feature_delivery','{}'),
               ('b',1,'2025-01-01T00:00:00Z','info','pr.merged_reconciled','bot','sample/widget','r',7,'feature_delivery','{}'),
               ('c',1,'2025-01-01T00:00:00Z','info','pr.merged','bot','sample/widget','r',8,'other','{}'),
               ('d',1,'2025-01-01T00:00:00Z','info','pr.handoff_human_merge','bot','sample/widget','r',9,'feature_delivery','{}');
        INSERT INTO issue_lifecycles (repo, issue_number, issue_trace_id, pr_number, workflow, status, updated_at,
            pre_claim_triage_wait_ms, pre_claim_backlog_wait_ms, active_agent_execution_ms, remote_ci_wait_ms,
            peer_review_queue_wait_ms, human_wait_ms, unattributed_gap_ms, rework_ms, rework_rounds,
            review_rounds, escalation_count, total_ai_credits, total_input_tokens, total_output_tokens)
        VALUES ('sample/widget',1,'a',7,'feature_delivery','merged','2025-01-01T00:00:00Z',0,0,0,0,0,0,0,0,0,0,0,0,0,0),
               ('sample/widget',2,'b',6,'feature_delivery','merged','2025-01-01T00:00:00Z',0,0,0,0,0,0,0,0,0,0,0,0,0,0),
               ('sample/widget',3,'c',8,'other','merged','2025-01-01T00:00:00Z',0,0,0,0,0,0,0,0,0,0,0,0,0,0),
               ('sample/widget',4,'d',9,'feature_delivery','closed','2025-01-01T00:00:00Z',0,0,0,0,0,0,0,0,0,0,0,0,0,0);";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ci.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        init_sqlite_schema(&conn, 15);
        conn.execute_batch(OLD_EVENTS).unwrap();
    }
    let key = MergeKey {
        repo: REPO.into(),
        pr_number: 7,
    };
    let at = dt("2025-01-02T10:00:00Z");
    let human = MergeKey {
        repo: REPO.into(),
        pr_number: 6,
    };
    let before = SqliteTelemetryStore::open(&path).unwrap();
    assert_eq!(
        before.due_merge_ci(&[], at).await.unwrap(),
        [key.clone(), human.clone()]
    );
    before
        .record_merge_ci(MergeCiUpdate {
            key: key.clone(),
            checked_at: at,
            next_check: Some(at + Duration::hours(1)),
            evidence: MergeCi::default(),
        })
        .await
        .unwrap();
    drop(before);
    let after = SqliteTelemetryStore::open(&path).unwrap();
    assert_eq!(
        after.due_merge_ci(&[], at).await.unwrap(),
        std::slice::from_ref(&human)
    );
    assert_eq!(
        after
            .due_merge_ci(&[], at + Duration::hours(1))
            .await
            .unwrap(),
        [human.clone(), key.clone()]
    );
    if let Some(env) = IsolatedPostgresSchema::empty(1).await {
        init_postgres_schema(env.store.pool(), 15).await;
        env.store.pool().execute(OLD_EVENTS).await.unwrap();
        env.store.migrate().await.unwrap();
        assert_eq!(env.store.due_merge_ci(&[], at).await.unwrap(), [key, human]);
        env.teardown().await;
    }
}

#[tokio::test]
async fn merge_ci_throttle_aborts_batch_and_defers_retry() {
    use axum::http::StatusCode;
    let store = Arc::new(SqliteTelemetryStore::open_in_memory().unwrap());
    let at = dt("2025-01-01T10:00:00Z");
    let records: Vec<_> = (1..=10)
        .map(|n| {
            let mut record = make_event(
                &format!("merge-{n}"),
                events::PR_MERGED,
                REPO,
                "bot",
                at,
                None,
                None,
            );
            record.pr_number = Some(n);
            record
        })
        .collect();
    store.ingest_events(&records).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let (client, server) = serve_timeline(Router::new().route(
        "/repos/sample/widget/pulls/{pr}",
        get(move || {
            let i = counter.fetch_add(1, Ordering::SeqCst);
            async move {
                if i == 0 {
                    StatusCode::TOO_MANY_REQUESTS
                } else {
                    StatusCode::FORBIDDEN
                }
            }
        }),
    ))
    .await;
    let worker = GitHubTimelineReconciler::new(store.clone(), client, ReconcilerConfig::default());
    for failure in [CiReadFailure::RateLimited, CiReadFailure::Permission] {
        let due = store.due_merge_ci(&[], at).await.unwrap();
        assert_eq!(due.len(), 4);
        worker.reconcile_merge_ci(at).await.unwrap();
        assert_eq!(
            store.merge_ci(&due[0]).await.unwrap().unwrap().read_failure,
            Some(failure)
        );
        assert!(!store.due_merge_ci(&[], at).await.unwrap().contains(&due[0]));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    server.abort();
}

fn fixture(phase: Arc<AtomicUsize>, start: DateTime<Utc>) -> Router {
    let runs = phase.clone();
    let association = phase.clone();
    Router::new()
        .route("/repos/sample/widget/pulls/7", get(move || async move {
            Json(json!({"number":7,"merged":true,"merged_at":start,"merge_commit_sha":SHA,
                "merged_by":{"login":"merger"},"base":{"ref":"stable","repo":{"full_name":REPO,"default_branch":"stable"}}}))
        }))
        .route("/repos/sample/widget/commits/{sha}/pulls", get(move |Path(sha):Path<String>| {
            assert_eq!(sha, SHA);
            let batch = association.load(Ordering::SeqCst) == 8;
            async move {
                if batch { Json(json!([{"number":7},{"number":8}])) }
                else { Json(json!([{"number":7}])) }
            }
        }))
        .route("/repos/sample/widget/git/commits/{sha}", get(|Path(sha):Path<String>| async move {
            Json(json!({"sha":sha,"parents":[{"sha":PARENT}]}))
        }))
        .route("/repos/sample/widget/actions/runs", get(move |Query(query): Query<BTreeMap<String,String>>| {
            assert_eq!(query["branch"], "stable");
            assert_eq!(query["head_sha"], SHA);
            assert_eq!(query["event"], "push");
            let i = runs.load(Ordering::SeqCst);
            async move {
                let run = |id, event: &str, branch, sha| json!({"id":id,"workflow_id":9,"run_attempt":if matches!(i,3|4){2}else{1},
                    "path":".github/workflows/ci.yml","event":event,"head_sha":sha,"head_branch":branch,
                    "repository":{"full_name":REPO},"created_at":start,"status":if i==1 && id==5 {"in_progress"}else{"completed"},
                    "conclusion":match (id,i) {(5,1)=>None,(5,2)=>Some("failure"),(5,5)=>Some("cancelled"),_=>Some("success")}});
                let mut items = vec![run(1,"pull_request","stable",SHA),run(2,"merge_group","stable",SHA),
                    run(3,"push","main",SHA),run(4,"push","stable",PARENT),
                    run(9,"pull_request","feature-a",PARENT),run(10,"pull_request","feature-b",SHA)];
                if i != 0 { items.push(run(5,"push","stable",SHA)); }
                if i == 7 { items.push(run(6,"push","stable",SHA)); }
                Json(json!({"total_count":items.len(),"workflow_runs":items}))
            }
        }))
        .route("/repos/sample/widget/actions/runs/5/attempts/{attempt}/jobs", get(move |Path(attempt):Path<u32>| {
            let i = phase.load(Ordering::SeqCst);
            async move {
                let conclusion = match i {
                    1 => None,
                    2..=4 if attempt == 1 => Some("failure"),
                    5 => Some("cancelled"),
                    _ => Some("success"),
                };
                let jobs = [1,2].map(|n| json!({"id":attempt*10+n,"name":format!("build ({n})"),
                    "head_sha":SHA,"run_id":5,"run_attempt":attempt,"conclusion":conclusion,
                    "status":if i==1{"in_progress"}else{"completed"},
                    "completed_at":conclusion.map(|_|start + Duration::minutes(i64::from(attempt)))}));
                Json(json!({"total_count":2,"jobs":jobs}))
            }
        }))
}
