use super::*;
use chrono::TimeDelta;

fn before_claim(seconds: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap() - TimeDelta::seconds(seconds)
}

fn assert_reclaim(telemetry: &RecordingTelemetry, expected: Option<(&str, u64)>) {
    let events = telemetry.events();
    let mut claims = events.iter().filter(|e| e.event == events::WORK_CLAIMED);
    let claim = claims.next().unwrap();
    assert!(claims.next().is_none());
    assert_eq!(claim.fields["tier"], 1);
    assert_eq!(claim.fields["target_type"], "pr");
    assert_eq!(claim.ts, before_claim(0));
    assert_eq!(
        claim.fields.get("wait_trigger"),
        expected.map(|(trigger, _)| json!(trigger)).as_ref()
    );
    assert_eq!(
        claim.fields.get("queue_wait_ms"),
        expected.map(|(_, ms)| json!(ms)).as_ref()
    );
    assert!(
        !telemetry
            .metrics
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.name == METRIC_REVIEW_QUEUE_WAIT_MS)
    );
}

#[test]
fn latest_nonfuture_trigger_wins_with_review_first_on_ties() {
    let claim = PrReclaim {
        claimed_at: before_claim(0),
        review_submitted: Some(before_claim(30)),
        ci_completed: Some(before_claim(30)),
    };
    assert_eq!(
        claim.wait(Some(before_claim(30))),
        Some(("review_submitted", 30_000))
    );
    assert_eq!(
        claim.wait(Some(before_claim(0))),
        Some(("human_unblocked", 0))
    );
    assert_eq!(
        claim.wait(Some(before_claim(-1))),
        Some(("review_submitted", 30_000))
    );
}

#[tokio::test]
async fn interrupted_reviews_reuse_routing_reviews_for_both_identities() {
    let head = "a".repeat(40);
    for login in ["agent-alpha", "agent-alpha[bot]"] {
        let mut state = stage4_final_check_state();
        state.final_publish_error = None;
        if is_bot_login(login) {
            state.pr_conversation_comments.insert(
                60,
                vec![PrConversationComment {
                    id: "claim".into(),
                    author_login: login.into(),
                    author_user_type: None,
                    author_association: AuthorAssociation::Member,
                    created_at: before_claim(120),
                    body: ReviewClaimMarker {
                        agent: login.into(),
                        sha: head.clone(),
                        state: ReviewClaimState::Claimed,
                    }
                    .format_comment_line()
                    .unwrap(),
                }],
            );
        } else {
            state.open_prs[0].assignees.push(login.into());
        }
        let review = |id, sha, submitted_at| PrReview {
            id,
            author: login.into(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".into(),
            commit_id: sha,
            body: "Please revise.".into(),
            submitted_at,
        };
        state.pr_reviews.insert(
            60,
            vec![
                review(1, Some(head.clone()), Some(before_claim(90))),
                review(2, Some("b".repeat(40)), Some(before_claim(5))),
                review(3, Some(head.clone()), None),
                review(4, None, Some(before_claim(1))),
                review(5, Some(head.clone()), Some(before_claim(-1))),
            ],
        );
        let github = FakeGitHub::new(state);
        let telemetry = RecordingTelemetry::new();
        let mut runner = stage4_check_runner(&github, &telemetry, ReviewVerdict::Approve, 1);
        runner.ctx.agent_login = login.into();
        github.0.lock().unwrap().comment_author = Some(login.into());
        assert!(matches!(
            runner.run_once().await.unwrap(),
            CycleOutcome::PeerReviewSubmitted { .. }
        ));
        assert_reclaim(&telemetry, Some(("review_submitted", 90_000)));
        // Routing, Stage 4 context and post-approval reconciliation.
        assert_eq!(github.0.lock().unwrap().pr_reviews_calls, 3);
    }
}

fn authored_state() -> FakeGitHubState {
    FakeGitHubState {
        issues: HashMap::from([(12, base_issue(12, &["agent-alpha"], &[]))]),
        open_prs: vec![make_pr(95, 12, "agent-alpha", &"a".repeat(40), &[], &[])],
        ..Default::default()
    }
}

fn author_runner(
    github: &Arc<FakeGitHub>,
    telemetry: &Arc<RecordingTelemetry>,
) -> IssueAgentRunner {
    make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        FakeGitWorkspace::new(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    )
}

async fn reclaim_authored(state: FakeGitHubState, expected: Option<(&str, u64)>) {
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut runner = author_runner(&github, &telemetry);
    assert!(matches!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PrAwaitingReview { .. }
    ));
    assert_reclaim(&telemetry, expected);
    let calls = github.0.lock().unwrap();
    // Initial Stage 5 setup and one live convergence iteration.
    assert_eq!(calls.pr_conversation_calls, 2);
    assert_eq!(calls.needs_human_unlabel_calls, 2);
    assert_eq!(calls.pr_reviews_calls, 1);
    assert_eq!(calls.check_runs_calls.len(), 2);
}

