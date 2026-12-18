use super::*;

pub(super) fn only_escalation(telemetry: &RecordingTelemetry) -> LogRecord {
    let mut events = telemetry
        .events()
        .into_iter()
        .filter(|e| e.event == events::ESCALATION_TRIGGERED);
    let event = events.next().unwrap();
    assert!(events.next().is_none());
    let metrics = telemetry.metrics.lock().unwrap();
    let mut counters = metrics.iter().filter(|m| m.name == METRIC_ESCALATION_COUNT);
    let counter = counters.next().unwrap();
    assert_eq!(counter.ts, event.ts);
    assert!((counter.value - 1.0).abs() < f64::EPSILON);
    assert_eq!(counter.labels.len(), 4);
    assert!(counters.next().is_none());
    event
}

pub(super) fn assert_merge_escalation(
    state: &FakeGitHubState,
    telemetry: &RecordingTelemetry,
    issue: u64,
    pr: u64,
    reason: &str,
) -> LogRecord {
    let event = only_escalation(telemetry);
    assert_eq!(event.stage, Some(fabrica_core::stage::StageId::merge()));
    assert_eq!(event.issue_number, Some(issue));
    assert_eq!(event.pr_number, Some(pr));
    assert_eq!(event.fields["reason_code"], reason);
    for target in [pr, issue] {
        assert!(state.posted_comments.iter().any(|(number, body)| {
            *number == target
                && body.contains("- **Stage:** `merge`")
                && body.contains(&format!("- **Reason:** `{reason}`"))
        }));
    }
    event
}

#[tokio::test]
async fn dual_post_prefers_pr_diagnostic_and_tolerates_missing_comment_ids() {
    for (missing, expected) in [
        (vec![], Some(("pr", 61, 1001))),
        (vec![61], Some(("issue", 12, 1002))),
        (vec![12, 61], None),
    ] {
        let pr = make_pr(
            61,
            12,
            "agent-alpha",
            &"4".repeat(40),
            &[LABEL_NEEDS_REVIEW],
            &[],
        );
        let github = FakeGitHub::new(FakeGitHubState {
            issues: HashMap::from([(12, base_issue(12, &["agent-alpha"], &[]))]),
            open_prs: vec![pr.clone()],
            human_owner: Some("owner".into()),
            missing_comment_ids: missing.into_iter().collect(),
            ..Default::default()
        });
        let telemetry = RecordingTelemetry::new();
        let runner = make_runner(
            FabricaConfig::default(),
            github.clone(),
            FakeBacklog::new(BacklogScanSnapshot::default(), vec![]),
            FakeGitWorkspace::new(),
            FakeStageRunner::new(vec![]),
            FakeLocalChecks::new(vec![]),
            FakeRuntime::new(),
            telemetry.clone(),
        );
        runner
            .ports
            .redactor
            .write()
            .unwrap()
            .register_str("synthetic-private-value");
        runner
            .escalate_pr_to_human(
                12,
                &pr,
                Stage::Feedback,
                "blocked",
                "diagnostic detail: synthetic-private-value",
                &IssueCreditBudget::new(None, 0.0),
            )
            .await
            .unwrap();
        for number in [61, 12] {
            github
                .comment_issue(&runner.ctx.repo, number, "later reply")
                .await
                .unwrap();
        }
        let state = github.0.lock().unwrap();
        assert_eq!(state.posted_comments.len(), 4);
        assert_eq!(state.pr_conversation_calls, 0);
        assert_eq!(state.issue_comment_calls, 0);
        assert_eq!(state.issues[&12].assignees, ["owner"]);
        assert_eq!(state.issues[&12].labels, [LABEL_NEEDS_HUMAN]);
        assert_eq!(state.open_prs[0].labels, [LABEL_NEEDS_HUMAN]);
        for (number, body) in &state.posted_comments[..2] {
            assert!(body.contains("diagnostic detail: [REDACTED]"));
            assert_eq!(
                state.pr_conversation_comments[number].last().unwrap().body,
                "later reply"
            );
        }
        let event = only_escalation(&telemetry);
        assert_eq!(event.repo, runner.ctx.repo);
        assert_eq!(event.agent, runner.ctx.agent_login);
        assert_eq!(event.stage, Some(Stage::Feedback.into()));
        assert_eq!(event.issue_number, Some(12));
        assert_eq!(event.pr_number, Some(61));
        assert_eq!(
            event.issue_trace_id,
            Some(compute_issue_trace_id(&event.repo, 12))
        );
        assert_eq!(event.fields["reason_code"], "blocked");
        assert_eq!(event.fields["label"], LABEL_NEEDS_HUMAN);
        assert_eq!(event.fields["assigned_to"], "owner");
        assert_eq!(
            event.fields.get("diagnostic_comment").cloned(),
            expected.map(|(kind, number, id)| json!({
                "target_kind": kind, "target_number": number, "comment_id": id
            }))
        );
        assert!(!event.fields.contains_key("checks"));
        let encoded = serde_json::to_string(&event).unwrap();
        assert!(!encoded.contains("synthetic-private-value"));
        assert!(!encoded.contains("diagnostic detail"));
        assert_eq!(serde_json::from_str::<LogRecord>(&encoded).unwrap(), event);
    }
}
