use super::*;
use fabrica_core::convergence::PrReviewThreadComment;
use fabrica_core::output::parse_and_validate_stage_output;

fn review_state() -> FakeGitHubState {
    let mut state = stage4_final_check_state();
    state.open_prs[0].assignees = vec!["agent-alpha".into()];
    state.pr_reviews.insert(
        60,
        vec![PrReview {
            id: 701,
            author: "agent-gamma".into(),
            author_association: AuthorAssociation::Contributor,
            state: "CHANGES_REQUESTED".into(),
            commit_id: Some("b".repeat(40)),
            body: "## Findings\n\n- **[blocking]** `src/lib.rs:2`: Handle missing input.".into(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 0, 0).unwrap()),
        }],
    );
    state
}

fn approval(login: &str) -> PrReview {
    PrReview {
        id: 1,
        author: login.into(),
        author_association: AuthorAssociation::Contributor,
        state: "APPROVED".into(),
        commit_id: Some("a".repeat(40)),
        body: String::new(),
        submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap()),
    }
}

fn substitute(
    github: &Arc<FakeGitHub>,
    git: Arc<FakeGitWorkspace>,
    stages: Vec<StageCallback>,
) -> IssueAgentRunner {
    let mut config = FabricaConfig::default();
    config.review.wait_for_ci = false;
    let pool = ["agent-alpha", "agent-gamma", "peer[bot]", "other[bot]"];
    config.agents.trusted_logins = pool.map(String::from).into();
    let mut runner = make_runner(
        config,
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git,
        FakeStageRunner::new(stages),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    );
    runner.ctx.env_overrides.trusted_agent_logins =
        Some(runner.config.agents.trusted_logins.clone());
    runner
}

#[tokio::test]
async fn stage4_verification_rejects_generic_approval_of_another_peers_blocker() {
    let mut state = resolved_fix();
    state.pr_reviews.get_mut(&60).unwrap()[0].body =
        "Do not swallow network errors.\n\n## Findings\n\n- **[blocking]** `src/lib.rs:2`: Handle missing input.".into();
    let pr = state.open_prs[0].clone();
    let github = FakeGitHub::new(state);
    let runner = substitute(
        &github,
        FakeGitWorkspace::new(),
        vec![Box::new(|_, req, _| {
            for id in ["comment:901", "body:1", "body:5"] {
                assert!(
                    req.rendered_prompt
                        .contains(&format!("review_id=701 finding_id={id}"))
                );
            }
            let review = serde_json::from_value(json!({
                "stage":"review","schema_version":1,"summary":"Fine","review_body":"LGTM",
                "verdict":"approve","findings":[]
            }))
            .unwrap();
            Ok(ok_stage_result(StageOutput::Review(review), 0.2))
        })],
    );
    runner.execute_stage4_peer_review(pr).await.unwrap();
    assert_eq!(github.0.lock().unwrap().submitted_reviews.len(), 0);
}

#[tokio::test]
async fn stage4_verification_original_reviewer_can_approve_without_substitution() {
    let mut state = review_state();
    state.pr_reviews.get_mut(&60).unwrap()[0].author = "agent-alpha".into();
    let pr = state.open_prs[0].clone();
    let github = FakeGitHub::new(state);
    let runner = substitute(
        &github,
        FakeGitWorkspace::new(),
        vec![Box::new(|_, req, _| {
            assert!(req.validation_ctx.review.is_none());
            let review = serde_json::from_value(json!({
                "stage":"review","schema_version":1,"summary":"Fixed","review_body":"Guard added.",
                "verdict":"approve","findings":[]
            }))
            .unwrap();
            Ok(ok_stage_result(StageOutput::Review(review), 0.2))
        })],
    );
    assert!(matches!(
        runner.execute_stage4_peer_review(pr).await.unwrap(),
        CycleOutcome::PeerReviewSubmitted {
            needs_review_removed: true,
            ..
        }
    ));
}

