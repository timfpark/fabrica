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

#[tokio::test]
async fn simultaneous_conflicting_links_and_state_changes_wait_for_repair() {
    let r = reconciler();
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
    let result = r.project_webhook(&merge(), at(70)).await.unwrap();
    assert_eq!(result.issues, []);
    assert!(result.repairs.contains(&GitHubTimelineTarget::Pr(223)));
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
