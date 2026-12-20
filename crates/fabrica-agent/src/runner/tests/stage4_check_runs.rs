use super::*;

fn assert_single_release(state: &FakeGitHubState) {
    let mut releases = state
        .posted_comments
        .iter()
        .filter(|(_, body)| body.contains("state=released"));
    let (number, marker) = releases.next().expect("missing peer review release");
    assert_eq!(*number, 60);
    assert!(marker.contains(&format!("sha={}", "a".repeat(40))));
    assert!(releases.next().is_none(), "duplicate peer review release");
}

#[tokio::test]
async fn stage4_start_failure_releases_claim_and_escalates_once_without_running_review() {
    let mut state = stage4_final_check_state();
    state.publish_error = Some(503);
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut runner = stage4_check_runner(&github, &telemetry, ReviewVerdict::Approve, 1);
    let stages = FakeStageRunner::new(vec![]);
    runner.ports.stage_runner = stages.clone();
    runner
        .ports
        .redactor
        .write()
        .unwrap()
        .register_str("synthetic-private-value");

    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PeerReviewFailed {
            pr_number: 60,
            escalated: true,
            reason_code: "check_run_publish_failed".into(),
        }
    );
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert!(stages.invoked_stages.lock().unwrap().is_empty());
    let state = github.0.lock().unwrap();
    assert_eq!(state.submitted_reviews.len(), 0);
    assert_eq!(state.published.len(), 2);
    assert_eq!(state.published[0]["status"], "in_progress");
    assert_eq!(state.published[1]["conclusion"], "cancelled");
    assert!(
        state.open_prs[0]
            .labels
            .iter()
            .any(|l| l == LABEL_NEEDS_HUMAN)
    );
    assert_eq!(state.issues[&12].labels, [LABEL_NEEDS_HUMAN]);
    assert_eq!(state.review_requests, [(60, "maintainer-alice".into())]);
    let comments = &state.posted_comments;
    assert_eq!(comments.len(), 3);
    assert!(comments[0].1.contains("state=claimed"));
    assert_single_release(&state);
    assert_eq!(
        state.pr_labels_at_review_release.as_ref(),
        Some(&state.open_prs[0].labels)
    );
    let (number, comment) = &comments[1];
    assert_eq!(*number, 60);
    assert!(comment.contains("check_run_publish_failed"));
    assert!(comment.contains("publication denied: [REDACTED]"));
    assert!(!comment.contains("Submitted review"));
    assert!(!comment.contains("fabrica:attempt"));
    let events = telemetry.events();
    assert!(!events.iter().any(|e| e.event == events::REVIEW_SUBMITTED));
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event == events::ESCALATION_TRIGGERED)
            .count(),
        1
    );
}

#[tokio::test]
async fn stage4_start_failure_releases_claim_even_when_escalation_fails() {
    let mut state = stage4_final_check_state();
    state.publish_error = Some(503);
    state.add_label_error.insert(60, "label denied".into());
    let github = FakeGitHub::new(state);
    let mut runner = stage4_check_runner(
        &github,
        &RecordingTelemetry::new(),
        ReviewVerdict::Approve,
        1,
    );
    assert!(matches!(
        runner.run_once().await,
        Err(AgentError::Port(AgentPortError::GitHub(detail))) if detail == "label denied"
    ));
    let state = github.0.lock().unwrap();
    assert_single_release(&state);
    assert_eq!(state.published[1]["conclusion"], "cancelled");
}

