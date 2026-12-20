use super::*;
use crate::stream::StreamNotification;
use fabrica_core::webhook::{WebhookDelivery, WebhookDeliveryKey};
use uuid::Uuid;

const REPO: &str = "octo/demo";
type Reconciler = GitHubTimelineReconciler<InMemoryTelemetryStore, MockGitHubTimelineClient>;

fn reconciler() -> Reconciler {
    GitHubTimelineReconciler::new(
        Arc::new(InMemoryTelemetryStore::new()),
        Arc::new(MockGitHubTimelineClient::default()),
        ReconcilerConfig::default(),
    )
}

fn at(minute: i64) -> DateTime<Utc> {
    dt("2026-12-11T10:00:00Z") + ChronoDuration::minutes(minute)
}

fn delivery(event: &str, mut body: Value) -> WebhookDelivery {
    body["installation"] = json!({"id":1});
    body["repository"] = json!({"id":2, "full_name":REPO});
    WebhookDelivery {
        key: WebhookDeliveryKey {
            app_id: 3.try_into().unwrap(),
            delivery_id: Uuid::new_v4(),
        },
        received_at: at(70),
        receipt: crate::webhook::normalize_webhook(event, &serde_json::to_vec(&body).unwrap())
            .unwrap()
            .unwrap(),
    }
}

fn merge() -> WebhookDelivery {
    delivery(
        "pull_request",
        json!({"action":"closed","pull_request":{
            "number":223, "closed_at":at(61), "merged":true, "merged_at":at(60),
            "merged_by":{"login":"maintainer"}, "merge_commit_sha":"f".repeat(40)
        }}),
    )
}

fn close() -> WebhookDelivery {
    delivery(
        "issues",
        json!({"action":"closed","issue":{"number":5,"closed_at":at(62)}}),
    )
}

fn review() -> WebhookDelivery {
    delivery(
        "pull_request_review",
        json!({"action":"submitted","pull_request":{"number":223},
        "review":{"id":91,"state":"APPROVED","submitted_at":at(45),"user":{"login":"peer"}}}),
    )
}

async fn start_drain(r: Arc<Reconciler>) -> tokio::task::JoinHandle<()> {
    let worker = tokio::spawn(async move { r.run_webhook_drain().await });
    tokio::task::yield_now().await;
    worker
}

#[tokio::test(start_paused = true)]
async fn failed_receipt_stays_unhealthy_until_retry_completes() {
    let r = Arc::new(reconciler());
    r.store.insert_webhook(close()).await.unwrap();
    r.store.fail_next_lifecycle_upsert("interrupted");
    let worker = start_drain(r.clone()).await;
    assert!(r.webhook_status(REPO).failed);

    let guard = r.webhooks.lock_repo(REPO).await;
    tokio::time::advance(r.config.active_poll_interval).await;
    tokio::task::yield_now().await;
    let pending = r
        .store
        .pending_webhooks(DateTime::<Utc>::MAX_UTC, 1)
        .await
        .unwrap();
    assert_eq!(pending[0].attempts, 2);
    assert!(r.webhook_status(REPO).failed);
    assert!(!r.webhook_status("octo/other").failed);

    drop(guard);
    tokio::task::yield_now().await;
    assert!(r.store.oldest_pending_webhook().await.unwrap().is_none());
    assert!(!r.webhook_status(REPO).failed);
    worker.abort();
}

#[tokio::test(start_paused = true)]
async fn active_tick_retries_even_when_wall_time_moves_backwards() {
    let r = Arc::new(reconciler());
    r.store.insert_webhook(close()).await.unwrap();
    r.store.fail_next_lifecycle_upsert("interrupted");
    let ahead = Utc::now() + ChronoDuration::hours(1);
    r.drain_batch(ahead).await.unwrap();
    assert!(r.webhook_status(REPO).failed);

    let worker = start_drain(r.clone()).await;
    assert!(r.store.oldest_pending_webhook().await.unwrap().is_some());
    tokio::time::advance(r.config.active_poll_interval).await;
    tokio::task::yield_now().await;
    assert!(r.store.oldest_pending_webhook().await.unwrap().is_none());
    assert!(!r.webhook_status(REPO).failed);
    worker.abort();
}

