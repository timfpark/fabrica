use super::*;
use crate::runner::delivery::DeliveryWrite;
use fabrica_core::agent::LABEL_PENDING;
use fabrica_core::marker::delivery::{DeliveryOperation, DeliveryPhase, DeliveryTarget};
use std::fmt::Write as _;

mod ejection;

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
    runner_at(gh, telemetry, target().target_sha)
}

fn runner_at(
    gh: &Arc<FakeGitHub>,
    telemetry: Arc<RecordingTelemetry>,
    base: String,
) -> IssueAgentRunner {
    let git = FakeGitWorkspace::new();
    *git.remote_branch.lock().unwrap() = Ok(Some(base));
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

async fn record(runner: &mut IssueAgentRunner, target: &DeliveryTarget, phase: DeliveryPhase) {
    let checkpoint = target.checkpoint(phase);
    assert!(matches!(
        runner.record_delivery(&checkpoint).await.unwrap(),
        DeliveryWrite::Recorded(r) if r.checkpoint == checkpoint
    ));
}

async fn retire_and_clean_up(runner: &mut IssueAgentRunner, target: &DeliveryTarget) {
    record(runner, target, DeliveryPhase::Retired).await;
    let snapshot = runner.reconcile_delivery_index(target).await.unwrap();
    assert!(!snapshot.indexed);
}

#[tokio::test]
async fn moved_head_requires_retirement_before_another_delivery() {
    for operation in [
        DeliveryOperation::Update,
        DeliveryOperation::AutoMerge,
        DeliveryOperation::MergeQueue,
    ] {
        let gh = github();
        let mut runner = runner(&gh, RecordingTelemetry::new());
        let old = DeliveryTarget {
            operation,
            ..target()
        };
        record(&mut runner, &old, DeliveryPhase::Intent).await;
        if operation == DeliveryOperation::Update {
            record(&mut runner, &old, DeliveryPhase::Accepted).await;
        }
        let next = DeliveryTarget {
            head_sha: "d".repeat(40),
            ..target()
        };
        gh.0.lock().unwrap().open_prs[0]
            .head_sha
            .clone_from(&next.head_sha);
        let prior = runner.read_delivery(&old).await.unwrap();
        assert_eq!(prior.record.unwrap().checkpoint.target, old);
        for phase in [
            DeliveryPhase::Intent,
            DeliveryPhase::Accepted,
            DeliveryPhase::Followup,
        ] {
            assert!(
                runner
                    .record_delivery(&old.checkpoint(phase))
                    .await
                    .is_err()
            );
        }
        let intent = next.checkpoint(DeliveryPhase::Intent);
        assert!(runner.record_delivery(&intent).await.is_err());
        retire_and_clean_up(&mut runner, &old).await;
        record(&mut runner, &next, DeliveryPhase::Intent).await;
        assert!(runner.reconcile_delivery_index(&old).await.is_err());
        assert!(runner.read_delivery(&next).await.unwrap().indexed);
    }
}

#[tokio::test]
async fn moved_head_with_lost_index_can_retire_but_not_repair_or_advance() {
    let gh = github();
    let mut runner = runner(&gh, RecordingTelemetry::new());
    let t = target();
    gh.0.lock().unwrap().pr_head_sha_on_get.insert(
        t.pr,
        VecDeque::from([t.head_sha.clone(), t.head_sha.clone(), "d".repeat(40)]),
    );
    assert!(
        runner
            .record_delivery(&t.checkpoint(DeliveryPhase::Intent))
            .await
            .is_err()
    );
    gh.0.lock().unwrap().open_prs[0].labels.clear();
    assert!(runner.reconcile_delivery_index(&t).await.is_err());
    retire_and_clean_up(&mut runner, &t).await;
    assert_eq!(gh.0.lock().unwrap().added_labels.len(), 1);
}

#[tokio::test]
async fn retired_update_allows_distinct_work_but_not_merge_reentry_on_same_head() {
    for operation in [
        DeliveryOperation::AutoMerge,
        DeliveryOperation::MergeQueue,
        DeliveryOperation::Update,
    ] {
        let gh = github();
        let mut first = runner(&gh, RecordingTelemetry::new());
        let update = DeliveryTarget {
            operation: DeliveryOperation::Update,
            ..target()
        };
        record(&mut first, &update, DeliveryPhase::Intent).await;
        retire_and_clean_up(&mut first, &update).await;
        assert!(matches!(
            first
                .record_delivery(&update.checkpoint(DeliveryPhase::Intent))
                .await
                .unwrap(),
            DeliveryWrite::Observe(_)
        ));
        let mut next = DeliveryTarget {
            operation,
            ..target()
        };
        if operation == DeliveryOperation::Update {
            next.target_sha = "c".repeat(40);
        }
        let mut resumed = runner_at(&gh, RecordingTelemetry::new(), next.target_sha.clone());
        record(&mut resumed, &next, DeliveryPhase::Intent).await;
        if operation != DeliveryOperation::Update {
            retire_and_clean_up(&mut resumed, &next).await;
            next.operation = if operation == DeliveryOperation::AutoMerge {
                DeliveryOperation::MergeQueue
            } else {
                DeliveryOperation::AutoMerge
            };
            assert!(
                resumed
                    .record_delivery(&next.checkpoint(DeliveryPhase::Intent))
                    .await
                    .is_err()
            );
        }
    }
}

#[tokio::test]
async fn retired_merge_allows_base_update_but_requires_new_head_for_merge_reentry() {
    for operation in [DeliveryOperation::AutoMerge, DeliveryOperation::MergeQueue] {
        let gh = github();
        let mut first = runner(&gh, RecordingTelemetry::new());
        let merge = DeliveryTarget {
            operation,
            ..target()
        };
        record(&mut first, &merge, DeliveryPhase::Intent).await;
        retire_and_clean_up(&mut first, &merge).await;

        let update = DeliveryTarget {
            operation: DeliveryOperation::Update,
            target_sha: "c".repeat(40),
            ..merge
        };
        let mut resumed = runner_at(&gh, RecordingTelemetry::new(), update.target_sha.clone());
        record(&mut resumed, &update, DeliveryPhase::Intent).await;
        retire_and_clean_up(&mut resumed, &update).await;

        let mut retry = DeliveryTarget {
            operation,
            ..update
        };
        assert!(
            resumed
                .record_delivery(&retry.checkpoint(DeliveryPhase::Intent))
                .await
                .is_err()
        );
        retry.head_sha = "d".repeat(40);
        gh.0.lock().unwrap().open_prs[0]
            .head_sha
            .clone_from(&retry.head_sha);
        record(&mut resumed, &retry, DeliveryPhase::Intent).await;
    }
}

#[tokio::test]
async fn done_merge_blocks_new_delivery_even_on_a_new_head() {
    let gh = github();
    let mut runner = runner(&gh, RecordingTelemetry::new());
    let merge = target();
    for phase in [
        DeliveryPhase::Intent,
        DeliveryPhase::Followup,
        DeliveryPhase::Done,
    ] {
        record(&mut runner, &merge, phase).await;
    }
    assert!(
        !runner
            .reconcile_delivery_index(&merge)
            .await
            .unwrap()
            .indexed
    );

    let head_sha = "d".repeat(40);
    gh.0.lock().unwrap().open_prs[0]
        .head_sha
        .clone_from(&head_sha);
    for operation in [
        DeliveryOperation::Update,
        DeliveryOperation::AutoMerge,
        DeliveryOperation::MergeQueue,
    ] {
        let next = DeliveryTarget {
            head_sha: head_sha.clone(),
            operation,
            ..target()
        };
        assert!(
            runner
                .record_delivery(&next.checkpoint(DeliveryPhase::Intent))
                .await
                .is_err()
        );
    }
    let state = gh.0.lock().unwrap();
    assert_eq!(state.added_labels.len(), 1);
    assert_eq!(state.posted_comments.len(), 3);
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
    gh.0.lock()
        .unwrap()
        .pr_conversation_comments
        .insert(t.pr, vec![intent, comment("9", 1, DeliveryPhase::Retired)]);
    assert!(runner.read_delivery(&t).await.is_err());
}