#[tokio::test]
async fn stage4_cancel_failure_preserves_shutdown_and_reports_redacted_warning() {
    let github = FakeGitHub::new(stage4_final_check_state());
    let telemetry = RecordingTelemetry::new();
    let mut runner = stage4_check_runner(&github, &telemetry, ReviewVerdict::Approve, 1);
    runner.ports.stage_runner =
        FakeStageRunner::new(vec![Box::new(|_, _, _| Err(StageRunError::Cancelled))]);
    runner
        .ports
        .redactor
        .write()
        .unwrap()
        .register_str("synthetic-private-value");

    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Shutdown);
    let state = github.0.lock().unwrap();
    assert_single_release(&state);
    assert_eq!(state.published[1]["conclusion"], "cancelled");
    assert!(
        state
            .posted_comments
            .last()
            .unwrap()
            .1
            .contains("state=released")
    );
    assert_eq!(state.added_labels.len(), 0);
    let events = telemetry.events();
    let warning = events
        .iter()
        .find(|e| e.event == events::CHECK_RUN_PUBLISH_FAILED)
        .unwrap();
    assert_eq!(warning.level, LogLevel::Warn);
    assert_eq!(warning.fields["conclusion"], "cancelled");
    assert_eq!(warning.fields["details"], "publication denied: [REDACTED]");
}

#[tokio::test]
async fn stage4_cancel_failure_preserves_stale_discard_on_original_head() {
    let mut state = stage4_final_check_state();
    let pr = state.open_prs[0].clone();
    state.open_prs[0].head_sha = "b".repeat(40);
    let github = FakeGitHub::new(state);
    let runner = stage4_check_runner(
        &github,
        &RecordingTelemetry::new(),
        ReviewVerdict::Approve,
        1,
    );
    assert_eq!(
        runner.execute_stage4_peer_review(pr).await.unwrap(),
        CycleOutcome::PeerReviewDiscardedStale {
            pr_number: 60,
            reviewed_head_sha: "a".repeat(40),
            live_head_sha: "b".repeat(40),
        }
    );
    let state = github.0.lock().unwrap();
    assert_eq!(state.published[1]["conclusion"], "cancelled");
    assert_eq!(state.published[1]["head_sha"], "a".repeat(40));
    assert_single_release(&state);
    assert_eq!(state.submitted_reviews.len(), 0);
    assert_eq!(state.added_labels.len(), 0);
}

#[tokio::test]
async fn stage4_cancel_failure_preserves_terminal_review_failure_and_retry_policy() {
    for limit in [1, 2] {
        let github = FakeGitHub::new(stage4_final_check_state());
        let telemetry = RecordingTelemetry::new();
        let mut runner = stage4_check_runner(&github, &telemetry, ReviewVerdict::Approve, 1);
        runner.config.limits.max_review_failures = limit;
        runner.ports.stage_runner = FakeStageRunner::new(vec![Box::new(|_, _, _| {
            Err(StageRunError::Harness("review failed".into()))
        })]);
        assert_eq!(
            runner.run_once().await.unwrap(),
            CycleOutcome::PeerReviewFailed {
                pr_number: 60,
                escalated: limit == 1,
                reason_code: "harness_error".into(),
            }
        );
        let state = github.0.lock().unwrap();
        assert_single_release(&state);
        assert_eq!(state.published[1]["conclusion"], "cancelled");
        assert_eq!(
            state
                .posted_comments
                .iter()
                .filter(|(_, body)| body.contains("type=review_failure"))
                .count(),
            1
        );
        let events = telemetry.events();
        let mut escalations = events
            .iter()
            .filter(|e| e.event == events::ESCALATION_TRIGGERED);
        if limit == 1 {
            assert_eq!(
                escalations.next().unwrap().fields["reason_code"],
                "max_review_failures_exceeded"
            );
        }
        assert!(escalations.next().is_none());
    }
}

#[tokio::test]
async fn stage4_cancel_failure_does_not_mask_submission_error() {
    let mut state = stage4_final_check_state();
    state.review_submit_error = Some("review rejected".into());
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut runner = stage4_check_runner(&github, &telemetry, ReviewVerdict::Approve, 1);
    assert!(matches!(
        runner.run_once().await,
        Err(AgentError::Port(AgentPortError::GitHub(detail))) if detail == "review rejected"
    ));
    let state = github.0.lock().unwrap();
    assert_single_release(&state);
    assert_eq!(state.published[1]["conclusion"], "cancelled");
    assert_eq!(state.added_labels.len(), 0);
    assert!(!telemetry.events().iter().any(|e| matches!(
        e.event.as_str(),
        events::REVIEW_SUBMITTED | events::ESCALATION_TRIGGERED
    )));
}

