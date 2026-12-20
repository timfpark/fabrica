use super::*;

fn failed() -> CheckRunInfo {
    make_check(10, "Rust CI", "completed", Some("failure"), Some(100))
}

fn passed() -> CheckRunInfo {
    let mut check = make_check(11, "Rust CI", "completed", Some("success"), Some(100));
    check.run_attempt = 2;
    check
}

fn inherited_state(failures: &[CheckRunInfo]) -> FakeGitHubState {
    let sha = "a".repeat(40);
    let mut state = FakeGitHubState::default();
    state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    state.open_prs.push(make_pr(
        91,
        12,
        "agent-alpha",
        &sha,
        &[LABEL_NEEDS_REVIEW],
        &[],
    ));
    state
        .check_runs_sequence
        .insert(sha, VecDeque::from([failures.to_vec(), failures.to_vec()]));
    let mut recovered = failures.to_vec();
    for check in &mut recovered {
        check.conclusion = Some("success".into());
    }
    state.check_runs_sequence.insert(
        "main".into(),
        VecDeque::from([failures.to_vec(), recovered]),
    );
    state
}

fn recovery_runner(github: Arc<FakeGitHub>, git: Arc<FakeGitWorkspace>) -> IssueAgentRunner {
    let mut cfg = FabricaConfig::default();
    cfg.polling.ci_timeout_seconds = 60;
    cfg.polling.ci_poll_interval_seconds = 30;
    make_runner(
        cfg,
        github,
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                ..Default::default()
            },
            vec![],
        ),
        git,
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    )
}

