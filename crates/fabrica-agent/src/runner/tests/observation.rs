use super::*;
use fabrica_core::agent::{DraftEvent, DraftEventKind, ObservationPort, PromotionSnapshot};
use fabrica_core::telemetry::sha256_hex;
use std::fmt::Write;
use tokio::sync::watch;
use tokio::time::Instant;

const POLICY: &str = "version: 1\nreconciliation: {mode: observe}";
const ENABLED: &str =
    "version: 1\nreconciliation: {mode: enabled, ci: [{kind: check_run, name: build}]}";

struct StalledStage {
    shutdown: watch::Sender<bool>,
    calls: AtomicUsize,
    worktrees: Arc<AtomicUsize>,
}

impl StageRunnerPort for StalledStage {
    fn execute_stage<'a>(
        &'a self,
        _: &'a FabricaConfig,
        request: &'a StageRunRequest,
        _: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<StageRunResult, StageRunError>> {
        Box::pin(async move {
            assert_eq!(request.correlation.issue_number, Some(11));
            assert_eq!(self.calls.fetch_add(1, Ordering::SeqCst), 0);
            assert_eq!(self.worktrees.load(Ordering::SeqCst), 1);
            tokio::time::sleep(Duration::from_secs(600)).await;
            assert_eq!(self.worktrees.load(Ordering::SeqCst), 1);
            self.shutdown.send_replace(true);
            Err(StageRunError::Cancelled)
        })
    }
}

#[derive(Default)]
pub(super) struct Reads {
    pub(super) calls: AtomicUsize,
    heads: Mutex<Vec<String>>,
    stale: AtomicBool,
    disabled: AtomicBool,
    race: bool,
    stall_policy: bool,
    scenario: Option<&'static str>,
    start: Option<Instant>,
    writes: AtomicUsize,
    ready: Mutex<BTreeMap<u64, DateTime<Utc>>>,
    fences: AtomicUsize,
    throttled_until: Mutex<Option<Instant>>,
}

impl Reads {
    pub(super) fn stalled() -> Arc<Self> {
        Arc::new(Self {
            stall_policy: true,
            ..Default::default()
        })
    }