#[tokio::test]
async fn review_ci_tracks_external_contexts_only_on_the_current_head() {
    let mut state = authored_state();
    let pr = &mut state.open_prs[0];
    pr.is_draft = true;
    pr.labels.push(LABEL_NEEDS_REVIEW.into());
    let head = pr.head_sha.clone();
    let build = make_check(1, "Build", "completed", Some("success"), None);
    let lint = make_check(2, "Lint", "queued", None, None);
    let local = make_check(3, "fabrica/local-check", "completed", Some("success"), None);
    state.check_runs_sequence.insert(
        head.clone(),
        VecDeque::from([
            vec![],
            vec![local],
            vec![build.clone(), lint],
            vec![build.clone()],
        ]),
    );
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut runner = author_runner(&github, &telemetry);
    for _ in 0..4 {
        assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
        assert_eq!(github.0.lock().unwrap().draft_transitions, []);
    }
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::CI_RUN_COMPLETED)
    );
    let replacement = "b".repeat(40);
    {
        let mut state = github.0.lock().unwrap();
        state.open_prs[0].head_sha = replacement.clone();
        state.check_runs.insert(replacement, vec![build]);
    }
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(github.0.lock().unwrap().draft_transitions, [(95, false)]);
}

#[tokio::test]
async fn review_ci_syncs_a_conflicting_revision_between_two_green_heads() {
    let mut state = authored_state();
    let pr = &mut state.open_prs[0];
    pr.labels.push(LABEL_NEEDS_REVIEW.into());
    pr.is_draft = true;
    let first = pr.head_sha.clone();
    let conflict = "b".repeat(40);
    let synced = "c".repeat(40);
    state.check_runs.insert(first, green_ci());
    state.check_runs.insert(synced.clone(), green_ci());
    let github = FakeGitHub::new(state);
    let git = FakeGitWorkspace::new();
    *git.origin_main_ancestors.lock().unwrap() = VecDeque::from([false, true]);
    git.merge_results
        .lock()
        .unwrap()
        .push_back(MergeOriginMainResult::MergedCleanly {
            new_head_sha: synced.clone(),
        });
    *git.head_shas.lock().unwrap() = VecDeque::from([
        conflict.clone(),
        synced.clone(),
        synced.clone(),
        synced.clone(),
    ]);
    let telemetry = RecordingTelemetry::new();
    let mut runner = author_runner(&github, &telemetry);
    *git.remote.lock().unwrap() = Some(github.clone());
    runner.ports.git = git.clone();
    runner.ports.local_checks = FakeLocalChecks::new(vec![gate_result(true, 0, "")]);
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    {
        let mut state = github.0.lock().unwrap();
        assert_eq!(state.draft_transitions, [(95, false)]);
        state.open_prs[0].head_sha = conflict.clone();
        state.open_prs[0].is_draft = true;
        state
            .pr_mergeable
            .insert(95, (Some(false), Some("dirty".into()), None));
    }
    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 95,
            head_sha: synced.clone(),
        }
    );
    assert_eq!(git.merge_origin_main_calls.load(Ordering::SeqCst), 1);
    {
        let state = github.0.lock().unwrap();
        assert_eq!(state.draft_transitions, [(95, false)]);
        assert!(
            state
                .posted_comments
                .iter()
                .any(|(_, body)| body.contains("type=sync"))
        );
        assert!(
            !state
                .posted_comments
                .iter()
                .any(|(_, body)| body.contains("type=ci_fix"))
        );
        assert_eq!(state.open_prs[0].head_sha, synced);
    }
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(
        github.0.lock().unwrap().draft_transitions,
        [(95, false), (95, false)]
    );
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::CI_RUN_COMPLETED && e.head_sha.as_ref() == Some(&conflict))
    );
}

