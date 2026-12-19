use super::*;
use crate::runner::delivery::check_deferral;
use chrono::TimeDelta;
use fabrica_core::config::EffectiveConflictPolicy::{Off, Prefer};

const REPO: &str = "example/demo";
const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;
const POLICY: fabrica_core::config::EffectiveConflictPolicy = Prefer {
    max_deferral_age: TimeDelta::seconds(60),
};

fn candidates() -> Vec<EligibleBacklogItem> {
    [8, 3, 9, 5, 7]
        .map(|issue_number| EligibleBacklogItem {
            issue_number,
            subsystems: vec!["agent".into()],
        })
        .to_vec()
}

fn observed(age: i64) -> TriageObservation {
    TriageObservation {
        triaged_at: NOW - TimeDelta::seconds(age),
        server_date: NOW,
    }
}

const PREFER: &str =
    "version: 1\nbacklog:\n  conflict_policy: prefer\n  max_deferral_age_seconds: 60\n";
const QUEUE: &str = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 20 | #20 Busy | `agent` | `@other` | In progress | None |
| 21 | #21 First | `agent` | | Ready | None |
| 22 | #22 Second | `docs` | | Ready | None |
";

fn preference_runner(
    login: &str,
    github: Arc<FakeGitHub>,
    backlog: Arc<SharedAtomicBacklog>,
    yaml: &str,
) -> (IssueAgentRunner, Arc<RecordingTelemetry>) {
    let git = FakeGitWorkspace::new();
    *git.refreshed_config_yaml.lock().unwrap() = Some(yaml.into());
    let telemetry = RecordingTelemetry::new();
    let mut runner = make_runner(
        FabricaConfig::default(),
        github,
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git,
        ready_and_impl_stage_runner(),
        FakeLocalChecks::new(vec![gate_result(true, 0, "ok")]),
        FakeRuntime::ticking(),
        telemetry.clone(),
    );
    runner.ctx.agent_login = login.into();
    runner.ports.backlog = backlog;
    (runner, telemetry)
}

fn assert_claim(telemetry: &RecordingTelemetry, number: u64, policy: &str, reordered: bool) {
    let events = telemetry.events();
    let mut claims = events.iter().filter(|e| e.event == events::WORK_CLAIMED);
    let claim = claims.next().unwrap();
    assert!(claims.next().is_none());
    assert_eq!(claim.fields["tier"], 3);
    assert_eq!(claim.fields["target_number"], number);
    assert_eq!(claim.fields["conflict_policy"], policy);
    assert_eq!(claim.fields["reordered"], reordered);
    assert!(!claim.fields.contains_key("triaged_at"));
    let created: DateTime<Utc> =
        serde_json::from_value(claim.fields["issue_created_at"].clone()).unwrap();
    assert_eq!(
        claim.fields["queue_wait_ms"],
        (claim.ts - created).num_milliseconds()
    );
}

