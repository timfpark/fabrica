use super::*;

#[tokio::test]
async fn stage4_final_check_failure_frees_author_capacity_without_mutating_peer_backlog() {
    let mut state = stage4_final_check_state();
    state.issues.insert(13, base_issue(13, &[], &[]));
    let github = FakeGitHub::new(state);
    let backlog = FakeBacklog::new(
        BacklogScanSnapshot {
            active_owner_count: 1,
            active_owner_issues: BTreeSet::from([12]),
            eligible_items: vec![EligibleBacklogItem {
                issue_number: 13,
                subsystems: vec!["agent".into()],
            }],
            ..Default::default()
        },
        vec![],
    );
    let mut reviewer = stage4_check_runner(
        &github,
        &RecordingTelemetry::new(),
        ReviewVerdict::RequestChanges,
        1,
    );
    reviewer.ports.backlog = backlog.clone();
    assert!(matches!(
        reviewer.run_once().await.unwrap(),
        CycleOutcome::PeerReviewFailed {
            escalated: true,
            ..
        }
    ));
    assert!(backlog.recorded_mutations.lock().unwrap().is_empty());

    let mut author = make_runner(
        FabricaConfig::default(),
        github.clone(),
        backlog,
        FakeGitWorkspace::new(),
        ready_and_impl_stage_runner(),
        FakeLocalChecks::new(vec![gate_result(true, 0, "ok")]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );
    author.ctx.agent_login = "agent-beta".into();
    author.config.limits.max_active_issues_per_agent = 1;
    assert!(matches!(
        author.run_once().await.unwrap(),
        CycleOutcome::PrOpened {
            issue_number: 13,
            ..
        }
    ));
    assert_eq!(
        github.0.lock().unwrap().issues[&12].assignees,
        ["agent-beta"]
    );
}

#[tokio::test]
async fn stage4_final_check_failure_keeps_pr_escalation_when_issue_label_fails_or_link_is_absent() {
    for linked in [true, false] {
        let mut state = stage4_final_check_state();
        if linked {
            state
                .add_label_error
                .insert(12, "denied: synthetic-private-value".into());
        } else {
            let pr = &mut state.open_prs[0];
            pr.body.clear();
            pr.title = "Unlinked change".into();
            pr.head_ref = "feature".into();
        }
        let github = FakeGitHub::new(state);
        let telemetry = RecordingTelemetry::new();
        let mut reviewer =
            stage4_check_runner(&github, &telemetry, ReviewVerdict::RequestChanges, 1);
        reviewer
            .ports
            .redactor
            .write()
            .unwrap()
            .register_str("synthetic-private-value");
        assert_eq!(
            reviewer.run_once().await.unwrap(),
            CycleOutcome::PeerReviewFailed {
                pr_number: 60,
                escalated: true,
                reason_code: "check_run_publish_failed".into(),
            }
        );
        assert_eq!(reviewer.run_once().await.unwrap(), CycleOutcome::Idle);
        let state = github.0.lock().unwrap();
        assert_eq!(state.submitted_reviews.len(), 1);
        assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_HUMAN]);
        assert_eq!(state.issues[&12].labels, Vec::<String>::new());
        assert_eq!(state.added_labels.len(), 1 + usize::from(linked));
        assert!(
            state
                .posted_comments
                .last()
                .unwrap()
                .1
                .contains("check_run_publish_failed")
        );
        let events = telemetry.events();
        let warning = events
            .iter()
            .find(|e| e.event == "review.issue_label_failed");
        if linked {
            assert_eq!(state.review_requests, [(60, "maintainer-alice".into())]);
            let warning = warning.unwrap();
            assert_eq!(warning.level, LogLevel::Warn);
            assert_eq!(warning.issue_number, Some(12));
            assert!(
                warning.fields["error"]
                    .as_str()
                    .unwrap()
                    .contains("denied: [REDACTED]")
            );
        } else {
            assert!(warning.is_none());
            assert_eq!(state.review_requests.len(), 0);
        }
    }
}

#[tokio::test]
async fn tier1c_skips_offline_reviewer_reads_when_only_pr_needs_human() {
    let mut state = stage4_final_check_state();
    state.open_prs[0].labels = vec!["Needs-Human".into()];
    let pr = state.open_prs[0].clone();
    state.pr_reviews.insert(
        pr.number,
        vec![PrReview {
            id: 1,
            author: "agent-alpha[bot]".into(),
            author_association: AuthorAssociation::Contributor,
            state: "CHANGES_REQUESTED".into(),
            commit_id: Some(pr.head_sha.clone()),
            body: "Please fix.".into(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 13, 30, 0).unwrap()),
        }],
    );
    let github = FakeGitHub::new(state);
    let mut author = stage4_check_runner(
        &github,
        &RecordingTelemetry::new(),
        ReviewVerdict::Approve,
        1,
    );
    author.ctx.agent_login = "agent-beta".into();
    let outcome = author
        .try_escalate_offline_blocking_bot_reviewer(
            12,
            &pr,
            &[],
            &summarize_check_runs(&[]),
            Duration::from_mins(15),
        )
        .await
        .unwrap();
    assert_eq!(outcome, None);
    let state = github.0.lock().unwrap();
    assert_eq!(state.pr_reviews_calls, 0);
    assert_eq!(state.pr_conversation_calls, 0);
    assert_eq!(state.needs_human_unlabel_calls, 0);
}
