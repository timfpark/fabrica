use crate::escalations::query_escalations;
use chrono::{DateTime, Utc};
use fabrica_core::escalations::EscalationStatus;
use fabrica_core::telemetry::{DiagnosticTarget, LogRecord, event_fields, events};
use fabrica_core::telemetry_api::{
    IssueEscalationFilter, IssueLifecycleKey, IssueLifecycleSummary, IssueTimelineResponse,
    IssuesListResponse, IssuesQuery, PaginationQuery, StageBreakdownItem,
    StoredGitHubTimelineEvent, StoredTelemetryEvent, TelemetryStore, TelemetryStoreError,
    TimeRangeQuery, TimelineDecompositionInput, TimelineEntry, TimelineEntrySource,
    TimelinePhaseBreakdown, decompose_issue_timeline, normalize_issue_lifecycle_statuses,
};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

pub(crate) fn stored_issue_breakdown(
    summary: &IssueLifecycleSummary,
    runner_events: Vec<LogRecord>,
    github_events: Vec<StoredGitHubTimelineEvent>,
    now: DateTime<Utc>,
) -> TimelinePhaseBreakdown {
    let earliest = runner_events
        .first()
        .map(|e| e.ts)
        .into_iter()
        .chain(github_events.first().map(|e| e.occurred_at))
        .min();
    decompose_issue_timeline(&TimelineDecompositionInput {
        issue_created_at: summary
            .issue_created_at
            .or(summary.first_claimed_at)
            .or(earliest)
            .unwrap_or(summary.updated_at),
        triage_completed_at: summary.triage_completed_at,
        merged_at: summary.merged_at,
        closed_at: summary.closed_at,
        as_of: Some(now),
        runner_events,
        github_events,
    })
}

pub(crate) async fn for_each_issue_lifecycle<S: TelemetryStore + ?Sized>(
    store: &S,
    query: &IssuesQuery,
    page_size: usize,
    mut visit: impl FnMut(IssueLifecycleSummary),
) -> Result<(), TelemetryStoreError> {
    let mut pagination = PaginationQuery {
        limit: Some(page_size),
        cursor: None,
    };
    let mut seen = HashSet::new();
    loop {
        let page = store.list_issue_lifecycles(query, &pagination).await?;
        for lifecycle in page.issues {
            visit(lifecycle);
        }
        let Some(next) = page.next_cursor else {
            return Ok(());
        };
        if next.trim().is_empty() || !seen.insert(next.clone()) {
            return Err(TelemetryStoreError::Query(
                "issue lifecycle pagination returned an empty or repeated cursor".into(),
            ));
        }
        pagination.cursor = Some(next);
    }
}

/// Read-only query service for `GET /v1/issues` and `GET /v1/issues/{issue_number}/timeline`
/// per ADR 0007 Sections 5–6.
#[derive(Clone)]
pub struct IssuesQueryService<S: TelemetryStore + ?Sized> {
    store: Arc<S>,
}

