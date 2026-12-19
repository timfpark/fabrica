use super::*;

pub(super) fn suggestion_state() -> FakeGitHubState {
    let sha = "b".repeat(40);
    let marker = fabrica_core::marker::format_suggestion_marker(&sha, 1, 2, "  fixed").unwrap();
    let mut state = FakeGitHubState::default();
    state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    state
        .open_prs
        .push(make_pr(70, 12, "agent-alpha", &sha, &[], &[]));
    state.pr_reviews.insert(
        70,
        vec![PrReview {
            id: 1,
            author: "agent-beta".into(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".into(),
            commit_id: Some(sha.clone()),
            body: "Please fix inline.".into(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 50, 0).unwrap()),
        }],
    );
    state.pr_review_threads.insert(
        70,
        vec![PrReviewThread {
            id: "thread".into(),
            is_resolved: false,
            is_outdated: false,
            path: Some("lib.rs".into()),
            start_line: Some(1),
            line: Some(2),
            diff_side: Some(DiffSide::Right),
            start_diff_side: Some(DiffSide::Right),
            comments: vec![fabrica_core::convergence::PrReviewThreadComment {
                id: "comment".into(),
                database_id: Some(1),
                commit_id: Some(sha),
                author: "agent-beta".into(),
                author_association: AuthorAssociation::Member,
                body: format!("{marker}\n```suggestion\n  fixed\n```"),
                created_at: None,
            }],
        }],
    );
    state
}

pub(super) fn suggestion_runner(
    github: Arc<FakeGitHub>,
    git: Arc<FakeGitWorkspace>,
    stages: Arc<FakeStageRunner>,
    checks: Arc<FakeLocalChecks>,
    telemetry: Arc<RecordingTelemetry>,
) -> IssueAgentRunner {
    let mut config = FabricaConfig::default();
    config.agents.trusted_logins.push("agent-beta".into());
    config.limits.max_local_flake_retries = 1;
    make_runner(
        config,
        github,
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git,
        stages,
        checks,
        FakeRuntime::new(),
        telemetry,
    )
}

#[tokio::test]
async fn stage5a_suggestions_commit_once_without_copilot_and_count_the_round() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "old\nlines\nend\n").unwrap();
    let git = FakeGitWorkspace::new();
    git.reconstruction_paths
        .lock()
        .unwrap()
        .push_back(dir.path().to_owned());
    let github = FakeGitHub::new(suggestion_state());
    let checks = FakeLocalChecks::new(vec![gate_result(false, 139, ""), gate_result(true, 0, "")]);
    let telemetry = RecordingTelemetry::new();
    let mut runner = suggestion_runner(
        github.clone(),
        git.clone(),
        FakeStageRunner::new(vec![]),
        checks.clone(),
        telemetry.clone(),
    );
    let new_head = "c".repeat(40);
    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 70,
            head_sha: new_head.clone()
        }
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("lib.rs")).unwrap(),
        "  fixed\nend\n"
    );
    assert_eq!(checks.calls.lock().unwrap().len(), 2);
    assert_eq!(
        *git.committed_messages.lock().unwrap(),
        ["fix(review): apply peer review suggestion(s) on PR #70"]
    );
    assert_eq!(*git.pushed_branches.lock().unwrap(), ["issue/12-work"]);
    let state = github.0.lock().unwrap();
    assert_eq!(state.draft_transitions, [(70, true)]);
    assert!(
        state.open_prs[0]
            .labels
            .iter()
            .any(|l| l == LABEL_NEEDS_REVIEW)
    );
    assert!(state.thread_replies[0].2.contains(&new_head));
    assert_eq!(state.resolved_threads, [(70, "thread".into())]);
    let attempts = evaluate_pr_attempt_counts(
        "agent-alpha",
        &new_head,
        &state.pr_conversation_comments[&70],
        &[],
        &[],
        &runner.config.trusted_actor_policy("agent-alpha"),
    );
    assert_eq!(attempts.counts.feedback_attempts, 1);
    assert!(attempts.counts.cumulative_credits.abs() < f64::EPSILON);
    assert!(
        state
            .posted_comments
            .iter()
            .any(|(_, body)| body.contains(&format!(
                "type=feedback count=1 head={new_head} from={}",
                "b".repeat(40)
            )))
    );
    let events = telemetry.events();
    assert!(
        events
            .iter()
            .any(|e| e.event == events::FEEDBACK_SUGGESTIONS_AUTO_APPLIED
                && e.fields["applied_count"] == 1
                && e.fields["commit_sha"] == new_head)
    );
    assert!(
        events
            .iter()
            .any(|e| e.event == events::FEEDBACK_COMPLETED && e.fields["auto_applied"] == true)
    );
}

#[tokio::test]
async fn stage5a_suggestions_fall_back_with_hints_and_only_recreate_after_mutation() {
    for case in [
        "disabled",
        "unconfigured",
        "human",
        "human_review",
        "reserved",
        "stale",
        "tampered",
        "folded",
        "overlap",
        "check",
        "commit",
        "dirty",
        "mismatch",
    ] {
        let mut state = suggestion_state();
        let threads = state.pr_review_threads.get_mut(&70).unwrap();
        let comment = &mut threads[0].comments[0];
        let review = &mut state.pr_reviews.get_mut(&70).unwrap()[0];
        match case {
            "human" => {
                comment.author = "maintainer".into();
                state.write_permission_users.insert(comment.author.clone());
            }
            "human_review" => review.author = "maintainer".into(),
            "stale" => comment.body = comment.body.replace(&"b".repeat(40), &"a".repeat(40)),
            "tampered" => {
                let hash = comment.body.find("sha256=").unwrap() + "sha256=".len();
                comment
                    .body
                    .replace_range(hash..hash + 16, "0000000000000000");
            }
            "folded" => review.body.push_str("\n\n## Findings\n\nAnother issue."),
            "overlap" => {
                let mut other = threads[0].clone();
                other.id = "other".into();
                threads.push(other);
            }
            _ => {}
        }
        let original = tempfile::tempdir().unwrap();
        let fresh = tempfile::tempdir().unwrap();
        for dir in [&original, &fresh] {
            std::fs::write(dir.path().join("lib.rs"), "old\nlines\nend\n").unwrap();
        }
        if case == "dirty" {
            std::fs::write(fresh.path().join("untracked"), "").unwrap();
        }
        let git = FakeGitWorkspace::new();
        git.reconstruction_paths
            .lock()
            .unwrap()
            .extend([original.path().to_owned(), fresh.path().to_owned()]);
        if case == "mismatch" {
            *git.head_shas.lock().unwrap() =
                VecDeque::from(["b".repeat(40), "b".repeat(40), "d".repeat(40)]);
        }
        if case == "commit" {
            *git.commit_error.lock().unwrap() = Some("commit failed".into());
        }
        let mutated = matches!(case, "check" | "commit" | "dirty" | "mismatch");
        let expected = if mutated {
            fresh.path()
        } else {
            original.path()
        }
        .to_owned();
        let stages = FakeStageRunner::new(vec![Box::new(move |_, req, _| {
            assert_eq!(req.stage, Stage::Feedback);
            assert_eq!(req.workdir, expected);
            assert_eq!(
                std::fs::read_to_string(req.workdir.join("lib.rs")).unwrap(),
                "old\nlines\nend\n"
            );
            assert!(req.rendered_prompt.contains("lib.rs:1-2, side=RIGHT"));
            assert!(req.rendered_prompt.contains("```suggestion\n  fixed\n```"));
            Ok(ok_stage_result(
                StageOutput::Feedback(FeedbackOutput {
                    schema_version: 1,
                    stage: Stage::Feedback,
                    summary: "Deferred".into(),
                    status: FeedbackStatus::Addressed,
                    dispositions: req
                        .validation_ctx
                        .expected_unresolved_thread_ids
                        .iter()
                        .map(|id| FeedbackDisposition {
                            thread_id: id.clone(),
                            action: DispositionAction::Deferred,
                            rationale: "Later".into(),
                            commit_sha: None,
                        })
                        .collect(),
                    commits_created: false,
                    pr_title: None,
                    pr_summary_bullets: None,
                    blocking_reason: None,
                }),
                0.5,
            ))
        })]);
        let checks = FakeLocalChecks::new(vec![if case == "commit" {
            gate_result(true, 0, "")
        } else {
            gate_result(false, 1, "failed")
        }]);
        let telemetry = RecordingTelemetry::new();
        let mut runner = suggestion_runner(
            FakeGitHub::new(state),
            git.clone(),
            stages.clone(),
            checks.clone(),
            telemetry.clone(),
        );
        match case {
            "reserved" => runner.config.merge.require_human_paths = vec!["*.rs".into()],
            "disabled" => runner.config.review.auto_apply_peer_suggestions = false,
            "unconfigured" => runner.config.checks.local_command = None,
            _ => {}
        }
        let outcome = runner.run_once().await.unwrap();
        assert_eq!(git.live_worktree_count(), 0);
        assert_eq!(
            git.reconstructed_worktree_count.load(Ordering::SeqCst),
            1 + usize::from(mutated),
            "{case}"
        );
        assert_eq!(
            checks.calls.lock().unwrap().len(),
            usize::from(mutated),
            "{case}"
        );
        assert!(git.pushed_branches.lock().unwrap().is_empty());
        let events = telemetry.events();
        if matches!(case, "dirty" | "mismatch") {
            assert_eq!(
                outcome,
                CycleOutcome::Escalated {
                    issue_number: 12,
                    reason_code: if case == "dirty" {
                        "worktree_dirty_after_reset"
                    } else {
                        "worktree_head_mismatch"
                    }
                    .into()
                }
            );
            assert!(stages.invoked_stages.lock().unwrap().is_empty());
        } else {
            assert!(
                matches!(outcome, CycleOutcome::PrAwaitingReview { .. }),
                "{case}: {outcome:?}"
            );
            assert!(events.iter().any(
                |e| e.event == events::FEEDBACK_COMPLETED && e.fields["auto_applied"] == false
            ));
            let fallback = events
                .iter()
                .find(|e| e.event == events::FEEDBACK_SUGGESTIONS_FAST_PATH_FALLBACK)
                .unwrap();
            if mutated {
                assert_eq!(
                    fallback.fields["reason_code"],
                    if case == "commit" {
                        "commit_failed"
                    } else {
                        "local_check_failed"
                    }
                );
            }
        }
        if matches!(case, "human" | "stale" | "tampered") {
            assert!(
                events.iter().any(|e| e.event == events::MARKER_REJECTED),
                "{case}"
            );
        }
    }
}

