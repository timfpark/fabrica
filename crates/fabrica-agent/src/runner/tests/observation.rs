use super::*;
use fabrica_core::agent::ObservationPort;
use fabrica_core::telemetry::sha256_hex;
use tokio::sync::watch;
use tokio::time::Instant;

const POLICY: &str = "version: 1\nreconciliation: {mode: observe}";

struct Clock {
    start: Instant,
    shutdown: watch::Receiver<bool>,
}

impl AgentRuntimePort for Clock {
    fn now_utc(&self) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH + self.start.elapsed()
    }
    fn is_shutdown(&self) -> bool {
        *self.shutdown.borrow()
    }
    fn sleep_or_shutdown(&self, duration: Duration) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let mut rx = self.shutdown.clone();
            tokio::select! {
                () = tokio::time::sleep(duration) => false,
                _ = rx.wait_for(|done| *done) => true,
            }
        })
    }
    fn claim_jitter_duration(&self) -> Duration {
        Duration::from_secs(1)
    }
}

struct StalledStage(watch::Sender<bool>);

impl StageRunnerPort for StalledStage {
    fn execute_stage<'a>(
        &'a self,
        _: &'a FabricaConfig,
        request: &'a StageRunRequest,
        _: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<StageRunResult, StageRunError>> {
        Box::pin(async move {
            assert_eq!(request.correlation.issue_number, Some(11));
            tokio::time::sleep(Duration::from_secs(600)).await;
            self.0.send_replace(true);
            Err(StageRunError::Cancelled)
        })
    }
}

#[derive(Default)]
struct Reads {
    calls: AtomicUsize,
    heads: Mutex<Vec<String>>,
    stale: AtomicBool,
    disabled: AtomicBool,
    race: bool,
    stall_policy: bool,
}

fn drafts() -> Vec<AgentPullRequest> {
    (2..=5)
        .map(|n| {
            let mut pr = make_pr(
                n,
                n + 20,
                "agent-alpha",
                &n.to_string().repeat(40),
                &["needs-review"],
                &[],
            );
            pr.is_draft = true;
            pr
        })
        .collect()
}