impl<S: TelemetryStore + ?Sized> IssuesQueryService<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self { store }
    }

    /// Lists tracked issue lifecycles with optional `repo`, `status`, `agent`, `role`,
    /// `from`/`to`, and cursor pagination.
    pub async fn list_issues(
        &self,
        query: &IssuesQuery,
        pagination: &PaginationQuery,
    ) -> Result<IssuesListResponse, TelemetryStoreError> {
        self.list_issues_with_escalation(query, pagination, None)
            .await
    }

    pub async fn list_issues_with_escalation(
        &self,
        query: &IssuesQuery,
        pagination: &PaginationQuery,
        escalation: Option<IssueEscalationFilter>,
    ) -> Result<IssuesListResponse, TelemetryStoreError> {
        if let (Some(from), Some(to)) = (query.range.from, query.range.to)
            && from > to
        {
            return Err(TelemetryStoreError::Validation(
                "`from` must not be later than `to`".to_string(),
            ));
        }

        let normalized_query = IssuesQuery {
            range: TimeRangeQuery {
                repo: normalize_opt_string(query.range.repo.as_deref()),
                agent: normalize_opt_string(query.range.agent.as_deref()),
                from: query.range.from,
                to: query.range.to,
            },
            statuses: normalize_issue_lifecycle_statuses(&query.statuses),
            role: query.role,
        };
        let normalized_pagination = PaginationQuery {
            limit: pagination.limit,
            cursor: normalize_opt_string(pagination.cursor.as_deref()),
        };

        match escalation {
            None => {
                self.store
                    .list_issue_lifecycles(&normalized_query, &normalized_pagination)
                    .await
            }
            Some(IssueEscalationFilter::Outstanding) => {
                let keys = self
                    .outstanding_issue_keys(normalized_query.range.repo.as_deref())
                    .await?;
                self.store
                    .list_issue_lifecycles_scoped(
                        &normalized_query,
                        &normalized_pagination,
                        Some(&keys),
                    )
                    .await
            }
        }
    }

    async fn outstanding_issue_keys(
        &self,
        repo: Option<&str>,
    ) -> Result<BTreeSet<IssueLifecycleKey>, TelemetryStoreError> {
        let repos = match repo {
            Some(repo) => vec![repo.to_owned()],
            None => self.store.list_known_repos().await?,
        };
        let mut keys = BTreeSet::new();
        for repo in repos {
            // Agent/role and recency scope the lifecycle, not its trigger or resolution evidence.
            let snapshot = query_escalations(self.store.as_ref(), &repo, None).await?;
            for (target, history) in snapshot.items {
                if let DiagnosticTarget::Issue(number) = target
                    && history.latest.status == EscalationStatus::Outstanding
                {
                    keys.insert((repo.clone(), number));
                }
            }
        }
        Ok(keys)
    }

    /// Reconstructs the unified chronological runner + GitHub timeline, wall-clock phase spans,
    /// and per-stage breakdown for a single `(repo, issue_number)`.
    ///
    /// Returns `Err(TelemetryStoreError::Validation(_))` when `repo` is blank, and `Ok(None)`
    /// when no tracked lifecycle exists for `(repo, issue_number)`.
    pub async fn get_issue_timeline(
        &self,
        repo: &str,
        issue_number: u64,
        now: DateTime<Utc>,
    ) -> Result<Option<IssueTimelineResponse>, TelemetryStoreError> {
        let repo = repo.trim();
        if repo.is_empty() {
            return Err(TelemetryStoreError::Validation(
                "`repo` query parameter is required and must not be blank".to_string(),
            ));
        }

        let Some(summary) = self.store.get_issue_lifecycle(repo, issue_number).await? else {
            return Ok(None);
        };

        let mut stored_runner = self
            .store
            .get_issue_events(repo, &summary.issue_trace_id)
            .await?;
        let github_events = self
            .store
            .get_issue_github_timeline(repo, issue_number)
            .await?;

        stored_runner.sort_by(|a, b| crate::reconciler::runner_replay_order(&a.record, &b.record));
        // Later evidence can change durations without changing the immutable SSE record.
        for event in &mut stored_runner {
            crate::reconciler::update_reconciled_fields(
                &mut event.record,
                &summary,
                &github_events,
            );
        }
        let entries = build_timeline_entries(&stored_runner, &github_events);
        let followups = crate::followups::for_issue(&stored_runner, repo, issue_number);
        let runner_records: Vec<LogRecord> =
            stored_runner.into_iter().map(|ev| ev.record).collect();
        let stage_breakdown = build_stage_breakdown(&runner_records);

        let breakdown = stored_issue_breakdown(&summary, runner_records, github_events, now);

        Ok(Some(IssueTimelineResponse {
            followups,
            // The stored summary can lag newly ingested timeline evidence.
            post_escalation_requeue_ms: breakdown
                .post_escalation_requeue_ms
                .min(summary.unattributed_gap_ms),
            summary,
            entries,
            phase_spans: breakdown.spans,
            stage_breakdown,
            transitions: breakdown.transitions,
            loop_cycles: breakdown.loop_cycles,
        }))
    }
}

