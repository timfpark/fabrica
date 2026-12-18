use super::{
    InMemoryTelemetryStore, IsolatedPostgresSchema, PostgresTelemetryStore, SqliteTelemetryStore,
    TelemetryStore, dt, init_postgres_schema, init_sqlite_schema,
};
use chrono::Duration;
use fabrica_core::telemetry_api::{
    ConditionalResponse, GitHubSweepCheckpoint, GitHubTimelineBatch, GitHubTimelineClient,
    GitHubTimelineCoverage, GitHubTimelineTarget, IssueLifecycleStatus, StoredGitHubTimelineEvent,
};
use fabrica_core::webhook::{WebhookDelivery, WebhookDeliveryKey, WebhookInsert};
use fabrica_telemetry::webhook::normalize_webhook;
use serde_json::{Value, json};
use sqlx_core::{column::Column, executor::Executor, row::Row};
use sqlx_postgres::PgPoolOptions;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq)]
enum StopAfter {
    Facts,
    Publication,
    Completion,
}

struct InterruptedStore {
    inner: Arc<dyn TelemetryStore>,
    stop: StopAfter,
    reached: tokio::sync::Notify,
}

impl TelemetryStore for InterruptedStore {
    fabrica_core::delegate_telemetry_store!(
        self => self.inner, except: [upsert_github_timeline_events, complete_webhook]
    );

    fn upsert_github_timeline_events<'a>(
        &'a self,
        events: &'a [StoredGitHubTimelineEvent],
    ) -> super::BoxFuture<'a, Result<usize, super::TelemetryStoreError>> {
        Box::pin(async move {
            let count = self.inner.upsert_github_timeline_events(events).await?;
            if self.stop == StopAfter::Facts {
                self.reached.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(count)
        })
    }

    fn complete_webhook(
        &self,
        key: WebhookDeliveryKey,
        attempted_at: chrono::DateTime<chrono::Utc>,
        completed_at: chrono::DateTime<chrono::Utc>,
    ) -> super::BoxFuture<'_, Result<(), super::TelemetryStoreError>> {
        Box::pin(async move {
            if self.stop == StopAfter::Publication {
                self.reached.notify_one();
                std::future::pending::<()>().await;
            }
            self.inner
                .complete_webhook(key, attempted_at, completed_at)
                .await?;
            self.reached.notify_one();
            Ok(())
        })
    }
}

async fn restart_worker<S: TelemetryStore + 'static>(open: impl AsyncFn() -> Arc<S>) {
    use super::events::{ISSUE_COMPLETED_RECONCILED, PR_HANDOFF_HUMAN_MERGE, PR_MERGED_RECONCILED};
    use axum::{Json, Router, routing::get};
    use fabrica_telemetry::{GitHubTimelineReconciler, ReconcilerConfig};
    let (client, server) = super::serve_timeline(Router::new().route(
        "/repos/other/widget/issues",
        get(|| async { Json(json!([])) }),
    ))
    .await;
    let repo = "sample/widget";
    let item = merged_delivery();
    let at = item.received_at;
    let mut handoff = super::make_event(
        "handoff",
        PR_HANDOFF_HUMAN_MERGE,
        repo,
        "agent",
        at - Duration::minutes(3),
        Some(5),
        None,
    );
    handoff.pr_number = Some(105);
    let store = open().await;
    store.ingest_events(&[handoff]).await.unwrap();
    store
        .upsert_github_timeline_events(&[StoredGitHubTimelineEvent {
            github_event_id: "99".into(),
            occurred_at: at + Duration::seconds(1),
            ..transition("closed", false, 1)
        }])
        .await
        .unwrap();
    store.insert_webhook(item.clone()).await.unwrap();
    drop(store); // Crash between commit and notification.

    let hub = super::TelemetryEventHub::new();
    let mut updates = hub.subscribe();
    for (index, stop) in [
        StopAfter::Facts,
        StopAfter::Publication,
        StopAfter::Completion,
    ]
    .into_iter()
    .enumerate()
    {
        let store = Arc::new(InterruptedStore {
            inner: open().await,
            stop,
            reached: tokio::sync::Notify::new(),
        });
        let worker = Arc::new(
            GitHubTimelineReconciler::new(
                store.clone(),
                client.clone(),
                ReconcilerConfig::for_repos(["other/widget"]),
            )
            .with_event_hub(hub.clone()),
        );
        let (tx, rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(worker.run_until_shutdown(rx));
        tokio::time::timeout(std::time::Duration::from_secs(5), store.reached.notified())
            .await
            .unwrap();
        tx.send(true).unwrap();
        task.await.unwrap();
        let rows = store
            .pending_webhooks(chrono::Utc::now() + Duration::minutes(1), 10)
            .await
            .unwrap();
        if stop == StopAfter::Completion {
            assert_eq!(rows, []);
        } else {
            assert_eq!(rows[0].delivery, item);
            assert_eq!(rows[0].attempts as usize, index + 1);
        }
        assert_eq!(
            store.timeline_repair_batch(None, 1).await.unwrap(),
            [(repo.into(), GitHubTimelineTarget::Pr(105))]
        );
        let lc = store.get_issue_lifecycle(repo, 5).await.unwrap();
        if stop == StopAfter::Facts {
            assert!(lc.is_none());
        } else {
            assert_eq!(lc.unwrap().merged_at, Some(at));
        }
    }
    let store = open().await;
    assert_eq!(
        store.insert_webhook(item).await.unwrap(),
        WebhookInsert::Duplicate
    );
    let rows = store
        .get_issue_events(repo, &super::compute_issue_trace_id(repo, 5))
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    let mut published = Vec::new();
    let mut lifecycles = 0;
    while let Ok(event) = updates.try_recv() {
        match event {
            super::StreamNotification::TelemetryEvent(ev) => published.push(ev.record.event),
            super::StreamNotification::LifecycleUpdated { .. } => lifecycles += 1,
            _ => {}
        }
    }
    assert_eq!(lifecycles, 2);
    assert_eq!(
        published,
        [PR_MERGED_RECONCILED, ISSUE_COMPLETED_RECONCILED]
    );
    for name in published {
        assert_eq!(
            rows.iter().filter(|row| row.record.event == name).count(),
            1
        );
    }
    server.abort();
}

