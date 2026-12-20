use super::*;
use fabrica_core::attempt::{AttemptType, parse_attempt_markers};

async fn assert_push_escalated(
    mut state: FakeGitHubState,
    git: Arc<FakeGitWorkspace>,
    stages: Arc<FakeStageRunner>,
    kind: AttemptType,
    credits: f64,
) {
    let pushed = "c".repeat(40);
    if state.human_gate_publish_error.is_none() {
        state.publish_error = Some(503);
    }
    state.human_owner = Some("maintainer-alice".into());
    state.open_prs[0].body.push_str(
        "\n\n## Validation\n\n- **Runner local gate (`runner_gate`):** passed - [fabrica/local-check](https://github.com/example/repo/runs/1)\n",
    );
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut runner = suggestion_runner(
        github.clone(),
        git.clone(),
        stages,
        FakeLocalChecks::new(vec![gate_result(true, 0, "ok")]),
        telemetry.clone(),
    )
    .with_checks_write(true);
    runner.config.checks.github_check_runs.mode = GitHubCheckRunsMode::Enforce;
    runner
        .ports
        .redactor
        .write()
        .unwrap()
        .register_str("synthetic-private-value");

    assert_eq!(
        Box::pin(runner.run_once()).await.unwrap(),
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "check_run_publish_failed".into(),
        }
    );
    assert_eq!(git.live_worktree_count(), 0);
    github.0.lock().unwrap().open_prs[0]
        .head_sha
        .clone_from(&pushed);
    assert_eq!(
        Box::pin(runner.run_once()).await.unwrap(),
        CycleOutcome::Idle
    );
    assert_eq!(*git.pushed_branches.lock().unwrap(), ["issue/12-work"]);

    let state = github.0.lock().unwrap();
    let pr = &state.open_prs[0];
    assert_eq!(state.published[0]["name"], "fabrica/local-check");
    assert_eq!(state.published[0]["head_sha"], pushed);
    assert!(!state.check_runs_calls.contains(&pushed));
    assert_eq!(pr.labels, [LABEL_NEEDS_HUMAN]);
    assert_eq!(state.issues[&12].labels, [LABEL_NEEDS_HUMAN]);
    assert!(!pr.body.contains("[fabrica/local-check]"));
    assert!(!pr.body.contains("passed"));
    let comments = &state.pr_conversation_comments[&70];
    let markers: Vec<_> = comments
        .iter()
        .flat_map(|c| parse_attempt_markers(&c.body))
        .collect();
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].attempt_type, kind);
    assert_eq!(markers[0].head, pushed);
    assert_eq!(markers[0].from, Some("b".repeat(40)));
    assert_eq!(markers[0].count, 1);
    let counts = evaluate_pr_attempt_counts(
        "agent-alpha",
        &pr.head_sha,
        comments,
        &[],
        &[],
        &runner.config.trusted_actor_policy("agent-alpha"),
    )
    .counts;
    assert_eq!(
        counts.feedback_attempts,
        u32::from(kind == AttemptType::Feedback)
    );
    assert_eq!(
        counts.ci_fix_attempts,
        u32::from(kind == AttemptType::CiFix)
    );
    assert_eq!(counts.sync_attempts, u32::from(kind == AttemptType::Sync));
    assert!((counts.cumulative_credits - credits).abs() < f64::EPSILON);
    let diagnostic = &comments.last().unwrap().body;
    assert!(diagnostic.contains("check_run_publish_failed"));
    assert!(diagnostic.contains(&pushed));
    assert!(diagnostic.contains("publication denied: [REDACTED]"));
    assert!(!diagnostic.contains("synthetic-private-value"));
    let escalation = super::escalation_telemetry::only_escalation(&telemetry);
    assert_eq!(escalation.head_sha.as_ref(), Some(&pushed));
    if kind == AttemptType::Sync {
        assert!(diagnostic.contains("- **Stage:** `conflict_resolution`"));
        assert_eq!(escalation.stage, Some(Stage::ConflictResolution.into()));
    }
    assert_eq!(
        escalation.fields["diagnostic_comment"]["comment_id"].to_string(),
        comments.last().unwrap().id
    );
    if state.human_gate_publish_error.is_some() {
        assert_eq!(state.published.len(), 2);
        assert_eq!(state.published[1]["name"], "fabrica/human-merge-gate");
        assert_eq!(
            escalation.fields.get("checks"),
            Some(&json!([{"check_kind": "check_run", "check_id": 123}]))
        );
    } else {
        assert_eq!(state.published.len(), 1);
        assert!(!escalation.fields.contains_key("checks"));
    }
    if kind == AttemptType::Feedback {
        assert_eq!(state.thread_replies.len(), 1);
        assert!(state.thread_replies[0].2.contains(&pushed));
        assert_eq!(state.resolved_threads, [(70, "thread".into())]);
        assert!(
            telemetry.events().iter().any(
                |e| e.event == events::FEEDBACK_COMPLETED && e.fields["implemented_count"] == 1
            )
        );
    }
}