fn normalize_opt_string(opt: Option<&str>) -> Option<String> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Joins stored runner events and GitHub timeline milestones into deterministic chronological
/// [`TimelineEntry`] records ordered by `(ts, source, original_order)`.
pub fn build_timeline_entries(
    runner_events: &[StoredTelemetryEvent],
    github_events: &[StoredGitHubTimelineEvent],
) -> Vec<TimelineEntry> {
    type SortKey = (DateTime<Utc>, u8, usize);
    let mut keyed: Vec<(SortKey, TimelineEntry)> =
        Vec::with_capacity(runner_events.len() + github_events.len());

    for (idx, stored) in runner_events.iter().enumerate() {
        let rec = &stored.record;
        let entry = TimelineEntry {
            source: TimelineEntrySource::Runner,
            ts: rec.ts,
            event: rec.event.clone(),
            agent_or_actor: normalize_opt_string(Some(&rec.agent)),
            workflow: Some(rec.workflow.clone()),
            stage: rec.stage.clone(),
            pr_number: rec.pr_number,
            details: Value::Object(rec.fields.clone()),
        };
        keyed.push(((rec.ts, 0, idx), entry));
    }

    for (idx, gh) in github_events.iter().enumerate() {
        let mut details = Map::new();
        details.insert(
            "entity_type".to_string(),
            Value::String(gh.entity_type.clone()),
        );
        details.insert(
            "entity_number".to_string(),
            Value::Number(gh.entity_number.into()),
        );
        details.insert(
            "github_event_id".to_string(),
            Value::String(gh.github_event_id.clone()),
        );
        if let Some(label) = &gh.label_name {
            details.insert("label_name".to_string(), Value::String(label.clone()));
        }
        if let Some(sha) = &gh.merge_commit_sha {
            details.insert("merge_commit_sha".to_string(), Value::String(sha.clone()));
        }
        if let Some(reason) = &gh.state_reason {
            details.insert("state_reason".to_string(), Value::String(reason.clone()));
        }

        let pr_number = gh
            .pr_number
            .or_else(|| (gh.entity_type == "pr").then_some(gh.entity_number));

        let entry = TimelineEntry {
            source: TimelineEntrySource::GitHub,
            ts: gh.occurred_at,
            event: gh.event_type.clone(),
            agent_or_actor: normalize_opt_string(gh.actor.as_deref()),
            workflow: None,
            stage: None,
            pr_number,
            details: Value::Object(details),
        };
        keyed.push(((gh.occurred_at, 1, idx), entry));
    }

    keyed.sort_by_key(|(key, _)| *key);
    keyed.into_iter().map(|(_, entry)| entry).collect()
}

