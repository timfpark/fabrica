use super::*;
use crate::runner::delivery::{Continuation, DeliveryWrite};
use fabrica_core::agent::LABEL_PENDING;
use fabrica_core::config::MergeMode;
use fabrica_core::delivery::{
    AutoMergeRequest, DeliveryEvent, DeliveryEventKind, DeliveryMerge, QueueEntry,
};
use fabrica_core::marker::delivery::{DeliveryOperation, DeliveryPhase, DeliveryTarget};
use std::fmt::Write as _;

mod ejection;

async fn pending(operation: DeliveryOperation) -> Arc<FakeGitHub> {
    let gh = github();
    let t = DeliveryTarget {
        operation,
        ..target()
    };
    record(
        &mut runner(&gh, RecordingTelemetry::new()),
        &t,
        DeliveryPhase::Intent,
    )
    .await;
    let mut live = gh
        .delivery_pr(&t.repo, t.pr, NativeFields::All)
        .await
        .unwrap();
    let at = Utc.with_ymd_and_hms(2026, 12, 10, 15, 1, 0).unwrap();
    let actor = Some(MarkerActor::new("agent-alpha"));
    if operation == DeliveryOperation::AutoMerge {
        live.auto_merge = RequestState::Active(AutoMergeRequest {
            enabled_by: actor.clone(),
            enabled_at: Some(at),
            method: MergeStrategy::Squash,
        });
        live.events.push(DeliveryEvent {
            id: "enabled".into(),
            at,
            actor,
            kind: DeliveryEventKind::Enabled(MergeStrategy::Squash),
        });
    } else if operation == DeliveryOperation::MergeQueue {
        live.queue = RequestState::Active(QueueEntry {
            id: "entry".into(),
            queue_id: Some("queue".into()),
            enqueuer: actor.clone(),
            enqueued_at: at,
            state: "QUEUED".into(),
            base_sha: Some(t.target_sha),
            head_sha: None,
        });
        live.events.push(DeliveryEvent {
            id: "added".into(),
            at,
            actor,
            kind: DeliveryEventKind::Added {
                queue_id: Some("queue".into()),
            },
        });
    }
    gh.0.lock().unwrap().native.insert(t.pr, live);
    gh
}

fn merge(live: &mut DeliveryPr) {
    live.queue = RequestState::Absent;
    live.auto_merge = RequestState::Absent;
    live.pr.state = "MERGED".into();
    live.merged = Some(DeliveryMerge {
        at: live.events[0].at,
        sha: "c".repeat(40),
    });
}

async fn landed() -> Arc<FakeGitHub> {
    let gh = pending(DeliveryOperation::MergeQueue).await;
    {
        let mut state = gh.0.lock().unwrap();
        merge(state.native.get_mut(&23).unwrap());
        state.open_prs[0].state = "MERGED".into();
        state.open_prs[0].closing_issues = Some(vec![17]);
        state.delivery_tips.insert("main".into(), "c".repeat(40));
        state
            .delivery_ancestry
            .insert((target().target_sha, "c".repeat(40)));
        let mut issue = base_issue(17, &[], &[]);
        issue.state = "closed".into();
        state.issues.insert(17, issue);
    }
    gh
}

#[tokio::test]
async fn recovered_merge_after_tier3_resumes_before_checkpoint_and_runs_once() {
    let gh = landed().await;
    let telemetry = RecordingTelemetry::new();
    let git = FakeGitWorkspace::new();
    let backlog = FakeBacklog::new(
        BacklogScanSnapshot::default(),
        [false, true, true]
            .map(|no_op| BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op,
            })
            .into(),
    );
    let mut other = runner(&gh, telemetry.clone());
    other.ports.backlog = backlog.clone();
    telemetry.emit(LogRecord::new(
        fabrica_core::config::LogLevel::Info,
        events::ISSUE_COMPLETED_RECONCILED,
        &other.pr_corr(Some(17), 23, None),
        other.ports.runtime.now_utc(),
        Map::new(),
    ));
    other
        .reconcile_closed_backlog_rows(&[ClosedBacklogItem {
            issue_number: 17,
            had_owner: true,
            outcome: "PR #23".into(),
        }])
        .await
        .unwrap();
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::PR_MERGED)
    );
    {
        let mut state = gh.0.lock().unwrap();
        state.human_owner = Some("maintainer-alice".into());
        state
            .get_pr_errors
            .push_back(Some("restart before followup".into()));
        state.comments.insert(
            17,
            vec![AgentIssueComment {
                id: "1".into(),
                author: "maintainer-alice".into(),
                author_user_type: None,
                body: "Original issue discussion".into(),
                created_at: None,
            }],
        );
        state.pr_reviews.insert(
            23,
            vec![PrReview {
                id: 1,
                author: "peer".into(),
                author_association: AuthorAssociation::Member,
                state: "APPROVED".into(),
                commit_id: Some(target().head_sha),
                body: "Original review body".into(),
                submitted_at: None,
            }],
        );
        state.pr_review_threads.insert(
            23,
            vec![PrReviewThread {
                id: "thread".into(),
                is_resolved: true,
                is_outdated: false,
                path: Some("src/lib.rs".into()),
                line: Some(2),
                start_line: None,
                diff_side: None,
                start_diff_side: None,
                comments: vec![fabrica_core::convergence::PrReviewThreadComment {
                    id: "inline".into(),
                    database_id: Some(7),
                    commit_id: Some(target().head_sha),
                    author: "peer".into(),
                    author_association: AuthorAssociation::Member,
                    body: "Original inline thread".into(),
                    created_at: None,
                }],
            }],
        );
        let comments = state.pr_conversation_comments.get_mut(&23).unwrap();
        comments.push(PrConversationComment {
            id: "9".into(),
            body: format!("Original PR discussion\n<!-- fabrica:attempt v=1 type=ci_fix count=1 head={} credits=1.5 -->", target().head_sha),
            ..comments[0].clone()
        });
    }
    let witness = gh.clone();
    let stages = FakeStageRunner::new(vec![Box::new(move |_, req, budget| {
        assert_eq!(req.stage, Stage::Followup);
        assert_eq!(
            req.stage.workspace_mode(),
            fabrica_core::stage::WorkspaceMode::ReadOnly
        );
        assert!(
            witness
                .0
                .lock()
                .unwrap()
                .posted_comments
                .last()
                .unwrap()
                .1
                .contains(":followup ")
        );
        for text in [
            "Original issue discussion",
            "Original review body",
            "Original inline thread",
            "Original PR discussion",
            "+fn b() {}",
        ] {
            assert!(req.rendered_prompt.contains(text), "{text}");
        }
        assert!((budget.spent() - 1.5).abs() < 0.001);
        budget.record_spend(0.25);
        Ok(followup_result())
    })]);
    for pass in 0..3 {
        let mut author = runner(&gh, telemetry.clone());
        author.ports.backlog = backlog.clone();
        author.ports.git = git.clone();
        author.ports.stage_runner = stages.clone();
        author.run_once().await.unwrap();
        if pass == 0 {
            assert!(stages.invoked_stages.lock().unwrap().is_empty());
            assert!(
                !telemetry
                    .events()
                    .iter()
                    .any(|e| e.event == events::ISSUE_COMPLETED)
            );
        }
    }
    assert_eq!(
        *backlog.recorded_mutations.lock().unwrap(),
        [
            BacklogMutation::reconcile_complete(17),
            BacklogMutation::complete(17),
            BacklogMutation::complete(17),
        ]
    );
    let records = telemetry.events();
    let merged: Vec<_> = records
        .iter()
        .filter(|e| e.event == events::PR_MERGED)
        .collect();
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0].event_id, merged[1].event_id);
    uuid::Uuid::parse_str(&merged[0].event_id).unwrap();
    assert_eq!(
        merged[0].ts,
        Utc.with_ymd_and_hms(2026, 12, 10, 15, 1, 0).unwrap()
    );
    assert_eq!(
        merged[0].issue_trace_id,
        Some(compute_issue_trace_id(&target().repo, 17))
    );
    assert_eq!(merged[0].head_sha, Some(target().head_sha));
    assert_eq!(merged[0].merge_commit_sha, Some("c".repeat(40)));
    let completed = recovered_completion(&records);
    assert_eq!(completed.fields["outcome"], "completed");
    assert_eq!(completed.fields["ci_fix_attempts"], 1);
    assert_eq!(completed.fields["total_ai_credits"], 1.75);
    assert_eq!(completed.fields["cycle_time_ms"], 3_660_000);
    assert_eq!(completed.fields["first_claimed_at"], "2026-12-10T14:00:00Z");
    assert_eq!(completed.fields["pr_opened_at"], "2026-12-10T14:00:00Z");
    assert_eq!(completed.issue_trace_id, merged[0].issue_trace_id);
    assert_ne!(completed.event_id, merged[0].event_id);
    assert_eq!(stages.invoked_stages.lock().unwrap().len(), 1);
    let state = gh.0.lock().unwrap();
    assert_eq!(state.merge_pr_attempts, 0);
    assert_eq!(state.closed_issues, [] as [u64; 0]);
    assert_eq!(state.created_issues.len(), 1);
    assert_eq!(state.created_issues[0].3, [LABEL_NEEDS_TRIAGE]);
    assert_eq!(state.created_issues[0].4, ["maintainer-alice"]);
    assert!(state.posted_comments.last().unwrap().1.contains(":done "));
    assert_eq!(state.removed_labels, [(23, LABEL_PENDING.into())]);
    assert_eq!(git.live_worktree_count(), 0);
}