#[tokio::test]
async fn stage5a_records_peer_suggestion_before_escalating() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lib.rs"), "old\nlines\nend\n").unwrap();
    let git = FakeGitWorkspace::new();
    git.reconstruction_paths
        .lock()
        .unwrap()
        .push_back(dir.path().to_owned());
    assert_push_escalated(
        suggestion_state(),
        git,
        FakeStageRunner::new(vec![]),
        AttemptType::Feedback,
        0.0,
    )
    .await;
}

fn rework_git() -> Arc<FakeGitWorkspace> {
    let git = FakeGitWorkspace::new();
    let mut heads = VecDeque::from(["b".repeat(40)]);
    heads.extend(std::iter::repeat_n("c".repeat(40), 4));
    *git.head_shas.lock().unwrap() = heads;
    git
}

fn feedback_fixture() -> (FakeGitHubState, Arc<FakeStageRunner>) {
    let mut state = suggestion_state();
    state.pr_reviews.clear();
    state.pr_review_threads.get_mut(&70).unwrap()[0].comments[0].author = "maintainer".into();
    let stages = FakeStageRunner::new(vec![Box::new(|_, req, budget| {
        assert_eq!(req.stage, Stage::Feedback);
        budget.record_spend(0.5);
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Fixed inline feedback.".into(),
                status: FeedbackStatus::Addressed,
                dispositions: vec![FeedbackDisposition {
                    thread_id: "thread".into(),
                    action: DispositionAction::Implemented,
                    rationale: "Fixed edge case.".into(),
                    commit_sha: Some("c".repeat(40)),
                }],
                commits_created: true,
                pr_title: None,
                pr_summary_bullets: None,
                blocking_reason: None,
            }),
            0.5,
        ))
    })]);
    (state, stages)
}

#[tokio::test]
async fn stage5a_records_copilot_dispositions_before_escalating() {
    let (state, stages) = feedback_fixture();
    assert_push_escalated(state, rework_git(), stages, AttemptType::Feedback, 0.5).await;
}

#[tokio::test]
async fn stage5a_reports_published_local_check_on_feedback_gate_failure() {
    let (mut state, stages) = feedback_fixture();
    state.human_gate_publish_error = Some(503);
    assert_push_escalated(state, rework_git(), stages, AttemptType::Feedback, 0.5).await;
}

fn rework_state() -> FakeGitHubState {
    FakeGitHubState {
        issues: HashMap::from([(12, base_issue(12, &["agent-alpha"], &[]))]),
        open_prs: vec![make_pr(70, 12, "agent-alpha", &"b".repeat(40), &[], &[])],
        ..Default::default()
    }
}

fn ci_fix_fixture() -> (FakeGitHubState, Arc<FakeStageRunner>) {
    let mut state = rework_state();
    state.open_prs[0].labels.push(LABEL_NEEDS_REVIEW.into());
    state.check_runs.insert(
        "b".repeat(40),
        vec![make_check(1, "CI", "completed", Some("failure"), Some(901))],
    );
    state.check_runs.insert(
        "main".into(),
        vec![make_check(2, "CI", "completed", Some("success"), Some(900))],
    );
    state.failed_run_logs.insert(901, "assertion failed".into());
    (state, fixed_ci_stage())
}