#[tokio::test]
async fn stage4_freshness_errors_release_claim_and_preserve_error() {
    for missing_pr in [true, false] {
        let mut state = stage4_final_check_state();
        let pr = state.open_prs[0].clone();
        let expected = if missing_pr {
            state.open_prs.clear();
            "PR #60 not found"
        } else {
            state
                .check_runs_error
                .insert(pr.head_sha.clone(), "CI unavailable".into());
            "CI unavailable"
        };
        let github = FakeGitHub::new(state);
        let mut runner = stage4_check_runner(
            &github,
            &RecordingTelemetry::new(),
            ReviewVerdict::Approve,
            1,
        );
        runner.config.review.wait_for_ci = true;
        // Direct Stage 4 entry bypasses the Tier 2 claim.
        let claim = ReviewClaimMarker {
            agent: runner.ctx.agent_login.clone(),
            sha: pr.head_sha.clone(),
            state: ReviewClaimState::Claimed,
        };
        github
            .comment_issue(
                &runner.ctx.repo,
                pr.number,
                &claim.format_comment_line().unwrap(),
            )
            .await
            .unwrap();
        assert!(matches!(
            runner.execute_stage4_peer_review(pr).await,
            Err(AgentError::Port(AgentPortError::GitHub(detail))) if detail == expected
        ));
        let state = github.0.lock().unwrap();
        assert_single_release(&state);
        assert_eq!(state.submitted_reviews.len(), 0);
        assert_eq!(state.published[1]["conclusion"], "cancelled");
    }
}

#[tokio::test]
async fn stage4_human_pause_after_422_prevents_folded_submission() {
    let mut state = stage4_final_check_state();
    state.labels_during_review_submit =
        Some(vec![LABEL_NEEDS_REVIEW.into(), LABEL_NEEDS_HUMAN.into()]);
    state
        .review_submit_outcomes
        .push_back(ReviewSubmissionOutcome::UnprocessableEntity {
            message: "Line not in diff".into(),
        });
    let github = FakeGitHub::new(state);
    let mut runner = stage4_check_runner(
        &github,
        &RecordingTelemetry::new(),
        ReviewVerdict::RequestChanges,
        1,
    );
    assert!(matches!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PeerReviewDiscardedStale { reviewed_head_sha, live_head_sha, .. }
            if reviewed_head_sha == live_head_sha
    ));
    let state = github.0.lock().unwrap();
    assert_eq!(state.submitted_reviews.len(), 1);
    assert_eq!(state.submitted_reviews[0].1.comments.len(), 1);
    assert_single_release(&state);
    assert_eq!(state.published[1]["conclusion"], "cancelled");
    assert_eq!(
        state.open_prs[0].labels,
        [LABEL_NEEDS_REVIEW, LABEL_NEEDS_HUMAN]
    );
}

#[tokio::test]
async fn stage4_approval_quorum_preserves_new_head_queue() {
    assert_new_head_queue_preserved(ReviewVerdict::Approve).await;
}

#[tokio::test]
async fn stage4_change_request_preserves_new_head_queue() {
    assert_new_head_queue_preserved(ReviewVerdict::RequestChanges).await;
}

async fn assert_new_head_queue_preserved(verdict: ReviewVerdict) {
    let mut state = stage4_final_check_state();
    state.after_review_publication = Some(|state| state.open_prs[0].head_sha = "b".repeat(40));
    let github = assert_submitted_without_removal(state, verdict).await;
    let state = github.0.lock().unwrap();
    assert_eq!(state.open_prs[0].head_sha, "b".repeat(40));
    assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_REVIEW]);
}

