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
