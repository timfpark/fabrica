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

fn substitute(
    github: &Arc<FakeGitHub>,
    git: Arc<FakeGitWorkspace>,
    stages: Vec<StageCallback>,
) -> IssueAgentRunner {
    let mut config = FabricaConfig::default();
    config.review.wait_for_ci = false;
    config.agents.trusted_logins = vec!["agent-alpha".into(), "agent-gamma".into()];
    make_runner(
        config,
        github.clone(),
        FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
        git,
        FakeStageRunner::new(stages),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::new(),
        RecordingTelemetry::new(),
    )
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
    for change in ["none", "head", "review", "reply"] {
        let state = resolved_fix();
        let pr = state.open_prs[0].clone();
        let github = FakeGitHub::new(state);
        let live = github.clone();
        let git = FakeGitWorkspace::new();
        *git.pr_diff.lock().unwrap() = PrDiffSnapshot {
            unified_diff: "diff --git a/agent_adapter.rs b/agent_adapter.rs\n--- a/agent_adapter.rs\n+++ b/agent_adapter.rs\n@@ -870 +870 @@\n-parse_backlog_document(body)?;\n+let Ok(doc) = parse_backlog_document(body) else { return Ok(Vec::new()); };\n".into(),
            diff_stat: String::new(), changed_files: vec!["agent_adapter.rs".into()],
        };
        let runner = substitute(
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
        let outcome = runner.execute_stage4_peer_review(pr).await.unwrap();
        let state = github.0.lock().unwrap();
        if change == "none" {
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
