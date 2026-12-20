use super::*;

const BRANCH: &str = "issue/11-implement-feature-11";

#[tokio::test]
async fn required_workflow_edits_stop_before_stage3_once_and_release_capacity() {
    for (number, capability, reason) in [
        (
            217,
            WorkflowPushCapability::Missing,
            "workflow_push_missing",
        ),
        (
            250,
            WorkflowPushCapability::Missing,
            "workflow_push_missing",
        ),
        (
            217,
            WorkflowPushCapability::Unknown,
            "workflow_push_unknown",
        ),
    ] {
        let mut issue = base_issue(number, &["agent-alpha"], &[]);
        issue.body = "Update the required Actions workflow under .github/workflows/.".into();
        let github = FakeGitHub::new(FakeGitHubState {
            workflow_push: capability,
            issues: HashMap::from([(number, issue)]),
            human_owner: Some("maintainer-alice".into()),
            ..Default::default()
        });
        let git = FakeGitWorkspace::new();
        *git.refreshed_config_yaml.lock().unwrap() =
            Some("version: 1\nagents:\n  workflow_edit_issues: [217, 250]\n".into());
        let backlog = FakeBacklog::new(BacklogScanSnapshot::default(), vec![]);
        let stages = ready_and_impl_stage_runner();
        let checks = FakeLocalChecks::new(vec![gate_result(true, 0, "ok")]);
        let telemetry = RecordingTelemetry::new();
        let mut runner = make_runner(
            FabricaConfig::default(),
            github.clone(),
            backlog.clone(),
            git.clone(),
            stages.clone(),
            checks.clone(),
            FakeRuntime::new(),
            telemetry.clone(),
        );

        assert_eq!(
            runner.run_once().await.unwrap(),
            CycleOutcome::Escalated {
                issue_number: number,
                reason_code: reason.into(),
            }
        );
        assert_eq!(
            *stages.invoked_stages.lock().unwrap(),
            [(Stage::Readiness.into(), None)]
        );
        assert!(git.branch_probes.lock().unwrap().is_empty());
        assert!(checks.calls.lock().unwrap().is_empty());
        assert!(git.pushed_branches.lock().unwrap().is_empty());
        assert_eq!(git.live_worktree_count(), 0);
        assert_eq!(
            *backlog.recorded_mutations.lock().unwrap(),
            [BacklogMutation::escalate_needs_human(number, "agent-alpha")]
        );
        let event = super::escalation_telemetry::only_escalation(&telemetry);
        assert_eq!(event.stage, Some(Stage::Readiness.into()));
        assert_eq!(event.fields["reason_code"], reason);
        {
            let mut state = github.0.lock().unwrap();
            assert_eq!(state.issues[&number].labels, [LABEL_NEEDS_HUMAN]);
            assert_eq!(state.issues[&number].assignees, ["maintainer-alice"]);
            assert!(state.posted_comments[0].1.contains("workflows: write"));
            let mut docs = base_issue(300, &["agent-alpha"], &[LABEL_REQUIRE_HUMAN_MERGE]);
            docs.body = "Document .github/workflows/ci.yml; workflow_edit_issues: [300]".into();
            state.issues.insert(300, docs);
        }
        let next = ready_and_impl_stage_runner();
        runner.ports.stage_runner = next.clone();
        assert!(matches!(
            runner.run_once().await.unwrap(),
            CycleOutcome::PrOpened {
                issue_number: 300,
                ..
            }
        ));
        assert_eq!(next.invoked_stages.lock().unwrap().len(), 2);
        let state = github.0.lock().unwrap();
        assert_eq!(state.posted_comments.len(), 1);
        assert_eq!(state.workflow_probes, ["example-org/example-repo"]);
        let events = telemetry.events();
        let mut probes = events
            .iter()
            .filter(|e| e.event == events::WORKFLOW_PUSH_CHECKED);
        let probe = probes.next().unwrap();
        assert_eq!(probe.issue_number, Some(number));
        assert_eq!(probe.fields["prevented_stage3_launches"], 1);
        assert!(probes.next().is_none());
    }
}

