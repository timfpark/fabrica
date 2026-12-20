use super::*;
use crate::runtime::SystemAgentRuntime;
use fabrica_core::webhook::{GitHubWakeup, Wakeup, WakeupKind, WakeupPort};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep, sleep_until};

struct Hints(mpsc::UnboundedReceiver<Wakeup>);

impl WakeupPort for Hints {
    fn discard_pending(&mut self) {
        while self.0.try_recv().is_ok() {}
    }

    fn next(&mut self) -> BoxFuture<'_, Option<Wakeup>> {
        Box::pin(self.0.recv())
    }
}

fn hint(repo: &str, kind: WakeupKind) -> Wakeup {
    Wakeup::Hint(
        GitHubWakeup::new(repo.into(), kind, std::num::NonZeroU64::new(11), None, None).unwrap(),
    )
}

fn idle_runner(
    github: Arc<FakeGitHub>,
    backlog: Arc<FakeBacklog>,
    git: Arc<FakeGitWorkspace>,
) -> (
    IssueAgentRunner,
    mpsc::UnboundedSender<Wakeup>,
    watch::Sender<bool>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (shutdown, stop) = watch::channel(false);
    let mut runner = make_runner(
        FabricaConfig::default(),
        github,
        backlog,
        git,
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    )
    .with_wakeups(Box::new(Hints(rx)));
    runner.ports.runtime = Arc::new(SystemAgentRuntime::new(stop));
    (runner, tx, shutdown)
}

