use super::*;

struct ReviewClock(tokio::time::Instant);

impl AgentRuntimePort for ReviewClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 5).unwrap()
            + chrono::Duration::from_std(self.0.elapsed()).unwrap()
    }

    fn is_shutdown(&self) -> bool {
        false
    }

    fn sleep_or_shutdown(&self, duration: Duration) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            tokio::time::sleep(duration).await;
            false
        })
    }

    fn claim_jitter_duration(&self) -> Duration {
        Duration::ZERO
    }
}

struct LongReview {
    calls: AtomicUsize,
    repair: bool,
}

impl StageRunnerPort for LongReview {
    fn execute_stage<'a>(
        &'a self,
        config: &'a FabricaConfig,
        request: &'a StageRunRequest,
        _: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<StageRunResult, StageRunError>> {
        Box::pin(async move {
            assert_eq!(request.stage, Stage::Review);
            let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
            let timeout = Duration::from_secs(config.timeouts.for_stage(Stage::Review));
            let mut result = approval();
            if self.repair {
                // Output repair is inside the same stage-runner future.
                tokio::time::sleep(timeout.checked_sub(Duration::from_secs(1)).unwrap()).await;
                result.repaired = true;
            } else if first {
                tokio::time::sleep(timeout).await;
                result.outcome = StageOutcome::Timeout;
                result.parsed_output = None;
                return Ok(result);
            }
            tokio::time::sleep(timeout / 2).await;
            Ok(result)
        })
    }
}

fn approval() -> StageRunResult {
    ok_stage_result(
        StageOutput::Review(ReviewOutput {
            verification: None,
            schema_version: 1,
            stage: Stage::Review,
            summary: "LGTM".into(),
            verdict: ReviewVerdict::Approve,
            review_body: "LGTM".into(),
            findings: vec![],
        }),
        0.2,
    )
}

fn reviewer(github: &Arc<FakeGitHub>, login: &str) -> IssueAgentRunner {
    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        FakeGitWorkspace::new(),
        FakeStageRunner::new(vec![Box::new(|_, _, _| Ok(approval()))]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );
    runner.ctx.agent_login = login.into();
    runner.config.agents.trusted_logins = vec!["alpha[bot]".into(), "alpha".into()];
    runner.config.review.wait_for_ci = false;
    runner
}

#[tokio::test]
async fn tier2_bot_verification_errors_release_original_head_once() {
    for fail_pr_read in [true, false] {
        let mut state = stage4_final_check_state();
        state.comment_author = Some("alpha[bot]".into());
        let expected = if fail_pr_read {
            state.get_pr_errors = VecDeque::from([None, Some("PR unavailable".into())]);
            "PR unavailable"
        } else {
            // Tier 1 resume and the Tier 2 eligibility check read comments before acquisition.
            state.pr_conversation_error_on_call = Some((3, "comments unavailable".into()));
            "comments unavailable"
        };
        let pr = state.open_prs[0].clone();
        let github = FakeGitHub::new(state);
        let mut runner = reviewer(&github, "alpha[bot]");
        assert!(matches!(
            runner.run_once().await,
            Err(AgentError::Port(AgentPortError::GitHub(detail))) if detail == expected
        ));
        let state = github.0.lock().unwrap();
        assert_eq!(
            state.pr_conversation_calls,
            if fail_pr_read { 2 } else { 3 }
        );
        assert_eq!(
            state.posted_comments,
            [ReviewClaimState::Claimed, ReviewClaimState::Released].map(|state| {
                let marker = ReviewClaimMarker {
                    agent: "alpha[bot]".into(),
                    sha: pr.head_sha.clone(),
                    state,
                };
                (pr.number, marker.format_comment_line().unwrap())
            })
        );
        assert!(state.timelines.is_empty());
    }
}

fn assert_native_claim_released_once(state: &FakeGitHubState) {
    let pr = &state.open_prs[0];
    assert_eq!(pr.assignees.len(), 0);
    assert_eq!(
        state.timelines[&pr.number]
            .iter()
            .map(|event| (event.event_type, event.assignee.as_str()))
            .collect::<Vec<_>>(),
        [
            (AssignmentEventType::Assigned, "alpha"),
            (AssignmentEventType::Unassigned, "alpha"),
        ]
    );
}

#[tokio::test]
async fn tier2_native_skips_changed_head_before_timeline_and_continues_scanning() {
    let mut state = stage4_final_check_state();
    let candidate = &state.open_prs[0];
    let number = candidate.number;
    let original = candidate.head_sha.clone();
    let replacement = "b".repeat(40);
    let next = "c".repeat(40);
    state.pr_head_sha_on_get.insert(
        number,
        VecDeque::from([original.clone(), replacement.clone()]),
    );
    state.open_prs.push(make_pr(
        61,
        13,
        "agent-gamma",
        &next,
        &[LABEL_NEEDS_REVIEW],
        &[],
    ));
    state.check_runs.insert(original.clone(), green_ci());
    for head in [&replacement, &next] {
        state.check_runs.insert(
            head.clone(),
            vec![make_check(2, "CI", "in_progress", None, None)],
        );
    }
    // A stale claim must not depend on the assignment timeline being available.
    state.assignment_timeline_error = Some("timeline unavailable".into());
    let github = FakeGitHub::new(state);
    let mut runner = reviewer(&github, "alpha");
    runner.config.review.wait_for_ci = true;
    let telemetry = RecordingTelemetry::new();
    runner.ports.telemetry = telemetry.clone();
    let stages = FakeStageRunner::new(vec![]);
    runner.ports.stage_runner = stages.clone();

    let outcome = runner.run_once().await;
    assert!(matches!(outcome, Ok(CycleOutcome::Idle)), "{outcome:?}");
    let state = github.0.lock().unwrap();
    assert_eq!(state.check_runs_calls, [original, next]);
    assert_eq!(state.open_prs[0].head_sha, replacement);
    assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_REVIEW]);
    assert_native_claim_released_once(&state);
    assert_eq!(stages.invoked_stages.lock().unwrap().len(), 0);
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::WORK_CLAIMED)
    );
}

