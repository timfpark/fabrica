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
    state.publish_error = Some(503);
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
        runner.run_once().await.unwrap(),
        CycleOutcome::Escalated {
            issue_number: 12,
            reason_code: "check_run_publish_failed".into(),
        }
    );
    assert_eq!(git.live_worktree_count(), 0);
    github.0.lock().unwrap().open_prs[0]
        .head_sha
        .clone_from(&pushed);
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(*git.pushed_branches.lock().unwrap(), ["issue/12-work"]);

    let state = github.0.lock().unwrap();
    let pr = &state.open_prs[0];
    assert_eq!(state.published.len(), 1);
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
    assert_eq!(
        escalation.fields["diagnostic_comment"]["comment_id"].to_string(),
        comments.last().unwrap().id
    );
    assert!(!escalation.fields.contains_key("checks"));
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

#[tokio::test]
async fn stage5a_records_copilot_dispositions_before_escalating() {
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
    assert_push_escalated(state, rework_git(), stages, AttemptType::Feedback, 0.5).await;
}

fn rework_state() -> FakeGitHubState {
    FakeGitHubState {
        issues: HashMap::from([(12, base_issue(12, &["agent-alpha"], &[]))]),
        open_prs: vec![make_pr(70, 12, "agent-alpha", &"b".repeat(40), &[], &[])],
        ..Default::default()
    }
}

#[tokio::test]
async fn stage5b_records_ci_fix_before_escalating() {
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
    let stages = FakeStageRunner::new(vec![Box::new(|_, req, budget| {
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
    })]);
    assert_push_escalated(state, rework_git(), stages, AttemptType::CiFix, 0.5).await;
}

#[tokio::test]
async fn stage5c_records_sync_before_escalating() {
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
    assert_push_escalated(
        state,
        git,
        FakeStageRunner::new(vec![]),
        AttemptType::Sync,
        0.0,
    )
    .await;
}
