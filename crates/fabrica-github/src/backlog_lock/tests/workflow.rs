use super::*;
use fabrica_core::security_review::{WatermarkError, WorkflowWatermark, WorkflowWatermarkStore};
use fabrica_core::telemetry::WorkflowId;

const REPO: &str = "example-org/example-repo";
const START: &str = "2026-12-10T18:30:00Z";
const DATE: &str = "Thu, 10 Dec 2026 18:30:00 GMT";
const LATER: &str = "Thu, 10 Dec 2026 18:40:00 GMT";
const LOCK: &str = "refs/fabrica/locks/security_review";
const MARK: &str = "refs/fabrica/watermarks/security_review";
const V1: &str = "1111111111111111111111111111111111111111";
const V2: &str = "2222222222222222222222222222222222222222";

fn client<'a>(
    gh: &'a GhClient<ScriptedGhExecutor>,
    sink: &'a RecordingSink,
) -> BacklogLockClient<'a, ScriptedGhExecutor, DeterministicRuntime> {
    BacklogLockClient::with_runtime(
        gh,
        REPO,
        Some("main".into()),
        LocksConfig {
            max_acquire_attempts: 1,
            ..LocksConfig::default()
        },
        "agent-alpha",
        "run-0001",
        sink,
        &NoopMetricsSinkPort,
        test_corr(),
        DeterministicRuntime::new(vec![], START.parse().unwrap()),
    )
    .for_workflow(&WorkflowId::security_review(), 900)
    .unwrap()
}

fn lookup(sha: &str) -> GhCommandOutput {
    http_resp(
        200,
        "OK",
        LATER,
        &json!({"object": {"sha": sha}}).to_string(),
    )
}

fn acquired(extra: Vec<GhCommandOutput>) -> GhClient<ScriptedGhExecutor> {
    let mut responses = vec![
        tree_sha_resp(),
        commit_resp("first", START, ""),
        http_resp(201, "Created", DATE, "{}"),
    ];
    responses.extend(extra);
    GhClient::with_executor(
        ScriptedGhExecutor::new(responses),
        None,
        SecretRedactor::new(),
    )
    .without_sleep()
}

fn body(call: &RecordedCall) -> serde_json::Value {
    serde_json::from_str(call.input_body.as_deref().unwrap()).unwrap()
}

#[tokio::test]
async fn workflow_names_are_independent_and_cannot_replace_reserved_locks() {
    let gh = acquired(vec![]);
    let sink = RecordingSink::new();
    for name in ["runner", "backlog"] {
        assert!(matches!(
            client(&gh, &sink).for_workflow(&WorkflowId::new(name).unwrap(), 450),
            Err(LockError::InvalidWorkflowLock)
        ));
    }
    let workflow = WorkflowId::new("queue-care").unwrap();
    let lock = client(&gh, &sink).for_workflow(&workflow, 450).unwrap();
    let lease = lock.acquire(LockPurpose::Groom, None).await.unwrap();
    assert_eq!(lease.lock_ref, "refs/fabrica/locks/queue-care");
    let calls = gh.executor_for_test().calls();
    let metadata = LockCommitMetadata::parse_for_ref(
        body(&calls[1])["message"].as_str().unwrap(),
        &lease.lock_ref,
    )
    .unwrap();
    assert_eq!(metadata.ttl_seconds, 450);
    assert_eq!(body(&calls[2])["ref"], lease.lock_ref);
}

#[tokio::test]
async fn workflow_contention_uses_own_ttl_even_for_malformed_or_foreign_metadata() {
    let meta = LockCommitMetadata::new(
        "other",
        "peer",
        "run",
        LockPurpose::SecurityReview,
        None,
        START.parse().unwrap(),
        900,
    );
    for message in [
        meta.format_message(),
        "bad".into(),
        meta.format_message()
            .replace("locks/security_review", "locks/other")
            .replace("ttl_seconds: 900", "ttl_seconds: 60"),
    ] {
        let exec = ScriptedGhExecutor::new(vec![
            tree_sha_resp(),
            commit_resp("mine", START, ""),
            http_resp(422, "Conflict", DATE, "{}"),
            lookup("other"),
            commit_resp("other", START, &message),
        ]);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let lock = client(&gh, &sink);
        assert!(matches!(
            lock.acquire(LockPurpose::SecurityReview, None).await,
            Err(LockError::AcquireExhausted { .. })
        ));
        assert!(
            sink.events()
                .iter()
                .any(|e| e.event == events::LOCK_CONTENTION
                    && e.fields["lock_ref"] == LOCK
                    && e.fields["expired"] == false)
        );
        assert_eq!(lock.runtime().sleeps(), Vec::<u64>::new());
    }
}