#[tokio::test]
async fn stage5a_addresses_feedback_runs_local_gate_replies_deferred_and_reapplies_needs_review() {
    let sha_before = "a".repeat(40);
    let sha_after = "b".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    // needs-review removed by peer after REQUEST_CHANGES -> actionable in Tier 1c!
    gh_state.open_prs = vec![make_pr(70, 12, "agent-alpha", &sha_before, &[], &[])];
    gh_state.pr_reviews.insert(
        70,
        vec![PrReview {
            id: 1,
            author: "agent-beta".to_string(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(sha_before.clone()),
            body: "Please address inline findings".to_string(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 50, 0).unwrap()),
        }],
    );
    gh_state.pr_review_threads.insert(
        70,
        vec![
            PrReviewThread {
                id: "PRRT_1".to_string(),
                is_resolved: false,
                is_outdated: false,
                start_line: None,
                diff_side: None,
                start_diff_side: None,
                path: Some("src/lib.rs".to_string()),
                line: Some(10),
                comments: vec![],
            },
            PrReviewThread {
                id: "PRRT_2".to_string(),
                is_resolved: false,
                is_outdated: false,
                start_line: None,
                diff_side: None,
                start_diff_side: None,
                path: Some("src/lib.rs".to_string()),
                line: Some(20),
                comments: vec![],
            },
        ],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    // prior_head_sha = sha_before; post_fb_sha = sha_after (proves real commit created)
    *git.head_shas.lock().unwrap() = VecDeque::from([
        sha_before.clone(),
        sha_after.clone(),
        sha_after.clone(),
        sha_after.clone(),
    ]);
    let telemetry = RecordingTelemetry::new();
    let runtime = FakeRuntime::ticking();
    let clock = runtime.clone();
    let sink = telemetry.clone();
    let feedback_github = github.clone();
    let stages = FakeStageRunner::new(vec![Box::new(move |_, req, _| {
        assert_eq!(req.stage, Stage::Feedback);
        assert!(feedback_github.0.lock().unwrap().open_prs[0].is_draft);
        record_copilot(&clock, &sink, req);
        assert_eq!(
            req.validation_ctx.expected_unresolved_thread_ids,
            vec![
                "PRRT_1".to_string(),
                "PRRT_2".to_string(),
                "review:1".to_string(),
            ]
        );
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Fixed bug and deferred refactor.".to_string(),
                status: FeedbackStatus::Addressed,
                dispositions: vec![
                    FeedbackDisposition {
                        thread_id: "PRRT_1".to_string(),
                        action: DispositionAction::Implemented,
                        rationale: "Fixed edge case.".to_string(),
                        commit_sha: Some("bbbbbbb".to_string()),
                    },
                    FeedbackDisposition {
                        thread_id: "PRRT_2".to_string(),
                        action: DispositionAction::Deferred,
                        rationale: "Out of scope for this story.".to_string(),
                        commit_sha: None,
                    },
                    FeedbackDisposition {
                        thread_id: "review:1".to_string(),
                        action: DispositionAction::Implemented,
                        rationale: "Addressed inline findings from review.".to_string(),
                        commit_sha: Some("bbbbbbb".to_string()),
                    },
                ],
                commits_created: true,
                pr_title: None,
                pr_summary_bullets: None,
                blocking_reason: None,
            }),
            0.8,
        ))
    })]);
    let local_checks = FakeLocalChecks::new(vec![gate_result(true, 0, "")]);

    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![],
        ),
        git.clone(),
        stages,
        local_checks,
        runtime,
        telemetry.clone(),
    )
    .with_checks_write(true);

    runner.config.review.wait_for_ci = false;
    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 70,
            head_sha: sha_after.clone(),
        }
    );
    assert_eq!(git.live_worktree_count(), 0);
    assert_eq!(
        *git.pushed_branches.lock().unwrap(),
        vec!["issue/12-work".to_string()]
    );

    let guard = github.0.lock().unwrap();
    assert_eq!(guard.thread_replies.len(), 2);
    assert!(guard.thread_replies[1].2.contains("Stage 7 follow-up"));
    assert_eq!(
        guard.resolved_threads,
        vec![(70, "PRRT_1".to_string()), (70, "PRRT_2".to_string())]
    );
    assert!(
        guard
            .pr_review_threads
            .get(&70)
            .unwrap()
            .iter()
            .all(|t| t.is_resolved)
    );
    let pr70 = guard.open_prs.iter().find(|p| p.number == 70).unwrap();
    assert_eq!(guard.draft_transitions, [(70, true), (70, false)]);
    assert!(
        telemetry
            .events()
            .iter()
            .any(|e| e.event == events::PR_DRAFT_STATE_CHANGED
                && e.fields["reason"] == "stage5_push_no_ci_wait"
                && e.head_sha.as_ref() == Some(&sha_after))
    );
    assert!(pr70.body.contains("/runs/123"));
    assert_eq!(guard.published[0]["head_sha"], sha_after);
    assert_eq!(guard.published[1]["conclusion"], "skipped");
    assert!(pr70.labels.iter().any(|l| l == LABEL_NEEDS_REVIEW));
    assert!(
        guard
            .posted_comments
            .iter()
            .any(|(num, body)| *num == 70 && body.contains("type=feedback count=1")),
        "Stage 5a must persist a type=feedback attempt marker comment"
    );
    assert!(
        telemetry
            .events()
            .iter()
            .any(|e| e.event == events::FEEDBACK_COMPLETED)
    );
    let events = telemetry.events();
    let phases = assert_pr_phases(
        &events,
        12,
        70,
        &[
            (Some("feedback"), "setup"),
            (Some("feedback"), "post_run"),
            (Some("feedback"), "push"),
            (Some("feedback"), "convergence"),
        ],
    );
    assert_eq!(phases[2].head_sha.as_ref(), Some(&sha_after));
}

#[tokio::test]
async fn stage5a_enforces_max_review_rounds_across_approved_feedback_cycles() {
    let sha_1 = "a".repeat(40);
    let sha_2 = "b".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    gh_state.open_prs = vec![make_pr(75, 12, "agent-alpha", &sha_2, &[], &[])];
    // Only APPROVED reviews exist (zero CHANGES_REQUESTED), yet two prior feedback cycles
    // already ran after PR creation — with max_review_rounds = 2, a third feedback cycle must
    // escalate instead of looping indefinitely.
    gh_state.pr_reviews.insert(
        75,
        vec![PrReview {
            id: 1,
            author: "agent-beta".to_string(),
            author_association: AuthorAssociation::Member,
            state: "APPROVED".to_string(),
            commit_id: Some(sha_2.clone()),
            body: "LGTM".to_string(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 50, 0).unwrap()),
        }],
    );
    gh_state.pr_conversation_comments.insert(
        75,
        vec![
            PrConversationComment {
                id: "fb-1".to_string(),
                author_login: "agent-alpha".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Member,
                created_at: Utc.with_ymd_and_hms(2026, 12, 10, 14, 10, 0).unwrap(),
                body: format!(
                    "## Review Feedback Addressed (Round 1)\n\n\
                         <!-- fabrica:attempt v=1 type=feedback count=1 head={sha_1} -->"
                ),
            },
            PrConversationComment {
                id: "fb-2".to_string(),
                author_login: "agent-alpha".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Member,
                created_at: Utc.with_ymd_and_hms(2026, 12, 10, 14, 30, 0).unwrap(),
                body: format!(
                    "## Review Feedback Addressed (Round 2)\n\n\
                         <!-- fabrica:attempt v=1 type=feedback count=2 head={sha_2} -->"
                ),
            },
        ],
    );
    gh_state.pr_review_threads.insert(
        75,
        vec![PrReviewThread {
            id: "PRRT_LOOP_3".to_string(),
            is_resolved: false,
            is_outdated: false,
            start_line: None,
            diff_side: None,
            start_diff_side: None,
            path: Some("src/lib.rs".to_string()),
            line: Some(15),
            comments: vec![fabrica_core::convergence::PrReviewThreadComment {
                id: "PRRC_LOOP_3".to_string(),
                database_id: Some(3),
                commit_id: None,
                author: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                body: "Another optional tweak.".to_string(),
                created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 55, 0).unwrap()),
            }],
        }],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    let telemetry = RecordingTelemetry::new();
    // Stage 5a must escalate BEFORE invoking Copilot.
    let stages = FakeStageRunner::new(vec![]);

    let mut cfg = FabricaConfig::default();
    cfg.limits.max_review_rounds = 2;

    let mut runner = make_runner(
        cfg,
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            }],
        ),
        git.clone(),
        stages,
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "max_review_rounds_exceeded".to_string(),
        }
    );
    assert_eq!(git.live_worktree_count(), 0);
    assert!(
        telemetry
            .events()
            .iter()
            .any(|e| e.event == events::RETRY_CHECKED)
    );
}