#[tokio::test]
async fn tier3_prefers_only_among_five_live_candidates_for_users_and_apps() {
    let queue = QUEUE.replace(
        "| 22 | #22 Second | `docs` | | Ready | None |",
        "\
| 22 | #22 Assigned | `docs` | | Ready | None |
| 23 | #23 Held | `docs` | | Ready | None |
| 24 | #24 Linked | `docs` | | Ready | None |
| 25 | #25 Blocked | `docs` | | Ready | #21 |
| 26 | #26 Second | `agent` | | Ready | None |
| 27 | #27 Third | `agent` | | Ready | None |
| 28 | #28 Fourth | `agent` | | Ready | None |
| 29 | #29 Fifth | `docs` | | Ready | None |
| 30 | #30 Never read | `docs` | | Ready | None |",
    );
    for login in ["agent-alpha", "alpha[bot]"] {
        let mut state = FakeGitHubState {
            triage: [1, 2, 3, 4].map(|age| Ok(Some(observed(age)))).into(),
            open_prs: vec![make_pr(100, 24, "other", "abc", &[], &[])],
            ..Default::default()
        };
        // No live issue for #30: even a single read past the window fails.
        for n in 21..=29 {
            state.issues.insert(n, base_issue(n, &[], &[]));
        }
        state.issues.insert(22, base_issue(22, &["human"], &[]));
        state
            .issues
            .insert(23, base_issue(23, &[], &[LABEL_NEEDS_HUMAN]));
        let github = FakeGitHub::new(state);
        let backlog = SharedAtomicBacklog::new(&queue, github.clone(), None, Arc::default());
        let (mut runner, telemetry) =
            preference_runner(login, github.clone(), backlog.clone(), PREFER);
        assert!(matches!(
            runner.run_once().await.unwrap(),
            CycleOutcome::PrOpened {
                issue_number: 29,
                ..
            }
        ));
        assert_claim(&telemetry, 29, "prefer", true);
        let state = github.0.lock().unwrap();
        assert_eq!(state.triage_reads, [21, 26, 27, 28]);
        assert!(state.timelines.keys().all(|&n| n == 29));
        assert_eq!(state.issues[&29].has_assignee(login), !is_bot_login(login));
        assert!(backlog.body().contains(&format!("`@{login}`")));
    }
}

#[tokio::test]
async fn tier3_off_and_unknown_or_expired_age_keep_human_priority() {
    for (yaml, reading) in [
        ("version: 1", Ok(None)),
        (PREFER, Ok(None)),
        (PREFER, Ok(Some(observed(60)))),
        (PREFER, Err(AgentPortError::GitHub("unavailable".into()))),
    ] {
        let github = FakeGitHub::new(FakeGitHubState {
            issues: [
                (21, base_issue(21, &[], &[])),
                (22, base_issue(22, &[], &[])),
            ]
            .into(),
            triage: [reading].into(),
            ..Default::default()
        });
        if yaml != PREFER {
            // Any optional lookahead in off mode would now fail.
            github.0.lock().unwrap().issues.remove(&22);
        }
        let backlog = SharedAtomicBacklog::new(QUEUE, github.clone(), None, Arc::default());
        let (mut runner, telemetry) =
            preference_runner("alpha[bot]", github.clone(), backlog, yaml);
        assert!(matches!(
            runner.run_once().await.unwrap(),
            CycleOutcome::PrOpened {
                issue_number: 21,
                ..
            }
        ));
        assert_claim(
            &telemetry,
            21,
            if yaml == PREFER { "prefer" } else { "off" },
            false,
        );
        let state = github.0.lock().unwrap();
        assert_eq!(state.triage_reads.len(), usize::from(yaml == PREFER));
    }
}

fn racing_hosts() -> (Arc<FakeGitHub>, Arc<SharedAtomicBacklog>) {
    let github = FakeGitHub::new(FakeGitHubState {
        issues: [
            (21, base_issue(21, &[], &[])),
            (22, base_issue(22, &[], &[])),
        ]
        .into(),
        triage: [1, 1].map(|age| Ok(Some(observed(age)))).into(),
        triage_delay: Duration::from_secs(1),
        ..Default::default()
    });
    let backlog = SharedAtomicBacklog::new(QUEUE, github.clone(), None, Arc::default());
    (github, backlog)
}

#[tokio::test(start_paused = true)]
async fn tier3_two_hosts_choose_the_same_target_but_only_the_winner_dispatches() {
    let (github, backlog) = racing_hosts();
    let (mut a, winner) = preference_runner("alpha[bot]", github.clone(), backlog.clone(), PREFER);
    let (mut b, loser) = preference_runner("beta[bot]", github.clone(), backlog.clone(), PREFER);
    let (first, second) = tokio::join!(biased; a.run_once(), b.run_once());
    assert!(matches!(
        first.unwrap(),
        CycleOutcome::PrOpened {
            issue_number: 22,
            ..
        }
    ));
    assert_eq!(second.unwrap(), CycleOutcome::Idle);
    assert_claim(&winner, 22, "prefer", true);
    assert!(
        !loser
            .events()
            .iter()
            .any(|e| e.event == events::WORK_CLAIMED)
    );
    assert_eq!(github.0.lock().unwrap().triage_reads, [21, 21]);
    assert!(backlog.body().contains("`@alpha[bot]`"));
    assert!(!backlog.body().contains("`@beta[bot]`"));
}