#[tokio::test]
async fn workflow_renewal_advances_fence_and_release_only_on_success() {
    for status in [200, 404, 422] {
        let mut responses = vec![
            lookup("first"),
            commit_resp("second", "2026-12-10T18:40:01Z", ""),
            http_resp(status, "Result", LATER, "{}"),
        ];
        if status == 200 {
            responses.extend([
                http_resp(
                    200,
                    "OK",
                    "Thu, 10 Dec 2026 18:45:01 GMT",
                    r#"{"object":{"sha":"second"}}"#,
                ),
                lookup("second"),
                http_resp(204, "Deleted", LATER, ""),
            ]);
        }
        let gh = acquired(responses);
        let sink = RecordingSink::new();
        let lock = client(&gh, &sink);
        let mut lease = lock
            .acquire(LockPurpose::SecurityReview, None)
            .await
            .unwrap();
        let outcome = lock.renew(&mut lease).await;
        if status == 200 {
            outcome.unwrap();
            assert_eq!(lease.lock_sha, "second");
            assert_eq!(lock.verify_pre_write_fencing(&lease).await.unwrap(), 600);
            assert!(lock.release(lease).await.unwrap().verified);
        } else {
            assert!(matches!(outcome, Err(LockError::OwnershipLost { .. })));
            assert_eq!(lease.lock_sha, "first");
            assert_eq!(
                lease.committer_date,
                START.parse::<DateTime<Utc>>().unwrap()
            );
            assert!(
                sink.events()
                    .iter()
                    .any(|e| e.event == events::LOCK_OWNERSHIP_LOST
                        && e.fields["phase"] == "renew"
                        && e.fields["lock_ref"] == LOCK)
            );
            assert!(matches!(
                lock.verify_pre_write_fencing(&lease).await,
                Err(LockError::OwnershipLost { .. })
            ));
        }
        let calls = gh.executor_for_test().calls();
        assert_eq!(body(&calls[2])["ref"], LOCK);
        let commit = body(&calls[4]);
        assert_eq!(commit["parents"], json!(["first"]));
        assert_eq!(commit["tree"], "tree-sha-0001");
        let mut original =
            LockCommitMetadata::parse_message(body(&calls[1])["message"].as_str().unwrap())
                .unwrap();
        original.stamp_renewal("2026-12-10T18:40:00Z".parse().unwrap());
        assert_eq!(commit["message"], original.format_message());
        assert_eq!(calls[5].method, "PATCH");
        assert_eq!(calls[5].endpoint, format!("/repos/{REPO}/git/{LOCK}"));
        assert_eq!(body(&calls[5]), json!({"sha": "second", "force": false}));
        assert!(
            calls
                .iter()
                .filter(|call| call.endpoint.contains("/locks/"))
                .all(|call| call.endpoint.ends_with("/locks/security_review"))
        );
    }
}

#[tokio::test]
async fn workflow_renewal_does_not_revive_a_lease_after_the_ttl_margin() {
    let gh = acquired(vec![
        lookup("first"),
        commit_resp("late", "2026-12-10T18:44:55Z", ""),
    ]);
    let sink = RecordingSink::new();
    let lock = client(&gh, &sink);
    let mut lease = lock
        .acquire(LockPurpose::SecurityReview, None)
        .await
        .unwrap();
    assert!(matches!(
        lock.renew(&mut lease).await,
        Err(LockError::InsufficientTtl {
            remaining_ttl_seconds: 5,
            ..
        })
    ));
    let store = GitRefWorkflowWatermarkStore::new(&lock, Some(&lease));
    let cursor = mark();
    assert!(matches!(
        store.write(REPO, &cursor.workflow, None, &cursor).await,
        Err(WatermarkError::LeaseLost)
    ));
    assert!(
        !gh.executor_for_test()
            .calls()
            .iter()
            .any(|call| call.method == "PATCH")
    );
}

fn mark() -> WorkflowWatermark {
    WorkflowWatermark::first_attempt(
        WorkflowId::security_review(),
        START.parse().unwrap(),
        "run".into(),
        "worker".into(),
    )
}

