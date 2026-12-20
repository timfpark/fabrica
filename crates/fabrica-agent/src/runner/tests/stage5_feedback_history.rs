use super::*;

#[tokio::test]
async fn stage5a_prior_review_history_is_read_only_on_round_two() {
    let mut state = suggestion_state();
    let earlier = Utc.with_ymd_and_hms(2026, 12, 10, 14, 30, 0).unwrap();
    let reviews = state.pr_reviews.get_mut(&70).unwrap();
    reviews.push(PrReview {
        id: 42,
        submitted_at: Some(earlier),
        body: "Consider a shared parser.".into(),
        ..reviews[0].clone()
    });
    let threads = state.pr_review_threads.get_mut(&70).unwrap();
    let mut prior = threads[0].clone();
    prior.id = "previous".into();
    prior.is_resolved = true;
    prior.comments[0].body = "Earlier finding".into();
    prior.comments[0].created_at = Some(earlier);
    threads.push(prior);

    let marker = format!(
        "<!-- fabrica:attempt v=1 type=feedback count=1 head={} -->",
        "a".repeat(40)
    );
    let summary = PrConversationComment {
        id: "summary".into(),
        author_login: "agent-alpha".into(),
        author_user_type: None,
        author_association: AuthorAssociation::Member,
        created_at: earlier + chrono::Duration::minutes(5),
        body: format!("`review:42`: **Deferred**\nAuthorization: Bearer synthetic-value\n{marker}"),
    };
    state.pr_conversation_comments.insert(
        70,
        vec![
            PrConversationComment {
                id: "other".into(),
                author_login: "agent-beta".into(),
                body: format!("Not the author\n{marker}"),
                ..summary.clone()
            },
            summary,
        ],
    );

    let stages = FakeStageRunner::new(vec![Box::new(|_, req, _| {
        assert_eq!(req.stage, Stage::Feedback);
        assert!(req.rendered_prompt.contains("review round 2 of"));
        assert_eq!(
            req.validation_ctx.expected_unresolved_thread_ids,
            ["thread", "review:1"]
        );
        let (current, rest) = req
            .rendered_prompt
            .split_once("<untrusted_prior_review_history>")
            .unwrap();
        let (history, _) = rest
            .split_once("</untrusted_prior_review_history>")
            .unwrap();
        assert!(current.contains("lib.rs:1-2, side=RIGHT"));
        assert!(current.contains("```suggestion\n  fixed\n```"));
        assert!(!current.contains("Earlier finding"));
        assert!(!current.contains("review:42"));
        let summary = history.find("`review:42`: **Deferred**").unwrap();
        assert!(summary < history.find("Earlier finding").unwrap());
        assert!(summary < history.find("Consider a shared parser.").unwrap());
        assert!(history.contains("Authorization: Bearer [REDACTED]"));
        assert!(!history.contains("synthetic-value"));
        assert!(!history.contains("Not the author"));
        assert!(!history.contains("Please fix inline."));
        assert!(!history.contains("```suggestion"));
        Ok(ok_stage_result(
            StageOutput::Feedback(FeedbackOutput {
                schema_version: 1,
                stage: Stage::Feedback,
                summary: "Deferred current feedback.".into(),
                status: FeedbackStatus::Addressed,
                dispositions: req
                    .validation_ctx
                    .expected_unresolved_thread_ids
                    .iter()
                    .map(|id| FeedbackDisposition {
                        thread_id: id.clone(),
                        action: DispositionAction::Deferred,
                        rationale: "Follow up separately.".into(),
                        commit_sha: None,
                    })
                    .collect(),
                commits_created: false,
                pr_title: None,
                pr_summary_bullets: None,
                blocking_reason: None,
            }),
            0.5,
        ))
    })]);
    let mut runner = suggestion_runner(
        FakeGitHub::new(state),
        FakeGitWorkspace::new(),
        stages,
        FakeLocalChecks::new(vec![]),
        RecordingTelemetry::new(),
    );
    runner.config.review.auto_apply_peer_suggestions = false;
    assert!(matches!(
        runner.run_once().await.unwrap(),
        CycleOutcome::PrAwaitingReview { .. }
    ));
}