#[tokio::test]
async fn stage4_successful_submission_preserves_same_head_human_pause() {
    let mut state = stage4_final_check_state();
    state.labels_during_review_submit =
        Some(vec![LABEL_NEEDS_REVIEW.into(), LABEL_NEEDS_HUMAN.into()]);
    let github = assert_submitted_without_removal(state, ReviewVerdict::Approve).await;
    let state = github.0.lock().unwrap();
    assert_eq!(state.open_prs[0].head_sha, "a".repeat(40));
    assert_eq!(
        state.open_prs[0].labels,
        [LABEL_NEEDS_REVIEW, LABEL_NEEDS_HUMAN]
    );
}

async fn assert_submitted_without_removal(
    mut state: FakeGitHubState,
    verdict: ReviewVerdict,
) -> Arc<FakeGitHub> {
    state.final_publish_error = None;
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut runner = stage4_check_runner(&github, &telemetry, verdict, 1);
    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted {
            pr_number: 60,
            verdict,
            needs_review_removed: false,
        }
    );
    assert_submission_recorded(&github, &telemetry, verdict);
    github
}

fn assert_submission_recorded(
    github: &FakeGitHub,
    telemetry: &RecordingTelemetry,
    verdict: ReviewVerdict,
) {
    use fabrica_core::telemetry::METRIC_REVIEW_FINDINGS_COUNT;

    let (conclusion, approvals, severity) = match verdict {
        ReviewVerdict::Approve => ("success", 1, "non_blocking"),
        ReviewVerdict::RequestChanges => ("failure", 0, "blocking"),
    };
    let state = github.0.lock().unwrap();
    assert_single_release(&state);
    assert_eq!(state.removed_labels.len(), 0);
    assert_eq!(state.submitted_reviews.len(), 1);
    assert_eq!(state.submitted_reviews[0].1.commit_id, "a".repeat(40));
    assert_eq!(state.published.len(), 2);
    assert_eq!(state.published[1]["head_sha"], "a".repeat(40));
    assert_eq!(state.published[1]["conclusion"], conclusion);
    assert!(
        !state
            .posted_comments
            .iter()
            .any(|(_, body)| body.contains("type=review_failure"))
    );
    drop(state);
    let events = telemetry.events();
    let mut submissions = events
        .iter()
        .filter(|e| e.event == events::REVIEW_SUBMITTED);
    let submission = submissions.next().unwrap();
    assert_eq!(submission.fields["approvals_count"], approvals);
    assert_eq!(submission.fields["verdict"], verdict.as_str());
    assert!(submissions.next().is_none());
    let metrics = telemetry.metrics.lock().unwrap();
    let mut findings = metrics
        .iter()
        .filter(|m| m.name == METRIC_REVIEW_FINDINGS_COUNT);
    let finding = findings.next().unwrap();
    assert_eq!(finding.labels["severity"], severity);
    assert_eq!(finding.labels["verdict"], verdict.as_str());
    assert!((finding.value - 1.0).abs() < f64::EPSILON);
    assert!(findings.next().is_none());
}

fn fail_queue_refresh(state: &mut FakeGitHubState) {
    state
        .get_pr_errors
        .push_back(Some("refresh denied: synthetic-private-value".into()));
}

#[tokio::test]
async fn stage4_queue_refresh_failure_preserves_submission_before_returning_error() {
    for verdict in [ReviewVerdict::Approve, ReviewVerdict::RequestChanges] {
        let mut state = stage4_final_check_state();
        state.final_publish_error = None;
        state.after_review_publication = Some(fail_queue_refresh);
        let github = FakeGitHub::new(state);
        let telemetry = RecordingTelemetry::new();
        let mut runner = stage4_check_runner(&github, &telemetry, verdict, 1);
        assert!(matches!(
            runner.run_once().await,
            Err(AgentError::Port(AgentPortError::GitHub(detail)))
                if detail == "refresh denied: synthetic-private-value"
        ));
        assert_submission_recorded(&github, &telemetry, verdict);
        assert_eq!(
            github.0.lock().unwrap().open_prs[0].labels,
            [LABEL_NEEDS_REVIEW]
        );
    }
}