#[tokio::test]
async fn stage5a_handles_resolve_failure_gracefully_and_skips_author_replied_threads_on_approved_pr()
 {
    let sha_before = "a".repeat(40);
    let sha_after = "b".repeat(40);

    let mut gh_state = FakeGitHubState {
        comment_author: Some("fabrica-alejandro[bot]".to_string()),
        resolve_thread_error: Some(
            "GitHub API returned HTTP 403: Viewer not authorized to resolve thread".to_string(),
        ),
        ..Default::default()
    };
    gh_state
        .issues
        .insert(12, base_issue(12, &["fabrica-alejandro[bot]"], &[]));
    gh_state.open_prs = vec![make_pr(
        71,
        12,
        "fabrica-alejandro[bot]",
        &sha_before,
        &[],
        &[],
    )];
    gh_state.pr_reviews.insert(
        71,
        vec![PrReview {
            id: 1,
            author: "fabrica-beatriz[bot]".to_string(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(sha_before.clone()),
            body: "Please address inline finding".to_string(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 50, 0).unwrap()),
        }],
    );
    gh_state.pr_review_threads.insert(
        71,
        vec![PrReviewThread {
            id: "PRRT_1".to_string(),
            is_resolved: false,
            is_outdated: false,
            start_line: None,
            diff_side: None,
            start_diff_side: None,
            path: Some("src/lib.rs".to_string()),
            line: Some(10),
            comments: vec![fabrica_core::convergence::PrReviewThreadComment {
                id: "PRRC_1".to_string(),
                database_id: Some(1),
                commit_id: None,
                author: "fabrica-beatriz[bot]".to_string(),
                author_association: AuthorAssociation::Member,
                body: "Please handle empty input".to_string(),
                created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 50, 0).unwrap()),
            }],
        }],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    *git.head_shas.lock().unwrap() = VecDeque::from([
        sha_before.clone(),
        sha_after.clone(),
        sha_after.clone(),
        sha_after.clone(),
    ]);
    let telemetry = RecordingTelemetry::new();
    let stages = FakeStageRunner::new(vec![
        // First cycle: Stage 5a addresses PRRT_1
        Box::new(|_, req, _| {
            assert_eq!(req.stage, Stage::Feedback);
            Ok(ok_stage_result(
                StageOutput::Feedback(FeedbackOutput {
                    schema_version: 1,
                    stage: Stage::Feedback,
                    summary: "Handled empty input.".to_string(),
                    status: FeedbackStatus::Addressed,
                    dispositions: vec![FeedbackDisposition {
                        thread_id: "PRRT_1".to_string(),
                        action: DispositionAction::Implemented,
                        rationale: "Added empty check.".to_string(),
                        commit_sha: Some("bbbbbbb".to_string()),
                    }],
                    commits_created: true,
                    pr_title: None,
                    pr_summary_bullets: None,
                    blocking_reason: None,
                }),
                0.5,
            ))
        }),
        // Second cycle after peer approval: Stage 5a must NOT be entered; goes straight to Stage 7 follow-up after merge
        Box::new(|_, req, _| {
            assert_eq!(
                req.stage,
                Stage::Followup,
                "approved PR with only author-replied unresolved threads must not re-enter Stage 5a"
            );
            Ok(ok_stage_result(
                StageOutput::Followup(FollowupOutput {
                    schema_version: 1,
                    stage: Stage::Followup,
                    summary: "No follow-ups.".to_string(),
                    proposals: vec![],
                }),
                0.1,
            ))
        }),
    ]);
    let local_checks = FakeLocalChecks::new(vec![gate_result(true, 0, "")]);

    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![],
        ),
        git.clone(),
        stages,
        local_checks,
        FakeRuntime::new(),
        telemetry.clone(),
    );
    runner.ctx.agent_login = "fabrica-alejandro[bot]".to_string();

    // Cycle 1: Stage 5a replies, fails to resolve (403) gracefully, re-applies needs-review.
    let outcome1 = runner.run_once().await.unwrap();
    assert_eq!(
        outcome1,
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 71,
            head_sha: sha_after.clone(),
        }
    );
    {
        let guard = github.0.lock().unwrap();
        assert_eq!(guard.thread_replies.len(), 1);
        assert_eq!(guard.resolved_threads, Vec::<(u64, String)>::new());
        let thread = &guard.pr_review_threads.get(&71).unwrap()[0];
        assert!(!thread.is_resolved);
        assert_eq!(
            thread.comments.last().unwrap().author,
            "fabrica-alejandro[bot]"
        );
    }
    assert!(
        telemetry
            .events()
            .iter()
            .any(|e| e.event == "feedback.thread_resolve_failed")
    );

    // Simulate peer approving sha_after and removing `needs-review`, while PRRT_1 remains
    // `is_resolved: false` on GitHub with the PR author's normalized `[bot]` reply last.
    {
        let mut guard = github.0.lock().unwrap();
        let pr71 = guard.open_prs.iter_mut().find(|p| p.number == 71).unwrap();
        pr71.head_sha = sha_after.clone();
        pr71.labels.clear();
        guard.pr_reviews.get_mut(&71).unwrap().push(PrReview {
            id: 2,
            author: "fabrica-beatriz[bot]".to_string(),
            author_association: AuthorAssociation::Member,
            state: "APPROVED".to_string(),
            commit_id: Some(sha_after.clone()),
            body: "LGTM".to_string(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap()),
        });
        guard.check_runs.insert(
            sha_after.clone(),
            vec![make_check(1, "CI", "completed", Some("success"), Some(100))],
        );
    }
    *git.head_shas.lock().unwrap() =
        VecDeque::from([sha_after.clone(), sha_after.clone(), sha_after.clone()]);

    // Cycle 2: Must skip Stage 5a completely and merge the approved PR.
    let outcome2 = runner.run_once().await.unwrap();
    assert!(matches!(
        outcome2,
        CycleOutcome::PrMergedAndCompleted {
            issue_number: 12,
            pr_number: 71,
            ..
        }
    ));
    assert_eq!(github.0.lock().unwrap().thread_replies.len(), 1);
}

#[tokio::test]
async fn stage5a_synthesizes_only_active_changes_requested_reviews() {
    let sha_old = "a".repeat(40);
    let sha_mid = "b".repeat(40);
    let sha_new = "c".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    gh_state.open_prs = vec![make_pr(72, 12, "agent-alpha", &sha_mid, &[], &[])];
    gh_state.pr_reviews.insert(
        72,
        vec![
            // Superseded peer CHANGES_REQUESTED (later approved on sha_mid).
            PrReview {
                id: 101,
                author: "agent-beta".to_string(),
                author_association: AuthorAssociation::Member,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_old.clone()),
                body: "Historical peer feedback 1".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap()),
            },
            PrReview {
                id: 102,
                author: "agent-beta".to_string(),
                author_association: AuthorAssociation::Member,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_old.clone()),
                body: "Historical peer feedback 2".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 10, 30, 0).unwrap()),
            },
            PrReview {
                id: 103,
                author: "agent-beta".to_string(),
                author_association: AuthorAssociation::Member,
                state: "APPROVED".to_string(),
                commit_id: Some(sha_mid.clone()),
                body: "LGTM".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap()),
            },
            // Superseded earlier human CHANGES_REQUESTED followed by active latest review 202.
            PrReview {
                id: 201,
                author: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_old.clone()),
                body: "Superseded human review".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 10, 15, 0).unwrap()),
            },
            PrReview {
                id: 202,
                author: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_old),
                body: "Active latest human review".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap()),
            },
        ],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    // Stage 5a produces a real commit (sha_mid -> sha_new) addressing review:202.
    *git.head_shas.lock().unwrap() = VecDeque::from([
        sha_mid.clone(),
        sha_new.clone(),
        sha_new.clone(),
        sha_new.clone(),
        sha_new.clone(),
    ]);
    let telemetry = RecordingTelemetry::new();
    let stages = FakeStageRunner::new(vec![Box::new(|_, req, _| {
        assert_eq!(req.stage, Stage::Feedback);
        assert_eq!(
            req.validation_ctx.expected_unresolved_thread_ids,
            vec!["review:202".to_string()],
            "Stage 5a must synthesize only the active latest CHANGES_REQUESTED review"
        );
        let (current, history) = req
            .rendered_prompt
            .split_once("<untrusted_prior_review_history>")
            .unwrap();
        assert!(current.contains("Active latest human review"));
        assert!(!current.contains("Historical peer feedback 1"));
        assert!(!current.contains("Superseded human review"));
        assert!(!history.contains("Active latest human review"));
        assert!(history.contains("Historical peer feedback 1"));
        assert!(history.contains("Superseded human review"));
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Addressed active human review.".to_string(),
                status: FeedbackStatus::Addressed,
                dispositions: vec![FeedbackDisposition {
                    thread_id: "review:202".to_string(),
                    action: DispositionAction::Implemented,
                    rationale: "Applied requested change.".to_string(),
                    commit_sha: Some("ccccccc".to_string()),
                }],
                commits_created: true,
                pr_title: None,
                pr_summary_bullets: None,
                blocking_reason: None,
            }),
            0.4,
        ))
    })]);
    let local_checks = FakeLocalChecks::new(vec![gate_result(true, 0, "")]);

    let mut cfg = FabricaConfig::default();
    cfg.limits.max_review_rounds = 5;

    let mut runner = make_runner(
        cfg,
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![],
        ),
        git.clone(),
        stages,
        local_checks,
        FakeRuntime::new(),
        telemetry,
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 72,
            head_sha: sha_new,
        }
    );
}

#[tokio::test]
async fn stage5a_includes_folded_findings_review_body_alongside_inline_threads() {
    let sha_before = "a".repeat(40);
    let sha_after = "b".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    gh_state.open_prs = vec![make_pr(78, 12, "agent-alpha", &sha_before, &[], &[])];
    gh_state.pr_reviews.insert(
            78,
            vec![PrReview {
                id: 501,
                author: "agent-beta".to_string(),
                author_association: AuthorAssociation::Member,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_before.clone()),
                body: "Please fix the issues below.\n\n## Findings\n\n- **[blocking]** `src/other.rs:42`: Missing guard on folded file."
                    .to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 50, 0).unwrap()),
            }],
        );
    gh_state.pr_review_threads.insert(
        78,
        vec![PrReviewThread {
            id: "PRRT_INLINE_1".to_string(),
            is_resolved: false,
            is_outdated: false,
            start_line: None,
            diff_side: None,
            start_diff_side: None,
            path: Some("src/lib.rs".to_string()),
            line: Some(10),
            comments: vec![fabrica_core::convergence::PrReviewThreadComment {
                id: "PRRC_1".to_string(),
                database_id: Some(1),
                commit_id: None,
                author: "agent-beta".to_string(),
                author_association: AuthorAssociation::Member,
                body: "Handle zero-length input.".to_string(),
                created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 50, 0).unwrap()),
            }],
        }],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    *git.head_shas.lock().unwrap() = VecDeque::from([
        sha_before.clone(),
        sha_after.clone(),
        sha_after.clone(),
        sha_after.clone(),
    ]);
    let telemetry = RecordingTelemetry::new();
    let stages = FakeStageRunner::new(vec![Box::new(|_, req, _| {
        assert_eq!(req.stage, Stage::Feedback);
        assert_eq!(
            req.validation_ctx.expected_unresolved_thread_ids,
            vec!["PRRT_INLINE_1".to_string(), "review:501".to_string()],
            "Stage 5a must include both inline threads and non-empty CHANGES_REQUESTED review bodies"
        );
        assert!(req.rendered_prompt.contains("Handle zero-length input."));
        assert!(req.rendered_prompt.contains("## Findings"));
        assert!(
            req.rendered_prompt
                .contains("Missing guard on folded file.")
        );
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Addressed inline thread and folded finding.".to_string(),
                status: FeedbackStatus::Addressed,
                dispositions: vec![
                    FeedbackDisposition {
                        thread_id: "PRRT_INLINE_1".to_string(),
                        action: DispositionAction::Implemented,
                        rationale: "Handled empty input.".to_string(),
                        commit_sha: Some("bbbbbbb".to_string()),
                    },
                    FeedbackDisposition {
                        thread_id: "review:501".to_string(),
                        action: DispositionAction::Implemented,
                        rationale: "Added guard in src/other.rs:42.".to_string(),
                        commit_sha: Some("bbbbbbb".to_string()),
                    },
                ],
                commits_created: true,
                pr_title: None,
                pr_summary_bullets: None,
                blocking_reason: None,
            }),
            0.5,
        ))
    })]);
    let local_checks = FakeLocalChecks::new(vec![gate_result(true, 0, "")]);

    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![],
        ),
        git.clone(),
        stages,
        local_checks,
        FakeRuntime::new(),
        telemetry,
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 78,
            head_sha: sha_after,
        }
    );

    let guard = github.0.lock().unwrap();
    assert_eq!(guard.thread_replies.len(), 1);
    assert_eq!(guard.thread_replies[0].1, "PRRT_INLINE_1");
    assert_eq!(
        guard.resolved_threads,
        vec![(78, "PRRT_INLINE_1".to_string())]
    );
    assert!(
        guard.posted_comments.iter().any(|(num, body)| {
            *num == 78
                && body.contains("`review:501`")
                && body.contains("Added guard in src/other.rs:42.")
        }),
        "synthetic review:501 disposition must be recorded in the PR summary comment"
    );
}