fn recovered_completion(events: &[LogRecord]) -> &LogRecord {
    let mut completions = events.iter().filter(|e| e.event == events::ISSUE_COMPLETED);
    let completed = completions.next().unwrap();
    assert!(completions.next().is_none());
    assert_eq!(completed.issue_number, Some(17));
    assert_eq!(completed.pr_number, Some(23));
    completed
}

fn followup_result() -> StageRunResult {
    ok_stage_result(
        StageOutput::Followup(FollowupOutput {
            schema_version: 1,
            stage: Stage::Followup,
            summary: "One uncovered case.".into(),
            proposals: vec![FollowupProposal {
                open_work_check: fabrica_core::output::OpenWorkCheck::Distinct,
                category: FollowupCategory::Bug,
                title: "Recover lost updates".into(),
                rationale: "Concurrent writes can lose changes.".into(),
                subsystems: vec!["agent".into()],
                body_markdown: "Guard concurrent updates.".into(),
                source_refs: vec!["PR #23".into()],
            }],
        }),
        0.1,
    )
}

#[tokio::test]
async fn recovered_merge_never_replays_interrupted_discovery_or_filing() {
    for partial in [false, true] {
        let gh = landed().await;
        let telemetry = RecordingTelemetry::new();
        let mut first = runner(&gh, telemetry.clone());
        if partial {
            first.ports.stage_runner =
                FakeStageRunner::new(vec![Box::new(|_, _, _| Ok(followup_result()))]);
            gh.0.lock().unwrap().interrupt_followup_post = true;
            // Drop the runner while GitHub has the new issue but the POST has not returned.
            tokio::select! {
                biased;
                _ = first.reconcile_pending(&[]) => panic!("expected a pending POST"),
                () = std::future::ready(()) => {}
            }
        } else {
            gh.0.lock().unwrap().missing_comment_ids.insert(23);
            first.reconcile_pending(&[]).await.unwrap();
        }
        drop(first);
        {
            let mut state = gh.0.lock().unwrap();
            assert!(
                state
                    .posted_comments
                    .last()
                    .unwrap()
                    .1
                    .contains(":followup ")
            );
            assert_eq!(state.created_issues.len(), usize::from(partial));
            state.missing_comment_ids.clear();
            if partial {
                state.issues.get_mut(&500).unwrap().state = "closed".into();
                let mut unrelated = base_issue(501, &[], &[]);
                unrelated.body.clone_from(&state.issues[&500].body);
                state.issues.insert(501, unrelated);
            }
        }
        let mut resumed = runner(&gh, telemetry.clone());
        resumed.ports.stage_runner = FakeStageRunner::new(vec![]);
        resumed.reconcile_pending(&[]).await.unwrap();
        let records = telemetry.events();
        let completed = recovered_completion(&records);
        assert_eq!(completed.fields["outcome"], "completed_followup_skipped");
        let state = gh.0.lock().unwrap();
        assert_eq!(state.created_issues.len(), usize::from(partial));
        if partial {
            assert_eq!(completed.fields["followup_issue_numbers"], json!([500]));
            assert!(
                state
                    .posted_comments
                    .iter()
                    .any(|(n, body)| *n == 17 && body.contains("#500"))
            );
        }
        assert_eq!(state.removed_labels, [(23, LABEL_PENDING.into())]);
    }
}

#[tokio::test]
async fn recovered_merge_reuses_event_id_then_only_cleans_up_after_done() {
    let gh = landed().await;
    let telemetry = RecordingTelemetry::new();
    let mut first = runner(&gh, telemetry.clone());
    let witness = gh.clone();
    first.ports.stage_runner = FakeStageRunner::new(vec![Box::new(move |_, _, _| {
        witness
            .0
            .lock()
            .unwrap()
            .get_pr_errors
            .push_back(Some("restart before done".into()));
        Ok(followup_result())
    })]);
    first.reconcile_pending(&[]).await.unwrap();
    let records = telemetry.events();
    let first_event = recovered_completion(&records);
    assert_eq!(first_event.fields["outcome"], "completed");
    uuid::Uuid::parse_str(&first_event.event_id).unwrap();
    gh.0.lock()
        .unwrap()
        .remove_label_error
        .insert(23, "restart after done".into());
    let mut next = runner(&gh, telemetry.clone());
    next.ports.stage_runner = FakeStageRunner::new(vec![]);
    next.reconcile_pending(&[]).await.unwrap();
    let records = telemetry.events();
    let replay = records
        .iter()
        .filter(|e| e.event == events::ISSUE_COMPLETED)
        .collect::<Vec<_>>();
    assert_eq!(replay.len(), 2);
    assert_eq!(replay[1].event_id, first_event.event_id);
    assert_eq!(replay[1].fields["outcome"], "completed_followup_skipped");
    assert_eq!(replay[1].fields["followup_issue_numbers"], json!([500]));
    gh.0.lock().unwrap().remove_label_error.clear();
    let cleanup = RecordingTelemetry::new();
    let mut last = runner(&gh, cleanup.clone());
    last.reconcile_pending(&[]).await.unwrap();
    assert!(!cleanup.events().iter().any(|e| matches!(
        e.event.as_str(),
        events::PR_MERGED | events::ISSUE_COMPLETED
    )));
    let state = gh.0.lock().unwrap();
    assert_eq!(state.created_issues.len(), 1);
    assert_eq!(state.removed_labels, [(23, LABEL_PENDING.into())]);
}