#[tokio::test]
async fn workflow_watermarks_create_read_and_advance_with_a_fresh_lock_fence() {
    let mut cursor = mark();
    let workflow = cursor.workflow.clone();
    let gh = acquired(vec![
        http_resp(404, "Missing", DATE, "{}"),
        commit_resp(V1, START, ""),
        lookup("first"),
        http_resp(201, "Created", DATE, "{}"),
        lookup(V1),
        commit_resp(V1, START, &serde_json::to_string(&cursor).unwrap()),
        lookup(V1),
        commit_resp(V2, START, ""),
        lookup("first"),
        http_resp(200, "OK", DATE, "{}"),
    ]);
    let sink = RecordingSink::new();
    let lock = client(&gh, &sink);
    let lease = lock
        .acquire(LockPurpose::SecurityReview, None)
        .await
        .unwrap();
    let discovery = GitRefWorkflowWatermarkStore::new(&lock, None);
    assert!(discovery.read(REPO, &workflow).await.unwrap().is_none());
    assert!(matches!(
        discovery.write(REPO, &workflow, None, &cursor).await,
        Err(WatermarkError::LeaseLost)
    ));
    let store: &dyn WorkflowWatermarkStore =
        &GitRefWorkflowWatermarkStore::new(&lock, Some(&lease));
    assert_eq!(
        store.write(REPO, &workflow, None, &cursor).await.unwrap(),
        V1
    );
    let read = store.read(REPO, &workflow).await.unwrap().unwrap();
    assert_eq!(read.version, V1);
    assert_eq!(read.watermark, cursor);
    cursor.subsystem_cursor = 2;
    assert_eq!(
        store
            .write(REPO, &workflow, Some(&read.version), &cursor)
            .await
            .unwrap(),
        V2
    );
    let calls = gh.executor_for_test().calls();
    assert_eq!(body(&calls[4])["parents"], json!([]));
    assert_eq!(body(&calls[4])["tree"], "tree-sha-0001");
    assert_eq!(body(&calls[6]), json!({"ref": MARK, "sha": V1}));
    assert_eq!(body(&calls[10])["parents"], json!([V1]));
    assert_eq!(
        body(&calls[10])["message"],
        serde_json::to_string(&cursor).unwrap()
    );
    for index in [5, 11] {
        assert_eq!(
            calls[index].endpoint,
            format!("/repos/{REPO}/git/ref/fabrica/locks/security_review")
        );
    }
    assert_eq!(calls[12].method, "PATCH");
    assert_eq!(calls[12].endpoint, format!("/repos/{REPO}/git/{MARK}"));
    assert_eq!(body(&calls[12]), json!({"sha": V2, "force": false}));
}

#[tokio::test]
async fn workflow_watermarks_reject_wrong_scope_stale_versions_races_and_lost_leases() {
    let gh = acquired(vec![
        lookup(V2),
        commit_resp(V2, START, "invalid"),
        lookup(V2),
        commit_resp(V1, START, ""),
        lookup("first"),
        http_resp(422, "Conflict", DATE, "{}"),
        lookup(V1),
        commit_resp(V2, START, ""),
        lookup("first"),
        http_resp(422, "Conflict", DATE, "{}"),
        lookup(V1),
        commit_resp(V2, START, ""),
        lookup("peer"),
    ]);
    let sink = RecordingSink::new();
    let lock = client(&gh, &sink);
    let lease = lock
        .acquire(LockPurpose::SecurityReview, None)
        .await
        .unwrap();
    let store = GitRefWorkflowWatermarkStore::new(&lock, Some(&lease));
    let cursor = mark();
    let workflow = &cursor.workflow;
    assert!(matches!(
        store.read(REPO, workflow).await,
        Err(WatermarkError::Invalid)
    ));
    assert!(matches!(
        store
            .write(REPO, &WorkflowId::feature_delivery(), None, &cursor)
            .await,
        Err(WatermarkError::Invalid)
    ));
    assert!(matches!(
        store.write("another/repo", workflow, None, &cursor).await,
        Err(WatermarkError::Invalid)
    ));
    for expected in [Some(V1), None, Some(V1)] {
        assert!(matches!(
            store.write(REPO, workflow, expected, &cursor).await,
            Err(WatermarkError::Conflict)
        ));
    }
    assert!(matches!(
        store.write(REPO, workflow, Some(V1), &cursor).await,
        Err(WatermarkError::LeaseLost)
    ));
    assert_eq!(
        gh.executor_for_test()
            .calls()
            .iter()
            .filter(|call| call.method == "PATCH")
            .count(),
        1
    );
}
