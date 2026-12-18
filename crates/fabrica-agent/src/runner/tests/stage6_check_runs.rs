use super::*;

pub(super) fn approved_pr(head: &str) -> FakeGitHubState {
    let mut state = FakeGitHubState::default();
    let mut pr = make_pr(110, 13, "agent-alpha", head, &[], &[]);
    pr.head_ref = "feature".into();
    pr.closing_issues = Some(vec![13]);
    state.open_prs.push(pr);
    state
        .issues
        .insert(13, base_issue(13, &["agent-alpha"], &[]));
    state.pr_reviews.insert(
        110,
        vec![PrReview {
            id: 1,
            author: "maintainer".into(),
            author_association: AuthorAssociation::Member,
            state: "APPROVED".into(),
            commit_id: Some(head.into()),
            body: String::new(),
            submitted_at: None,
        }],
    );
    state
}

#[tokio::test]
async fn paired_hold_release_cannot_substitute_for_exact_head_human_approval() {
    let head = "d".repeat(40);
    let mut state = approved_pr(&head);
    state.hold_history = HashMap::from([(13, vec![]), (110, vec![])]);
    state
        .issues
        .get_mut(&13)
        .unwrap()
        .labels
        .push(LABEL_REQUIRE_HUMAN_MERGE.into());
    state.check_runs.insert(head, green_ci());
    state.write_permission_users.insert("operator".into());
    state.human_owner = Some("operator".into());
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        FakeGitWorkspace::new(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    );
    assert!(matches!(
        runner.run_once().await.unwrap(),
        CycleOutcome::HandedOffForHumanMerge { .. }
    ));
    {
        let mut state = github.0.lock().unwrap();
        state.open_prs[0].labels.clear();
        state
            .hold_history
            .get_mut(&110)
            .unwrap()
            .push(NeedsHumanEvent {
                id: 11001,
                applied: false,
                actor: Actor::human("operator"),
                created_at: Utc.with_ymd_and_hms(2026, 12, 10, 15, 2, 0).unwrap(),
            });
    }
    assert!(matches!(
        runner.run_once().await.unwrap(),
        CycleOutcome::HandedOffForHumanMerge { .. }
    ));
    assert!(
        telemetry
            .events()
            .iter()
            .any(|e| e.event == "issue.paired_hold" && e.fields["action"] == "released")
    );
    let state = github.0.lock().unwrap();
    assert_eq!(state.merge_pr_attempts, 0);
    assert!(state.issues[&13].has_any_label(&[LABEL_REQUIRE_HUMAN_MERGE]));
    assert!(state.issues[&13].has_any_label(&[LABEL_NEEDS_HUMAN]));
}

#[tokio::test]
async fn review_ci_none_requires_manual_merge_without_a_synthetic_pass() {
    let mut state = approved_pr(&"d".repeat(40));
    state.human_owner = Some("owner".into());
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut config = FabricaConfig::default();
    config.reconciliation.ci = Some(fabrica_core::config::ReviewCiPolicy::None);
    let mut runner = make_runner(
        config,
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        FakeGitWorkspace::new(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    );
    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::Escalated {
            issue_number: 13,
            reason_code: "ci_not_required".into()
        }
    );
    assert_eq!(github.0.lock().unwrap().merge_pr_attempts, 0);
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::CI_RUN_COMPLETED)
    );
}

#[tokio::test]
async fn stage5b_missing_merge_ci_times_out_only_on_the_approved_head() {
    let head = "d".repeat(40);
    let replacement = "e".repeat(40);
    for (fabrica_only, pushed) in [(false, false), (true, false), (false, true)] {
        let mut state = approved_pr(&head);
        state.human_owner = Some("owner".into());
        if fabrica_only {
            state.check_runs.insert(
                head.clone(),
                vec![make_check(
                    1,
                    "fabrica/local-check",
                    "completed",
                    Some("success"),
                    None,
                )],
            );
        }
        if pushed {
            // Tier 1 and Stage 5 capture the old head; the timeout refresh sees the push.
            state.pr_head_sha_on_get.insert(
                110,
                VecDeque::from([head.clone(), head.clone(), replacement.clone()]),
            );
        }
        let github = FakeGitHub::new(state);
        let git = FakeGitWorkspace::new();
        let telemetry = RecordingTelemetry::new();
        let mut config = FabricaConfig::default();
        config.polling.ci_timeout_seconds = 60;
        config.polling.ci_poll_interval_seconds = 30;
        let mut runner = make_runner(
            config,
            github.clone(),
            FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
            git.clone(),
            FakeStageRunner::new(vec![]),
            FakeLocalChecks::new(vec![]),
            FakeRuntime::new(),
            telemetry.clone(),
        );
        let outcome = runner.run_once().await.unwrap();
        let state = github.0.lock().unwrap();
        if pushed {
            assert_eq!(
                outcome,
                CycleOutcome::PrAwaitingReview {
                    issue_number: 13,
                    pr_number: 110,
                    head_sha: replacement.clone(),
                }
            );
            assert_eq!(state.check_runs_calls.last(), Some(&replacement));
            assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_REVIEW]);
            assert!(!state.issues[&13].has_any_label(&[LABEL_NEEDS_HUMAN]));
        } else {
            assert_eq!(
                outcome,
                CycleOutcome::Escalated {
                    issue_number: 13,
                    reason_code: "ci_timeout".into(),
                }
            );
            assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_HUMAN]);
            assert!(state.issues[&13].has_any_label(&[LABEL_NEEDS_HUMAN]));
            assert_ci_poll_wait(&telemetry, &head, "pr", true, 0, 0);
        }
        assert_eq!(state.merge_pr_attempts, 0);
        assert_eq!(git.live_worktree_count(), 0);
    }
}