/// Aggregates `copilot.completed` events by stage, model, reasoning effort and context tier.
pub fn build_stage_breakdown(runner_events: &[LogRecord]) -> Vec<StageBreakdownItem> {
    let mut by_key = BTreeMap::new();

    for rec in runner_events {
        if rec.event != events::COPILOT_COMPLETED {
            continue;
        }
        let Some(stage) = &rec.stage else {
            continue;
        };
        let setting = |key: &str| normalize_opt_string(rec.fields.get(key).and_then(Value::as_str));
        let key = (
            stage,
            setting("model"),
            setting("reasoning_effort"),
            setting("context_tier"),
        );
        let duration_ms = rec
            .fields
            .get(event_fields::DURATION_MS)
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let ai_credits = rec
            .fields
            .get("ai_credits")
            .or_else(|| rec.fields.get("credits"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0);
        let input_tokens = rec.fields.get("input_tokens").and_then(Value::as_u64);
        let output_tokens = rec.fields.get("output_tokens").and_then(Value::as_u64);

        let entry =
            by_key
                .entry(key)
                .or_insert_with_key(|(_, model, reasoning_effort, context_tier)| {
                    StageBreakdownItem {
                        stage: stage.clone(),
                        model: model.clone(),
                        reasoning_effort: reasoning_effort.clone(),
                        context_tier: context_tier.clone(),
                        invocations: 0,
                        total_duration_ms: 0,
                        total_ai_credits: 0.0,
                        measured_ai_credits: 0,
                        total_input_tokens: 0,
                        measured_input_tokens: 0,
                        total_output_tokens: 0,
                        measured_output_tokens: 0,
                    }
                });
        entry.invocations = entry.invocations.saturating_add(1);
        entry.total_duration_ms = entry.total_duration_ms.saturating_add(duration_ms);
        if let Some(credits) = ai_credits {
            entry.total_ai_credits += credits;
            entry.measured_ai_credits = entry.measured_ai_credits.saturating_add(1);
        }
        if let Some(tokens) = input_tokens {
            entry.total_input_tokens = entry.total_input_tokens.saturating_add(tokens);
            entry.measured_input_tokens = entry.measured_input_tokens.saturating_add(1);
        }
        if let Some(tokens) = output_tokens {
            entry.total_output_tokens = entry.total_output_tokens.saturating_add(tokens);
            entry.measured_output_tokens = entry.measured_output_tokens.saturating_add(1);
        }
    }

    by_key.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::InMemoryTelemetryStore;
    use chrono::TimeZone;
    use fabrica_core::config::LogLevel;
    use fabrica_core::stage::{Stage, StageId};
    use fabrica_core::telemetry::CorrelationContext;
    use fabrica_core::telemetry_api::{
        AgentIssueRole, AgentRoleFilter, IssueLifecycleStatus, IssueLifecycleSummary,
        IssueParticipantRecord, PhaseBucket,
    };
    use serde_json::json;

    fn dt(hour: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 12, hour, min, 0).unwrap()
    }

    fn make_lifecycle(
        repo: &str,
        issue_number: u64,
        status: IssueLifecycleStatus,
        owner: Option<&str>,
        updated_at: DateTime<Utc>,
    ) -> IssueLifecycleSummary {
        IssueLifecycleSummary {
            repo: repo.to_string(),
            issue_number,
            issue_trace_id: format!("trace-{repo}-{issue_number}"),
            status,
            owner_agent: owner.map(str::to_string),
            pr_number: Some(issue_number + 100),
            issue_created_at: Some(dt(8, 0)),
            triage_completed_at: Some(dt(8, 10)),
            first_claimed_at: Some(dt(8, 20)),
            pr_opened_at: Some(dt(8, 40)),
            handoff_at: None,
            merged_at: (status == IssueLifecycleStatus::Merged).then_some(dt(9, 0)),
            closed_at: None,
            merged_by: (status == IssueLifecycleStatus::Merged)
                .then(|| "human-maintainer".to_string()),
            lead_time_ms: Some(3_600_000),
            cycle_time_ms: Some(2_400_000),
            pre_claim_triage_wait_ms: 600_000,
            pre_claim_backlog_wait_ms: 600_000,
            active_agent_execution_ms: 1_200_000,
            remote_ci_wait_ms: 0,
            peer_review_queue_wait_ms: 0,
            human_wait_ms: 1_200_000,
            unattributed_gap_ms: 0,
            rework_ms: 0,
            rework_active_agent_execution_ms: 0,
            rework_remote_ci_wait_ms: 0,
            rework_peer_review_queue_wait_ms: 0,
            workflow: fabrica_core::telemetry::WorkflowId::default(),
            has_runner_telemetry: false,
            pre_claim_human_wait_ms: 0,
            first_pass_ms: 0,
            backward_loop_ms: 0,
            intra_phase_loop_ms: 0,
            backward_loop_cycles: 0,
            intra_phase_loop_cycles: 0,
            loop_breakdown: Vec::new(),
            rework_rounds: 0,
            review_rounds: 1,
            escalation_count: 0,
            total_ai_credits: 2.5,
            total_input_tokens: 10_000,
            total_output_tokens: 2_000,
            updated_at,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_runner_event(
        event_id: &str,
        repo: &str,
        issue_number: u64,
        trace_id: &str,
        agent: &str,
        stage: Option<Stage>,
        event: &str,
        ts: DateTime<Utc>,
        fields: Map<String, Value>,
    ) -> LogRecord {
        let corr = CorrelationContext {
            agent: agent.to_string(),
            repo: repo.to_string(),
            run_id: "run-1".to_string(),
            stage: stage.map(StageId::from),
            issue_number: Some(issue_number),
            issue_trace_id: Some(trace_id.to_string()),
            pr_number: Some(issue_number + 100),
            ..Default::default()
        };
        let mut rec = LogRecord::new(LogLevel::Info, event, &corr, ts, fields);
        rec.event_id = event_id.to_string();
        rec
    }

    #[tokio::test]
    async fn list_issues_filters_by_repo_status_agent_role_window_and_paginates() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let l1 = make_lifecycle(
            "octo/alpha",
            1,
            IssueLifecycleStatus::Merged,
            Some("agent-a[bot]"),
            dt(10, 0),
        );
        let l2 = make_lifecycle(
            "octo/beta",
            2,
            IssueLifecycleStatus::InProgress,
            Some("agent-b[bot]"),
            dt(11, 0),
        );
        let l3 = make_lifecycle(
            "octo/alpha",
            3,
            IssueLifecycleStatus::AwaitingReview,
            Some("agent-a[bot]"),
            dt(12, 0),
        );

        for lc in [&l1, &l2, &l3] {
            store.upsert_issue_lifecycle(lc).await.unwrap();
        }
        store
            .upsert_issue_participants(&[
                IssueParticipantRecord {
                    repo: "octo/alpha".to_string(),
                    issue_number: 1,
                    issue_trace_id: l1.issue_trace_id.clone(),
                    agent: "agent-a[bot]".to_string(),
                    role: AgentIssueRole::Author,
                    first_seen_at: dt(8, 20),
                    last_seen_at: dt(9, 0),
                },
                IssueParticipantRecord {
                    repo: "octo/alpha".to_string(),
                    issue_number: 1,
                    issue_trace_id: l1.issue_trace_id.clone(),
                    agent: "agent-b[bot]".to_string(),
                    role: AgentIssueRole::Reviewer,
                    first_seen_at: dt(8, 45),
                    last_seen_at: dt(8, 50),
                },
                IssueParticipantRecord {
                    repo: "octo/beta".to_string(),
                    issue_number: 2,
                    issue_trace_id: l2.issue_trace_id.clone(),
                    agent: "agent-b[bot]".to_string(),
                    role: AgentIssueRole::Author,
                    first_seen_at: dt(10, 15),
                    last_seen_at: dt(11, 0),
                },
            ])
            .await
            .unwrap();

        let service = IssuesQueryService::new(store);

        // All-repo listing ordered by updated_at DESC, with cursor pagination (limit=2).
        let page1 = service
            .list_issues(
                &IssuesQuery::default(),
                &PaginationQuery {
                    limit: Some(2),
                    cursor: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(page1.issues.len(), 2);
        assert_eq!(page1.issues[0].issue_number, 3);
        assert_eq!(page1.issues[1].issue_number, 2);
        assert!(page1.next_cursor.is_some());

        let page2 = service
            .list_issues(
                &IssuesQuery::default(),
                &PaginationQuery {
                    limit: Some(2),
                    cursor: page1.next_cursor,
                },
            )
            .await
            .unwrap();
        assert_eq!(page2.issues.len(), 1);
        assert_eq!(page2.issues[0].issue_number, 1);
        assert!(page2.next_cursor.is_none());

        // Per-agent cross-repo slicing: agent-b is reviewer on octo/alpha#1 and author on octo/beta#2.
        let any_b = service
            .list_issues(
                &IssuesQuery {
                    range: TimeRangeQuery {
                        agent: Some("agent-b[bot]".to_string()),
                        ..Default::default()
                    },
                    role: Some(AgentRoleFilter::Any),
                    statuses: Vec::new(),
                },
                &PaginationQuery::default(),
            )
            .await
            .unwrap();
        assert_eq!(any_b.issues.len(), 2);

        let reviewer_b = service
            .list_issues(
                &IssuesQuery {
                    range: TimeRangeQuery {
                        agent: Some("agent-b[bot]".to_string()),
                        ..Default::default()
                    },
                    role: Some(AgentRoleFilter::Reviewer),
                    statuses: Vec::new(),
                },
                &PaginationQuery::default(),
            )
            .await
            .unwrap();
        assert_eq!(reviewer_b.issues.len(), 1);
        assert_eq!(reviewer_b.issues[0].repo, "octo/alpha");
        assert_eq!(reviewer_b.issues[0].issue_number, 1);

        let author_b = service
            .list_issues(
                &IssuesQuery {
                    range: TimeRangeQuery {
                        agent: Some("agent-b[bot]".to_string()),
                        ..Default::default()
                    },
                    role: Some(AgentRoleFilter::Author),
                    statuses: Vec::new(),
                },
                &PaginationQuery::default(),
            )
            .await
            .unwrap();
        assert_eq!(author_b.issues.len(), 1);
        assert_eq!(author_b.issues[0].repo, "octo/beta");
        assert_eq!(author_b.issues[0].issue_number, 2);

        // Single-repo + single status filter.
        let alpha_merged = service
            .list_issues(
                &IssuesQuery {
                    range: TimeRangeQuery {
                        repo: Some("octo/alpha".to_string()),
                        ..Default::default()
                    },
                    statuses: vec![IssueLifecycleStatus::Merged],
                    role: None,
                },
                &PaginationQuery::default(),
            )
            .await
            .unwrap();
        assert_eq!(alpha_merged.issues.len(), 1);
        assert_eq!(alpha_merged.issues[0].issue_number, 1);

        // Multi-status + duplicate normalization + cursor pagination (limit=1).
        let in_flight_query = IssuesQuery {
            statuses: vec![
                IssueLifecycleStatus::InProgress,
                IssueLifecycleStatus::AwaitingReview,
                IssueLifecycleStatus::InProgress,
            ],
            ..Default::default()
        };
        let in_flight_p1 = service
            .list_issues(
                &in_flight_query,
                &PaginationQuery {
                    limit: Some(1),
                    cursor: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(in_flight_p1.issues.len(), 1);
        assert_eq!(in_flight_p1.issues[0].issue_number, 3);
        let in_flight_p2 = service
            .list_issues(
                &in_flight_query,
                &PaginationQuery {
                    limit: Some(1),
                    cursor: in_flight_p1.next_cursor,
                },
            )
            .await
            .unwrap();
        assert_eq!(in_flight_p2.issues.len(), 1);
        assert_eq!(in_flight_p2.issues[0].issue_number, 2);
        assert!(in_flight_p2.next_cursor.is_none());

        // Empty window returns empty slice.
        let empty = service
            .list_issues(
                &IssuesQuery {
                    range: TimeRangeQuery {
                        from: Some(dt(20, 0)),
                        to: Some(dt(21, 0)),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &PaginationQuery::default(),
            )
            .await
            .unwrap();
        assert_eq!(empty.issues.len(), 0);
        assert!(empty.next_cursor.is_none());

        // Invalid time range (from > to) returns Validation error.
        let err = service
            .list_issues(
                &IssuesQuery {
                    range: TimeRangeQuery {
                        from: Some(dt(15, 0)),
                        to: Some(dt(14, 0)),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &PaginationQuery::default(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, TelemetryStoreError::Validation(_)));
    }

    #[tokio::test]
    async fn get_issue_timeline_validates_repo_and_handles_not_found() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = IssuesQueryService::new(store);

        let err = service
            .get_issue_timeline("   ", 42, dt(12, 0))
            .await
            .unwrap_err();
        assert!(matches!(err, TelemetryStoreError::Validation(_)));

        let missing = service
            .get_issue_timeline("octo/demo", 404, dt(12, 0))
            .await
            .unwrap();
        assert!(missing.is_none());
    }

    #[test]
    fn stage_breakdown_counts_valid_usage_independently_per_group() {
        let completion = |id, fields: Value| {
            make_runner_event(
                id,
                "octo/demo",
                42,
                "trace-42",
                "agent-a",
                Some(Stage::Implementation),
                events::COPILOT_COMPLETED,
                dt(8, 30),
                fields.as_object().unwrap().clone(),
            )
        };
        let rows = build_stage_breakdown(&[
            completion(
                "a",
                json!({"credits": 1.5, "input_tokens": 0, "output_tokens": 9}),
            ),
            completion(
                "b",
                json!({"ai_credits": 0, "credits": 2, "input_tokens": null, "output_tokens": 0}),
            ),
            completion("c", json!({"ai_credits": null, "output_tokens": 4})),
            completion(
                "d",
                json!({"model": "other", "ai_credits": -1, "input_tokens": -2, "output_tokens": "3"}),
            ),
            completion("e", json!({"model": "other"})),
        ]);
        let rows = serde_json::to_value(rows).unwrap();
        assert_eq!(rows[0]["invocations"], 3);
        assert_eq!(rows[0]["total_ai_credits"], 1.5);
        assert_eq!(rows[0]["measured_ai_credits"], 2);
        assert_eq!(rows[0]["total_input_tokens"], 0);
        assert_eq!(rows[0]["measured_input_tokens"], 1);
        assert_eq!(rows[0]["total_output_tokens"], 13);
        assert_eq!(rows[0]["measured_output_tokens"], 3);
        assert_eq!(rows[1]["invocations"], 2);
        assert_eq!(rows[1]["measured_ai_credits"], 0);
        assert_eq!(rows[1]["measured_input_tokens"], 0);
        assert_eq!(rows[1]["measured_output_tokens"], 0);
    }

    #[test]
    fn stage_breakdown_separates_model_settings_and_combines_legacy_completions() {
        let completion = |id, settings: Value| {
            let mut fields = settings.as_object().unwrap().clone();
            fields.insert("model".into(), json!("test-model"));
            fields.insert("ai_credits".into(), json!(1.5));
            make_runner_event(
                id,
                "octo/demo",
                42,
                "trace-42",
                "agent-a",
                Some(Stage::Implementation),
                events::COPILOT_COMPLETED,
                dt(8, 30),
                fields,
            )
        };
        let rows = build_stage_breakdown(&[
            completion("a", json!({})),
            completion("b", json!({"reasoning_effort": null, "context_tier": null})),
            completion(
                "c",
                json!({"reasoning_effort": "high", "context_tier": "default"}),
            ),
            completion(
                "d",
                json!({"reasoning_effort": "high", "context_tier": "long_context"}),
            ),
            completion(
                "e",
                json!({"reasoning_effort": "low", "context_tier": "long_context"}),
            ),
        ]);
        assert_eq!(rows.len(), 4);
        let rows = serde_json::to_value(rows).unwrap();
        assert_eq!(rows[0]["invocations"], 2);
        assert_eq!(rows[0]["total_ai_credits"], 3.0);
        assert!(rows[0].get("reasoning_effort").is_none());
        assert!(rows[0].get("context_tier").is_none());
        assert_eq!(rows[1]["context_tier"], "default");
        assert_eq!(rows[2]["context_tier"], "long_context");
        assert_eq!(rows[2]["reasoning_effort"], "high");
        assert_eq!(rows[3]["reasoning_effort"], "low");
    }

    #[tokio::test]
    async fn get_issue_timeline_joins_runner_github_phases_and_stage_breakdown() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let repo = "octo/demo";
        let issue_number = 42;
        let trace_id = "trace-octo/demo-42";

        let lifecycle = make_lifecycle(
            repo,
            issue_number,
            IssueLifecycleStatus::Merged,
            Some("agent-a[bot]"),
            dt(9, 5),
        );
        store.upsert_issue_lifecycle(&lifecycle).await.unwrap();

        let mut impl_fields_1 = Map::new();
        impl_fields_1.insert("model".to_string(), json!("claude-sonnet-4"));
        impl_fields_1.insert(event_fields::DURATION_MS.to_string(), json!(600_000));
        impl_fields_1.insert("ai_credits".to_string(), json!(1.25));
        impl_fields_1.insert("input_tokens".to_string(), json!(5_000));
        impl_fields_1.insert("output_tokens".to_string(), json!(1_000));

        let mut impl_fields_2 = Map::new();
        impl_fields_2.insert("model".to_string(), json!("claude-sonnet-4"));
        impl_fields_2.insert(event_fields::DURATION_MS.to_string(), json!(300_000));
        impl_fields_2.insert("ai_credits".to_string(), json!(0.75));
        impl_fields_2.insert("input_tokens".to_string(), json!(3_000));
        impl_fields_2.insert("output_tokens".to_string(), json!(600));

        let mut review_fields = Map::new();
        review_fields.insert("model".to_string(), json!("gpt-5"));
        review_fields.insert(event_fields::DURATION_MS.to_string(), json!(120_000));
        review_fields.insert("ai_credits".to_string(), json!(0.5));
        review_fields.insert("input_tokens".to_string(), json!(2_000));
        review_fields.insert("output_tokens".to_string(), json!(400));

        let runner_events = vec![
            make_runner_event(
                "ev-1",
                repo,
                issue_number,
                trace_id,
                "agent-a[bot]",
                None,
                events::WORK_CLAIMED,
                dt(8, 20),
                Map::new(),
            ),
            make_runner_event(
                "ev-2",
                repo,
                issue_number,
                trace_id,
                "agent-a[bot]",
                Some(Stage::Implementation),
                events::COPILOT_COMPLETED,
                dt(8, 30),
                impl_fields_1,
            ),
            make_runner_event(
                "ev-3",
                repo,
                issue_number,
                trace_id,
                "agent-a[bot]",
                Some(Stage::Implementation),
                events::COPILOT_COMPLETED,
                dt(8, 35),
                impl_fields_2,
            ),
            make_runner_event(
                "ev-4",
                repo,
                issue_number,
                trace_id,
                "agent-a[bot]",
                Some(Stage::Implementation),
                events::PR_OPENED,
                dt(8, 40),
                Map::new(),
            ),
            make_runner_event(
                "ev-5",
                repo,
                issue_number,
                trace_id,
                "agent-b[bot]",
                Some(Stage::Review),
                events::COPILOT_COMPLETED,
                dt(8, 50),
                review_fields,
            ),
        ];
        store.ingest_events(&runner_events).await.unwrap();

        let github_events = vec![
            StoredGitHubTimelineEvent {
                repo: repo.to_string(),
                entity_type: "issue".to_string(),
                entity_number: issue_number,
                github_event_id: "gh-1".to_string(),
                event_type: "unlabeled".to_string(),
                actor: Some("human-maintainer".to_string()),
                label_name: Some("needs-triage".to_string()),
                pr_number: None,
                merge_commit_sha: None,
                state_reason: None,
                occurred_at: dt(8, 10),
            },
            StoredGitHubTimelineEvent {
                repo: repo.to_string(),
                entity_type: "pr".to_string(),
                entity_number: 142,
                github_event_id: "gh-2".to_string(),
                event_type: "merged".to_string(),
                actor: Some("human-maintainer".to_string()),
                label_name: None,
                pr_number: Some(142),
                merge_commit_sha: Some("deadbeef".to_string()),
                state_reason: None,
                occurred_at: dt(9, 0),
            },
        ];
        store
            .upsert_github_timeline_events(&github_events)
            .await
            .unwrap();

        let service = IssuesQueryService::new(store);
        let timeline = service
            .get_issue_timeline(repo, issue_number, dt(9, 10))
            .await
            .unwrap()
            .expect("timeline must exist");

        assert_eq!(timeline.summary.issue_number, 42);
        assert_eq!(timeline.entries.len(), 7);
        assert!(
            timeline
                .transitions
                .iter()
                .any(|edge| edge.to_node == "review")
        );
        assert_eq!(timeline.loop_cycles, Vec::new());

        // Strictly non-decreasing timestamps across merged runner + GitHub sources.
        for pair in timeline.entries.windows(2) {
            assert!(pair[0].ts <= pair[1].ts);
        }
        assert_eq!(timeline.entries[0].source, TimelineEntrySource::GitHub);
        assert_eq!(timeline.entries[0].event, "unlabeled");
        assert_eq!(timeline.entries[1].source, TimelineEntrySource::Runner);
        assert_eq!(timeline.entries[1].event, events::WORK_CLAIMED);
        assert_eq!(
            timeline.entries.last().unwrap().source,
            TimelineEntrySource::GitHub
        );
        assert_eq!(timeline.entries.last().unwrap().event, "merged");
        assert_eq!(timeline.entries.last().unwrap().pr_number, Some(142));

        // Phase spans computed via decompose_issue_timeline.
        assert_ne!(timeline.phase_spans.len(), 0);
        assert!(
            timeline
                .phase_spans
                .iter()
                .any(|s| s.bucket == PhaseBucket::PreClaimTriageWait)
        );
        assert!(
            timeline
                .phase_spans
                .iter()
                .any(|s| s.bucket == PhaseBucket::ActiveAgentExecution)
        );

        // Stage breakdown aggregates the two Implementation invocations and separates Review.
        assert_eq!(timeline.stage_breakdown.len(), 2);
        let impl_item = timeline
            .stage_breakdown
            .iter()
            .find(|i| i.stage == Stage::Implementation)
            .expect("implementation stage breakdown");
        assert_eq!(impl_item.model.as_deref(), Some("claude-sonnet-4"));
        assert_eq!(impl_item.invocations, 2);
        assert_eq!(impl_item.total_duration_ms, 900_000);
        assert!((impl_item.total_ai_credits - 2.0).abs() < 1e-9);
        assert_eq!(impl_item.total_input_tokens, 8_000);
        assert_eq!(impl_item.total_output_tokens, 1_600);

        let review_item = timeline
            .stage_breakdown
            .iter()
            .find(|i| i.stage == Stage::Review)
            .expect("review stage breakdown");
        assert_eq!(review_item.model.as_deref(), Some("gpt-5"));
        assert_eq!(review_item.invocations, 1);
        assert_eq!(review_item.total_duration_ms, 120_000);
        assert!((review_item.total_ai_credits - 0.5).abs() < 1e-9);
    }
}