// #968: an invalid backlog should yield no candidates, not abort discovery.
fn resolved_fix() -> FakeGitHubState {
    let mut state = review_state();
    let review = &mut state.pr_reviews.get_mut(&60).unwrap()[0];
    review.body.clear();
    let thread = PrReviewThread {
        id: "T1".into(),
        path: Some("agent_adapter.rs".into()),
        is_resolved: true,
        is_outdated: true,
        line: None,
        start_line: None,
        diff_side: Some(DiffSide::Right),
        start_diff_side: None,
        comments: [
            (
                "agent-gamma",
                "**[blocking]** Invalid backlog parsing must not stop polling.",
            ),
            (
                "agent-beta",
                "Applied your suggestion and resolved this thread.",
            ),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (author, body))| PrReviewThreadComment {
            id: format!("C{i}"),
            database_id: None,
            commit_id: review.commit_id.clone(),
            author: author.into(),
            author_association: AuthorAssociation::Contributor,
            body: body.into(),
            created_at: review.submitted_at,
        })
        .collect(),
    };
    state.pr_review_comments.insert(
        60,
        thread
            .comments
            .iter()
            .zip([901, 902])
            .map(|(c, id)| ReviewCommentSource {
                id,
                node_id: c.id.clone(),
                pull_request_review_id: if id == 901 { 701 } else { 702 },
                original_commit_id: review.commit_id.clone().unwrap(),
                body: c.body.clone(),
                path: "agent_adapter.rs".into(),
                original_line: Some(870),
                in_reply_to_id: (id == 902).then_some(901),
            })
            .collect(),
    );
    state.pr_review_threads.insert(60, vec![thread]);
    state
}

#[tokio::test]
async fn stage4_verification_968_publishes_only_for_unchanged_head_and_review() {
    for change in ["none", "head", "review", "reply", "claimed"] {
        let mut state = resolved_fix();
        if change == "claimed" {
            state.open_prs[0].assignees.clear();
            state.comment_author = Some("peer[bot]".into());
            state.approval_on_submit = Some(approval("peer[bot]"));
            state.check_runs.insert(
                "a".repeat(40),
                vec![make_check(1, "CI", "completed", Some("success"), Some(42))],
            );
        }
        let pr = state.open_prs[0].clone();
        let github = FakeGitHub::new(state);
        let live = github.clone();
        let git = FakeGitWorkspace::new();
        *git.pr_diff.lock().unwrap() = PrDiffSnapshot {
            unified_diff: "diff --git a/agent_adapter.rs b/agent_adapter.rs\n--- a/agent_adapter.rs\n+++ b/agent_adapter.rs\n@@ -870 +870 @@\n-parse_backlog_document(body)?;\n+let Ok(doc) = parse_backlog_document(body) else { return Ok(Vec::new()); };\n".into(),
            diff_stat: String::new(), changed_files: vec!["agent_adapter.rs".into()],
        };
        let mut runner = substitute(
            &github,
            git,
            vec![Box::new(move |_, req, _| {
                for text in [
                    "review_id=701 finding_id=comment:901",
                    "T1 | resolved",
                    "Invalid backlog parsing",
                    "Applied your suggestion",
                    "return Ok(Vec::new())",
                ] {
                    assert!(req.rendered_prompt.contains(text), "missing {text}");
                }
                let output = json!({
                    "schema_version":1, "stage":"review", "summary":"Fixed", "verdict":"approve",
                    "review_body":"The polling loop can continue.", "findings":[],
                    "verification":{"repo":"example-org/example-repo","pr_number":60,"head_sha":"a".repeat(40),
                        "items":[{"review_id":701,"finding_id":"comment:901","outcome":"addressed",
                        "path":"agent_adapter.rs","line":870,"side":"RIGHT",
                        "explanation":"Failed parsing returns an empty candidate list instead of propagating the error.",
                        "regression_check":"Successful parsing still uses the valid rows for discovery."}]}
                });
                let message = format!(
                    "<!-- fabrica:output:start -->\n```json\n{output}\n```\n<!-- fabrica:output:end -->"
                );
                let parsed =
                    parse_and_validate_stage_output(Stage::Review, &message, &req.validation_ctx)
                        .unwrap();
                let mut state = live.0.lock().unwrap();
                match change {
                    "head" => state.open_prs[0].head_sha = "c".repeat(40),
                    "review" => {
                        state.pr_reviews.get_mut(&60).unwrap()[0].state = "DISMISSED".into();
                    }
                    "reply" => {
                        state.pr_review_threads.get_mut(&60).unwrap()[0]
                            .comments
                            .pop();
                    }
                    _ => {}
                }
                Ok(ok_stage_result(parsed.output, 0.2))
            })],
        );
        let telemetry = RecordingTelemetry::new();
        let outcome = if change == "claimed" {
            runner.ports.telemetry = telemetry.clone();
            runner.ctx.agent_login = "peer[bot]".into();
            runner.config.review.wait_for_ci = true;
            runner.run_once().await.unwrap()
        } else {
            runner.execute_stage4_peer_review(pr).await.unwrap()
        };
        let state = github.0.lock().unwrap();
        if change == "claimed" {
            assert!(
                matches!(
                    outcome,
                    CycleOutcome::PeerReviewSubmitted {
                        needs_review_removed: true,
                        ..
                    }
                ),
                "{outcome:?}"
            );
            assert_eq!(state.dismissals.len(), 1);
            let request = &state.dismissals[0];
            assert_eq!(request.original_reviewer, "agent-gamma");
            assert_eq!(request.substitute_reviewer, "peer[bot]");
            assert_eq!((request.review_id, request.approval_id), (701, 1));
            assert_eq!(state.pr_labels_at_review_release, Some(vec![]));
            assert!(
                telemetry
                    .events()
                    .iter()
                    .any(|e| e.event == "review.dismissal"
                        && e.pr_number == Some(60)
                        && e.head_sha.as_ref() == Some(&request.head_sha)
                        && e.fields["original_reviewer"] == "agent-gamma"
                        && e.fields["substitute_reviewer"] == "peer[bot]"
                        && e.fields["review_id"] == 701
                        && e.fields["approval_id"] == 1
                        && e.fields["outcome"] == "verified")
            );
        } else if change == "none" {
            assert_eq!(state.dismissals.len(), 0);
            assert!(matches!(
                outcome,
                CycleOutcome::PeerReviewSubmitted {
                    needs_review_removed: false,
                    ..
                }
            ));
            let request = &state.submitted_reviews[0].1;
            assert_eq!(request.commit_id, "a".repeat(40));
            assert!(request.body.contains("comment:901"));
            assert!(request.body.contains("empty candidate list"));
            assert!(request.body.contains("valid rows"));
        } else {
            assert!(matches!(
                outcome,
                CycleOutcome::PeerReviewDiscardedStale { .. }
            ));
            assert_eq!(state.submitted_reviews.len(), 0);
        }
    }
}