#[tokio::test]
async fn tier2_native_verification_errors_remove_only_own_assignment_once() {
    for fail_pr_read in [true, false] {
        let mut state = stage4_final_check_state();
        let expected = if fail_pr_read {
            state.get_pr_errors = VecDeque::from([None, Some("PR unavailable".into())]);
            "PR unavailable"
        } else {
            state.assignment_timeline_error = Some("timeline unavailable".into());
            "timeline unavailable"
        };
        let github = FakeGitHub::new(state);
        let mut runner = reviewer(&github, "alpha");
        assert!(matches!(
            runner.run_once().await,
            Err(AgentError::Port(AgentPortError::GitHub(detail))) if detail == expected
        ));
        let state = github.0.lock().unwrap();
        assert_native_claim_released_once(&state);
        assert_eq!(state.pr_conversation_calls, 1);
        assert_eq!(state.posted_comments.len(), 0);
    }
}

fn record_release_warnings(runner: &mut IssueAgentRunner) -> Arc<RecordingTelemetry> {
    let telemetry = RecordingTelemetry::new();
    runner.ports.telemetry = telemetry.clone();
    runner
        .ports
        .redactor
        .write()
        .unwrap()
        .register_str("synthetic-private-value");
    telemetry
}

fn assert_release_warnings(telemetry: &RecordingTelemetry, expected: &[&str]) {
    let events = telemetry.events();
    let warnings: Vec<_> = events
        .iter()
        .filter(|e| e.event == "review.claim_release_failed")
        .collect();
    assert_eq!(warnings.len(), expected.len());
    for (warning, mechanism) in warnings.iter().zip(expected) {
        assert_eq!(warning.level, LogLevel::Warn);
        assert_eq!(warning.pr_number, Some(60));
        assert_eq!(warning.head_sha, Some("a".repeat(40)));
        assert_eq!(warning.fields["mechanism"], *mechanism);
        assert_eq!(
            warning.fields["error"],
            format!("GitHub operation failed: {mechanism} denied: [REDACTED]")
        );
        assert!(
            !serde_json::to_string(warning)
                .unwrap()
                .contains("synthetic-private-value")
        );
    }
}

#[tokio::test]
async fn tier2_failed_release_preserves_verification_error() {
    let github = FakeGitHub::new(FakeGitHubState {
        comment_author: Some("alpha[bot]".into()),
        get_pr_errors: VecDeque::from([None, Some("PR unavailable".into())]),
        review_release_error: Some("comment denied: synthetic-private-value".into()),
        ..stage4_final_check_state()
    });
    let mut runner = reviewer(&github, "alpha[bot]");
    let telemetry = record_release_warnings(&mut runner);
    assert!(matches!(
        runner.run_once().await,
        Err(AgentError::Port(AgentPortError::GitHub(detail))) if detail == "PR unavailable"
    ));
    assert_release_warnings(&telemetry, &["comment"]);
    let state = github.0.lock().unwrap();
    assert!(state.pr_labels_at_review_release.is_some());
}

#[tokio::test(start_paused = true)]
async fn stage4_failed_unassignment_preserves_submission_and_still_releases_renewal() {
    for fail_comment in [false, true] {
        let (github, mut runner, _) = long_review("alpha", true);
        let telemetry = record_release_warnings(&mut runner);
        {
            let mut state = github.0.lock().unwrap();
            state.remove_assignees_error = Some("unassign denied: synthetic-private-value".into());
            if fail_comment {
                state.review_release_error = Some("comment denied: synthetic-private-value".into());
            }
        }
        assert!(matches!(
            runner.run_once().await.unwrap(),
            CycleOutcome::PeerReviewSubmitted { pr_number: 60, .. }
        ));
        let state = github.0.lock().unwrap();
        assert_eq!(state.open_prs[0].assignees, ["alpha"]);
        if fail_comment {
            assert_release_warnings(&telemetry, &["unassign", "comment"]);
        } else {
            assert_release_warnings(&telemetry, &["unassign"]);
            assert!(
                state
                    .posted_comments
                    .last()
                    .unwrap()
                    .1
                    .contains("state=released")
            );
        }
    }
}

fn long_review(owner: &str, repair: bool) -> (Arc<FakeGitHub>, IssueAgentRunner, Arc<LongReview>) {
    let clock = Arc::new(ReviewClock(tokio::time::Instant::now()));
    let github = FakeGitHub::new(FakeGitHubState {
        comment_author: Some(owner.into()),
        comment_clock: Some(clock.clone()),
        ..stage4_final_check_state()
    });
    let mut runner = reviewer(&github, owner);
    let review = Arc::new(LongReview {
        calls: AtomicUsize::new(0),
        repair,
    });
    runner.ports.stage_runner = review.clone();
    runner.ports.runtime = clock;
    (github, runner, review)
}

