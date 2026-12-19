use super::*;
use crate::ingestion::TelemetryIngestionService;
use crate::test_support::{InMemoryTelemetryStore, dt};
use fabrica_core::config::LogLevel;
use fabrica_core::telemetry::{CorrelationContext, compute_issue_trace_id};
use fabrica_core::telemetry_api::IngestEventsRequest;
use serde_json::{Map, json};

fn make_record(
    event_id: &str,
    event: &str,
    repo: &str,
    agent: &str,
    stage: Option<Stage>,
    issue_number: Option<u64>,
    pr_number: Option<u64>,
    ts: DateTime<Utc>,
    fields: Map<String, Value>,
) -> LogRecord {
    let issue_trace_id = issue_number.map(|n| compute_issue_trace_id(repo, n));
    let corr = CorrelationContext {
        agent: agent.to_string(),
        repo: repo.to_string(),
        run_id: format!("run-{event_id}"),
        stage: stage.map(StageId::from),
        issue_number,
        issue_trace_id,
        pr_number,
        ..Default::default()
    };
    let mut rec = LogRecord::new(LogLevel::Info, event, &corr, ts, fields);
    rec.event_id = event_id.to_string();
    rec
}

fn copilot_completed(
    event_id: &str,
    repo: &str,
    agent: &str,
    stage: Stage,
    issue_number: u64,
    pr_number: Option<u64>,
    model: &str,
    ts: DateTime<Utc>,
) -> LogRecord {
    let mut fields = Map::new();
    fields.insert("model".to_string(), json!(model));
    fields.insert("duration_ms".to_string(), json!(12_000));
    make_record(
        event_id,
        events::COPILOT_COMPLETED,
        repo,
        agent,
        Some(stage),
        Some(issue_number),
        pr_number,
        ts,
        fields,
    )
}

fn pr_opened(
    event_id: &str,
    repo: &str,
    agent: &str,
    issue_number: u64,
    pr_number: u64,
    ts: DateTime<Utc>,
) -> LogRecord {
    make_record(
        event_id,
        events::PR_OPENED,
        repo,
        agent,
        Some(Stage::Implementation),
        Some(issue_number),
        Some(pr_number),
        ts,
        Map::new(),
    )
}

fn pr_review_claim(
    event_id: &str,
    repo: &str,
    reviewer: &str,
    issue_number: u64,
    pr_number: u64,
    queue_wait_ms: u64,
    ts: DateTime<Utc>,
) -> LogRecord {
    let mut fields = Map::new();
    fields.insert("target_type".to_string(), json!("pr"));
    fields.insert("target_number".to_string(), json!(pr_number));
    fields.insert("queue_wait_ms".to_string(), json!(queue_wait_ms));
    make_record(
        event_id,
        events::WORK_CLAIMED,
        repo,
        reviewer,
        Some(Stage::Review),
        Some(issue_number),
        Some(pr_number),
        ts,
        fields,
    )
}

fn review_submitted(
    event_id: &str,
    repo: &str,
    reviewer: &str,
    issue_number: u64,
    pr_number: u64,
    verdict: &str,
    blocking: u64,
    non_blocking: u64,
    model: &str,
    ts: DateTime<Utc>,
) -> LogRecord {
    let mut fields = Map::new();
    fields.insert(event_fields::VERDICT.to_string(), json!(verdict));
    fields.insert("blocking_count".to_string(), json!(blocking));
    fields.insert("non_blocking_count".to_string(), json!(non_blocking));
    fields.insert("model".to_string(), json!(model));
    make_record(
        event_id,
        events::REVIEW_SUBMITTED,
        repo,
        reviewer,
        Some(Stage::Review),
        Some(issue_number),
        Some(pr_number),
        ts,
        fields,
    )
}

fn feedback_completed(
    event_id: &str,
    repo: &str,
    author: &str,
    issue_number: u64,
    pr_number: u64,
    implemented: u64,
    declined: u64,
    deferred: u64,
    ts: DateTime<Utc>,
) -> LogRecord {
    let mut fields = Map::new();
    fields.insert("implemented_count".to_string(), json!(implemented));
    fields.insert("declined_count".to_string(), json!(declined));
    fields.insert("deferred_count".to_string(), json!(deferred));
    make_record(
        event_id,
        events::FEEDBACK_COMPLETED,
        repo,
        author,
        Some(Stage::Feedback),
        Some(issue_number),
        Some(pr_number),
        ts,
        fields,
    )
}