#[tokio::test]
async fn recovered_merge_skips_unavailable_evidence_failed_sessions_and_spent_budgets() {
    for case in ["diff", "worktree", "session", "budget"] {
        let gh = landed().await;
        let git = FakeGitWorkspace::new();
        let telemetry = RecordingTelemetry::new();
        let mut author = runner(&gh, telemetry.clone());
        let stages = FakeStageRunner::new(vec![Box::new(|_, _, _| {
            Ok(stage_result(StageOutcome::Timeout, 0.1))
        })]);
        match case {
            "diff" => git.pr_diff.lock().unwrap().unified_diff.clear(),
            "worktree" => git.fail_readiness.store(true, Ordering::SeqCst),
            "budget" => {
                author.config.limits.max_credits_per_issue = Some(1.0);
                let mut state = gh.0.lock().unwrap();
                let comments = state.pr_conversation_comments.get_mut(&23).unwrap();
                comments.push(PrConversationComment {
                    id: "3".into(),
                    body: format!(
                        "<!-- fabrica:attempt v=1 type=sync count=1 head={} credits=1.0 -->",
                        target().head_sha
                    ),
                    ..comments[0].clone()
                });
            }
            _ => {}
        }
        author.ports.stage_runner = stages.clone();
        author.ports.git = git.clone();
        author.reconcile_pending(&[]).await.unwrap();
        let records = telemetry.events();
        let completed = recovered_completion(&records);
        assert_eq!(
            completed.fields["outcome"], "completed_followup_skipped",
            "{case}"
        );
        assert_eq!(
            stages.invoked_stages.lock().unwrap().len(),
            usize::from(case == "session")
        );
        assert_eq!(git.live_worktree_count(), 0);
        let state = gh.0.lock().unwrap();
        assert_eq!(state.created_issues.len(), 0);
        assert_eq!(state.removed_labels, [(23, LABEL_PENDING.into())]);
    }
}

#[tokio::test]
async fn recovered_merge_rejects_unproven_delivery_or_conflicting_disposition() {
    for case in [
        "head",
        "target",
        "proof",
        "closed",
        "link",
        "duplicate",
        "not_planned",
    ] {
        let gh = landed().await;
        {
            let mut state = gh.0.lock().unwrap();
            match case {
                "head" => state.open_prs[0].head_sha = "d".repeat(40),
                "target" => state.open_prs[0].base_ref = "other".into(),
                "proof" | "closed" => {
                    state.native.get_mut(&23).unwrap().merged = None;
                    if case == "closed" {
                        state.open_prs[0].state = "CLOSED".into();
                    }
                }
                "link" => state.open_prs[0].closing_issues = Some(vec![18, 19]),
                _ => state.issues.get_mut(&17).unwrap().state_reason = Some(case.into()),
            }
        }
        let telemetry = RecordingTelemetry::new();
        let mut author = runner(&gh, telemetry.clone());
        let backlog = FakeBacklog::new(BacklogScanSnapshot::default(), vec![]);
        author.ports.backlog = backlog.clone();
        author.reconcile_pending(&[]).await.unwrap();
        assert!(
            matches!(
                author.pending_continuation(23),
                Some(Continuation::Human(_) | Continuation::Closed)
            ),
            "{case}"
        );
        assert!(
            !backlog
                .recorded_mutations
                .lock()
                .unwrap()
                .contains(&BacklogMutation::complete(17))
        );
        assert!(
            !telemetry
                .events()
                .iter()
                .any(|e| e.event == events::ISSUE_COMPLETED)
        );
        if !matches!(case, "duplicate" | "not_planned") {
            assert!(
                !telemetry
                    .events()
                    .iter()
                    .any(|e| e.event == events::PR_MERGED)
            );
        }
        let state = gh.0.lock().unwrap();
        assert_eq!(state.merge_pr_attempts, 0);
        assert_eq!(state.closed_issues, [] as [u64; 0]);
    }
}

#[tokio::test]
async fn recovered_merge_closes_only_a_still_open_issue_and_requires_readback() {
    for case in ["open", "reopened", "not_closed", "failed_verification"] {
        let gh = landed().await;
        {
            let mut state = gh.0.lock().unwrap();
            state.issues.get_mut(&17).unwrap().state = "open".into();
            if case == "reopened" {
                state.last_reopen = Some(fabrica_core::delivery::IssueReopen {
                    id: "reopened".into(),
                    at: Utc.with_ymd_and_hms(2026, 12, 10, 15, 2, 0).unwrap(),
                });
            }
            state.ignore_close = case == "not_closed";
        }
        let statuses = if case == "failed_verification" {
            vec![BacklogMutationStatus::VerificationFailedNotedOnIssue {
                retries_attempted: 1,
            }]
        } else {
            vec![]
        };
        let backlog = FakeBacklog::new(BacklogScanSnapshot::default(), statuses);
        let mut author = runner(&gh, RecordingTelemetry::new());
        author.ports.backlog = backlog.clone();
        author.reconcile_pending(&[]).await.unwrap();
        assert_eq!(
            matches!(
                author.pending_continuation(23),
                Some(Continuation::Completion(_))
            ),
            case == "open",
            "{case}"
        );
        let mutations = backlog.recorded_mutations.lock().unwrap();
        assert_eq!(
            mutations.contains(&BacklogMutation::complete(17)),
            matches!(case, "open" | "failed_verification")
        );
        let state = gh.0.lock().unwrap();
        assert_eq!(
            state.closed_issues,
            if case == "reopened" { vec![] } else { vec![17] }
        );
        if matches!(case, "reopened" | "not_closed") {
            assert!(state.issues[&17].has_any_label(&[LABEL_NEEDS_HUMAN]));
        } else if case != "open" {
            assert_eq!(state.posted_comments.len(), 1);
        }
        assert_eq!(state.merge_pr_attempts, 0);
        assert_eq!(
            has_any_label_ci(&state.open_prs[0].labels, &[LABEL_PENDING]),
            case != "open"
        );
    }
}

#[tokio::test]
async fn recovered_merge_deletes_only_the_unchanged_owned_head() {
    for case in [
        "unchanged",
        "stale_self",
        "reused",
        "new_pr",
        "disabled",
        "other_branch",
    ] {
        let gh = landed().await;
        let git = FakeGitWorkspace::new();
        let tip = if case == "reused" {
            "d".repeat(40)
        } else {
            target().head_sha
        };
        *git.remote_branch.lock().unwrap() = Ok(Some(tip.clone()));
        if case == "stale_self" {
            let live = gh
                .delivery_pr(&target().repo, 23, NativeFields::All)
                .await
                .unwrap();
            let mut state = gh.0.lock().unwrap();
            state.delivery_pr = Some(live);
            state.open_prs[0].state = "OPEN".into();
        } else if case == "new_pr" {
            gh.0.lock()
                .unwrap()
                .open_prs
                .push(make_pr(24, 17, "agent-beta", &tip, &[], &[]));
        } else if case == "other_branch" {
            gh.0.lock().unwrap().open_prs[0].head_ref = "release".into();
        }
        let mut author = runner(&gh, RecordingTelemetry::new());
        author.ports.git = git.clone();
        author.config.merge.delete_branch = case != "disabled";
        author.reconcile_pending(&[]).await.unwrap();
        let deleted = git.deleted_branches.lock().unwrap();
        if matches!(case, "unchanged" | "stale_self") {
            assert_eq!(*deleted, [("issue/17-work".into(), target().head_sha)]);
        } else {
            assert!(deleted.is_empty(), "{case}");
            assert_eq!(*git.remote_branch.lock().unwrap(), Ok(Some(tip)));
        }
        assert_eq!(gh.0.lock().unwrap().merge_pr_attempts, 0);
    }
}