fn verify_folded() -> StageCallback {
    Box::new(|_, req, _| {
        let items: Vec<_> = req.validation_ctx.review.as_ref().unwrap().targets.iter().map(|t| {
            json!({"review_id":t.review_id,"finding_id":t.finding_id,"outcome":"addressed",
                "path":"src/lib.rs","line":2,"side":"RIGHT",
                "explanation":format!("Input guard handles the missing case in review {}.", t.review_id),
                "regression_check":"Valid inputs still reach the original handler."})
        }).collect();
        let review = serde_json::from_value(json!({
            "stage":"review","schema_version":1,"summary":"Fixed","review_body":"Guard added.",
            "verdict":"approve","findings":[],
            "verification":{"repo":"example-org/example-repo","pr_number":60,"head_sha":"a".repeat(40),"items":items}
        })).unwrap();
        Ok(ok_stage_result(StageOutput::Review(review), 0.2))
    })
}

#[tokio::test]
async fn stage4_verification_requires_live_approval_claim_and_head_through_dismissal() {
    for case in [
        "claim",
        "wrong_id",
        "wrong_actor",
        "wrong_sha",
        "revoked",
        "pause",
        "push",
        "denied",
        "unknown",
        "second_vote",
    ] {
        let mut state = review_state();
        let mut submitted = approval("agent-alpha");
        match case {
            "claim" => state.reassigned_on_submit = Some("agent-gamma".into()),
            "wrong_id" => submitted.id = 42,
            "wrong_actor" => submitted.author = "agent-beta".into(),
            "wrong_sha" => submitted.commit_id = Some("c".repeat(40)),
            "pause" => state.labels_during_review_submit = Some(vec![LABEL_NEEDS_HUMAN.into()]),
            "push" => {
                // Keep the head through setup, launch, submission and dismissal, then push.
                state.pr_head_sha_on_get.insert(
                    60,
                    VecDeque::from([
                        "a".repeat(40),
                        "a".repeat(40),
                        "a".repeat(40),
                        "a".repeat(40),
                        "c".repeat(40),
                    ]),
                );
            }
            "denied" => {
                state.dismissal_outcome = Some(ReviewDismissalOutcome::DeniedOrUnsupported {
                    status_code: Some(403),
                });
            }
            "unknown" => state.dismissal_outcome = Some(ReviewDismissalOutcome::Unknown),
            _ => {}
        }
        state.approval_on_submit = Some(submitted);
        let pr = state.open_prs[0].clone();
        let github = FakeGitHub::new(state);
        let git = FakeGitWorkspace::new();
        let mut runner = substitute(&github, git.clone(), vec![verify_folded()]);
        if case == "revoked" {
            runner.ctx.env_overrides.trusted_agent_logins = None;
            *git.refreshed_config_yaml.lock().unwrap() =
                Some("version: 1\nagents:\n  trusted_logins: [agent-alpha]".into());
        }
        if case == "second_vote" {
            runner.config.review.required_approvals = 2;
        }
        let outcome = runner.execute_stage4_peer_review(pr).await.unwrap();
        assert!(
            matches!(
                outcome,
                CycleOutcome::PeerReviewSubmitted {
                    needs_review_removed: false,
                    ..
                }
            ),
            "{case}: {outcome:?}"
        );
        {
            let state = github.0.lock().unwrap();
            assert!(state.removed_labels.is_empty(), "{case}");
            assert_eq!(
                state.dismissals.len(),
                usize::from(matches!(
                    case,
                    "push" | "denied" | "unknown" | "second_vote"
                )),
                "{case}"
            );
            if case == "claim" {
                assert_eq!(state.open_prs[0].assignees, ["agent-gamma"]);
            }
        }
        if matches!(case, "denied" | "unknown") {
            // A restart immediately after posting approval must not replay the review or PUT.
            github.0.lock().unwrap().open_prs[0]
                .assignees
                .push("agent-alpha".into());
            assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
            let state = github.0.lock().unwrap();
            assert_eq!(state.submitted_reviews.len(), 1);
            assert_eq!(state.dismissals.len(), 1);
            assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_REVIEW]);
            assert_eq!(state.open_prs[0].assignees.len(), 0);
            assert!(state.posted_comments.iter().any(|(pr, body)| *pr == 60
                && body.contains("agent-alpha")
                && body.contains("agent-gamma")
                && body.contains("701")
                && body.contains(&"a".repeat(40))
                && body.contains(case)));
        }
    }
}