#[test]
fn tier1_reclaim_does_not_supply_or_supersede_review_wait_samples() {
    let start = dt("2026-12-11T10:00:00Z");
    for tier in [None, Some(2), Some(1)] {
        let mut first = pr_review_claim("first", "octo/demo", "peer", 1, 2, 30_000, start);
        if let Some(tier) = tier {
            first.fields.insert("tier".into(), json!(tier));
        }
        let mut resume = pr_review_claim(
            "resume",
            "octo/demo",
            "peer",
            1,
            2,
            5_000,
            start + chrono::Duration::minutes(1),
        );
        resume.fields.insert("tier".into(), json!(1));
        let review = review_submitted(
            "review",
            "octo/demo",
            "peer",
            1,
            2,
            "approve",
            0,
            0,
            "model",
            start + chrono::Duration::minutes(2),
        );
        let mut records = [
            StoredTelemetryEvent {
                seq: 1,
                record: first,
            },
            StoredTelemetryEvent {
                seq: 2,
                record: resume,
            },
            StoredTelemetryEvent {
                seq: 3,
                record: review,
            },
        ];
        let result = compute_reviews_effectiveness(&records, None, None, None);
        for event in &mut records[..2] {
            if event.record.fields.get("tier") == Some(&json!(1)) {
                event.record.fields.remove("queue_wait_ms");
            }
        }
        assert_eq!(
            result,
            compute_reviews_effectiveness(&records, None, None, None)
        );
        assert_eq!(
            result.groups[0].review_queue_wait_ms.mean_ms,
            (tier != Some(1)).then_some(30_000.0)
        );
    }
}

#[tokio::test]
async fn pre_window_review_consumes_its_claim_before_waits_are_reported() {
    let repo = "octo/demo";
    let at = |minute| dt("2026-12-11T10:00:00Z") + chrono::Duration::minutes(minute);
    for (reclaim, direct_wait) in [(false, None), (true, None), (true, Some(7_000))] {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(store.clone());
        let service = ReviewEffectivenessService::new(store);
        let mut events = vec![
            pr_opened("open", repo, "author", 1, 2, at(0)),
            pr_review_claim("claim", repo, "peer", 1, 2, 30_000, at(1)),
            review_submitted(
                "first",
                repo,
                "peer",
                1,
                2,
                "request_changes",
                1,
                0,
                "model",
                at(2),
            ),
            feedback_completed("feedback", repo, "author", 1, 2, 1, 0, 0, at(3)),
        ];
        if reclaim {
            let mut resume = pr_review_claim("resume", repo, "peer", 1, 2, 5_000, at(4));
            resume.fields.insert("tier".into(), json!(1));
            events.push(resume);
        }
        let mut second = review_submitted(
            "second",
            repo,
            "peer",
            1,
            2,
            "approve",
            0,
            0,
            "model",
            at(5),
        );
        if let Some(wait) = direct_wait {
            second
                .fields
                .insert("review_queue_wait_ms".into(), json!(wait));
        }
        events.push(second);
        ingestion
            .ingest_events(IngestEventsRequest { events })
            .await
            .unwrap();

        for agent in ["author", "peer"] {
            let result = service
                .get_reviews_effectiveness(&TimeRangeQuery {
                    agent: Some(agent.into()),
                    from: Some(at(3)),
                    ..Default::default()
                })
                .await
                .unwrap();
            let group = &result.groups[0];
            assert_eq!(group.review_count, 1);
            assert_eq!(group.fixed_count, 0);
            assert!(group.first_pass_approval_rate.abs() < 1e-9);
            assert_eq!(
                group.review_queue_wait_ms.mean_ms,
                direct_wait.map(f64::from)
            );
            assert_eq!(
                group.review_queue_wait_ms.count,
                u64::from(direct_wait.is_some())
            );
        }
    }
}

#[test]
fn superseded_claim_cannot_supply_a_later_review_round() {
    let repo = "octo/demo";
    let at = |minute| dt("2026-12-11T10:00:00Z") + chrono::Duration::minutes(minute);
    let claim = |id, wait, minute| {
        let mut record = pr_review_claim(id, repo, "peer", 1, 2, wait, at(minute));
        record.fields.insert("tier".into(), json!(2));
        record
    };
    let events = [
        claim("aborted", 30_000, 0),
        claim("retry", 12_000, 1),
        review_submitted(
            "first",
            repo,
            "peer",
            1,
            2,
            "request_changes",
            1,
            0,
            "model",
            at(2),
        ),
        review_submitted(
            "second",
            repo,
            "peer",
            1,
            2,
            "approve",
            0,
            0,
            "model",
            at(3),
        ),
    ];
    let mut records: Vec<_> = (1..)
        .zip(events)
        .map(|(seq, record)| StoredTelemetryEvent { seq, record })
        .collect();
    let first = compute_reviews_effectiveness(&records, None, None, Some(at(2)));
    assert_eq!(first.groups[0].review_queue_wait_ms.mean_ms, Some(12_000.0));

    let second = compute_reviews_effectiveness(&records, None, Some(at(3)), None);
    assert_eq!(second.groups[0].review_queue_wait_ms.count, 0);
    records[3]
        .record
        .fields
        .insert("review_queue_wait_ms".into(), json!(7_000));
    let direct = compute_reviews_effectiveness(&records, None, Some(at(3)), None);
    assert_eq!(direct.groups[0].review_queue_wait_ms.mean_ms, Some(7_000.0));
}