#[tokio::test]
async fn recovered_merge_accepts_a_branch_removed_or_reused_during_deletion() {
    for after in [None, Some("d".repeat(40))] {
        let gh = landed().await;
        let git = FakeGitWorkspace::new();
        *git.remote_branch.lock().unwrap() = Ok(Some(target().head_sha));
        git.delete_failure_tips
            .lock()
            .unwrap()
            .push_back(after.clone());
        let telemetry = RecordingTelemetry::new();
        let mut author = runner(&gh, telemetry.clone());
        author.ports.git = git.clone();
        author.reconcile_pending(&[]).await.unwrap();

        assert!(matches!(
            author.pending_continuation(23),
            Some(Continuation::Completion(_))
        ));
        assert!(git.deleted_branches.lock().unwrap().is_empty());
        assert_eq!(*git.remote_branch.lock().unwrap(), Ok(after.clone()));
        let merged = telemetry
            .events()
            .into_iter()
            .find(|e| e.event == events::PR_MERGED)
            .unwrap();
        assert_eq!(merged.fields["branch_deleted"], json!(after.is_none()));
    }
}

#[tokio::test]
async fn recovered_merge_retries_cleanup_before_emitting_or_closing_the_issue() {
    let gh = landed().await;
    gh.0.lock().unwrap().issues.get_mut(&17).unwrap().state = "open".into();
    let git = FakeGitWorkspace::new();
    *git.remote_branch.lock().unwrap() = Ok(Some(target().head_sha));
    git.delete_failure_tips
        .lock()
        .unwrap()
        .push_back(Some(target().head_sha));
    let clock = FakeRuntime::new();
    let telemetry = RecordingTelemetry::new();
    let backlog = FakeBacklog::new(BacklogScanSnapshot::default(), vec![]);
    let mut author = runner(&gh, telemetry.clone());
    author.ports.git = git.clone();
    author.ports.runtime = clock.clone();
    author.ports.backlog = backlog.clone();

    author.reconcile_pending(&[]).await.unwrap();
    assert!(
        !telemetry
            .events()
            .iter()
            .any(|e| e.event == events::PR_MERGED)
    );
    assert!(backlog.recorded_mutations.lock().unwrap().is_empty());
    {
        let state = gh.0.lock().unwrap();
        assert_eq!(state.closed_issues, [] as [u64; 0]);
        assert!(!state.issues[&17].has_any_label(&[LABEL_NEEDS_HUMAN]));
        assert!(!has_any_label_ci(
            &state.open_prs[0].labels,
            &[LABEL_NEEDS_HUMAN]
        ));
    }

    *clock.now.lock().unwrap() += chrono::Duration::seconds(60);
    author.reconcile_pending(&[]).await.unwrap();
    assert!(matches!(
        author.pending_continuation(23),
        Some(Continuation::Completion(_))
    ));
    assert_eq!(*git.remote_branch.lock().unwrap(), Ok(None));
    assert_eq!(gh.0.lock().unwrap().closed_issues, [17]);
    assert_eq!(
        *backlog.recorded_mutations.lock().unwrap(),
        [BacklogMutation::complete(17)]
    );
    let merged: Vec<_> = telemetry
        .events()
        .into_iter()
        .filter(|e| e.event == events::PR_MERGED)
        .collect();
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].fields["branch_deleted"], json!(true));
}

fn remove(live: &mut DeliveryPr, actor: &str) {
    live.auto_merge = RequestState::Absent;
    live.queue = RequestState::Absent;
    live.events.push(DeliveryEvent {
        id: "removed".into(),
        at: live.events[0].at,
        actor: Some(MarkerActor::new(actor)),
        kind: match live.events[0].kind {
            DeliveryEventKind::Enabled(_) => DeliveryEventKind::Disabled {
                reason: None,
                reason_code: None,
            },
            _ => DeliveryEventKind::Removed {
                queue_id: Some("queue".into()),
                before_sha: None,
                reason: Some("failed".into()),
            },
        },
    });
}

#[tokio::test]
async fn pending_lost_response_repairs_only_the_index_and_keeps_unrelated_owned_work_actionable() {
    let gh = pending(DeliveryOperation::AutoMerge).await;
    {
        let mut state = gh.0.lock().unwrap();
        let live = state.native.get_mut(&23).unwrap();
        live.auto_merge = RequestState::Absent;
        live.events.clear();
        state.open_prs[0].labels.clear();
        state
            .open_prs
            .push(make_pr(24, 18, "agent-alpha", &"d".repeat(40), &[], &[]));
        state
            .issues
            .insert(18, base_issue(18, &["agent-alpha"], &[]));
        state
            .issues
            .insert(17, base_issue(17, &["agent-alpha"], &[]));
        state.check_runs.insert("d".repeat(40), green_ci());
    }
    let mut first = runner(&gh, RecordingTelemetry::new());
    assert!(matches!(
        first.run_once().await.unwrap(),
        CycleOutcome::PrAwaitingReview { pr_number: 24, .. }
    ));
    assert_eq!(first.pending_continuation(23), Some(&Continuation::Waiting));
    let mut resumed = runner(&gh, RecordingTelemetry::new());
    let clock = FakeRuntime::new();
    *clock.now.lock().unwrap() += chrono::Duration::minutes(31);
    resumed.ports.runtime = clock;
    resumed.run_once().await.unwrap();
    assert_eq!(
        resumed.pending_continuation(23),
        Some(&Continuation::Human("dispatch_timeout"))
    );
    let state = gh.0.lock().unwrap();
    assert_eq!(
        state
            .posted_comments
            .iter()
            .filter(|(n, _)| *n == 23)
            .count(),
        1
    );
    assert_eq!(
        state.added_labels.iter().filter(|(n, _)| *n == 23).count(),
        2
    );
    assert_eq!(state.withdrawals, []);
    assert_eq!(state.merge_pr_attempts, 0);
}

#[tokio::test]
async fn pending_disabled_policy_records_once_and_observes_cancellation_races_across_restart() {
    for (op, action) in [
        (DeliveryOperation::AutoMerge, Withdrawal::DisableAutoMerge),
        (DeliveryOperation::MergeQueue, Withdrawal::Dequeue),
    ] {
        for case in ["merge", "removed", "still_active", "failed_record"] {
            let gh = pending(op).await;
            {
                let mut state = gh.0.lock().unwrap();
                state.open_prs[0].labels.clear();
                match case {
                    "merge" => {
                        let mut issue = base_issue(17, &[], &[]);
                        issue.state = "closed".into();
                        state.issues.insert(17, issue);
                        state.after_withdraw = Some(merge);
                        state.delivery_tips.insert("main".into(), "c".repeat(40));
                        state
                            .delivery_ancestry
                            .insert((target().target_sha, "c".repeat(40)));
                    }
                    "removed" => state.after_withdraw = Some(|p| remove(p, "agent-alpha")),
                    "failed_record" => {
                        state.missing_comment_ids.insert(23);
                    }
                    _ => {}
                }
            }
            for pass in 0..2 {
                let mut resumed = runner(&gh, RecordingTelemetry::new());
                assert_eq!(resumed.run_once().await.unwrap(), CycleOutcome::Idle);
                if case == "merge" && pass == 1 {
                    assert!(resumed.pending_continuation(23).is_none());
                    continue;
                }
                let outcome = resumed.pending_continuation(23).unwrap();
                match case {
                    "merge" => assert!(
                        matches!(outcome, Continuation::Completion(m) if m.sha == "c".repeat(40))
                    ),
                    "removed" => assert_eq!(*outcome, Continuation::Withdrawn),
                    _ => assert!(matches!(outcome, Continuation::Human(_))),
                }
            }
            let state = gh.0.lock().unwrap();
            assert_eq!(
                state.withdrawals,
                if case == "failed_record" {
                    vec![]
                } else {
                    vec![action]
                }
            );
            assert_eq!(state.added_labels.len(), 2);
            if case == "merge" {
                assert_eq!(state.posted_comments.len(), 4);
                assert_eq!(state.removed_labels, [(23, LABEL_PENDING.into())]);
            } else {
                assert_eq!(state.posted_comments.len(), 2);
                assert_eq!(state.removed_labels, []);
            }
            assert_eq!(state.closed_issues, [] as [u64; 0]);
            assert_eq!(state.merge_pr_attempts, 0);
        }
    }
}

