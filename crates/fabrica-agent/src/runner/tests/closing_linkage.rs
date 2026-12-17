use super::*;

fn manually_linked_pr(number: u64, author: &str, sha: &str) -> AgentPullRequest {
    let mut pr = make_pr(number, 42, author, sha, &[], &[]);
    pr.body.clear();
    pr.head_ref = format!("topic-{number}");
    pr.closing_issues = Some(vec![42]);
    pr
}

async fn poll_owned_issue(mut state: FakeGitHubState) -> CycleOutcome {
    state
        .issues
        .insert(42, base_issue(42, &["agent-alpha"], &[]));
    for pr in &state.open_prs {
        state.check_runs.insert(
            pr.head_sha.clone(),
            vec![make_check(1, "CI", "completed", Some("success"), Some(1))],
        );
    }
    let mut runner = make_runner(
        FabricaConfig::default(),
        FakeGitHub::new(state),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        FakeGitWorkspace::new(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );
    runner.run_once().await.unwrap()
}

#[tokio::test]
async fn tier1c_foreign_manual_link_suppresses_duplicate_work_without_convergence() {
    let state = FakeGitHubState {
        open_prs: vec![manually_linked_pr(100, "human-dev", &"a".repeat(40))],
        ..Default::default()
    };
    assert_eq!(poll_owned_issue(state).await, CycleOutcome::Idle);
}

#[tokio::test]
async fn tier1c_skips_foreign_manual_link_before_own_pr() {
    let sha = "b".repeat(40);
    let state = FakeGitHubState {
        open_prs: vec![
            manually_linked_pr(100, "peer[bot]", &"a".repeat(40)),
            manually_linked_pr(101, "AGENT-ALPHA", &sha),
        ],
        ..Default::default()
    };
    assert_eq!(
        poll_owned_issue(state).await,
        CycleOutcome::PrAwaitingReview {
            issue_number: 42,
            pr_number: 101,
            head_sha: sha,
        }
    );
}

#[tokio::test]
async fn tier1c_requires_current_agent_on_uncached_pr() {
    for author in [Some("human-dev".to_string()), None] {
        let state = FakeGitHubState {
            open_prs: vec![manually_linked_pr(100, "agent-alpha", &"a".repeat(40))],
            pr_author_on_get: HashMap::from([(100, author)]),
            ..Default::default()
        };
        assert_eq!(poll_owned_issue(state).await, CycleOutcome::Idle);
    }
}

#[tokio::test]
async fn closing_linkage_checks_live_trace_against_manual_links_and_falls_back_by_repo() {
    let telemetry = RecordingTelemetry::new();
    let runner = make_runner(
        FabricaConfig::default(),
        FakeGitHub::new(FakeGitHubState::default()),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        FakeGitWorkspace::new(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    );
    let mut pr = make_pr(100, 42, "agent-alpha", &"a".repeat(40), &[], &[]);
    pr.head_ref = "topic".into();
    pr.body = format!("Closes {}#42", runner.ctx.repo);
    assert_eq!(runner.resolve_pr_issue_number(&pr, None).await, Some(42));

    pr.closing_issues = Some(vec![]);
    assert_eq!(runner.resolve_pr_issue_number(&pr, None).await, None);
    pr.body = format!(
        "Closes #42\n<!-- fabrica:trace v=1 issue=42 trace_id={} claimed_at=2026-12-10T18:30:00Z -->",
        compute_issue_trace_id(&runner.ctx.repo, 42)
    );
    pr.closing_issues = Some(vec![99]);
    assert_eq!(runner.resolve_pr_issue_number(&pr, None).await, Some(99));
    assert!(!runner.pr_links_issue_verified(&pr, 42, None).await);
    assert!(runner.pr_links_issue_verified(&pr, 99, None).await);
    assert!(telemetry.events().iter().any(|e| {
        e.event == events::MARKER_REJECTED && e.fields["reason_code"] == "scope_mismatch"
    }));
}