#[tokio::test]
async fn review_ci_unavailable_on_a_behind_pr_waits_across_polls_until_timeout() {
    let mut state = authored_state();
    state.human_owner = Some("owner".into());
    let pr = &mut state.open_prs[0];
    pr.labels.push(LABEL_NEEDS_REVIEW.into());
    state.check_runs.insert(pr.head_sha.clone(), green_ci());
    state
        .pr_mergeable
        .insert(95, (Some(true), Some("behind".into()), None));
    let github = FakeGitHub::new(state);
    let mut runner = author_runner(&github, &RecordingTelemetry::new());
    let clock = FakeRuntime::new();
    runner.ports.runtime = clock.clone();
    runner.config.reconciliation.ci = Some(fabrica_core::config::ReviewCiPolicy::None);
    runner.config.polling.ci_timeout_seconds = 60;

    for _ in 0..2 {
        assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
        *clock.now.lock().unwrap() += TimeDelta::seconds(30);
    }
    assert_eq!(github.0.lock().unwrap().pr_reviews_calls, 0);
    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "ci_timeout".into()
        }
    );
}

#[tokio::test]
async fn review_ci_clarification_hold_interrupts_the_wait_on_the_same_head() {
    let mut state = authored_state();
    let pr = &mut state.open_prs[0];
    pr.labels.push(LABEL_NEEDS_REVIEW.into());
    state.check_runs.insert(
        pr.head_sha.clone(),
        vec![make_check(1, "Build", "in_progress", None, None)],
    );
    let github = FakeGitHub::new(state);
    let mut runner = author_runner(&github, &RecordingTelemetry::new());
    let clock = FakeRuntime::new();
    runner.ports.runtime = clock.clone();
    runner.config.polling.ci_timeout_seconds = 60;

    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    github.0.lock().unwrap().open_prs[0]
        .labels
        .push(LABEL_NEEDS_CLARIFICATION.into());
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(github.0.lock().unwrap().check_runs_calls.len(), 1);
    *clock.now.lock().unwrap() += TimeDelta::seconds(90);
    github.0.lock().unwrap().open_prs[0]
        .labels
        .retain(|label| label != LABEL_NEEDS_CLARIFICATION);
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
}

#[tokio::test]
async fn review_ci_missing_on_clean_draft_expires_without_spending_a_fix() {
    let mut state = authored_state();
    state.human_owner = Some("owner".into());
    state.open_prs[0].is_draft = true;
    state.open_prs[0].labels.push(LABEL_NEEDS_REVIEW.into());
    state
        .pr_mergeable
        .insert(95, (Some(true), Some("clean".into()), None));
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut runner = author_runner(&github, &telemetry);
    let clock = FakeRuntime::new();
    runner.ports.runtime = clock.clone();
    runner.config.polling.ci_timeout_seconds = 60;
    for _ in 0..2 {
        assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
        *clock.now.lock().unwrap() += TimeDelta::seconds(30);
    }
    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "ci_timeout".into()
        }
    );
    {
        let mut state = github.0.lock().unwrap();
        assert_eq!(state.draft_transitions, []);
        assert!(
            state
                .posted_comments
                .iter()
                .any(|(_, body)| body.contains("reconciliation.ci"))
        );
        assert!(
            !state
                .posted_comments
                .iter()
                .any(|(_, body)| body.contains("fabrica:attempt"))
        );
        // The operator can rerun CI and requeue the same head before the next poll.
        let head = state.open_prs[0].head_sha.clone();
        state
            .check_runs
            .insert(head, vec![make_check(1, "Build", "queued", None, None)]);
        state.open_prs[0].labels = vec![LABEL_NEEDS_REVIEW.into()];
        state.issues.get_mut(&12).unwrap().labels.clear();
    }
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(
        telemetry
            .events()
            .iter()
            .filter(|e| e.event == events::CI_REVIEW_WAIT)
            .count(),
        2
    );
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::CI_RUN_COMPLETED && e.fields["outcome"] == "passed")
    );
}