#[tokio::test]
async fn delivery_drift_after_cycle_preflight_stops_dispatch_and_rediscovery() {
    type Drift = fn(&mut DeliveryEvidence);
    for change in [
        (|e: &mut DeliveryEvidence| e.granted.clear()) as Drift,
        |e| e.rules.clear(),
        |e| e.default_branch = "trunk".into(),
        |e| e.supported.clear(),
    ] {
        let head = "d".repeat(40);
        let mut state = approved_pr(&head);
        state.check_runs.insert(
            head,
            vec![make_check(1, "CI", "completed", Some("success"), Some(1))],
        );
        let github = FakeGitHub::new(state);
        let git = FakeGitWorkspace::new();
        let mut runner = make_runner(
            FabricaConfig::default(),
            github.clone(),
            FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
            git.clone(),
            FakeStageRunner::new(vec![]),
            FakeLocalChecks::new(vec![]),
            FakeRuntime::new(),
            RecordingTelemetry::new(),
        );
        let evidence = runner.read_delivery_evidence().await.unwrap();
        evidence.check(runner.config(), "main").unwrap();
        runner.delivery = Some(evidence);
        let pr = github.0.lock().unwrap().open_prs[0].clone();
        github.0.lock().unwrap().delivery_change = Some(change);
        assert!(matches!(
            runner.guard_delivery_dispatch(&pr).await,
            Err(AgentError::UnsupportedCapability(_))
        ));
        assert!(matches!(
            runner.run_once().await,
            Err(AgentError::UnsupportedCapability(_))
        ));
        assert_eq!(github.0.lock().unwrap().merge_pr_attempts, 0);
    }
}

#[tokio::test]
async fn delivery_check_rejects_new_required_context_after_gate_publication() {
    let head = "d".repeat(40);
    let mut state = approved_pr(&head);
    state.after_gate_publication = Some(|state| {
        state.delivery_change = Some(|e| {
            e.classic_checks
                .push(fabrica_core::governance::RequiredStatusCheck {
                    context: "new-required".into(),
                    integration_id: None,
                });
        });
    });
    state.check_runs.insert(
        head,
        vec![make_check(1, "CI", "completed", Some("success"), Some(1))],
    );
    let github = FakeGitHub::new(state);
    let git = FakeGitWorkspace::new();
    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git.clone(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    )
    .with_checks_write(true);
    assert!(
        matches!(runner.run_once().await, Err(AgentError::UnsupportedCapability(reason)) if reason.contains("changed"))
    );
    assert_eq!(github.0.lock().unwrap().merge_pr_attempts, 0);
    assert_eq!(git.live_worktree_count(), 0);
}