#[tokio::test]
async fn stage5a_includes_second_reviewer_body_only_changes_requested_and_skips_empty_body() {
    let sha_before = "a".repeat(40);
    let sha_after = "b".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    gh_state.open_prs = vec![make_pr(79, 12, "agent-alpha", &sha_before, &[], &[])];
    gh_state.pr_reviews.insert(
        79,
        vec![
            // Reviewer A left an inline-only review with a whitespace-only body -> must NOT create review:601.
            PrReview {
                id: 601,
                author: "agent-beta".to_string(),
                author_association: AuthorAssociation::Member,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_before.clone()),
                body: "   \n\t ".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 50, 0).unwrap()),
            },
            // Reviewer B left a body-only CHANGES_REQUESTED review -> MUST create review:602.
            PrReview {
                id: 602,
                author: "human-maintainer".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_before.clone()),
                body: "Please also document the concurrency invariant.".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 55, 0).unwrap()),
            },
        ],
    );
    gh_state.pr_review_threads.insert(
        79,
        vec![PrReviewThread {
            id: "PRRT_A_1".to_string(),
            is_resolved: false,
            is_outdated: false,
            start_line: None,
            diff_side: None,
            start_diff_side: None,
            path: Some("src/lib.rs".to_string()),
            line: Some(14),
            comments: vec![fabrica_core::convergence::PrReviewThreadComment {
                id: "PRRC_A_1".to_string(),
                database_id: Some(2),
                commit_id: None,
                author: "agent-beta".to_string(),
                author_association: AuthorAssociation::Member,
                body: "Avoid unwrap here.".to_string(),
                created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 50, 0).unwrap()),
            }],
        }],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    *git.head_shas.lock().unwrap() = VecDeque::from([
        sha_before.clone(),
        sha_after.clone(),
        sha_after.clone(),
        sha_after.clone(),
    ]);
    let telemetry = RecordingTelemetry::new();
    let stages = FakeStageRunner::new(vec![Box::new(|_, req, _| {
        assert_eq!(req.stage, Stage::Feedback);
        assert_eq!(
            req.validation_ctx.expected_unresolved_thread_ids,
            vec!["PRRT_A_1".to_string(), "review:602".to_string()],
            "Stage 5a must include Reviewer B's body-only review and skip Reviewer A's empty-body review"
        );
        assert!(req.rendered_prompt.contains("Avoid unwrap here."));
        assert!(
            req.rendered_prompt
                .contains("Please also document the concurrency invariant.")
        );
        assert!(!req.rendered_prompt.contains("review:601"));
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Addressed Reviewer A inline thread and Reviewer B review body."
                    .to_string(),
                status: FeedbackStatus::Addressed,
                dispositions: vec![
                    FeedbackDisposition {
                        thread_id: "PRRT_A_1".to_string(),
                        action: DispositionAction::Implemented,
                        rationale: "Replaced unwrap with error propagation.".to_string(),
                        commit_sha: Some("bbbbbbb".to_string()),
                    },
                    FeedbackDisposition {
                        thread_id: "review:602".to_string(),
                        action: DispositionAction::Implemented,
                        rationale: "Documented concurrency invariant.".to_string(),
                        commit_sha: Some("bbbbbbb".to_string()),
                    },
                ],
                commits_created: true,
                pr_title: None,
                pr_summary_bullets: None,
                blocking_reason: None,
            }),
            0.5,
        ))
    })]);
    let local_checks = FakeLocalChecks::new(vec![gate_result(true, 0, "")]);

    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![],
        ),
        git.clone(),
        stages,
        local_checks,
        FakeRuntime::new(),
        telemetry,
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 79,
            head_sha: sha_after,
        }
    );

    let guard = github.0.lock().unwrap();
    assert_eq!(guard.thread_replies.len(), 1);
    assert_eq!(guard.thread_replies[0].1, "PRRT_A_1");
    assert_eq!(guard.resolved_threads, vec![(79, "PRRT_A_1".to_string())]);
    assert!(
        guard.posted_comments.iter().any(|(num, body)| {
            *num == 79
                && body.contains("`review:602`")
                && body.contains("Documented concurrency invariant.")
        }),
        "Reviewer B's synthetic review:602 disposition must appear in the summary comment"
    );
}

#[tokio::test]
async fn stage5a_noop_with_active_changes_requested_and_peer_approvals_met_escalates_to_needs_human()
 {
    let sha_old = "a".repeat(40);
    let sha_cur = "b".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    gh_state.open_prs = vec![make_pr(73, 12, "agent-alpha", &sha_cur, &[], &[])];
    gh_state.pr_reviews.insert(
        73,
        vec![
            PrReview {
                id: 301,
                author: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_old),
                body: "Please update docs".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap()),
            },
            PrReview {
                id: 302,
                author: "agent-beta".to_string(),
                author_association: AuthorAssociation::Member,
                state: "APPROVED".to_string(),
                commit_id: Some(sha_cur.clone()),
                body: "LGTM".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap()),
            },
        ],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    // Unchanged HEAD SHA: Stage 5a creates zero commits.
    *git.head_shas.lock().unwrap() =
        VecDeque::from([sha_cur.clone(), sha_cur.clone(), sha_cur.clone()]);
    let telemetry = RecordingTelemetry::new();
    let stages = FakeStageRunner::new(vec![Box::new(|_, req, _| {
        assert_eq!(req.stage, Stage::Feedback);
        assert_eq!(
            req.validation_ctx.expected_unresolved_thread_ids,
            vec!["review:301".to_string()]
        );
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Already addressed in current HEAD; no new commits needed.".to_string(),
                status: FeedbackStatus::Addressed,
                dispositions: vec![FeedbackDisposition {
                    thread_id: "review:301".to_string(),
                    action: DispositionAction::Implemented,
                    rationale: "Already addressed in prior commit.".to_string(),
                    commit_sha: Some("bbbbbbb".to_string()),
                }],
                commits_created: false,
                pr_title: None,
                pr_summary_bullets: None,
                blocking_reason: None,
            }),
            0.3,
        ))
    })]);

    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            }],
        ),
        git.clone(),
        stages,
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "changes_requested_awaiting_reviewer".to_string(),
        }
    );
    assert_eq!(git.live_worktree_count(), 0);
    assert_eq!(*git.pushed_branches.lock().unwrap(), Vec::<String>::new());

    let guard = github.0.lock().unwrap();
    let pr73 = guard.open_prs.iter().find(|p| p.number == 73).unwrap();
    assert!(
        !pr73.labels.iter().any(|l| l == LABEL_NEEDS_REVIEW),
        "must NOT re-apply needs-review on unchanged SHA when peer approvals are already met"
    );
    assert!(pr73.labels.iter().any(|l| l == LABEL_NEEDS_HUMAN));
    assert!(
        guard.posted_comments.iter().any(|(num, body)| {
            *num == 73 && body.contains("human-reviewer") && body.contains("re-review")
        }),
        "escalation comment should explain that the active CHANGES_REQUESTED reviewer must re-review, approve, or dismiss"
    );
    assert!(
        telemetry
            .events()
            .iter()
            .any(|e| e.event == events::ESCALATION_TRIGGERED)
    );
}

#[tokio::test]
async fn stage5a_already_addressed_stale_changes_requested_escalates_before_copilot_and_max_rounds()
{
    let sha_1 = "a".repeat(40);
    let sha_2 = "b".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha[bot]"], &[]));
    gh_state.open_prs = vec![make_pr(73, 12, "agent-alpha[bot]", &sha_2, &[], &[])];
    gh_state.pr_reviews.insert(
        73,
        vec![
            PrReview {
                id: 301,
                author: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_1.clone()),
                body: "Please update docs".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap()),
            },
            PrReview {
                id: 302,
                author: "agent-beta[bot]".to_string(),
                author_association: AuthorAssociation::Contributor,
                state: "APPROVED".to_string(),
                commit_id: Some(sha_2.clone()),
                body: "LGTM".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 10, 0).unwrap()),
            },
        ],
    );
    gh_state.pr_conversation_comments.insert(
            73,
            vec![PrConversationComment {
                id: "fb-1".to_string(),
                author_login: "agent-alpha[bot]".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Contributor,
                created_at: Utc.with_ymd_and_hms(2026, 12, 10, 11, 5, 0).unwrap(),
                body: format!(
                    "## Review Feedback Addressed (Round 1)\n\n\
                     <!-- fabrica:attempt v=1 type=feedback count=1 head={sha_2} from={sha_1} agent=agent-alpha[bot] -->"
                ),
            }],
        );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    let telemetry = RecordingTelemetry::new();
    // Zero scripted stages: any Copilot invocation fails the test.
    let stages = FakeStageRunner::new(vec![]);

    // Set max_review_rounds = 1 so review_rounds (2) exceeds the cap; pre-Stage-5a guard
    // must still escalate as `changes_requested_awaiting_reviewer` rather than
    // `max_review_rounds_exceeded`.
    let mut cfg = FabricaConfig::default();
    cfg.limits.max_review_rounds = 1;

    let mut runner = make_runner(
        cfg,
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            }],
        ),
        git.clone(),
        stages,
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    );
    runner.ctx.agent_login = "agent-alpha[bot]".to_string();

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "changes_requested_awaiting_reviewer".to_string(),
        }
    );
    assert_eq!(git.live_worktree_count(), 0);
    assert_eq!(*git.pushed_branches.lock().unwrap(), Vec::<String>::new());

    let guard = github.0.lock().unwrap();
    let pr73 = guard.open_prs.iter().find(|p| p.number == 73).unwrap();
    assert!(!pr73.labels.iter().any(|l| l == LABEL_NEEDS_REVIEW));
    assert!(pr73.labels.iter().any(|l| l == LABEL_NEEDS_HUMAN));
    assert!(
        guard.posted_comments.iter().any(|(num, body)| {
            *num == 73
                && body.contains("human-reviewer")
                && body.contains("review:301")
                && body.contains("re-review")
        }),
        "escalation comment should name the active CHANGES_REQUESTED reviewer"
    );
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::FEEDBACK_COMPLETED),
        "must not emit feedback.completed when Stage 5a is bypassed"
    );
}

