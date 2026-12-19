use super::*;
use fabrica_core::telemetry::METRIC_CI_WAIT_MS;
use fabrica_core::telemetry_api::project_execution_baselines;

fn status(id: u64, name: &str, completed_at: DateTime<Utc>) -> CheckRunInfo {
    CheckRunInfo {
        kind: CiCheckKind::CommitStatus,
        started_at: Some(completed_at),
        completed_at: Some(completed_at),
        ..make_check(id, name, "completed", Some("success"), None)
    }
}

fn mixed_checks() -> Vec<CheckRunInfo> {
    vec![
        status(
            1,
            "Lint",
            Utc.with_ymd_and_hms(2026, 12, 10, 14, 57, 0).unwrap(),
        ),
        make_check(2, "Build", "completed", Some("success"), Some(101)),
        status(
            3,
            "Deploy",
            Utc.with_ymd_and_hms(2026, 12, 10, 14, 59, 30).unwrap(),
        ),
    ]
}

async fn watch_ci(
    pending: Option<CheckRunInfo>,
    checks: Vec<CheckRunInfo>,
) -> Arc<RecordingTelemetry> {
    let sha = "c".repeat(40);
    let mut state = FakeGitHubState::default();
    state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    state.open_prs = vec![make_pr(95, 12, "agent-alpha", &sha, &[], &[])];
    if let Some(pending) = pending {
        // Tier 1 selects the PR, then Stage 5b observes a pending status before completion.
        state
            .check_runs_sequence
            .insert(sha.clone(), VecDeque::from([vec![], vec![pending]]));
    }
    state.check_runs.insert(sha, checks);
    let telemetry = RecordingTelemetry::new();
    let mut config = FabricaConfig::default();
    config.polling.ci_poll_interval_seconds = 10;
    let mut runner = make_runner(
        config,
        FakeGitHub::new(state),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        FakeGitWorkspace::new(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    );
    assert!(matches!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PrAwaitingReview { .. }
    ));
    telemetry
}

#[tokio::test]
async fn stage5b_already_terminal_status_only_keeps_checks_without_ci_wait() {
    let watch_start = Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap();
    for end in [watch_start - chrono::Duration::seconds(30), watch_start] {
        let telemetry = watch_ci(None, vec![status(5, "Deploy", end)]).await;
        let events = telemetry.events();
        assert!(events.iter().any(|e| e.event == events::CI_CHECK_COMPLETED));
        assert!(!events.iter().any(|e| e.event == events::CI_RUN_COMPLETED));
        assert!(
            !project_execution_baselines(&events)
                .iter()
                .any(|row| row.source == "ci_run")
        );
        assert!(
            !telemetry
                .metrics
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.name == METRIC_CI_WAIT_MS)
        );
    }
}

#[tokio::test]
async fn stage5b_keeps_genuine_zero_duration_check_run() {
    let mut check = make_check(2, "Build", "completed", Some("success"), Some(101));
    check.started_at = check.completed_at;
    let telemetry = watch_ci(None, vec![check]).await;
    assert!(
        project_execution_baselines(&telemetry.events())
            .iter()
            .any(|row| row.source == "ci_run" && row.duration_ms == 0)
    );
    assert!(
        telemetry
            .metrics
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.name == METRIC_CI_WAIT_MS && m.value == 0.0)
    );
}

#[tokio::test]
async fn stage5b_status_only_wait_starts_at_watch_and_ends_at_completion() {
    let pending = CheckRunInfo {
        kind: CiCheckKind::CommitStatus,
        ..make_check(4, "Deploy", "in_progress", None, None)
    };
    let end = Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 7).unwrap();
    let telemetry = watch_ci(Some(pending), vec![status(5, "Deploy", end)]).await;
    let run = telemetry
        .events()
        .into_iter()
        .find(|e| e.event == events::CI_RUN_COMPLETED)
        .unwrap();
    assert_eq!(
        run.fields[event_fields::CI_STARTED_AT],
        "2026-12-10T15:00:00.000Z"
    );
    assert_eq!(run.fields[event_fields::WAIT_MS], 7_000);
    let metrics = telemetry.metrics.lock().unwrap();
    let wait = metrics
        .iter()
        .find(|m| m.name == METRIC_CI_WAIT_MS)
        .unwrap();
    assert_eq!(wait.value, 7_000.0);
}

fn assert_mixed_interval(telemetry: &RecordingTelemetry) {
    let run = telemetry
        .events()
        .into_iter()
        .find(|e| e.event == events::CI_RUN_COMPLETED)
        .unwrap();
    assert_eq!(
        run.fields[event_fields::CI_STARTED_AT],
        "2026-12-10T14:58:00.000Z"
    );
    assert_eq!(
        run.fields[event_fields::CI_COMPLETED_AT],
        "2026-12-10T14:59:30.000Z"
    );
    assert_eq!(run.fields[event_fields::WAIT_MS], 90_000);
}

#[tokio::test]
async fn stage5b_status_can_extend_but_not_start_a_mixed_run() {
    let telemetry = watch_ci(None, mixed_checks()).await;
    assert_mixed_interval(&telemetry);
}

