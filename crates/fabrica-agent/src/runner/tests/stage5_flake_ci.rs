use super::*;

fn flake_state(conclusion: &str) -> FakeGitHubState {
    let sha = "a".repeat(40);
    let mut state = FakeGitHubState {
        human_owner: Some("owner".into()),
        ..Default::default()
    };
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
    state.check_runs.insert(
        sha,
        vec![make_check(
            10,
            "Rust CI",
            "completed",
            Some(conclusion),
            Some(100),
        )],
    );
    state.check_runs.insert(
        "main".into(),
        vec![make_check(
            1,
            "Rust CI",
            "completed",
            Some("success"),
            Some(90),
        )],
    );
    state
}

pub(super) fn transient_flake() -> StageCallback {
    Box::new(|_, req, _| {
        assert_eq!(req.stage, Stage::CiFix);
        Ok(ok_stage_result(
            StageOutput::CiFix(CiFixOutput {
                schema_version: 1,
                stage: Stage::CiFix,
                summary: "Transient failure".into(),
                status: CiFixStatus::TransientFlake,
                root_cause: Some("Timing flake".into()),
                failing_checks: vec!["Rust CI".into()],
                changes_summary: None,
                tests_run: vec![],
                blocking_reason: None,
            }),
            0.3,
        ))
    })
}

async fn run_flake(
    state: FakeGitHubState,
    callbacks: Vec<StageCallback>,
    expected: CycleOutcome,
) -> Arc<FakeGitHub> {
    let github = FakeGitHub::new(state);
    let git = FakeGitWorkspace::new();
    *git.head_shas.lock().unwrap() = VecDeque::from(["a".repeat(40), "a".repeat(40)]);
    let stages = FakeStageRunner::new(callbacks);
    let mut cfg = FabricaConfig::default();
    cfg.limits.max_ci_infra_reruns = 1;
    let mut runner = make_runner(
        cfg,
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git.clone(),
        stages.clone(),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );
    assert_eq!(runner.run_once().await.unwrap(), expected);
    assert!(stages.queue.lock().unwrap().is_empty());
    assert!(git.pushed_branches.lock().unwrap().is_empty());
    assert!(
        !github
            .0
            .lock()
            .unwrap()
            .posted_comments
            .iter()
            .any(|(_, body)| body.contains("type=ci_fix"))
    );
    github
}

fn awaiting(head_sha: String) -> CycleOutcome {
    CycleOutcome::PrAwaitingReview {
        issue_number: 12,
        pr_number: 91,
        head_sha,
    }
}

async fn assert_retry_regression(mut state: FakeGitHubState, reruns: &[u64]) -> Arc<FakeGitHub> {
    state
        .failed_run_logs
        .entry(100)
        .or_insert_with(|| "Rust CI\tTest\tassertion failed: expected 42".into());
    let regression: StageCallback = Box::new(|_, req, _| {
        assert_eq!(req.stage, Stage::CiFix);
        assert_eq!(
            req.rendered_prompt
                .matches("assertion failed: expected 42")
                .count(),
            1
        );
        Ok(ok_stage_result(
            StageOutput::CiFix(CiFixOutput {
                schema_version: 1,
                stage: Stage::CiFix,
                summary: "Deterministic assertion failure".into(),
                status: CiFixStatus::Unfixable,
                root_cause: Some("Changed result".into()),
                failing_checks: vec!["Rust CI".into()],
                changes_summary: None,
                tests_run: vec![],
                blocking_reason: Some("Expected result needs clarification".into()),
            }),
            0.3,
        ))
    });
    let github = Box::pin(run_flake(
        state,
        vec![regression],
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "ci_fix_unfixable".into(),
        },
    ))
    .await;
    assert_eq!(github.0.lock().unwrap().rerun_workflows, reruns);
    github
}