#[tokio::test]
async fn pending_merge_requires_both_bases_and_landing_on_the_live_default_branch() {
    for case in [
        "landed",
        "unlanded",
        "missing",
        "wrong_base",
        "wrong_target",
    ] {
        let gh = pending(DeliveryOperation::MergeQueue).await;
        let merged = "c".repeat(40);
        let base = "e".repeat(40);
        let tip = "d".repeat(40);
        {
            let mut state = gh.0.lock().unwrap();
            let live = state.native.get_mut(&23).unwrap();
            merge(live);
            live.base_sha.clone_from(&base);
            let mut issue = base_issue(17, &[], &[]);
            issue.state = "closed".into();
            state.issues.insert(17, issue);
            state.open_prs[0].state = "MERGED".into();
            if case != "wrong_target" {
                state
                    .delivery_ancestry
                    .insert((target().target_sha, merged.clone()));
            }
            if case != "wrong_base" {
                state.delivery_ancestry.insert((base, merged.clone()));
            }
            if case != "unlanded" {
                state
                    .delivery_ancestry
                    .insert((merged.clone(), tip.clone()));
            }
            if case != "missing" {
                state.delivery_tips.insert("main".into(), tip);
            }
        }
        let mut resumed = runner(&gh, RecordingTelemetry::new());
        resumed.reconcile_pending(&[]).await.unwrap();
        let outcome = resumed.pending_continuation(23).unwrap();
        if case == "landed" {
            assert!(matches!(outcome, Continuation::Completion(m) if m.sha == merged));
        } else {
            assert_eq!(*outcome, Continuation::Human("merge_unverified"), "{case}");
        }
    }
}

#[tokio::test]
async fn pending_foreign_request_human_removal_and_proven_queue_ejection_never_dispatch() {
    for case in [
        "foreign",
        "human",
        "ejected",
        "other_bot",
        "unknown",
        "trace",
        "mismatch",
    ] {
        let gh = pending(DeliveryOperation::MergeQueue).await;
        {
            let mut state = gh.0.lock().unwrap();
            let live = state.native.get_mut(&23).unwrap();
            match case {
                "foreign" => live.events[0].actor = Some(MarkerActor::new("someone")),
                "trace" => state.open_prs[0].body = "Closes #17".into(),
                "mismatch" => {
                    merge(live);
                    state.open_prs[0].state = "MERGED".into();
                    state.open_prs[0].head_sha = "d".repeat(40);
                }
                "ejected" => remove(live, "github-merge-queue[bot]"),
                "other_bot" => remove(live, "github[bot]"),
                "human" => remove(live, "operator"),
                _ => {
                    remove(live, "github[bot]");
                    live.events[1].actor = None;
                }
            }
        }
        let mut resumed = runner(&gh, RecordingTelemetry::new());
        assert_eq!(resumed.run_once().await.unwrap(), CycleOutcome::Idle);
        let next = resumed.pending_continuation(23).unwrap();
        if case == "ejected" {
            assert!(matches!(next, Continuation::Ejected(event) if event.id == "removed"));
        } else if matches!(case, "other_bot" | "human" | "unknown") {
            assert_eq!(*next, Continuation::Human("external_removal"));
        } else {
            assert!(matches!(next, Continuation::Human(_)));
        }
        let state = gh.0.lock().unwrap();
        assert!(state.withdrawals.is_empty() && state.removed_labels.is_empty());
        assert_eq!(state.posted_comments.len(), 1);
    }
}

#[tokio::test]
async fn pending_diverged_lineage_only_allows_verified_author_withdrawal() {
    for case in [
        "force_push",
        "retarget",
        "foreign",
        "inactive",
        "closed",
        "update",
        "followup",
    ] {
        let op = if case == "update" {
            DeliveryOperation::Update
        } else {
            DeliveryOperation::MergeQueue
        };
        let gh = pending(op).await;
        if matches!(case, "followup" | "retarget") {
            record(
                &mut runner(&gh, RecordingTelemetry::new()),
                &target(),
                if case == "followup" {
                    DeliveryPhase::Followup
                } else {
                    DeliveryPhase::Accepted
                },
            )
            .await;
        }
        let open = {
            let mut state = gh.0.lock().unwrap();
            if case == "retarget" {
                state.open_prs[0].base_ref = "release".into();
                state.native.get_mut(&23).unwrap().base_sha = "e".repeat(40);
            } else {
                state.open_prs[0].head_sha = "d".repeat(40);
            }
            match case {
                "foreign" => {
                    state.native.get_mut(&23).unwrap().events[0].actor =
                        Some(MarkerActor::new("other"));
                }
                "inactive" => remove(state.native.get_mut(&23).unwrap(), "operator"),
                "closed" => state.open_prs[0].state = "CLOSED".into(),
                _ => {}
            }
            state.after_withdraw = Some(|p| remove(p, "agent-alpha"));
            state.open_prs.clone()
        };
        let mut resumed = runner(&gh, RecordingTelemetry::new());
        resumed.reconcile_pending(&open).await.unwrap();
        let outcome = resumed.pending_continuation(23).unwrap();
        let state = gh.0.lock().unwrap();
        if matches!(case, "force_push" | "retarget") {
            assert_eq!(*outcome, Continuation::Withdrawn, "{case}");
            assert_eq!(state.withdrawals, [Withdrawal::Dequeue]);
        } else {
            assert_eq!(
                *outcome,
                Continuation::Human("lineage_unverified"),
                "{case}"
            );
            assert_eq!(state.withdrawals, []);
        }
    }
}

#[tokio::test]
async fn pending_checks_current_approval_hold_head_and_original_intent_deadline() {
    for case in [
        "valid",
        "hold",
        "prior_handoff",
        "approval",
        "ci",
        "head",
        "rewritten_base",
        "expired",
    ] {
        let gh = pending(DeliveryOperation::AutoMerge).await;
        let t = target();
        let open = {
            let mut state = gh.0.lock().unwrap();
            state.delivery_change = Some(|e| e.auto_merge_enabled = true);
            state
                .issues
                .insert(17, base_issue(17, &["agent-alpha"], &[]));
            if case != "approval" {
                state.pr_reviews.insert(
                    23,
                    stage6_check_runs::approved_pr(&t.head_sha)
                        .pr_reviews
                        .remove(&110)
                        .unwrap(),
                );
            }
            if case != "ci" {
                state.check_runs.insert(t.head_sha, green_ci());
            }
            if case == "head" {
                state.open_prs[0].head_sha = "d".repeat(40);
            }
            if case == "rewritten_base" {
                state.native.get_mut(&23).unwrap().base_sha = "e".repeat(40);
            }
            if case == "hold" {
                state
                    .issues
                    .get_mut(&17)
                    .unwrap()
                    .labels
                    .push(LABEL_NEEDS_HUMAN.into());
            }
            if case == "prior_handoff" {
                let comments = state.pr_conversation_comments.get_mut(&t.pr).unwrap();
                let mut handoff = comments[0].clone();
                handoff.id = "910".into();
                handoff.body = fabrica_core::completion::format_human_merge_handoff_comment(
                    t.issue,
                    t.pr,
                    &"d".repeat(40),
                    &fabrica_core::completion::evaluate_human_merge_gate(
                        &[],
                        &[],
                        &[fabrica_core::agent::LABEL_REQUIRE_HUMAN_MERGE.into()],
                        &[],
                    ),
                    1,
                    1,
                    1,
                    None,
                    None,
                );
                comments.push(handoff);
            }
            state.after_withdraw = Some(|p| remove(p, "agent-alpha"));
            state.open_prs.clone()
        };
        let mut resumed = runner(&gh, RecordingTelemetry::new());
        // Exercise recovery in isolation; startup still rejects unwired submission modes.
        resumed.config.merge.mode = MergeMode::AutoMerge;
        resumed.delivery = Some(resumed.read_delivery_evidence().await.unwrap());
        let clock = FakeRuntime::new();
        *clock.now.lock().unwrap() +=
            chrono::Duration::minutes(if case == "expired" { 31 } else { 30 });
        resumed.ports.runtime = clock;
        resumed.reconcile_pending(&open).await.unwrap();
        let outcome = resumed.pending_continuation(23).unwrap();
        match case {
            "valid" => assert_eq!(*outcome, Continuation::Waiting),
            "expired" => assert_eq!(*outcome, Continuation::Human("withdrawn_after_timeout")),
            _ => assert_eq!(*outcome, Continuation::Withdrawn),
        }
        let state = gh.0.lock().unwrap();
        assert_eq!(state.withdrawals.len(), usize::from(case != "valid"));
        if case == "expired" {
            assert!(state.issues[&17].has_any_label(&[LABEL_NEEDS_HUMAN]));
        } else {
            assert_eq!(state.added_labels.len(), 1);
        }
    }
}

