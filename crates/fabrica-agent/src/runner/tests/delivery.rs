use super::*;
use crate::runner::delivery::DeliveryWrite;
use fabrica_core::agent::LABEL_PENDING;
use fabrica_core::marker::delivery::{DeliveryOperation, DeliveryPhase, DeliveryTarget};
use std::fmt::Write as _;

fn target() -> DeliveryTarget {
    DeliveryTarget {
        repo: "example-org/example-repo".into(),
        pr: 23,
        issue: 17,
        head_sha: "a".repeat(40),
        target_sha: "b".repeat(40),
        operation: DeliveryOperation::MergeQueue,
    }
}

fn github() -> Arc<FakeGitHub> {
    let t = target();
    let mut pr = make_pr(t.pr, t.issue, "agent-alpha", &t.head_sha, &[], &[]);
    write!(
        pr.body,
        "\n<!-- fabrica:trace v=1 issue=17 trace_id={} claimed_at=2026-12-10T14:00:00Z -->",
        compute_issue_trace_id(&t.repo, t.issue)
    )
    .unwrap();
    FakeGitHub::new(FakeGitHubState {
        open_prs: vec![pr],
        ..Default::default()
    })
}

fn runner(gh: &Arc<FakeGitHub>, telemetry: Arc<RecordingTelemetry>) -> IssueAgentRunner {
    let git = FakeGitWorkspace::new();
    *git.remote_branch.lock().unwrap() = Ok(Some(target().target_sha));
    make_runner(
        FabricaConfig::default(),
        gh.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git,
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry,
    )
}

#[tokio::test]
async fn crash_after_intent_repairs_only_the_index_then_finishes_once() {
    let gh = github();
    let t = target();
    let intent = t.checkpoint(DeliveryPhase::Intent);
    let mut first = runner(&gh, RecordingTelemetry::new());
    assert!(matches!(
        first.record_delivery(&intent).await.unwrap(),
        DeliveryWrite::Recorded(_)
    ));
    drop(first);
    gh.0.lock().unwrap().open_prs[0].labels.clear();
    let mut next = runner(&gh, RecordingTelemetry::new());
    assert!(matches!(
        next.record_delivery(&intent).await.unwrap(),
        DeliveryWrite::Observe(_)
    ));
    assert!(!next.read_delivery(&t).await.unwrap().indexed);
    let mut changed = t.clone();
    changed.operation = DeliveryOperation::AutoMerge;
    assert!(
        next.record_delivery(&changed.checkpoint(DeliveryPhase::Intent))
            .await
            .is_err()
    );
    assert!(next.reconcile_delivery_index(&t).await.unwrap().indexed);
    assert_eq!(gh.0.lock().unwrap().posted_comments.len(), 1);
    for phase in [
        DeliveryPhase::Accepted,
        DeliveryPhase::Followup,
        DeliveryPhase::Done,
    ] {
        let checkpoint = t.checkpoint(phase);
        assert!(matches!(
            next.record_delivery(&checkpoint).await.unwrap(),
            DeliveryWrite::Recorded(_)
        ));
        assert!(matches!(
            next.record_delivery(&checkpoint).await.unwrap(),
            DeliveryWrite::Observe(_)
        ));
    }
    assert!(next.read_delivery(&t).await.unwrap().indexed);
    assert!(!next.reconcile_delivery_index(&t).await.unwrap().indexed);
    assert!(!next.reconcile_delivery_index(&t).await.unwrap().indexed);
    assert!(matches!(
        next.record_delivery(&intent).await.unwrap(),
        DeliveryWrite::Observe(_)
    ));
    let state = gh.0.lock().unwrap();
    assert_eq!(state.posted_comments.len(), 4);
    assert_eq!(state.removed_labels, [(t.pr, LABEL_PENDING.into())]);
    assert_eq!(state.added_labels.len(), 2);
}

#[tokio::test]
async fn index_only_and_failed_label_readback_never_start_work() {
    let gh = github();
    let t = target();
    let mut runner = runner(&gh, RecordingTelemetry::new());
    gh.0.lock().unwrap().get_pr_errors = VecDeque::from([None, Some("read-back failed".into())]);
    let intent = t.checkpoint(DeliveryPhase::Intent);
    assert!(runner.record_delivery(&intent).await.is_err());
    let snapshot = runner.read_delivery(&t).await.unwrap();
    assert!(snapshot.indexed && snapshot.record.is_none());
    for phase in [
        DeliveryPhase::Intent,
        DeliveryPhase::Accepted,
        DeliveryPhase::Retired,
    ] {
        assert!(runner.record_delivery(&t.checkpoint(phase)).await.is_err());
    }
    assert!(runner.reconcile_delivery_index(&t).await.is_err());
    let state = gh.0.lock().unwrap();
    assert!(state.posted_comments.is_empty() && state.removed_labels.is_empty());
}