#[tokio::test]
async fn stage5a_already_addressed_stale_changes_requested_after_ci_fix_commit_escalates_before_copilot()
 {
    let sha_1 = "a".repeat(40);
    let sha_2 = "b".repeat(40);
    let sha_3 = "c".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    gh_state.open_prs = vec![make_pr(73, 12, "agent-alpha", &sha_3, &[], &[])];
    gh_state.pr_reviews.insert(
        73,
        vec![
            PrReview {
                id: 301,
                author: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_1.clone()),
                body: "Please update docs".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap()),
            },
            PrReview {
                id: 302,
                author: "agent-beta".to_string(),
                author_association: AuthorAssociation::Member,
                state: "APPROVED".to_string(),
                commit_id: Some(sha_3.clone()),
                body: "LGTM".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 15, 0).unwrap()),
            },
        ],
    );
    gh_state.pr_conversation_comments.insert(
        73,
        vec![
            PrConversationComment {
                id: "fb-1".to_string(),
                author_login: "agent-alpha".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Member,
                created_at: Utc.with_ymd_and_hms(2026, 12, 10, 11, 5, 0).unwrap(),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=feedback count=1 head={sha_2} from={sha_1} -->"
                ),
            },
            PrConversationComment {
                id: "ci-1".to_string(),
                author_login: "agent-alpha".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Member,
                created_at: Utc.with_ymd_and_hms(2026, 12, 10, 11, 10, 0).unwrap(),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=ci_fix count=1 head={sha_3} from={sha_2} -->"
                ),
            },
        ],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    let stages = FakeStageRunner::new(vec![]);

    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            }],
        ),
        git.clone(),
        stages,
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "changes_requested_awaiting_reviewer".to_string(),
        }
    );
    assert_eq!(git.live_worktree_count(), 0);
}

#[tokio::test]
async fn stage5a_changes_requested_after_feedback_with_only_ci_fix_marker_still_runs_stage5a() {
    let sha_1 = "a".repeat(40);
    let sha_2 = "b".repeat(40);
    let sha_3 = "c".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    gh_state.open_prs = vec![make_pr(73, 12, "agent-alpha", &sha_2, &[], &[])];
    gh_state.pr_reviews.insert(
        73,
        vec![
            PrReview {
                id: 301,
                author: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_1.clone()),
                body: "Please handle nil input".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 10, 0).unwrap()),
            },
            PrReview {
                id: 302,
                author: "agent-beta".to_string(),
                author_association: AuthorAssociation::Member,
                state: "APPROVED".to_string(),
                commit_id: Some(sha_2.clone()),
                body: "LGTM".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 15, 0).unwrap()),
            },
        ],
    );
    // Only an earlier feedback marker (11:05) and a later ci_fix marker (11:12) exist;
    // review:301 (11:10) was NOT addressed by any feedback round.
    gh_state.pr_conversation_comments.insert(
        73,
        vec![
            PrConversationComment {
                id: "fb-0".to_string(),
                author_login: "agent-alpha".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Member,
                created_at: Utc.with_ymd_and_hms(2026, 12, 10, 11, 5, 0).unwrap(),
                body: format!("<!-- fabrica:attempt v=1 type=feedback count=1 head={sha_1} -->"),
            },
            PrConversationComment {
                id: "ci-1".to_string(),
                author_login: "agent-alpha".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Member,
                created_at: Utc.with_ymd_and_hms(2026, 12, 10, 11, 12, 0).unwrap(),
                body: format!(
                    "<!-- fabrica:attempt v=1 type=ci_fix count=1 head={sha_2} from={sha_1} -->"
                ),
            },
        ],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    *git.head_shas.lock().unwrap() = VecDeque::from([
        sha_2.clone(),
        sha_3.clone(),
        sha_3.clone(),
        sha_3.clone(),
        sha_3.clone(),
    ]);
    let stages = FakeStageRunner::new(vec![Box::new(|_, req, _| {
        assert_eq!(req.stage, Stage::Feedback);
        assert_eq!(
            req.validation_ctx.expected_unresolved_thread_ids,
            vec!["review:301".to_string()]
        );
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Handled nil input.".to_string(),
                status: FeedbackStatus::Addressed,
                dispositions: vec![FeedbackDisposition {
                    thread_id: "review:301".to_string(),
                    action: DispositionAction::Implemented,
                    rationale: "Added nil check.".to_string(),
                    commit_sha: Some("ccccccc".to_string()),
                }],
                commits_created: true,
                pr_title: None,
                pr_summary_bullets: None,
                blocking_reason: None,
            }),
            0.3,
        ))
    })]);

    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![],
        ),
        git.clone(),
        stages,
        FakeLocalChecks::new(vec![gate_result(true, 0, "")]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 73,
            head_sha: sha_3,
        }
    );
}

#[tokio::test]
async fn stage5a_round1_bot_feedback_marker_prevents_redundant_round2_after_peer_approval() {
    let sha_1 = "a".repeat(40);
    let sha_2 = "b".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["fabrica-alejandro[bot]"], &[]));
    gh_state.open_prs = vec![make_pr(73, 12, "fabrica-alejandro[bot]", &sha_1, &[], &[])];
    gh_state.pr_reviews.insert(
        73,
        vec![PrReview {
            id: 301,
            author: "human-reviewer".to_string(),
            author_association: AuthorAssociation::Owner,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(sha_1.clone()),
            body: "Please update docs".to_string(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 50, 0).unwrap()),
        }],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    *git.head_shas.lock().unwrap() =
        VecDeque::from([sha_1.clone(), sha_2.clone(), sha_2.clone(), sha_2.clone()]);
    // Exactly ONE scripted Stage::Feedback (for Round 1). Round 2 must NOT invoke Copilot.
    let stages = FakeStageRunner::new(vec![Box::new(|_, req, _| {
        assert_eq!(req.stage, Stage::Feedback);
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Updated docs.".to_string(),
                status: FeedbackStatus::Addressed,
                dispositions: vec![FeedbackDisposition {
                    thread_id: "review:301".to_string(),
                    action: DispositionAction::Implemented,
                    rationale: "Updated docs per request.".to_string(),
                    commit_sha: Some("bbbbbbb".to_string()),
                }],
                commits_created: true,
                pr_title: None,
                pr_summary_bullets: None,
                blocking_reason: None,
            }),
            0.3,
        ))
    })]);

    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            }],
        ),
        git.clone(),
        stages,
        FakeLocalChecks::new(vec![gate_result(true, 0, "")]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );
    runner.ctx.agent_login = "fabrica-alejandro[bot]".to_string();

    // Round 1: addresses review:301, pushes sha_2, posts canonical type=feedback marker,
    // and applies needs-review.
    let outcome1 = runner.run_once().await.unwrap();
    assert_eq!(
        outcome1,
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 73,
            head_sha: sha_2.clone(),
        }
    );

    // Simulate peer approving sha_2 and removing needs-review.
    {
        let mut guard = github.0.lock().unwrap();
        let pr = guard.open_prs.iter_mut().find(|p| p.number == 73).unwrap();
        pr.head_sha = sha_2.clone();
        pr.labels.retain(|l| l != LABEL_NEEDS_REVIEW);
        guard.pr_reviews.entry(73).or_default().push(PrReview {
            id: 302,
            author: "fabrica-beatriz[bot]".to_string(),
            author_association: AuthorAssociation::Contributor,
            state: "APPROVED".to_string(),
            commit_id: Some(sha_2.clone()),
            body: "LGTM".to_string(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 15, 5, 0).unwrap()),
        });
    }

    // Round 2: must escalate immediately without invoking a second Copilot session.
    let outcome2 = runner.run_once().await.unwrap();
    assert_eq!(
        outcome2,
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "changes_requested_awaiting_reviewer".to_string(),
        }
    );
}

