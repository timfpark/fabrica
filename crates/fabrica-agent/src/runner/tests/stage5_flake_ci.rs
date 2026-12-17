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

fn transient_flake() -> StageCallback {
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
    state
        .pr_head_sha_on_get
        .insert(91, VecDeque::from([old.clone(), old, new.clone()]));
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