#[tokio::test]
async fn stage5b_flake_mixed_retry_waits_for_rust_and_fixes_without_rerunning() {
    let mut state = flake_state("failure");
    let checks = state.check_runs.get_mut(&"a".repeat(40)).unwrap();
    checks.push(make_check(
        20,
        "Lint",
        "completed",
        Some("failure"),
        Some(100),
    ));
    for check in checks {
        check.run_attempt = 2;
    }
    state.failed_run_logs.insert(
        100,
        "Lint\tInstall\t503 Service Unavailable\nRust CI\tTest\tassertion failed: expected 42"
            .into(),
    );
    // Only Rust needs a baseline. Lint is still pending when Rust passes.
    let lint = make_check(2, "Lint", "in_progress", None, Some(90));
    let rust = make_check(1, "Rust CI", "in_progress", None, Some(90));
    state.check_runs_sequence.insert(
        "main".into(),
        VecDeque::from([vec![], vec![lint.clone(), rust]]),
    );
    state.check_runs.get_mut("main").unwrap().push(lint);
    let github = assert_retry_regression(state, &[]).await;
    let state = github.0.lock().unwrap();
    assert_eq!(
        state
            .check_runs_calls
            .iter()
            .filter(|r| *r == "main")
            .count(),
        3,
        "wait for Rust to pass, not for the Lint baseline to time out"
    );
}

#[tokio::test]
async fn stage5b_flake_reruns_shared_workflow_once_when_both_jobs_have_infra_markers() {
    let sha = "a".repeat(40);
    let mut state = flake_state("failure");
    let checks = state.check_runs.get_mut(&sha).unwrap();
    checks.push(make_check(
        20,
        "Lint",
        "completed",
        Some("failure"),
        Some(100),
    ));
    state
        .check_runs_sequence
        .insert(sha.clone(), VecDeque::from(vec![checks.clone(); 3]));
    for check in checks {
        check.run_attempt = 2;
        check.conclusion = Some("success".into());
    }
    state.failed_run_logs.insert(
        100,
        "Lint\tInstall\t503 Service Unavailable\nRust CI\tSetup\t502 Bad Gateway".into(),
    );
    let github = run_flake(state, vec![], awaiting(sha)).await;
    assert_eq!(github.0.lock().unwrap().rerun_workflows, vec![100]);
}

#[tokio::test]
async fn stage5b_flake_reclassifies_manual_retry_before_dispatch_or_budget_check() {
    let sha = "a".repeat(40);
    for (id, attempt) in [(11, 1), (10, 2)] {
        let mut state = flake_state("startup_failure");
        let lint = make_check(20, "Lint", "completed", Some("startup_failure"), Some(100));
        let mut initial = state.check_runs[&sha].clone();
        initial.push(lint.clone());
        state
            .check_runs_sequence
            .insert(sha.clone(), VecDeque::from([initial.clone(), initial]));
        // GitHub can omit run_attempt on a new check or reuse the ID on a later attempt.
        let mut retry = make_check(id, " rust CI ", "completed", Some("failure"), Some(100));
        retry.run_attempt = attempt;
        state.check_runs.insert(sha.clone(), vec![retry, lint]);
        assert_retry_regression(state, &[]).await;
    }
}

#[tokio::test]
async fn stage5b_flake_reclassifies_manual_retry_on_rejection_refresh() {
    let sha = "a".repeat(40);
    for rejected in [50, 100] {
        let mut state = flake_state("startup_failure");
        let mut initial = state.check_runs[&sha].clone();
        let mut other = make_check(
            20,
            "Web",
            "completed",
            Some("startup_failure"),
            Some(rejected),
        );
        initial.push(other.clone());
        let mut polls = VecDeque::from(vec![initial; 3]);
        state
            .rerun_workflow_error
            .insert(rejected, "concurrent retry".into());
        if rejected == 50 {
            other.id = 21;
            other.conclusion = Some("success".into());
        }
        // The new failure can be in a remaining workflow or beside an unchanged rejected job.
        let retry = make_check(11, "Rust CI", "completed", Some("failure"), Some(100));
        polls.push_back(vec![other, retry]);
        // Only the rejection refresh shows the retry; a subsequent poll could be stale.
        state.check_runs_sequence.insert(sha.clone(), polls);
        assert_retry_regression(state, &[rejected]).await;
    }
}