fn fixed_ci_stage() -> Arc<FakeStageRunner> {
    FakeStageRunner::new(vec![Box::new(|_, req, budget| {
        assert_eq!(req.stage, Stage::CiFix);
        budget.record_spend(0.5);
        Ok(ok_stage_result(
            StageOutput::CiFix(CiFixOutput {
                schema_version: 1,
                stage: Stage::CiFix,
                summary: "Fixed assertion.".into(),
                status: CiFixStatus::Fixed,
                root_cause: Some("Off-by-one".into()),
                failing_checks: vec!["CI".into()],
                changes_summary: Some("Fixed boundary check".into()),
                tests_run: vec![],
                blocking_reason: None,
            }),
            0.5,
        ))
    })])
}

#[tokio::test]
async fn stage5b_records_ci_fix_before_escalating() {
    let (state, stages) = ci_fix_fixture();
    assert_push_escalated(state, rework_git(), stages, AttemptType::CiFix, 0.5).await;
}

#[tokio::test]
async fn stage5b_reports_published_local_check_on_ci_fix_gate_failure() {
    let (mut state, stages) = ci_fix_fixture();
    state.human_gate_publish_error = Some(503);
    assert_push_escalated(state, rework_git(), stages, AttemptType::CiFix, 0.5).await;
}

#[tokio::test]
async fn pre_review_ci_fix_rechecks_the_pushed_head_before_returning_to_ready() {
    let (mut state, stages) = ci_fix_fixture();
    state
        .mergeability_after_push
        .push_back((Some(true), Some("behind".into()), None));
    let github = FakeGitHub::new(state);
    let git = rework_git();
    let synced = "d".repeat(40);
    git.origin_main_ancestors.lock().unwrap().push_back(false);
    git.head_shas
        .lock()
        .unwrap()
        .extend(std::iter::repeat_n(synced.clone(), 3));
    *git.merge_results.lock().unwrap() = VecDeque::from([MergeOriginMainResult::MergedCleanly {
        new_head_sha: synced.clone(),
    }]);
    let checks = FakeLocalChecks::new(vec![gate_result(true, 0, ""), gate_result(true, 0, "")]);
    let mut runner = suggestion_runner(
        github.clone(),
        git.clone(),
        stages,
        checks.clone(),
        RecordingTelemetry::new(),
    );
    runner.config.review.wait_for_ci = false;
    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PrAwaitingReview {
            issue_number: 12,
            pr_number: 70,
            head_sha: synced,
        }
    );
    let state = github.0.lock().unwrap();
    assert_eq!(state.draft_transitions, [(70, true), (70, false)]);
    assert_eq!(git.pushed_branches.lock().unwrap().len(), 2);
    assert_eq!(checks.calls.lock().unwrap().len(), 2);
    assert_eq!(state.merge_pr_attempts, 0);
}

#[tokio::test]
async fn pre_review_discards_sync_if_the_head_moves_during_local_work() {
    let (mut state, git) = sync_fixture();
    state.pr_reviews.clear();
    let old = state.open_prs[0].head_sha.clone();
    state.pr_head_sha_on_get.insert(
        70,
        VecDeque::from([old.clone(), old.clone(), old, "e".repeat(40)]),
    );
    let github = FakeGitHub::new(state);
    let checks = FakeLocalChecks::new(vec![gate_result(true, 0, "")]);
    let mut runner = suggestion_runner(
        github.clone(),
        git.clone(),
        FakeStageRunner::new(vec![]),
        checks.clone(),
        RecordingTelemetry::new(),
    );
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(checks.calls.lock().unwrap().len(), 1);
    assert!(git.pushed_branches.lock().unwrap().is_empty());
    let state = github.0.lock().unwrap();
    assert_eq!(state.added_labels, []);
    assert_eq!(state.posted_comments, []);
}

fn sync_fixture() -> (FakeGitHubState, Arc<FakeGitWorkspace>) {
    let mut state = rework_state();
    state.pr_mergeable.insert(
        70,
        (Some(true), Some("behind".into()), Some("APPROVED".into())),
    );
    state.pr_reviews.insert(
        70,
        vec![PrReview {
            id: 1,
            author: "agent-beta".into(),
            author_association: AuthorAssociation::Member,
            state: "APPROVED".into(),
            commit_id: Some("b".repeat(40)),
            body: String::new(),
            submitted_at: None,
        }],
    );
    state.check_runs.insert(
        "b".repeat(40),
        vec![make_check(1, "CI", "completed", Some("success"), Some(901))],
    );
    let git = rework_git();
    git.origin_main_ancestors.lock().unwrap().push_back(false);
    git.merge_results
        .lock()
        .unwrap()
        .push_back(MergeOriginMainResult::MergedCleanly {
            new_head_sha: "c".repeat(40),
        });
    (state, git)
}

