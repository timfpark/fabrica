use super::*;

async fn run_gate_failure(mut state: FakeGitHubState, expected: CycleOutcome) -> Arc<FakeGitHub> {
    let head = "d".repeat(40);
    state.human_owner = Some("maintainer".into());
    state.write_permission_users.insert("maintainer".into());
    state.issues.insert(
        13,
        base_issue(13, &["agent-alpha"], &[LABEL_REQUIRE_HUMAN_MERGE]),
    );
    state.open_prs = vec![make_pr(110, 13, "agent-alpha", &head, &[], &[])];
    state.pr_mergeable.insert(
        110,
        (Some(true), Some("clean".into()), Some("APPROVED".into())),
    );
    state.pr_reviews.insert(
        110,
        vec![PrReview {
            id: 1,
            author: "maintainer".into(),
            author_association: AuthorAssociation::Owner,
            state: "APPROVED".into(),
            commit_id: Some(head.clone()),
            body: "Approved".into(),
            submitted_at: None,
        }],
    );
    state.check_runs.insert(
        head,
        vec![make_check(1, "CI", "completed", Some("success"), Some(1))],
    );
    let github = FakeGitHub::new(state);
    let git = FakeGitWorkspace::new();
    let mut config = FabricaConfig::default();
    config.checks.github_check_runs.mode = GitHubCheckRunsMode::Enforce;
    let mut runner = make_runner(
        config,
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git.clone(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    )
    .with_checks_write(true);
    runner
        .ports
        .redactor
        .write()
        .unwrap()
        .register_str("synthetic-private-value");

    assert_eq!(runner.run_once().await.unwrap(), expected);
    assert_eq!(git.live_worktree_count(), 0);
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    {
        let state = github.0.lock().unwrap();
        assert_eq!(state.merged_prs.len(), 0);
        assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_HUMAN]);
        assert!(state.issues[&13].has_any_label(&[LABEL_NEEDS_HUMAN]));
        for number in [110, 13] {
            assert!(state.posted_comments.iter().any(|(n, body)| {
                *n == number
                    && body.contains("check_run_publish_failed")
                    && body.contains("fabrica/human-merge-gate")
                    && body.contains("publication denied: [REDACTED]")
            }));
        }
    }
    github
}

#[tokio::test]
async fn stage6_gate_failure_escalates_before_merge_and_resumes_polling() {
    let github = run_gate_failure(
        FakeGitHubState {
            human_gate_publish_error: Some(503),
            ..Default::default()
        },
        CycleOutcome::Escalated {
            issue_number: 13,
            reason_code: "check_run_publish_failed".into(),
        },
    )
    .await;
    let state = github.0.lock().unwrap();
    assert_eq!(state.merge_pr_attempts, 0);
    assert_eq!(state.published.len(), 1);
}

#[tokio::test]
async fn stage6_gate_update_failure_preserves_manual_handoff_and_resumes_polling() {
    let github = run_gate_failure(
        FakeGitHubState {
            merge_pr_error: Some("HTTP 403: cannot merge without `workflows` permission".into()),
            publish_errors: VecDeque::from([None, Some(503)]),
            ..Default::default()
        },
        CycleOutcome::HandedOffForHumanMerge {
            issue_number: 13,
            pr_number: 110,
            matched_paths: vec![],
            has_label: true,
            assigned_to: Some("maintainer".into()),
        },
    )
    .await;
    let state = github.0.lock().unwrap();
    assert_eq!(state.merge_pr_attempts, 1);
    assert_eq!(state.published.len(), 2);
    assert!(state.posted_comments.iter().any(|(n, body)| {
        *n == 110
            && body.contains("missing `workflows` permission")
            && body.contains("**manual merge is required**")
    }));
}