#[tokio::test]
async fn pending_wait_rotates_pages_and_counts_unindexed_work_once_against_both_caps() {
    for (agent_cap, repo_cap, allowed) in [(1, 2, false), (2, 1, false), (2, 2, true)] {
        let gh = pending(DeliveryOperation::Update).await;
        {
            let mut state = gh.0.lock().unwrap();
            state.issues.insert(11, base_issue(11, &[], &[]));
            state.open_prs[0].labels.clear();
            state.open_prs[0].head_ref = "feature".into();
            state.pending_pages.push_back(DeliveryPage {
                numbers: vec![],
                next: Some(DeliveryCursor {
                    repo: target().repo,
                    author: "agent-alpha".into(),
                    scan: DeliveryScan::Pending,
                    after: "cursor".into(),
                    scanned: 100,
                    total: 101,
                }),
            });
        }
        let clock = FakeRuntime::new();
        let mut config = FabricaConfig::default();
        config.checks.local_command = None;
        config.limits.max_active_issues_per_agent = agent_cap;
        config.limits.max_active_backlog_items = repo_cap;
        let backlog = FakeBacklog::new(
            BacklogScanSnapshot {
                eligible_items: vec![EligibleBacklogItem {
                    issue_number: 11,
                    subsystems: vec![],
                }],
                ..Default::default()
            },
            vec![],
        );
        let mut resumed = make_runner(
            config,
            gh.clone(),
            backlog,
            FakeGitWorkspace::new(),
            ready_and_impl_stage_runner(),
            FakeLocalChecks::new(vec![]),
            clock.clone(),
            RecordingTelemetry::new(),
        );
        for _ in 0..2 {
            assert_eq!(resumed.run_once().await.unwrap(), CycleOutcome::Idle);
            assert_eq!(
                resumed.pending_continuation(23),
                Some(&Continuation::Update)
            );
        }
        assert_eq!(gh.0.lock().unwrap().page_reads.len(), 1);
        *clock.now.lock().unwrap() += chrono::Duration::seconds(60);
        let outcome = resumed.run_once().await.unwrap();
        assert_eq!(
            matches!(
                outcome,
                CycleOutcome::PrOpened {
                    issue_number: 11,
                    ..
                }
            ),
            allowed,
            "{outcome:?}"
        );
        let state = gh.0.lock().unwrap();
        assert_eq!(state.page_reads, [None, Some("cursor".into())]);
        assert_eq!(state.withdrawals, []);
    }
}