#[tokio::test(start_paused = true)]
async fn tier3_user_discards_changed_inputs_and_restarts_at_owned_work() {
    for change in [
        "priority",
        "candidate",
        "owner",
        "owned tags",
        "policy",
        "limits",
        "repo cap",
        "agent cap",
        "pr",
        "label",
        "prerequisite",
        "assignee",
        "inventory",
        "schema",
    ] {
        let (github, backlog) = racing_hosts();
        if change == "agent cap" {
            *backlog.body.lock().unwrap() = QUEUE.replace("@other", "@agent-alpha");
        }
        let (mut runner, telemetry) =
            preference_runner("agent-alpha", github.clone(), backlog.clone(), PREFER);
        let git = FakeGitWorkspace::new();
        *git.refreshed_config_yaml.lock().unwrap() = Some(PREFER.into());
        *git.remote.lock().unwrap() = Some(github.clone());
        runner.ports.git = git.clone();
        // Both the first scan and the age lookup have started, but no lease is held.
        let edit = async {
            let mut state = github.0.lock().unwrap();
            assert_eq!(state.triage_reads, [21]);
            let mut body = backlog.body.lock().unwrap();
            match change {
                "priority" => {
                    let mut rows = QUEUE.lines().collect::<Vec<_>>();
                    rows.swap(3, 4);
                    *body = rows.join("\n");
                }
                "candidate" => *body = QUEUE.replace("`docs`", "`webapp`"),
                "owner" => *body = QUEUE.replace("@other", "@new-owner"),
                "owned tags" => *body = QUEUE.replacen("`agent`", "`core`", 1),
                "policy" => *git.refreshed_config_yaml.lock().unwrap() = Some("version: 1".into()),
                "limits" => {
                    *git.refreshed_config_yaml.lock().unwrap() =
                        Some(format!("{PREFER}limits:\n  max_active_backlog_items: 1\n"));
                }
                "repo cap" => state
                    .open_prs
                    .extend([30, 31].map(|n| make_pr(n + 10, n, "other", "abc", &[], &[]))),
                "agent cap" => {
                    state
                        .issues
                        .insert(20, base_issue(20, &["agent-alpha"], &[]));
                }
                "pr" => state
                    .open_prs
                    .push(make_pr(40, 22, "other", "abc", &[], &[])),
                "label" => {
                    state
                        .issues
                        .insert(21, base_issue(21, &[], &[LABEL_NEEDS_HUMAN]));
                }
                "prerequisite" => {
                    *body = QUEUE.replace("`docs` | | Ready | None", "`docs` | | Ready | #21");
                }
                "assignee" => {
                    state.issues.insert(22, base_issue(22, &["human"], &[]));
                }
                "inventory" => *body = QUEUE.replace("@other", "invalid owner"),
                "schema" => *body = "No backlog table".into(),
                _ => unreachable!(),
            }
            body.clone()
        };
        let (result, edited) = tokio::join!(biased; runner.run_once(), edit);
        if change == "agent cap" {
            assert!(matches!(
                result.unwrap(),
                CycleOutcome::PrOpened {
                    issue_number: 20,
                    ..
                }
            ));
            let events = telemetry.events();
            let resume = events
                .iter()
                .find(|e| e.event == events::WORK_CLAIMED)
                .unwrap();
            assert_eq!(resume.fields["tier"], 1);
            assert!(!resume.fields.contains_key("conflict_policy"));
            assert!(!resume.fields.contains_key("reordered"));
        } else {
            assert_eq!(result.unwrap(), CycleOutcome::Idle, "{change}");
            assert_eq!(backlog.body(), edited, "{change}");
        }
        let state = github.0.lock().unwrap();
        assert_eq!(state.triage_reads, [21], "{change}");
        if change == "schema" {
            let events = &state.timelines[&22];
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].event_type, AssignmentEventType::Assigned);
            assert_eq!(events[1].event_type, AssignmentEventType::Unassigned);
        }
        assert!(!state.issues[&22].has_assignee("agent-alpha"), "{change}");
        assert_eq!(
            state.issues[&22].has_assignee("human"),
            change == "assignee"
        );
        assert!(!state.timelines.contains_key(&21), "{change}");
    }
}

