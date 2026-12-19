use super::*;

const BRANCH: &str = "issue/11-implement-feature-11";

#[tokio::test]
async fn adr_collision_after_implementation_stops_publication() {
    let mut live = fabrica_core::adr::Allocations::default();
    live.open.push((37, 42));
    let github = FakeGitHub::new(FakeGitHubState {
        issues: HashMap::from([(11, base_issue(11, &["agent-alpha"], &[]))]),
        human_owner: Some("maintainer-alice".into()),
        adr_allocations: VecDeque::from([live]),
        ..Default::default()
    });
    let git = FakeGitWorkspace::new();
    git.new_adrs
        .lock()
        .unwrap()
        .push_back(vec!["docs/adrs/0037-new.md".into()]);
    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git.clone(),
        ready_and_impl_stage_runner(),
        FakeLocalChecks::new(vec![gate_result(true, 0, "ok")]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );
    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::Escalated {
            issue_number: 11,
            reason_code: "adr_allocation".into()
        }
    );
    assert!(git.pushed_branches.lock().unwrap().is_empty());
    let state = github.0.lock().unwrap();
    assert_eq!(state.created_prs.len(), 0);
    let comment = &state.posted_comments.last().unwrap().1;
    assert!(comment.contains("#42"));
    assert!(comment.contains("0038"));
}

pub(super) fn assert_recovery(comment: &str) {
    assert!(comment.contains("Inspect the branch"));
    assert!(comment.contains("check for an existing PR"));
    assert!(comment.contains("open one if appropriate"));
    assert!(comment.contains("only after confirming it is disposable"));
    assert!(comment.contains("before clearing `needs-human`"));
}

#[tokio::test]
async fn stage3_collision_and_probe_failure_stop_before_implementation_and_checks() {
    let sha = "c".repeat(40);
    for (probe, reason) in [
        (Ok(Some(sha.clone())), "remote_branch_exists"),
        (
            Err("lookup failed: synthetic-private-value".into()),
            "remote_branch_lookup_failed",
        ),
    ] {
        let github = FakeGitHub::new(FakeGitHubState {
            issues: HashMap::from([(11, base_issue(11, &["agent-alpha"], &[]))]),
            human_owner: Some("maintainer-alice".into()),
            ..Default::default()
        });
        let git = FakeGitWorkspace::new();
        *git.remote_branch.lock().unwrap() = probe;
        let backlog = FakeBacklog::new(BacklogScanSnapshot::default(), vec![]);
        let stages = ready_and_impl_stage_runner();
        let checks = FakeLocalChecks::new(vec![gate_result(true, 0, "ok")]);
        let mut runner = make_runner(
            FabricaConfig::default(),
            github.clone(),
            backlog.clone(),
            git.clone(),
            stages.clone(),
            checks.clone(),
            FakeRuntime::new(),
            RecordingTelemetry::new(),
        );
        runner
            .ports
            .redactor
            .write()
            .unwrap()
            .register_str("synthetic-private-value");

        assert_eq!(
            runner.run_once().await.unwrap(),
            CycleOutcome::Escalated {
                issue_number: 11,
                reason_code: reason.into(),
            }
        );
        assert_eq!(*git.branch_probes.lock().unwrap(), [BRANCH]);
        assert_eq!(
            *stages.invoked_stages.lock().unwrap(),
            [(Stage::Readiness.into(), None)]
        );
        assert!(checks.calls.lock().unwrap().is_empty());
        assert!(git.pushed_branches.lock().unwrap().is_empty());
        assert_eq!(git.reconstructed_worktree_count.load(Ordering::SeqCst), 0);
        assert_eq!(git.live_worktree_count(), 0);
        assert_eq!(
            *backlog.recorded_mutations.lock().unwrap(),
            [BacklogMutation::escalate_needs_human(11, "agent-alpha")]
        );
        let state = github.0.lock().unwrap();
        assert_eq!(state.create_draft_requests.len(), 0);
        assert_eq!(state.issues[&11].labels, [LABEL_NEEDS_HUMAN]);
        assert_eq!(state.issues[&11].assignees, ["maintainer-alice"]);
        let comment = &state.posted_comments.last().unwrap().1;
        assert!(comment.contains(reason));
        assert!(comment.contains(BRANCH));
        if reason == "remote_branch_exists" {
            assert!(comment.contains(&sha));
            assert_recovery(comment);
        } else {
            assert!(comment.contains("lookup failed: [REDACTED]"));
            assert!(!comment.contains("synthetic-private-value"));
        }
    }
}

