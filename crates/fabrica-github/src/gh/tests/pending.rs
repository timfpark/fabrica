use super::*;
use crate::agent_adapter::GitHubAgentAdapter;
use fabrica_core::agent::{GitHubAgentPort, LABEL_PENDING};
use fabrica_core::delivery::{
    DeliveryEventKind, DeliveryScan, NativeFields, RequestState, Withdrawal,
};
use serde_json::{Value, json};

const REPO: &str = "example/demo";
const AT: &str = "2026-12-01T12:00:00Z";

#[tokio::test]
async fn pending_withdrawal_is_single_attempt_and_requires_the_exact_node() {
    for (action, field) in [
        (Withdrawal::DisableAutoMerge, "disablePullRequestAutoMerge"),
        (Withdrawal::Dequeue, "dequeuePullRequest"),
    ] {
        let client = Arc::new(check_client(vec![
            GhCommandOutput {
                status_code: 1,
                stdout: "HTTP/2.0 503 Service Unavailable\r\n\r\n{}".into(),
                stderr: "unavailable".into(),
            },
            http_200_with_headers(
                "",
                &json!({"data":{field:{"pullRequest":{"id":"wrong"}}}}).to_string(),
            ),
            http_200_with_headers(
                "",
                &json!({"data":{field:{"pullRequest":{"id":"PR_3"}}}}).to_string(),
            ),
        ]));
        let adapter = GitHubAgentAdapter::new(client.clone());
        assert!(adapter.withdraw_delivery("PR_3", action).await.is_err());
        assert_eq!(client.executor.calls.lock().unwrap().len(), 1);
        assert!(adapter.withdraw_delivery("PR_3", action).await.is_err());
        adapter.withdraw_delivery("PR_3", action).await.unwrap();
        let calls = client.executor.calls.lock().unwrap();
        let payload: Value = serde_json::from_str(calls[0].input_body.as_ref().unwrap()).unwrap();
        assert!(payload["query"].as_str().unwrap().contains(field));
        assert_eq!(payload["variables"], json!({"id":"PR_3"}));
    }
}

fn response(fields: Value) -> GhCommandOutput {
    let mut repository = fields;
    repository["nameWithOwner"] = json!(REPO);
    http_200_with_headers("", &json!({"data":{"repository":repository}}).to_string())
}

fn bot() -> Value {
    json!({"__typename":"Bot","login":"agent"})
}

fn page(nodes: &Value, more: bool) -> GhCommandOutput {
    let cursor = if more { "next" } else { "last" };
    response(json!({"pullRequests":{"nodes":nodes,"totalCount":3,
        "pageInfo":{"hasNextPage":more,"endCursor":cursor}}}))
}

#[tokio::test]
async fn pending_scan_continues_past_other_authors_and_open_scan_omits_index() {
    let client = Arc::new(check_client(vec![
        page(
            &json!([{"number":1,"author":{"login":"other","__typename":"User"},"state":"OPEN"}]),
            true,
        ),
        page(
            &json!([{"number":2,"author":bot(),"state":"CLOSED"},
                    {"number":3,"author":bot(),"state":"MERGED"}]),
            false,
        ),
        page(&json!([{"number":4,"author":bot(),"state":"OPEN"}]), true),
    ]));
    let adapter = GitHubAgentAdapter::new(client.clone());
    let first = adapter
        .delivery_page(REPO, "Agent[bot]", DeliveryScan::Pending, None)
        .await
        .unwrap();
    assert_eq!(first.numbers, [] as [u64; 0]);
    let next = first.next.unwrap();
    let last = adapter
        .delivery_page(REPO, "agent[bot]", DeliveryScan::Pending, Some(&next))
        .await
        .unwrap();
    assert_eq!(last.numbers, [2, 3]);
    assert!(last.next.is_none());
    let open = adapter
        .delivery_page(REPO, "agent[bot]", DeliveryScan::Open, None)
        .await
        .unwrap();
    assert_eq!(open.numbers, [4]);
    let calls = client.executor.calls.lock().unwrap();
    let payload =
        |i: usize| serde_json::from_str::<Value>(calls[i].input_body.as_ref().unwrap()).unwrap();
    assert_eq!(payload(1)["variables"]["after"], "next");
    assert_eq!(payload(1)["variables"]["labels"], json!([LABEL_PENDING]));
    assert_eq!(
        payload(1)["variables"]["states"],
        json!(["OPEN", "CLOSED", "MERGED"])
    );
    assert!(payload(2)["variables"]["labels"].is_null());
    assert_eq!(payload(2)["variables"]["states"], json!(["OPEN"]));
}