impl ObservationPort for Reads {
    fn retry_after(&self) -> Duration {
        Duration::ZERO
    }
    fn policy_revision<'a>(
        &'a self,
        _: &'a str,
        branch: &'a str,
    ) -> BoxFuture<'a, Result<String, AgentPortError>> {
        assert_eq!(branch, "main");
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            if self.stall_policy {
                std::future::pending::<()>().await;
            }
            Ok(sha256_hex(if self.disabled.load(Ordering::SeqCst) {
                b"off"
            } else {
                POLICY.as_bytes()
            }))
        })
    }

    fn open_page<'a>(
        &'a self,
        _: &'a str,
        _: u32,
    ) -> BoxFuture<'a, Result<Vec<AgentPullRequest>, AgentPortError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(drafts()) })
    }
    fn pull_request<'a>(
        &'a self,
        _: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<AgentPullRequest, AgentPortError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let mut pr = drafts().into_iter().find(|p| p.number == number).unwrap();
            if self.race && number == 3 {
                pr.head_sha = "2".repeat(40);
            }
            if number == 5 && self.stale.load(Ordering::SeqCst) {
                pr.head_sha = "a".repeat(40);
            }
            Ok(pr)
        })
    }
    fn checks<'a>(
        &'a self,
        _: &'a str,
        head: &'a str,
        kind: CiCheckKind,
    ) -> BoxFuture<'a, Result<Vec<CheckRunInfo>, AgentPortError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if kind == CiCheckKind::CommitStatus {
                return Ok(vec![]);
            }
            let count = {
                let mut heads = self.heads.lock().unwrap();
                heads.push(head.to_owned());
                heads.len()
            };
            if self.race && head.starts_with('5') {
                self.stale.store(true, Ordering::SeqCst);
            }
            match count {
                1 if !self.race => Err(AgentPortError::GitHub("read failed".into())),
                3 if !self.race => std::future::pending().await,
                _ => Ok(vec![make_check(
                    1,
                    "build",
                    "completed",
                    Some("success"),
                    None,
                )]),
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn idle_update_drains_a_hung_read_before_returning_the_update() {
    let reads = Arc::new(Reads {
        stall_policy: true,
        ..Default::default()
    });
    let mut runner = fixture(
        reads.clone(),
        Arc::new(RecordingHeartbeat::default()),
        RecordingTelemetry::new(),
    );
    runner.ports.github = FakeGitHub::new(FakeGitHubState::default());
    let git = FakeGitWorkspace::new();
    *git.refreshed_config_yaml.lock().unwrap() = Some(POLICY.into());
    let before = "a".repeat(40);
    let after = "b".repeat(40);
    *git.origin_main_shas.lock().unwrap() =
        VecDeque::from([Ok(Some(before.clone())), Ok(Some(after.clone()))]);
    runner.ports.git = git;
    let result = runner
        .run_until_main_update(Some(before.clone()))
        .await
        .unwrap();
    assert_eq!(result.cycles_executed, 2);
    assert_eq!(
        result.last_outcome,
        CycleOutcome::UpdateAvailable {
            baseline_sha: before,
            remote_sha: after
        }
    );
    assert_eq!(reads.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        Arc::strong_count(&reads),
        2,
        "only the test and supervisor retain the port"
    );
}

fn fixture(
    reads: Arc<Reads>,
    heartbeat: Arc<RecordingHeartbeat>,
    log: Arc<RecordingTelemetry>,
) -> IssueAgentRunner {
    let mut state = FakeGitHubState {
        open_prs: drafts(),
        ..Default::default()
    };
    state
        .issues
        .insert(11, base_issue(11, &["agent-alpha"], &[]));
    let git = FakeGitWorkspace::new();
    *git.refreshed_config_yaml.lock().unwrap() = Some(POLICY.into());
    let mut runner = make_runner(
        FabricaConfig::default(),
        FakeGitHub::new(state),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git,
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        log,
    )
    .with_observation(reads)
    .with_heartbeat(heartbeat);
    let (tx, shutdown) = watch::channel(false);
    runner.ports.runtime = Arc::new(Clock {
        start: Instant::now(),
        shutdown,
    });
    runner.ports.stage_runner = Arc::new(StalledStage(tx));
    runner
}

#[tokio::test(start_paused = true)]
async fn observes_during_ten_minute_stage_and_drains_after_errors_and_timeout() {
    let reads = Arc::new(Reads::default());
    let log = RecordingTelemetry::new();
    let heartbeat = Arc::new(RecordingHeartbeat::default());
    let mut runner = fixture(reads.clone(), heartbeat.clone(), log.clone());
    let summary = runner.run_loop().await.unwrap();
    assert_eq!(summary.last_outcome, CycleOutcome::Shutdown);
    assert_eq!(summary.cycles_executed, 1);
    let count = reads.calls.load(Ordering::SeqCst);
    assert!((20..=200).contains(&count));
    let records = log.events();
    assert!(
        records
            .iter()
            .any(|r| r.fields.get("reason") == Some(&json!("timeout")))
    );
    for number in 2..=5 {
        let result = records
            .iter()
            .rev()
            .find(|r| {
                r.event == events::RECONCILIATION_RESULT
                    && r.pr_number == Some(number)
                    && r.fields["action"] == "would_promote"
            })
            .unwrap();
        assert_eq!(result.issue_number, Some(number + 20));
        assert_eq!(
            result.issue_trace_id,
            Some(compute_issue_trace_id(&result.repo, number + 20))
        );
        assert!(result.stage.is_none());
        assert!(result.ts.timestamp() > 420);
        assert!(result.fields["requests"].as_u64().unwrap() >= 3);
    }
    assert!(
        heartbeat
            .snapshots
            .lock()
            .unwrap()
            .iter()
            .all(|s| s.pr_number.is_none() && s.issue_number.is_none_or(|i| i == 11))
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r.event == events::WORK_CLAIMED)
            .count(),
        1
    );
    tokio::time::advance(Duration::from_secs(600)).await;
    assert_eq!(reads.calls.load(Ordering::SeqCst), count);
}