    fn policy(&self) -> &'static str {
        if self.scenario.is_some() {
            ENABLED
        } else {
            POLICY
        }
    }

    fn pr(&self, number: u64) -> AgentPullRequest {
        let mut pr = drafts().into_iter().find(|p| p.number == number).unwrap();
        if self.scenario.is_some() {
            let issue = number + 20;
            let repo = if self.scenario == Some("unsupported") {
                "example-org/unsupported-promotion"
            } else {
                "example-org/example-repo"
            };
            let trace = compute_issue_trace_id(repo, issue);
            if self.scenario != Some("no_trace") {
                write!(pr.body, "\n<!-- fabrica:trace v=1 issue={issue} trace_id={trace} claimed_at=2026-12-13T10:00:00Z -->").unwrap();
            }
            pr.is_draft = !self.ready.lock().unwrap().contains_key(&number);
        }
        pr
    }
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
    fn has_promotion_budget(&self) -> bool {
        self.scenario != Some("low_quota")
    }
    fn retry_after(&self) -> Duration {
        self.throttled_until
            .lock()
            .unwrap()
            .map_or(Duration::ZERO, |at| {
                at.saturating_duration_since(Instant::now())
            })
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
            if self.scenario == Some("throttled") {
                let mut until = self.throttled_until.lock().unwrap();
                if until.is_none() {
                    *until = Some(Instant::now() + Duration::from_secs(150));
                    return Err(AgentPortError::GitHub("retry later".into()));
                }
            }
            Ok(sha256_hex(if self.disabled.load(Ordering::SeqCst) {
                b"off"
            } else {
                self.policy().as_bytes()
            }))
        })
    }

    fn open_page<'a>(
        &'a self,
        _: &'a str,
        _: u32,
    ) -> BoxFuture<'a, Result<Vec<AgentPullRequest>, AgentPortError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Ok(if self.scenario.is_some() {
                vec![self.pr(2)]
            } else {
                drafts()
            })
        })
    }
    fn pull_request<'a>(
        &'a self,
        _: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<AgentPullRequest, AgentPortError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let mut pr = self.pr(number);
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
        mode: CiReadMode,
    ) -> BoxFuture<'a, Result<Vec<CheckRunInfo>, AgentPortError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if kind == CiCheckKind::CommitStatus {
                return Ok(vec![]);
            }
            if let Some(scenario) = self.scenario {
                if scenario == "policy_change" && mode == CiReadMode::RequireComplete {
                    self.disabled.store(true, Ordering::SeqCst);
                }
                if (scenario == "missing" && mode == CiReadMode::RequireComplete)
                    || (scenario == "vanished" && self.writes.load(Ordering::SeqCst) > 0)
                {
                    return Ok(vec![]);
                }
                let green = self.start.unwrap().elapsed() >= Duration::from_secs(32);
                let mut check = make_check(1, "build", "completed", Some("success"), None);
                check.completed_at = Some(DateTime::UNIX_EPOCH + Duration::from_secs(32));
                return Ok(if green { vec![check] } else { vec![] });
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

    fn promotion_snapshot<'a>(
        &'a self,
        _: &'a str,
        number: u64,
        _: Option<u64>,
    ) -> BoxFuture<'a, Result<PromotionSnapshot, AgentPortError>> {
        Box::pin(async move {
            self.fences.fetch_add(1, Ordering::SeqCst);
            let mut pr = self.pr(number);
            pr.closing_issues = Some(vec![number + 20]);
            let mut history = vec![DraftEvent {
                id: "queue".into(),
                actor: "agent-alpha".into(),
                kind: DraftEventKind::Queued,
                at: DateTime::UNIX_EPOCH,
            }];
            if self.scenario == Some("human") {
                history.push(DraftEvent {
                    id: "conversion".into(),
                    actor: "maintainer".into(),
                    kind: DraftEventKind::Draft,
                    at: DateTime::UNIX_EPOCH,
                });
            }
            if let Some(&at) = self.ready.lock().unwrap().get(&number) {
                history.push(DraftEvent {
                    id: "ready".into(),
                    actor: "agent-alpha".into(),
                    kind: DraftEventKind::Ready,
                    at,
                });
            }
            match self.scenario.unwrap() {
                "head" => pr.head_sha = "f".repeat(40),
                "race" if !pr.is_draft => pr.head_sha = "f".repeat(40),
                "hold" => pr.labels.push("needs-human".into()),
                "author" => pr.author = Some("other".into()),
                "base" => pr.base_ref = "other".into(),
                "link" => pr.closing_issues = Some(vec![23]),
                "stall" => return std::future::pending().await,
                _ => {}
            }
            let base_moved = self.scenario == Some("base_race") && !pr.is_draft;
            let merge_state = if self.scenario == Some("behind") {
                "behind"
            } else {
                "clean"
            };
            Ok(PromotionSnapshot {
                detail: fabrica_core::convergence::AgentPullRequestDetail {
                    base_sha: if base_moved { "c" } else { "b" }.repeat(40),
                    pr,
                    mergeable: Some(self.scenario != Some("conflict")),
                    mergeable_state: Some(merge_state.into()),
                    review_decision: matches!(
                        self.scenario,
                        Some("prior_head_request" | "current_head_request")
                    )
                    .then(|| "CHANGES_REQUESTED".into()),
                    head_pusher: None,
                    created_at: None,
                },
                default_branch: "main".into(),
                base_sha: if base_moved { "c" } else { "b" }.repeat(40),
                issue_open: true,
                issue_labels: if self.scenario == Some("issue_hold") {
                    vec!["needs-clarification".into()]
                } else {
                    vec![]
                },
                assignees: if self.scenario == Some("unowned") {
                    vec![]
                } else {
                    vec!["agent-alpha".into()]
                },
                backlog_owner: None,
                delivery_pending: self.scenario == Some("delivery"),
                blocking_review: matches!(self.scenario, Some("blocking" | "current_head_request")),
                history,
            })
        })
    }

    fn promote<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<DraftTransitionOutcome, AgentPortError>> {
        Box::pin(async move {
            let prior = self.writes.fetch_add(1, Ordering::SeqCst);
            if self.scenario == Some("panic") && prior == 0 {
                assert_eq!(id, "PR_2");
                panic!("lost worker during Ready");
            }
            let number = match (self.scenario, id) {
                (Some("panic" | "slow"), "PR_3") => 3,
                (_, "PR_2") => 2,
                _ => panic!("unexpected Ready target {id}"),
            };
            if self.scenario == Some("unsupported") {
                return Ok(DraftTransitionOutcome::UnsupportedPlan {
                    details: "upgrade".into(),
                });
            }
            if self.scenario == Some("ambiguous") {
                return Err(AgentPortError::GitHub("dropped".into()));
            }
            if self.scenario == Some("slow") {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            self.ready
                .lock()
                .unwrap()
                .insert(number, DateTime::UNIX_EPOCH + self.start.unwrap().elapsed());
            if self.scenario == Some("lost_response") {
                return Err(AgentPortError::GitHub("dropped".into()));
            }
            Ok(DraftTransitionOutcome::Changed)
        })
    }
}

