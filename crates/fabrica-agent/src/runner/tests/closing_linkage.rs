use super::*;

fn manually_linked_pr(number: u64, author: &str, sha: &str) -> AgentPullRequest {
    let mut pr = make_pr(number, 42, author, sha, &[], &[]);
    pr.body.clear();
    pr.head_ref = format!("topic-{number}");
    pr.closing_issues = Some(vec![42]);
    pr
}

fn owned_issue_runner(
    mut state: FakeGitHubState,
    default_branch: &str,
) -> (IssueAgentRunner, Arc<FakeGitHub>) {
    state
        .issues
        .insert(42, base_issue(42, &["agent-alpha"], &[]));
    for pr in &state.open_prs {
        state.check_runs.insert(
            pr.head_sha.clone(),
            vec![make_check(1, "CI", "completed", Some("success"), Some(1))],
        );
    }
    let github = FakeGitHub::new(state);
    let runner = make_runner_with_default_branch(
        FabricaConfig::default(),
        default_branch,
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        FakeGitWorkspace::new(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );
    (runner, github)
}

async fn poll_owned_issue(state: FakeGitHubState) -> CycleOutcome {
    let (mut runner, _) = owned_issue_runner(state, "main");
    runner.run_once().await.unwrap()
}

#[tokio::test]
async fn tier1c_checks_and_promotes_only_drafts_on_the_exact_default_branch() {
    let mut state = FakeGitHubState::default();
    for (number, base, head) in [(100, "main", "a"), (101, "Trunk", "b"), (102, "trunk", "c")] {
        let mut pr = manually_linked_pr(number, "agent-alpha", &head.repeat(40));
        pr.base_ref = base.into();
        pr.is_draft = true;
        pr.labels.push(LABEL_NEEDS_REVIEW.into());
        state.open_prs.push(pr);
    }
    let (mut runner, github) = owned_issue_runner(state, "trunk");
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);

    let state = github.0.lock().unwrap();
    assert_eq!(state.draft_transitions, [(102, false)]);
    let eligible_head = "c".repeat(40);
    assert!(state.check_runs_calls.contains(&eligible_head));
    for head in &state.check_runs_calls {
        assert_eq!(head, &eligible_head, "filter the base before reading CI");
    }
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
    assert_eq!(git.reconstructed_worktree_count.load(Ordering::SeqCst), 0);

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

fn review_on_head(head: &str, state: &str) -> PrReview {
    PrReview {
        id: 1,
        author: "agent-beta".into(),
        author_association: AuthorAssociation::Member,
        state: state.into(),
        commit_id: Some(head.into()),
        body: state.into(),
        submitted_at: None,
    }
}

async fn run_with_changed_manual_link(check_call: usize, links: Vec<u64>) -> (CycleOutcome, usize) {
    let head = "a".repeat(40);
    let mut state = FakeGitHubState::default();
    state
        .open_prs
        .push(manually_linked_pr(100, "agent-alpha", &head));
    state
        .issues
        .insert(42, base_issue(42, &["agent-alpha"], &[]));
    state
        .closing_issues_on_check
        .insert(check_call, (100, links));
    state
        .pr_reviews
        .insert(100, vec![review_on_head(&head, "APPROVED")]);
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
async fn tier1c_rechecks_issue_link_before_offline_reviewer_escalation() {
    for replace_link in [false, true] {
        let head = "a".repeat(40);
        let mut pr = manually_linked_pr(100, "agent-alpha", &head);
        pr.labels.push(LABEL_NEEDS_REVIEW.into());
        let mut review = review_on_head(&head, "CHANGES_REQUESTED");
        review.author = "agent-beta[bot]".into();
        let check = make_check(1, "CI", "completed", Some("success"), Some(1));
        review.submitted_at = check.completed_at;
        let runtime = FakeRuntime::new();
        *runtime.now.lock().unwrap() += chrono::Duration::hours(2);
        let github = FakeGitHub::new(FakeGitHubState {
            open_prs: vec![pr],
            issues: HashMap::from([(42, base_issue(42, &["agent-alpha"], &[]))]),
            pr_reviews: HashMap::from([(100, vec![review])]),
            review_queue_since: HashMap::from([(100, check.completed_at.unwrap())]),
            check_runs: HashMap::from([(head.clone(), vec![check])]),
            // Change only the manual link after queue observation, during the timeout check.
            after_pr_conversation_read: Some(if replace_link {
                |state| state.open_prs[0].closing_issues = Some(vec![99])
            } else {
                |state| state.open_prs[0].closing_issues = Some(vec![])
            }),
            ..Default::default()
        });
        let backlog = FakeBacklog::new(BacklogScanSnapshot::default(), vec![]);
        let mut runner = make_runner(
            FabricaConfig::default(),
            github.clone(),
            backlog.clone(),
            FakeGitWorkspace::new(),
            FakeStageRunner::new(vec![]),
            FakeLocalChecks::new(vec![]),
            runtime,
            RecordingTelemetry::new(),
        );

        assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
        assert!(backlog.recorded_mutations.lock().unwrap().is_empty());
        {
            let mut state = github.0.lock().unwrap();
            assert!(state.after_pr_conversation_read.is_none());
            assert_eq!(state.posted_comments, []);
            assert_eq!(state.added_labels, []);
            assert_eq!(state.removed_labels, []);
            assert_eq!(state.issues[&42].assignees, ["agent-alpha"]);
            let pr = &mut state.open_prs[0];
            assert_eq!(pr.assignees, Vec::<String>::new());
            assert_eq!(pr.head_sha, head);

            // An independent link still permits escalation on the next poll.
            if replace_link {
                pr.head_ref = "issue/42-work".into();
            } else {
                pr.body = format!(
                    "<!-- fabrica:trace v=1 issue=42 trace_id={} claimed_at=2026-12-10T14:00:00Z -->",
                    compute_issue_trace_id(&runner.ctx.repo, 42)
                );
            }
        }
        assert_eq!(
            runner.run_once().await.unwrap(),
            CycleOutcome::Escalated {
                issue_number: 42,
                reason_code: "changes_requested_awaiting_reviewer".into(),
            }
        );
    }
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

fn failing_pr() -> FakeGitHubState {
    let head = "b".repeat(40);
    let mut state = FakeGitHubState::default();
    state
        .open_prs
        .push(manually_linked_pr(100, "agent-alpha", &head));
    state
        .issues
        .insert(42, base_issue(42, &["agent-alpha"], &[]));
    state.check_runs.insert(
        head,
        vec![make_check(1, "CI", "completed", Some("failure"), Some(1))],
    );
    state.check_runs.insert(
        "main".into(),
        vec![make_check(2, "CI", "completed", Some("success"), Some(2))],
    );
    state
}

async fn check_stage5_relink(
    mut state: FakeGitHubState,
    check_call: usize,
    expected: CycleOutcome,
) {
    state
        .closing_issues_on_check
        .insert(check_call, (100, vec![7]));
    let github = FakeGitHub::new(state);
    let git = FakeGitWorkspace::new();
    let backlog = FakeBacklog::new(BacklogScanSnapshot::default(), vec![]);
    let stages = FakeStageRunner::new(vec![super::stage5_flake_ci::transient_flake()]);
    let mut config = FabricaConfig::default();
    config.polling.ci_timeout_seconds = 60;
    config.polling.ci_poll_interval_seconds = 30;
    let mut runner = make_runner(
        config,
        github.clone(),
        backlog.clone(),
        git.clone(),
        stages.clone(),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );
    let outcome = Box::pin(runner.run_once()).await.unwrap();
    let state = github.0.lock().unwrap();
    assert!(state.closing_issues_on_check.is_empty());
    assert_eq!(outcome, expected);
    assert_eq!(
        git.reconstructed_worktree_count.load(Ordering::SeqCst),
        usize::from(expected != CycleOutcome::Idle)
    );
    assert_eq!(git.live_worktree_count(), 0);
    assert!(git.pushed_branches.lock().unwrap().is_empty());
    assert!(backlog.recorded_mutations.lock().unwrap().is_empty());
    assert!(
        state
            .posted_comments
            .iter()
            .all(|(number, _)| *number != 42)
    );
    assert_eq!(state.issues[&42].labels, Vec::<String>::new());
    assert_eq!(state.issues[&42].assignees, ["agent-alpha"]);
    assert_eq!(state.rerun_workflows, Vec::<u64>::new());
    assert_eq!(state.merge_pr_attempts, 0);
    if expected == CycleOutcome::Idle {
        assert!(stages.invoked_stages.lock().unwrap().is_empty());
        assert_eq!(state.added_labels, []);
        assert_eq!(state.draft_transitions, []);
        assert_eq!(git.merge_origin_main_calls.load(Ordering::SeqCst), 0);
    } else {
        assert!(stages.queue.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn stage5_rechecks_linkage_after_failing_watch_and_baseline_wait() {
    let head = "b".repeat(40);
    let pending = vec![make_check(1, "CI", "in_progress", None, Some(1))];
    let mut pr_wait = failing_pr();
    pr_wait.check_runs_sequence.insert(
        head.clone(),
        VecDeque::from([pr_wait.check_runs[&head].clone(), pending.clone()]),
    );
    check_stage5_relink(pr_wait, 3, CycleOutcome::Idle).await;

    let mut baseline_wait = failing_pr();
    baseline_wait
        .check_runs_sequence
        .insert("main".into(), VecDeque::from([pending]));
    check_stage5_relink(baseline_wait, 4, CycleOutcome::Idle).await;
}

#[tokio::test]
async fn stage5_stops_before_feedback_when_relinked_between_iterations() {
    let mut state = failing_pr();
    // Recovery of an inherited failure starts another iteration on the same head.
    state.check_runs_sequence.insert(
        "main".into(),
        VecDeque::from([state.check_runs[&"b".repeat(40)].clone()]),
    );
    state.pr_reviews_on_get.insert(
        100,
        VecDeque::from([
            vec![],
            vec![review_on_head(&"b".repeat(40), "CHANGES_REQUESTED")],
        ]),
    );
    check_stage5_relink(state, 4, CycleOutcome::Idle).await;
}

#[tokio::test]
async fn stage5_skips_timeout_escalation_when_relinked_during_ci() {
    let mut pr_timeout = failing_pr();
    pr_timeout.check_runs.insert(
        "b".repeat(40),
        vec![make_check(1, "CI", "queued", None, Some(1))],
    );
    check_stage5_relink(pr_timeout, 4, CycleOutcome::Idle).await;

    let mut recovery_timeout = failing_pr();
    recovery_timeout.check_runs.insert(
        "main".into(),
        recovery_timeout.check_runs[&"b".repeat(40)].clone(),
    );
    check_stage5_relink(recovery_timeout, 4, CycleOutcome::Idle).await;
}

#[tokio::test]
async fn stage5_stops_before_sync_when_relinked_during_green_ci() {
    let head = "b".repeat(40);
    for mergeable in ["behind", "unknown"] {
        let mut state = failing_pr();
        state
            .pr_reviews
            .insert(100, vec![review_on_head(&head, "APPROVED")]);
        state
            .pr_mergeable
            .insert(100, (None, Some(mergeable.into()), None));
        state
            .check_runs
            .insert(head.clone(), state.check_runs["main"].clone());
        check_stage5_relink(state, 2, CycleOutcome::Idle).await;
    }
}

#[tokio::test]
async fn stage5_keeps_independent_branch_link_after_manual_relink() {
    let mut state = failing_pr();
    state.open_prs[0].head_ref = "issue/42-work".into();
    let head = "b".repeat(40);
    let failed = state.check_runs[&head].clone();
    state.check_runs_sequence.insert(
        head.clone(),
        VecDeque::from([failed.clone(), failed, state.check_runs["main"].clone()]),
    );
    check_stage5_relink(
        state,
        2,
        CycleOutcome::PrAwaitingReview {
            issue_number: 42,
            pr_number: 100,
            head_sha: head,
        },
    )
    .await;
}