async fn repair_queue(store: &dyn TelemetryStore) {
    let repo = "sample/widget";
    let pr = GitHubTimelineTarget::Pr(105);
    let issue = GitHubTimelineTarget::Issue(5);
    store
        .upsert_github_timeline_events(&[transition("closed", true, 1)])
        .await
        .unwrap();
    store.set_timeline_repair(repo, issue, true).await.unwrap();
    let first = store.timeline_repair_batch(None, 1).await.unwrap();
    assert_eq!(first, [(repo.into(), issue)]);
    store
        .apply_github_timeline(complete(pr, Vec::new()))
        .await
        .unwrap();
    assert_eq!(
        store
            .timeline_repair_batch(first.last().cloned(), 1)
            .await
            .unwrap(),
        [(repo.into(), pr)]
    );
    store.set_timeline_repair(repo, pr, false).await.unwrap();
    assert_eq!(store.timeline_repair_batch(None, 2).await.unwrap(), first);
}

#[tokio::test]
async fn webhook_worker_restarts_after_commit_facts_and_publication() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker.db");
    restart_worker(async || Arc::new(SqliteTelemetryStore::open(&path).unwrap())).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        let opts = (*env.admin_pool.connect_options())
            .clone()
            .options([("search_path", &env.schema_name)]);
        restart_worker(async || {
            Arc::new(PostgresTelemetryStore::from_pool(
                PgPoolOptions::new()
                    .connect_with(opts.clone())
                    .await
                    .unwrap(),
            ))
        })
        .await;
        env.teardown().await;
    }
}

