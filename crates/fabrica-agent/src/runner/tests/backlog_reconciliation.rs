use super::*;

#[tokio::test]
async fn stage1_reconciles_human_merged_row_and_unblocks_downstream_issue() {
    let mut gh_state = FakeGitHubState::default();
    let mut closed_issue = base_issue(39, &[], &[LABEL_NEEDS_HUMAN]);
    closed_issue.state = "closed".to_string();
    closed_issue.state_reason = Some("completed".to_string());
    gh_state.issues.insert(39, closed_issue);
    gh_state.issues.insert(40, base_issue(40, &[], &[]));

    let gh = FakeGitHub::new(gh_state);
    let backlog = FakeBacklog::with_scans(
        vec![
            // Initial scan sees #39 closed (human-merged) and #40 still blocked on #39.
            BacklogScanSnapshot {
                active_owner_count: 0,
                active_owner_issues: BTreeSet::new(),
                eligible_items: vec![],
                closed_items: vec![ClosedBacklogItem {
                    issue_number: 39,
                    had_owner: false,
                    outcome: "Ready for human merge: PR #99".to_string(),
                }],
                malformed_row_count: 0,
            },
            // Post-reconciliation rescan sees #39 removed and #40 newly eligible.
            BacklogScanSnapshot {
                active_owner_count: 0,
                active_owner_issues: BTreeSet::new(),
                eligible_items: vec![EligibleBacklogItem {
                    issue_number: 40,
                    subsystems: vec!["agent".to_string()],
                }],
                closed_items: vec![],
                malformed_row_count: 0,
            },
        ],
        vec![
            BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            },
            BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            },
            BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            },
        ],
    );
    let stages = FakeStageRunner::new(vec![Box::new(|_, req, _| {
        assert_eq!(req.stage, Stage::Readiness);
        Ok(ok_stage_result(
            StageOutput::Readiness(ReadinessOutput {
                schema_version: 1,
                stage: Stage::Readiness,
                summary: "Needs human clarification".to_string(),
                verdict: ReadinessVerdict::NeedsClarification,
                questions: vec![ReadinessQuestion {
                    id: "q1".to_string(),
                    topic: "Scope".to_string(),
                    question: "Clarify?".to_string(),
                    file_refs: vec![],
                    suggested_default: None,
                }],
                resolution_evidence: vec![],
                complexity_rationale: None,
                suggested_subtasks: vec![],
                acceptance_criteria_checked: vec![],
                assumptions: vec![],
            }),
            0.2,
        ))
    })]);
    let telemetry = RecordingTelemetry::new();
    let mut runner = IssueAgentRunner::new(
        FabricaConfig::default(),
        test_ctx(),
        RunnerPorts {
            github: gh.clone(),
            backlog: backlog.clone(),
            git: FakeGitWorkspace::new(),
            decomposition_planner: Arc::new(decomposition::FakePlanner::default()),
            stage_runner: stages,
            local_checks: FakeLocalChecks::new(vec![]),
            runtime: FakeRuntime::new(),
            telemetry: telemetry.clone(),
            metrics: Arc::new(NoopMetricsSinkPort),
            redactor: Arc::new(RwLock::new(SecretRedactor::new())),
        },
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::ReadinessBounced {
            issue_number: 40,
            verdict: ReadinessVerdict::NeedsClarification,
        }
    );

    let mutations = backlog.recorded_mutations.lock().unwrap();
    assert_eq!(mutations[0], BacklogMutation::reconcile_complete(39));
    assert_eq!(mutations[1], BacklogMutation::claim(40, "agent-alice"));

    let events = telemetry.events.lock().unwrap();
    let reconciled = events
        .iter()
        .find(|r| r.event == events::BACKLOG_RECONCILED)
        .expect("expected backlog.reconciled event");
    assert_eq!(reconciled.issue_number, Some(39));
    assert_eq!(reconciled.fields["backlog_issue"], json!(1));
    assert_eq!(reconciled.fields["had_owner"], json!(false));
    assert_eq!(
        reconciled.fields["previous_outcome"],
        json!("Ready for human merge: PR #99")
    );
}