#[tokio::test]
async fn stage5b_flake_skips_manual_retry_during_ci_fix() {
    let sha = "a".repeat(40);
    for running in [false, true] {
        let mut state = flake_state("failure");
        let failed = state.check_runs[&sha].clone();
        let mut polls = VecDeque::from([failed.clone(), failed]);
        if running {
            polls.push_back(vec![make_check(11, "Rust CI", "queued", None, Some(100))]);
        }
        state.check_runs_sequence.insert(sha.clone(), polls);
        state.check_runs.insert(
            sha.clone(),
            vec![make_check(
                11,
                "Rust CI",
                "completed",
                Some("success"),
                Some(100),
            )],
        );
        state.workflow_run_attempts.insert(100, 2);
        let github = run_flake(state, vec![transient_flake()], awaiting(sha.clone())).await;
        assert_eq!(github.0.lock().unwrap().rerun_workflows, Vec::<u64>::new());
    }
}

#[tokio::test]
async fn stage5b_flake_restarts_on_push_during_ci_fix() {
    let old = "a".repeat(40);
    let new = "b".repeat(40);
    let mut state = flake_state("failure");
    state.pr_head_sha_on_get.insert(
        91,
        VecDeque::from([old.clone(), old.clone(), old, new.clone()]),
    );
    state.check_runs.insert(
        new.clone(),
        vec![make_check(
            20,
            "Rust CI",
            "completed",
            Some("success"),
            Some(200),
        )],
    );
    let github = run_flake(state, vec![transient_flake()], awaiting(new.clone())).await;
    let state = github.0.lock().unwrap();
    assert_eq!(state.rerun_workflows, Vec::<u64>::new());
    assert!(state.check_runs_calls.contains(&new));
}

#[tokio::test]
async fn stage5b_flake_rejected_during_retry_preserves_budget_and_freshness() {
    let sha = "a".repeat(40);
    let mut state = flake_state("startup_failure");
    let failed = state.check_runs[&sha].clone();
    let passed = make_check(11, "Rust CI", "completed", Some("success"), Some(100));
    let web = make_check(20, "Web", "completed", Some("startup_failure"), Some(200));
    state
        .rerun_workflow_error
        .insert(100, "already running".into());
    state.check_runs_sequence.insert(
        sha.clone(),
        VecDeque::from([
            failed.clone(),
            failed.clone(),
            failed.clone(),
            vec![make_check(11, "Rust CI", "queued", None, Some(100))],
            failed, // Old snapshot after the rejection must not trigger another dispatch.
            vec![passed.clone(), web.clone()],
            vec![passed.clone(), web],
        ]),
    );
    state.check_runs.insert(
        sha.clone(),
        vec![
            passed,
            make_check(21, "Web", "completed", Some("success"), Some(200)),
        ],
    );
    let github = run_flake(state, vec![], awaiting(sha)).await;
    assert_eq!(github.0.lock().unwrap().rerun_workflows, [100, 200]);
}

#[tokio::test]
async fn stage5b_flake_escalates_unchanged_failure_after_rejected_rerun() {
    let mut state = flake_state("failure");
    state
        .rerun_workflow_error
        .insert(100, "HTTP 403 Actions write denied".into());
    let github = run_flake(
        state,
        vec![transient_flake()],
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "ci_infra_rerun_failed".into(),
        },
    )
    .await;
    let state = github.0.lock().unwrap();
    assert_eq!(state.rerun_workflows, [100]);
    assert!(
        state.open_prs[0]
            .labels
            .iter()
            .any(|label| label == LABEL_NEEDS_HUMAN)
    );
    assert!(
        state
            .posted_comments
            .iter()
            .any(|(_, body)| body.contains("HTTP 403 Actions write denied")
                && body.contains("Timing flake"))
    );
}