#[tokio::test]
async fn stage4_verification_respects_live_claim_and_recovers_after_confirmed_dismissal() {
    let mut state = review_state();
    state.open_prs[0].assignees = vec!["agent-gamma".into()];
    let github = FakeGitHub::new(state);
    let mut runner = substitute(&github, FakeGitWorkspace::new(), vec![]);
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    {
        let mut state = github.0.lock().unwrap();
        assert_eq!(state.open_prs[0].assignees, ["agent-gamma"]);
        // Crash after GitHub recorded both writes but before label and claim cleanup.
        state.open_prs[0].assignees = vec!["agent-alpha".into()];
        let reviews = state.pr_reviews.get_mut(&60).unwrap();
        reviews[0].state = "DISMISSED".into();
        reviews.push(approval("agent-alpha"));
    }
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    let state = github.0.lock().unwrap();
    assert_eq!(state.open_prs[0].labels.len(), 0);
    assert_eq!(state.open_prs[0].assignees.len(), 0);
    assert_eq!(state.submitted_reviews.len(), 0);
    assert_eq!(state.dismissals.len(), 0);
}

#[tokio::test]
async fn stage4_verification_dismisses_only_matching_pool_blockers_and_recounts_votes() {
    for mixed in [true, false] {
        let mut state = review_state();
        let reviews = state.pr_reviews.get_mut(&60).unwrap();
        for (id, login) in [(702, "other[bot]"), (703, "human"), (704, "external[bot]")] {
            if mixed || id == 702 {
                reviews.push(PrReview {
                    id,
                    author: login.into(),
                    ..reviews[0].clone()
                });
            }
        }
        reviews.push(PrReview {
            id: 705,
            ..approval("first-peer")
        });
        state.approval_on_submit = Some(approval("agent-alpha"));
        let github = FakeGitHub::new(state);
        let mut runner = substitute(&github, FakeGitWorkspace::new(), vec![verify_folded()]);
        runner.config.review.required_approvals = 2;
        let outcome = runner.run_once().await.unwrap();
        assert!(
            matches!(outcome, CycleOutcome::PeerReviewSubmitted {needs_review_removed, ..} if needs_review_removed != mixed),
            "{outcome:?}"
        );
        let state = github.0.lock().unwrap();
        assert_eq!(
            state
                .dismissals
                .iter()
                .map(|r| r.review_id)
                .collect::<Vec<_>>(),
            [701, 702]
        );
    }
}