#[tokio::test]
async fn pending_backoff_survives_restart_without_extending_the_intent_deadline() {
    let gh = pending(DeliveryOperation::Update).await;
    let resume = Arc::new(Mutex::new(None));
    let saved = resume.clone();
    let mut first =
        runner(&gh, RecordingTelemetry::new()).with_delivery_cooldown(None, move |until| {
            *saved.lock().unwrap() = Some(until);
            Ok(())
        });
    gh.0.lock().unwrap().delivery_backoff = Duration::from_mins(35);
    assert_eq!(first.run_once().await.unwrap(), CycleOutcome::Idle);
    gh.0.lock().unwrap().delivery_backoff = Duration::ZERO;
    let mut restarted = runner(&gh, RecordingTelemetry::new())
        .with_delivery_cooldown(*resume.lock().unwrap(), |_| Ok(()));
    let clock = FakeRuntime::new();
    restarted.ports.runtime = clock.clone();
    *clock.now.lock().unwrap() += chrono::Duration::seconds(2099);
    assert_eq!(restarted.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(gh.0.lock().unwrap().page_reads.len(), 0);
    *clock.now.lock().unwrap() += chrono::Duration::seconds(1);
    restarted.run_once().await.unwrap();
    assert_eq!(
        restarted.pending_continuation(23),
        Some(&Continuation::Human("update_unresolved"))
    );
    assert_eq!(gh.0.lock().unwrap().page_reads.len(), 1);
}

#[tokio::test]
async fn pending_restart_does_not_reimplement_a_closed_pr_without_a_backlog_row() {
    let gh = github();
    let t = target();
    let telemetry = RecordingTelemetry::new();
    record(
        &mut runner(&gh, telemetry.clone()),
        &t,
        DeliveryPhase::Intent,
    )
    .await;
    {
        let mut state = gh.0.lock().unwrap();
        state.open_prs[0].state = "CLOSED".into();
        state
            .issues
            .insert(t.issue, base_issue(t.issue, &["agent-alpha"], &[]));
    }
    for _ in 0..2 {
        runner(&gh, telemetry.clone()).run_once().await.unwrap();
    }
    let state = gh.0.lock().unwrap();
    assert!(state.created_prs.is_empty() && state.merged_prs.is_empty());
    assert!(state.issues[&t.issue].has_any_label(&[LABEL_NEEDS_HUMAN]));
    assert_eq!(
        state
            .posted_comments
            .iter()
            .filter(|(_, body)| body.contains(":retired"))
            .count(),
        1
    );
}
fn target() -> DeliveryTarget {
    DeliveryTarget {
        repo: "example-org/example-repo".into(),
        pr: 23,
        issue: 17,
        head_sha: "a".repeat(40),
        target_sha: "b".repeat(40),
        operation: DeliveryOperation::MergeQueue,
    }
}

fn github() -> Arc<FakeGitHub> {
    let t = target();
    let mut pr = make_pr(t.pr, t.issue, "agent-alpha", &t.head_sha, &[], &[]);
    write!(
        pr.body,
        "\n<!-- fabrica:trace v=1 issue=17 trace_id={} claimed_at=2026-12-10T14:00:00Z -->",
        compute_issue_trace_id(&t.repo, t.issue)
    )
    .unwrap();
    FakeGitHub::new(FakeGitHubState {
        open_prs: vec![pr],
        ..Default::default()
    })
}

fn runner(gh: &Arc<FakeGitHub>, telemetry: Arc<RecordingTelemetry>) -> IssueAgentRunner {
    runner_at(gh, telemetry, target().target_sha)
}

fn runner_at(
    gh: &Arc<FakeGitHub>,
    telemetry: Arc<RecordingTelemetry>,
    base: String,
) -> IssueAgentRunner {
    let git = FakeGitWorkspace::new();
    *git.remote_branch.lock().unwrap() = Ok(Some(base));
    make_runner(
        FabricaConfig::default(),
        gh.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git,
        FakeStageRunner::new(vec![Box::new(|_, req, _| {
            assert_eq!(req.stage, Stage::Followup);
            Ok(ok_stage_result(
                StageOutput::Followup(FollowupOutput {
                    schema_version: 1,
                    stage: Stage::Followup,
                    summary: "No follow-ups.".into(),
                    proposals: vec![],
                }),
                0.1,
            ))
        })]),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        telemetry,
    )
}

async fn record(runner: &mut IssueAgentRunner, target: &DeliveryTarget, phase: DeliveryPhase) {
    let checkpoint = target.checkpoint(phase);
    assert!(matches!(
        runner.record_delivery(&checkpoint).await.unwrap(),
        DeliveryWrite::Recorded(r) if r.checkpoint == checkpoint
    ));
}

async fn retire_and_clean_up(runner: &mut IssueAgentRunner, target: &DeliveryTarget) {
    record(runner, target, DeliveryPhase::Retired).await;
    let snapshot = runner.reconcile_delivery_index(target).await.unwrap();
    assert!(!snapshot.indexed);
}

#[tokio::test]
async fn moved_head_requires_retirement_before_another_delivery() {
    for operation in [
        DeliveryOperation::Update,
        DeliveryOperation::AutoMerge,
        DeliveryOperation::MergeQueue,
    ] {
        let gh = github();
        let mut runner = runner(&gh, RecordingTelemetry::new());
        let old = DeliveryTarget {
            operation,
            ..target()
        };
        record(&mut runner, &old, DeliveryPhase::Intent).await;
        if operation == DeliveryOperation::Update {
            record(&mut runner, &old, DeliveryPhase::Accepted).await;
        }
        let next = DeliveryTarget {
            head_sha: "d".repeat(40),
            ..target()
        };
        gh.0.lock().unwrap().open_prs[0]
            .head_sha
            .clone_from(&next.head_sha);
        let prior = runner.read_delivery(&old).await.unwrap();
        assert_eq!(prior.record.unwrap().checkpoint.target, old);
        for phase in [
            DeliveryPhase::Intent,
            DeliveryPhase::Accepted,
            DeliveryPhase::Followup,
        ] {
            assert!(
                runner
                    .record_delivery(&old.checkpoint(phase))
                    .await
                    .is_err()
            );
        }
        let intent = next.checkpoint(DeliveryPhase::Intent);
        assert!(runner.record_delivery(&intent).await.is_err());
        retire_and_clean_up(&mut runner, &old).await;
        record(&mut runner, &next, DeliveryPhase::Intent).await;
        assert!(runner.reconcile_delivery_index(&old).await.is_err());
        assert!(runner.read_delivery(&next).await.unwrap().indexed);
    }
}

#[tokio::test]
async fn moved_head_with_lost_index_can_retire_but_not_repair_or_advance() {
    let gh = github();
    let mut runner = runner(&gh, RecordingTelemetry::new());
    let t = target();
    gh.0.lock().unwrap().pr_head_sha_on_get.insert(
        t.pr,
        VecDeque::from([t.head_sha.clone(), t.head_sha.clone(), "d".repeat(40)]),
    );
    assert!(
        runner
            .record_delivery(&t.checkpoint(DeliveryPhase::Intent))
            .await
            .is_err()
    );
    gh.0.lock().unwrap().open_prs[0].labels.clear();
    assert!(runner.reconcile_delivery_index(&t).await.is_err());
    retire_and_clean_up(&mut runner, &t).await;
    assert_eq!(gh.0.lock().unwrap().added_labels.len(), 1);
}

#[tokio::test]
async fn retired_update_allows_distinct_work_but_not_merge_reentry_on_same_head() {
    for operation in [
        DeliveryOperation::AutoMerge,
        DeliveryOperation::MergeQueue,
        DeliveryOperation::Update,
    ] {
        let gh = github();
        let mut first = runner(&gh, RecordingTelemetry::new());
        let update = DeliveryTarget {
            operation: DeliveryOperation::Update,
            ..target()
        };
        record(&mut first, &update, DeliveryPhase::Intent).await;
        retire_and_clean_up(&mut first, &update).await;
        assert!(matches!(
            first
                .record_delivery(&update.checkpoint(DeliveryPhase::Intent))
                .await
                .unwrap(),
            DeliveryWrite::Observe(_)
        ));
        let mut next = DeliveryTarget {
            operation,
            ..target()
        };
        if operation == DeliveryOperation::Update {
            next.target_sha = "c".repeat(40);
        }
        let mut resumed = runner_at(&gh, RecordingTelemetry::new(), next.target_sha.clone());
        record(&mut resumed, &next, DeliveryPhase::Intent).await;
        if operation != DeliveryOperation::Update {
            retire_and_clean_up(&mut resumed, &next).await;
            next.operation = if operation == DeliveryOperation::AutoMerge {
                DeliveryOperation::MergeQueue
            } else {
                DeliveryOperation::AutoMerge
            };
            assert!(
                resumed
                    .record_delivery(&next.checkpoint(DeliveryPhase::Intent))
                    .await
                    .is_err()
            );
        }
    }
}

#[tokio::test]
async fn retired_merge_allows_base_update_but_requires_new_head_for_merge_reentry() {
    for operation in [DeliveryOperation::AutoMerge, DeliveryOperation::MergeQueue] {
        let gh = github();
        let mut first = runner(&gh, RecordingTelemetry::new());
        let merge = DeliveryTarget {
            operation,
            ..target()
        };
        record(&mut first, &merge, DeliveryPhase::Intent).await;
        retire_and_clean_up(&mut first, &merge).await;

        let update = DeliveryTarget {
            operation: DeliveryOperation::Update,
            target_sha: "c".repeat(40),
            ..merge
        };
        let mut resumed = runner_at(&gh, RecordingTelemetry::new(), update.target_sha.clone());
        record(&mut resumed, &update, DeliveryPhase::Intent).await;
        retire_and_clean_up(&mut resumed, &update).await;

        let mut retry = DeliveryTarget {
            operation,
            ..update
        };
        assert!(
            resumed
                .record_delivery(&retry.checkpoint(DeliveryPhase::Intent))
                .await
                .is_err()
        );
        retry.head_sha = "d".repeat(40);
        gh.0.lock().unwrap().open_prs[0]
            .head_sha
            .clone_from(&retry.head_sha);
        record(&mut resumed, &retry, DeliveryPhase::Intent).await;
    }
}

#[tokio::test]
async fn done_merge_blocks_new_delivery_even_on_a_new_head() {
    let gh = github();
    let mut runner = runner(&gh, RecordingTelemetry::new());
    let merge = target();
    for phase in [
        DeliveryPhase::Intent,
        DeliveryPhase::Followup,
        DeliveryPhase::Done,
    ] {
        record(&mut runner, &merge, phase).await;
    }
    assert!(
        !runner
            .reconcile_delivery_index(&merge)
            .await
            .unwrap()
            .indexed
    );

    let head_sha = "d".repeat(40);
    gh.0.lock().unwrap().open_prs[0]
        .head_sha
        .clone_from(&head_sha);
    for operation in [
        DeliveryOperation::Update,
        DeliveryOperation::AutoMerge,
        DeliveryOperation::MergeQueue,
    ] {
        let next = DeliveryTarget {
            head_sha: head_sha.clone(),
            operation,
            ..target()
        };
        assert!(
            runner
                .record_delivery(&next.checkpoint(DeliveryPhase::Intent))
                .await
                .is_err()
        );
    }
    let state = gh.0.lock().unwrap();
    assert_eq!(state.added_labels.len(), 1);
    assert_eq!(state.posted_comments.len(), 3);
}

#[tokio::test]
async fn crash_after_intent_repairs_only_the_index_then_finishes_once() {
    let gh = github();
    let t = target();
    let intent = t.checkpoint(DeliveryPhase::Intent);
    let mut first = runner(&gh, RecordingTelemetry::new());
    assert!(matches!(
        first.record_delivery(&intent).await.unwrap(),
        DeliveryWrite::Recorded(_)
    ));
    drop(first);
    gh.0.lock().unwrap().open_prs[0].labels.clear();
    let mut next = runner(&gh, RecordingTelemetry::new());
    assert!(matches!(
        next.record_delivery(&intent).await.unwrap(),
        DeliveryWrite::Observe(_)
    ));
    assert!(!next.read_delivery(&t).await.unwrap().indexed);
    let mut changed = t.clone();
    changed.operation = DeliveryOperation::AutoMerge;
    assert!(
        next.record_delivery(&changed.checkpoint(DeliveryPhase::Intent))
            .await
            .is_err()
    );
    assert!(next.reconcile_delivery_index(&t).await.unwrap().indexed);
    assert_eq!(gh.0.lock().unwrap().posted_comments.len(), 1);
    for phase in [
        DeliveryPhase::Accepted,
        DeliveryPhase::Followup,
        DeliveryPhase::Done,
    ] {
        let checkpoint = t.checkpoint(phase);
        assert!(matches!(
            next.record_delivery(&checkpoint).await.unwrap(),
            DeliveryWrite::Recorded(_)
        ));
        assert!(matches!(
            next.record_delivery(&checkpoint).await.unwrap(),
            DeliveryWrite::Observe(_)
        ));
    }
    assert!(next.read_delivery(&t).await.unwrap().indexed);
    assert!(!next.reconcile_delivery_index(&t).await.unwrap().indexed);
    assert!(!next.reconcile_delivery_index(&t).await.unwrap().indexed);
    assert!(matches!(
        next.record_delivery(&intent).await.unwrap(),
        DeliveryWrite::Observe(_)
    ));
    let state = gh.0.lock().unwrap();
    assert_eq!(state.posted_comments.len(), 4);
    assert_eq!(state.removed_labels, [(t.pr, LABEL_PENDING.into())]);
    assert_eq!(state.added_labels.len(), 2);
}

#[tokio::test]
async fn index_only_and_failed_label_readback_never_start_work() {
    let gh = github();
    let t = target();
    let mut runner = runner(&gh, RecordingTelemetry::new());
    gh.0.lock().unwrap().get_pr_errors = VecDeque::from([None, Some("read-back failed".into())]);
    let intent = t.checkpoint(DeliveryPhase::Intent);
    assert!(runner.record_delivery(&intent).await.is_err());
    let snapshot = runner.read_delivery(&t).await.unwrap();
    assert!(snapshot.indexed && snapshot.record.is_none());
    for phase in [
        DeliveryPhase::Intent,
        DeliveryPhase::Accepted,
        DeliveryPhase::Retired,
    ] {
        assert!(runner.record_delivery(&t.checkpoint(phase)).await.is_err());
    }
    assert!(runner.reconcile_delivery_index(&t).await.is_err());
    let state = gh.0.lock().unwrap();
    assert!(state.posted_comments.is_empty() && state.removed_labels.is_empty());
}

#[tokio::test]
async fn lost_intent_readback_requires_observation_and_retirement_before_cleanup() {
    let gh = github();
    let t = target();
    let mut runner = runner(&gh, RecordingTelemetry::new());
    gh.0.lock().unwrap().pr_conversation_error_on_call = Some((3, "read-back failed".into()));
    let intent = t.checkpoint(DeliveryPhase::Intent);
    assert!(runner.record_delivery(&intent).await.is_err());
    assert_eq!(gh.0.lock().unwrap().posted_comments.len(), 1);
    assert!(matches!(
        runner.record_delivery(&intent).await.unwrap(),
        DeliveryWrite::Observe(_)
    ));
    assert!(matches!(
        runner
            .record_delivery(&t.checkpoint(DeliveryPhase::Retired))
            .await
            .unwrap(),
        DeliveryWrite::Recorded(_)
    ));
    assert!(!runner.reconcile_delivery_index(&t).await.unwrap().indexed);
    assert!(matches!(
        runner.record_delivery(&intent).await.unwrap(),
        DeliveryWrite::Observe(_)
    ));
    assert_eq!(gh.0.lock().unwrap().posted_comments.len(), 2);
}

#[tokio::test]
async fn readback_requires_author_trace_and_live_lineage_and_redacts_rejections() {
    let gh = github();
    let t = target();
    let telemetry = RecordingTelemetry::new();
    let mut runner = runner(&gh, telemetry.clone());
    let mut wrong = t.clone();
    wrong.target_sha = "e".repeat(40);
    assert!(
        runner
            .record_delivery(&wrong.checkpoint(DeliveryPhase::Intent))
            .await
            .is_err()
    );
    assert_eq!(gh.0.lock().unwrap().added_labels, []);
    gh.0.lock().unwrap().comment_author = Some("sibling[bot]".into());
    assert!(
        runner
            .record_delivery(&t.checkpoint(DeliveryPhase::Intent))
            .await
            .is_err()
    );
    {
        let mut state = gh.0.lock().unwrap();
        let mut bad = state.pr_conversation_comments[&t.pr][0].clone();
        bad.id = "1002".into();
        bad.body = "<!-- fabrica:idempotency v=1 key=delivery:PRIVATE_BODY -->".into();
        bad.author_login = "agent-alpha".into();
        state
            .pr_conversation_comments
            .get_mut(&t.pr)
            .unwrap()
            .push(bad);
    }
    assert!(runner.read_delivery(&t).await.unwrap().record.is_none());
    let events = telemetry.events();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event == events::MARKER_REJECTED)
            .count(),
        2
    );
    assert!(!format!("{events:?}").contains("PRIVATE_BODY"));
    gh.0.lock().unwrap().open_prs[0].body = "Closes #17".into();
    assert!(runner.read_delivery(&t).await.is_err());
}