#[tokio::test]
async fn guarded_claim_skips_pending_delivery_and_rechecks_capacity_without_double_counting() {
    use fabrica_core::agent::Tier3ClaimGuard;

    let (github, backlog) = racing_hosts();
    let yaml = format!("{PREFER}limits:\n  max_active_issues_per_agent: 2\n");
    let (mut runner, _) = preference_runner("alpha[bot]", github.clone(), backlog, &yaml);
    runner.refresh_config_from_origin_main().await.unwrap();
    runner.pending.issues.insert(21);
    let (scan, owners) = SharedAtomicBacklog::snapshot(QUEUE).unwrap();
    let (selection, _) = runner
        .select_tier3(&mut scan.eligible_items.iter(), &scan, &owners, &[])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(selection.first, 22);
    assert_eq!(selection.target.issue_number, 22);

    for linked in [None, Some(21), Some(23)] {
        github.0.lock().unwrap().open_prs = linked
            .map(|n| make_pr(50, n, "other", "abc", &[], &[]))
            .into_iter()
            .collect();
        let limit = selection.revalidate(&scan, &owners).await.unwrap();
        assert_eq!(
            limit.map(|l| l.extra_pr_only_count),
            (linked != Some(23)).then_some(1)
        );
    }
}

#[tokio::test]
async fn tier3_uncertain_write_needs_both_semantic_and_live_ownership() {
    let (github, backlog) = racing_hosts();
    let (runner, _) = preference_runner("agent-alpha", github.clone(), backlog, PREFER);
    let claim = BacklogMutation::claim(22, "agent-alpha");
    let error = AgentPortError::Backlog("response lost".into());
    for (body, assigned, expected) in [
        ("unreadable".into(), true, Err(error.clone())),
        (QUEUE.to_owned(), true, Ok(false)),
        (
            QUEUE.replace("`docs` | | Ready", "`docs` | @peer | In progress"),
            true,
            Ok(false),
        ),
        (
            QUEUE.replace("`docs` | | Ready", "`docs` | @agent-alpha | Ready"),
            true,
            Err(error.clone()),
        ),
        (
            QUEUE.replace("`docs` | | Ready", "`docs` | @agent-alpha | In progress"),
            false,
            Err(error.clone()),
        ),
        (
            QUEUE.replace("`docs` | | Ready", "`docs` | @agent-alpha | In progress"),
            true,
            Ok(true),
        ),
    ] {
        {
            let mut state = github.0.lock().unwrap();
            state.issues.insert(
                1,
                AgentIssue {
                    body,
                    ..base_issue(1, &[], &[])
                },
            );
            state.issues.insert(
                22,
                base_issue(22, if assigned { &["agent-alpha"] } else { &[] }, &[]),
            );
        }
        assert_eq!(
            runner.reconcile_claim(&claim, error.clone()).await,
            expected
        );
    }
}