#[tokio::test]
async fn stage5b_mixed_run_without_check_start_still_emits_interval() {
    let mut checks = mixed_checks();
    checks[1].started_at = None;
    let telemetry = watch_ci(None, checks).await;
    assert!(
        telemetry.events().iter().any(|e| {
            e.event == events::CI_RUN_COMPLETED && e.fields[event_fields::WAIT_MS] == 0
        })
    );
}

async fn claim_review(checks: Vec<CheckRunInfo>) -> Arc<RecordingTelemetry> {
    let sha = "d".repeat(40);
    let mut state = FakeGitHubState::default();
    state
        .issues
        .insert(12, base_issue(12, &["agent-beta"], &[]));
    state.open_prs = vec![make_pr(
        60,
        12,
        "agent-beta",
        &sha,
        &[LABEL_NEEDS_REVIEW],
        &[],
    )];
    state.check_runs.insert(sha, checks);
    let telemetry = RecordingTelemetry::new();
    let mut runner = stage4_check_runner(
        &FakeGitHub::new(state),
        &telemetry,
        ReviewVerdict::Approve,
        1,
    );
    runner.config.review.wait_for_ci = true;
    assert!(matches!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted { .. }
    ));
    telemetry
}

#[tokio::test]
async fn review_ci_holds_partial_evidence_then_discards_a_shrinking_submission() {
    let mut state = stage4_final_check_state();
    state.final_publish_error = None;
    let head = state.open_prs[0].head_sha.clone();
    let mut complete = green_ci();
    complete.push(status(
        2,
        "Deploy",
        Utc.with_ymd_and_hms(2026, 12, 10, 14, 59, 0).unwrap(),
    ));
    let mut partial = green_ci();
    partial.push(make_check(3, "Deploy", "completed", Some("success"), None));
    complete.extend_from_slice(&partial[1..]);
    state.check_runs_sequence.insert(
        head,
        VecDeque::from([partial.clone(), complete.clone(), complete, partial]),
    );
    let telemetry = RecordingTelemetry::new();
    let github = FakeGitHub::new(state);
    let mut runner = stage4_check_runner(&github, &telemetry, ReviewVerdict::Approve, 1);
    runner.config.review.wait_for_ci = true;
    runner.config.reconciliation.ci = Some(fabrica_core::config::ReviewCiPolicy::Expected(vec![
        CiContext {
            kind: CiCheckKind::CommitStatus,
            name: "deploy".into(),
        },
    ]));
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(github.0.lock().unwrap().posted_comments, []);
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::CI_RUN_COMPLETED)
    );
    assert!(matches!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PeerReviewDiscardedStale { .. }
    ));
    assert_eq!(github.0.lock().unwrap().submitted_reviews, []);
}

#[tokio::test]
async fn tier2_status_only_claim_keeps_queue_wait_without_ci_interval() {
    let end = Utc.with_ymd_and_hms(2026, 12, 10, 14, 59, 30).unwrap();
    let telemetry = claim_review(vec![status(3, "Deploy", end)]).await;
    let events = telemetry.events();
    let claim = events
        .iter()
        .find(|e| e.event == events::WORK_CLAIMED)
        .unwrap();
    assert_eq!(claim.fields["queue_wait_ms"], 30_010);
    assert!(!claim.fields.contains_key("wait_trigger"));
    let metrics = telemetry.metrics.lock().unwrap();
    let mut waits = metrics
        .iter()
        .filter(|m| m.name == METRIC_REVIEW_QUEUE_WAIT_MS);
    assert_eq!(waits.next().unwrap().value, 30_010.0);
    assert!(waits.next().is_none());
    assert!(!events.iter().any(|e| e.event == events::CI_RUN_COMPLETED));
    assert!(!metrics.iter().any(|m| m.name == METRIC_CI_WAIT_MS));
}

#[tokio::test]
async fn tier2_status_can_extend_but_not_start_a_mixed_run() {
    let telemetry = claim_review(mixed_checks()).await;
    assert_mixed_interval(&telemetry);
}

#[tokio::test]
async fn tier2_same_sha_rerun_uses_latest_external_check_per_kind_and_name() {
    let first = CheckRunInfo {
        started_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 30, 0).unwrap()),
        completed_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 35, 0).unwrap()),
        ..make_check(1, "Build", "completed", Some("failure"), Some(101))
    };
    let rerun = CheckRunInfo {
        run_attempt: 2,
        ..make_check(2, "Build", "completed", Some("success"), Some(101))
    };
    let build_status = status(
        3,
        "Build",
        Utc.with_ymd_and_hms(2026, 12, 10, 14, 59, 30).unwrap(),
    );
    let internal = CheckRunInfo {
        completed_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 59, 45).unwrap()),
        ..make_check(4, "fabrica/local-check", "completed", Some("success"), None)
    };

    let telemetry = claim_review(vec![rerun, first, build_status, internal]).await;
    assert_mixed_interval(&telemetry);
    let metrics = telemetry.metrics.lock().unwrap();
    let queue_wait = metrics
        .iter()
        .find(|m| m.name == METRIC_REVIEW_QUEUE_WAIT_MS)
        .unwrap();
    assert_eq!(queue_wait.value, 30_010.0);
    assert!(!metrics.iter().any(|m| m.name == METRIC_CI_WAIT_MS));
}