#[tokio::test(start_paused = true)]
async fn failed_worker_quarantines_only_the_dispatched_intent() {
    let (mut runner, reads, log) = enabled_fixture("panic");
    runner.refresh_config_from_origin_main().await.unwrap();
    for _ in 0..2 {
        runner.seed_observation(&[reads.pr(2), reads.pr(3)]);
        let mut workers = tokio::task::JoinSet::new();
        runner.start_observation(Some(&mut workers), None, None);
        tokio::time::sleep(Duration::from_secs(70)).await;
        runner.drain_observation(workers).await;
    }
    let records = log.events();
    assert_eq!(
        records
            .iter()
            .filter(|r| r.fields.get("reason") == Some(&json!("worker_failed")))
            .count(),
        1
    );
    assert!(
        records.iter().any(|r| r.pr_number == Some(2)
            && r.fields.get("reason") == Some(&json!("already_dispatched")))
    );
    assert!(
        records
            .iter()
            .any(|r| r.pr_number == Some(3) && r.event == events::PR_DRAFT_STATE_CHANGED)
    );
    assert_eq!(reads.writes.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn throttle_defers_all_optional_requests_then_restart_reads_ready_without_replay() {
    let (mut runner, reads, log) = enabled_fixture("throttled");
    let (result, ()) = tokio::join!(runner.run_loop(), async {
        tokio::time::sleep(Duration::from_secs(150)).await;
        assert_eq!(reads.calls.load(Ordering::SeqCst), 1);
        assert_eq!(reads.writes.load(Ordering::SeqCst), 0);
    });
    assert_eq!(result.unwrap().last_outcome, CycleOutcome::Shutdown);
    assert!(log.events().iter().any(
        |r| r.fields.get("rate_delay_ms") == Some(&json!(150_000)) && r.fields["requests"] == 1
    ));
    assert_eq!(reads.writes.load(Ordering::SeqCst), 1);
    let calls = reads.calls.load(Ordering::SeqCst);
    let restarted_log = RecordingTelemetry::new();
    let mut restarted = fixture(reads.clone(), Arc::default(), restarted_log.clone());
    restarted.run_loop().await.unwrap();
    assert!(reads.calls.load(Ordering::SeqCst) > calls);
    assert_eq!(reads.writes.load(Ordering::SeqCst), 1);
    assert!(
        restarted_log
            .events()
            .iter()
            .any(|r| r.pr_number == Some(2) && r.fields.get("reason") == Some(&json!("peer")))
    );
}

#[tokio::test(start_paused = true)]
async fn idle_update_drains_a_hung_read_before_returning_the_update() {
    let reads = Reads::stalled();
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
        open_prs: if reads.scenario.is_some() {
            vec![reads.pr(2)]
        } else {
            drafts()
        },
        ..Default::default()
    };
    state
        .issues
        .insert(11, base_issue(11, &["agent-alpha"], &[]));
    let git = FakeGitWorkspace::new();
    *git.refreshed_config_yaml.lock().unwrap() = Some(reads.policy().into());
    let worktrees = git.live_worktrees.clone();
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
    runner.ports.stage_runner = Arc::new(StalledStage {
        shutdown: tx,
        calls: AtomicUsize::default(),
        worktrees,
    });
    runner
}

fn enabled_fixture(
    scenario: &'static str,
) -> (IssueAgentRunner, Arc<Reads>, Arc<RecordingTelemetry>) {
    let reads = Arc::new(Reads {
        scenario: Some(scenario),
        start: Some(Instant::now()),
        ..Default::default()
    });
    let log = RecordingTelemetry::new();
    let runner = fixture(
        reads.clone(),
        Arc::new(RecordingHeartbeat::default()),
        log.clone(),
    );
    (runner, reads, log)
}

#[tokio::test(start_paused = true)]
async fn ready_within_one_minute_during_unrelated_ten_minute_stage() {
    for scenario in ["success", "lost_response", "prior_head_request"] {
        let (mut runner, reads, log) = enabled_fixture(scenario);
        let summary = runner.run_loop().await.unwrap();
        assert_eq!(summary.cycles_executed, 1);
        assert_eq!(summary.last_outcome, CycleOutcome::Shutdown);
        assert_eq!(reads.start.unwrap().elapsed().as_secs(), 600);
        assert_eq!(reads.writes.load(Ordering::SeqCst), 1, "{scenario}");
        assert_eq!(reads.fences.load(Ordering::SeqCst), 2);
        assert!(is_peer_pr_candidate_for_tier2(&reads.pr(2), "agent-beta"));
        let records = log.events();
        let changes: Vec<_> = records
            .iter()
            .filter(|r| r.event == events::PR_DRAFT_STATE_CHANGED)
            .collect();
        assert_eq!(changes.len(), 1);
        let change = changes[0];
        assert_eq!(change.pr_number, Some(2));
        assert_eq!(change.issue_number, Some(22));
        assert_eq!(change.head_sha, Some("2".repeat(40)));
        assert_eq!(change.agent, "agent-alpha");
        assert!(change.stage.is_none());
        assert!((32..=92).contains(&change.ts.timestamp()));
        assert_eq!(
            change.fields["ci_to_ready_ms"],
            (change.ts.timestamp_millis() - 32000)
        );
        assert_eq!(
            records
                .iter()
                .filter(|r| r.event == events::WORK_CLAIMED)
                .count(),
            1
        );
    }
}

#[tokio::test(start_paused = true)]
async fn enabled_promotion_fails_closed_on_live_ineligibility_and_ambiguous_writes() {
    for scenario in [
        "hold",
        "issue_hold",
        "head",
        "base",
        "link",
        "author",
        "conflict",
        "behind",
        "missing",
        "human",
        "no_trace",
        "low_quota",
        "policy_change",
        "vanished",
        "unowned",
        "delivery",
        "blocking",
        "current_head_request",
        "race",
        "base_race",
        "ambiguous",
        "unsupported",
    ] {
        let (mut runner, reads, log) = enabled_fixture(scenario);
        if scenario == "unsupported" {
            runner.ctx.repo = "example-org/unsupported-promotion".into();
        }
        runner.run_loop().await.unwrap();
        let expected = usize::from(matches!(
            scenario,
            "race" | "base_race" | "ambiguous" | "unsupported" | "vanished"
        ));
        assert_eq!(reads.writes.load(Ordering::SeqCst), expected, "{scenario}");
        if scenario == "base_race" {
            assert!(log.events().iter().any(|r| {
                r.pr_number == Some(2) && r.fields.get("reason") == Some(&json!("promotion_race"))
            }));
        }
        assert!(
            !log.events()
                .iter()
                .any(|r| r.event == events::PR_DRAFT_STATE_CHANGED),
            "{scenario}"
        );
        if scenario == "unsupported" {
            assert_eq!(
                log.events()
                    .iter()
                    .filter(|r| r.event == events::PR_DRAFT_UNSUPPORTED)
                    .count(),
                1
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn foreground_reservation_waits_for_readback_and_prevents_new_writes() {
    for delay in [0, 2] {
        let (mut runner, reads, _) = enabled_fixture("slow");
        runner.refresh_config_from_origin_main().await.unwrap();
        tokio::time::sleep(Duration::from_mins(1)).await;
        runner.seed_observation(&[reads.pr(2), reads.pr(3)]);
        let mut workers = tokio::task::JoinSet::new();
        runner.start_observation(Some(&mut workers), None, None);
        tokio::time::sleep(Duration::from_secs(delay)).await;
        runner.reserve_published_pr(2).await;
        let expected = usize::from(delay == 2);
        assert_eq!(reads.ready.lock().unwrap().contains_key(&2), expected == 1);
        if expected == 1 {
            assert!(reads.fences.load(Ordering::SeqCst) >= 2);
        }
        tokio::time::sleep(Duration::from_secs(35)).await;
        runner.drain_observation(workers).await;
        assert_eq!(reads.fences.load(Ordering::SeqCst), (expected + 1) * 2);
        assert_eq!(reads.writes.load(Ordering::SeqCst), expected + 1);
        assert!((32..=92).contains(&reads.ready.lock().unwrap()[&3].timestamp()));
    }
}

#[tokio::test(start_paused = true)]
async fn rollback_cancels_a_pending_write_and_foreground_resumes_the_same_draft() {
    let (mut runner, reads, log) = enabled_fixture("policy_change");
    runner.refresh_config_from_origin_main().await.unwrap();
    let pr = reads.pr(2);
    runner.seed_observation(std::slice::from_ref(&pr));
    let mut workers = tokio::task::JoinSet::new();
    runner.start_observation(Some(&mut workers), Some(11), None);
    tokio::time::sleep(Duration::from_secs(70)).await;
    runner.drain_observation(workers).await;
    assert!(log.events().iter().any(
        |r| r.pr_number == Some(2) && r.fields.get("reason") == Some(&json!("policy_changed"))
    ));
    assert_eq!(reads.writes.load(Ordering::SeqCst), 0);

    let git = FakeGitWorkspace::new();
    *git.refreshed_config_yaml.lock().unwrap() = Some(ENABLED.replace("enabled", "off"));
    runner.ports.git = git;
    let github = FakeGitHub::new(FakeGitHubState {
        issues: HashMap::from([(22, base_issue(22, &["agent-alpha"], &[]))]),
        check_runs: HashMap::from([(
            pr.head_sha.clone(),
            vec![make_check(1, "build", "completed", Some("success"), None)],
        )]),
        open_prs: vec![pr],
        ..Default::default()
    });
    runner.ports.github = github.clone();
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(github.0.lock().unwrap().draft_transitions, [(2, false)]);
    assert_eq!(reads.writes.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn enabled_once_uses_the_same_live_fence_and_never_replays_ready() {
    for scenario in [
        "success",
        "human",
        "prior_head_request",
        "current_head_request",
    ] {
        let (mut runner, reads, log) = enabled_fixture(scenario);
        let pr = reads.pr(2);
        let mut state = FakeGitHubState {
            open_prs: vec![pr.clone()],
            ..Default::default()
        };
        state
            .issues
            .insert(22, base_issue(22, &["agent-alpha"], &[]));
        state.check_runs.insert(
            pr.head_sha,
            vec![make_check(1, "build", "completed", Some("success"), None)],
        );
        let github = FakeGitHub::new(state);
        runner.ports.github = github.clone();
        for _ in 0..2 {
            assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
        }
        let expected = usize::from(matches!(scenario, "success" | "prior_head_request"));
        assert_eq!(reads.writes.load(Ordering::SeqCst), expected, "{scenario}");
        assert_eq!(
            is_peer_pr_candidate_for_tier2(&reads.pr(2), "agent-beta"),
            expected == 1
        );
        assert_eq!(github.0.lock().unwrap().draft_transitions, []);
        assert_eq!(
            log.events()
                .iter()
                .filter(|r| r.event == events::PR_DRAFT_STATE_CHANGED)
                .count(),
            expected
        );
    }
}

#[tokio::test(start_paused = true)]
async fn enabled_worker_excludes_foreground_pr_and_drains_only_admitted_writes() {
    for scenario in ["busy", "slow", "stall", "off"] {
        let (mut runner, reads, _) = enabled_fixture(scenario);
        runner.refresh_config_from_origin_main().await.unwrap();
        if scenario == "off" {
            runner.config.reconciliation.mode = fabrica_core::config::ReconciliationMode::Off;
        }
        let mut pr = reads.pr(2);
        runner.seed_observation(&[pr.clone()]);
        pr.head_sha = "b".repeat(40);
        let mut workers = tokio::task::JoinSet::new();
        runner.start_observation(
            Some(&mut workers),
            None,
            (scenario == "busy").then_some(&pr),
        );
        tokio::time::sleep(Duration::from_secs(62)).await;
        runner.drain_observation(workers).await;
        assert_eq!(
            reads.writes.load(Ordering::SeqCst),
            usize::from(scenario == "slow")
        );
        assert_eq!(
            reads.ready.lock().unwrap().contains_key(&2),
            scenario == "slow"
        );
        if scenario == "off" {
            assert_eq!(reads.calls.load(Ordering::SeqCst), 0);
        }
    }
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