#[tokio::test]
async fn deferral_reads_only_the_bypassed_prefix_and_rechecks_every_fence() {
    let github = FakeGitHub::new(FakeGitHubState {
        triage: [10, 59, 20, 0].map(|age| Ok(Some(observed(age)))).into(),
        ..Default::default()
    });
    let mut rows = candidates();
    for (policy, winner) in [(Off, 7), (POLICY, 8), (POLICY, 99)] {
        assert!(
            check_deferral(&*github, REPO, policy, &rows, winner)
                .await
                .unwrap()
                .is_none()
        );
    }
    rows.push(EligibleBacklogItem {
        issue_number: 6,
        subsystems: vec![],
    });
    assert!(
        check_deferral(&*github, REPO, POLICY, &rows, 6)
            .await
            .unwrap()
            .is_none()
    );
    rows.pop();
    assert_eq!(github.0.lock().unwrap().triage_reads, Vec::<u64>::new());
    let evidence = check_deferral(&*github, REPO, POLICY, &rows, 7)
        .await
        .unwrap()
        .unwrap();
    assert!(evidence.permits(REPO, POLICY, &rows, 7, Some(NOW)));
    assert!(!evidence.permits(REPO, POLICY, &rows, 7, Some(NOW + TimeDelta::seconds(1))));
    assert!(!evidence.permits(REPO, POLICY, &rows, 7, None));
    assert!(!evidence.permits(REPO, POLICY, &rows, 7, Some(NOW - TimeDelta::seconds(1))));
    assert!(!evidence.permits(REPO, Off, &rows, 7, Some(NOW)));
    assert!(!evidence.permits(REPO, POLICY, &rows, 5, Some(NOW)));
    rows.swap(0, 1);
    assert!(!evidence.permits(REPO, POLICY, &rows, 7, Some(NOW)));
    assert_eq!(github.0.lock().unwrap().triage_reads, [8, 3, 9, 5]);
}

#[tokio::test]
async fn deferral_binds_the_whole_window_but_never_reads_past_the_skipped_rows() {
    let github = FakeGitHub::new(FakeGitHubState {
        triage: [Ok(Some(observed(59))), Ok(Some(observed(60)))].into(),
        ..Default::default()
    });
    let mut rows = candidates();
    let evidence = check_deferral(&*github, REPO, POLICY, &rows, 3)
        .await
        .unwrap()
        .unwrap();
    rows[4].issue_number = 42;
    assert!(!evidence.permits(REPO, POLICY, &rows, 3, Some(NOW)));
    assert!(
        check_deferral(&*github, REPO, POLICY, &rows, 42)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(github.0.lock().unwrap().triage_reads, [8, 8]);
}

#[tokio::test]
async fn deferral_rejects_unknown_future_and_expired_ages_including_during_collection() {
    for second in [
        None,
        Some(observed(-1)),
        Some(observed(60)),
        Some(TriageObservation {
            server_date: NOW + TimeDelta::seconds(1),
            ..observed(0)
        }),
    ] {
        let github = FakeGitHub::new(FakeGitHubState {
            triage: [Ok(Some(observed(59))), Ok(second)].into(),
            ..Default::default()
        });
        assert!(
            check_deferral(&*github, REPO, POLICY, &candidates(), 9)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(github.0.lock().unwrap().triage_reads, [8, 3]);
    }
}

#[tokio::test(start_paused = true)]
async fn deferral_stops_on_rate_pressure_or_a_shared_timeout() {
    for delay in [Duration::ZERO, Duration::from_secs(10)] {
        let github = FakeGitHub::new(FakeGitHubState {
            triage: [
                Ok(Some(observed(1))),
                Err(AgentPortError::GitHubBackoff(Duration::from_secs(60))),
            ]
            .into(),
            triage_delay: delay,
            ..Default::default()
        });
        let start = tokio::time::Instant::now();
        let error = check_deferral(&*github, REPO, POLICY, &candidates(), 7)
            .await
            .unwrap_err();
        if delay.is_zero() {
            assert!(matches!(error, AgentPortError::GitHubBackoff(_)));
            assert_eq!(start.elapsed(), Duration::from_secs(60));
        } else {
            assert!(error.to_string().contains("timed out"));
            assert_eq!(start.elapsed(), Duration::from_secs(15));
        }
        assert_eq!(github.0.lock().unwrap().triage_reads, [8, 3]);
    }
}
