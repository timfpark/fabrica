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
async fn tier1c_skips_closed_issue_then_resumes_after_reopening() {
    assert_tier1c_skips_then_resumes(43, |state| {
        state.issues.get_mut(&42).unwrap().state = "closed".into();
    })
    .await;
}

#[tokio::test]
async fn tier1c_skips_link_to_another_pull_request() {
    assert_tier1c_skips_then_resumes(43, |state| {
        state.issues.get_mut(&42).unwrap().is_pull_request = true;
    })
    .await;
}

#[tokio::test]
async fn tier1c_skips_retargeted_review_queue_pr_before_same_issue_work() {
    for is_draft in [false, true] {
        let mut queued = manually_linked_pr(100, "agent-alpha", &"a".repeat(40));
        queued.base_ref = "release".into();
        queued.labels.push(LABEL_NEEDS_REVIEW.into());
        queued.is_draft = is_draft;
        let sha = "b".repeat(40);
        let state = FakeGitHubState {
            open_prs: vec![queued, manually_linked_pr(101, "agent-alpha", &sha)],
            on_first_check: Some(|state| {
                assert_eq!(state.check_runs_calls[0], state.open_prs[1].head_sha);
            }),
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
}

#[tokio::test]
async fn tier1c_skips_retargeted_pr_then_resumes_on_default_base() {
    // The second PR links to the same issue as the retargeted one.
    assert_tier1c_skips_then_resumes(42, |state| {
        state.open_prs[0].base_ref = "main".into();
    })
    .await;
}

async fn assert_tier1c_skips_then_resumes(next_issue: u64, change: fn(&mut FakeGitHubState)) {
    let mut state = FakeGitHubState {
        on_first_check: Some(change),
        ..Default::default()
    };
    for (number, issue, sha) in [(100, 42, "a".repeat(40)), (101, next_issue, "b".repeat(40))] {
        state.issues.insert(issue, base_issue(issue, &[], &[]));
        let mut pr = make_pr(number, issue, "agent-alpha", &sha, &[], &[]);
        pr.head_ref = format!("issue/{issue}-work-{number}");
        pr.base_ref = "trunk".into();
        state.open_prs.push(pr);
        state.check_runs.insert(
            sha,
            vec![make_check(1, "CI", "completed", Some("success"), Some(1))],
        );
    }
    let github = FakeGitHub::new(state);
    let git = FakeGitWorkspace::new();
    let mut runner = make_runner_with_default_branch(
        FabricaConfig::default(),
        "trunk",
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git.clone(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );

    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PrAwaitingReview {
            issue_number: next_issue,
            pr_number: 101,
            head_sha: "b".repeat(40),
        }
    );
    assert_eq!(git.reconstructed_worktree_count.load(Ordering::SeqCst), 1);

    {
        let mut state = github.0.lock().unwrap();
        state.issues.insert(42, base_issue(42, &[], &[]));
        state.open_prs[0].base_ref = "trunk".into();
    }
    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PrAwaitingReview {
            issue_number: 42,
            pr_number: 100,
            head_sha: "a".repeat(40),
        }
    );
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
    assert!(runner.pr_links_issue_verified(&pr, 42, None).await);
    pr.closing_issues = Some(vec![99]);
    assert_eq!(runner.resolve_pr_issue_number(&pr, None).await, Some(99));
    assert!(!runner.pr_links_issue_verified(&pr, 42, None).await);
    assert!(runner.pr_links_issue_verified(&pr, 99, None).await);
    assert!(telemetry.events().iter().any(|e| {
        e.event == events::MARKER_REJECTED && e.fields["reason_code"] == "scope_mismatch"
    }));
    pr.head_ref = "issue/42-work".into();
    assert!(runner.pr_links_issue_verified(&pr, 42, None).await);
}

async fn run_with_changed_manual_link(check_call: usize, links: Vec<u64>) -> (CycleOutcome, usize) {
    let head = "a".repeat(40);
    let mut pr = make_pr(100, 42, "agent-alpha", &head, &[], &[]);
    pr.head_ref = "topic".into();
    pr.body.clear();
    pr.closing_issues = Some(vec![42]);
    let mut state = FakeGitHubState::default();
    state.open_prs.push(pr);
    state
        .issues
        .insert(42, base_issue(42, &["agent-alpha"], &[]));
    state
        .closing_issues_on_check
        .insert(check_call, (100, links));
    state.pr_reviews.insert(
        100,
        vec![PrReview {
            id: 1,
            author: "agent-beta".into(),
            author_association: AuthorAssociation::Member,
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
    let backlog = FakeBacklog::new(BacklogScanSnapshot::default(), vec![]);
    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        backlog.clone(),
        git.clone(),
        FakeStageRunner::new(vec![Box::new(|_, _, _| {
            Ok(ok_stage_result(
                StageOutput::Followup(FollowupOutput {
                    schema_version: 1,
                    stage: Stage::Followup,
                    summary: "No follow-ups".into(),
                    proposals: vec![],
                }),
                0.0,
            ))
        })]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );

    let outcome = runner.run_once().await.unwrap();
    let state = github.0.lock().unwrap();
    assert!(state.closing_issues_on_check.is_empty());
    assert_eq!(state.merge_pr_attempts, 0);
    assert_eq!(state.closed_issues, Vec::<u64>::new());
    assert!(backlog.recorded_mutations.lock().unwrap().is_empty());
    assert_eq!(git.live_worktree_count(), 0);
    (
        outcome,
        git.reconstructed_worktree_count.load(Ordering::SeqCst),
    )
}

#[tokio::test]
async fn tier1c_skips_convergence_when_manual_link_is_removed_after_discovery() {
    let (outcome, worktrees) = run_with_changed_manual_link(1, vec![]).await;
    assert_eq!(outcome, CycleOutcome::Idle);
    assert_eq!(worktrees, 0);
}

#[tokio::test]
async fn stage6_skips_merge_when_manual_link_is_replaced_during_ci() {
    let (outcome, worktrees) = run_with_changed_manual_link(2, vec![99]).await;
    assert_eq!(worktrees, 1);
    assert_eq!(
        outcome,
        CycleOutcome::PrAwaitingReview {
            issue_number: 42,
            pr_number: 100,
            head_sha: "a".repeat(40),
        }
    );
}