#[tokio::test]
async fn duplicates_preserve_first_server_deadline_and_numeric_order() {
    let gh = github();
    let t = target();
    let runner = runner(&gh, RecordingTelemetry::new());
    let comment = |id: &str, minute, phase| PrConversationComment {
        id: id.into(),
        author_login: "agent-alpha".into(),
        author_user_type: None,
        author_association: AuthorAssociation::Member,
        created_at: Utc.with_ymd_and_hms(2026, 12, 10, 15, minute, 0).unwrap(),
        body: t.checkpoint(phase).format_comment_line().unwrap(),
    };
    let intent = comment("9", 1, DeliveryPhase::Intent);
    gh.0.lock().unwrap().pr_conversation_comments.insert(
        t.pr,
        vec![
            comment("8", 2, DeliveryPhase::Intent),
            comment("10", 1, DeliveryPhase::Accepted),
            intent.clone(),
            intent.clone(),
        ],
    );
    let record = runner.read_delivery(&t).await.unwrap().record.unwrap();
    assert_eq!(record.intent_at, intent.created_at);
    assert_eq!(record.comment_id, 10);
    assert_eq!(record.checkpoint.phase, DeliveryPhase::Accepted);
    // A missing followup must not make a later done look safe to replay.
    gh.0.lock().unwrap().pr_conversation_comments.insert(
        t.pr,
        vec![intent.clone(), comment("11", 2, DeliveryPhase::Done)],
    );
    assert!(runner.read_delivery(&t).await.is_err());
    gh.0.lock()
        .unwrap()
        .pr_conversation_comments
        .insert(t.pr, vec![intent, comment("9", 1, DeliveryPhase::Retired)]);
    assert!(runner.read_delivery(&t).await.is_err());
}