#[tokio::test]
async fn stage1_reconciles_escalated_then_closed_row() {
    let mut gh_state = FakeGitHubState::default();
    let mut closed_issue = base_issue(52, &["maintainer-alice"], &[LABEL_NEEDS_HUMAN]);
    closed_issue.state = "closed".to_string();
    closed_issue.state_reason = None;
    gh_state.issues.insert(52, closed_issue);

    let gh = FakeGitHub::new(gh_state);
    let backlog = FakeBacklog::with_scans(
        vec![
            BacklogScanSnapshot {
                closed_items: vec![ClosedBacklogItem {
                    issue_number: 52,
                    had_owner: false,
                    outcome: "Needs human".to_string(),
                }],
                ..Default::default()
            },
            BacklogScanSnapshot::default(),
        ],
        vec![BacklogMutationStatus::Updated {
            verify_retries: 0,
            no_op: false,
        }],
    );
    let telemetry = RecordingTelemetry::new();
    let mut runner = IssueAgentRunner::new(
        FabricaConfig::default(),
        test_ctx(),
        RunnerPorts {
            github: gh,
            backlog: backlog.clone(),
            git: FakeGitWorkspace::new(),
            decomposition_planner: Arc::new(decomposition::FakePlanner::default()),
            stage_runner: FakeStageRunner::new(vec![]),
            local_checks: FakeLocalChecks::new(vec![]),
            runtime: FakeRuntime::new(),
            telemetry: telemetry.clone(),
            metrics: Arc::new(NoopMetricsSinkPort),
            redactor: Arc::new(RwLock::new(SecretRedactor::new())),
        },
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(outcome, CycleOutcome::Idle);
    assert_eq!(
        *backlog.recorded_mutations.lock().unwrap(),
        vec![BacklogMutation::reconcile_complete(52)]
    );
    let events = telemetry.events.lock().unwrap();
    let reconciled = events
        .iter()
        .find(|r| r.event == events::BACKLOG_RECONCILED)
        .expect("expected backlog.reconciled event");
    assert_eq!(reconciled.fields["previous_outcome"], json!("Needs human"));
}

#[tokio::test]
async fn stage1_reconciles_closed_row_with_leftover_owner_to_free_conwip_slot() {
    let mut gh_state = FakeGitHubState::default();
    let mut stale_owned = base_issue(60, &["agent-bob"], &[]);
    stale_owned.state = "closed".to_string();
    stale_owned.state_reason = Some("completed".to_string());
    gh_state.issues.insert(60, stale_owned);
    gh_state.issues.insert(61, base_issue(61, &[], &[]));

    let gh = FakeGitHub::new(gh_state);
    let backlog = FakeBacklog::with_scans(
        vec![
            // Repo-wide CONWIP is full (1/1) solely due to closed issue #60's leftover Owner.
            BacklogScanSnapshot {
                active_owner_count: 1,
                active_owner_issues: BTreeSet::from([60]),
                eligible_items: vec![EligibleBacklogItem {
                    issue_number: 61,
                    subsystems: vec!["agent".to_string()],
                }],
                closed_items: vec![ClosedBacklogItem {
                    issue_number: 60,
                    had_owner: true,
                    outcome: "In progress".to_string(),
                }],
                malformed_row_count: 0,
            },
            // After reconciling #60, CONWIP drops to 0/1 so #61 can be claimed.
            BacklogScanSnapshot {
                active_owner_count: 0,
                active_owner_issues: BTreeSet::new(),
                eligible_items: vec![EligibleBacklogItem {
                    issue_number: 61,
                    subsystems: vec!["agent".to_string()],
                }],
                closed_items: vec![],
                malformed_row_count: 0,
            },
        ],
        vec![
            BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            },
            BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            },
            BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            },
        ],
    );
    let stages = FakeStageRunner::new(vec![Box::new(|_, _, _| {
        Ok(ok_stage_result(
            StageOutput::Readiness(ReadinessOutput {
                schema_version: 1,
                stage: Stage::Readiness,
                summary: "Already done".to_string(),
                verdict: ReadinessVerdict::AlreadyResolved,
                questions: vec![],
                resolution_evidence: vec![ResolutionEvidence {
                    criterion: "Done".to_string(),
                    evidence: "On main".to_string(),
                    refs: vec![],
                }],
                complexity_rationale: None,
                suggested_subtasks: vec![],
                acceptance_criteria_checked: vec![],
                assumptions: vec![],
            }),
            0.1,
        ))
    })]);
    let mut cfg = FabricaConfig::default();
    cfg.limits.max_active_backlog_items = 1;

    let telemetry = RecordingTelemetry::new();
    let mut runner = IssueAgentRunner::new(
        cfg,
        test_ctx(),
        RunnerPorts {
            github: gh,
            backlog: backlog.clone(),
            git: FakeGitWorkspace::new(),
            decomposition_planner: Arc::new(decomposition::FakePlanner::default()),
            stage_runner: stages,
            local_checks: FakeLocalChecks::new(vec![]),
            runtime: FakeRuntime::new(),
            telemetry: telemetry.clone(),
            metrics: Arc::new(NoopMetricsSinkPort),
            redactor: Arc::new(RwLock::new(SecretRedactor::new())),
        },
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::ReadinessBounced {
            issue_number: 61,
            verdict: ReadinessVerdict::AlreadyResolved,
        }
    );

    let mutations = backlog.recorded_mutations.lock().unwrap();
    assert_eq!(mutations[0], BacklogMutation::reconcile_complete(60));
    assert_eq!(mutations[1], BacklogMutation::claim(61, "agent-alice"));
    let events = telemetry.events.lock().unwrap();
    let reconciled = events
        .iter()
        .find(|r| r.event == events::BACKLOG_RECONCILED)
        .expect("expected backlog.reconciled event");
    assert_eq!(reconciled.fields["had_owner"], json!(true));
}