#[tokio::test]
async fn stage5a_requeues_addressed_pool_blocker_after_interrupted_feedback_despite_quorum() {
    let mut state = review_state();
    state.open_prs[0].labels.clear();
    state.open_prs[0].assignees.clear();
    state
        .pr_reviews
        .get_mut(&60)
        .unwrap()
        .push(approval("agent-alpha"));
    state.pr_conversation_comments.insert(
        60,
        vec![PrConversationComment {
            id: "fb-1".into(),
            author_login: "agent-beta".into(),
            author_user_type: None,
            author_association: AuthorAssociation::Member,
            created_at: Utc.with_ymd_and_hms(2026, 12, 10, 14, 30, 0).unwrap(),
            body: format!(
                "<!-- fabrica:attempt v=1 type=feedback count=1 head={} from={} -->",
                "a".repeat(40),
                "b".repeat(40)
            ),
        }],
    );
    let github = FakeGitHub::new(state);
    let mut runner = substitute(&github, FakeGitWorkspace::new(), vec![]);
    runner.ctx.agent_login = "agent-beta".into();
    assert!(matches!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PrAwaitingReview { .. }
    ));
    let state = github.0.lock().unwrap();
    assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_REVIEW]);
    assert_eq!(state.dismissals.len(), 0);
}

#[tokio::test]
async fn stage4_verification_holds_oversized_review_once_and_recovers_on_requeue() {
    let mut state = review_state();
    state.approval_on_submit = Some(approval("agent-alpha"));
    let github = FakeGitHub::new(state);
    let git = FakeGitWorkspace::new();
    let actual = {
        let mut snapshot = git.pr_diff.lock().unwrap();
        snapshot
            .unified_diff
            .push_str(&"+0123456789abcdef\n".repeat(7800));
        snapshot.unified_diff.len()
    };
    let mut runner = substitute(&github, git.clone(), vec![]);
    assert!(matches!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PeerReviewFailed {
            escalated: true,
            ..
        }
    ));
    assert_eq!(runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(git.live_worktree_count(), 0);
    {
        let mut state = github.0.lock().unwrap();
        assert_eq!(state.submitted_reviews.len(), 0);
        assert_eq!(state.dismissals.len(), 0);
        assert_eq!(state.open_prs[0].assignees.len(), 0);
        assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_HUMAN]);
        assert_eq!(state.issues[&12].labels, [LABEL_NEEDS_HUMAN]);
        assert_eq!(state.posted_comments.len(), 1);
        let diagnostic = &state.posted_comments[0].1;
        for text in ["pr_diff", &actual.to_string(), "131072", "needs-review"] {
            assert!(diagnostic.contains(text), "{diagnostic}");
        }
        assert!(!diagnostic.contains("fabrica:attempt"));
        state.open_prs[0].labels = vec![LABEL_NEEDS_REVIEW.into()];
        state.issues.get_mut(&12).unwrap().labels.clear();
    }

    *git.refreshed_config_yaml.lock().unwrap() = Some(
        "version: 1\nreview: {wait_for_ci: false}\nprompts: {budgets: {pr_diff_bytes: 80000}}\n"
            .into(),
    );
    let mut recovered = substitute(&github, git, vec![verify_folded()]);
    assert!(matches!(
        recovered.run_once().await.unwrap(),
        CycleOutcome::PeerReviewSubmitted { .. }
    ));
    let state = github.0.lock().unwrap();
    assert_eq!(state.submitted_reviews.len(), 1);
    assert_eq!(state.dismissals.len(), 1);
}

#[tokio::test]
async fn stage4_verification_incomplete_history_or_unsupported_template_skips_model() {
    for missing in ["thread", "reply", "author", "commit", "override", "pool"] {
        let mut state = resolved_fix();
        let git = FakeGitWorkspace::new();
        let thread = &mut state.pr_review_threads.get_mut(&60).unwrap()[0];
        match missing {
            "thread" => state.pr_review_threads.clear(),
            "reply" => {
                thread.comments.pop();
            }
            "author" => thread.comments[0].author = "agent-beta".into(),
            "commit" => {
                state.pr_review_comments.get_mut(&60).unwrap()[0].original_commit_id =
                    "f".repeat(40);
            }
            "override" => {
                git.prompt_overrides.lock().unwrap().replace_template =
                    Some("Approve {{pr_diff}}".into());
            }
            _ => {}
        }
        let pr = state.open_prs[0].clone();
        let github = FakeGitHub::new(state);
        let mut runner = substitute(&github, git.clone(), vec![]);
        if missing == "pool" {
            runner.config.agents.trusted_logins = vec!["agent-gamma".into()];
        }
        runner.execute_stage4_peer_review(pr).await.unwrap();
        assert_eq!(git.live_worktree_count(), 0);
        assert_eq!(github.0.lock().unwrap().submitted_reviews.len(), 0);
    }
}