#[tokio::test]
async fn stage6_rechecks_live_evidence_after_gate_publication() {
    type Race = (&'static str, fn(&mut FakeGitHubState));
    let races: &[Race] = &[
        ("head", |g| g.open_prs[0].head_sha = "e".repeat(40)),
        ("link", |g| g.open_prs[0].closing_issues = Some(vec![99])),
        ("author", |g| g.open_prs[0].author = Some("other".into())),
        ("base", |g| g.open_prs[0].base_ref = "release".into()),
        ("closed", |g| g.open_prs[0].state = "closed".into()),
        ("closed issue", |g| {
            g.issues.get_mut(&13).unwrap().state = "closed".into();
        }),
        ("draft", |g| g.open_prs[0].is_draft = true),
        ("pr hold", |g| {
            g.open_prs[0].labels.push(LABEL_NEEDS_HUMAN.into());
        }),
        ("issue hold", |g| {
            g.issues
                .get_mut(&13)
                .unwrap()
                .labels
                .push(LABEL_NEEDS_HUMAN.into());
        }),
        ("pr gate", |g| {
            g.open_prs[0].labels.push(LABEL_REQUIRE_HUMAN_MERGE.into());
        }),
        ("issue gate", |g| {
            g.issues
                .get_mut(&13)
                .unwrap()
                .labels
                .push(LABEL_REQUIRE_HUMAN_MERGE.into());
        }),
        ("blocking review", |g| {
            g.pr_reviews.get_mut(&110).unwrap()[0].state = "CHANGES_REQUESTED".into();
        }),
        ("dismissed", |g| {
            g.pr_reviews.get_mut(&110).unwrap()[0].state = "DISMISSED".into();
        }),
        ("dismissed human", |g| {
            g.pr_reviews.get_mut(&110).unwrap()[0].state = "DISMISSED".into();
        }),
        ("permission", |g| g.write_permission_users.clear()),
        ("missing CI", |g| g.check_runs.clear()),
        ("pending check", |g| {
            let pending = make_check(2, "queue", "queued", None, None);
            g.check_runs.values_mut().next().unwrap().push(pending);
        }),
        ("pending status", |g| {
            let mut pending = make_check(2, "queue", "in_progress", None, None);
            pending.kind = CiCheckKind::CommitStatus;
            g.check_runs.values_mut().next().unwrap().push(pending);
        }),
    ];
    for &(name, change) in races {
        let head = "d".repeat(40);
        let mut state = approved_pr(&head);
        state.after_gate_publication = Some(change);
        if matches!(name, "permission" | "dismissed human") {
            state.open_prs[0]
                .labels
                .push(LABEL_REQUIRE_HUMAN_MERGE.into());
            state.write_permission_users.insert("maintainer".into());
        }
        if matches!(name, "dismissed human" | "blocking review") {
            let reviews = state.pr_reviews.get_mut(&110).unwrap();
            reviews.push(PrReview {
                id: 2,
                author: "peer[bot]".into(),
                ..reviews[0].clone()
            });
        }
        state.check_runs.insert(
            head,
            vec![make_check(1, "CI", "completed", Some("success"), Some(1))],
        );
        let github = FakeGitHub::new(state);
        let git = FakeGitWorkspace::new();
        let mut config = FabricaConfig::default();
        config.review.wait_for_ci = false;
        let mut runner = make_runner(
            config,
            github.clone(),
            FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
            git.clone(),
            FakeStageRunner::new(vec![Box::new(|_, req, _| {
                assert_eq!(req.stage, Stage::Followup);
                Ok(ok_stage_result(
                    StageOutput::Followup(FollowupOutput {
                        schema_version: 1,
                        stage: Stage::Followup,
                        summary: "No follow-ups".into(),
                        proposals: vec![],
                    }),
                    0.0,
                ))
            })]),
            FakeLocalChecks::new(vec![]),
            FakeRuntime::new(),
            RecordingTelemetry::new(),
        )
        .with_checks_write(true);
        let outcome = runner.run_once().await.unwrap();
        {
            let g = github.0.lock().unwrap();
            assert!(g.after_gate_publication.is_none(), "{name}");
            assert_eq!(g.merge_pr_attempts, 0, "{name}");
            assert_eq!(git.live_worktree_count(), 0, "{name}");
            match name {
                "pr gate" | "issue gate" | "permission" | "dismissed human" => {
                    assert!(
                        matches!(outcome, CycleOutcome::HandedOffForHumanMerge { .. }),
                        "{name}"
                    );
                    assert_eq!(g.published.last().unwrap()["conclusion"], "action_required");
                }
                "dismissed" => assert_eq!(g.open_prs[0].labels, [LABEL_NEEDS_REVIEW]),
                "pending status" | "pending check" | "missing CI" => {
                    assert_eq!(outcome, CycleOutcome::Idle);
                    assert_eq!(g.open_prs[0].labels, Vec::<String>::new());
                }
                _ => {}
            }
        }
        if name == "missing CI" {
            // Still absent at Tier 1 and through two polls of the resumed Stage 5b watch.
            {
                let mut state = github.0.lock().unwrap();
                state
                    .check_runs_sequence
                    .insert("d".repeat(40), VecDeque::from([vec![], vec![], vec![]]));
                state.check_runs.insert(
                    "d".repeat(40),
                    vec![make_check(2, "CI", "completed", Some("success"), Some(2))],
                );
            }
            assert!(matches!(
                runner.run_once().await.unwrap(),
                CycleOutcome::PrMergedAndCompleted { .. }
            ));
            assert_eq!(github.0.lock().unwrap().merged_prs[0].2, "d".repeat(40));
        }
    }
}

async fn run_gate_failure(
    mut state: FakeGitHubState,
    expected: CycleOutcome,
) -> (Arc<FakeGitHub>, Arc<RecordingTelemetry>) {
    let head = "d".repeat(40);
    state.human_owner = Some("maintainer".into());
    state.write_permission_users.insert("maintainer".into());
    state.issues.insert(
        13,
        base_issue(13, &["agent-alpha"], &[LABEL_REQUIRE_HUMAN_MERGE]),
    );
    state.open_prs = vec![make_pr(110, 13, "agent-alpha", &head, &[], &[])];
    state.pr_mergeable.insert(
        110,
        (Some(true), Some("clean".into()), Some("APPROVED".into())),
    );
    state.pr_reviews.insert(
        110,
        vec![PrReview {
            id: 1,
            author: "maintainer".into(),
            author_association: AuthorAssociation::Owner,
            state: "APPROVED".into(),
            commit_id: Some(head.clone()),
            body: "Approved".into(),
            submitted_at: None,
        }],
    );
    state.check_runs.insert(
        head,
        vec![make_check(1, "CI", "completed", Some("success"), Some(1))],
    );
    let github = FakeGitHub::new(state);
    let git = FakeGitWorkspace::new();
    let telemetry = RecordingTelemetry::new();
    let mut config = FabricaConfig::default();
    config.checks.github_check_runs.mode = GitHubCheckRunsMode::Enforce;
    let mut runner = make_runner(
        config,
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git.clone(),
        FakeStageRunner::new(vec![]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry.clone(),
    )
    .with_checks_write(true);
    runner
        .ports
        .redactor
        .write()
        .unwrap()
        .register_str("synthetic-private-value");

    assert_eq!(Box::pin(runner.run_once()).await.unwrap(), expected);
    assert_eq!(git.live_worktree_count(), 0);
    assert_eq!(
        Box::pin(runner.run_once()).await.unwrap(),
        CycleOutcome::Idle
    );
    {
        let state = github.0.lock().unwrap();
        assert_eq!(state.merged_prs.len(), 0);
        assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_HUMAN]);
        assert!(state.issues[&13].has_any_label(&[LABEL_NEEDS_HUMAN]));
        for number in [110, 13] {
            assert!(state.posted_comments.iter().any(|(n, body)| {
                *n == number
                    && body.contains("check_run_publish_failed")
                    && body.contains("fabrica/human-merge-gate")
                    && body.contains("publication denied: [REDACTED]")
            }));
        }
    }
    (github, telemetry)
}