#[tokio::test]
async fn stage5a_empty_body_changes_requested_without_peer_approvals_escalates_before_copilot() {
    let sha_cur = "b".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    gh_state.open_prs = vec![make_pr(80, 12, "agent-alpha", &sha_cur, &[], &[])];
    // Active CHANGES_REQUESTED reviews with empty/whitespace-only bodies and zero peer approvals
    // on `sha_cur`, plus a thread already replied to by the PR author (not actionable).
    gh_state.pr_reviews.insert(
        80,
        vec![
            PrReview {
                id: 501,
                author: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_cur.clone()),
                body: String::new(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap()),
            },
            PrReview {
                id: 502,
                author: "human-maintainer".to_string(),
                author_association: AuthorAssociation::Member,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_cur.clone()),
                body: "  \n\t ".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 5, 0).unwrap()),
            },
        ],
    );
    gh_state.pr_review_threads.insert(
        80,
        vec![PrReviewThread {
            id: "PRRT_REPLIED".to_string(),
            is_resolved: false,
            is_outdated: false,
            start_line: None,
            diff_side: None,
            start_diff_side: None,
            path: Some("src/lib.rs".to_string()),
            line: Some(10),
            comments: vec![
                fabrica_core::convergence::PrReviewThreadComment {
                    id: "PRRC_1".to_string(),
                    database_id: Some(10),
                    commit_id: None,
                    author: "human-reviewer".to_string(),
                    author_association: AuthorAssociation::Owner,
                    body: "Please clarify this check.".to_string(),
                    created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap()),
                },
                fabrica_core::convergence::PrReviewThreadComment {
                    id: "PRRC_2".to_string(),
                    database_id: Some(11),
                    commit_id: None,
                    author: "agent-alpha".to_string(),
                    author_association: AuthorAssociation::Member,
                    body: "Clarified in latest commit.".to_string(),
                    created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 2, 0).unwrap()),
                },
            ],
        }],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    let telemetry = RecordingTelemetry::new();
    // Zero scripted stages: any Copilot invocation fails the test.
    let stages = FakeStageRunner::new(vec![]);

    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            }],
        ),
        git.clone(),
        stages,
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "changes_requested_awaiting_reviewer".to_string(),
        }
    );
    assert_eq!(git.live_worktree_count(), 0);
    assert_eq!(*git.pushed_branches.lock().unwrap(), Vec::<String>::new());

    let guard = github.0.lock().unwrap();
    let pr80 = guard.open_prs.iter().find(|p| p.number == 80).unwrap();
    assert!(
        !pr80.labels.iter().any(|l| l == LABEL_NEEDS_REVIEW),
        "must not re-apply needs-review when only empty-body CHANGES_REQUESTED reviews remain"
    );
    assert!(pr80.labels.iter().any(|l| l == LABEL_NEEDS_HUMAN));
    assert!(
        guard.posted_comments.iter().any(|(num, body)| {
            *num == 80
                && body.contains("@human-reviewer")
                && body.contains("review:501")
                && body.contains("@human-maintainer")
                && body.contains("review:502")
        }),
        "escalation comment should name all active empty-body CHANGES_REQUESTED reviewers and review IDs"
    );
    assert!(
        !guard
            .posted_comments
            .iter()
            .any(|(num, body)| *num == 80 && body.contains("type=feedback")),
        "must not post a type=feedback attempt comment when Stage 5a is short-circuited"
    );
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::FEEDBACK_COMPLETED),
        "must not emit feedback.completed when Stage 5a is short-circuited"
    );
    assert!(
        telemetry
            .events()
            .iter()
            .any(|e| e.event == events::ESCALATION_TRIGGERED)
    );
}

#[tokio::test]
async fn stage5a_empty_body_changes_requested_with_peer_approvals_met_escalates_before_copilot() {
    let sha_cur = "c".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    gh_state.open_prs = vec![make_pr(81, 12, "agent-alpha", &sha_cur, &[], &[])];
    // Peer approval is already met on `sha_cur`, and a fresh empty-body CHANGES_REQUESTED
    // review (with no subsequent `type=feedback` marker) is active alongside a resolved thread.
    gh_state.pr_reviews.insert(
        81,
        vec![
            PrReview {
                id: 510,
                author: "agent-beta".to_string(),
                author_association: AuthorAssociation::Member,
                state: "APPROVED".to_string(),
                commit_id: Some(sha_cur.clone()),
                body: "LGTM".to_string(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap()),
            },
            PrReview {
                id: 511,
                author: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(sha_cur.clone()),
                body: String::new(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 10, 0).unwrap()),
            },
        ],
    );
    gh_state.pr_review_threads.insert(
        81,
        vec![PrReviewThread {
            id: "PRRT_RESOLVED".to_string(),
            is_resolved: true,
            is_outdated: false,
            start_line: None,
            diff_side: None,
            start_diff_side: None,
            path: Some("src/lib.rs".to_string()),
            line: Some(25),
            comments: vec![fabrica_core::convergence::PrReviewThreadComment {
                id: "PRRC_3".to_string(),
                database_id: Some(12),
                commit_id: None,
                author: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                body: "Fixed inline.".to_string(),
                created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 10, 0).unwrap()),
            }],
        }],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    let telemetry = RecordingTelemetry::new();
    // Zero scripted stages: any Copilot invocation fails the test.
    let stages = FakeStageRunner::new(vec![]);

    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            }],
        ),
        git.clone(),
        stages,
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "changes_requested_awaiting_reviewer".to_string(),
        }
    );
    assert_eq!(git.live_worktree_count(), 0);
    assert_eq!(*git.pushed_branches.lock().unwrap(), Vec::<String>::new());

    let guard = github.0.lock().unwrap();
    let pr81 = guard.open_prs.iter().find(|p| p.number == 81).unwrap();
    assert!(!pr81.labels.iter().any(|l| l == LABEL_NEEDS_REVIEW));
    assert!(pr81.labels.iter().any(|l| l == LABEL_NEEDS_HUMAN));
    assert!(
        guard.posted_comments.iter().any(|(num, body)| {
            *num == 81 && body.contains("@human-reviewer") && body.contains("review:511")
        }),
        "escalation comment should name the active empty-body CHANGES_REQUESTED reviewer and review ID"
    );
    assert!(
        !guard
            .posted_comments
            .iter()
            .any(|(num, body)| *num == 81 && body.contains("type=feedback")),
        "must not post a type=feedback attempt comment when Stage 5a is short-circuited"
    );
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::FEEDBACK_COMPLETED)
    );
    assert!(
        telemetry
            .events()
            .iter()
            .any(|e| e.event == events::ESCALATION_TRIGGERED)
    );
}

#[tokio::test]
async fn stage5a_noop_with_active_changes_requested_without_peer_approvals_reapplies_needs_review()
{
    assert_noop_requeues_blocker(false).await;
}

#[tokio::test]
async fn stage5a_noop_with_trusted_blocker_reapplies_needs_review_despite_quorum() {
    assert_noop_requeues_blocker(true).await;
}

#[tokio::test]
async fn stage5a_no_commit_changes_requested_with_wait_for_ci_false_promotes_draft_back_to_ready() {
    let sha_cur = "b".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    gh_state.open_prs = vec![make_pr(75, 12, "agent-alpha", &sha_cur, &[], &[])];
    gh_state.pr_reviews.insert(
        75,
        vec![PrReview {
            id: 402,
            author: "agent-beta".to_string(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(sha_cur.clone()),
            body: "Consider refactoring".to_string(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap()),
        }],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    *git.head_shas.lock().unwrap() =
        VecDeque::from([sha_cur.clone(), sha_cur.clone(), sha_cur.clone()]);
    let stages = FakeStageRunner::new(vec![Box::new(|_, req, _| {
        assert_eq!(req.stage, Stage::Feedback);
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Declined optional refactor.".to_string(),
                status: FeedbackStatus::Addressed,
                dispositions: vec![FeedbackDisposition {
                    thread_id: "review:402".to_string(),
                    action: DispositionAction::Declined,
                    rationale: "Out of scope for this bug fix.".to_string(),
                    commit_sha: None,
                }],
                commits_created: false,
                pr_title: None,
                pr_summary_bullets: None,
                blocking_reason: None,
            }),
            0.2,
        ))
    })]);

    let telemetry = RecordingTelemetry::new();
    let mut cfg = FabricaConfig::default();
    cfg.review.draft_pr_lifecycle = true;
    cfg.review.wait_for_ci = false;
    let mut runner = make_runner(
        cfg,
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![],
        ),
        git.clone(),
        stages,
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 75,
            head_sha: sha_cur,
        }
    );
    let guard = github.0.lock().unwrap();
    let pr75 = guard.open_prs.iter().find(|p| p.number == 75).unwrap();
    assert!(pr75.labels.iter().any(|l| l == LABEL_NEEDS_REVIEW));
    assert!(!pr75.labels.iter().any(|l| l == LABEL_NEEDS_HUMAN));
    assert!(
        !pr75.is_draft,
        "PR must be promoted back to Ready when wait_for_ci is false"
    );
    assert_eq!(guard.draft_transitions, [(75, true), (75, false)]);
    assert!(telemetry.events().iter().any(|e| {
        e.event == events::PR_DRAFT_STATE_CHANGED && e.fields["reason"] == "stage5_push_no_ci_wait"
    }));
}

#[tokio::test]
async fn stage5a_title_only_update_with_zero_commits_redacts_secrets_and_does_not_escalate() {
    let sha_cur = "b".repeat(40);
    let secret = "ghp_synthetic_secret_token_9876543210";

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    let mut pr = make_pr(75, 12, "agent-alpha", &sha_cur, &[], &[]);
    pr.title = "feat(adr): add ADR 0012".to_string();
    pr.body =
        "## Summary\n\nInitial summary.\n\n## Validation\n\n- PASSED\n\nCloses #12\n".to_string();
    let original_body = pr.body.clone();
    gh_state.open_prs = vec![pr];
    gh_state.pr_reviews.insert(
        75,
        vec![PrReview {
            id: 410,
            author: "agent-beta".to_string(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(sha_cur.clone()),
            body: "Please update PR title to ADR 0014".to_string(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 13, 11, 0, 0).unwrap()),
        }],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    *git.head_shas.lock().unwrap() =
        VecDeque::from([sha_cur.clone(), sha_cur.clone(), sha_cur.clone()]);
    let telemetry = RecordingTelemetry::new();
    let stages = FakeStageRunner::new(vec![Box::new(move |_, req, _| {
        assert_eq!(req.stage, Stage::Feedback);
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Updated PR title to ADR 0014.".to_string(),
                status: FeedbackStatus::Addressed,
                dispositions: vec![FeedbackDisposition {
                    thread_id: "review:410".to_string(),
                    action: DispositionAction::Implemented,
                    rationale: "Updated PR title via outer runner.".to_string(),
                    commit_sha: None,
                }],
                commits_created: false,
                pr_title: Some(format!("feat(adr): add ADR 0014\r\n  ({secret})")),
                pr_summary_bullets: None,
                blocking_reason: None,
            }),
            0.2,
        ))
    })]);

    let mut redactor = SecretRedactor::new();
    redactor.register(&SecretString::new(secret));
    let mut ctx = test_ctx();
    ctx.agent_login = "agent-alpha".to_string();
    let mut runner = IssueAgentRunner::new(
        FabricaConfig::default(),
        ctx,
        RunnerPorts {
            github: github.clone(),
            backlog: FakeBacklog::new(
                BacklogScanSnapshot {
                    active_owner_count: 1,
                    active_owner_issues: BTreeSet::from([12]),
                    eligible_items: vec![],
                    closed_items: vec![],
                    malformed_row_count: 0,
                },
                vec![],
            ),
            git: git.clone(),
            decomposition_planner: Arc::new(decomposition::FakePlanner::default()),
            stage_runner: stages,
            local_checks: FakeLocalChecks::new(vec![]),
            runtime: FakeRuntime::new(),
            telemetry: telemetry.clone(),
            metrics: Arc::new(NoopMetricsSinkPort),
            redactor: Arc::new(RwLock::new(redactor)),
        },
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 75,
            head_sha: sha_cur,
        }
    );
    assert_eq!(*git.pushed_branches.lock().unwrap(), Vec::<String>::new());

    let guard = github.0.lock().unwrap();
    assert_eq!(guard.updated_prs.len(), 1);
    let (pr_num, title_upd, body_upd) = &guard.updated_prs[0];
    assert_eq!(*pr_num, 75);
    assert!(body_upd.is_none(), "title-only update must not mutate body");
    let title_str = title_upd.as_deref().unwrap();
    assert!(title_str.contains("ADR 0014"));
    assert!(!title_str.contains(secret), "PR title must be redacted");
    assert!(title_str.contains("[REDACTED]"));
    assert!(
        !title_str.contains('\n') && !title_str.contains('\r'),
        "PR title must be normalized to a single line: {title_str:?}"
    );

    let pr75 = guard.open_prs.iter().find(|p| p.number == 75).unwrap();
    assert_eq!(pr75.body, original_body);
    assert!(pr75.labels.iter().any(|l| l == LABEL_NEEDS_REVIEW));
    assert!(!pr75.labels.iter().any(|l| l == LABEL_NEEDS_HUMAN));
    assert!(guard.posted_comments.iter().any(|(num, body)| {
        *num == 75
            && body.contains("review:410")
            && body.contains("- **PR metadata updated:** title")
            && body.contains("<!-- fabrica:attempt ")
    }));
    assert!(telemetry.events().iter().any(|e| {
        e.event == events::FEEDBACK_COMPLETED
            && e.fields["pr_title_updated"] == json!(true)
            && e.fields["pr_body_updated"] == json!(false)
            && e.fields["commits_created"] == json!(false)
    }));
}