#[tokio::test(start_paused = true)]
async fn hung_observation_does_not_delay_review_renewals_or_the_update_boundary() {
    let (github, runner, review) = long_review("alpha", true);
    let git = FakeGitWorkspace::new();
    *git.refreshed_config_yaml.lock().unwrap() =
        Some("version: 1\nreview: {wait_for_ci: false}\nreconciliation: {mode: observe}".into());
    let baseline = "a".repeat(40);
    let remote = "b".repeat(40);
    git.origin_main_shas
        .lock()
        .unwrap()
        .push_back(Ok(Some(remote.clone())));
    let reads = observation::Reads::stalled();
    let mut runner = runner.with_observation(reads.clone());
    runner.ports.git = git.clone();
    let start = runner.ports.runtime.now_utc();
    let summary = runner
        .run_until_main_update(Some(baseline.clone()))
        .await
        .unwrap();
    assert_eq!(summary.cycles_executed, 1);
    assert_eq!(
        summary.last_outcome,
        CycleOutcome::UpdateAvailable {
            baseline_sha: baseline,
            remote_sha: remote
        }
    );
    assert_eq!(review.calls.load(Ordering::SeqCst), 1);
    assert_eq!(git.live_worktree_count(), 0);
    assert!(reads.calls.load(Ordering::SeqCst) > 1);
    assert_eq!(Arc::strong_count(&reads), 2);
    let state = github.0.lock().unwrap();
    let renewals: Vec<_> = state.pr_conversation_comments[&60]
        .iter()
        .filter(|c| c.body.contains("state=claimed"))
        .map(|c| (c.created_at - start).num_seconds())
        .collect();
    assert_eq!(renewals, [1050, 2100]);
    assert_eq!(state.submitted_reviews.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn stage4_claim_stays_exclusive_through_timeout_retry_and_internal_repair() {
    for (owner, peer, repair) in [
        ("alpha[bot]", "gamma[bot]", false),
        ("alpha", "gamma", true),
        ("alpha[bot]", "gamma", true),
        ("alpha", "gamma[bot]", false),
    ] {
        let (github, mut runner, review) = long_review(owner, repair);
        let mut contender = reviewer(&github, peer);
        contender.ports.runtime = runner.ports.runtime.clone();
        let (result, ()) = tokio::join!(runner.run_once(), async {
            tokio::time::sleep(Duration::from_secs(2300)).await;
            github.0.lock().unwrap().comment_author = Some(peer.into());
            assert_eq!(contender.run_once().await.unwrap(), CycleOutcome::Idle);
            github.0.lock().unwrap().comment_author = Some(owner.into());
        });
        assert!(matches!(
            result.unwrap(),
            CycleOutcome::PeerReviewSubmitted { .. }
        ));
        assert_eq!(
            review.calls.load(Ordering::SeqCst),
            if repair { 1 } else { 2 }
        );
        let state = github.0.lock().unwrap();
        assert_eq!(state.submitted_reviews.len(), 1);
        assert_eq!(state.open_prs[0].assignees.len(), 0);
        assert!(
            state
                .posted_comments
                .last()
                .unwrap()
                .1
                .contains("state=released")
        );
    }
}

#[tokio::test(start_paused = true)]
async fn stage4_transfer_after_renewal_prevents_timeout_retry() {
    for owner in ["alpha", "alpha[bot]"] {
        let (github, mut runner, review) = long_review(owner, false);
        let (result, ()) = tokio::join!(runner.run_once(), async {
            tokio::time::sleep(Duration::from_mins(20)).await;
            let mut state = github.0.lock().unwrap();
            let claims = state
                .posted_comments
                .iter()
                .filter(|(_, body)| body.contains("state=claimed"))
                .count();
            assert_eq!(claims, if owner == "alpha" { 1 } else { 2 });
            state.pr_conversation_comments.clear();
            state.open_prs[0].assignees = vec!["gamma".into()];
        });
        assert!(matches!(
            result.unwrap(),
            CycleOutcome::PeerReviewDiscardedStale { .. }
        ));
        assert_eq!(review.calls.load(Ordering::SeqCst), 1);
        let state = github.0.lock().unwrap();
        assert_eq!(state.submitted_reviews.len(), 0);
        assert_eq!(state.open_prs[0].assignees, ["gamma"]);
        assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_REVIEW]);
    }
}

#[tokio::test(start_paused = true)]
async fn stage4_renews_during_backoff_and_discards_a_transferred_claim() {
    let (github, runner, _) = long_review("alpha[bot]", false);
    let mut runner = runner.with_transient_retry_base_delay(Duration::from_secs(80));
    runner.config.polling.review_claim_timeout_seconds = 100;
    let stages = FakeStageRunner::new(vec![Box::new(|_, _, _| {
        Ok(stage_result(StageOutcome::TransientError, 0.0))
    })]);
    runner.ports.stage_runner = stages.clone();
    let (result, ()) = tokio::join!(runner.run_once(), async {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let mut state = github.0.lock().unwrap();
        assert_eq!(
            state
                .posted_comments
                .iter()
                .filter(|(_, body)| body.contains("state=claimed"))
                .count(),
            2
        );
        state.pr_conversation_comments.clear();
        state.open_prs[0].assignees = vec!["gamma".into()];
    });
    assert!(matches!(
        result.unwrap(),
        CycleOutcome::PeerReviewDiscardedStale { .. }
    ));
    assert_eq!(stages.invoked_stages.lock().unwrap().len(), 1);
    assert_eq!(github.0.lock().unwrap().submitted_reviews.len(), 0);
}

#[tokio::test(start_paused = true)]
async fn stage4_rechecks_live_review_after_each_transient_backoff() {
    #[derive(Clone, Copy, Debug)]
    enum Change {
        Transfer,
        Head,
        Draft,
        ReadError,
        Unchanged,
    }

    for owner in ["alpha", "alpha[bot]"] {
        // Backoffs end at 2s, 6s and 14s. Change the PR while the runner sleeps.
        for (change, seconds, expected_calls) in [
            (Change::Transfer, 1, 1),
            (Change::Head, 4, 2),
            (Change::Draft, 10, 3),
            (Change::ReadError, 1, 1),
            (Change::Unchanged, 10, 4),
        ] {
            let (github, runner, _) = long_review(owner, false);
            let mut runner = runner.with_transient_retry_base_delay(Duration::from_secs(2));
            let mut attempts: Vec<StageCallback> = (0..3)
                .map(|_| -> StageCallback {
                    Box::new(|_, _, _| {
                        Ok(StageRunResult {
                            outcome: StageOutcome::TransientError,
                            parsed_output: None,
                            ..approval()
                        })
                    })
                })
                .collect();
            attempts.push(Box::new(|_, _, _| Ok(approval())));
            let stages = FakeStageRunner::new(attempts);
            runner.ports.stage_runner = stages.clone();
            let (result, ()) = tokio::join!(runner.run_once(), async {
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                let mut state = github.0.lock().unwrap();
                match change {
                    Change::Transfer if owner == "alpha" => {
                        state.open_prs[0].assignees = vec!["gamma".into()];
                    }
                    Change::Transfer => state.pr_conversation_comments.clear(),
                    Change::Head => state.open_prs[0].head_sha = "b".repeat(40),
                    Change::Draft => state.open_prs[0].is_draft = true,
                    Change::ReadError => state.pr_get_error = Some("PR unavailable".into()),
                    Change::Unchanged => {}
                }
            });
            let calls = stages.invoked_stages.lock().unwrap().len();
            assert_eq!(calls, expected_calls, "{owner}: {change:?}");
            match change {
                Change::Unchanged => assert!(matches!(
                    result.unwrap(),
                    CycleOutcome::PeerReviewSubmitted { .. }
                )),
                Change::ReadError => assert!(matches!(
                    result,
                    Err(AgentError::Port(AgentPortError::GitHub(detail))) if detail == "PR unavailable"
                )),
                _ => assert!(matches!(
                    result.unwrap(),
                    CycleOutcome::PeerReviewDiscardedStale { .. }
                )),
            }
            let state = github.0.lock().unwrap();
            if !matches!(change, Change::Unchanged) {
                assert_eq!(state.submitted_reviews.len(), 0);
                assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_REVIEW]);
            }
        }
    }
}