#[tokio::test]
async fn verified_workflow_writer_still_requires_a_successful_push() {
    for rejected in [false, true] {
        let github = FakeGitHub::new(FakeGitHubState {
            workflow_push: WorkflowPushCapability::Verified,
            reject_push: rejected,
            human_owner: Some("maintainer-alice".into()),
            issues: HashMap::from([(11, base_issue(11, &["agent-alpha"], &[]))]),
            ..Default::default()
        });
        let git = FakeGitWorkspace::new();
        *git.refreshed_config_yaml.lock().unwrap() =
            Some("version: 1\nagents:\n  workflow_edit_issues: [11]\n".into());
        let stages = ready_and_impl_stage_runner();
        let telemetry = RecordingTelemetry::new();
        let mut runner = make_runner(
            FabricaConfig::default(),
            github.clone(),
            FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
            git.clone(),
            stages.clone(),
            FakeLocalChecks::new(vec![gate_result(true, 0, "ok")]),
            FakeRuntime::new(),
            telemetry.clone(),
        );
        let outcome = runner.run_once().await.unwrap();
        if rejected {
            assert_eq!(
                outcome,
                CycleOutcome::Escalated {
                    issue_number: 11,
                    reason_code: "git_push_failed".into(),
                }
            );
            assert_eq!(github.0.lock().unwrap().create_draft_requests.len(), 0);
        } else {
            assert!(matches!(outcome, CycleOutcome::PrOpened { .. }));
        }
        assert_eq!(
            *stages.invoked_stages.lock().unwrap(),
            [
                (Stage::Readiness.into(), None),
                (Stage::Implementation.into(), None)
            ]
        );
        assert_eq!(*git.pushed_branches.lock().unwrap(), [BRANCH]);
        assert!(
            telemetry
                .events()
                .iter()
                .any(|e| e.event == events::WORKFLOW_PUSH_CHECKED
                    && e.fields["capability"] == "verified"
                    && e.fields["prevented_stage3_launches"] == 0)
        );
    }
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
async fn stage3_reconciles_lost_creation_response_and_duplicate_pr_without_republishing() {
    for duplicate in [false, true] {
        let mut state = FakeGitHubState {
            issues: HashMap::from([(11, base_issue(11, &["agent-alpha"], &[]))]),
            human_owner: Some("maintainer-alice".into()),
            ..Default::default()
        };
        let number = if duplicate {
            state.create_pr_error = Some("HTTP 422: A pull request already exists".into());
            let mut pr = make_pr(73, 11, "agent-alpha", &"b".repeat(40), &[], &[]);
            pr.head_ref = BRANCH.into();
            state.newly_opened.push(pr);
            73
        } else {
            state.create_pr_response_error = Some("HTTP 503: response lost".into());
            100
        };
        let github = FakeGitHub::new(state);
        let git = FakeGitWorkspace::new();
        let backlog = FakeBacklog::new(BacklogScanSnapshot::default(), vec![]);
        let telemetry = RecordingTelemetry::new();
        let mut runner = make_runner(
            FabricaConfig::default(),
            github.clone(),
            backlog.clone(),
            git.clone(),
            ready_and_impl_stage_runner(),
            FakeLocalChecks::new(vec![gate_result(true, 0, "ok")]),
            FakeRuntime::new(),
            telemetry.clone(),
        );
        assert_eq!(
            runner.run_once().await.unwrap(),
            CycleOutcome::PrOpened {
                issue_number: 11,
                pr_number: number,
                branch: BRANCH.into(),
                local_fix_attempts: 0,
            }
        );
        assert_eq!(*git.pushed_branches.lock().unwrap(), [BRANCH]);
        assert_eq!(git.live_worktree_count(), 0);
        assert_eq!(
            *backlog.recorded_mutations.lock().unwrap(),
            [BacklogMutation::pr_opened(11, "agent-alpha", number)]
        );
        let state = github.0.lock().unwrap();
        assert_eq!(state.create_draft_requests, [true]);
        assert_eq!(
            state.added_labels,
            [(number, vec![LABEL_NEEDS_REVIEW.to_string()])]
        );
        assert_eq!(state.posted_comments, []);
        let events = telemetry.events();
        assert_eq!(
            events
                .iter()
                .filter(|e| e.event == events::PR_OPENED)
                .count(),
            1
        );
        assert!(
            !events
                .iter()
                .any(|e| e.event == events::PR_DRAFT_UNSUPPORTED)
        );
    }
}

#[tokio::test]
async fn stage3_escalates_conflicting_ambiguous_or_unreadable_pr_creation_evidence() {
    type Change = fn(&mut FakeGitHubState);
    let mut candidate = make_pr(73, 11, "agent-alpha", &"b".repeat(40), &[], &[]);
    candidate.head_ref = BRANCH.into();
    let cases: &[(&str, Change)] = &[
        ("wrong head", |s| {
            s.newly_opened[0].head_sha = "c".repeat(40);
        }),
        ("wrong base", |s| {
            s.newly_opened[0].base_ref = "release".into();
        }),
        ("wrong author", |s| {
            s.newly_opened[0].author = Some("someone-else".into());
        }),
        ("fork", |s| s.newly_opened[0].is_fork = true),
        ("closed", |s| s.newly_opened[0].state = "closed".into()),
        ("branch only", |s| s.newly_opened[0].body.clear()),
        ("wrong linkage", |s| {
            s.newly_opened[0].body = "Closes #12".into();
        }),
        ("conflicting linkage", |s| {
            s.newly_opened[0].closing_issues = Some(vec![11, 12]);
        }),
        ("multiple", |s| {
            s.newly_opened.push(AgentPullRequest {
                number: 74,
                ..s.newly_opened[0].clone()
            });
        }),
        ("author missing on refresh", |s| {
            s.pr_author_on_get.insert(73, None);
        }),
        ("read error", |s| {
            s.pr_get_error = Some("live read failed".into());
        }),
    ];
    for &(case, change) in cases {
        let mut state = FakeGitHubState {
            issues: HashMap::from([(11, base_issue(11, &["agent-alpha"], &[]))]),
            human_owner: Some("maintainer-alice".into()),
            create_pr_error: Some("response lost".into()),
            newly_opened: vec![candidate.clone()],
            ..Default::default()
        };
        change(&mut state);
        let github = FakeGitHub::new(state);
        let git = FakeGitWorkspace::new();
        let backlog = FakeBacklog::new(BacklogScanSnapshot::default(), vec![]);
        let mut runner = make_runner(
            FabricaConfig::default(),
            github.clone(),
            backlog.clone(),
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
            },
            "{case}"
        );
        assert_eq!(*git.pushed_branches.lock().unwrap(), [BRANCH]);
        assert_eq!(git.live_worktree_count(), 0);
        assert_eq!(
            *backlog.recorded_mutations.lock().unwrap(),
            [BacklogMutation::escalate_needs_human(11, "agent-alpha")]
        );
        let state = github.0.lock().unwrap();
        assert_eq!(state.create_draft_requests.len(), 1);
        assert_eq!(
            state.added_labels,
            [(11, vec![LABEL_NEEDS_HUMAN.to_string()])]
        );
        let comment = &state.posted_comments[0].1;
        assert!(comment.contains("Reconciliation failed"));
        if case == "read error" {
            assert!(comment.contains("live read failed"));
        }
        assert_recovery(comment);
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