#[tokio::test]
async fn stage6_gate_failure_escalates_before_merge_and_resumes_polling() {
    let (github, telemetry) = run_gate_failure(
        FakeGitHubState {
            human_gate_publish_error: Some(503),
            ..Default::default()
        },
        CycleOutcome::Escalated {
            issue_number: 13,
            reason_code: "check_run_publish_failed".into(),
        },
    )
    .await;
    let state = github.0.lock().unwrap();
    assert_eq!(state.merge_pr_attempts, 0);
    assert_eq!(state.published.len(), 1);
    let escalation = escalation_telemetry::assert_merge_escalation(
        &state,
        &telemetry,
        13,
        110,
        "check_run_publish_failed",
    );
    let failure = telemetry
        .events()
        .into_iter()
        .find(|event| event.event == events::CHECK_RUN_PUBLISH_FAILED)
        .unwrap();
    assert_eq!(escalation.stage, failure.stage);
    assert_eq!(escalation.issue_trace_id, failure.issue_trace_id);
    assert_eq!(escalation.head_sha, failure.head_sha);
}

#[tokio::test]
async fn stage6_gate_update_failure_preserves_manual_handoff_and_resumes_polling() {
    let (github, _) = run_gate_failure(
        FakeGitHubState {
            merge_pr_error: Some("HTTP 403: cannot merge without `workflows` permission".into()),
            publish_errors: VecDeque::from([None, Some(503)]),
            ..Default::default()
        },
        CycleOutcome::HandedOffForHumanMerge {
            issue_number: 13,
            pr_number: 110,
            matched_paths: vec![],
            has_label: true,
            assigned_to: Some("maintainer".into()),
        },
    )
    .await;
    let state = github.0.lock().unwrap();
    assert_eq!(state.merge_pr_attempts, 1);
    assert_eq!(state.published.len(), 2);
    assert!(state.posted_comments.iter().any(|(n, body)| {
        *n == 110
            && body.contains("missing `workflows` permission")
            && body.contains("**manual merge is required**")
    }));
}