#[tokio::test(start_paused = true)]
async fn once_skips_observation_and_changed_policy_suspends_it() {
    let reads = Arc::new(Reads::default());
    let make = || {
        fixture(
            reads.clone(),
            Arc::new(RecordingHeartbeat::default()),
            RecordingTelemetry::new(),
        )
    };
    make().run_once().await.unwrap();
    assert_eq!(reads.calls.load(Ordering::SeqCst), 0);
    reads.disabled.store(true, Ordering::SeqCst);
    make().run_loop().await.unwrap();
    assert_eq!(reads.calls.load(Ordering::SeqCst), 1);
    assert_eq!(reads.heads.lock().unwrap().len(), 0);
}

#[tokio::test(start_paused = true)]
async fn observation_respects_required_contexts_without_changing_foreground_history() {
    let log = RecordingTelemetry::new();
    let mut runner = fixture(
        Arc::new(Reads {
            race: true,
            ..Default::default()
        }),
        Arc::new(RecordingHeartbeat::default()),
        log.clone(),
    );
    runner.refresh_config_from_origin_main().await.unwrap();
    runner
        .config
        .reconciliation
        .required_names
        .insert("integration".into());
    runner.seed_observation(&drafts());
    let mut workers = tokio::task::JoinSet::new();
    runner.start_observation(Some(&mut workers), None, None);
    tokio::time::sleep(Duration::from_secs(5)).await;
    runner.drain_observation(workers).await;
    assert!(log.events().iter().any(|r| r.pr_number == Some(2)
        && r.fields.get("action") == Some(&json!("wait"))
        && r.fields["reason"] == "ci"));
    assert!(runner.observed_ci.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn reservation_is_by_pr_and_issue_not_head_and_rechecks_after_ci() {
    let reads = Arc::new(Reads {
        race: true,
        ..Default::default()
    });
    let log = RecordingTelemetry::new();
    let mut runner = fixture(
        reads.clone(),
        Arc::new(RecordingHeartbeat::default()),
        log.clone(),
    );
    runner.refresh_config_from_origin_main().await.unwrap();
    let prs = drafts();
    runner.seed_observation(&prs);
    let mut workers = tokio::task::JoinSet::new();
    runner.start_observation(Some(&mut workers), Some(24), Some(&prs[0]));
    tokio::time::sleep(Duration::from_secs(35)).await;
    runner.drain_observation(workers).await;
    let records = log.events();
    let reason = |number| {
        records
            .iter()
            .find(|r| r.event == events::RECONCILIATION_RESULT && r.pr_number == Some(number))
            .unwrap()
            .fields["reason"]
            .clone()
    };
    assert_eq!(reason(2), "foreground_pr");
    assert_eq!(reason(3), "ci_passed");
    assert_eq!(reason(4), "unrelated_not_verified");
    assert_eq!(reason(5), "stale_pr");
    assert_eq!(
        reads.heads.lock().unwrap().as_slice(),
        ["2".repeat(40), "5".repeat(40)]
    );

    let mut next = drafts();
    next[2].closing_issues = Some(vec![25]);
    runner.seed_observation(&next[..3]);
    runner.get_ci_checks(&prs[0].head_sha).await.unwrap();
    let mut workers = tokio::task::JoinSet::new();
    runner.start_observation(Some(&mut workers), None, None);
    tokio::time::sleep(Duration::from_secs(60)).await;
    runner.drain_observation(workers).await;
    assert_eq!(reads.heads.lock().unwrap().len(), 2);
    assert!(
        log.events().iter().any(|r| r.pr_number == Some(4)
            && r.fields.get("reason") == Some(&json!("ambiguous_linkage")))
    );
    assert_eq!(
        log.events()
            .iter()
            .filter(|r| r.fields.get("reason") == Some(&json!("missing_ci_policy")))
            .count(),
        2
    );
}