#[test]
fn equal_time_claim_matches_only_the_next_same_work_and_reviewer_by_sequence() {
    let ts = dt("2026-12-11T10:00:00Z");
    let repo = "octo/demo";
    let review = |id, repo, agent, pr, model| {
        review_submitted(id, repo, agent, 1, pr, "approve", 0, 0, model, ts)
    };
    let mut claim = pr_review_claim("claim", repo, "peer", 1, 2, 12_000, ts);
    claim.fields.insert("tier".into(), json!(2));
    let events = [
        review("before", repo, "peer", 2, "other"),
        claim,
        review("agent", repo, "another", 2, "other"),
        review("repo", "octo/other", "peer", 2, "other"),
        review("pr", repo, "peer", 3, "other"),
        review("next", repo, "peer", 2, "matched"),
        review("after", repo, "peer", 2, "other"),
    ];
    let mut records: Vec<_> = (1..)
        .zip(events)
        .map(|(seq, record)| StoredTelemetryEvent { seq, record })
        .collect();
    records.reverse();
    let result = compute_reviews_effectiveness(&records, None, Some(ts), Some(ts));
    assert_eq!(result.groups.len(), 2);
    assert_eq!(result.groups[0].reviewer_model, "matched");
    assert_eq!(
        result.groups[0].review_queue_wait_ms.mean_ms,
        Some(12_000.0)
    );
    assert_eq!(result.groups[1].review_queue_wait_ms.count, 0);
}