#[tokio::test]
async fn lost_intent_readback_requires_observation_and_retirement_before_cleanup() {
    let gh = github();
    let t = target();
    let mut runner = runner(&gh, RecordingTelemetry::new());
    gh.0.lock().unwrap().pr_conversation_error_on_call = Some((3, "read-back failed".into()));
    let intent = t.checkpoint(DeliveryPhase::Intent);
    assert!(runner.record_delivery(&intent).await.is_err());
    assert_eq!(gh.0.lock().unwrap().posted_comments.len(), 1);
    assert!(matches!(
        runner.record_delivery(&intent).await.unwrap(),
        DeliveryWrite::Observe(_)
    ));
    assert!(matches!(
        runner
            .record_delivery(&t.checkpoint(DeliveryPhase::Retired))
            .await
            .unwrap(),
        DeliveryWrite::Recorded(_)
    ));
    assert!(!runner.reconcile_delivery_index(&t).await.unwrap().indexed);
    assert!(matches!(
        runner.record_delivery(&intent).await.unwrap(),
        DeliveryWrite::Observe(_)
    ));
    assert_eq!(gh.0.lock().unwrap().posted_comments.len(), 2);
}

#[tokio::test]
async fn readback_requires_author_trace_and_live_lineage_and_redacts_rejections() {
    let gh = github();
    let t = target();
    let telemetry = RecordingTelemetry::new();
    let mut runner = runner(&gh, telemetry.clone());
    let mut wrong = t.clone();
    wrong.target_sha = "e".repeat(40);
    assert!(
        runner
            .record_delivery(&wrong.checkpoint(DeliveryPhase::Intent))
            .await
            .is_err()
    );
    assert_eq!(gh.0.lock().unwrap().added_labels, []);
    gh.0.lock().unwrap().comment_author = Some("sibling[bot]".into());
    assert!(
        runner
            .record_delivery(&t.checkpoint(DeliveryPhase::Intent))
            .await
            .is_err()
    );
    {
        let mut state = gh.0.lock().unwrap();
        let mut bad = state.pr_conversation_comments[&t.pr][0].clone();
        bad.id = "1002".into();
        bad.body = "<!-- fabrica:idempotency v=1 key=delivery:PRIVATE_BODY -->".into();
        bad.author_login = "agent-alpha".into();
        state
            .pr_conversation_comments
            .get_mut(&t.pr)
            .unwrap()
            .push(bad);
    }
    assert!(runner.read_delivery(&t).await.unwrap().record.is_none());
    let events = telemetry.events();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event == events::MARKER_REJECTED)
            .count(),
        2
    );
    assert!(!format!("{events:?}").contains("PRIVATE_BODY"));
    gh.0.lock().unwrap().open_prs[0].body = "Closes #17".into();
    assert!(runner.read_delivery(&t).await.is_err());
}

#[tokio::test]
async fn duplicates_preserve_first_server_deadline_and_numeric_order() {
    let gh = github();
    let t = target();
    let runner = runner(&gh, RecordingTelemetry::new());
    let comment = |id: &str, minute, phase| PrConversationComment {
        id: id.into(),
        author_login: "agent-alpha".into(),
        author_user_type: None,
        author_association: AuthorAssociation::Member,
        created_at: Utc.with_ymd_and_hms(2026, 12, 10, 15, minute, 0).unwrap(),
        body: t.checkpoint(phase).format_comment_line().unwrap(),
    };
    let intent = comment("9", 1, DeliveryPhase::Intent);
    gh.0.lock().unwrap().pr_conversation_comments.insert(
        t.pr,
        vec![
            comment("8", 2, DeliveryPhase::Intent),
            comment("10", 1, DeliveryPhase::Accepted),
            intent.clone(),
            intent.clone(),
        ],
    );
    let record = runner.read_delivery(&t).await.unwrap().record.unwrap();
    assert_eq!(record.intent_at, intent.created_at);
    assert_eq!(record.comment_id, 10);
    assert_eq!(record.checkpoint.phase, DeliveryPhase::Accepted);
    // A missing followup must not make a later done look safe to replay.
    gh.0.lock().unwrap().pr_conversation_comments.insert(
        t.pr,
        vec![intent.clone(), comment("11", 2, DeliveryPhase::Done)],
    );
    assert!(runner.read_delivery(&t).await.is_err());
    gh.0.lock().unwrap().pr_conversation_comments.insert(
        t.pr,
        vec![intent.clone(), comment("9", 1, DeliveryPhase::Retired)],
    );
    assert!(runner.read_delivery(&t).await.is_err());
    gh.0.lock()
        .unwrap()
        .pr_conversation_comments
        .insert(t.pr, vec![intent]);
    gh.0.lock().unwrap().open_prs[0].head_sha = "d".repeat(40);
    assert!(runner.read_delivery(&t).await.is_err());
}