async fn assert_recovered(state: FakeGitHubState, expected_head: &str, reruns: &[u64]) {
    let github = FakeGitHub::new(state);
    let git = FakeGitWorkspace::new();
    let mut runner = recovery_runner(github.clone(), git.clone());
    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 91,
            head_sha: expected_head.into(),
        }
    );
    let state = github.0.lock().unwrap();
    assert_eq!(state.rerun_workflows, reruns);
    assert_eq!(state.removed_labels, []);
    assert_eq!(state.added_labels, []);
    assert_eq!(git.reconstructed_worktree_count.load(Ordering::SeqCst), 0);
    assert_eq!(git.live_worktrees.load(Ordering::SeqCst), 0);
    assert!(
        state
            .check_runs_calls
            .iter()
            .any(|sha| sha == expected_head)
    );
    assert!(state.check_runs_sequence.values().all(VecDeque::is_empty));
    assert!(
        !state
            .posted_comments
            .iter()
            .any(|(_, body)| body.contains("type=ci_fix"))
    );
    assert!(git.pushed_branches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stage5b_inherited_skips_successful_or_running_manual_retry() {
    let sha = "a".repeat(40);
    for running in [false, true] {
        let mut state = inherited_state(&[failed()]);
        if running {
            let mut retry = make_check(11, "Rust CI", "in_progress", None, Some(100));
            retry.run_attempt = 2;
            state
                .check_runs_sequence
                .get_mut(&sha)
                .unwrap()
                .push_back(vec![failed(), retry]);
        }
        state
            .check_runs_sequence
            .get_mut(&sha)
            .unwrap()
            .push_back(vec![failed(), passed()]);
        assert_recovered(state, &sha, &[]).await;
    }
}

#[tokio::test]
async fn stage5b_inherited_restarts_on_a_push_during_recovery() {
    let old = "a".repeat(40);
    let new = "b".repeat(40);
    let mut state = inherited_state(&[failed()]);
    state.pr_head_sha_on_get.insert(
        91,
        VecDeque::from([old.clone(), old.clone(), old.clone(), new.clone()]),
    );
    state.check_runs.insert(old, vec![failed()]);
    state.check_runs.insert(new.clone(), vec![passed()]);
    assert_recovered(state, &new, &[]).await;
}

#[tokio::test]
async fn stage5b_watch_timeout_restarts_on_push_before_or_after_rerun() {
    let old = "a".repeat(40);
    let new = "b".repeat(40);
    for dispatched in [false, true] {
        let mut state = inherited_state(&[failed()]);
        // Tier 1, initial watch, attribution and pre-rerun watch; dispatch and post-rerun watch if accepted.
        let mut heads = VecDeque::from(vec![old.clone(); if dispatched { 6 } else { 4 }]);
        // Keep the old head through both scheduled polls, then replace it at timeout.
        heads.extend([old.clone(), old.clone()]);
        heads.push_back(new.clone());
        state.pr_head_sha_on_get.insert(91, heads);
        if dispatched {
            state
                .check_runs_sequence
                .get_mut(&old)
                .unwrap()
                .push_back(vec![failed()]);
        }
        let mut pending = make_check(11, "Rust CI", "in_progress", None, Some(100));
        pending.run_attempt = 2;
        state.check_runs.insert(old.clone(), vec![pending]);
        // The replacement never reports the old workflow, even after going green.
        state.check_runs.insert(
            new.clone(),
            vec![make_check(
                20,
                "Web",
                "completed",
                Some("success"),
                Some(200),
            )],
        );
        assert_recovered(state, &new, if dispatched { &[100] } else { &[] }).await;
    }
}

#[tokio::test]
async fn stage5b_watch_timeout_propagates_failed_head_read_without_labeling() {
    let mut state = inherited_state(&[failed()]);
    state.check_runs.insert(
        "a".repeat(40),
        vec![make_check(11, "Rust CI", "queued", None, Some(100))],
    );
    // Fail the final timeout guard, not the two scheduled refreshes during the watch.
    state.get_pr_errors = VecDeque::from(vec![None; 6]);
    state.get_pr_errors.push_back(Some("PR unavailable".into()));
    let github = FakeGitHub::new(state);
    let git = FakeGitWorkspace::new();
    let mut runner = recovery_runner(github.clone(), git.clone());
    assert!(matches!(
        runner.run_once().await,
        Err(AgentError::Port(AgentPortError::GitHub(err))) if err == "PR unavailable"
    ));
    assert_eq!(git.live_worktrees.load(Ordering::SeqCst), 0);
    let state = github.0.lock().unwrap();
    assert_eq!(state.removed_labels, []);
    assert_eq!(state.added_labels, []);
    assert_eq!(state.rerun_workflows, [] as [u64; 0]);
}

#[tokio::test]
async fn stage5b_watch_timeout_respects_human_handoff_during_watch() {
    let mut state = inherited_state(&[failed()]);
    let sha = "a".repeat(40);
    state.check_runs_sequence.get_mut(&sha).unwrap().pop_back();
    state.check_runs.insert(
        sha,
        vec![make_check(11, "Rust CI", "queued", None, Some(100))],
    );
    state.labels_during_ci = Some((91, vec![LABEL_NEEDS_HUMAN.into()]));
    let github = FakeGitHub::new(state);
    let git = FakeGitWorkspace::new();
    let mut runner = recovery_runner(github.clone(), git.clone());
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(git.live_worktrees.load(Ordering::SeqCst), 0);
    let state = github.0.lock().unwrap();
    assert_eq!(state.removed_labels, []);
    assert_eq!(state.added_labels, []);
    assert_eq!(state.posted_comments, []);
}

#[tokio::test]
async fn stage5b_inherited_reruns_only_remaining_workflow_once_and_waits_for_fresh_results() {
    let sha = "a".repeat(40);
    let web = make_check(20, "Web", "completed", Some("failure"), Some(200));
    let lint = make_check(21, "Lint", "completed", Some("failure"), Some(200));
    let mut state = inherited_state(&[failed(), web.clone(), lint.clone()]);
    let remaining = vec![passed(), web, lint];
    state
        .check_runs_sequence
        .get_mut(&sha)
        .unwrap()
        .extend([remaining.clone(), remaining]);
    state.check_runs.insert(
        sha.clone(),
        vec![
            passed(),
            make_check(22, "Web", "completed", Some("success"), Some(200)),
            make_check(23, "Lint", "completed", Some("success"), Some(200)),
        ],
    );
    assert_recovered(state, &sha, &[200]).await;
}

#[tokio::test]
async fn stage5b_queued_rerun_waits_through_empty_poll_for_reused_id_to_pass() {
    let sha = "a".repeat(40);
    let mut state = inherited_state(&[failed()]);
    let success = make_check(10, "Rust CI", "completed", Some("success"), Some(100));
    state.check_runs_sequence.get_mut(&sha).unwrap().extend([
        vec![failed()], // Still failing when main recovers.
        vec![make_check(10, "Rust CI", "queued", None, Some(100))],
        vec![],
        vec![success],
    ]);
    assert_recovered(state, &sha, &[100]).await;
}

async fn rerun_timeout(failures: Vec<CheckRunInfo>, polls: [Vec<CheckRunInfo>; 3]) -> LogRecord {
    let sha = "a".repeat(40);
    let mut state = inherited_state(&failures);
    let sequence = state.check_runs_sequence.get_mut(&sha).unwrap();
    sequence.push_back(failures); // Still failing when main recovers.
    sequence.extend(polls);
    Box::pin(assert_rerun_timeout(state, &sha, 6)).await
}

async fn assert_rerun_timeout(
    mut state: FakeGitHubState,
    sha: &str,
    expected_reads: usize,
) -> LogRecord {
    state.human_owner = Some("owner".into());
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut cfg = FabricaConfig::default();
    cfg.polling.ci_timeout_seconds = 60;
    cfg.polling.ci_poll_interval_seconds = 30;
    let mut runner = make_runner(
        cfg,
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        FakeGitWorkspace::new(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    );
    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "ci_timeout".into(),
        }
    );
    let state = github.0.lock().unwrap();
    assert_eq!(state.rerun_workflows, [100]);
    assert_eq!(
        state.check_runs_calls.iter().filter(|r| **r == sha).count(),
        expected_reads
    );
    let event = super::escalation_telemetry::only_escalation(&telemetry);
    assert_eq!(event.head_sha.as_deref(), Some(sha));
    assert_eq!(event.fields["reason_code"], "ci_timeout");
    event
}