#[tokio::test]
async fn aggregates_effectiveness_by_model_pair_across_repos_and_agents() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let ingestion = TelemetryIngestionService::new(store.clone());
    let service = ReviewEffectivenessService::new(store);

    // Issue 10 / PR 100 in octo/alpha: authored by alejandro (claude-sonnet-4),
    // reviewed by beatriz (gpt-5-codex): 1st round request_changes -> feedback -> 2nd round approve.
    // Issue 11 / PR 101 in octo/alpha: authored by alejandro (claude-sonnet-4),
    // reviewed by beatriz (gpt-5-codex): first-pass approve.
    // Issue 20 / PR 200 in octo/beta: authored by carlos (gemini-2.5-pro),
    // reviewed by alejandro (claude-opus-4): first-pass approve.
    let mut issue_claim_fields = Map::new();
    issue_claim_fields.insert("target_type".to_string(), json!("issue"));
    issue_claim_fields.insert("queue_wait_ms".to_string(), json!(999_999));

    let events = vec![
        // Non-PR issue claim should NOT pollute review_queue_wait_ms
        make_record(
            "claim-issue-10",
            events::WORK_CLAIMED,
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            Some(Stage::Implementation),
            Some(10),
            None,
            dt("2026-12-11T09:50:00Z"),
            issue_claim_fields,
        ),
        // PR 100 implementation (before PR opened, so pr_number = None)
        copilot_completed(
            "impl-10",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            Stage::Implementation,
            10,
            None,
            "claude-sonnet-4",
            dt("2026-12-11T09:55:00Z"),
        ),
        pr_opened(
            "pr-100",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            10,
            100,
            dt("2026-12-11T10:00:00Z"),
        ),
        pr_review_claim(
            "rclaim-100-1",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            10,
            100,
            15_000,
            dt("2026-12-11T10:05:00Z"),
        ),
        review_submitted(
            "rev-100-1",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            10,
            100,
            "request_changes",
            2,
            1,
            "gpt-5-codex",
            dt("2026-12-11T10:10:00Z"),
        ),
        feedback_completed(
            "fb-100-1",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            10,
            100,
            2,
            1,
            0,
            dt("2026-12-11T10:20:00Z"),
        ),
        pr_review_claim(
            "rclaim-100-2",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            10,
            100,
            5_000,
            dt("2026-12-11T10:25:00Z"),
        ),
        review_submitted(
            "rev-100-2",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            10,
            100,
            "approve",
            0,
            1,
            "gpt-5-codex",
            dt("2026-12-11T10:30:00Z"),
        ),
        // PR 101 first-pass approval
        copilot_completed(
            "impl-11",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            Stage::Implementation,
            11,
            None,
            "claude-sonnet-4",
            dt("2026-12-11T10:35:00Z"),
        ),
        pr_opened(
            "pr-101",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            11,
            101,
            dt("2026-12-11T10:40:00Z"),
        ),
        pr_review_claim(
            "rclaim-101-1",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            11,
            101,
            25_000,
            dt("2026-12-11T10:45:00Z"),
        ),
        review_submitted(
            "rev-101-1",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            11,
            101,
            "approve",
            0,
            2,
            "gpt-5-codex",
            dt("2026-12-11T10:50:00Z"),
        ),
        // PR 200 in octo/beta with a different model pair
        copilot_completed(
            "impl-20",
            "octo/beta",
            "octo-agent-carlos[bot]",
            Stage::Implementation,
            20,
            None,
            "gemini-2.5-pro",
            dt("2026-12-11T11:00:00Z"),
        ),
        pr_opened(
            "pr-200",
            "octo/beta",
            "octo-agent-carlos[bot]",
            20,
            200,
            dt("2026-12-11T11:05:00Z"),
        ),
        pr_review_claim(
            "rclaim-200-1",
            "octo/beta",
            "octo-agent-alejandro[bot]",
            20,
            200,
            10_000,
            dt("2026-12-11T11:10:00Z"),
        ),
        review_submitted(
            "rev-200-1",
            "octo/beta",
            "octo-agent-alejandro[bot]",
            20,
            200,
            "approve",
            0,
            0,
            "claude-opus-4",
            dt("2026-12-11T11:15:00Z"),
        ),
    ];

    ingestion
        .ingest_events(IngestEventsRequest { events })
        .await
        .unwrap();

    // All-repo aggregation returns both model-pair groups sorted deterministically.
    let all_repos = service
        .get_reviews_effectiveness(&TimeRangeQuery::default())
        .await
        .unwrap();
    assert_eq!(all_repos.groups.len(), 2);

    let g0 = &all_repos.groups[0];
    assert_eq!(g0.author_model, "claude-sonnet-4");
    assert_eq!(g0.reviewer_model, "gpt-5-codex");
    assert_eq!(g0.review_count, 3);
    assert_eq!(g0.blocking_findings, 2);
    assert_eq!(g0.non_blocking_findings, 4);
    assert_eq!(g0.fixed_count, 2);
    assert_eq!(g0.disputed_count, 1);
    assert_eq!(g0.deferred_count, 0);
    assert!((g0.first_pass_approval_rate - 0.5).abs() < 1e-9);
    assert!((g0.mean_rework_rounds - 0.5).abs() < 1e-9);
    assert_eq!(g0.review_queue_wait_ms.count, 3);
    assert_eq!(g0.review_queue_wait_ms.mean_ms, Some(15_000.0));
    assert_eq!(g0.review_queue_wait_ms.p50_ms, Some(15_000.0));
    assert_eq!(g0.review_queue_wait_ms.p90_ms, Some(25_000.0));

    let g1 = &all_repos.groups[1];
    assert_eq!(g1.author_model, "gemini-2.5-pro");
    assert_eq!(g1.reviewer_model, "claude-opus-4");
    assert_eq!(g1.review_count, 1);
    assert!((g1.first_pass_approval_rate - 1.0).abs() < 1e-9);
    assert!((g1.mean_rework_rounds - 0.0).abs() < 1e-9);
    assert_eq!(g1.review_queue_wait_ms.count, 1);
    assert_eq!(g1.review_queue_wait_ms.p50_ms, Some(10_000.0));

    // Single-repo slice
    let beta_only = service
        .get_reviews_effectiveness(&TimeRangeQuery {
            repo: Some("octo/beta".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(beta_only.groups.len(), 1);
    assert_eq!(beta_only.groups[0].author_model, "gemini-2.5-pro");

    // Per-agent slice: beatriz only reviewed octo/alpha PRs
    let beatriz_slice = service
        .get_reviews_effectiveness(&TimeRangeQuery {
            agent: Some("octo-agent-beatriz[bot]".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(beatriz_slice.groups.len(), 1);
    assert_eq!(beatriz_slice.groups[0].reviewer_model, "gpt-5-codex");

    // Per-agent slice: carlos authored PR 200 in octo/beta
    let carlos_slice = service
        .get_reviews_effectiveness(&TimeRangeQuery {
            agent: Some("octo-agent-carlos[bot]".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(carlos_slice.groups.len(), 1);
    assert_eq!(carlos_slice.groups[0].author_model, "gemini-2.5-pro");

    // Empty time window returns empty groups cleanly
    let empty = service
        .get_reviews_effectiveness(&TimeRangeQuery {
            from: Some(dt("2027-01-01T00:00:00Z")),
            to: Some(dt("2027-01-02T00:00:00Z")),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(empty.groups.len(), 0);

    // Invalid time window (`from > to`) returns Validation error
    let err = service
        .get_reviews_effectiveness(&TimeRangeQuery {
            from: Some(dt("2026-12-12T00:00:00Z")),
            to: Some(dt("2026-12-11T00:00:00Z")),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(matches!(err, TelemetryStoreError::Validation(_)));
}

#[tokio::test]
async fn window_from_between_rounds_excludes_prior_feedback_and_preserves_first_pass_status() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let ingestion = TelemetryIngestionService::new(store.clone());
    let service = ReviewEffectivenessService::new(store);

    let events = vec![
        copilot_completed(
            "impl-10",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            Stage::Implementation,
            10,
            None,
            "claude-sonnet-4",
            dt("2026-12-11T09:55:00Z"),
        ),
        pr_opened(
            "pr-100",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            10,
            100,
            dt("2026-12-11T10:00:00Z"),
        ),
        review_submitted(
            "rev-100-1",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            10,
            100,
            "request_changes",
            2,
            1,
            "gpt-5-codex",
            dt("2026-12-11T10:10:00Z"),
        ),
        feedback_completed(
            "fb-100-1",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            10,
            100,
            2,
            1,
            0,
            dt("2026-12-11T10:20:00Z"),
        ),
        review_submitted(
            "rev-100-2",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            10,
            100,
            "approve",
            0,
            1,
            "gpt-5-codex",
            dt("2026-12-11T10:30:00Z"),
        ),
    ];

    ingestion
        .ingest_events(IngestEventsRequest { events })
        .await
        .unwrap();

    // Window starts after fb-100-1 and before rev-100-2: neither pre-window feedback nor
    // false first-pass approval should be attributed to rev-100-2.
    let after_feedback = service
        .get_reviews_effectiveness(&TimeRangeQuery {
            from: Some(dt("2026-12-11T10:25:00Z")),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(after_feedback.groups.len(), 1);
    let g = &after_feedback.groups[0];
    assert_eq!(g.review_count, 1);
    assert_eq!(g.blocking_findings, 0);
    assert_eq!(g.non_blocking_findings, 1);
    assert_eq!(g.fixed_count, 0);
    assert_eq!(g.disputed_count, 0);
    assert_eq!(g.deferred_count, 0);
    assert!((g.first_pass_approval_rate - 0.0).abs() < 1e-9);
    assert!((g.mean_rework_rounds - 0.0).abs() < 1e-9);

    // Window starts between rev-100-1 and fb-100-1: fb-100-1 replied to pre-window rev-100-1
    // and must not be credited to the later rev-100-2.
    let before_feedback = service
        .get_reviews_effectiveness(&TimeRangeQuery {
            from: Some(dt("2026-12-11T10:15:00Z")),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(before_feedback.groups.len(), 1);
    let g = &before_feedback.groups[0];
    assert_eq!(g.review_count, 1);
    assert_eq!(g.fixed_count, 0);
    assert_eq!(g.disputed_count, 0);
    assert_eq!(g.deferred_count, 0);
    assert!((g.first_pass_approval_rate - 0.0).abs() < 1e-9);
}

#[tokio::test]
async fn agent_filter_attributes_feedback_only_to_immediately_preceding_matched_review() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let ingestion = TelemetryIngestionService::new(store.clone());
    let service = ReviewEffectivenessService::new(store);

    let events = vec![
        copilot_completed(
            "impl-30",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            Stage::Implementation,
            30,
            None,
            "claude-sonnet-4",
            dt("2026-12-11T09:55:00Z"),
        ),
        pr_opened(
            "pr-300",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            30,
            300,
            dt("2026-12-11T10:00:00Z"),
        ),
        // Round 1: carlos requests changes -> fb-300-1 replies to carlos (not beatriz)
        review_submitted(
            "rev-300-1",
            "octo/alpha",
            "octo-agent-carlos[bot]",
            30,
            300,
            "request_changes",
            2,
            0,
            "gemini-2.5-pro",
            dt("2026-12-11T10:10:00Z"),
        ),
        feedback_completed(
            "fb-300-1",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            30,
            300,
            2,
            1,
            0,
            dt("2026-12-11T10:15:00Z"),
        ),
        // Round 2: beatriz requests changes -> fb-300-2 replies to beatriz
        review_submitted(
            "rev-300-2",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            30,
            300,
            "request_changes",
            1,
            0,
            "gpt-5-codex",
            dt("2026-12-11T10:20:00Z"),
        ),
        feedback_completed(
            "fb-300-2",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            30,
            300,
            1,
            0,
            1,
            dt("2026-12-11T10:25:00Z"),
        ),
        // Round 3: carlos requests changes -> fb-300-3 replies to carlos (intervening unmatched review)
        review_submitted(
            "rev-300-3",
            "octo/alpha",
            "octo-agent-carlos[bot]",
            30,
            300,
            "request_changes",
            3,
            0,
            "gemini-2.5-pro",
            dt("2026-12-11T10:30:00Z"),
        ),
        feedback_completed(
            "fb-300-3",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            30,
            300,
            3,
            2,
            0,
            dt("2026-12-11T10:35:00Z"),
        ),
        // Round 4: beatriz approves
        review_submitted(
            "rev-300-4",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            30,
            300,
            "approve",
            0,
            0,
            "gpt-5-codex",
            dt("2026-12-11T10:40:00Z"),
        ),
    ];

    ingestion
        .ingest_events(IngestEventsRequest { events })
        .await
        .unwrap();

    let beatriz_slice = service
        .get_reviews_effectiveness(&TimeRangeQuery {
            agent: Some("octo-agent-beatriz[bot]".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(beatriz_slice.groups.len(), 1);
    let g = &beatriz_slice.groups[0];
    assert_eq!(g.author_model, "claude-sonnet-4");
    assert_eq!(g.reviewer_model, "gpt-5-codex");
    assert_eq!(g.review_count, 2);
    assert_eq!(g.blocking_findings, 1);
    assert_eq!(g.fixed_count, 1);
    assert_eq!(g.disputed_count, 0);
    assert_eq!(g.deferred_count, 1);
    assert!((g.first_pass_approval_rate - 0.0).abs() < 1e-9);
}

#[derive(Debug, Clone)]
struct RecordedNameQuery {
    event_names: Vec<String>,
    query: TimeRangeQuery,
}

#[derive(Debug, Clone)]
struct RecordedWorkItemQuery {
    event_names: Vec<String>,
    work_items: Vec<EventWorkItemFilter>,
    to: Option<DateTime<Utc>>,
}

struct SpyTelemetryStore {
    inner: Arc<InMemoryTelemetryStore>,
    name_queries: std::sync::Mutex<Vec<RecordedNameQuery>>,
    work_item_queries: std::sync::Mutex<Vec<RecordedWorkItemQuery>>,
}

impl SpyTelemetryStore {
    fn new(inner: Arc<InMemoryTelemetryStore>) -> Self {
        Self {
            inner,
            name_queries: std::sync::Mutex::new(Vec::new()),
            work_item_queries: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn name_queries(&self) -> Vec<RecordedNameQuery> {
        self.name_queries.lock().unwrap().clone()
    }

    fn work_item_queries(&self) -> Vec<RecordedWorkItemQuery> {
        self.work_item_queries.lock().unwrap().clone()
    }
}

impl TelemetryStore for SpyTelemetryStore {
    fabrica_core::delegate_telemetry_store!(
        self => self.inner,
        except: [list_events_by_names, list_events_for_work_items]
    );

    fn list_events_by_names<'a>(
        &'a self,
        event_names: &'a [&'a str],
        query: &'a TimeRangeQuery,
    ) -> fabrica_core::telemetry_api::BoxFuture<
        'a,
        Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>,
    > {
        self.name_queries.lock().unwrap().push(RecordedNameQuery {
            event_names: event_names.iter().map(|s| (*s).to_string()).collect(),
            query: query.clone(),
        });
        self.inner.list_events_by_names(event_names, query)
    }

    fn list_events_for_work_items<'a>(
        &'a self,
        event_names: &'a [&'a str],
        work_items: &'a [EventWorkItemFilter],
        to: Option<DateTime<Utc>>,
    ) -> fabrica_core::telemetry_api::BoxFuture<
        'a,
        Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>,
    > {
        self.work_item_queries
            .lock()
            .unwrap()
            .push(RecordedWorkItemQuery {
                event_names: event_names.iter().map(|s| (*s).to_string()).collect(),
                work_items: work_items.to_vec(),
                to,
            });
        self.inner
            .list_events_for_work_items(event_names, work_items, to)
    }
}

#[tokio::test]
async fn windowed_query_bounds_review_scan_and_scopes_context_to_reviewed_work_items() {
    let backing = Arc::new(InMemoryTelemetryStore::new());
    let ingestion = TelemetryIngestionService::new(backing.clone());

    // Unrelated historical work item (issue 1 / PR 10) completed long before the window.
    // Active work item (issue 2 / PR 20) was authored and claimed before `from`, then
    // reviewed inside `[from, to]`.
    let events = vec![
        copilot_completed(
            "old-impl-1",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            Stage::Implementation,
            1,
            None,
            "claude-sonnet-4",
            dt("2026-11-01T09:00:00Z"),
        ),
        pr_opened(
            "old-pr-10",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            1,
            10,
            dt("2026-11-01T09:05:00Z"),
        ),
        pr_review_claim(
            "old-rclaim-10",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            1,
            10,
            99_000,
            dt("2026-11-01T09:10:00Z"),
        ),
        review_submitted(
            "old-rev-10",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            1,
            10,
            "approve",
            0,
            0,
            "gpt-5-codex",
            dt("2026-11-01T09:15:00Z"),
        ),
        // PR 20 authored & claimed just before `from`, reviewed inside `[from, to]`
        copilot_completed(
            "cur-impl-2",
            "octo/alpha",
            "octo-agent-carlos[bot]",
            Stage::Implementation,
            2,
            None,
            "gemini-2.5-pro",
            dt("2026-12-10T23:40:00Z"),
        ),
        pr_opened(
            "cur-pr-20",
            "octo/alpha",
            "octo-agent-carlos[bot]",
            2,
            20,
            dt("2026-12-10T23:50:00Z"),
        ),
        pr_review_claim(
            "cur-rclaim-20",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            2,
            20,
            14_000,
            dt("2026-12-10T23:58:00Z"),
        ),
        review_submitted(
            "cur-rev-20",
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            2,
            20,
            "approve",
            0,
            1,
            "claude-opus-4",
            dt("2026-12-11T00:05:00Z"),
        ),
    ];
    ingestion
        .ingest_events(IngestEventsRequest { events })
        .await
        .unwrap();

    let spy = Arc::new(SpyTelemetryStore::new(backing.clone()));
    let service = ReviewEffectivenessService::new(spy.clone());

    let from = dt("2026-12-11T00:00:00Z");
    let to = dt("2026-12-12T00:00:00Z");
    let resp = service
        .get_reviews_effectiveness(&TimeRangeQuery {
            repo: Some("octo/alpha".to_string()),
            agent: Some("octo-agent-carlos[bot]".to_string()),
            from: Some(from),
            to: Some(to),
        })
        .await
        .unwrap();

    assert_eq!(resp.groups.len(), 1);
    let g = &resp.groups[0];
    assert_eq!(g.author_model, "gemini-2.5-pro");
    assert_eq!(g.reviewer_model, "claude-opus-4");
    assert_eq!(g.review_count, 1);
    assert_eq!(g.non_blocking_findings, 1);
    assert!((g.first_pass_approval_rate - 1.0).abs() < 1e-9);
    assert_eq!(g.review_queue_wait_ms.p50_ms, Some(14_000.0));

    // Step 1 must query ONLY `review.submitted` bounded by `[from, to]`.
    let name_queries = spy.name_queries();
    assert_eq!(name_queries.len(), 1);
    assert_eq!(name_queries[0].event_names, vec![events::REVIEW_SUBMITTED]);
    assert_eq!(name_queries[0].query.from, Some(from));
    assert_eq!(name_queries[0].query.to, Some(to));
    assert_eq!(name_queries[0].query.repo.as_deref(), Some("octo/alpha"));
    assert_eq!(name_queries[0].query.agent, None);

    // Step 2 must query supporting context ONLY for PR 20 / issue 2 / trace-2 (never PR 10 / issue 1).
    let work_item_queries = spy.work_item_queries();
    assert_eq!(work_item_queries.len(), 1);
    assert_eq!(work_item_queries[0].to, Some(to));
    assert_eq!(
        work_item_queries[0].event_names,
        vec![
            events::REVIEW_SUBMITTED,
            events::FEEDBACK_COMPLETED,
            events::WORK_CLAIMED,
            events::COPILOT_COMPLETED,
            events::PR_OPENED,
        ]
    );
    assert!(
        work_item_queries[0]
            .work_items
            .contains(&EventWorkItemFilter::Pr {
                repo: "octo/alpha".to_string(),
                pr_number: 20,
            })
    );
    assert!(
        work_item_queries[0]
            .work_items
            .contains(&EventWorkItemFilter::Issue {
                repo: "octo/alpha".to_string(),
                issue_number: 2,
            })
    );
    assert!(
        work_item_queries[0]
            .work_items
            .contains(&EventWorkItemFilter::IssueTrace {
                repo: "octo/alpha".to_string(),
                issue_trace_id: compute_issue_trace_id("octo/alpha", 2),
            })
    );
    assert!(!work_item_queries[0].work_items.iter().any(|f| matches!(
        f,
        EventWorkItemFilter::Pr { pr_number: 10, .. }
            | EventWorkItemFilter::Issue {
                issue_number: 1,
                ..
            }
    )));

    // Empty window short-circuits without issuing any context query.
    let empty_spy = Arc::new(SpyTelemetryStore::new(backing));
    let empty_service = ReviewEffectivenessService::new(empty_spy.clone());
    let empty_resp = empty_service
        .get_reviews_effectiveness(&TimeRangeQuery {
            from: Some(dt("2026-12-20T00:00:00Z")),
            to: Some(dt("2026-12-21T00:00:00Z")),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(empty_resp.groups.len(), 0);
    assert_eq!(empty_spy.name_queries().len(), 1);
    assert_eq!(empty_spy.work_item_queries().len(), 0);
}

#[tokio::test]
async fn pr_only_review_resolves_cross_window_author_via_pr_opened_link() {
    let backing = Arc::new(InMemoryTelemetryStore::new());
    let ingestion = TelemetryIngestionService::new(backing.clone());

    // `review.submitted` carries only `pr_number` (omitting `issue_number` & `issue_trace_id`);
    // `pr.opened` links PR 400 -> issue 40 / trace-40, and Stage 3 `copilot.completed` has
    // `pr_number = None`.
    let mut rev_fields = Map::new();
    rev_fields.insert(event_fields::VERDICT.to_string(), json!("approve"));
    rev_fields.insert("blocking_count".to_string(), json!(0));
    rev_fields.insert("non_blocking_count".to_string(), json!(0));
    rev_fields.insert("model".to_string(), json!("gpt-5-codex"));
    let pr_only_review = make_record(
        "rev-400-1",
        events::REVIEW_SUBMITTED,
        "octo/alpha",
        "octo-agent-beatriz[bot]",
        Some(Stage::Review),
        None,
        Some(400),
        dt("2026-12-11T10:30:00Z"),
        rev_fields,
    );

    let events = vec![
        copilot_completed(
            "impl-40",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            Stage::Implementation,
            40,
            None,
            "claude-sonnet-4",
            dt("2026-12-10T09:00:00Z"),
        ),
        pr_opened(
            "pr-400",
            "octo/alpha",
            "octo-agent-alejandro[bot]",
            40,
            400,
            dt("2026-12-10T09:10:00Z"),
        ),
        pr_only_review,
    ];
    ingestion
        .ingest_events(IngestEventsRequest { events })
        .await
        .unwrap();

    let spy = Arc::new(SpyTelemetryStore::new(backing));
    let service = ReviewEffectivenessService::new(spy.clone());

    let resp = service
        .get_reviews_effectiveness(&TimeRangeQuery {
            agent: Some("octo-agent-alejandro[bot]".to_string()),
            from: Some(dt("2026-12-11T00:00:00Z")),
            to: Some(dt("2026-12-11T23:59:59Z")),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(resp.groups.len(), 1);
    assert_eq!(resp.groups[0].author_model, "claude-sonnet-4");
    assert_eq!(resp.groups[0].reviewer_model, "gpt-5-codex");
    assert_eq!(resp.groups[0].review_count, 1);

    // Two targeted work-item queries: initial PR-only lookup, then linked trace/issue lookup.
    let work_item_queries = spy.work_item_queries();
    assert_eq!(work_item_queries.len(), 2);
    assert_eq!(
        work_item_queries[0].work_items,
        vec![EventWorkItemFilter::Pr {
            repo: "octo/alpha".to_string(),
            pr_number: 400,
        }]
    );
    assert!(
        work_item_queries[1]
            .work_items
            .contains(&EventWorkItemFilter::Issue {
                repo: "octo/alpha".to_string(),
                issue_number: 40,
            })
    );
    assert!(
        work_item_queries[1]
            .work_items
            .contains(&EventWorkItemFilter::IssueTrace {
                repo: "octo/alpha".to_string(),
                issue_trace_id: compute_issue_trace_id("octo/alpha", 40),
            })
    );
}

#[tokio::test]
async fn review_without_correlation_keys_aggregates_without_work_item_query() {
    let backing = Arc::new(InMemoryTelemetryStore::new());
    let ingestion = TelemetryIngestionService::new(backing.clone());

    let mut rev_fields = Map::new();
    rev_fields.insert(event_fields::VERDICT.to_string(), json!("approve"));
    rev_fields.insert("author_model".to_string(), json!("claude-sonnet-4"));
    rev_fields.insert("model".to_string(), json!("gpt-5-codex"));
    let orphan_review = make_record(
        "rev-orphan-1",
        events::REVIEW_SUBMITTED,
        "octo/alpha",
        "octo-agent-beatriz[bot]",
        Some(Stage::Review),
        None,
        None,
        dt("2026-12-11T10:30:00Z"),
        rev_fields,
    );
    ingestion
        .ingest_events(IngestEventsRequest {
            events: vec![orphan_review],
        })
        .await
        .unwrap();

    let spy = Arc::new(SpyTelemetryStore::new(backing));
    let service = ReviewEffectivenessService::new(spy.clone());
    let resp = service
        .get_reviews_effectiveness(&TimeRangeQuery {
            from: Some(dt("2026-12-11T00:00:00Z")),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(resp.groups.len(), 1);
    assert_eq!(resp.groups[0].author_model, "claude-sonnet-4");
    assert_eq!(resp.groups[0].reviewer_model, "gpt-5-codex");
    assert_eq!(resp.groups[0].review_count, 1);
    assert_eq!(spy.work_item_queries().len(), 0);
}