#[tokio::test]
async fn stage4_claim_loss_discards_review_without_touching_successor() {
    for owner in ["alpha", "alpha[bot]"] {
        let github = FakeGitHub::new(FakeGitHubState {
            comment_author: Some(owner.into()),
            ..stage4_final_check_state()
        });
        let mut runner = reviewer(&github, owner);
        let gh = github.clone();
        runner.ports.stage_runner = FakeStageRunner::new(vec![Box::new(move |_, _, _| {
            let mut state = gh.0.lock().unwrap();
            state.pr_conversation_comments.clear();
            state.open_prs[0].assignees = vec!["gamma".into()];
            Ok(approval())
        })]);
        assert!(matches!(
            runner.run_once().await.unwrap(),
            CycleOutcome::PeerReviewDiscardedStale { .. }
        ));
        let state = github.0.lock().unwrap();
        assert_eq!(state.submitted_reviews.len(), 0);
        assert_eq!(state.open_prs[0].assignees, ["gamma"]);
        assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_REVIEW]);
    }
}

fn resumed_review_one_failure_from_limit(
    owner: &str,
) -> (Arc<FakeGitHub>, IssueAgentRunner, AgentPullRequest) {
    let mut state = stage4_final_check_state();
    state.comment_author = Some(owner.into());
    state.comment_clock = Some(FakeRuntime::new());
    state.final_publish_error = None;
    let pr = &mut state.open_prs[0];
    if owner == "alpha" {
        pr.assignees.push(owner.into());
    }
    let head = &pr.head_sha;
    state.check_runs.insert(head.clone(), green_ci());
    // Resume with a 60s-old claim, one failure short of escalation.
    let prior = PrConversationComment {
        id: "1".into(),
        author_login: owner.into(),
        author_user_type: None,
        author_association: AuthorAssociation::Member,
        created_at: Utc.with_ymd_and_hms(2026, 12, 10, 14, 59, 0).unwrap(),
        body: format!(
            "<!-- fabrica:attempt v=1 type=review_failure count=1 head={head} agent={owner} -->"
        ),
    };
    let claim = PrConversationComment {
        id: "2".into(),
        body: format!("<!-- fabrica:review-claim v=1 agent={owner} sha={head} state=claimed -->"),
        ..prior.clone()
    };
    state
        .pr_conversation_comments
        .insert(pr.number, vec![prior, claim]);
    let pr = pr.clone();
    let github = FakeGitHub::new(state);
    let mut runner = reviewer(&github, owner).with_checks_write(true);
    runner.config.polling.review_claim_timeout_seconds = 100;
    runner.config.limits.max_review_failures = 2;
    runner.config.review.wait_for_ci = true;
    (github, runner, pr)
}