#[tokio::test]
async fn stage5a_summary_and_title_update_on_approved_pr_preserves_validation_and_merges() {
    let sha_cur = "b".repeat(40);
    let trace_id = compute_issue_trace_id("example-org/example-repo", 12);
    let initial_body = format!(
        "## Summary\n\nOld scope mentioning checks.gates[].\n\n- Old bullet\n\n\
             ## Validation\n\n- **Runner local gate (`runner_gate`):** `./tools/check` — **PASSED** (exit `0`, 100ms, local fix attempts: 0)\n\n\
             Closes #12\n\n\
             <!-- fabrica:trace v=1 issue=12 trace_id={trace_id} claimed_at=2026-12-13T10:00:00Z -->\n"
    );

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    let mut pr = make_pr(76, 12, "agent-alpha", &sha_cur, &[], &[]);
    pr.title = "feat(adr): add ADR 0012".to_string();
    pr.body = initial_body.clone();
    gh_state.open_prs = vec![pr];
    gh_state.pr_reviews.insert(
        76,
        vec![PrReview {
            id: 420,
            author: "agent-beta".to_string(),
            author_association: AuthorAssociation::Member,
            state: "APPROVED".to_string(),
            commit_id: Some(sha_cur.clone()),
            body: "Approved with one PR description note.".to_string(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 13, 11, 0, 0).unwrap()),
        }],
    );
    gh_state.pr_review_threads.insert(
        76,
        vec![PrReviewThread {
            id: "PRRT_meta".to_string(),
            is_resolved: false,
            is_outdated: false,
            start_line: None,
            diff_side: None,
            start_diff_side: None,
            path: Some("docs/adrs/0014.md".to_string()),
            line: Some(1),
            comments: vec![fabrica_core::convergence::PrReviewThreadComment {
                id: "c1".to_string(),
                database_id: Some(1),
                commit_id: None,
                author: "agent-beta".to_string(),
                author_association: AuthorAssociation::Member,
                body: "Please update the PR title and summary bullets after trimming scope."
                    .to_string(),
                created_at: None,
            }],
        }],
    );
    gh_state.check_runs.insert(
        sha_cur.clone(),
        vec![CheckRunInfo {
            id: 1,
            name: "CI".to_string(),
            kind: CiCheckKind::CheckRun,
            workflow_name: Some("CI".to_string()),
            status: "completed".to_string(),
            conclusion: Some("success".to_string()),
            run_id: Some(100),
            run_attempt: 1,
            runner_label: None,
            started_at: None,
            completed_at: None,
            details_url: None,
            description: None,
            app_slug: None,
        }],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    *git.head_shas.lock().unwrap() = VecDeque::from([
        sha_cur.clone(),
        sha_cur.clone(),
        sha_cur.clone(),
        sha_cur.clone(),
    ]);
    let telemetry = RecordingTelemetry::new();
    let stages = FakeStageRunner::new(vec![
        Box::new(|_, req, _| {
            assert_eq!(req.stage, Stage::Feedback);
            Ok(ok_stage_result(
                StageOutput::Feedback(FeedbackOutput {
                    schema_version: 1,
                    stage: Stage::Feedback,
                    summary: "Refreshed PR title and summary bullets.".to_string(),
                    status: FeedbackStatus::Addressed,
                    dispositions: vec![FeedbackDisposition {
                        thread_id: "PRRT_meta".to_string(),
                        action: DispositionAction::Implemented,
                        rationale: "Updated PR title and summary via outer runner.".to_string(),
                        commit_sha: None,
                    }],
                    commits_created: false,
                    pr_title: Some("feat(adr): add ADR 0014".to_string()),
                    pr_summary_bullets: Some(vec![
                        "Add ADR 0014 visual review spec".to_string(),
                        "Defer checks.gates[] to a follow-up ADR".to_string(),
                    ]),
                    blocking_reason: None,
                }),
                0.2,
            ))
        }),
        Box::new(|_, req, _| {
            assert_eq!(req.stage, Stage::Followup);
            Ok(ok_stage_result(
                StageOutput::Followup(FollowupOutput {
                    schema_version: 1,
                    stage: Stage::Followup,
                    summary: "No follow-ups.".to_string(),
                    proposals: vec![],
                }),
                0.1,
            ))
        }),
    ]);

    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([12]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            }],
        ),
        git.clone(),
        stages,
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    );

    let outcome = runner.run_once().await.unwrap();
    assert!(
        matches!(
            outcome,
            CycleOutcome::PrMergedAndCompleted {
                issue_number: 12,
                pr_number: 76,
                ..
            }
        ),
        "expected approved PR with metadata-only Stage 5a update to merge without escalation, got {outcome:?}"
    );
    assert_eq!(*git.pushed_branches.lock().unwrap(), Vec::<String>::new());

    let guard = github.0.lock().unwrap();
    assert_eq!(guard.updated_prs.len(), 1);
    let (pr_num, title_upd, body_upd) = &guard.updated_prs[0];
    assert_eq!(*pr_num, 76);
    assert_eq!(title_upd.as_deref(), Some("feat(adr): add ADR 0014"));
    let new_body = body_upd.as_deref().unwrap();
    assert!(new_body.contains("- Add ADR 0014 visual review spec"));
    assert!(new_body.contains("- Defer checks.gates[] to a follow-up ADR"));
    assert!(!new_body.contains("Old scope mentioning"));
    assert!(!new_body.contains("- Old bullet"));

    // Verify runner-managed sections were preserved verbatim.
    let orig_val = &initial_body[initial_body.find("## Validation").unwrap()..];
    let new_val = &new_body[new_body.find("## Validation").unwrap()..];
    assert_eq!(new_val, orig_val);
    assert!(new_body.contains("Closes #12"));
    assert!(new_body.contains(&format!("trace_id={trace_id}")));

    assert_eq!(guard.thread_replies.len(), 1);
    assert_eq!(guard.resolved_threads, vec![(76, "PRRT_meta".to_string())]);
    let pr76 = guard.open_prs.iter().find(|p| p.number == 76).unwrap();
    assert_eq!(guard.draft_transitions, []);
    assert!(!pr76.labels.iter().any(|l| l == LABEL_NEEDS_HUMAN));
}