#[tokio::test]
async fn tier1c_reuses_draft_checks_and_rechecks_a_new_human_hold_before_promotion() {
    let mut state = authored_state();
    state
        .open_prs
        .push(make_pr(96, 13, "agent-alpha", &"b".repeat(40), &[], &[]));
    for pr in &mut state.open_prs {
        pr.is_draft = true;
        pr.labels.push(LABEL_NEEDS_REVIEW.into());
        state.check_runs.insert(pr.head_sha.clone(), green_ci());
    }
    state.labels_during_ci = Some((
        96,
        vec![LABEL_NEEDS_REVIEW.into(), LABEL_NEEDS_HUMAN.into()],
    ));
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut runner = author_runner(&github, &telemetry);
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    let state = github.0.lock().unwrap();
    assert_eq!(state.check_runs_calls, ["a".repeat(40), "b".repeat(40)]);
    assert_eq!(state.draft_transitions, [(95, false)]);
    assert_eq!(state.pr_reviews_calls, 0);
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::WORK_CLAIMED)
    );
}

#[tokio::test]
async fn tier1c_does_not_promote_a_draft_retargeted_during_ci() {
    let mut state = authored_state();
    state.open_prs[0].is_draft = true;
    state.open_prs[0].labels.push(LABEL_NEEDS_REVIEW.into());
    state.check_runs.insert("a".repeat(40), green_ci());
    state.on_first_check = Some(|state| state.open_prs[0].base_ref = "release".into());
    let github = FakeGitHub::new(state);
    let mut runner = author_runner(&github, &RecordingTelemetry::new());

    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    let state = github.0.lock().unwrap();
    assert_eq!(state.check_runs_calls, ["a".repeat(40)]);
    assert_eq!(state.draft_transitions, []);
}

#[tokio::test]
async fn tier1c_resumes_an_authored_pr_only_after_the_issue_hold_is_lifted() {
    let mut state = authored_state();
    state
        .issues
        .insert(12, base_issue(12, &[], &[LABEL_NEEDS_HUMAN]));
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut runner = author_runner(&github, &telemetry);
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(github.0.lock().unwrap().pr_reviews_calls, 0);

    github
        .0
        .lock()
        .unwrap()
        .issues
        .get_mut(&12)
        .unwrap()
        .labels
        .clear();
    assert!(matches!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 95,
            ..
        }
    ));
    assert_reclaim(&telemetry, None);
}

#[tokio::test]
async fn only_early_polls_defer_failed_review_claim_reads_before_sync() {
    let mut state = authored_state();
    state.open_prs[0].labels.push(LABEL_NEEDS_REVIEW.into());
    state.check_runs.insert("a".repeat(40), green_ci());
    state
        .pr_mergeable
        .insert(95, (Some(false), Some("dirty".into()), None));
    state.pr_conversation_error_on_call = Some((1, "comments unavailable".into()));
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut runner = author_runner(&github, &telemetry);
    assert_eq!(
        runner.run_cycle(Poll::Early).await.unwrap(),
        CycleOutcome::Idle
    );
    assert!(
        telemetry
            .events()
            .iter()
            .any(|e| e.event == "wakeup.discovery_failed")
    );

    github.0.lock().unwrap().pr_conversation_error_on_call =
        Some((2, "comments unavailable".into()));
    assert!(matches!(runner.run_cycle(Poll::Scheduled).await,
        Err(AgentError::Port(AgentPortError::GitHub(message))) if message == "comments unavailable"));
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::WORK_CLAIMED)
    );
}

#[tokio::test]
async fn failed_initial_lookup_keeps_the_claim_and_propagates_the_error() {
    let mut state = authored_state();
    state.pr_conversation_error_on_call = Some((1, "comments unavailable".into()));
    state.check_runs.insert(
        "a".repeat(40),
        vec![make_check(1, "Build", "completed", Some("success"), None)],
    );
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut runner = author_runner(&github, &telemetry);
    assert!(matches!(runner.run_once().await,
        Err(AgentError::Port(AgentPortError::GitHub(message))) if message == "comments unavailable"));
    assert_reclaim(&telemetry, Some(("ci_completed", 60_000)));
    let calls = github.0.lock().unwrap();
    assert_eq!(calls.pr_conversation_calls, 1);
    assert_eq!(calls.needs_human_unlabel_calls, 0);
}

