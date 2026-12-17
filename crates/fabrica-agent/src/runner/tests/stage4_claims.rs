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
            state.pr_get_error = Some("PR unavailable".into());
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

#[tokio::test]
async fn tier2_native_verification_errors_remove_only_own_assignment_once() {
    for fail_pr_read in [true, false] {
        let mut state = stage4_final_check_state();
        let expected = if fail_pr_read {
            state.pr_get_error = Some("PR unavailable".into());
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
        assert_eq!(state.pr_conversation_calls, 1);
        assert_eq!(state.posted_comments.len(), 0);
    }
}

#[tokio::test]
async fn tier2_failed_release_preserves_verification_error() {
    let github = FakeGitHub::new(FakeGitHubState {
        comment_author: Some("alpha[bot]".into()),
        pr_get_error: Some("PR unavailable".into()),
        review_release_error: Some("release denied".into()),
        ..stage4_final_check_state()
    });
    let mut runner = reviewer(&github, "alpha[bot]");
    assert!(matches!(
        runner.run_once().await,
        Err(AgentError::Port(AgentPortError::GitHub(detail))) if detail == "PR unavailable"
    ));
    let state = github.0.lock().unwrap();
    assert!(state.pr_labels_at_review_release.is_some());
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