#[tokio::test]
async fn stage5a_attempt_marker_format_error_escalates_without_posting_markerless_comment() {
    let sha_before = "a".repeat(40);
    let sha_after = "b".repeat(40);
    let invalid_agent = "agent--invalid";
    let initial_body = "## Summary\n\n- Old bullet\n\n## Validation\n\nCloses #12\n".to_string();

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &[invalid_agent], &[]));
    let mut pr = make_pr(70, 12, invalid_agent, &sha_before, &[], &[]);
    let initial_title = pr.title.clone();
    pr.body = initial_body.clone();
    gh_state.open_prs = vec![pr];
    gh_state.pr_reviews.insert(
        70,
        vec![PrReview {
            id: 1,
            author: "agent-beta".to_string(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(sha_before.clone()),
            body: "Please fix edge case".to_string(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 50, 0).unwrap()),
        }],
    );
    gh_state.pr_review_threads.insert(
        70,
        vec![PrReviewThread {
            id: "PRRT_1".to_string(),
            is_resolved: false,
            is_outdated: false,
            start_line: None,
            diff_side: None,
            start_diff_side: None,
            path: Some("src/lib.rs".to_string()),
            line: Some(10),
            comments: vec![],
        }],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    *git.head_shas.lock().unwrap() = VecDeque::from([
        sha_before.clone(),
        sha_after.clone(),
        sha_after.clone(),
        sha_after.clone(),
    ]);
    let telemetry = RecordingTelemetry::new();
    let stages = FakeStageRunner::new(vec![Box::new(|_, req, _| {
        assert_eq!(req.stage, Stage::Feedback);
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Fixed bug.".to_string(),
                status: FeedbackStatus::Addressed,
                dispositions: vec![
                    FeedbackDisposition {
                        thread_id: "PRRT_1".to_string(),
                        action: DispositionAction::Implemented,
                        rationale: "Fixed edge case.".to_string(),
                        commit_sha: Some("bbbbbbb".to_string()),
                    },
                    FeedbackDisposition {
                        thread_id: "review:1".to_string(),
                        action: DispositionAction::Implemented,
                        rationale: "Addressed review body.".to_string(),
                        commit_sha: Some("bbbbbbb".to_string()),
                    },
                ],
                commits_created: true,
                pr_title: Some("feat: updated title".to_string()),
                pr_summary_bullets: Some(vec!["Updated summary bullet".to_string()]),
                blocking_reason: None,
            }),
            0.8,
        ))
    })]);

    let mut ctx = test_ctx();
    ctx.agent_login = invalid_agent.to_string();
    let mut runner = IssueAgentRunner::new(
        FabricaConfig::default(),
        ctx,
        RunnerPorts {
            github: github.clone(),
            backlog: FakeBacklog::new(
                BacklogScanSnapshot {
                    active_owner_count: 1,
                    active_owner_issues: BTreeSet::from([12]),
                    eligible_items: vec![],
                    closed_items: vec![],
                    malformed_row_count: 0,
                },
                vec![],
            ),
            git: git.clone(),
            decomposition_planner: Arc::new(decomposition::FakePlanner::default()),
            stage_runner: stages,
            local_checks: FakeLocalChecks::new(vec![gate_result(true, 0, "")]),
            runtime: FakeRuntime::new(),
            telemetry: telemetry.clone(),
            metrics: telemetry.clone(),
            redactor: Arc::new(RwLock::new(SecretRedactor::new())),
        },
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "attempt_marker_format_failed".to_string(),
        }
    );
    assert_eq!(git.live_worktree_count(), 0);
    assert!(
        git.pushed_branches.lock().unwrap().is_empty(),
        "must not push branch when AttemptMarker formatting fails"
    );

    let g = github.0.lock().unwrap();
    assert!(
        g.updated_prs.is_empty(),
        "must not update PR metadata when AttemptMarker formatting fails"
    );
    assert!(
        g.thread_replies.is_empty(),
        "must not reply to inline review threads when AttemptMarker formatting fails"
    );
    assert!(
        g.resolved_threads.is_empty(),
        "must not resolve inline review threads when AttemptMarker formatting fails"
    );
    assert!(
        !g.pr_review_threads
            .get(&70)
            .unwrap()
            .iter()
            .any(|t| t.is_resolved),
        "inline review threads must remain unresolved when AttemptMarker formatting fails"
    );
    assert!(
        !g.posted_comments
            .iter()
            .any(|(n, c)| *n == 70 && c.contains("## Review Feedback Addressed")),
        "must never post a markerless feedback summary comment"
    );
    assert!(g.posted_comments.iter().any(|(n, c)| {
        *n == 70
            && c.contains("## Human Escalation Required")
            && c.contains("attempt_marker_format_failed")
    }));
    let pr70 = g.open_prs.iter().find(|p| p.number == 70).unwrap();
    assert_eq!(pr70.title, initial_title);
    assert_eq!(pr70.body, initial_body);
    assert!(!pr70.labels.iter().any(|l| l == LABEL_NEEDS_REVIEW));
    assert!(pr70.labels.iter().any(|l| l == LABEL_NEEDS_HUMAN));
    assert!(
        g.issues
            .get(&12)
            .unwrap()
            .labels
            .iter()
            .any(|l| l == LABEL_NEEDS_HUMAN)
    );

    let evs = telemetry.events();
    assert!(evs.iter().any(|e| {
        e.event == "attempt_marker.format_failed"
            && e.level == LogLevel::Error
            && e.fields["attempt_type"] == json!("feedback")
    }));
    assert!(evs.iter().any(|e| {
        e.event == events::ESCALATION_TRIGGERED
            && e.fields["reason_code"] == json!("attempt_marker_format_failed")
    }));
    assert!(!evs.iter().any(|e| e.event == events::FEEDBACK_COMPLETED));
}

#[tokio::test]
async fn stage5a_no_commits_attempt_marker_format_error_escalates_without_github_mutations() {
    let sha_cur = "a".repeat(40);
    let invalid_agent = "agent--invalid";
    let initial_body = "## Summary\n\n- Old bullet\n\n## Validation\n\nCloses #12\n".to_string();

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(12, base_issue(12, &[invalid_agent], &[]));
    let mut pr = make_pr(71, 12, invalid_agent, &sha_cur, &[], &[]);
    let initial_title = pr.title.clone();
    pr.body = initial_body.clone();
    gh_state.open_prs = vec![pr];
    gh_state.pr_review_threads.insert(
        71,
        vec![PrReviewThread {
            id: "PRRT_meta".to_string(),
            is_resolved: false,
            is_outdated: false,
            start_line: None,
            diff_side: None,
            start_diff_side: None,
            path: Some("src/lib.rs".to_string()),
            line: Some(10),
            comments: vec![],
        }],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    *git.head_shas.lock().unwrap() =
        VecDeque::from([sha_cur.clone(), sha_cur.clone(), sha_cur.clone()]);
    let telemetry = RecordingTelemetry::new();
    let stages = FakeStageRunner::new(vec![Box::new(|_, req, _| {
        assert_eq!(req.stage, Stage::Feedback);
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Updated PR metadata only.".to_string(),
                status: FeedbackStatus::Addressed,
                dispositions: vec![FeedbackDisposition {
                    thread_id: "PRRT_meta".to_string(),
                    action: DispositionAction::Implemented,
                    rationale: "Updated PR title and summary.".to_string(),
                    commit_sha: None,
                }],
                commits_created: false,
                pr_title: Some("feat: updated title".to_string()),
                pr_summary_bullets: Some(vec!["Updated summary bullet".to_string()]),
                blocking_reason: None,
            }),
            0.2,
        ))
    })]);

    let mut ctx = test_ctx();
    ctx.agent_login = invalid_agent.to_string();
    let mut runner = IssueAgentRunner::new(
        FabricaConfig::default(),
        ctx,
        RunnerPorts {
            github: github.clone(),
            backlog: FakeBacklog::new(
                BacklogScanSnapshot {
                    active_owner_count: 1,
                    active_owner_issues: BTreeSet::from([12]),
                    eligible_items: vec![],
                    closed_items: vec![],
                    malformed_row_count: 0,
                },
                vec![],
            ),
            git: git.clone(),
            decomposition_planner: Arc::new(decomposition::FakePlanner::default()),
            stage_runner: stages,
            local_checks: FakeLocalChecks::new(vec![]),
            runtime: FakeRuntime::new(),
            telemetry: telemetry.clone(),
            metrics: telemetry.clone(),
            redactor: Arc::new(RwLock::new(SecretRedactor::new())),
        },
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "attempt_marker_format_failed".to_string(),
        }
    );
    assert_eq!(git.live_worktree_count(), 0);
    assert!(git.pushed_branches.lock().unwrap().is_empty());

    let g = github.0.lock().unwrap();
    assert!(
        g.updated_prs.is_empty(),
        "must not update PR metadata when AttemptMarker formatting fails"
    );
    assert!(
        g.thread_replies.is_empty(),
        "must not reply to inline review threads when AttemptMarker formatting fails"
    );
    assert!(
        g.resolved_threads.is_empty(),
        "must not resolve inline review threads when AttemptMarker formatting fails"
    );
    let pr71 = g.open_prs.iter().find(|p| p.number == 71).unwrap();
    assert_eq!(pr71.title, initial_title);
    assert_eq!(pr71.body, initial_body);
    assert!(pr71.labels.iter().any(|l| l == LABEL_NEEDS_HUMAN));
}

#[tokio::test]
async fn stage5a_feedback_propagates_non_main_default_branch_to_prompt_context() {
    let sha_before = "a".repeat(40);
    let sha_after = "b".repeat(40);

    let mut gh_state = FakeGitHubState::default();
    gh_state
        .issues
        .insert(57, base_issue(57, &["agent-alpha"], &[]));
    let mut pr = make_pr(157, 57, "agent-alpha", &sha_before, &[], &[]);
    pr.base_ref = "trunk".to_string();
    gh_state.open_prs = vec![pr];
    gh_state.pr_reviews.insert(
        157,
        vec![PrReview {
            id: 1,
            author: "agent-beta".to_string(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(sha_before.clone()),
            body: "Please address finding".to_string(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 50, 0).unwrap()),
        }],
    );
    gh_state.pr_review_threads.insert(
        157,
        vec![PrReviewThread {
            id: "PRRT_TRUNK_1".to_string(),
            is_resolved: false,
            is_outdated: false,
            start_line: None,
            diff_side: None,
            start_diff_side: None,
            path: Some("src/lib.rs".to_string()),
            line: Some(10),
            comments: vec![],
        }],
    );

    let github = FakeGitHub::new(gh_state);
    let git = FakeGitWorkspace::new();
    *git.prompt_overrides.lock().unwrap() = PromptOverrides {
        common_append: Some("Common override base: origin/{{base_branch}}".to_string()),
        stage_append: Some("Feedback override base: origin/{{base_branch}}".to_string()),
        ..PromptOverrides::default()
    };
    *git.head_shas.lock().unwrap() = VecDeque::from([
        sha_before.clone(),
        sha_after.clone(),
        sha_after.clone(),
        sha_after.clone(),
    ]);

    let captured_prompt = Arc::new(Mutex::new(String::new()));
    let captured_prompt_cb = captured_prompt.clone();
    let stages = FakeStageRunner::new(vec![Box::new(move |_, req, _| {
        assert_eq!(req.stage, Stage::Feedback);
        *captured_prompt_cb.lock().unwrap() = req.rendered_prompt.clone();
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Addressed feedback.".to_string(),
                status: FeedbackStatus::Addressed,
                dispositions: vec![
                    FeedbackDisposition {
                        thread_id: "PRRT_TRUNK_1".to_string(),
                        action: DispositionAction::Implemented,
                        rationale: "Fixed issue.".to_string(),
                        commit_sha: Some("bbbbbbb".to_string()),
                    },
                    FeedbackDisposition {
                        thread_id: "review:1".to_string(),
                        action: DispositionAction::Implemented,
                        rationale: "Addressed review body.".to_string(),
                        commit_sha: Some("bbbbbbb".to_string()),
                    },
                ],
                commits_created: true,
                pr_title: None,
                pr_summary_bullets: None,
                blocking_reason: None,
            }),
            0.5,
        ))
    })]);

    let mut runner = make_runner_with_default_branch(
        FabricaConfig::default(),
        "trunk",
        github,
        FakeBacklog::new(
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([57]),
                eligible_items: vec![],
                closed_items: vec![],
                malformed_row_count: 0,
            },
            vec![],
        ),
        git,
        stages,
        FakeLocalChecks::new(vec![gate_result(true, 0, "")]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::PrAwaitingReview {
            issue_number: 57,
            pr_number: 157,
            head_sha: sha_after,
        }
    );

    let prompt = captured_prompt.lock().unwrap();
    assert!(
        prompt.contains("Common override base: origin/trunk"),
        "Stage::Feedback common_append must interpolate resolved default_branch"
    );
    assert!(
        prompt.contains("Feedback override base: origin/trunk"),
        "Stage::Feedback stage_append must interpolate resolved default_branch"
    );
    assert!(
        !prompt.contains("origin/main"),
        "Stage::Feedback prompt must not fall back to origin/main"
    );
}