#[tokio::test]
async fn stage5b_rerun_timeout_retains_identifiers_through_empty_polls() {
    let event = rerun_timeout(vec![failed()], [vec![], vec![], vec![]]).await;
    assert_eq!(
        event.fields.get("checks"),
        Some(&json!([{"check_kind": "check_run", "check_id": 10, "workflow_run_id": 100}]))
    );
}

#[tokio::test]
async fn stage5b_queued_rerun_missing_through_timeout_retains_queued_identifiers() {
    let mut queued = make_check(11, "Rust CI", "queued", None, Some(100));
    queued.run_attempt = 2;
    let mut status = make_check(12, "Rust CI", "completed", Some("success"), None);
    status.kind = CiCheckKind::CommitStatus;
    let lint = make_check(13, "Lint", "completed", Some("success"), Some(200));
    let event = rerun_timeout(vec![failed()], [vec![queued], vec![], vec![lint, status]]).await;
    assert_eq!(
        event.fields.get("checks"),
        Some(&json!([{"check_kind": "check_run", "check_id": 11, "workflow_run_id": 100}]))
    );
}

#[tokio::test]
async fn stage5b_rerun_timeout_keeps_latest_outstanding_targets_without_duplicates() {
    let lint = make_check(12, "Lint", "completed", Some("failure"), Some(100));
    let web = make_check(13, "Web", "completed", Some("failure"), Some(100));
    let mut queued = make_check(14, " lint ", "queued", None, Some(100));
    queued.run_attempt = 2;
    let mut status = make_check(15, "Lint", "pending", None, None);
    status.kind = CiCheckKind::CommitStatus;
    let event = rerun_timeout(
        vec![failed(), lint.clone(), web.clone()],
        [vec![passed(), queued], vec![lint], vec![web, status]],
    )
    .await;
    let checks = event.fields["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 3);
    assert!(checks.contains(&json!({"check_kind": "commit_status", "check_id": 15})));
    for id in [13, 14] {
        assert!(checks.contains(&json!({
            "check_kind": "check_run", "check_id": id, "workflow_run_id": 100
        })));
    }
}

fn concurrent_retry_state(refreshed_lint: CheckRunInfo) -> FakeGitHubState {
    let sha = "a".repeat(40);
    let lint = make_check(12, "Lint", "completed", Some("failure"), Some(100));
    let mut state = inherited_state(&[failed(), lint.clone()]);
    let mut queued = make_check(11, " rust CI ", "queued", None, Some(100));
    queued.run_attempt = 2;
    let mut status = make_check(14, "Lint", "pending", None, None);
    status.kind = CiCheckKind::CommitStatus;
    state.check_runs_sequence.get_mut(&sha).unwrap().extend([
        vec![failed(), lint],
        vec![failed(), queued, refreshed_lint, status],
    ]);
    state
        .rerun_workflow_error
        .insert(100, "already running".into());
    state
}

#[tokio::test]
async fn stage5b_inherited_rechecks_rejected_rerun_for_concurrent_retry() {
    let sha = "a".repeat(40);
    // One job is already queued while another still shows its previous failure.
    let mut state = concurrent_retry_state(make_check(
        12,
        "Lint",
        "completed",
        Some("failure"),
        Some(100),
    ));
    state
        .check_runs_sequence
        .get_mut(&sha)
        .unwrap()
        .push_back(vec![
            passed(),
            make_check(13, "Lint", "completed", Some("success"), Some(100)),
        ]);
    assert_recovered(state, &sha, &[100]).await;
}

#[tokio::test]
async fn stage5b_concurrent_retry_timeout_retains_only_outstanding_refresh_targets() {
    let sha = "a".repeat(40);
    let recovered = make_check(13, "Lint", "completed", Some("success"), Some(100));
    let mut state = concurrent_retry_state(recovered);
    state
        .check_runs_sequence
        .get_mut(&sha)
        .unwrap()
        .extend([vec![], vec![], vec![]]);
    let event = assert_rerun_timeout(state, &sha, 7).await;
    assert_eq!(
        event.fields.get("checks"),
        Some(&json!([{"check_kind": "check_run", "check_id": 11, "workflow_run_id": 100}]))
    );
}

#[tokio::test]
async fn stage5b_concurrent_retry_timeout_discards_refresh_targets_on_push() {
    let old = "a".repeat(40);
    let new = "b".repeat(40);
    let recovered = make_check(13, "Lint", "completed", Some("success"), Some(100));
    let mut state = concurrent_retry_state(recovered);
    // The rejection refresh sees the original head; the next watch sees the push.
    let mut heads = VecDeque::from(vec![old; 6]);
    heads.push_back(new.clone());
    state.pr_head_sha_on_get.insert(91, heads);
    state.check_runs.insert(
        new.clone(),
        vec![make_check(20, "Web", "queued", None, Some(200))],
    );
    let event = assert_rerun_timeout(state, &new, 3).await;
    assert_eq!(
        event.fields.get("checks"),
        Some(&json!([{"check_kind": "check_run", "check_id": 20, "workflow_run_id": 200}]))
    );
}

#[tokio::test]
async fn stage5b_inherited_stops_dispatch_when_rejection_recheck_is_green() {
    let sha = "a".repeat(40);
    let web = make_check(20, "Web", "completed", Some("failure"), Some(200));
    let mut state = inherited_state(&[failed(), web.clone()]);
    state
        .check_runs_sequence
        .get_mut(&sha)
        .unwrap()
        .push_back(vec![failed(), web]);
    state.check_runs.insert(
        sha.clone(),
        vec![
            passed(),
            make_check(21, "Web", "completed", Some("success"), Some(200)),
        ],
    );
    state
        .rerun_workflow_error
        .insert(100, "already successful".into());
    assert_recovered(state, &sha, &[100]).await;
}

#[tokio::test]
async fn stage5b_inherited_rechecks_head_after_rejected_rerun() {
    let old = "a".repeat(40);
    let new = "b".repeat(40);
    let mut state = inherited_state(&[failed()]);
    // Tier 1, initial watch, attribution, recovery watch and dispatch see the old head.
    let mut heads = VecDeque::from(vec![old.clone(); 5]);
    heads.push_back(new.clone());
    state.pr_head_sha_on_get.insert(91, heads);
    state.check_runs.insert(old, vec![failed()]);
    state.check_runs.insert(new.clone(), vec![passed()]);
    state
        .rerun_workflow_error
        .insert(100, "run rejected".into());
    assert_recovered(state, &new, &[100]).await;
}