#[tokio::test(start_paused = true)]
async fn receipt_bursts_do_not_retry_failures_until_the_active_tick() {
    let r = Arc::new(reconciler());
    let (shutdown, rx) = watch::channel(false);
    let item = close();
    r.store.insert_webhook(item.clone()).await.unwrap();
    r.store.fail_next_lifecycle_upsert("interrupted");
    let worker = tokio::spawn(r.clone().run_until_shutdown(rx));
    let pending = || r.store.pending_webhooks(DateTime::<Utc>::MAX_UTC, 100);
    tokio::task::yield_now().await;
    assert_eq!(pending().await.unwrap()[0].attempts, 1);
    let hint = delivery("issues", json!({"action":"edited","issue":{"number":8}}));
    for _ in 0..70 {
        let mut next = hint.clone();
        next.key.delivery_id = Uuid::new_v4();
        r.store.insert_webhook(next).await.unwrap();
        r.webhook_notify().notify_one();
    }
    let other = delivery(
        "issues",
        json!({"action":"closed","issue":{"number":9,"closed_at":at(63)}}),
    );
    r.store.insert_webhook(other).await.unwrap();
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let rows = pending().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].attempts, 1);
    assert_eq!(rows[0].delivery, item);
    assert!(r.webhook_status(REPO).failed);
    assert!(
        r.store
            .get_issue_lifecycle(REPO, 8)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        r.store
            .get_issue_lifecycle(REPO, 9)
            .await
            .unwrap()
            .unwrap()
            .closed_at,
        Some(at(63))
    );
    tokio::time::advance(r.config.active_poll_interval).await;
    tokio::task::yield_now().await;
    assert_eq!(pending().await.unwrap(), []);
    assert!(
        r.store
            .get_issue_lifecycle(REPO, 5)
            .await
            .unwrap()
            .is_some()
    );
    shutdown.send(true).unwrap();
    worker.await.unwrap();
}