#[tokio::test]
async fn stage5b_pending_ci_syncs_a_new_conflict_or_keeps_the_original_deadline() {
    for conflict in [false, true] {
        let (mut state, git) = sync_fixture();
        state.pr_mergeable.insert(
            70,
            (Some(true), Some("clean".into()), Some("APPROVED".into())),
        );
        state.check_runs.insert(
            "b".repeat(40),
            vec![make_check(1, "CI", "in_progress", None, Some(901))],
        );
        if conflict {
            state.on_first_check = Some(|state| {
                state.pr_mergeable.insert(
                    70,
                    (Some(false), Some("dirty".into()), Some("APPROVED".into())),
                );
            });
        }
        let issue = state.issues[&12].clone();
        let github = FakeGitHub::new(state);
        let runtime = FakeRuntime::new();
        let mut config = FabricaConfig::default();
        config.polling.ci_timeout_seconds = 65;
        let runner = make_runner(
            config,
            github.clone(),
            FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
            git.clone(),
            FakeStageRunner::new(vec![]),
            FakeLocalChecks::new(vec![gate_result(true, 0, "")]),
            runtime.clone(),
            RecordingTelemetry::new(),
        );
        let detail = github.get_pr_uncached(&runner.ctx.repo, 70).await.unwrap();
        let outcome = Box::pin(runner.execute_stage5_convergence(issue, detail, None))
            .await
            .unwrap();
        let sleeps = runtime.sleeps.lock().unwrap();
        if conflict {
            assert_eq!(*sleeps, [Duration::from_secs(30)]);
            assert_eq!(
                outcome,
                CycleOutcome::PrAwaitingReview {
                    issue_number: 12,
                    pr_number: 70,
                    head_sha: "c".repeat(40),
                }
            );
            let state = github.0.lock().unwrap();
            let markers: Vec<_> = state.pr_conversation_comments[&70]
                .iter()
                .flat_map(|comment| parse_attempt_markers(&comment.body))
                .collect();
            assert_eq!(markers.len(), 1);
            assert_eq!(markers[0].attempt_type, AttemptType::Sync);
        } else {
            assert_eq!(*sleeps, [30, 30, 5].map(Duration::from_secs));
            assert_eq!(
                outcome,
                CycleOutcome::Escalated {
                    issue_number: 12,
                    reason_code: "ci_timeout".into(),
                }
            );
            assert!(git.pushed_branches.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn stage5c_publishes_local_repair_only_if_it_preserves_the_pinned_target() {
    for preserves_target in [true, false] {
        let (state, git) = sync_fixture();
        let github = FakeGitHub::new(state);
        let merged = "c".repeat(40);
        let repaired = "d".repeat(40);
        *git.head_shas.lock().unwrap() = VecDeque::from([
            "b".repeat(40),
            merged.clone(),
            merged,
            repaired.clone(),
            repaired.clone(),
            repaired.clone(),
        ]);
        git.origin_main_ancestors
            .lock()
            .unwrap()
            .extend([true, preserves_target]);
        let checks = FakeLocalChecks::new(vec![
            gate_result(false, 1, "assertion failed"),
            gate_result(true, 0, "ok"),
        ]);
        let mut runner = suggestion_runner(
            github.clone(),
            git.clone(),
            fixed_ci_stage(),
            checks.clone(),
            RecordingTelemetry::new(),
        )
        .with_checks_write(true);

        let outcome = runner.run_once().await.unwrap();
        assert_eq!(checks.calls.lock().unwrap().len(), 2);
        assert_eq!(git.live_worktree_count(), 0);
        let state = github.0.lock().unwrap();
        let markers: Vec<_> = state.pr_conversation_comments[&70]
            .iter()
            .flat_map(|c| parse_attempt_markers(&c.body))
            .collect();
        if preserves_target {
            assert_eq!(
                outcome,
                CycleOutcome::PrAwaitingReview {
                    issue_number: 12,
                    pr_number: 70,
                    head_sha: repaired.clone(),
                }
            );
            assert_eq!(*git.pushed_branches.lock().unwrap(), ["issue/12-work"]);
            assert_eq!(state.open_prs[0].head_sha, repaired);
            assert_eq!(state.published[0]["head_sha"], repaired);
            assert_eq!(markers.len(), 1);
            assert_eq!(markers[0].attempt_type, AttemptType::Sync);
            assert_eq!(markers[0].head, repaired);
        } else {
            assert_eq!(
                outcome,
                CycleOutcome::Escalated {
                    issue_number: 12,
                    reason_code: "contract_violation".into(),
                }
            );
            assert_eq!(state.draft_transitions, []);
            assert!(git.pushed_branches.lock().unwrap().is_empty());
            assert_eq!(state.published, Vec::<serde_json::Value>::new());
            assert_eq!(markers, []);
        }
    }
}

#[tokio::test]
async fn pre_review_stage3_withholds_queue_on_a_conflict_after_unknown_mergeability() {
    let mut state = FakeGitHubState::default();
    state
        .issues
        .insert(12, base_issue(12, &["agent-alpha"], &[]));
    state.pr_mergeable_on_get.insert(
        100,
        VecDeque::from([
            (None, None, None),
            (Some(false), Some("dirty".into()), None),
        ]),
    );
    let github = FakeGitHub::new(state);
    let mut runner = make_runner(
        FabricaConfig::default(),
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        FakeGitWorkspace::new(),
        ready_and_impl_stage_runner(),
        FakeLocalChecks::new(vec![gate_result(true, 0, "")]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );
    runner.config.review.wait_for_ci = false;
    assert!(matches!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PrOpened { .. }
    ));
    let state = github.0.lock().unwrap();
    assert!(state.pr_mergeable_on_get[&100].is_empty());
    assert!(
        !state
            .added_labels
            .iter()
            .any(|(number, labels)| *number == 100 && labels.contains(&LABEL_NEEDS_REVIEW.into()))
    );
}

#[tokio::test]
async fn pre_review_sync_respects_claims_repairs_without_ci_and_shares_durable_limit() {
    for draft in [false, true] {
        let (mut state, git) = sync_fixture();
        state.pr_reviews.clear();
        state
            .pr_mergeable
            .insert(70, (Some(false), Some("dirty".into()), None));
        state.check_runs.clear();
        let pr = &mut state.open_prs[0];
        pr.labels.push(LABEL_NEEDS_REVIEW.into());
        pr.is_draft = draft;
        if !draft {
            pr.assignees.push("agent-beta".into());
            state.check_runs.insert(
                pr.head_sha.clone(),
                vec![make_check(1, "CI", "queued", None, None)],
            );
        }
        let github = FakeGitHub::new(state);
        let checks = FakeLocalChecks::new(vec![gate_result(true, 0, "")]);
        let author = || {
            let mut cfg = FabricaConfig::default();
            cfg.limits.max_sync_attempts = 1;
            make_runner(
                cfg,
                github.clone(),
                FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
                git.clone(),
                FakeStageRunner::new(vec![]),
                checks.clone(),
                FakeRuntime::new(),
                RecordingTelemetry::new(),
            )
        };
        if !draft {
            assert_eq!(author().run_once().await.unwrap(), CycleOutcome::Idle);
            assert!(git.pushed_branches.lock().unwrap().is_empty());
            let mut state = github.0.lock().unwrap();
            assert_eq!(state.open_prs[0].assignees, ["agent-beta"]);
            state.open_prs[0].assignees.clear();
        }
        let synced = "c".repeat(40);
        assert_eq!(
            author().run_once().await.unwrap(),
            CycleOutcome::PrAwaitingReview {
                issue_number: 12,
                pr_number: 70,
                head_sha: synced.clone()
            }
        );
        assert_eq!(checks.calls.lock().unwrap().len(), 1);
        {
            let mut state = github.0.lock().unwrap();
            assert!(state.open_prs[0].is_draft);
            assert!(!state.draft_transitions.contains(&(70, false)));
            assert_eq!(state.open_prs[0].head_sha, synced);
            state.open_prs[0].labels.clear();
            state.open_prs[0].is_draft = false;
            state
                .pr_mergeable
                .insert(70, (Some(true), Some("behind".into()), None));
            state.pr_reviews.insert(
                70,
                vec![PrReview {
                    id: 2,
                    author: "agent-beta".into(),
                    author_association: AuthorAssociation::Member,
                    state: "APPROVED".into(),
                    commit_id: Some(synced.clone()),
                    body: "Approved".into(),
                    submitted_at: None,
                }],
            );
            state.check_runs.insert(
                synced,
                vec![make_check(2, "CI", "completed", Some("success"), None)],
            );
        }
        assert_eq!(
            author().run_once().await.unwrap(),
            CycleOutcome::Escalated {
                issue_number: 12,
                reason_code: "max_sync_attempts_exceeded".into()
            }
        );
        assert_eq!(git.pushed_branches.lock().unwrap().len(), 1);
        assert!(
            github.0.lock().unwrap().open_prs[0]
                .labels
                .contains(&LABEL_NEEDS_HUMAN.into())
        );
    }
}

#[tokio::test]
async fn stage5c_records_sync_before_escalating() {
    let (state, git) = sync_fixture();
    assert_push_escalated(
        state,
        git,
        FakeStageRunner::new(vec![]),
        AttemptType::Sync,
        0.0,
    )
    .await;
}

#[tokio::test]
async fn stage5c_reports_published_local_check_on_sync_gate_failure() {
    let (mut state, git) = sync_fixture();
    state.human_gate_publish_error = Some(503);
    assert_push_escalated(
        state,
        git,
        FakeStageRunner::new(vec![]),
        AttemptType::Sync,
        0.0,
    )
    .await;
}

// Exercise the dispatch boundary directly: run_once still rejects delegated policies.
async fn plan_on_trunk(
    mut cfg: FabricaConfig,
    github: &Arc<FakeGitHub>,
    git: &Arc<FakeGitWorkspace>,
    checks: &Arc<FakeLocalChecks>,
    runtime: Arc<FakeRuntime>,
) -> Result<CycleOutcome, AgentError> {
    cfg.merge.update_branch = fabrica_core::config::BranchUpdatePolicy::ServerFirst;
    github.0.lock().unwrap().open_prs[0].base_ref = "trunk".into();
    let runner = make_runner_with_default_branch(
        cfg,
        "trunk",
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git.clone(),
        FakeStageRunner::new(vec![]),
        checks.clone(),
        runtime,
        RecordingTelemetry::new(),
    );
    let detail = github.get_pr_uncached(&runner.ctx.repo, 70).await?;
    let result = Box::pin(runner.execute_stage5_convergence(
        base_issue(12, &["agent-alpha"], &[]),
        detail,
        None,
    ))
    .await;
    assert_eq!(git.live_worktree_count(), 0);
    assert_eq!(github.0.lock().unwrap().merge_pr_attempts, 0);
    result
}

#[tokio::test]
async fn stage5c_server_candidate_and_exhausted_budget_need_no_checkout() {
    for exhausted in [false, true] {
        let (state, git) = sync_fixture();
        let github = FakeGitHub::new(state);
        let checks = FakeLocalChecks::new(vec![]);
        let mut cfg = FabricaConfig::default();
        cfg.checks.local_command = None;
        if exhausted {
            cfg.limits.max_sync_attempts = 0;
        }
        let result = plan_on_trunk(cfg, &github, &git, &checks, FakeRuntime::new()).await;
        assert_eq!(git.reconstructed_worktree_count.load(Ordering::SeqCst), 0);
        assert_eq!(git.merge_origin_main_calls.load(Ordering::SeqCst), 0);
        assert!(git.pushed_branches.lock().unwrap().is_empty());
        assert!(checks.calls.lock().unwrap().is_empty());
        let state = github.0.lock().unwrap();
        assert_eq!(state.draft_transitions, []);
        if exhausted {
            assert_eq!(
                result.unwrap(),
                CycleOutcome::Escalated {
                    issue_number: 12,
                    reason_code: "max_sync_attempts_exceeded".into(),
                }
            );
        } else {
            assert!(matches!(result, Err(AgentError::UnsupportedCapability(_))));
            assert_eq!(state.posted_comments, []);
        }
    }
}

#[tokio::test]
async fn stage5c_requires_local_verification_before_publishing() {
    for passed in [false, true] {
        let (state, git) = sync_fixture();
        let github = FakeGitHub::new(state);
        let checks = FakeLocalChecks::new(vec![gate_result(passed, i32::from(!passed), "test")]);
        let mut cfg = FabricaConfig::default();
        cfg.limits.max_local_fix_attempts = 0;
        let outcome = plan_on_trunk(cfg, &github, &git, &checks, FakeRuntime::new())
            .await
            .unwrap();
        assert_eq!(git.reconstructed_worktree_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            *checks.calls.lock().unwrap(),
            [("./tools/check".into(), CacheState::Cold)]
        );
        let state = github.0.lock().unwrap();
        if passed {
            assert_eq!(*git.pushed_branches.lock().unwrap(), ["issue/12-work"]);
            assert_eq!(state.draft_transitions, [(70, true)]);
            assert_eq!(
                outcome,
                CycleOutcome::PrAwaitingReview {
                    issue_number: 12,
                    pr_number: 70,
                    head_sha: "c".repeat(40)
                }
            );
            assert!(
                state
                    .posted_comments
                    .iter()
                    .any(|(_, body)| body.contains("origin/trunk") && body.contains("type=sync"))
            );
        } else {
            assert!(git.pushed_branches.lock().unwrap().is_empty());
            assert_eq!(state.draft_transitions, []);
            assert_eq!(
                outcome,
                CycleOutcome::Escalated {
                    issue_number: 12,
                    reason_code: "local_check_failed".into()
                }
            );
        }
    }
}

#[tokio::test]
async fn stage5c_non_textual_conflict_aborts_without_resolution_or_publication() {
    let (mut state, git) = sync_fixture();
    state
        .pr_mergeable
        .insert(70, (Some(false), Some("dirty".into()), None));
    *git.merge_results.lock().unwrap() =
        VecDeque::from([MergeOriginMainResult::NonTextualConflicts]);
    let github = FakeGitHub::new(state);
    let checks = FakeLocalChecks::new(vec![]);
    let outcome = plan_on_trunk(
        FabricaConfig::default(),
        &github,
        &git,
        &checks,
        FakeRuntime::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        outcome,
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "conflict_unresolvable".into(),
        }
    );
    assert_eq!(git.merge_aborted_count.load(Ordering::SeqCst), 1);
    assert!(git.pushed_branches.lock().unwrap().is_empty());
    assert!(checks.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stage5c_missing_state_polls_then_syncs_locally_without_claiming_a_pass() {
    let (mut state, git) = sync_fixture();
    state.pr_mergeable.insert(70, (Some(true), None, None));
    state.open_prs[0]
        .body
        .push_str("\n\n## Validation\n\n- **Runner local gate (`runner_gate`):** passed\n");
    let github = FakeGitHub::new(state);
    let checks = FakeLocalChecks::new(vec![]);
    let mut cfg = FabricaConfig::default();
    cfg.checks.local_command = None;
    let runtime = FakeRuntime::new();
    let outcome = plan_on_trunk(cfg, &github, &git, &checks, runtime.clone())
        .await
        .unwrap();
    assert!(matches!(outcome, CycleOutcome::PrAwaitingReview { .. }));
    assert_eq!(*runtime.sleeps.lock().unwrap(), [Duration::from_secs(2); 3]);
    assert_eq!(git.merge_origin_main_calls.load(Ordering::SeqCst), 1);
    assert_eq!(*git.pushed_branches.lock().unwrap(), ["issue/12-work"]);
    assert!(checks.calls.lock().unwrap().is_empty());
    let state = github.0.lock().unwrap();
    assert!(
        state
            .posted_comments
            .iter()
            .any(|(_, body)| body.contains("Skipped local checks") && body.contains("type=sync"))
    );
    assert!(state.open_prs[0].body.contains("Skipped"));
    assert!(!state.open_prs[0].body.contains("passed"));
}