#[tokio::test]
async fn stage4_queue_refresh_failure_does_not_mask_final_check_escalation() {
    let mut state = stage4_final_check_state();
    state.after_review_publication = Some(fail_queue_refresh);
    let github = FakeGitHub::new(state);
    let telemetry = RecordingTelemetry::new();
    let mut runner = stage4_check_runner(&github, &telemetry, ReviewVerdict::Approve, 1);
    runner
        .ports
        .redactor
        .write()
        .unwrap()
        .register_str("synthetic-private-value");

    assert_eq!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PeerReviewFailed {
            pr_number: 60,
            escalated: true,
            reason_code: "check_run_publish_failed".into(),
        }
    );
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_submission_recorded(&github, &telemetry, ReviewVerdict::Approve);
    let state = github.0.lock().unwrap();
    assert_eq!(
        state.open_prs[0].labels,
        [LABEL_NEEDS_REVIEW, LABEL_NEEDS_HUMAN]
    );
    assert_eq!(state.issues[&12].labels, [LABEL_NEEDS_HUMAN]);
    let escalation = super::escalation_telemetry::only_escalation(&telemetry);
    assert_eq!(escalation.fields["reason_code"], "check_run_publish_failed");
    let events = telemetry.events();
    let warning = events
        .iter()
        .find(|e| e.event == "review.queue_cleanup_failed")
        .unwrap();
    assert_eq!(warning.level, LogLevel::Warn);
    assert_eq!(warning.pr_number, Some(60));
    assert_eq!(warning.head_sha, Some("a".repeat(40)));
    let error = warning.fields["error"].as_str().unwrap();
    assert!(error.contains("refresh denied: [REDACTED]"));
    assert!(!error.contains("synthetic-private-value"));
}

#[tokio::test]
async fn stage4_folded_submission_error_releases_claim_and_preserves_error() {
    let mut state = stage4_final_check_state();
    state
        .review_submit_outcomes
        .push_back(ReviewSubmissionOutcome::UnprocessableEntity {
            message: "Line not in diff".into(),
        });
    state.review_submit_error = Some("retry failed".into());
    let github = FakeGitHub::new(state);
    let mut runner = stage4_check_runner(
        &github,
        &RecordingTelemetry::new(),
        ReviewVerdict::RequestChanges,
        1,
    );
    assert!(matches!(
        runner.run_once().await,
        Err(AgentError::Port(AgentPortError::GitHub(detail))) if detail == "retry failed"
    ));
    let state = github.0.lock().unwrap();
    assert_eq!(state.submitted_reviews.len(), 2);
    assert_single_release(&state);
    assert_eq!(state.published[1]["conclusion"], "cancelled");
}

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
        github
            .comment_issue(&reviewer.ctx.repo, 60, "later reply")
            .await
            .unwrap();
        let state = github.0.lock().unwrap();
        assert_eq!(state.submitted_reviews.len(), 1);
        assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_HUMAN]);
        assert_eq!(state.issues[&12].labels, Vec::<String>::new());
        assert_eq!(state.added_labels.len(), 1 + usize::from(linked));
        assert_eq!(state.posted_comments.len(), 4);
        assert!(
            state.posted_comments[2]
                .1
                .contains("check_run_publish_failed")
        );
        let escalation = super::escalation_telemetry::only_escalation(&telemetry);
        assert_eq!(escalation.issue_number, linked.then_some(12));
        assert_eq!(escalation.issue_trace_id.is_some(), linked);
        assert_eq!(escalation.pr_number, Some(60));
        assert_eq!(escalation.stage, Some(Stage::Review.into()));
        assert_eq!(
            escalation.fields["diagnostic_comment"],
            json!({"target_kind": "pr", "target_number": 60, "comment_id": 1003})
        );
        assert_eq!(
            escalation.fields["checks"],
            json!([{"check_kind": "check_run", "check_id": 123}])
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