#[tokio::test]
async fn missed_delivery_backfills_across_failed_middle_page_and_restart() {
    use axum::{
        Json, Router, extract::Query, http::StatusCode, response::IntoResponse, routing::get,
    };
    use fabrica_telemetry::{GitHubTimelineReconciler, ReconcilerConfig};
    use std::{collections::BTreeMap, sync::Mutex};

    let repo = "sample/widget";
    let start = dt("2026-12-11T10:00:00Z");
    let merged = start + Duration::minutes(2);
    let closed = merged + Duration::minutes(1);
    let boundary = start - Duration::seconds(30);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let list = move |Query(params): Query<BTreeMap<String, String>>| {
        let seen = seen.clone();
        async move {
            let page = params
                .get("page")
                .map_or(1, |p| p.parse::<usize>().unwrap());
            let since = dt(&params["since"]);
            let mut calls = seen.lock().unwrap();
            calls.push((since, page));
            if since != boundary {
                return Json(json!([])).into_response();
            }
            if page == 2 && calls.len() == 3 {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            if page < 3 {
                let link = format!("</repositories/31/issues?page={}>; rel=\"next\"", page + 1);
                let pr = json!({"number":100 + page,"state":"open","created_at":start,
                        "updated_at":closed,"pull_request":{}});
                return ([("link", link)], Json(json!([pr]))).into_response();
            }
            Json(json!([{"number":5,"state":"closed","created_at":start,
                    "closed_at":closed,"updated_at":closed}]))
            .into_response()
        }
    };
    let app = Router::new()
        .route("/repos/sample/widget/issues", get(list))
        .route("/repos/sample/widget/issues/5/timeline", get(|| async { Json(json!([])) }))
        .route("/repos/sample/widget/pulls/105", get(move || async move {
            Json(json!({"number":105,"state":"closed","created_at":start,
                "merged_at":merged,"closed_at":merged,"updated_at":merged,"merged_by":{"login":"maintainer"}}))
        }));
    let (client, server) = super::serve_timeline(app).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("backfill.db");
    let open = || Arc::new(SqliteTelemetryStore::open(&path).unwrap());
    let worker = |store| {
        GitHubTimelineReconciler::new(store, client.clone(), ReconcilerConfig::for_repos([repo]))
    };
    let mut handoff = super::make_event(
        "handoff",
        super::events::PR_HANDOFF_HUMAN_MERGE,
        repo,
        "agent",
        start,
        Some(5),
        None,
    );
    handoff.pr_number = Some(105);
    let later = start + Duration::hours(3);
    {
        let store = open();
        store.ingest_events(&[handoff.clone()]).await.unwrap();
        let r = worker(store);
        r.reconcile_sweep(repo, start - Duration::hours(1), start)
            .await
            .unwrap();
        assert!(r.reconcile_sweep(repo, boundary, later).await.is_err());
        assert_eq!(r.repo_sync_statuses()[0].last_synced_at, Some(start));
    }
    let store = open();
    let r = worker(store.clone());
    let recovered = later + Duration::minutes(5);
    let pass = r
        .reconcile_sweep(repo, recovered - Duration::hours(1), recovered)
        .await
        .unwrap();
    assert_eq!(pass.emitted_reconciled_events, 2);
    assert_eq!(
        requests.lock().unwrap()[1..],
        [
            (boundary, 1),
            (boundary, 2),
            (boundary, 1),
            (boundary, 2),
            (boundary, 3)
        ]
    );
    let continuous = Arc::new(SqliteTelemetryStore::open_in_memory().unwrap());
    continuous.ingest_events(&[handoff]).await.unwrap();
    worker(continuous.clone())
        .reconcile_sweep(repo, boundary, start + Duration::minutes(5))
        .await
        .unwrap();
    let expected = continuous
        .get_issue_lifecycle(repo, 5)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(expected.merged_at, Some(merged));
    assert_eq!(expected.closed_at, Some(closed));
    assert_eq!(
        store.get_issue_lifecycle(repo, 5).await.unwrap().unwrap(),
        expected
    );
    let rows = store
        .get_issue_events(repo, &expected.issue_trace_id)
        .await
        .unwrap();
    for event in [
        super::events::PR_MERGED_RECONCILED,
        super::events::ISSUE_COMPLETED_RECONCILED,
    ] {
        assert_eq!(
            rows.iter().filter(|row| row.record.event == event).count(),
            1
        );
    }
    server.abort();
}

fn merged_delivery() -> WebhookDelivery {
    let mut item = delivery();
    let at = item.received_at;
    item.receipt = normalize_webhook(
        "pull_request",
        &serde_json::to_vec(&json!({
            "installation":{"id":21}, "repository":{"id":31,"full_name":"sample/widget"},
            "action":"closed","pull_request":{"number":105,"closed_at":at,"merged":true,
            "merged_at":at,"merged_by":{"login":"maintainer"},"merge_commit_sha":"a".repeat(40)}
        }))
        .unwrap(),
    )
    .unwrap()
    .unwrap();
    item
}

#[tokio::test]
async fn webhook_projection_joins_runner_and_verified_links_across_stores() {
    use fabrica_telemetry::{GitHubTimelineReconciler, ReconcilerConfig};
    let (client, server) = super::serve_timeline(axum::Router::new()).await;
    let postgres = IsolatedPostgresSchema::setup().await;
    let mut stores: Vec<Arc<dyn TelemetryStore>> = vec![
        Arc::new(InMemoryTelemetryStore::default()),
        Arc::new(SqliteTelemetryStore::open_in_memory().unwrap()),
    ];
    if let Some(env) = &postgres {
        stores.push(Arc::new(env.store.clone()));
    }
    let item = merged_delivery();
    let repo = "sample/widget";
    let at = item.received_at;
    for store in stores {
        let mut handoff = super::make_event(
            "handoff",
            super::events::PR_HANDOFF_HUMAN_MERGE,
            repo,
            "agent",
            at - Duration::minutes(3),
            Some(5),
            None,
        );
        handoff.pr_number = Some(105);
        store.ingest_events(&[handoff]).await.unwrap();
        let link = StoredGitHubTimelineEvent {
            entity_number: 6,
            github_event_id: "77".into(),
            event_type: "connected".into(),
            pr_number: Some(105),
            ..transition("closed", false, 1)
        };
        store
            .upsert_github_timeline_events(&[
                StoredGitHubTimelineEvent {
                    repo: "other/widget".into(),
                    entity_number: 7,
                    ..link.clone()
                },
                StoredGitHubTimelineEvent {
                    entity_number: 8,
                    event_type: "cross-referenced".into(),
                    ..link.clone()
                },
                link,
            ])
            .await
            .unwrap();
        assert_eq!(
            store.list_pr_issue_candidates(repo, 105).await.unwrap(),
            [5, 6].into()
        );
        let r = GitHubTimelineReconciler::new(
            store.clone(),
            client.clone(),
            ReconcilerConfig::default(),
        );
        let result = r.project_webhook(&item, at).await.unwrap();
        assert_eq!(result.issues.len(), 2);
        for issue in result.issues {
            let n = issue.lifecycle.issue_number;
            assert_eq!(issue.lifecycle.merged_at, Some(at));
            assert_eq!(issue.lifecycle.closed_at, None);
            let rows = store.get_issue_github_timeline(repo, n).await.unwrap();
            let merges: Vec<_> = rows.iter().filter(|e| e.event_type == "merged").collect();
            assert_eq!(merges.len(), 1);
            assert_eq!(
                (merges[0].entity_type.as_str(), merges[0].entity_number),
                ("issue", n)
            );
            assert_eq!(issue.emitted_reconciled_events.len(), usize::from(n == 5));
        }
    }
    server.abort();
    if let Some(env) = postgres {
        env.teardown().await;
    }
}

fn delivery() -> WebhookDelivery {
    let body = json!({
        "installation":{"id":21}, "repository":{"id":31,"full_name":"sample/widget"},
        "action":"labeled", "sender":{"login":"sender"}, "label":{"name":"ready"},
        "issue":{"number":5,"updated_at":"2026-12-17T01:02:03Z","body":"PRIVATE_TEXT"},
        "signature":"PRIVATE_SIGNATURE","headers":{"authorization":"PRIVATE_HEADER"}
    });
    WebhookDelivery {
        key: WebhookDeliveryKey {
            app_id: 7.try_into().unwrap(),
            delivery_id: Uuid::new_v4(),
        },
        received_at: dt("2026-12-17T01:02:04.123456Z"),
        receipt: normalize_webhook("issues", &serde_json::to_vec(&body).unwrap())
            .unwrap()
            .unwrap(),
    }
}

fn transition(action: &str, pr: bool, id: u128) -> StoredGitHubTimelineEvent {
    let mut item = delivery();
    item.key.delivery_id = Uuid::from_u128(id);
    let mut body = json!({
        "installation":{"id":21}, "repository":{"id":31,"full_name":"sample/widget"},
        "action":action, "sender":{"login":"sender"}, "label":{"name":"needs-human"},
    });
    body[if pr { "pull_request" } else { "issue" }] = json!({
        "number":if pr {105} else {5}, "updated_at":"2020-12-17T01:02:03Z",
        "closed_at":"2020-12-17T01:02:02Z"
    });
    item.receipt = normalize_webhook(
        if pr { "pull_request" } else { "issues" },
        &serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
    .unwrap();
    item.provisional_timeline_events().pop().unwrap()
}

fn complete(
    target: GitHubTimelineTarget,
    events: Vec<StoredGitHubTimelineEvent>,
) -> GitHubTimelineBatch {
    GitHubTimelineBatch {
        coverage: Some(GitHubTimelineCoverage {
            repo: "sample/widget".into(),
            target,
            before: dt("2020-12-17T01:02:04Z"),
        }),
        events,
        ..Default::default()
    }
}

async fn repair(store: &dyn TelemetryStore, issue: &GitHubTimelineBatch, pr: &GitHubTimelineBatch) {
    use GitHubTimelineTarget::{Issue, Pr};
    let repo = "sample/widget";
    let at = dt("2020-12-17T01:02:00Z");
    let mut trigger = super::make_event(
        "blocked",
        super::events::ESCALATION_TRIGGERED,
        repo,
        "agent",
        at,
        Some(5),
        None,
    );
    trigger.pr_number = Some(105);
    trigger.fields.insert("label".into(), json!("needs-human"));
    let reference = InMemoryTelemetryStore::default();
    for db in [store, &reference as &dyn TelemetryStore] {
        db.upsert_fleet_state(&super::make_fleet_state(
            repo,
            "agent",
            "run",
            super::RunnerState::Idle,
            None,
            at,
        ))
        .await
        .unwrap();
        db.ingest_events(std::slice::from_ref(&trigger))
            .await
            .unwrap();
        db.upsert_issue_lifecycle(&super::make_lifecycle(
            repo,
            5,
            IssueLifecycleStatus::Open,
            Some("agent"),
            at,
        ))
        .await
        .unwrap();
    }
    let cycle = [
        transition("labeled", false, 1),
        transition("unlabeled", false, 2),
        transition("labeled", false, 3),
        transition("closed", true, 1),
        transition("reopened", true, 2),
    ];
    assert_eq!(cycle[0].occurred_at, at + Duration::seconds(3));
    assert_eq!(cycle[3].occurred_at, at + Duration::seconds(2));
    let fleet = || store.list_fleet_escalations(Some(repo), None);
    let baseline = fleet().await.unwrap();
    assert_eq!(baseline.len(), 1);
    store
        .upsert_github_timeline_events(&cycle[..1])
        .await
        .unwrap();
    assert_ne!(fleet().await.unwrap(), baseline);
    store
        .apply_github_timeline(complete(Issue(5), vec![]))
        .await
        .unwrap();
    assert_eq!(fleet().await.unwrap(), baseline, "deletion-only refresh");
    let stable = [
        StoredGitHubTimelineEvent {
            github_event_id: "501".into(),
            event_type: "reviewed".into(),
            ..cycle[3].clone()
        },
        StoredGitHubTimelineEvent {
            github_event_id: "snapshot:issue:5:closed".into(),
            entity_type: "issue".into(),
            entity_number: 5,
            pr_number: None,
            ..cycle[3].clone()
        },
    ];
    for db in [store, &reference as &dyn TelemetryStore] {
        db.upsert_github_timeline_events(&stable).await.unwrap();
    }
    store.upsert_github_timeline_events(&cycle).await.unwrap();
    store
        .upsert_github_timeline_events(&[transition("labeled", false, 1)])
        .await
        .unwrap();
    assert_eq!(
        store
            .get_issue_github_timeline(repo, 5)
            .await
            .unwrap()
            .len(),
        7
    );
    let mut mismatched = issue.clone();
    mismatched.coverage = pr.coverage.clone();
    assert!(store.apply_github_timeline(mismatched).await.is_err());
    assert_eq!(
        store.pending_timeline_repairs(repo).await.unwrap(),
        [Issue(5), Pr(105)].into()
    );
    let mut later = transition("closed", true, 3);
    later.occurred_at = pr.coverage.as_ref().unwrap().before;
    let other = StoredGitHubTimelineEvent {
        repo: "other/widget".into(),
        ..cycle[0].clone()
    };
    store
        .upsert_github_timeline_events(&[later.clone(), other.clone()])
        .await
        .unwrap();
    store.apply_github_timeline(issue.clone()).await.unwrap();
    assert_eq!(
        store.pending_timeline_repairs(repo).await.unwrap(),
        [Pr(105)].into()
    );
    assert_eq!(
        store
            .get_issue_github_timeline("other/widget", 5)
            .await
            .unwrap(),
        [other]
    );
    store.apply_github_timeline(pr.clone()).await.unwrap();
    let interim = store.get_issue_github_timeline(repo, 5).await.unwrap();
    assert_eq!(interim.len(), 8);
    assert_eq!(interim.last(), Some(&later));
    assert_eq!(
        store.pending_timeline_repairs(repo).await.unwrap(),
        [Pr(105)].into()
    );
    let mut final_pr = pr.clone();
    final_pr.coverage.as_mut().unwrap().before += Duration::seconds(1);
    final_pr.events.push(StoredGitHubTimelineEvent {
        github_event_id: "105".into(),
        ..later
    });
    for batch in [issue, &final_pr] {
        reference
            .upsert_github_timeline_events(&batch.events)
            .await
            .unwrap();
        store.apply_github_timeline(batch.clone()).await.unwrap();
    }
    assert!(
        store
            .pending_timeline_repairs(repo)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.get_issue_github_timeline(repo, 5).await.unwrap(),
        reference.get_issue_github_timeline(repo, 5).await.unwrap()
    );
    assert_eq!(
        fleet().await.unwrap(),
        reference
            .list_fleet_escalations(Some(repo), None)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn provisional_timeline_repair_conformance() {
    use axum::{Json, Router, routing::get};
    let app = Router::new()
        .route("/repos/sample/widget/issues/5/timeline", get(|| async {
            Json(json!([
                {"id":100, "event":"labeled", "label":{"name":"needs-human"}, "created_at":"2020-12-17T01:02:01Z"},
                {"id":101, "event":"unlabeled", "label":{"name":"needs-human"}, "created_at":"2020-12-17T01:02:01Z"},
                {"id":102, "event":"labeled", "label":{"name":"needs-human"}, "created_at":"2020-12-17T01:02:01Z"}
            ]))
        }))
        .route("/repos/sample/widget/issues/105/timeline", get(|| async {
            Json(json!([
                {"id":100, "event":"closed", "created_at":"2020-12-17T01:02:02Z"},
                {"id":101, "event":"reopened", "created_at":"2020-12-17T01:02:03Z"}
            ]))
        }));
    let (client, server) = super::serve_timeline(app).await;
    let fetch = async |target| {
        let ConditionalResponse::Modified { value, .. } = client
            .fetch_timeline("sample/widget", target, None)
            .await
            .unwrap()
        else {
            panic!("expected complete timeline")
        };
        value
    };
    let issue = fetch(GitHubTimelineTarget::Issue(5)).await;
    let pr = fetch(GitHubTimelineTarget::Pr(105)).await;
    server.abort();
    repair(&InMemoryTelemetryStore::default(), &issue, &pr).await;
    repair(
        &SqliteTelemetryStore::open_in_memory().unwrap(),
        &issue,
        &pr,
    )
    .await;
    if let Some(env) = IsolatedPostgresSchema::empty(1).await {
        init_postgres_schema(env.store.pool(), 11).await;
        env.store.migrate().await.unwrap();
        repair(&env.store, &issue, &pr).await;
        env.teardown().await;
    }
}

#[tokio::test]
async fn provisional_replacement_rolls_back_and_retries_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repair.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    init_sqlite_schema(&conn, 11);
    let store = SqliteTelemetryStore::open(&path).unwrap();
    let closed = transition("closed", true, 1);
    store
        .upsert_github_timeline_events(std::slice::from_ref(&closed))
        .await
        .unwrap();
    let repo = "sample/widget";
    let target = GitHubTimelineTarget::Pr(105);
    let native = StoredGitHubTimelineEvent {
        github_event_id: "401".into(),
        ..closed.clone()
    };
    let batch = complete(target, vec![native.clone()]);
    conn.execute_batch(
        "CREATE TRIGGER reject_event AFTER INSERT ON github_timeline_events
            BEGIN SELECT RAISE(ROLLBACK, 'test'); END;",
    )
    .unwrap();
    assert!(store.apply_github_timeline(batch.clone()).await.is_err());
    drop(store);
    conn.execute_batch("DROP TRIGGER reject_event").unwrap();
    drop(conn);
    let store = SqliteTelemetryStore::open(&path).unwrap();
    assert_eq!(
        store.pending_timeline_repairs(repo).await.unwrap(),
        [target].into()
    );
    assert_eq!(
        store.list_github_work_events(repo, &[105]).await.unwrap(),
        [closed]
    );
    store.apply_github_timeline(batch).await.unwrap();
    assert_eq!(
        store.list_github_work_events(repo, &[105]).await.unwrap(),
        [native]
    );
    assert!(
        store
            .pending_timeline_repairs(repo)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn lifecycle(store: &dyn TelemetryStore, other: &dyn TelemetryStore) {
    use WebhookInsert::{Duplicate, Inserted};

    let original = delivery();
    let key = original.key;
    let at = original.received_at;
    let attempt = at + Duration::seconds(1);
    let retry = attempt + Duration::minutes(1);
    let done = retry + Duration::seconds(1);
    let repo = "sample/widget";
    let initial = GitHubSweepCheckpoint {
        since: at,
        last_synced_at: None,
    };
    let later = GitHubSweepCheckpoint {
        since: retry,
        last_synced_at: None,
    };
    assert_eq!(
        store.checkpoint_github_sweep(repo, initial).await.unwrap(),
        initial
    );
    assert_eq!(
        other.checkpoint_github_sweep(repo, later).await.unwrap(),
        initial
    );
    let completed = GitHubSweepCheckpoint {
        since: attempt,
        last_synced_at: Some(done),
    };
    assert_eq!(
        store
            .checkpoint_github_sweep(repo, completed)
            .await
            .unwrap(),
        completed
    );
    assert_eq!(
        other.checkpoint_github_sweep(repo, later).await.unwrap(),
        completed
    );
    assert_eq!(
        other
            .checkpoint_github_sweep("sample/other", later)
            .await
            .unwrap(),
        later
    );
    assert_eq!(store.oldest_pending_webhook().await.unwrap(), None);
    let (a, b) = tokio::join!(
        store.insert_webhook(original.clone()),
        other.insert_webhook(original.clone())
    );
    assert!(matches!(
        (a.unwrap(), b.unwrap()),
        (Inserted, Duplicate) | (Duplicate, Inserted)
    ));
    let rows = store.pending_webhooks(at, 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].delivery, original);
    assert_eq!(rows[0].attempts, 0);
    assert_eq!(rows[0].last_attempt_at, None);
    let mut second = original.clone();
    second.key.app_id = 8.try_into().unwrap();
    second.received_at = attempt;
    assert_eq!(
        store.insert_webhook(second.clone()).await.unwrap(),
        Inserted
    );
    let page = store.pending_webhooks(at, 1).await.unwrap();
    assert_eq!(page, rows);
    assert_eq!(store.pending_webhooks(at, 0).await.unwrap(), []);

    store.record_webhook_attempt(key, attempt).await.unwrap();
    assert!(store.record_webhook_attempt(key, attempt).await.is_err());
    let mut duplicate = original.clone();
    duplicate.received_at = retry;
    duplicate.receipt.facts.clear();
    assert_eq!(
        other.insert_webhook(duplicate.clone()).await.unwrap(),
        Duplicate
    );
    let eligible = store.pending_webhooks(attempt, 10).await.unwrap();
    assert_eq!(eligible.len(), 1);
    assert_eq!(eligible[0].delivery, second);
    assert_eq!(store.oldest_pending_webhook().await.unwrap(), Some(at));
    let rows = store.pending_webhooks(retry, 10).await.unwrap();
    assert_eq!(rows[0].delivery, original);
    assert_eq!(rows[0].attempts, 1);
    assert_eq!(rows[0].last_attempt_at, Some(attempt));
    store.record_webhook_attempt(key, retry).await.unwrap();
    assert!(store.complete_webhook(key, attempt, done).await.is_err());
    assert_eq!(
        store.pending_webhooks(done, 10).await.unwrap()[0].attempts,
        2
    );
    store.complete_webhook(key, retry, done).await.unwrap();
    assert!(store.record_webhook_attempt(key, done).await.is_err());
    assert_eq!(store.expire_webhooks(done).await.unwrap(), 0);
    assert_eq!(
        other.insert_webhook(duplicate.clone()).await.unwrap(),
        Duplicate
    );
    assert_eq!(store.oldest_pending_webhook().await.unwrap(), Some(attempt));
    assert_eq!(
        store
            .expire_webhooks(done + Duration::microseconds(1))
            .await
            .unwrap(),
        1
    );
    assert_eq!(store.pending_webhooks(done, 10).await.unwrap(), eligible);
    assert_eq!(store.insert_webhook(duplicate).await.unwrap(), Inserted);
}

#[tokio::test]
async fn webhook_conformance() {
    struct Forward(InMemoryTelemetryStore);
    impl TelemetryStore for Forward {
        fabrica_core::delegate_telemetry_store!(self => self.0);
    }
    let memory = Forward(InMemoryTelemetryStore::default());
    lifecycle(&memory, &memory).await;
    repair_queue(&memory).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fresh.db");
    let sqlite = SqliteTelemetryStore::open(&path).unwrap();
    let other = SqliteTelemetryStore::open(&path).unwrap();
    lifecycle(&sqlite, &other).await;
    repair_queue(&sqlite).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        lifecycle(&env.store, &env.store).await;
        repair_queue(&env.store).await;
        env.teardown().await;
    }
}

fn check_pending_row(columns: &[&str], value: &Value) {
    assert_eq!(
        columns,
        [
            "app_id",
            "delivery_id",
            "received_at",
            "receipt_json",
            "attempts",
            "last_attempt_at",
            "completed_at",
        ]
    );
    assert_eq!(
        *value,
        json!({
            "installation_id":21, "repository_id":31, "event":"issues", "action":"labeled",
            "wakeup":{"v":1,"repo":"sample/widget","kind":"discovery","issue":5},
            "facts":[{"occurred_at":"2026-12-17T01:02:03Z","actor":"sender",
                      "change":{"type":"labeled","name":"ready"}}],
            "requires_refresh":true
        })
    );
}

async fn check_recovery(store: &dyn TelemetryStore, item: &WebhookDelivery) {
    let attempt = item.received_at + Duration::seconds(1);
    let done = attempt + Duration::seconds(1);
    let rows = store.pending_webhooks(done, 1).await.unwrap();
    assert_eq!(rows[0].delivery, *item);
    assert_eq!(rows[0].last_attempt_at, Some(attempt));
    assert!(
        store
            .complete_webhook(item.key, attempt, done)
            .await
            .is_err()
    );
    assert_eq!(store.pending_webhooks(done, 1).await.unwrap(), rows);
}

#[tokio::test]
async fn sqlite_webhook_upgrade_rollback_restart_and_purge() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    init_sqlite_schema(&conn, 10);
    let store = SqliteTelemetryStore::open(&path).unwrap();
    let item = delivery();
    let attempt = item.received_at + Duration::seconds(1);
    conn.execute_batch(
        "CREATE TRIGGER reject_insert AFTER INSERT ON github_webhook_deliveries
        BEGIN SELECT RAISE(ROLLBACK, 'test'); END;",
    )
    .unwrap();
    assert!(store.insert_webhook(item.clone()).await.is_err());
    conn.execute_batch("DROP TRIGGER reject_insert").unwrap();
    assert_eq!(
        store.insert_webhook(item.clone()).await.unwrap(),
        WebhookInsert::Inserted
    );
    store
        .record_webhook_attempt(item.key, attempt)
        .await
        .unwrap();
    drop(store);
    drop(conn);
    let store = SqliteTelemetryStore::open(&path).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let sql = "SELECT * FROM github_webhook_deliveries";
    conn.query_row(sql, [], |row| {
        let receipt: String = row.get("receipt_json")?;
        check_pending_row(
            &row.as_ref().column_names(),
            &serde_json::from_str(&receipt).unwrap(),
        );
        Ok(())
    })
    .unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_completion AFTER UPDATE ON github_webhook_deliveries
        BEGIN SELECT RAISE(ROLLBACK, 'test'); END;",
    )
    .unwrap();
    check_recovery(&store, &item).await;
    conn.execute_batch("DROP TRIGGER reject_completion")
        .unwrap();
    store
        .complete_webhook(item.key, attempt, attempt)
        .await
        .unwrap();
    drop(store);
    let receipt: Option<String> = conn
        .query_row(sql, [], |row| row.get("receipt_json"))
        .unwrap();
    assert_eq!(receipt, None);
    let store = SqliteTelemetryStore::open(&path).unwrap();
    assert_eq!(
        store.insert_webhook(item).await.unwrap(),
        WebhookInsert::Duplicate
    );
    assert_eq!(store.oldest_pending_webhook().await.unwrap(), None);
}

#[tokio::test]
async fn postgres_webhook_upgrade_rollback_restart_and_purge() {
    let Some(mut env) = IsolatedPostgresSchema::empty(1).await else {
        return;
    };
    init_postgres_schema(env.store.pool(), 10).await;
    env.store.migrate().await.unwrap();
    let item = delivery();
    let attempt = item.received_at + Duration::seconds(1);
    let pool = env.store.pool();
    pool.execute(
        "CREATE FUNCTION reject_write() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'test'; END; $$;
        CREATE CONSTRAINT TRIGGER reject_insert AFTER INSERT ON github_webhook_deliveries
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_write()",
    )
    .await
    .unwrap();
    assert!(env.store.insert_webhook(item.clone()).await.is_err());
    pool.execute("DROP TRIGGER reject_insert ON github_webhook_deliveries")
        .await
        .unwrap();
    assert_eq!(
        env.store.insert_webhook(item.clone()).await.unwrap(),
        WebhookInsert::Inserted
    );
    env.store
        .record_webhook_attempt(item.key, attempt)
        .await
        .unwrap();
    pool.close().await;
    let opts = (*env.admin_pool.connect_options())
        .clone()
        .options([("search_path", &env.schema_name)]);
    env.store =
        PostgresTelemetryStore::from_pool(PgPoolOptions::new().connect_with(opts).await.unwrap());
    let pool = env.store.pool();
    let sql = "SELECT * FROM github_webhook_deliveries";
    let row = pool.fetch_one(sql).await.unwrap();
    check_pending_row(
        &row.columns().iter().map(Column::name).collect::<Vec<_>>(),
        &row.get("receipt_json"),
    );
    pool.execute(
        "CREATE CONSTRAINT TRIGGER reject_completion AFTER UPDATE ON github_webhook_deliveries
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_write()",
    )
    .await
    .unwrap();
    check_recovery(&env.store, &item).await;
    pool.execute("DROP TRIGGER reject_completion ON github_webhook_deliveries")
        .await
        .unwrap();
    env.store
        .complete_webhook(item.key, attempt, attempt)
        .await
        .unwrap();
    assert_eq!(
        pool.fetch_one(sql)
            .await
            .unwrap()
            .get::<Option<Value>, _>("receipt_json"),
        None
    );
    assert_eq!(
        env.store.insert_webhook(item).await.unwrap(),
        WebhookInsert::Duplicate
    );
    assert_eq!(env.store.oldest_pending_webhook().await.unwrap(), None);
    env.teardown().await;
}