#[tokio::test]
async fn discovery_skips_null_authors_but_rejects_missing_authors() {
    for scan in [DeliveryScan::Open, DeliveryScan::Pending] {
        let adapter = GitHubAgentAdapter::new(Arc::new(check_client(vec![
            page(
                &json!([{"number":1,"author":null,"state":"OPEN"},
                        {"number":2,"author":bot(),"state":"OPEN"}]),
                true,
            ),
            page(&json!([{"number":3,"author":bot(),"state":"OPEN"}]), false),
            page(&json!([{"number":1,"state":"OPEN"}]), true),
        ])));
        let first = adapter
            .delivery_page(REPO, "agent[bot]", scan, None)
            .await
            .unwrap();
        assert_eq!(first.numbers, [2]);
        let last = adapter
            .delivery_page(REPO, "agent[bot]", scan, first.next.as_ref())
            .await
            .unwrap();
        assert_eq!(last.numbers, [3]);
        assert!(last.next.is_none());
        assert!(
            adapter
                .delivery_page(REPO, "agent[bot]", scan, None)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn discovery_rejects_an_incomplete_final_page_and_stalled_cursor() {
    let node = json!([{"number":1,"author":bot(),"state":"OPEN"}]);
    let adapter = GitHubAgentAdapter::new(Arc::new(check_client(vec![
        page(&node, true),
        page(&node, false),
        page(&node, true),
    ])));
    let first = adapter
        .delivery_page(REPO, "agent[bot]", DeliveryScan::Pending, None)
        .await
        .unwrap();
    let cursor = first.next.unwrap();
    assert!(
        adapter
            .delivery_page(REPO, "other", DeliveryScan::Pending, Some(&cursor))
            .await
            .is_err()
    );
    for _ in 0..2 {
        assert!(
            adapter
                .delivery_page(REPO, "agent[bot]", DeliveryScan::Pending, Some(&cursor))
                .await
                .is_err()
        );
    }
}

pub(super) fn pr() -> Value {
    json!({
        "id":"PR_3","number":3,"state":"OPEN","author":bot(),"isDraft":false,
        "title":"Change","body":"Closes #22","headRepository":{"nameWithOwner":REPO},
        "headRefName":"issue/22-work","headRefOid":"a".repeat(40),
        "baseRefName":"main","baseRefOid":"b".repeat(40),
        "labels":{"totalCount":1,"nodes":[{"name":LABEL_PENDING}]},
        "assignees":{"totalCount":0,"nodes":[]},
        "closingIssuesReferences":{"totalCount":1,"pageInfo":{"hasNextPage":false},
            "nodes":[{"number":22,"repository":{"nameWithOwner":REPO}}]},
        "createdAt":AT,"merged":false,"mergedAt":null,"mergeCommit":null,
        "autoMergeRequest":null,"mergeQueueEntry":null,
        "timelineItems":{"updatedAt":AT,"pageCount":0,"nodes":[],"pageInfo":{"hasNextPage":false}}
    })
}

fn snapshot(value: &Value) -> GhCommandOutput {
    response(json!({"pullRequest":value}))
}

fn merged() -> Value {
    let mut value = pr();
    value["state"] = json!("MERGED");
    value["merged"] = json!(true);
    value["mergedAt"] = json!(AT);
    value["mergeCommit"] = json!({"oid":"c".repeat(40)});
    value
}

#[tokio::test]
async fn only_actual_merge_on_expected_target_and_head_matches_even_after_branch_deletion() {
    let mut closed = pr();
    closed["state"] = json!("CLOSED");
    let mut retargeted = merged();
    retargeted["baseRefName"] = json!("other");
    let mut pushed = merged();
    pushed["headRefOid"] = json!("d".repeat(40));
    let client = Arc::new(check_client(vec![
        snapshot(&closed),
        snapshot(&retargeted),
        snapshot(&pushed),
        snapshot(&merged()),
        response(json!({"ref":null,"object":{"oid":"a".repeat(40),
            "parents":{"totalCount":0,"nodes":[]}}})),
    ]));
    let adapter = GitHubAgentAdapter::new(client.clone());
    let read = || adapter.delivery_pr(REPO, 3, NativeFields::None);
    let head = "a".repeat(40);
    let closed = read().await.unwrap();
    assert_eq!(closed.pr.state, "CLOSED");
    assert_eq!(closed.queue, RequestState::NotQueried);
    assert!(closed.merge_for("main", &head).is_none());
    assert!(read().await.unwrap().merge_for("main", &head).is_none());
    assert!(read().await.unwrap().merge_for("main", &head).is_none());
    let delivered = read().await.unwrap();
    assert_eq!(delivered.pr.closing_issues, Some(vec![22]));
    assert_eq!(delivered.pr.node_id.as_deref(), Some("PR_3"));
    assert_eq!(
        delivered.merge_for("main", &head).unwrap().sha,
        "c".repeat(40)
    );
    let branch = adapter
        .delivery_branch(REPO, &delivered.pr.head_ref, &head)
        .await
        .unwrap();
    assert!(branch.tip.is_none());
    for call in client.executor.calls.lock().unwrap().iter() {
        let body = call.input_body.as_ref().unwrap();
        assert!(!body.contains("mergeQueue"));
        assert!(!body.contains("autoMergeRequest"));
    }
}

fn event(kind: &str, id: &str) -> Value {
    json!({"__typename":kind,"id":id,"actor":bot(),"createdAt":AT,
        "mergeQueue":{"id":"Q"},"reason":null,"beforeCommit":{"oid":"d".repeat(40)}})
}

fn history(value: &mut Value, node: &Value, more: bool) {
    let cursor = if more { "after-add" } else { "end" };
    value["timelineItems"] = json!({"updatedAt":AT,"pageCount":1,"nodes":[node],
        "pageInfo":{"hasNextPage":more,"endCursor":cursor}});
}

fn queued(enqueuer: &Value) -> Value {
    let mut active = pr();
    active["mergeQueueEntry"] = json!({"id":"entry","mergeQueue":{"id":"Q"},"enqueuedAt":AT,
        "enqueuer":enqueuer,"state":"QUEUED",
        "baseCommit":{"oid":"b".repeat(40)},"headCommit":{"oid":"d".repeat(40)}});
    active
}

#[tokio::test]
async fn active_queue_entry_accepts_null_enqueuer_but_rejects_missing_enqueuer() {
    let active = queued(&Value::Null);
    let mut missing = active.clone();
    missing["mergeQueueEntry"]
        .as_object_mut()
        .unwrap()
        .remove("enqueuer");
    let adapter = GitHubAgentAdapter::new(Arc::new(check_client(vec![
        snapshot(&active),
        snapshot(&missing),
    ])));
    let read = || adapter.delivery_pr(REPO, 3, NativeFields::All);
    let RequestState::Active(entry) = read().await.unwrap().queue else {
        panic!("missing active queue entry")
    };
    assert_eq!(entry.id, "entry");
    assert!(entry.enqueuer.is_none());
    assert!(read().await.is_err());
}

#[tokio::test]
async fn foreign_requests_and_disappearance_preserve_server_order_not_opaque_id_order() {
    let mut active = queued(&json!({"__typename":"User","login":"other"}));
    let added = event("AddedToMergeQueueEvent", "z");
    history(&mut active, &added, false);
    let mut gone = pr();
    history(&mut gone, &added, true);
    let mut end = pr();
    history(&mut end, &event("RemovedFromMergeQueueEvent", "a"), false);
    let mut landed = merged();
    history(
        &mut landed,
        &event("RemovedFromMergeQueueEvent", "a"),
        false,
    );
    let mut auto = pr();
    auto["autoMergeRequest"] = json!({"enabledAt":AT,"enabledBy":bot(),"mergeMethod":"SQUASH"});
    history(
        &mut auto,
        &event("AutoSquashEnabledEvent", "enabled"),
        false,
    );
    let client = Arc::new(check_client(vec![
        snapshot(&active),
        snapshot(&gone),
        snapshot(&end),
        snapshot(&landed),
        snapshot(&auto),
    ]));
    let adapter = GitHubAgentAdapter::new(client.clone());
    let read = || adapter.delivery_pr(REPO, 3, NativeFields::All);
    let initial = read().await.unwrap();
    let RequestState::Active(entry) = initial.queue else {
        panic!("missing active queue entry")
    };
    assert_eq!(entry.enqueuer.unwrap().login, "other");
    assert_eq!(entry.head_sha, Some("d".repeat(40)));
    let removed = read().await.unwrap();
    assert_eq!(removed.queue, RequestState::Absent);
    assert_eq!(removed.events[0].id, "z");
    assert_eq!(removed.events[1].id, "a");
    assert!(matches!(
        removed.events[1].kind,
        DeliveryEventKind::Removed { .. }
    ));
    assert!(removed.merge_for("main", &"a".repeat(40)).is_none());
    let delivered = read().await.unwrap();
    assert_eq!(
        delivered.merge_for("main", &"a".repeat(40)).unwrap().sha,
        "c".repeat(40)
    );
    let auto = adapter
        .delivery_pr(REPO, 3, NativeFields::AutoMerge)
        .await
        .unwrap();
    let RequestState::Active(request) = auto.auto_merge else {
        panic!("missing auto-merge")
    };
    assert_eq!(request.enabled_by.unwrap().login, "agent[bot]");
    assert_eq!(auto.queue, RequestState::NotQueried);
    let calls = client.executor.calls.lock().unwrap();
    assert!(calls[2].input_body.as_ref().unwrap().contains("after-add"));
    assert!(!calls[4].input_body.as_ref().unwrap().contains("mergeQueue"));
}

#[tokio::test]
async fn cancellation_is_evidence_only_with_a_stable_paged_snapshot() {
    let mut first = pr();
    history(&mut first, &event("AutoMergeEnabledEvent", "enabled"), true);
    let mut last = pr();
    let disabled = json!({"__typename":"AutoMergeDisabledEvent","id":"disabled","createdAt":AT,
        "actor":{"__typename":"User","login":"maintainer"},"reason":"Stopped","reasonCode":"MANUAL"});
    history(&mut last, &disabled, false);
    let mut changed = last.clone();
    changed["headRefOid"] = json!("e".repeat(40));
    let adapter = GitHubAgentAdapter::new(Arc::new(check_client(vec![
        snapshot(&first),
        snapshot(&changed),
        snapshot(&first),
        snapshot(&last),
    ])));
    let read = || adapter.delivery_pr(REPO, 3, NativeFields::AutoMerge);
    assert!(read().await.is_err());
    let observed = read().await.unwrap();
    assert_eq!(observed.auto_merge, RequestState::Absent);
    assert_eq!(
        observed.events[1].actor.as_ref().unwrap().login,
        "maintainer"
    );
    assert!(matches!(&observed.events[1].kind,
        DeliveryEventKind::Disabled { reason_code: Some(code), .. } if code == "MANUAL"));
}

#[tokio::test]
async fn partial_missing_contradictory_or_throttled_reads_never_confirm_an_outcome() {
    let mut incomplete = merged();
    incomplete["mergeCommit"] = Value::Null;
    let mut inconsistent = merged();
    inconsistent["merged"] = json!(false);
    let mut missing = pr();
    missing.as_object_mut().unwrap().remove("mergeQueueEntry");
    let mut truncated = pr();
    history(&mut truncated, &event("AddedToMergeQueueEvent", "1"), true);
    let responses = vec![
        http_200_with_headers(
            "",
            &json!({"data":{"repository":{"nameWithOwner":REPO,"pullRequest":merged()}},
            "errors":[{"type":"FORBIDDEN","message":"denied"}]})
            .to_string(),
        ),
        snapshot(&incomplete),
        snapshot(&inconsistent),
        snapshot(&missing),
        snapshot(&truncated),
        forbidden_response("", "{}"),
        forbidden_response("X-RateLimit-Remaining: 0\r\nRetry-After: 180\r\n", "{}"),
    ];
    let client = Arc::new(check_client(responses).with_max_pagination_pages(1));
    let adapter = GitHubAgentAdapter::new(client.clone());
    for _ in 0..5 {
        assert!(
            adapter
                .delivery_pr(REPO, 3, NativeFields::All)
                .await
                .is_err()
        );
    }
    for code in ["403", "429"] {
        let error = adapter
            .delivery_pr(REPO, 3, NativeFields::All)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(code), "{error}");
    }
    assert!(adapter.delivery_retry_after() > std::time::Duration::from_mins(2));
    assert!(client.executor.responses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn branch_history_and_reopened_issue_remain_independent_of_merge_status() {
    let head = "a".repeat(40);
    let base = "b".repeat(40);
    let parent = "c".repeat(40);
    let client = Arc::new(check_client(vec![
        response(
            json!({"ref":{"prefix":"refs/heads/","name":"issue/22-work","target":{"oid":"d".repeat(40)}},
            "object":{"oid":head,"parents":{"totalCount":2,"nodes":[{"oid":parent},{"oid":base}]}}}),
        ),
        http_200_with_headers(
            "",
            &json!({"base_commit":{"sha":base},"merge_base_commit":{"sha":base},
            "status":"ahead"})
            .to_string(),
        ),
        response(
            json!({"issue":{"number":22,"state":"OPEN","stateReason":"REOPENED",
            "timelineItems":{"nodes":[{"id":"R","createdAt":AT}],"pageCount":1,"pageInfo":{"hasNextPage":false}}}}),
        ),
    ]));
    let adapter = GitHubAgentAdapter::new(client);
    let branch = adapter
        .delivery_branch(REPO, "issue/22-work", &head)
        .await
        .unwrap();
    assert_ne!(branch.tip.as_ref(), Some(&head));
    assert_eq!(branch.parents, [parent, base.clone()]);
    assert!(
        adapter
            .delivery_is_ancestor(REPO, &base, &head)
            .await
            .unwrap()
    );
    let issue = adapter.delivery_issue(REPO, 22).await.unwrap();
    assert_eq!(issue.last_reopen.unwrap().id, "R");
    assert_eq!(issue.state, fabrica_core::backlog::LiveIssueState::Open);
}

#[tokio::test]
async fn legacy_closure_differs_from_conflicting_disposition_or_missing_evidence() {
    use fabrica_core::backlog::{IssueStateReason, LiveIssueState};
    let mut issue = json!({"number":22,"state":"CLOSED","stateReason":null,
        "timelineItems":{"nodes":[],"pageCount":0,"pageInfo":{"hasNextPage":false}}});
    let legacy = response(json!({"issue":issue}));
    issue["stateReason"] = json!("NOT_PLANNED");
    let rejected = response(json!({"issue":issue}));
    issue.as_object_mut().unwrap().remove("stateReason");
    let adapter = GitHubAgentAdapter::new(Arc::new(check_client(vec![
        legacy,
        rejected,
        response(json!({"issue":issue})),
        response(json!({"object":{"oid":"a".repeat(40),"parents":{"totalCount":0,"nodes":[]}}})),
    ])));
    let read = || adapter.delivery_issue(REPO, 22);
    assert_eq!(
        read().await.unwrap().state,
        LiveIssueState::Closed { state_reason: None }
    );
    assert_eq!(
        read().await.unwrap().state,
        LiveIssueState::Closed {
            state_reason: Some(IssueStateReason::NotPlanned)
        }
    );
    assert!(read().await.is_err());
    assert!(
        adapter
            .delivery_branch(REPO, "issue/22-work", &"a".repeat(40))
            .await
            .is_err()
    );
}