#[tokio::test]
async fn stage1_reconciliation_is_idempotent_when_peer_already_removed_row() {
    let mut gh_state = FakeGitHubState::default();
    let mut closed_issue = base_issue(70, &[], &[]);
    closed_issue.state = "closed".to_string();
    closed_issue.state_reason = Some("completed".to_string());
    gh_state.issues.insert(70, closed_issue);

    let gh = FakeGitHub::new(gh_state);
    let backlog = FakeBacklog::with_scans(
        vec![
            BacklogScanSnapshot {
                closed_items: vec![ClosedBacklogItem {
                    issue_number: 70,
                    had_owner: false,
                    outcome: "Ready for human merge: PR #120".to_string(),
                }],
                ..Default::default()
            },
            BacklogScanSnapshot::default(),
        ],
        // Another agent already removed #70 before we acquired the lock.
        vec![BacklogMutationStatus::Updated {
            verify_retries: 0,
            no_op: true,
        }],
    );
    let telemetry = RecordingTelemetry::new();
    let mut runner = IssueAgentRunner::new(
        FabricaConfig::default(),
        test_ctx(),
        RunnerPorts {
            github: gh,
            backlog: backlog.clone(),
            git: FakeGitWorkspace::new(),
            decomposition_planner: Arc::new(decomposition::FakePlanner::default()),
            stage_runner: FakeStageRunner::new(vec![]),
            local_checks: FakeLocalChecks::new(vec![]),
            runtime: FakeRuntime::new(),
            telemetry: telemetry.clone(),
            metrics: Arc::new(NoopMetricsSinkPort),
            redactor: Arc::new(RwLock::new(SecretRedactor::new())),
        },
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(outcome, CycleOutcome::Idle);
    assert_eq!(
        *backlog.recorded_mutations.lock().unwrap(),
        vec![BacklogMutation::reconcile_complete(70)]
    );
    assert!(
        !telemetry
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.event == events::BACKLOG_RECONCILED),
        "no-op reconciliation must not emit duplicate backlog.reconciled event"
    );
}