#[tokio::test]
async fn stage4_rechecks_live_review_before_first_invocation() {
    #[derive(Clone, Copy, Debug)]
    enum Change {
        Head,
        Draft,
        Conflict,
        Transfer,
        MissingCi,
        ReadError,
    }

    for owner in ["alpha", "alpha[bot]"] {
        for change in [
            Change::Head,
            Change::Draft,
            Change::Conflict,
            Change::Transfer,
            Change::MissingCi,
            Change::ReadError,
        ] {
            let (github, mut runner, pr) = resumed_review_one_failure_from_limit(owner);
            // The claim is 60s old, well before its first renewal at 100s.
            runner.config.polling.review_claim_timeout_seconds = 200;
            runner
                .config
                .agents
                .trusted_logins
                .push("gamma[bot]".into());
            let stages = FakeStageRunner::new(vec![Box::new(|_, _, _| Ok(approval()))]);
            runner.ports.stage_runner = stages.clone();
            // Change GitHub just after the runner snapshots comments for the prompt.
            github.0.lock().unwrap().after_pr_conversation_read = Some(match change {
                Change::Head => |s| s.open_prs[0].head_sha = "b".repeat(40),
                Change::Draft => |s| s.open_prs[0].is_draft = true,
                Change::Conflict => |s| {
                    s.pr_mergeable.insert(60, (Some(false), None, None));
                },
                Change::MissingCi => |s| s.check_runs.clear(),
                Change::Transfer if owner == "alpha" => {
                    |s| s.open_prs[0].assignees = vec!["gamma".into()]
                }
                Change::Transfer => |s| {
                    let claim = s
                        .pr_conversation_comments
                        .get_mut(&60)
                        .unwrap()
                        .last_mut()
                        .unwrap();
                    claim.author_login = "gamma[bot]".into();
                    claim.body = claim.body.replace("alpha[bot]", "gamma[bot]");
                },
                Change::ReadError if owner == "alpha" => {
                    |s| s.pr_get_error = Some("verification failed".into())
                }
                Change::ReadError => |s| {
                    s.pr_conversation_error_on_call = Some((2, "verification failed".into()));
                },
            });
            let result = runner.execute_stage4_peer_review(pr.clone()).await;
            assert_eq!(
                stages.invoked_stages.lock().unwrap().len(),
                0,
                "{owner}: {change:?}"
            );
            let state = github.0.lock().unwrap();
            let live = &state.open_prs[0];
            if matches!(change, Change::ReadError) {
                assert!(matches!(
                    result,
                    Err(AgentError::Port(AgentPortError::GitHub(detail))) if detail == "verification failed"
                ));
            } else {
                assert_eq!(
                    result.unwrap(),
                    CycleOutcome::PeerReviewDiscardedStale {
                        pr_number: pr.number,
                        reviewed_head_sha: pr.head_sha,
                        live_head_sha: live.head_sha.clone(),
                    }
                );
            }
            assert_no_failure_bookkeeping(&state, owner, false);
            assert_eq!(state.submitted_reviews.len(), 0);
            assert_eq!(live.labels, [LABEL_NEEDS_REVIEW]);
            if matches!(change, Change::Transfer) && owner == "alpha" {
                assert_eq!(live.assignees, ["gamma"]);
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn stage4_first_invocation_keeps_the_remaining_renewal_delay() {
    let (github, mut runner, pr) = resumed_review_one_failure_from_limit("alpha[bot]");
    runner.config.polling.review_claim_timeout_seconds = 200;
    runner.config.review.wait_for_ci = false;
    let clock = Arc::new(ReviewClock(tokio::time::Instant::now()));
    github.0.lock().unwrap().comment_clock = Some(clock.clone());
    let start = clock.now_utc();
    runner.ports.runtime = clock;
    runner.ports.stage_runner = Arc::new(LongReview {
        calls: AtomicUsize::new(0),
        repair: true,
    });
    assert!(matches!(
        runner.execute_stage4_peer_review(pr.clone()).await.unwrap(),
        CycleOutcome::PeerReviewSubmitted { .. }
    ));
    // At launch the marker is 65s old, leaving 35s until half-time.
    let state = github.0.lock().unwrap();
    let renewal = &state.pr_conversation_comments[&pr.number][2];
    assert!(renewal.body.contains("state=claimed"));
    assert_eq!(renewal.created_at - start, chrono::Duration::seconds(35));
}

fn assert_no_failure_bookkeeping(state: &FakeGitHubState, owner: &str, renewed: bool) {
    assert_eq!(state.published[1]["conclusion"], "cancelled");
    assert_eq!(state.published[1]["head_sha"], "a".repeat(40));
    assert_eq!(state.posted_comments.len(), 1 + usize::from(renewed));
    if renewed {
        assert!(state.posted_comments[0].1.contains("state=claimed"));
    }
    let release = ReviewClaimMarker {
        agent: owner.into(),
        sha: "a".repeat(40),
        state: ReviewClaimState::Released,
    };
    assert_eq!(
        state.posted_comments.last().unwrap().1,
        release.format_comment_line().unwrap()
    );
    assert!(!state.open_prs[0].assignees.iter().any(|a| a == owner));
    assert_eq!(state.review_requests.len(), 0);
    assert_eq!(state.added_labels.len(), 0);
    assert_eq!(state.removed_labels.len(), 0);
    assert_eq!(state.issues[&12].labels.len(), 0);
}

#[tokio::test]
async fn stage4_terminal_failure_rechecks_claim_head_and_queue_after_renewal() {
    #[derive(Clone, Copy, Debug)]
    enum Change {
        Transfer,
        HeadOnLastTimeout,
        Pause,
    }

    for owner in ["alpha", "alpha[bot]"] {
        for change in [Change::Transfer, Change::HeadOnLastTimeout, Change::Pause] {
            let (github, mut runner, pr) = resumed_review_one_failure_from_limit(owner);
            runner
                .config
                .agents
                .trusted_logins
                .push("gamma[bot]".into());
            let timeout = || StageRunResult {
                outcome: StageOutcome::Timeout,
                parsed_output: None,
                ..approval()
            };
            let mut attempts: Vec<StageCallback> = vec![];
            if matches!(change, Change::HeadOnLastTimeout) {
                attempts.push(Box::new(move |_, _, _| Ok(timeout())));
            }
            let gh = github.clone();
            attempts.push(Box::new(move |_, _, _| {
                let mut state = gh.0.lock().unwrap();
                assert_eq!(state.posted_comments.len(), 1);
                assert!(state.posted_comments[0].1.contains("state=claimed"));
                match change {
                    Change::Transfer if owner == "alpha" => {
                        state.open_prs[0].assignees = vec!["gamma".into()];
                    }
                    Change::Transfer => {
                        let comments = state.pr_conversation_comments.get_mut(&60).unwrap();
                        let mut successor = comments.pop().unwrap();
                        successor.author_login = "gamma[bot]".into();
                        successor.body = successor.body.replace(owner, "gamma[bot]");
                        comments.retain(|c| !c.body.contains("fabrica:review-claim"));
                        comments.push(successor);
                    }
                    Change::HeadOnLastTimeout => {
                        state.open_prs[0].head_sha = "b".repeat(40);
                        return Ok(timeout());
                    }
                    Change::Pause => {
                        state.open_prs[0].labels.push(LABEL_NEEDS_HUMAN.into());
                        return Ok(StageRunResult {
                            parsed_output: None,
                            ..approval()
                        });
                    }
                }
                Err(StageRunError::Harness("review failed".into()))
            }));
            runner.ports.stage_runner = FakeStageRunner::new(attempts);
            let result = runner.execute_stage4_peer_review(pr.clone()).await.unwrap();
            let state = github.0.lock().unwrap();
            let live = &state.open_prs[0];
            assert_eq!(
                result,
                CycleOutcome::PeerReviewDiscardedStale {
                    pr_number: pr.number,
                    reviewed_head_sha: pr.head_sha,
                    live_head_sha: live.head_sha.clone(),
                },
                "{owner}: {change:?}"
            );
            assert_no_failure_bookkeeping(&state, owner, true);
            assert_eq!(state.submitted_reviews.len(), 0);
            if matches!(change, Change::Transfer) {
                if owner == "alpha" {
                    assert_eq!(live.assignees, ["gamma"]);
                } else {
                    let active = fabrica_core::convergence::active_review_claims(
                        live.author.as_deref().unwrap(),
                        &state.pr_conversation_comments[&live.number],
                        &live.head_sha,
                        runner.ports.runtime.now_utc(),
                        Duration::from_secs(runner.config.polling.review_claim_timeout_seconds),
                        &runner.config.trusted_actor_policy(owner),
                    );
                    assert_eq!(active[0].agent, "gamma[bot]");
                }
            }
        }
    }
}

#[tokio::test]
async fn stage4_terminal_failure_propagates_freshness_error_without_charging_retry() {
    for (owner, expected) in [
        ("alpha", "PR unavailable"),
        ("alpha[bot]", "comments unavailable"),
    ] {
        let (github, mut runner, pr) = resumed_review_one_failure_from_limit(owner);
        let gh = github.clone();
        runner.ports.stage_runner = FakeStageRunner::new(vec![Box::new(move |_, _, _| {
            let mut state = gh.0.lock().unwrap();
            if owner == "alpha" {
                state.pr_get_error = Some(expected.into());
            } else {
                state.pr_conversation_error_on_call =
                    Some((state.pr_conversation_calls + 1, expected.into()));
            }
            Err(StageRunError::IssueBudgetExceeded {
                spent: 2.0,
                limit: 1.0,
            })
        })]);
        assert!(matches!(
            runner.execute_stage4_peer_review(pr).await,
            Err(AgentError::Port(AgentPortError::GitHub(detail))) if detail == expected
        ));
        assert_no_failure_bookkeeping(&github.0.lock().unwrap(), owner, true);
    }
}

#[tokio::test]
async fn stage4_terminal_failure_rechecks_head_after_folded_submission_rejected() {
    let owner = "alpha[bot]";
    let (github, runner, pr) = resumed_review_one_failure_from_limit(owner);
    {
        let mut state = github.0.lock().unwrap();
        // Original head at renewal and both submission guards, replaced during the folded request.
        state.pr_head_sha_on_get.insert(
            pr.number,
            VecDeque::from([
                pr.head_sha.clone(),
                pr.head_sha.clone(),
                pr.head_sha.clone(),
                "b".repeat(40),
            ]),
        );
        for _ in 0..2 {
            state
                .review_submit_outcomes
                .push_back(ReviewSubmissionOutcome::UnprocessableEntity {
                    message: "Review rejected".into(),
                });
        }
    }
    assert!(matches!(
        runner.execute_stage4_peer_review(pr).await.unwrap(),
        CycleOutcome::PeerReviewDiscardedStale { live_head_sha, .. } if live_head_sha == "b".repeat(40)
    ));
    let state = github.0.lock().unwrap();
    assert_eq!(state.submitted_reviews.len(), 2);
    assert_no_failure_bookkeeping(&state, owner, true);
}

#[tokio::test]
async fn stage4_current_failure_escalates_before_release_even_with_pending_ci() {
    let (github, mut runner, pr) = resumed_review_one_failure_from_limit("alpha[bot]");
    github
        .0
        .lock()
        .unwrap()
        .check_runs_sequence
        .insert(pr.head_sha.clone(), VecDeque::from([green_ci()]));
    github.0.lock().unwrap().check_runs.insert(
        pr.head_sha.clone(),
        vec![make_check(1, "CI", "in_progress", None, None)],
    );
    runner.ports.stage_runner = FakeStageRunner::new(vec![Box::new(|_, _, _| {
        Err(StageRunError::Harness("review failed".into()))
    })]);
    assert_eq!(
        runner.execute_stage4_peer_review(pr).await.unwrap(),
        CycleOutcome::PeerReviewFailed {
            pr_number: 60,
            escalated: true,
            reason_code: "harness_error".into(),
        }
    );
    let state = github.0.lock().unwrap();
    assert!(
        state.posted_comments[1]
            .1
            .contains("type=review_failure count=2")
    );
    assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_HUMAN]);
    assert_eq!(
        state.pr_labels_at_review_release.as_ref(),
        Some(&state.open_prs[0].labels)
    );
    assert_eq!(state.issues[&12].labels, [LABEL_NEEDS_HUMAN]);
}

#[tokio::test(start_paused = true)]
async fn stage4_draft_transition_stops_renewals_until_ready_again() {
    for owner in ["alpha", "alpha[bot]"] {
        let (github, mut runner, _) = long_review(owner, true);
        runner.config.polling.review_claim_timeout_seconds = 100;
        let (result, before_draft) = tokio::join!(runner.run_once(), async {
            tokio::time::sleep(Duration::from_secs(75)).await;
            let mut state = github.0.lock().unwrap();
            assert!(
                state
                    .posted_comments
                    .last()
                    .unwrap()
                    .1
                    .contains("state=claimed")
            );
            state.open_prs[0].is_draft = true;
            state.posted_comments.len()
        });
        assert!(matches!(
            result.unwrap(),
            CycleOutcome::PeerReviewDiscardedStale { reviewed_head_sha, live_head_sha, .. }
                if reviewed_head_sha == live_head_sha
        ));
        {
            let mut state = github.0.lock().unwrap();
            assert_eq!(state.posted_comments.len(), before_draft + 1);
            assert!(
                state.posted_comments[before_draft]
                    .1
                    .contains("state=released")
            );
            assert_eq!(state.submitted_reviews.len(), 0);
            assert_eq!(state.open_prs[0].assignees.len(), 0);
            assert!(state.open_prs[0].is_draft);
            assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_REVIEW]);
            state.open_prs[0].is_draft = false;
            state.comment_author = Some("gamma[bot]".into());
        }
        let mut peer = reviewer(&github, "gamma[bot]");
        peer.ports.runtime = runner.ports.runtime;
        assert!(matches!(
            peer.run_once().await.unwrap(),
            CycleOutcome::PeerReviewSubmitted { .. }
        ));
    }
}