#[tokio::test(start_paused = true)]
async fn wakeup_reloads_and_rechecks_live_eligibility_without_moving_the_deadline() {
    for kind in [WakeupKind::Discovery, WakeupKind::Ci] {
        let github = FakeGitHub::new(FakeGitHubState::default());
        let git = FakeGitWorkspace::new();
        let backlog = FakeBacklog::with_scans(
            vec![
                BacklogScanSnapshot::default(),
                BacklogScanSnapshot {
                    eligible_items: [11, 12]
                        .map(|issue_number| EligibleBacklogItem {
                            issue_number,
                            subsystems: vec![],
                        })
                        .into(),
                    ..Default::default()
                },
            ],
            vec![],
        );
        let (mut runner, tx, shutdown) = idle_runner(github.clone(), backlog.clone(), git.clone());
        let repo = runner.ctx.repo.clone();
        tx.send(hint(&repo, kind)).unwrap(); // Buffered before this wait.
        let drive = async {
            sleep(Duration::from_secs(3)).await;
            tx.send(hint("another/repo", kind)).unwrap();
            sleep(Duration::from_secs(7)).await;
            assert_eq!(git.refresh_config_calls.load(Ordering::SeqCst), 1);
            github.0.lock().unwrap().issues = HashMap::from([
                (11, base_issue(11, &["someone-else"], &[])),
                (12, base_issue(12, &[], &[LABEL_NEEDS_HUMAN])),
            ]);
            *git.refreshed_config_yaml.lock().unwrap() =
                Some("version: 1\npolling: {interval_seconds: 90}".into());
            for _ in 0..10 {
                tx.send(hint(&repo, kind)).unwrap();
            }
            sleep(Duration::from_secs(3)).await;
            assert_eq!(backlog.recorded_dependency_sources.lock().unwrap().len(), 2);
            tx.send(Wakeup::Refresh).unwrap();
            sleep(Duration::from_secs(46)).await;
            assert_eq!(git.refresh_config_calls.load(Ordering::SeqCst), 2);
            sleep(Duration::from_secs(2)).await;
            assert_eq!(git.refresh_config_calls.load(Ordering::SeqCst), 3);
            tx.send(Wakeup::Refresh).unwrap();
            sleep(Duration::from_secs(3)).await;
            shutdown.send(true).unwrap();
        };
        let (summary, ()) = tokio::join!(runner.run_loop(), drive);
        assert_eq!(summary.unwrap().cycles_executed, 3);
        assert_eq!(runner.config.polling.interval_seconds, 90);
        assert!(backlog.recorded_mutations.lock().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn failed_early_discovery_spends_the_refresh_and_preserves_update_checks() {
    let github = FakeGitHub::new(FakeGitHubState::default());
    let git = FakeGitWorkspace::new();
    let (mut runner, tx, _shutdown) = idle_runner(
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git.clone(),
    );
    let start = tokio::time::Instant::now();
    let drive = async {
        sleep(Duration::from_secs(5)).await;
        github.0.lock().unwrap().list_pr_error = Some("temporary read failure".into());
        tx.send(Wakeup::Refresh).unwrap();
        sleep(Duration::from_secs(3)).await;
        assert!(github.0.lock().unwrap().list_pr_error.is_none());
        tx.send(Wakeup::Refresh).unwrap();
        git.origin_main_shas
            .lock()
            .unwrap()
            .push_back(Ok(Some("b".repeat(40))));
        drop(tx);
    };
    let (summary, ()) = tokio::join!(runner.run_until_main_update(Some("a".repeat(40))), drive);
    let summary = summary.unwrap();
    assert_eq!(summary.cycles_executed, 3);
    assert!(matches!(
        summary.last_outcome,
        CycleOutcome::UpdateAvailable { .. }
    ));
    assert_eq!(start.elapsed(), Duration::from_secs(60));
}

#[tokio::test(start_paused = true)]
async fn failed_early_review_queue_reads_wait_for_the_original_deadline() {
    for author in ["agent-alpha", "agent-beta"] {
        let github = FakeGitHub::new(FakeGitHubState::default());
        let git = FakeGitWorkspace::new();
        let (mut runner, tx, shutdown) = idle_runner(
            github.clone(),
            FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
            git.clone(),
        );
        let telemetry = RecordingTelemetry::new();
        runner.ports.telemetry = telemetry.clone();
        let repo = runner.ctx.repo.clone();
        let drive = async {
            sleep(Duration::from_secs(5)).await;
            {
                let mut state = github.0.lock().unwrap();
                let head = "a".repeat(40);
                state.issues.insert(12, base_issue(12, &[], &[]));
                state
                    .open_prs
                    .push(make_pr(95, 12, author, &head, &[LABEL_NEEDS_REVIEW], &[]));
                state.check_runs.insert(head.clone(), green_ci());
                // Peer quorum requires a live head read before removing the label.
                state.pr_reviews.insert(
                    95,
                    vec![PrReview {
                        id: 1,
                        author: "agent-gamma".into(),
                        author_association: AuthorAssociation::Member,
                        state: "APPROVED".into(),
                        commit_id: Some(head),
                        body: String::new(),
                        submitted_at: None,
                    }],
                );
                state
                    .get_pr_errors
                    .push_back(Some("temporary read failure".into()));
            }
            tx.send(hint(&repo, WakeupKind::Ci)).unwrap();
            sleep(Duration::from_secs(3)).await;
            assert!(github.0.lock().unwrap().get_pr_errors.is_empty());
            assert_eq!(
                telemetry
                    .events()
                    .iter()
                    .filter(|e| e.event == "wakeup.discovery_failed")
                    .count(),
                1
            );
            assert_eq!(github.0.lock().unwrap().removed_labels, []);
            tx.send(Wakeup::Refresh).unwrap();
            sleep(Duration::from_secs(51)).await;
            assert_eq!(git.refresh_config_calls.load(Ordering::SeqCst), 2);
            sleep(Duration::from_secs(2)).await;
            shutdown.send_replace(true);
        };
        let (summary, ()) = tokio::join!(runner.run_loop(), drive);
        assert_eq!(summary.unwrap().cycles_executed, 3);
        assert_eq!(
            github.0.lock().unwrap().removed_labels.len(),
            usize::from(author == "agent-beta")
        );
    }
}

#[tokio::test(start_paused = true)]
async fn slow_early_read_finishes_before_overdue_poll_without_replaying_busy_hints() {
    let github = FakeGitHub::new(FakeGitHubState::default());
    let git = FakeGitWorkspace::new();
    let (mut runner, tx, shutdown) = idle_runner(
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git.clone(),
    );
    let drive = async {
        sleep(Duration::from_secs(55)).await;
        github.0.lock().unwrap().list_pr_delay = Some(Duration::from_secs(10));
        tx.send(Wakeup::Refresh).unwrap();
        sleep(Duration::from_secs(6)).await;
        assert_eq!(git.refresh_config_calls.load(Ordering::SeqCst), 2);
        tx.send(Wakeup::Refresh).unwrap();
        sleep(Duration::from_secs(9)).await;
        assert_eq!(git.refresh_config_calls.load(Ordering::SeqCst), 3);
        sleep(Duration::from_secs(48)).await;
        tx.send(Wakeup::Refresh).unwrap();
        sleep(Duration::from_secs(3)).await;
        shutdown.send(true).unwrap();
    };
    let (summary, ()) = tokio::join!(runner.run_loop(), drive);
    assert_eq!(summary.unwrap().cycles_executed, 4);
}

#[tokio::test(start_paused = true)]
async fn fresh_discovery_advances_unrelated_owned_pr_and_reselects_once_when_overdue() {
    let github = FakeGitHub::new(FakeGitHubState::default());
    let (mut runner, tx, shutdown) = idle_runner(
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        FakeGitWorkspace::new(),
    );
    let repo = runner.ctx.repo.clone();
    let drive = async {
        sleep(Duration::from_secs(55)).await;
        {
            let mut state = github.0.lock().unwrap();
            let head = "a".repeat(40);
            state.list_pr_delay = Some(Duration::from_secs(10));
            state
                .open_prs
                .push(make_pr(95, 12, "agent-alpha", &head, &[], &[]));
            state
                .issues
                .insert(12, base_issue(12, &["agent-alpha"], &[]));
            state.check_runs.insert(head, green_ci());
        }
        tx.send(hint(&repo, WakeupKind::Discovery)).unwrap();
        sleep(Duration::from_secs(15)).await;
        shutdown.send_replace(true);
    };
    let (summary, ()) = tokio::join!(runner.run_loop(), drive);
    assert_eq!(
        github.0.lock().unwrap().added_labels,
        [(95, vec![LABEL_NEEDS_REVIEW.into()])]
    );
    assert_eq!(summary.unwrap().cycles_executed, 3);
}

#[tokio::test(start_paused = true)]
async fn unavailable_candidate_on_an_early_poll_waits_for_normal_discovery() {
    let backlog = FakeBacklog::with_scans(
        vec![
            BacklogScanSnapshot::default(),
            BacklogScanSnapshot {
                eligible_items: vec![EligibleBacklogItem {
                    issue_number: 11,
                    subsystems: vec![],
                }],
                ..Default::default()
            },
            BacklogScanSnapshot::default(),
        ],
        vec![],
    );
    let (mut runner, tx, shutdown) = idle_runner(
        FakeGitHub::new(FakeGitHubState::default()),
        backlog.clone(),
        FakeGitWorkspace::new(),
    );
    let drive = async {
        sleep(Duration::from_secs(5)).await;
        tx.send(Wakeup::Refresh).unwrap();
        sleep(Duration::from_secs(56)).await;
        shutdown.send_replace(true);
    };
    let (summary, ()) = tokio::join!(runner.run_loop(), drive);
    assert_eq!(summary.unwrap().cycles_executed, 3);
    assert!(backlog.recorded_mutations.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn stopped_stream_keeps_polling_and_shutdown_beats_a_ready_hint() {
    for close in [false, true] {
        let git = FakeGitWorkspace::new();
        let (mut runner, tx, shutdown) = idle_runner(
            FakeGitHub::new(FakeGitHubState::default()),
            FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
            git.clone(),
        );
        let drive = async {
            sleep(Duration::from_secs(1)).await;
            if close {
                drop(tx);
                sleep(Duration::from_secs(60)).await;
            } else {
                tx.send(Wakeup::Refresh).unwrap();
            }
            shutdown.send(true).unwrap();
        };
        let (summary, ()) = tokio::join!(runner.run_loop(), drive);
        assert_eq!(summary.unwrap().last_outcome, CycleOutcome::Shutdown);
        assert_eq!(
            git.refresh_config_calls.load(Ordering::SeqCst),
            if close { 2 } else { 1 }
        );
    }
}

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn head_hint(repo: &str, kind: WakeupKind, pr: Option<u64>, sha: &str) -> Wakeup {
    Wakeup::Hint(
        GitHubWakeup::new(
            repo.into(),
            kind,
            None,
            pr.and_then(std::num::NonZeroU64::new),
            Some(sha.into()),
        )
        .unwrap(),
    )
}

struct CiWatch {
    runner: IssueAgentRunner,
    github: Arc<FakeGitHub>,
    tx: mpsc::UnboundedSender<Wakeup>,
    shutdown: watch::Sender<bool>,
}

impl CiWatch {
    fn new() -> Self {
        let mut state = FakeGitHubState {
            open_prs: vec![make_pr(95, 12, "agent-alpha", HEAD, &[], &[])],
            human_owner: Some("maintainer".into()),
            ..Default::default()
        };
        state
            .issues
            .insert(12, base_issue(12, &["agent-alpha"], &[]));
        state.check_runs.insert(
            HEAD.into(),
            vec![make_check(1, "CI", "in_progress", None, None)],
        );
        let github = FakeGitHub::new(state);
        let (mut runner, tx, shutdown) = idle_runner(
            github.clone(),
            FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
            FakeGitWorkspace::new(),
        );
        runner.ports.runtime = Arc::new(Clock {
            start: Instant::now(),
            shutdown: shutdown.subscribe(),
        });
        Self {
            runner,
            github,
            tx,
            shutdown,
        }
    }

    async fn converge(&self) -> CycleOutcome {
        let detail = self
            .github
            .get_pr_uncached(&self.runner.ctx.repo, 95)
            .await
            .unwrap();
        Box::pin(self.runner.execute_stage5_convergence(
            base_issue(12, &["agent-alpha"], &[]),
            detail,
            None,
        ))
        .await
        .unwrap()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, FakeGitHubState> {
        self.github.0.lock().unwrap()
    }

    fn notify(&self) {
        self.tx
            .send(head_hint(
                &self.runner.ctx.repo,
                WakeupKind::Ci,
                Some(95),
                HEAD,
            ))
            .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn stage5b_only_matching_ci_wakes_the_watched_head() {
    for pr in [Some(95), None] {
        let watch = CiWatch::new();
        let repo = &watch.runner.ctx.repo;
        let start = Instant::now();
        let drive = async {
            sleep(Duration::from_secs(1)).await;
            for ignored in [
                head_hint(repo, WakeupKind::Discovery, pr, HEAD),
                hint(repo, WakeupKind::Ci),
                head_hint(repo, WakeupKind::Ci, pr, &"b".repeat(40)),
                head_hint(repo, WakeupKind::Ci, Some(96), HEAD),
                head_hint("other/repo", WakeupKind::Ci, pr, HEAD),
            ] {
                watch.tx.send(ignored).unwrap();
            }
            sleep(Duration::from_secs(4)).await;
            {
                let mut state = watch.state();
                assert_eq!(state.check_runs_calls, [HEAD]);
                let mut checks = green_ci();
                checks.push(make_check(2, "fabrica/peer-review", "queued", None, None));
                state.check_runs.insert(HEAD.into(), checks);
            }
            watch
                .tx
                .send(head_hint(repo, WakeupKind::Ci, pr, HEAD))
                .unwrap();
        };
        let (outcome, ()) = tokio::join!(watch.converge(), drive);
        assert!(matches!(outcome, CycleOutcome::PrAwaitingReview { .. }));
        assert!(start.elapsed() < Duration::from_secs(30));
    }
}

#[tokio::test(start_paused = true)]
async fn stage5b_push_during_jitter_restarts_convergence_without_reading_old_green() {
    let watch = CiWatch::new();
    let next = "b".repeat(40);
    let drive = async {
        sleep(Duration::from_secs(1)).await;
        watch.notify();
        sleep(Duration::from_millis(100)).await;
        {
            let mut state = watch.state();
            state.open_prs[0].head_sha.clone_from(&next);
            let pending = state.check_runs[HEAD].clone();
            state.check_runs.insert(next.clone(), pending);
            state.check_runs.insert(HEAD.into(), green_ci());
        }
        sleep(Duration::from_secs(2)).await;
        watch.tx.send(Wakeup::Refresh).unwrap();
        sleep(Duration::from_secs(1)).await;
        let mut state = watch.state();
        assert_eq!(state.check_runs_calls, [HEAD, &next]);
        assert_eq!(state.added_labels, []);
        state.check_runs.insert(next.clone(), green_ci());
    };
    let (outcome, ()) = tokio::join!(watch.converge(), drive);
    assert_eq!(
        outcome,
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 95,
            head_sha: next,
        }
    );
}

#[tokio::test(start_paused = true)]
async fn stage5b_early_conflict_respects_new_review_claim_and_unavailable_ci() {
    for unavailable in [false, true] {
        let mut watch = CiWatch::new();
        watch.runner.config.polling.ci_timeout_seconds = 65;
        let start = Instant::now();
        let drive = async {
            sleep(Duration::from_secs(1)).await;
            let mut state = watch.state();
            assert_eq!(state.check_runs_calls, [HEAD]);
            state
                .pr_mergeable
                .insert(95, (Some(false), Some("dirty".into()), None));
            if unavailable {
                state.check_runs.insert(
                    HEAD.into(),
                    vec![make_check(1, "CI", "completed", None, None)],
                );
            } else {
                state.open_prs[0].assignees.push("agent-beta".into());
            }
            watch.notify();
        };
        let (outcome, ()) = tokio::join!(watch.converge(), drive);
        if unavailable {
            assert_eq!(start.elapsed(), Duration::from_secs(65));
            assert_eq!(
                outcome,
                CycleOutcome::Escalated {
                    issue_number: 12,
                    reason_code: "ci_timeout".into(),
                }
            );
        } else {
            assert!(start.elapsed() < Duration::from_secs(30));
            assert_eq!(outcome, CycleOutcome::Idle);
            assert_eq!(watch.state().posted_comments, []);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn stage5b_failed_refresh_and_bursts_keep_ticks_cooldown_and_original_timeout() {
    let mut watch = CiWatch::new();
    let start = Instant::now();
    watch.runner.ci_waits.insert(
        95,
        (
            HEAD.into(),
            DateTime::UNIX_EPOCH - chrono::Duration::seconds(1735),
        ),
    );
    let at = |seconds| sleep_until(start + Duration::from_secs(seconds));
    let drive = async {
        at(5).await;
        watch
            .state()
            .get_pr_errors
            .push_back(Some("unavailable".into()));
        watch.notify();
        at(6).await;
        assert!(watch.state().get_pr_errors.is_empty());
        for _ in 0..10 {
            watch.tx.send(Wakeup::Refresh).unwrap();
        }
        at(29).await;
        assert_eq!(watch.state().check_runs_calls.len(), 1);
        at(31).await;
        watch.notify();
        at(36).await;
        {
            let mut state = watch.state();
            assert_eq!(state.check_runs_calls.len(), 2);
            state
                .check_runs_results
                .insert(HEAD.into(), VecDeque::from([Err("503".into())]));
        }
        watch.tx.send(Wakeup::Refresh).unwrap();
        at(37).await;
        watch.notify();
        at(59).await;
        assert_eq!(watch.state().check_runs_calls.len(), 3);
        at(61).await;
        watch.tx.send(Wakeup::Refresh).unwrap();
        at(63).await;
        assert_eq!(watch.state().check_runs_calls.len(), 4);
    };
    let (outcome, ()) = tokio::join!(watch.converge(), drive);
    assert_eq!(start.elapsed(), Duration::from_secs(65));
    assert_eq!(
        outcome,
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "ci_timeout".into()
        }
    );
    let state = watch.state();
    assert_eq!(state.check_runs_calls.len(), 5);
    assert_eq!(state.rerun_workflows, [] as [u64; 0]);
}

#[tokio::test(start_paused = true)]
async fn stage5b_hint_cannot_pass_pending_or_stale_rerun_evidence() {
    for rerun in [false, true] {
        let watch = CiWatch::new();
        if rerun {
            watch.state().check_runs.insert(
                HEAD.into(),
                vec![make_check(
                    1,
                    "CI",
                    "completed",
                    Some("startup_failure"),
                    Some(970),
                )],
            );
        }
        let start = Instant::now();
        let drive = async {
            sleep(Duration::from_secs(2)).await;
            let before = watch.state().check_runs_calls.len();
            watch.notify();
            sleep(Duration::from_secs(2)).await;
            let mut state = watch.state();
            assert_eq!(state.check_runs_calls.len(), before + 1);
            assert_eq!(state.added_labels, []);
            assert_eq!(state.rerun_workflows.len(), usize::from(rerun));
            let mut passed = make_check(2, "CI", "completed", Some("success"), Some(970));
            passed.run_attempt = 2;
            state.check_runs.insert(HEAD.into(), vec![passed]);
        };
        let (outcome, ()) = tokio::join!(watch.converge(), drive);
        assert!(matches!(outcome, CycleOutcome::PrAwaitingReview { .. }));
        assert_eq!(start.elapsed(), Duration::from_secs(30));
    }
}

#[tokio::test(start_paused = true)]
async fn stage5b_older_green_attempt_cannot_replace_a_running_attempt() {
    let watch = CiWatch::new();
    let mut running = make_check(2, "CI", "in_progress", None, Some(970));
    running.run_attempt = 2;
    let old = make_check(1, "CI", "completed", Some("success"), Some(970));
    let mut passed = make_check(2, "CI", "completed", Some("success"), Some(970));
    passed.run_attempt = 2;
    watch.state().check_runs_sequence.insert(
        HEAD.into(),
        VecDeque::from([vec![running], vec![old], vec![passed]]),
    );
    let start = Instant::now();
    let drive = async {
        sleep(Duration::from_secs(2)).await;
        watch.notify();
    };
    let (outcome, ()) = tokio::join!(watch.converge(), drive);
    assert!(matches!(outcome, CycleOutcome::PrAwaitingReview { .. }));
    assert_eq!(start.elapsed(), Duration::from_secs(30));
    assert_eq!(watch.state().check_runs_calls, [HEAD; 3]);
}

#[tokio::test(start_paused = true)]
async fn stage5b_status_only_changes_use_timer_and_early_failure_keeps_baseline_grace() {
    for (enabled, failed) in [(false, false), (true, false), (true, true)] {
        let mut watch = CiWatch::new();
        if !enabled {
            watch.runner.wakeups = None;
        }
        let status = |state, conclusion| CheckRunInfo {
            kind: CiCheckKind::CommitStatus,
            ..make_check(3, "Deploy", state, conclusion, None)
        };
        watch
            .state()
            .check_runs
            .insert(HEAD.into(), vec![status("in_progress", None)]);
        let start = Instant::now();
        let drive = async {
            sleep(Duration::from_secs(5)).await;
            let result = if failed { "error" } else { "success" };
            watch
                .state()
                .check_runs
                .insert(HEAD.into(), vec![status("completed", Some(result))]);
            if failed {
                watch.notify();
                sleep(Duration::from_secs(3)).await;
                assert_eq!(watch.state().check_runs_calls, [HEAD, HEAD, "main"]);
                watch.tx.send(Wakeup::Refresh).unwrap();
            }
        };
        let (outcome, ()) = tokio::join!(watch.converge(), drive);
        if failed {
            assert_eq!(
                outcome,
                CycleOutcome::Escalated {
                    issue_number: 12,
                    reason_code: "ci_failure_unknown".into()
                }
            );
            assert_eq!(start.elapsed(), Duration::from_millis(65_250));
        } else {
            assert!(matches!(outcome, CycleOutcome::PrAwaitingReview { .. }));
            assert_eq!(start.elapsed(), Duration::from_secs(30));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn stage5b_shutdown_wins_over_ready_hint() {
    let watch = CiWatch::new();
    let drive = async {
        sleep(Duration::from_secs(1)).await;
        watch.notify();
        watch.shutdown.send(true).unwrap();
    };
    let (outcome, ()) = tokio::join!(watch.converge(), drive);
    assert_eq!(outcome, CycleOutcome::Shutdown);
    assert_eq!(watch.state().check_runs_calls, [HEAD]);
}
