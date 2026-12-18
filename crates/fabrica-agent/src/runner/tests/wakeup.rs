use super::*;
use crate::runtime::SystemAgentRuntime;
use fabrica_core::webhook::{GitHubWakeup, Wakeup, WakeupKind, WakeupPort};
use tokio::sync::{mpsc, watch};
use tokio::time::sleep;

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
