use super::*;
use crate::runner::delivery::{Mode, descriptor, run};

async fn run_unpublished_issue(
    config: FabricaConfig,
    stages: Arc<FakeStageRunner>,
    clock: Arc<FakeRuntime>,
    telemetry: Arc<RecordingTelemetry>,
) -> CycleOutcome {
    let git = FakeGitWorkspace::new();
    let issue = base_issue(11, &["agent-alpha"], &[]);
    let mut runner = make_runner(
        config,
        FakeGitHub::new(FakeGitHubState {
            issues: HashMap::from([(11, issue.clone())]),
            ..Default::default()
        }),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git.clone(),
        stages,
        FakeLocalChecks::new(vec![]),
        clock.clone(),
        telemetry,
    )
    .with_transient_retry_base_delay(Duration::from_secs(2));
    let outcome = Box::pin(runner.execute_claimed_issue(issue, vec![], clock.now_utc()))
        .await
        .unwrap();
    assert_eq!(git.live_worktree_count(), 0);
    assert!(git.pushed_branches.lock().unwrap().is_empty());
    outcome
}

fn assert_issue_budget_event(records: &[LogRecord], stage: Stage, spent: f64, limit: f64) {
    let mut exceeded = records
        .iter()
        .filter(|e| e.event == events::BUDGET_EXCEEDED);
    let event = exceeded.next().expect("issue budget event");
    assert_eq!(event.stage, Some(stage.into()));
    assert_eq!(event.issue_number, Some(11));
    assert_eq!(event.fields["scope"], "issue");
    assert_eq!(event.fields["credits_used"], spent);
    assert_eq!(event.fields["credit_limit"], limit);
    assert!(exceeded.next().is_none());
}

#[tokio::test]
async fn delivery_stops_retries_on_shutdown_or_spent_budget_and_releases_checkout() {
    for (shutdown, cost) in [(true, 1.0), (false, 1.5), (false, 2.0)] {
        let clock = if shutdown {
            FakeRuntime::shutting_down_after(1)
        } else {
            FakeRuntime::new()
        };
        let telemetry = RecordingTelemetry::new();
        let mut config = FabricaConfig::default();
        config.limits.max_credits_per_issue = Some(1.5);
        let stages = FakeStageRunner::new(vec![Box::new(move |_, req, budget| {
            budget.record_invocation(req.stage, Some(cost));
            Ok(stage_result(StageOutcome::TransientError, cost))
        })]);
        let outcome =
            run_unpublished_issue(config, stages.clone(), clock.clone(), telemetry.clone()).await;
        let records = telemetry.events();
        if shutdown {
            assert_eq!(outcome, CycleOutcome::Shutdown);
            assert_eq!(*clock.sleeps.lock().unwrap(), [Duration::from_secs(2)]);
            assert!(!records.iter().any(|e| e.event == events::BUDGET_EXCEEDED));
        } else {
            assert!(
                matches!(outcome, CycleOutcome::Escalated { reason_code, .. } if reason_code == "budget_exceeded")
            );
            assert!(clock.sleeps.lock().unwrap().is_empty());
            assert_issue_budget_event(&records, Stage::Readiness, cost, 1.5);
        }
        assert_eq!(stages.invoked_stages.lock().unwrap().len(), 1);
        let phases: Vec<_> = records
            .iter()
            .filter(|e| e.event == events::STAGE_COMPLETED)
            .map(|e| {
                assert_eq!(e.fields[event_fields::DURATION_MS], 0);
                e.fields[event_fields::PHASE].as_str().unwrap()
            })
            .collect();
        assert_eq!(phases, ["setup", "post_run"]);
    }
}

#[tokio::test]
async fn delivery_reports_implementation_budget_stop_when_readiness_uses_last_credit() {
    let mut config = FabricaConfig::default();
    config.limits.max_credits_per_issue = Some(1.0);
    let stages = ready_and_impl_stage_runner();
    let telemetry = RecordingTelemetry::new();
    let outcome = run_unpublished_issue(
        config,
        stages.clone(),
        FakeRuntime::new(),
        telemetry.clone(),
    )
    .await;

    assert!(
        matches!(outcome, CycleOutcome::Escalated { reason_code, .. } if reason_code == "budget_exceeded")
    );
    assert_eq!(
        *stages.invoked_stages.lock().unwrap(),
        [(Stage::Readiness.into(), None)]
    );
    assert_issue_budget_event(&telemetry.events(), Stage::Implementation, 1.0, 1.0);
}