#[tokio::test]
async fn repairs_survive_partial_reads_and_interruption_after_replacement() {
    let r = reconciler();
    let target = GitHubTimelineTarget::Pr(223);
    let item = delivery(
        "pull_request",
        json!({"action":"closed","pull_request":{
        "number":223,"merged":false,"closed_at":at(51)}}),
    );
    r.store.insert_webhook(item).await.unwrap();
    r.drain_batch(at(71)).await.unwrap();
    assert!(r.store.oldest_pending_webhook().await.unwrap().is_none());
    assert_eq!(
        r.discover_target_repos().await.unwrap(),
        Vec::<String>::new()
    );
    r.client.set_pr_snapshot(
        REPO,
        GitHubPrSnapshot {
            merged_at: None,
            merged_by: None,
            merge_commit_sha: None,
            closed_at: Some(at(51)),
            ..merged_pr_snapshot()
        },
        "pr",
    );
    r.client.set_timeline(REPO, 223, vec![], "unchanged");
    let queued = || r.store.timeline_repair_batch(None, 10);
    for not_modified in [true, false] {
        r.client.state.lock().unwrap().timeline_not_modified = not_modified;
        r.repair_batch(at(72), None).await.unwrap();
        assert_eq!(queued().await.unwrap(), [(REPO.into(), target)]);
        assert!(
            r.store
                .pending_timeline_repairs(REPO)
                .await
                .unwrap()
                .contains(&target)
        );
    }
    handoff(&r).await;
    r.client.state.lock().unwrap().covered_before = Some(at(70));
    r.store
        .fail_next_lifecycle_upsert("crash after replacing provisional facts");
    r.repair_batch(at(73), None).await.unwrap();
    assert!(
        r.store
            .pending_timeline_repairs(REPO)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(queued().await.unwrap(), [(REPO.into(), target)]);
    let restarted = GitHubTimelineReconciler::new(
        r.store.clone(),
        r.client.clone(),
        ReconcilerConfig::default(),
    );
    restarted.repair_batch(at(74), None).await.unwrap();
    assert_eq!(queued().await.unwrap(), []);
    assert!(
        r.store
            .get_issue_lifecycle(REPO, 5)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn missing_time_requires_complete_history_even_without_provisional_rows() {
    let r = reconciler();
    let item = delivery("issues", json!({"action":"closed","issue":{"number":5}}));
    r.store.insert_webhook(item).await.unwrap();
    r.drain_batch(at(71)).await.unwrap();
    assert!(r.store.oldest_pending_webhook().await.unwrap().is_none());
    assert!(
        r.store
            .pending_timeline_repairs(REPO)
            .await
            .unwrap()
            .is_empty()
    );
    r.client.set_issue_snapshot(REPO, open_snapshot(5), "issue");
    r.client.set_timeline(REPO, 5, vec![], "timeline");
    r.repair_batch(at(72), None).await.unwrap();
    assert_eq!(
        r.store.timeline_repair_batch(None, 10).await.unwrap(),
        [(REPO.into(), GitHubTimelineTarget::Issue(5))]
    );
    r.client.state.lock().unwrap().covered_before = Some(at(73));
    r.repair_batch(at(74), None).await.unwrap();
    assert_eq!(r.store.timeline_repair_batch(None, 10).await.unwrap(), []);
}

#[tokio::test(start_paused = true)]
async fn recovering_a_published_receipt_does_not_repeat_the_live_hint() {
    use futures_util::StreamExt;
    let hub = TelemetryEventHub::new();
    let r = reconciler().with_event_hub(hub.clone());
    let mut hints = hub.spawn_wakeup_stream(REPO.into(), Duration::from_secs(60), None);
    let item = close();
    r.store.insert_webhook(item.clone()).await.unwrap();
    hub.publish_wakeup(item.receipt.wakeup.clone());
    let _first = hints.next().await.unwrap().unwrap();
    r.store
        .record_webhook_attempt(item.key, at(70))
        .await
        .unwrap();
    r.project_webhook(&item, at(70)).await.unwrap();
    r.drain_batch(at(71)).await.unwrap();
    assert!(r.store.oldest_pending_webhook().await.unwrap().is_none());
    assert!(
        tokio::time::timeout(Duration::from_secs(1), hints.next())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn sweep_and_newer_delivery_serialize_the_full_lifecycle_write() {
    let mut r = reconciler();
    Arc::get_mut(&mut r.client).unwrap().timeline_gate = Some(tokio::sync::Barrier::new(2));
    let r = Arc::new(r);
    r.client
        .set_recent_issues(REPO, vec![open_snapshot(5)], "recent");
    let sweep = tokio::spawn({
        let r = r.clone();
        async move { r.reconcile_sweep(REPO, at(-1), at(70)).await.unwrap() }
    });
    let gate = r.client.timeline_gate.as_ref().unwrap();
    tokio::time::timeout(Duration::from_secs(2), gate.wait())
        .await
        .unwrap();
    r.store.insert_webhook(close()).await.unwrap();
    let drain = r.drain_batch(at(71));
    tokio::pin!(drain);
    tokio::select! {
        biased;
        result = &mut drain => panic!("projection overtook the sweep: {result:?}"),
        () = tokio::task::yield_now() => {}
    }
    gate.wait().await;
    sweep.await.unwrap();
    drain.await.unwrap();
    let lc = r.store.get_issue_lifecycle(REPO, 5).await.unwrap().unwrap();
    assert_eq!(lc.issue_created_at, Some(open_snapshot(5).created_at));
    assert_eq!(lc.closed_at, Some(at(62)));
}

async fn handoff(r: &Reconciler) {
    r.store
        .ingest_events(&[
            make_runner_event(
                events::PR_HANDOFF_HUMAN_MERGE,
                "agent",
                None,
                5,
                Some(223),
                at(40),
                Map::new(),
            ),
            make_runner_event(
                events::WORK_CLAIMED,
                "agent",
                None,
                5,
                None,
                at(0),
                Map::new(),
            ),
        ])
        .await
        .unwrap();
}

#[tokio::test]
async fn active_calls_follow_each_repos_receipts_failures_and_sweep_deadline() {
    let other = "octo/quiet";
    let mut r = reconciler();
    r.config.repos = vec![REPO.into(), other.into()];
    handoff(&r).await;
    r.client.set_issue_snapshot(REPO, open_snapshot(5), "issue");
    r.client.set_pr_snapshot(
        REPO,
        GitHubPrSnapshot {
            state: "open".into(),
            merged_at: None,
            merged_by: None,
            closed_at: None,
            merge_commit_sha: None,
            ..merged_pr_snapshot()
        },
        "open",
    );
    r.client
        .set_issue_snapshot(other, open_snapshot(7), "quiet");
    r.reconcile_issue(other, 7, None, at(68)).await.unwrap();
    r.reconcile_issue(REPO, 5, Some(&open_snapshot(5)), at(68))
        .await
        .unwrap();
    let item = delivery("issues", json!({"action":"edited","issue":{"number":8}}));
    r.store.insert_webhook(item.clone()).await.unwrap();
    r.drain_batch(at(70)).await.unwrap();
    assert_eq!(r.repo_sync_statuses()[0].last_synced_at, None);
    let calls = || {
        (
            r.client.issue_snapshot_calls(REPO, 5),
            r.client.issue_snapshot_calls(other, 7),
        )
    };
    r.poll_repositories(true, true, at(70)).await;
    assert_eq!(calls(), (1, 2));
    r.poll_repositories(true, false, at(71)).await;
    assert_eq!(calls(), (1, 3));

    let mut failed = delivery(
        "issues",
        json!({"action":"closed","issue":{"number":9,"closed_at":at(62)}}),
    );
    failed.received_at = at(72);
    r.store.insert_webhook(failed).await.unwrap();
    r.store.fail_next_lifecycle_upsert("interrupted");
    r.drain_batch(at(72)).await.unwrap();
    r.poll_repositories(true, false, at(72)).await;
    assert_eq!(calls(), (2, 4));
    r.drain_batch(Utc::now() + ChronoDuration::minutes(1))
        .await
        .unwrap();
    assert!(!r.webhook_status(REPO).failed);
    r.poll_repositories(true, false, at(73)).await;
    assert_eq!(calls(), (2, 5));

    r.client
        .set_pr_snapshot(REPO, merged_pr_snapshot(), "merged");
    r.poll_repositories(true, true, at(75)).await;
    assert_eq!(calls(), (3, 6));
    let lc = r.store.get_issue_lifecycle(REPO, 5).await.unwrap().unwrap();
    assert_eq!(lc.merged_at, Some(at(60)));
    assert_eq!(r.client.state.lock().unwrap().sweep_requests[REPO].len(), 2);
    let mut duplicate = item;
    duplicate.received_at = at(76);
    r.store.insert_webhook(duplicate).await.unwrap();
    r.drain_batch(at(76)).await.unwrap();
    r.poll_repositories(true, false, at(76)).await;
    assert_eq!(calls(), (3, 7));
    r.poll_repositories(true, false, at(77)).await;
    assert_eq!(calls(), (4, 8));
}

#[tokio::test]
async fn private_diagnostics_report_age_lag_and_last_sweep_without_adapter_text() {
    let mut r = reconciler();
    let reports = Arc::new(Mutex::new(Vec::new()));
    let sink = reports.clone();
    r.diagnostic_sink = Box::new(move |record| sink.lock().unwrap().push(record));
    r.config.repos = vec![REPO.into(), "octo/quiet".into()];
    let mut item = close();
    item.received_at = at(70);
    r.store.insert_webhook(item).await.unwrap();
    r.store.fail_next_lifecycle_upsert("private payload");
    let tick = Utc::now().max(at(71));
    r.drain_batch(tick).await.unwrap();
    r.report_processing(at(71)).await;
    let mut recent = open_snapshot(7);
    recent.updated_at = at(70);
    r.client.set_recent_issues(REPO, vec![recent], "list");
    r.client.set_timeline_error(
        REPO,
        7,
        GitHubTimelineClientError::Request("unregistered secret".into()),
    );
    r.poll_repositories(true, true, at(71)).await;
    assert_eq!(r.repo_sync_statuses()[0].last_synced_at, None);
    assert_eq!(r.repo_sync_statuses()[1].last_synced_at, Some(at(71)));
    r.drain_batch(tick + ChronoDuration::minutes(1))
        .await
        .unwrap();
    r.report_processing(at(72)).await;
    let reports = reports.lock().unwrap();
    assert!(reports.iter().any(|v| v["oldest_pending_age_ms"] == 60_000));
    assert!(reports.iter().any(|v| {
        v["projection_lag_ms"]
            .as_i64()
            .is_some_and(|ms| ms >= 120_000)
    }));
    assert!(reports.iter().any(|v| v["reason"] == "store"));
    assert!(reports.iter().any(|v| v["reason"] == "request"));
    assert!(
        reports
            .iter()
            .any(|v| v["repo"] == "octo/quiet" && v["last_synced_at"] == json!(at(71)))
    );
    let text = serde_json::to_string(&*reports).unwrap();
    assert!(!text.contains("private payload") && !text.contains("unregistered secret"));
}

#[tokio::test(start_paused = true)]
async fn independent_poll_timers_coalesce_deadlines_without_skipping_quiet_repos() {
    let mut r = reconciler();
    let quiet = "octo/quiet";
    r.config.repos = vec![REPO.into(), quiet.into()];
    r.config.active_poll_interval = Duration::from_secs(2);
    r.config.sweep_interval = Duration::from_secs(3);
    for repo in [REPO, quiet] {
        r.client.set_issue_snapshot(repo, open_snapshot(5), "issue");
        r.reconcile_issue(repo, 5, Some(&open_snapshot(5)), at(68))
            .await
            .unwrap();
    }
    let mut hint = delivery("issues", json!({"action":"edited","issue":{"number":8}}));
    hint.received_at = Utc::now();
    r.store.insert_webhook(hint).await.unwrap();
    r.drain_batch(Utc::now()).await.unwrap();
    let r = Arc::new(r);
    let (tx, rx) = watch::channel(false);
    let worker = tokio::spawn(r.clone().run_until_shutdown(rx));
    for (seconds, busy_calls, quiet_calls, sweeps) in [
        (0, 1, 1, 1),
        (2, 1, 2, 1),
        (1, 2, 2, 2),
        (1, 2, 3, 2),
        (2, 3, 4, 3),
    ] {
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::task::yield_now().await;
        assert_eq!(r.client.issue_snapshot_calls(REPO, 5), busy_calls);
        assert_eq!(r.client.issue_snapshot_calls(quiet, 5), quiet_calls);
        let state = r.client.state.lock().unwrap();
        for repo in [REPO, quiet] {
            assert_eq!(state.sweep_requests[repo].len(), sweeps);
        }
    }
    tx.send(true).unwrap();
    worker.await.unwrap();
}

#[tokio::test]
async fn handoff_replay_and_repair_match_rest_only_in_both_orders() {
    use GitHubTimelineTarget::{Issue, Pr};
    let mut deliveries = vec![merge(), close(), review()];
    for (action, minute) in [
        ("labeled", 5),
        ("unlabeled", 10),
        ("labeled", 15),
        ("unlabeled", 20),
    ] {
        deliveries.push(delivery(
            "pull_request",
            json!({"action":action,"label":{"name":"needs-human"},
            "pull_request":{"number":223,"updated_at":at(minute)}}),
        ));
    }
    let mut expected = None;
    for mode in ["rest", "forward", "reverse"] {
        let r = reconciler();
        handoff(&r).await;
        let client = &r.client;
        client.set_issue_snapshot(
            REPO,
            GitHubIssueSnapshot {
                created_at: at(0),
                state: "closed".into(),
                state_reason: Some("completed".into()),
                closed_at: Some(at(62)),
                updated_at: at(62),
                ..open_snapshot(5)
            },
            "issue",
        );
        client.set_pr_snapshot(REPO, merged_pr_snapshot(), "pr");
        let mut native = vec![];
        for (index, d) in deliveries.iter().enumerate() {
            for mut event in d.provisional_timeline_events() {
                event.github_event_id = (100 + index).to_string();
                if event.entity_type == "pr" {
                    native.push(event);
                } else {
                    client.set_timeline(REPO, 5, vec![event], "issue-timeline");
                }
            }
        }
        native.push(StoredGitHubTimelineEvent {
            event_type: "reviewed".into(),
            github_event_id: "91".into(),
            actor: Some("peer".into()),
            state_reason: Some("approved".into()),
            occurred_at: at(45),
            ..native[0].clone()
        });
        client.set_timeline(REPO, 223, native, "pr-timeline");
        client.state.lock().unwrap().covered_before = Some(at(69));
        if mode != "rest" {
            if mode == "reverse" {
                deliveries.reverse();
            }
            for pass in 0..2 {
                for d in &mut deliveries {
                    d.key.delivery_id = Uuid::new_v4();
                    r.project_webhook(d, at(70)).await.unwrap();
                    let lc = r.store.get_issue_lifecycle(REPO, 5).await.unwrap().unwrap();
                    if pass == 0 && mode == "forward" && d.receipt == merge().receipt {
                        assert_eq!(lc.merged_at, Some(at(60)));
                        assert_eq!(lc.closed_at, None);
                        assert_eq!(r.store.stored_events().len(), 3);
                    }
                    if pass == 0 && mode == "reverse" && d.receipt == close().receipt {
                        assert_eq!(lc.closed_at, Some(at(62)));
                        assert_eq!(lc.merged_at, None);
                        assert_eq!(r.store.stored_events().len(), 2);
                    }
                }
            }
            assert_eq!(client.state.lock().unwrap().calls, 0);
            assert_eq!(r.store.stored_events().len(), 4);
            let rows = r.store.get_issue_github_timeline(REPO, 5).await.unwrap();
            assert_eq!(
                rows.iter().filter(|e| e.event_type == "reviewed").count(),
                1
            );
            assert!(rows.iter().any(|e| e.entity_type == "pr"
                && e.event_type == "closed"
                && e.occurred_at == at(61)));
            assert!(rows.iter().any(|e| e.entity_type == "issue"
                && e.github_event_id == "snapshot:pr:223:merged"
                && e.actor.as_deref() == Some("maintainer")
                && e.merge_commit_sha == Some("f".repeat(40))));
        }
        for target in [Issue(5), Pr(223)] {
            r.repair_timeline(REPO, target, at(70)).await.unwrap();
        }
        assert!(
            r.store
                .pending_timeline_repairs(REPO)
                .await
                .unwrap()
                .is_empty()
        );
        let timeline = crate::IssuesQueryService::new(r.store.clone())
            .get_issue_timeline(REPO, 5, at(70))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(timeline.summary.review_rounds, 0);
        assert_eq!(timeline.summary.human_wait_ms, 1_800_000);
        let records = r.store.stored_events();
        assert_eq!(records.len(), 4);
        assert!(
            records[2..]
                .iter()
                .all(|ev| ev.record.merge_commit_sha == Some("f".repeat(40)))
        );
        assert_eq!(expected.get_or_insert_with(|| timeline.clone()), &timeline);
    }
}

#[tokio::test]
async fn delayed_links_rebuild_all_verified_issues_but_not_coincident_numbers() {
    let r = reconciler();
    let outcome = r.project_webhook(&merge(), at(70)).await.unwrap();
    assert!(outcome.repairs.contains(&GitHubTimelineTarget::Pr(223)));
    assert_eq!(outcome.issues, []);
    assert!(
        r.store
            .get_issue_lifecycle(REPO, 223)
            .await
            .unwrap()
            .is_none()
    );
    handoff(&r).await;
    let link = |n, kind: &str| StoredGitHubTimelineEvent {
        entity_number: n,
        entity_type: "issue".into(),
        event_type: kind.into(),
        pr_number: Some(223),
        github_event_id: "101".into(),
        occurred_at: at(1),
        actor: None,
        repo: REPO.into(),
        label_name: None,
        merge_commit_sha: None,
        state_reason: None,
    };
    r.store
        .upsert_github_timeline_events(&[
            link(6, "connected"),
            link(7, "cross-referenced"),
            link(223, "connected"),
        ])
        .await
        .unwrap();
    let result = r.project_webhook(&review(), at(71)).await.unwrap();
    assert_eq!(result.issues.len(), 2);
    for issue in result.issues {
        assert!(matches!(issue.lifecycle.issue_number, 5 | 6));
        assert_eq!(issue.lifecycle.merged_at, Some(at(60)));
        assert_eq!(issue.lifecycle.review_rounds, 0);
    }
    assert_eq!(r.store.stored_events().len(), 3);
}

#[tokio::test]
async fn unmerged_pr_reopens_and_missing_times_request_repair_without_completion() {
    let r = reconciler();
    handoff(&r).await;
    for (action, thread) in [
        ("reopened", json!({"number":223,"updated_at":at(55)})),
        (
            "closed",
            json!({"number":223,"merged":false,"closed_at":at(51),"merged_at":at(50)}),
        ),
        ("closed", json!({"number":223,"merged":true})),
    ] {
        let d = delivery(
            "pull_request",
            json!({"action":action,"pull_request":thread}),
        );
        let result = r.project_webhook(&d, at(70)).await.unwrap();
        assert_eq!(result.repairs, [GitHubTimelineTarget::Pr(223)].into());
    }
    let lc = r.store.get_issue_lifecycle(REPO, 5).await.unwrap().unwrap();
    assert_eq!((lc.merged_at, lc.closed_at), (None, None));
    assert_eq!(lc.status, IssueLifecycleStatus::AwaitingHumanMerge);
    assert_eq!(r.store.stored_events().len(), 2);
    let rows = r.store.get_issue_github_timeline(REPO, 5).await.unwrap();
    assert_eq!(
        rows.iter()
            .map(|e| e.event_type.as_str())
            .collect::<Vec<_>>(),
        ["closed", "reopened"]
    );
    r.client
        .set_pr_snapshot(REPO, merged_pr_snapshot(), "merged");
    let repaired = r
        .repair_timeline(REPO, GitHubTimelineTarget::Pr(223), at(70))
        .await
        .unwrap();
    assert_eq!(repaired[0].lifecycle.merged_at, Some(at(60)));
    assert_eq!(repaired[0].lifecycle.closed_at, None);
    assert_eq!(
        repaired[0].emitted_reconciled_events,
        [events::PR_MERGED_RECONCILED]
    );
}

#[tokio::test]
async fn backlog_repair_retires_provisional_transitions_only_with_complete_coverage() {
    let mut r = reconciler();
    r.config.backlog_label = "custom:backlog".into();
    r.store.insert_webhook(close()).await.unwrap();
    r.drain_batch(at(71)).await.unwrap();
    let mut backlog = open_snapshot(5);
    backlog.labels.push(r.config.backlog_label.clone());
    r.client.set_issue_snapshot(REPO, backlog, "backlog");
    r.client.set_timeline(REPO, 5, vec![], "timeline");
    let target = GitHubTimelineTarget::Issue(5);
    r.repair_batch(at(72), None).await.unwrap();
    assert!(
        r.store
            .get_issue_lifecycle(REPO, 5)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        r.store
            .pending_timeline_repairs(REPO)
            .await
            .unwrap()
            .contains(&target)
    );
    assert_eq!(
        r.store.timeline_repair_batch(None, 10).await.unwrap(),
        [(REPO.into(), target)]
    );

    r.client.state.lock().unwrap().covered_before = Some(at(73));
    r.repair_batch(at(74), None).await.unwrap();
    assert!(
        r.store
            .pending_timeline_repairs(REPO)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(r.store.timeline_repair_batch(None, 10).await.unwrap(), []);
    assert!(
        r.store
            .get_issue_lifecycle(REPO, 5)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!r.webhook_status(REPO).failed);
}

#[tokio::test]
async fn backlog_edits_and_closure_are_not_work_even_before_the_first_poll() {
    for action in ["edited", "labeled", "closed"] {
        let r = reconciler();
        let d = delivery(
            "issues",
            json!({"action":action,"label":{"name":"fabrica:backlog"},
            "issue":{"number":1,"labels":[{"name":"fabrica:backlog"}],"updated_at":at(1),"closed_at":at(2)}}),
        );
        assert_eq!(r.project_webhook(&d, at(70)).await.unwrap().issues, []);
        assert!(
            r.store
                .get_issue_lifecycle(REPO, 1)
                .await
                .unwrap()
                .is_none()
        );
    }
}

async fn conflicting_handoffs(r: &Reconciler) {
    for pr in [223, 224] {
        let mut record = make_runner_event(
            events::PR_HANDOFF_HUMAN_MERGE,
            "agent",
            None,
            5,
            Some(pr),
            at(40),
            Map::new(),
        );
        record.event_id = format!("handoff-{pr}");
        r.store.ingest_events(&[record]).await.unwrap();
    }
}

fn closed_snapshot() -> GitHubIssueSnapshot {
    GitHubIssueSnapshot {
        state: "closed".into(),
        closed_at: Some(at(62)),
        updated_at: at(62),
        ..open_snapshot(5)
    }
}

fn set_merged_pr(r: &Reconciler, number: u64) {
    r.client.set_pr_snapshot(
        REPO,
        GitHubPrSnapshot {
            number,
            ..merged_pr_snapshot()
        },
        "merged",
    );
}

#[tokio::test]
async fn complete_issue_repair_uses_poll_tie_break_for_simultaneous_links() {
    let r = reconciler();
    conflicting_handoffs(&r).await;
    r.store.insert_webhook(close()).await.unwrap();
    r.drain_batch(at(71)).await.unwrap();
    r.client
        .set_issue_snapshot(REPO, closed_snapshot(), "issue");
    r.client.set_timeline(REPO, 5, vec![], "timeline");
    r.repair_batch(at(72), None).await.unwrap();
    assert!(r.webhook_status(REPO).failed);

    r.client.state.lock().unwrap().covered_before = Some(at(73));
    set_merged_pr(&r, 224);
    r.repair_batch(at(74), None).await.unwrap();
    let lc = r.store.get_issue_lifecycle(REPO, 5).await.unwrap().unwrap();
    assert_eq!(lc.pr_number, Some(224));
    assert_eq!(lc.closed_at, Some(at(62)));
    assert_eq!(lc.merged_at, None);
    assert_eq!(r.store.stored_events().len(), 2);
    assert_eq!(r.store.timeline_repair_batch(None, 10).await.unwrap(), []);
    assert!(!r.webhook_status(REPO).failed);
}

#[tokio::test]
async fn conflicting_handoffs_do_not_complete_an_issue_from_a_cached_merge() {
    let r = reconciler();
    r.store
        .ingest_events(&[make_runner_event(
            events::PR_OPENED,
            "agent",
            None,
            5,
            Some(224),
            at(10),
            Map::new(),
        )])
        .await
        .unwrap();
    set_merged_pr(&r, 224);
    let cached = r
        .reconcile_issue(REPO, 5, Some(&open_snapshot(5)), at(70))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cached.lifecycle.merged_at, Some(at(60)));
    conflicting_handoffs(&r).await;
    let polled = r
        .reconcile_issue(REPO, 5, Some(&closed_snapshot()), at(71))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(polled.lifecycle.closed_at, Some(at(62)));
    assert_eq!(polled.emitted_reconciled_events, Vec::<String>::new());
}

#[tokio::test]
async fn conflicting_handoffs_defer_merge_through_repair_until_a_later_handoff() {
    use GitHubTimelineTarget::{Issue, Pr};
    let r = reconciler();
    conflicting_handoffs(&r).await;
    let result = r.project_webhook(&merge(), at(70)).await.unwrap();
    assert_eq!(result.issues, []);
    assert_eq!(result.repairs, [Issue(5), Pr(223)].into());
    r.client.set_issue_snapshot(REPO, open_snapshot(5), "issue");
    set_merged_pr(&r, 223);
    set_merged_pr(&r, 224);
    for target in result.repairs {
        r.repair_timeline(REPO, target, at(71)).await.unwrap();
    }
    assert_eq!(r.store.stored_events().len(), 2);
    assert!(
        r.store
            .get_issue_github_timeline(REPO, 5)
            .await
            .unwrap()
            .iter()
            .all(|e| e.entity_type != "issue" || e.event_type != "merged")
    );

    r.store
        .ingest_events(&[make_runner_event(
            events::PR_HANDOFF_HUMAN_MERGE,
            "agent",
            None,
            5,
            Some(223),
            at(41),
            Map::new(),
        )])
        .await
        .unwrap();
    let repaired = r.repair_timeline(REPO, Issue(5), at(72)).await.unwrap();
    assert_eq!(
        repaired[0].emitted_reconciled_events,
        [events::PR_MERGED_RECONCILED]
    );
    let polled = r
        .reconcile_issue(REPO, 5, None, at(73))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(polled.lifecycle.pr_number, Some(223));
    assert_eq!(polled.lifecycle.merged_at, Some(at(60)));
    assert_eq!(polled.emitted_reconciled_events, Vec::<String>::new());
    let records = r.store.stored_events();
    assert_eq!(records.len(), 4);
    assert_eq!(records[3].record.pr_number, Some(223));
    assert_eq!(records[3].record.ts, at(60));
}

#[tokio::test]
async fn simultaneous_conflicting_state_changes_wait_for_repair() {
    let r = reconciler();
    handoff(&r).await;
    let reopened = delivery(
        "issues",
        json!({"action":"reopened","issue":{"number":5,"updated_at":at(62)}}),
    );
    r.project_webhook(&reopened, at(70)).await.unwrap();
    r.project_webhook(&close(), at(70)).await.unwrap();
    let result = r.project_webhook(&merge(), at(70)).await.unwrap();
    assert_eq!(result.issues[0].lifecycle.closed_at, None);
    assert_eq!(r.store.stored_events().len(), 3);
}

#[tokio::test]
async fn retry_publishes_only_committed_lifecycles_and_new_canonical_sequences() {
    let hub = TelemetryEventHub::new();
    let mut rx = hub.subscribe();
    let r = reconciler().with_event_hub(hub);
    handoff(&r).await;
    let d = merge();
    r.store.fail_next_lifecycle_upsert("interrupted");
    assert!(r.project_webhook(&d, at(70)).await.is_err());
    let stored = r.store.stored_events();
    assert_eq!(stored.len(), 3);
    assert!(
        matches!(rx.try_recv().unwrap(),StreamNotification::TelemetryEvent(ev) if ev==stored[2])
    );
    assert!(rx.is_empty());
    r.project_webhook(&d, at(70)).await.unwrap();
    assert!(
        matches!(rx.try_recv().unwrap(),StreamNotification::LifecycleUpdated{seq:None,lifecycle} if lifecycle.merged_at==Some(at(60)))
    );
    assert!(rx.is_empty());
    r.project_webhook(&close(), at(70)).await.unwrap();
    let stored = r.store.stored_events();
    assert_eq!(stored.len(), 4);
    assert!(
        matches!(rx.try_recv().unwrap(),StreamNotification::TelemetryEvent(ev) if ev==stored[3])
    );
    assert!(
        matches!(rx.try_recv().unwrap(),StreamNotification::LifecycleUpdated{seq:Some(seq),..} if seq==stored[3].seq)
    );
    assert!(rx.is_empty());
}