#[tokio::test]
async fn conflict_arriving_during_review_discards_the_result_and_prevents_reclaim() {
    for owner in ["alpha", "alpha[bot]"] {
        let (github, mut runner, _) = resumed_review_one_failure_from_limit(owner);
        runner.config.review.wait_for_ci = false;
        let gh = github.clone();
        runner.ports.stage_runner = FakeStageRunner::new(vec![Box::new(move |_, _, _| {
            gh.0.lock()
                .unwrap()
                .pr_mergeable
                .insert(60, (Some(false), Some("dirty".into()), None));
            Ok(approval())
        })]);
        assert!(matches!(
            runner.run_once().await.unwrap(),
            CycleOutcome::PeerReviewDiscardedStale { .. }
        ));
        let comments = github.0.lock().unwrap().posted_comments.clone();
        assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
        let state = github.0.lock().unwrap();
        assert_eq!(state.posted_comments, comments);
        assert_eq!(state.submitted_reviews, []);
        assert_eq!(state.open_prs[0].assignees.len(), 0);
        assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_REVIEW]);
    }
}

#[tokio::test]
async fn stage4_queue_label_changes_discard_completed_review_before_submission() {
    for owner in ["alpha", "alpha[bot]"] {
        for labels in [&[LABEL_NEEDS_REVIEW, LABEL_NEEDS_HUMAN][..], &["paused"]] {
            let github = FakeGitHub::new(FakeGitHubState {
                comment_author: Some(owner.into()),
                ..stage4_final_check_state()
            });
            let mut runner = reviewer(&github, owner);
            let gh = github.clone();
            runner.ports.stage_runner = FakeStageRunner::new(vec![Box::new(move |_, _, _| {
                gh.0.lock().unwrap().open_prs[0].labels =
                    labels.iter().map(ToString::to_string).collect();
                Ok(approval())
            })]);
            assert!(matches!(
                runner.run_once().await.unwrap(),
                CycleOutcome::PeerReviewDiscardedStale { .. }
            ));
            let state = github.0.lock().unwrap();
            assert_eq!(state.submitted_reviews.len(), 0);
            assert_eq!(state.open_prs[0].assignees.len(), 0);
            assert_eq!(state.open_prs[0].labels, labels);
            assert_eq!(state.added_labels.len(), 0);
            assert_eq!(state.removed_labels.len(), 0);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn stage4_abandoned_renewals_expire_after_the_configured_timeout() {
    for owner in ["alpha", "alpha[bot]"] {
        let (github, mut runner, _) = long_review(owner, false);
        let mut peer = reviewer(&github, "gamma[bot]");
        peer.ports.runtime = runner.ports.runtime.clone();
        for agent in [&mut runner, &mut peer] {
            agent.config.polling.review_claim_timeout_seconds = 100;
        }
        // Drop the runner without releasing after the first renewal.
        assert!(
            tokio::time::timeout(Duration::from_secs(75), runner.run_once())
                .await
                .is_err()
        );
        github.0.lock().unwrap().comment_author = Some("gamma[bot]".into());
        tokio::time::advance(Duration::from_secs(40)).await;
        assert_eq!(peer.run_once().await.unwrap(), CycleOutcome::Idle);
        tokio::time::advance(Duration::from_secs(40)).await;
        assert!(matches!(
            peer.run_once().await.unwrap(),
            CycleOutcome::PeerReviewSubmitted { .. }
        ));
    }
}

async fn restart_after_native_renewal() -> (Arc<FakeGitHub>, IssueAgentRunner) {
    let (github, mut runner, _) = long_review("alpha", false);
    runner.config.polling.review_claim_timeout_seconds = 100;
    assert!(
        tokio::time::timeout(Duration::from_secs(75), runner.run_once())
            .await
            .is_err()
    );
    assert!(
        github.0.lock().unwrap().posted_comments[0]
            .1
            .contains("state=claimed")
    );
    let mut restarted = reviewer(&github, "alpha");
    restarted.ports.runtime = runner.ports.runtime;
    restarted.config.polling.review_claim_timeout_seconds = 100;
    (github, restarted)
}

#[tokio::test(start_paused = true)]
async fn stage4_restarted_native_reviewer_releases_renewal_when_pr_becomes_draft() {
    let (github, mut restarted) = restart_after_native_renewal().await;
    github.0.lock().unwrap().open_prs[0].is_draft = true;
    assert_eq!(restarted.run_once().await.unwrap(), CycleOutcome::Idle);
    {
        let mut state = github.0.lock().unwrap();
        assert_eq!(state.open_prs[0].assignees, Vec::<String>::new());
        state.open_prs[0].is_draft = false;
        state.comment_author = Some("gamma[bot]".into());
    }
    let mut peer = reviewer(&github, "gamma[bot]");
    peer.ports.runtime = restarted.ports.runtime;
    assert!(matches!(
        peer.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted { .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn stage4_restarted_native_reviewer_releases_renewal_after_start_failure_escalation() {
    let (github, restarted) = restart_after_native_renewal().await;
    github.0.lock().unwrap().publish_error = Some(503);
    let mut restarted = restarted.with_checks_write(true);
    restarted.config.checks.github_check_runs.mode = GitHubCheckRunsMode::Enforce;
    assert!(matches!(
        restarted.run_once().await.unwrap(),
        CycleOutcome::PeerReviewFailed {
            escalated: true,
            ..
        }
    ));
    let state = github.0.lock().unwrap();
    assert_eq!(state.open_prs[0].assignees, Vec::<String>::new());
    assert!(
        state.posted_comments[1]
            .1
            .contains("check_run_publish_failed")
    );
    assert!(state.posted_comments[2].1.contains("state=released"));
    assert_eq!(
        state.pr_labels_at_review_release.as_ref(),
        Some(&state.open_prs[0].labels)
    );
}

#[tokio::test]
async fn stage4_native_claim_ignores_previous_unassignment_while_timeline_lags() {
    let mut state = stage4_final_check_state();
    let pr = &mut state.open_prs[0];
    pr.assignees.push("alpha".into());
    let old = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
    state.timelines.insert(
        pr.number,
        vec![
            IssueAssignmentEvent {
                event_type: AssignmentEventType::Assigned,
                assignee: "alpha".into(),
                created_at: Some(old),
            },
            IssueAssignmentEvent {
                event_type: AssignmentEventType::Unassigned,
                assignee: "ALPHA".into(),
                created_at: Some(old + chrono::Duration::minutes(10)),
            },
        ],
    );
    let github = FakeGitHub::new(state);
    let mut runner = reviewer(&github, "alpha");
    assert!(matches!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted { .. }
    ));
    assert_eq!(github.0.lock().unwrap().posted_comments.len(), 0);
}

#[tokio::test(start_paused = true)]
async fn stage4_lost_claim_is_not_renewed_or_retried() {
    let (github, mut runner, review) = long_review("alpha[bot]", false);
    let (result, ()) = tokio::join!(runner.run_once(), async {
        tokio::time::sleep(Duration::from_mins(15)).await;
        github.0.lock().unwrap().pr_conversation_comments.clear();
    });
    assert!(matches!(
        result.unwrap(),
        CycleOutcome::PeerReviewDiscardedStale { .. }
    ));
    assert_eq!(review.calls.load(Ordering::SeqCst), 1);
    let state = github.0.lock().unwrap();
    assert_eq!(state.submitted_reviews.len(), 0);
    assert_eq!(
        state
            .posted_comments
            .iter()
            .filter(|(_, body)| body.contains("state=claimed"))
            .count(),
        1
    );
}

#[tokio::test]
async fn tier2_reviews_pr_when_head_pusher_self_approved_instead_of_stripping_needs_review() {
    let mut state = stage4_final_check_state();
    let head = state.open_prs[0].head_sha.clone();
    state.comment_author = Some("alpha[bot]".into());
    state.pr_head_pusher.insert(60, "human-owner".into());
    state.pr_mergeable.insert(
        60,
        (
            Some(true),
            Some("blocked".into()),
            Some("REVIEW_REQUIRED".into()),
        ),
    );
    state.pr_reviews.insert(
        60,
        vec![PrReview {
            id: 501,
            author: "human-owner".into(),
            author_association: AuthorAssociation::Owner,
            state: "APPROVED".into(),
            commit_id: Some(head.clone()),
            body: String::new(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 28, 1, 30, 0).unwrap()),
        }],
    );
    let github = FakeGitHub::new(state);
    let mut peer = reviewer(&github, "alpha[bot]");
    assert_eq!(
        peer.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted {
            pr_number: 60,
            verdict: ReviewVerdict::Approve,
            needs_review_removed: true,
        }
    );
    {
        let state = github.0.lock().unwrap();
        assert_eq!(state.submitted_reviews.len(), 1);
        assert_eq!(state.open_prs[0].labels, Vec::<String>::new());
    }

    // Negative control: a peer that pushed the head commit itself must not claim or strip needs-review.
    let mut self_pushed_state = stage4_final_check_state();
    self_pushed_state.comment_author = Some("alpha[bot]".into());
    self_pushed_state
        .pr_head_pusher
        .insert(60, "alpha[bot]".into());
    let self_pushed_gh = FakeGitHub::new(self_pushed_state);
    let mut self_pushed_peer = reviewer(&self_pushed_gh, "alpha[bot]");
    assert_eq!(
        self_pushed_peer.run_once().await.unwrap(),
        CycleOutcome::Idle
    );
    let state = self_pushed_gh.0.lock().unwrap();
    assert_eq!(state.submitted_reviews, []);
    assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_REVIEW]);
}

#[tokio::test]
async fn tier2_trusted_substitute_reviews_when_head_pusher_self_approved_over_blocking_bot() {
    let mut state = stage4_final_check_state();
    let head = state.open_prs[0].head_sha.clone();
    let prior_sha = "1".repeat(40);
    state.comment_author = Some("alpha[bot]".into());
    state.pr_head_pusher.insert(60, "human-owner".into());
    state.pr_mergeable.insert(
        60,
        (
            Some(true),
            Some("blocked".into()),
            Some("CHANGES_REQUESTED".into()),
        ),
    );
    state.pr_reviews.insert(
        60,
        vec![
            PrReview {
                id: 500,
                author: "beta[bot]".into(),
                author_association: AuthorAssociation::Contributor,
                state: "CHANGES_REQUESTED".into(),
                commit_id: Some(prior_sha),
                body: "## Findings\n\n- **[blocking]** `src/lib.rs:2`: Fix edge case.".into(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 28, 1, 0, 0).unwrap()),
            },
            PrReview {
                id: 501,
                author: "human-owner".into(),
                author_association: AuthorAssociation::Owner,
                state: "APPROVED".into(),
                commit_id: Some(head.clone()),
                body: String::new(),
                submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 28, 1, 30, 0).unwrap()),
            },
        ],
    );
    let github = FakeGitHub::new(state);
    let mut peer = reviewer(&github, "alpha[bot]");
    let pool = vec!["alpha[bot]".into(), "beta[bot]".into()];
    peer.config.agents.trusted_logins = pool.clone();
    peer.ctx.env_overrides.trusted_agent_logins = Some(pool);
    let expected_head = head.clone();
    peer.ports.stage_runner = FakeStageRunner::new(vec![Box::new(move |_, _, _| {
        let output: ReviewOutput = serde_json::from_value(json!({
            "schema_version": 1,
            "stage": "review",
            "summary": "Verified fix",
            "verdict": "approve",
            "review_body": "Verified the edge-case fix on the new head.",
            "findings": [],
            "verification": {
                "repo": "example-org/example-repo",
                "pr_number": 60,
                "head_sha": expected_head,
                "items": [{
                    "review_id": 500,
                    "finding_id": "body:3",
                    "outcome": "addressed",
                    "path": "src/lib.rs",
                    "line": 2,
                    "side": "RIGHT",
                    "explanation": "Verified the updated implementation handles the edge case.",
                    "regression_check": "Checked surrounding diff for regressions."
                }]
            }
        }))
        .unwrap();
        Ok(ok_stage_result(StageOutput::Review(output), 0.1))
    })]);
    let outcome = peer.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::PeerReviewSubmitted {
            pr_number: 60,
            verdict: ReviewVerdict::Approve,
            needs_review_removed: false,
        }
    );
    let state = github.0.lock().unwrap();
    assert_eq!(state.submitted_reviews.len(), 1);
}
