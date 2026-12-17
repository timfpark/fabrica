use super::*;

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
