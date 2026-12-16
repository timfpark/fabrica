use super::*;

fn pool_runner(
    author: &str,
    triager: &str,
    trusted: &[&str],
) -> (IssueAgentRunner, Arc<FakeGitHub>, AgentPullRequest) {
    let mut issue = base_issue(12, &["agent-alpha"], &[]);
    issue.author = Some(Actor::human(author));
    let pr = make_pr(
        61,
        12,
        "agent-alpha",
        &"4".repeat(40),
        &[LABEL_NEEDS_REVIEW],
        &[],
    );
    let github = FakeGitHub::new(FakeGitHubState {
        issues: HashMap::from([(1, base_issue(1, &[], &[])), (12, issue)]),
        open_prs: vec![pr.clone()],
        owner_unlabel_events: Some(vec![TimelineUnlabelEvent {
            label: "needs-triage".into(),
            actor: Actor::human(triager),
            created_at: None,
        }]),
        ..Default::default()
    });
    let mut config = FabricaConfig::default();
    config.agents.trusted_logins = trusted.iter().map(|login| (*login).to_string()).collect();
    let runner = make_runner(
        config,
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        FakeGitWorkspace::new(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );
    (runner, github, pr)
}

#[tokio::test]
async fn pr_escalation_assigns_and_requests_the_human_triager_not_the_peer_author() {
    let (runner, github, pr) = pool_runner(
        "Agent-Beta",
        "human-triager",
        &["AGENT-ALPHA", "agent-beta", "AGENT-BETA"],
    );
    runner
        .escalate_pr_to_human(
            12,
            &pr,
            Stage::Feedback,
            "blocked",
            "needs help",
            &IssueCreditBudget::new(None, 0.0),
        )
        .await
        .unwrap();

    let state = github.0.lock().unwrap();
    assert_eq!(state.issues[&12].assignees, ["human-triager"]);
    assert_eq!(state.review_requests, [(61, "human-triager".into())]);
    assert_eq!(state.owner_agent_logins, ["agent-alpha", "agent-beta"]);
}

#[tokio::test]
async fn readiness_skips_self_and_peer_triager_in_favor_of_backlog_creator() {
    let (runner, github, _) = pool_runner("agent-alpha", "agent-beta", &["agent-beta"]);
    runner
        .bounce_readiness(
            12,
            LABEL_NEEDS_CLARIFICATION,
            "needs_clarification",
            "Please clarify",
            &BacklogMutation::release_needs_clarification(12, "agent-alpha"),
            None,
        )
        .await
        .unwrap();

    let state = github.0.lock().unwrap();
    assert_eq!(state.issues[&12].assignees, ["maintainer-alice"]);
}