#[tokio::test]
async fn authored_ci_uses_only_dated_latest_external_attempts_on_the_live_head() {
    let check = |id, name, seconds: Option<i64>| CheckRunInfo {
        completed_at: seconds.map(before_claim),
        ..make_check(id, name, "completed", Some("success"), None)
    };
    let mut state = authored_state();
    state.check_runs_sequence.insert(
        "a".repeat(40),
        VecDeque::from([vec![
            check(1, "Build", Some(10)),
            CheckRunInfo {
                run_attempt: 2,
                status: "in_progress".into(),
                ..check(2, "build", Some(5))
            },
            check(3, "Test", None),
            check(4, "Deploy", Some(-1)),
            check(5, "fabrica/local-check", Some(2)),
            check(6, "Lint", Some(45)),
        ]]),
    );
    reclaim_authored(state, Some(("ci_completed", 45_000))).await;

    let mut state = authored_state();
    state
        .check_runs
        .insert("a".repeat(40), vec![check(7, "Build", Some(10))]);
    state
        .pr_head_sha_on_get
        .insert(95, VecDeque::from(["b".repeat(40)]));
    state.needs_human_unlabels.insert(
        95,
        vec![NeedsHumanUnlabelEvent {
            label: LABEL_NEEDS_HUMAN.into(),
            actor_login: "maintainer".into(),
            actor_has_write_permission: true,
            created_at: before_claim(180),
        }],
    );
    state
        .pr_conversation_comments
        .insert(95, vec![attempt(&"b".repeat(40), 300)]);
    reclaim_authored(state, None).await;
}

fn attempt(sha: &str, seconds: i64) -> PrConversationComment {
    PrConversationComment {
        id: format!("{sha}-{seconds}"),
        author_login: "agent-alpha".into(),
        author_user_type: None,
        author_association: AuthorAssociation::Member,
        created_at: before_claim(seconds),
        body: format!("<!-- fabrica:attempt v=1 type=ci_fix count=1 head={sha} -->"),
    }
}

#[tokio::test]
async fn human_reset_requires_verified_unambiguous_evidence_at_or_before_removal() {
    let head = "a".repeat(40);
    let other = "b".repeat(40);
    let mut forged = attempt(&head, 300);
    forged.author_login = "other[bot]".into();
    for (comments, authorized, ci_age, expected) in [
        (
            vec![attempt(&head, 300)],
            true,
            None,
            Some(("human_unblocked", 180_000)),
        ),
        (
            vec![attempt(&head, 180)],
            true,
            Some(180),
            Some(("ci_completed", 180_000)),
        ),
        (vec![attempt(&head, 300)], false, None, None),
        (vec![], true, None, None),
        (vec![forged], true, None, None),
        (vec![attempt(&other, 300)], true, None, None),
        (vec![attempt(&head, 100)], true, None, None),
        (
            vec![attempt(&head, 300), attempt(&other, 300)],
            true,
            None,
            None,
        ),
        (
            vec![attempt(&head, 300), attempt(&other, 200)],
            true,
            Some(240),
            Some(("ci_completed", 240_000)),
        ),
    ] {
        let mut state = authored_state();
        state.pr_conversation_comments.insert(95, comments);
        state.needs_human_unlabels.insert(
            95,
            vec![NeedsHumanUnlabelEvent {
                label: LABEL_NEEDS_HUMAN.into(),
                actor_login: "maintainer".into(),
                actor_has_write_permission: authorized,
                created_at: before_claim(180),
            }],
        );
        if let Some(age) = ci_age {
            state.check_runs.insert(
                head.clone(),
                vec![CheckRunInfo {
                    completed_at: Some(before_claim(age)),
                    ..make_check(1, "Build", "completed", Some("success"), None)
                }],
            );
        }
        reclaim_authored(state, expected).await;
    }
}