#[tokio::test]
async fn delivery_does_not_repeat_an_overage_reported_by_the_stage_port() {
    let mut config = FabricaConfig::default();
    config.limits.max_credits_per_issue = Some(1.0);
    let telemetry = RecordingTelemetry::new();
    let stages = FakeStageRunner::new(vec![Box::new(|_, req, budget| {
        budget.record_invocation(req.stage, Some(2.0));
        Ok(StageRunResult {
            issue_budget_exceeded: true,
            ..stage_result(StageOutcome::TransientError, 2.0)
        })
    })]);
    let outcome =
        run_unpublished_issue(config, stages, FakeRuntime::new(), telemetry.clone()).await;
    assert!(
        matches!(outcome, CycleOutcome::Escalated { reason_code, .. } if reason_code == "budget_exceeded")
    );
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::BUDGET_EXCEEDED)
    );
}

#[tokio::test]
async fn delivery_never_retries_a_writer_timeout_or_publishes_late_success() {
    for late_success in [false, true] {
        let clock = FakeRuntime::new();
        let stages = ready_and_impl_stage_runner();
        let mut implementation = stages.queue.lock().unwrap().pop_back().unwrap();
        let shutdown = clock.clone();
        stages
            .queue
            .lock()
            .unwrap()
            .push_back(Box::new(move |cfg, req, budget| {
                if late_success {
                    shutdown.trigger_shutdown();
                    implementation(cfg, req, budget)
                } else {
                    Ok(stage_result(StageOutcome::Timeout, 0.0))
                }
            }));
        let outcome = run_unpublished_issue(
            FabricaConfig::default(),
            stages.clone(),
            clock,
            RecordingTelemetry::new(),
        )
        .await;
        if late_success {
            assert_eq!(outcome, CycleOutcome::Shutdown);
        } else {
            assert!(
                matches!(outcome, CycleOutcome::Escalated { reason_code, .. } if reason_code == "timeout")
            );
        }
        assert_eq!(stages.invoked_stages.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn once_claims_one_issue_and_returns_after_publication() {
    let github = FakeGitHub::new(FakeGitHubState {
        issues: HashMap::from([(11, base_issue(11, &[], &[]))]),
        ..Default::default()
    });
    let backlog = FakeBacklog::new(
        BacklogScanSnapshot {
            eligible_items: vec![EligibleBacklogItem {
                issue_number: 11,
                subsystems: vec!["agent".into()],
            }],
            ..Default::default()
        },
        vec![],
    );
    let stages = ready_and_impl_stage_runner();
    let telemetry = RecordingTelemetry::new();
    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        backlog.clone(),
        FakeGitWorkspace::new(),
        stages.clone(),
        FakeLocalChecks::new(vec![gate_result(true, 0, "passed")]),
        FakeRuntime::new(),
        telemetry.clone(),
    );

    let summary = run(&mut runner, Mode::Once).await.unwrap();
    assert_eq!(summary.cycles_executed, 1);
    assert!(matches!(
        summary.last_outcome,
        CycleOutcome::PrOpened {
            issue_number: 11,
            pr_number: 100,
            ..
        }
    ));
    assert_eq!(github.0.lock().unwrap().created_prs.len(), 1);
    assert_eq!(
        *backlog.recorded_mutations.lock().unwrap(),
        [
            BacklogMutation::claim(11, "agent-alpha"),
            BacklogMutation::pr_opened(11, "agent-alpha", 100)
        ]
    );
    assert_eq!(
        *stages.invoked_stages.lock().unwrap(),
        [
            (Stage::Readiness.into(), None),
            (Stage::Implementation.into(), None)
        ]
    );
    let topology = descriptor();
    let events = telemetry.events();
    assert!(events.iter().any(|e| e.event == events::PR_OPENED));
    for event in events {
        assert_eq!(event.workflow, topology.workflow_id);
        if event.stage.is_some() {
            assert!(topology.nodes.iter().any(|n| n.stage_id == event.stage));
        }
    }
}

#[tokio::test]
async fn continuous_reselects_after_queueing_then_sleeps_only_when_idle() {
    let head = "a".repeat(40);
    let github = FakeGitHub::new(FakeGitHubState {
        issues: HashMap::from([(12, base_issue(12, &["agent-alpha"], &[]))]),
        open_prs: vec![make_pr(95, 12, "agent-alpha", &head, &[], &[])],
        check_runs: HashMap::from([(head, green_ci())]),
        ..Default::default()
    });
    let git = FakeGitWorkspace::new();
    let runtime = FakeRuntime::shutting_down_after(1);
    let heartbeat = Arc::new(RecordingHeartbeat::default());
    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git.clone(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        runtime.clone(),
        RecordingTelemetry::new(),
    )
    .with_heartbeat(heartbeat.clone());

    let summary = run(&mut runner, Mode::Continuous).await.unwrap();
    assert_eq!(summary.cycles_executed, 2);
    assert_eq!(summary.last_outcome, CycleOutcome::Shutdown);
    assert_eq!(heartbeat.snapshot().state, RunnerState::Draining);
    assert_eq!(git.refresh_config_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *runtime.sleeps.lock().unwrap(),
        [Duration::from_secs(
            runner.config().polling.interval_seconds
        )]
    );
    let state = github.0.lock().unwrap();
    assert_eq!(state.added_labels, [(95, vec![LABEL_NEEDS_REVIEW.into()])]);
    assert_eq!(state.check_runs_calls.len(), 3);
    assert_eq!(state.merge_pr_attempts, 0);
}

#[tokio::test]
async fn restart_respects_human_hold_then_resumes_owned_pr_before_peer_work() {
    let head = "b".repeat(40);
    let github = FakeGitHub::new(FakeGitHubState {
        issues: HashMap::from([(12, base_issue(12, &[], &[LABEL_NEEDS_HUMAN]))]),
        open_prs: vec![make_pr(95, 12, "agent-alpha", &head, &[], &[])],
        check_runs: HashMap::from([(head.clone(), green_ci())]),
        ..Default::default()
    });
    let author = || {
        make_runner(
            FabricaConfig::default(),
            github.clone(),
            FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
            FakeGitWorkspace::new(),
            FakeStageRunner::new(vec![]),
            FakeLocalChecks::new(vec![]),
            FakeRuntime::new(),
            RecordingTelemetry::new(),
        )
    };
    let blocked = run(&mut author(), Mode::Once).await.unwrap();
    assert_eq!(blocked.last_outcome, CycleOutcome::Idle);
    {
        let mut state = github.0.lock().unwrap();
        assert_eq!(state.added_labels, []);
        assert_eq!(state.pr_reviews_calls, 0);
        state.issues.get_mut(&12).unwrap().labels.clear();
        let peer = "c".repeat(40);
        state.open_prs.push(make_pr(
            96,
            13,
            "agent-beta",
            &peer,
            &[LABEL_NEEDS_REVIEW],
            &[],
        ));
        state.check_runs.insert(peer, green_ci());
    }
    let resumed = run(&mut author(), Mode::Once).await.unwrap();
    assert_eq!(
        resumed.last_outcome,
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 95,
            head_sha: head
        }
    );
    let state = github.0.lock().unwrap();
    assert_eq!(state.added_labels, [(95, vec![LABEL_NEEDS_REVIEW.into()])]);
    assert_eq!(state.submitted_reviews, []);
}

#[tokio::test]
async fn update_mode_samples_startup_baseline_and_exits_before_idle_sleep() {
    let before = "d".repeat(40);
    let after = "e".repeat(40);
    let git = FakeGitWorkspace::new();
    *git.origin_main_shas.lock().unwrap() =
        VecDeque::from([Ok(Some(before.clone())), Ok(Some(after.clone()))]);
    let runtime = FakeRuntime::shutting_down_after(1);
    let mut runner = make_runner(
        FabricaConfig::default(),
        FakeGitHub::new(FakeGitHubState::default()),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git.clone(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        runtime.clone(),
        RecordingTelemetry::new(),
    );
    let summary = run(&mut runner, Mode::UntilMainUpdate { baseline_sha: None })
        .await
        .unwrap();
    assert_eq!(summary.cycles_executed, 1);
    assert_eq!(
        summary.last_outcome,
        CycleOutcome::UpdateAvailable {
            baseline_sha: before,
            remote_sha: after
        }
    );
    assert_eq!(git.refresh_config_calls.load(Ordering::SeqCst), 1);
    assert!(runtime.sleeps.lock().unwrap().is_empty());
}