#[tokio::test]
async fn stage1_reconciliation_skips_reopened_or_not_planned_issues_on_uncached_check() {
    let mut gh_state = FakeGitHubState::default();
    // #80 was reopened before uncached check.
    gh_state
        .issues
        .insert(80, base_issue(80, &["agent-bob"], &[]));
    // #81 was closed as NOT_PLANNED (must not silently unblock downstream rows).
    let mut not_planned = base_issue(81, &[], &[]);
    not_planned.state = "closed".to_string();
    not_planned.state_reason = Some("not_planned".to_string());
    gh_state.issues.insert(81, not_planned);

    let gh = FakeGitHub::new(gh_state);
    let backlog = FakeBacklog::new(
        BacklogScanSnapshot {
            closed_items: vec![
                ClosedBacklogItem {
                    issue_number: 80,
                    had_owner: true,
                    outcome: "In progress".to_string(),
                },
                ClosedBacklogItem {
                    issue_number: 81,
                    had_owner: false,
                    outcome: "Needs human".to_string(),
                },
            ],
            ..Default::default()
        },
        vec![],
    );
    let mut runner = IssueAgentRunner::new(
        FabricaConfig::default(),
        test_ctx(),
        RunnerPorts {
            github: gh,
            backlog: backlog.clone(),
            git: FakeGitWorkspace::new(),
            decomposition_planner: Arc::new(decomposition::FakePlanner::default()),
            stage_runner: FakeStageRunner::new(vec![]),
            local_checks: FakeLocalChecks::new(vec![]),
            runtime: FakeRuntime::new(),
            telemetry: RecordingTelemetry::new(),
            metrics: Arc::new(NoopMetricsSinkPort),
            redactor: Arc::new(RwLock::new(SecretRedactor::new())),
        },
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(outcome, CycleOutcome::Idle);
    assert!(
        backlog.recorded_mutations.lock().unwrap().is_empty(),
        "reopened and not_planned issues must not trigger BacklogMutation::Complete"
    );
}

#[tokio::test]
async fn stage1_reconciliation_bounds_work_per_poll_cycle() {
    let mut gh_state = FakeGitHubState::default();
    let mut closed_items = Vec::new();
    for num in 90..95 {
        let mut issue = base_issue(num, &[], &[]);
        issue.state = "closed".to_string();
        issue.state_reason = Some("completed".to_string());
        gh_state.issues.insert(num, issue);
        closed_items.push(ClosedBacklogItem {
            issue_number: num,
            had_owner: false,
            outcome: "Ready for human merge: PR #200".to_string(),
        });
    }

    let gh = FakeGitHub::new(gh_state);
    let backlog = FakeBacklog::with_scans(
        vec![
            BacklogScanSnapshot {
                closed_items,
                ..Default::default()
            },
            BacklogScanSnapshot::default(),
        ],
        vec![],
    );
    let mut runner = IssueAgentRunner::new(
        FabricaConfig::default(),
        test_ctx(),
        RunnerPorts {
            github: gh,
            backlog: backlog.clone(),
            git: FakeGitWorkspace::new(),
            decomposition_planner: Arc::new(decomposition::FakePlanner::default()),
            stage_runner: FakeStageRunner::new(vec![]),
            local_checks: FakeLocalChecks::new(vec![]),
            runtime: FakeRuntime::new(),
            telemetry: RecordingTelemetry::new(),
            metrics: Arc::new(NoopMetricsSinkPort),
            redactor: Arc::new(RwLock::new(SecretRedactor::new())),
        },
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(outcome, CycleOutcome::Idle);
    assert_eq!(
        *backlog.recorded_mutations.lock().unwrap(),
        vec![
            BacklogMutation::reconcile_complete(90),
            BacklogMutation::reconcile_complete(91),
            BacklogMutation::reconcile_complete(92),
        ],
        "reconciliation must cap mutations to MAX_CLOSED_BACKLOG_RECONCILIATIONS_PER_CYCLE"
    );
}

#[tokio::test]
async fn stage1_reconciliation_aborts_pass_without_commenting_on_acquire_exhausted() {
    let mut gh_state = FakeGitHubState::default();
    for num in [95, 96] {
        let mut issue = base_issue(num, &[], &[]);
        issue.state = "closed".to_string();
        issue.state_reason = Some("completed".to_string());
        gh_state.issues.insert(num, issue);
    }

    let gh = FakeGitHub::new(gh_state);
    let backlog = FakeBacklog::new(
        BacklogScanSnapshot {
            closed_items: vec![
                ClosedBacklogItem {
                    issue_number: 95,
                    had_owner: false,
                    outcome: "Ready for human merge: PR #210".to_string(),
                },
                ClosedBacklogItem {
                    issue_number: 96,
                    had_owner: false,
                    outcome: "Ready for human merge: PR #211".to_string(),
                },
            ],
            ..Default::default()
        },
        vec![BacklogMutationStatus::AcquireExhaustedProceeded],
    );
    let telemetry = RecordingTelemetry::new();
    let mut runner = IssueAgentRunner::new(
        FabricaConfig::default(),
        test_ctx(),
        RunnerPorts {
            github: gh.clone(),
            backlog: backlog.clone(),
            git: FakeGitWorkspace::new(),
            decomposition_planner: Arc::new(decomposition::FakePlanner::default()),
            stage_runner: FakeStageRunner::new(vec![]),
            local_checks: FakeLocalChecks::new(vec![]),
            runtime: FakeRuntime::new(),
            telemetry: telemetry.clone(),
            metrics: Arc::new(NoopMetricsSinkPort),
            redactor: Arc::new(RwLock::new(SecretRedactor::new())),
        },
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(outcome, CycleOutcome::Idle);
    assert_eq!(
        *backlog.recorded_mutations.lock().unwrap(),
        vec![BacklogMutation::reconcile_complete(95)],
        "reconciliation pass must abort after AcquireExhaustedProceeded without attempting #96"
    );
    assert!(
        gh.0.lock().unwrap().comments.is_empty(),
        "Stage 1 reconciliation must not post comments on closed issues"
    );
    assert!(
        !telemetry
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.event == events::BACKLOG_RECONCILED)
    );
}

#[tokio::test]
async fn stage1_reconciliation_aborts_pass_without_commenting_on_verification_failed() {
    let mut gh_state = FakeGitHubState::default();
    for num in [97, 98] {
        let mut issue = base_issue(num, &[], &[]);
        issue.state = "closed".to_string();
        issue.state_reason = Some("completed".to_string());
        gh_state.issues.insert(num, issue);
    }

    let gh = FakeGitHub::new(gh_state);
    let backlog = FakeBacklog::new(
        BacklogScanSnapshot {
            closed_items: vec![
                ClosedBacklogItem {
                    issue_number: 97,
                    had_owner: false,
                    outcome: "Ready for human merge: PR #212".to_string(),
                },
                ClosedBacklogItem {
                    issue_number: 98,
                    had_owner: false,
                    outcome: "Ready for human merge: PR #213".to_string(),
                },
            ],
            ..Default::default()
        },
        vec![BacklogMutationStatus::VerificationFailedProceeded {
            retries_attempted: 1,
        }],
    );
    let telemetry = RecordingTelemetry::new();
    let mut runner = IssueAgentRunner::new(
        FabricaConfig::default(),
        test_ctx(),
        RunnerPorts {
            github: gh.clone(),
            backlog: backlog.clone(),
            git: FakeGitWorkspace::new(),
            decomposition_planner: Arc::new(decomposition::FakePlanner::default()),
            stage_runner: FakeStageRunner::new(vec![]),
            local_checks: FakeLocalChecks::new(vec![]),
            runtime: FakeRuntime::new(),
            telemetry: telemetry.clone(),
            metrics: Arc::new(NoopMetricsSinkPort),
            redactor: Arc::new(RwLock::new(SecretRedactor::new())),
        },
    );

    let outcome = runner.run_once().await.unwrap();
    assert_eq!(outcome, CycleOutcome::Idle);
    assert_eq!(
        *backlog.recorded_mutations.lock().unwrap(),
        vec![BacklogMutation::reconcile_complete(97)],
        "reconciliation pass must abort after VerificationFailedProceeded without attempting #98"
    );
    assert!(
        gh.0.lock().unwrap().comments.is_empty(),
        "Stage 1 reconciliation must not post comments on closed issues"
    );
    assert!(
        !telemetry
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.event == events::BACKLOG_RECONCILED)
    );
}