#[tokio::test]
async fn stage3_ambiguous_pr_create_failure_preserves_pushed_head_for_recovery() {
    let github = FakeGitHub::new(FakeGitHubState {
        issues: HashMap::from([(11, base_issue(11, &["agent-alpha"], &[]))]),
        human_owner: Some("maintainer-alice".into()),
        create_pr_error: Some("response lost".into()),
        ..Default::default()
    });
    let git = FakeGitWorkspace::new();
    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git.clone(),
        ready_and_impl_stage_runner(),
        FakeLocalChecks::new(vec![gate_result(true, 0, "ok")]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );
    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::Escalated {
            issue_number: 11,
            reason_code: "pr_create_failed".into(),
        }
    );
    assert_eq!(*git.pushed_branches.lock().unwrap(), [BRANCH]);
    assert_eq!(git.live_worktree_count(), 0);
    let state = github.0.lock().unwrap();
    assert_eq!(state.create_draft_requests.len(), 1);
    let comment = &state.posted_comments.last().unwrap().1;
    assert!(comment.contains("response lost"));
    assert!(comment.contains(BRANCH));
    assert!(comment.contains(&"b".repeat(40)));
    assert!(comment.contains("may have been created"));
    assert_recovery(comment);
}

#[tokio::test]
async fn stage3_post_push_escalation_reports_only_successfully_published_checks() {
    for (gate_error, reason, expected_checks) in [
        (
            None,
            "pr_create_failed",
            json!([
                {"check_kind": "check_run", "check_id": 123},
                {"check_kind": "check_run", "check_id": 456}
            ]),
        ),
        (
            Some(503),
            "check_run_publish_failed",
            json!([{"check_kind": "check_run", "check_id": 123}]),
        ),
    ] {
        let mut config = FabricaConfig::default();
        config.checks.github_check_runs.mode = GitHubCheckRunsMode::Enforce;
        let github = FakeGitHub::new(FakeGitHubState {
            issues: HashMap::from([(11, base_issue(11, &["agent-alpha"], &[]))]),
            human_owner: Some("maintainer-alice".into()),
            human_gate_publish_error: gate_error,
            create_pr_error: Some("response lost".into()),
            ..Default::default()
        });
        let telemetry = RecordingTelemetry::new();
        let mut runner = make_runner(
            config,
            github.clone(),
            FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
            FakeGitWorkspace::new(),
            ready_and_impl_stage_runner(),
            FakeLocalChecks::new(vec![gate_result(true, 0, "ok")]),
            FakeRuntime::new(),
            telemetry.clone(),
        )
        .with_checks_write(true);

        assert_eq!(
            runner.run_once().await.unwrap(),
            CycleOutcome::Escalated {
                issue_number: 11,
                reason_code: reason.into(),
            }
        );
        let state = github.0.lock().unwrap();
        assert_eq!(state.published.len(), 2);
        assert_eq!(state.check_runs_calls.len(), 0);
        assert_eq!(
            state.create_draft_requests.len(),
            usize::from(gate_error.is_none())
        );
        let event = super::escalation_telemetry::only_escalation(&telemetry);
        assert_eq!(event.stage, Some(Stage::Implementation.into()));
        assert_eq!(event.issue_number, Some(11));
        assert_eq!(event.pr_number, None);
        assert_eq!(event.head_sha, Some("b".repeat(40)));
        assert_eq!(event.fields["reason_code"], reason);
        assert_eq!(event.fields["checks"], expected_checks);
    }
}
