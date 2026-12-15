use chrono::{DateTime, Utc};
use fabrica_core::TELEMETRY_SCHEMA_VERSION;
use fabrica_core::config::LogLevel;
use fabrica_core::stage::Stage;
use fabrica_core::telemetry::{
    CorrelationContext, DEFAULT_WORKFLOW, HostProfile, LogRecord, MetricKind, MetricRecord,
    RunnerHeartbeatFields, RunnerState, RunnerStopReason, RunnerStoppedFields, WorkflowId,
    event_fields, events, fields_from_serialize,
};
use fabrica_core::telemetry_api::{
    AgentFleetStateRecord, AgentIssueRole, AgentRoleFilter, BaselineSourceFilter, BoxFuture,
    EventWorkItemFilter, EventsPageResponse, ExecutionBaselineRecord, IngestEventsOutcome,
    IngestResponse, IssueLifecycleKey, IssueLifecycleMap, IssueLifecycleStatus,
    IssueLifecycleSummary, IssueParticipantRecord, IssuesListResponse, IssuesQuery,
    MergedIssueThroughputRecord, PaginationQuery, StoredGitHubTimelineEvent, StoredTelemetryEvent,
    TelemetryStore, TelemetryStoreError, TimeRangeQuery, normalize_issue_lifecycle_statuses,
};
use serde_json::{Map, json};
use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

#[derive(Default)]
struct StoreState {
    next_seq: i64,
    event_ids: HashSet<String>,
    events: Vec<StoredTelemetryEvent>,
    metric_ids: HashSet<String>,
    metrics: Vec<MetricRecord>,
    fleet_state: BTreeMap<(String, String), AgentFleetStateRecord>,
    baseline_event_ids: HashSet<String>,
    baselines: Vec<ExecutionBaselineRecord>,
    github_events: Vec<StoredGitHubTimelineEvent>,
    lifecycles: BTreeMap<(String, u64), IssueLifecycleSummary>,
    participants: BTreeMap<(String, u64, String, AgentIssueRole), IssueParticipantRecord>,
    fail_next_github_timeline_upsert: Option<String>,
    fail_next_lifecycle_upsert: Option<String>,
    fail_next_lifecycle_delete: Option<String>,
    fail_next_latest_event_seq: Option<String>,
}

/// In-memory [`TelemetryStore`] contract double for unit testing `fabrica-telemetry`
/// without any database driver dependencies.
#[derive(Default)]
pub(crate) struct InMemoryTelemetryStore {
    inner: Mutex<StoreState>,
}

impl InMemoryTelemetryStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn stored_events(&self) -> Vec<StoredTelemetryEvent> {
        self.inner.lock().unwrap().events.clone()
    }

    pub(crate) fn stored_metrics(&self) -> Vec<MetricRecord> {
        self.inner.lock().unwrap().metrics.clone()
    }

    pub(crate) fn overwrite_fleet_state_unchecked(&self, record: &AgentFleetStateRecord) {
        self.inner
            .lock()
            .unwrap()
            .fleet_state
            .insert((record.repo.clone(), record.agent.clone()), record.clone());
    }

    pub(crate) fn fail_next_github_timeline_upsert(&self, msg: impl Into<String>) {
        self.inner.lock().unwrap().fail_next_github_timeline_upsert = Some(msg.into());
    }

    pub(crate) fn fail_next_lifecycle_upsert(&self, msg: impl Into<String>) {
        self.inner.lock().unwrap().fail_next_lifecycle_upsert = Some(msg.into());
    }

    pub(crate) fn fail_next_lifecycle_delete(&self, msg: impl Into<String>) {
        self.inner.lock().unwrap().fail_next_lifecycle_delete = Some(msg.into());
    }

    pub(crate) fn fail_next_latest_event_seq(&self, msg: impl Into<String>) {
        self.inner.lock().unwrap().fail_next_latest_event_seq = Some(msg.into());
    }
}

impl TelemetryStore for InMemoryTelemetryStore {
    fn backend_name(&self) -> &'static str {
        "in-memory"
    }

    fn schema_version(&self) -> BoxFuture<'_, Result<u32, TelemetryStoreError>> {
        Box::pin(async { Ok(1) })
    }

    fn ingest_events<'a>(
        &'a self,
        events: &'a [LogRecord],
    ) -> BoxFuture<'a, Result<IngestEventsOutcome, TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            let mut accepted = 0usize;
            let mut duplicates = 0usize;
            let mut accepted_event_ids = Vec::new();
            let mut accepted_event_seqs = Vec::new();

            for record in events {
                if !state.event_ids.insert(record.event_id.clone()) {
                    duplicates += 1;
                    continue;
                }
                state.next_seq += 1;
                let seq = state.next_seq;
                state.events.push(StoredTelemetryEvent {
                    seq,
                    record: record.clone(),
                });
                accepted_event_ids.push(record.event_id.clone());
                accepted_event_seqs.push((record.event_id.clone(), seq));
                accepted += 1;
            }

            Ok(IngestEventsOutcome {
                response: IngestResponse {
                    accepted,
                    duplicates,
                    rejected: 0,
                },
                accepted_event_ids,
                accepted_event_seqs,
                projections_applied: false,
                updated_fleet_states: Vec::new(),
            })
        })
    }

    fn ingest_metrics<'a>(
        &'a self,
        metrics: &'a [MetricRecord],
    ) -> BoxFuture<'a, Result<IngestResponse, TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            let mut accepted = 0usize;
            let mut duplicates = 0usize;

            for metric in metrics {
                if !state.metric_ids.insert(metric.event_id.clone()) {
                    duplicates += 1;
                    continue;
                }
                state.metrics.push(metric.clone());
                accepted += 1;
            }

            Ok(IngestResponse {
                accepted,
                duplicates,
                rejected: 0,
            })
        })
    }

    fn upsert_github_timeline_events<'a>(
        &'a self,
        events: &'a [StoredGitHubTimelineEvent],
    ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            if let Some(msg) = state.fail_next_github_timeline_upsert.take() {
                return Err(TelemetryStoreError::Connection(msg));
            }
            let mut inserted = 0usize;
            for ev in events {
                let exists = state.github_events.iter().any(|existing| {
                    existing.repo == ev.repo
                        && existing.entity_type == ev.entity_type
                        && existing.entity_number == ev.entity_number
                        && existing.github_event_id == ev.github_event_id
                });
                if !exists {
                    state.github_events.push(ev.clone());
                    inserted += 1;
                }
            }
            Ok(inserted)
        })
    }

    fn get_fleet_state<'a>(
        &'a self,
        repo: &'a str,
        agent: &'a str,
    ) -> BoxFuture<'a, Result<Option<AgentFleetStateRecord>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            Ok(state
                .fleet_state
                .get(&(repo.to_string(), agent.to_string()))
                .cloned())
        })
    }

    fn upsert_fleet_state<'a>(
        &'a self,
        record: &'a AgentFleetStateRecord,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            let key = (record.repo.clone(), record.agent.clone());
            if let Some(existing) = state.fleet_state.get(&key)
                && record.last_seen_at < existing.last_seen_at
            {
                return Ok(());
            }
            state.fleet_state.insert(key, record.clone());
            Ok(())
        })
    }

    fn list_fleet_agents<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<AgentFleetStateRecord>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let list = state
                .fleet_state
                .values()
                .filter(|r| repo.is_none_or(|target| r.repo == target))
                .filter(|r| agent.is_none_or(|target| r.agent == target))
                .cloned()
                .collect();
            Ok(list)
        })
    }

    fn latest_event_seq(&self) -> BoxFuture<'_, Result<i64, TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            if let Some(msg) = state.fail_next_latest_event_seq.take() {
                return Err(TelemetryStoreError::Query(msg));
            }
            Ok(state.events.iter().map(|e| e.seq).max().unwrap_or(0))
        })
    }

    fn list_events_after_seq<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
        after_seq: i64,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let list = state
                .events
                .iter()
                .filter(|e| e.seq > after_seq)
                .filter(|e| repo.is_none_or(|target| e.record.repo == target))
                .filter(|e| agent.is_none_or(|target| e.record.agent == target))
                .take(limit)
                .cloned()
                .collect();
            Ok(list)
        })
    }

    fn list_agent_events<'a>(
        &'a self,
        query: &'a TimeRangeQuery,
        pagination: &'a PaginationQuery,
    ) -> BoxFuture<'a, Result<EventsPageResponse, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let limit = pagination.limit.unwrap_or(50);
            let after_seq = pagination
                .cursor
                .as_deref()
                .and_then(|c| c.parse::<i64>().ok());
            let mut matched: Vec<StoredTelemetryEvent> = state
                .events
                .iter()
                .filter(|e| after_seq.is_none_or(|seq| e.seq > seq))
                .filter(|e| query.repo.as_deref().is_none_or(|r| e.record.repo == r))
                .filter(|e| query.agent.as_deref().is_none_or(|a| e.record.agent == a))
                .filter(|e| query.from.is_none_or(|from| e.record.ts >= from))
                .filter(|e| query.to.is_none_or(|to| e.record.ts <= to))
                .cloned()
                .collect();
            let has_more = matched.len() > limit;
            matched.truncate(limit);
            let next_cursor = if has_more {
                matched.last().map(|e| e.seq.to_string())
            } else {
                None
            };
            Ok(EventsPageResponse {
                events: matched,
                next_cursor,
            })
        })
    }

    fn get_issue_events<'a>(
        &'a self,
        repo: &'a str,
        issue_trace_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let list = state
                .events
                .iter()
                .filter(|e| {
                    e.record.repo == repo
                        && e.record.issue_trace_id.as_deref() == Some(issue_trace_id)
                })
                .cloned()
                .collect();
            Ok(list)
        })
    }

    fn get_issue_github_timeline<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Vec<StoredGitHubTimelineEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let linked_pr = state
                .lifecycles
                .get(&(repo.to_string(), issue_number))
                .and_then(|lc| lc.pr_number);
            let mut list: Vec<StoredGitHubTimelineEvent> = state
                .github_events
                .iter()
                .filter(|e| {
                    e.repo == repo
                        && ((e.entity_type == "issue" && e.entity_number == issue_number)
                            || (e.entity_type == "pr" && linked_pr == Some(e.entity_number)))
                })
                .cloned()
                .collect();
            list.sort_by_key(|e| e.occurred_at);
            Ok(list)
        })
    }

    fn list_issue_lifecycles<'a>(
        &'a self,
        query: &'a IssuesQuery,
        pagination: &'a PaginationQuery,
    ) -> BoxFuture<'a, Result<IssuesListResponse, TelemetryStoreError>> {
        Box::pin(async move {
            if pagination.limit == Some(0) {
                return Ok(IssuesListResponse::default());
            }
            let cursor = match pagination.cursor.as_deref() {
                Some(raw) => {
                    let parts: Vec<&str> = raw.splitn(3, '|').collect();
                    if parts.len() != 3 {
                        return Err(TelemetryStoreError::Validation(format!(
                            "invalid issue lifecycle cursor: {raw}"
                        )));
                    }
                    let ts = DateTime::parse_from_rfc3339(parts[0])
                        .map_err(|_| {
                            TelemetryStoreError::Validation(format!(
                                "invalid issue lifecycle cursor timestamp: {raw}"
                            ))
                        })?
                        .with_timezone(&Utc);
                    let issue_num = parts[2].parse::<u64>().map_err(|_| {
                        TelemetryStoreError::Validation(format!(
                            "invalid issue lifecycle cursor issue_number: {raw}"
                        ))
                    })?;
                    Some((ts, parts[1].to_string(), issue_num))
                }
                None => None,
            };

            let state = self.inner.lock().unwrap();
            let limit = pagination.limit.unwrap_or(50);
            let role_filter = query.role.unwrap_or_default();
            let statuses = normalize_issue_lifecycle_statuses(&query.statuses);
            let mut matched: Vec<IssueLifecycleSummary> = state
                .lifecycles
                .values()
                .filter(|item| query.range.repo.as_deref().is_none_or(|r| item.repo == r))
                .filter(|item| statuses.is_empty() || statuses.contains(&item.status))
                .filter(|item| {
                    let recency = item.effective_recency_at();
                    query.range.from.is_none_or(|from| recency >= from)
                        && query.range.to.is_none_or(|to| recency <= to)
                })
                .filter(|item| {
                    let Some(agent) = query.range.agent.as_deref() else {
                        return true;
                    };
                    let has_role = |role: AgentIssueRole| {
                        state.participants.contains_key(&(
                            item.repo.clone(),
                            item.issue_number,
                            agent.to_string(),
                            role,
                        ))
                    };
                    let is_owner = item.owner_agent.as_deref() == Some(agent);
                    match role_filter {
                        AgentRoleFilter::Any => {
                            is_owner
                                || has_role(AgentIssueRole::Author)
                                || has_role(AgentIssueRole::Reviewer)
                        }
                        AgentRoleFilter::Author => is_owner || has_role(AgentIssueRole::Author),
                        AgentRoleFilter::Reviewer => has_role(AgentIssueRole::Reviewer),
                    }
                })
                .cloned()
                .collect();

            matched.sort_by(|a, b| {
                b.effective_recency_at()
                    .cmp(&a.effective_recency_at())
                    .then_with(|| a.repo.cmp(&b.repo))
                    .then_with(|| b.issue_number.cmp(&a.issue_number))
            });

            if let Some((cur_ts, cur_repo, cur_issue)) = cursor {
                matched.retain(|item| {
                    let recency = item.effective_recency_at();
                    recency < cur_ts
                        || (recency == cur_ts && item.repo > cur_repo)
                        || (recency == cur_ts
                            && item.repo == cur_repo
                            && item.issue_number < cur_issue)
                });
            }

            let has_more = matched.len() > limit;
            matched.truncate(limit);
            let next_cursor = if has_more {
                matched.last().map(|i| {
                    format!(
                        "{}|{}|{}",
                        i.effective_recency_at().to_rfc3339(),
                        i.repo,
                        i.issue_number
                    )
                })
            } else {
                None
            };
            Ok(IssuesListResponse {
                issues: matched,
                next_cursor,
            })
        })
    }

    fn list_merged_issue_throughput_records<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
        workflow: Option<&'a WorkflowId>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<MergedIssueThroughputRecord>, TelemetryStoreError>> {
        Box::pin(async move {
            if from > to {
                return Err(TelemetryStoreError::Validation(
                    "`from` must not be later than `to`".to_string(),
                ));
            }
            let state = self.inner.lock().unwrap();
            let mut matched: Vec<MergedIssueThroughputRecord> = state
                .lifecycles
                .values()
                .filter(|item| item.status == IssueLifecycleStatus::Merged)
                .filter(|item| repo.is_none_or(|r| item.repo == r))
                .filter(|item| {
                    let recency = item.effective_recency_at();
                    recency >= from && recency <= to
                })
                .filter(|item| {
                    let Some(target_agent) = agent else {
                        return true;
                    };
                    item.owner_agent.as_deref() == Some(target_agent)
                        || state.participants.contains_key(&(
                            item.repo.clone(),
                            item.issue_number,
                            target_agent.to_string(),
                            AgentIssueRole::Author,
                        ))
                })
                .filter(|item| {
                    let Some(wf) = workflow else {
                        return true;
                    };
                    if item.issue_trace_id.is_empty() {
                        return wf.as_str() == DEFAULT_WORKFLOW;
                    }
                    let mut has_any = false;
                    let mut has_match = false;
                    for ev in &state.events {
                        if ev.record.repo == item.repo
                            && ev.record.issue_trace_id.as_deref()
                                == Some(item.issue_trace_id.as_str())
                        {
                            has_any = true;
                            if &ev.record.workflow == wf {
                                has_match = true;
                                break;
                            }
                        }
                    }
                    has_match || (!has_any && wf.as_str() == DEFAULT_WORKFLOW)
                })
                .map(|item| MergedIssueThroughputRecord {
                    repo: item.repo.clone(),
                    issue_number: item.issue_number,
                    issue_trace_id: item.issue_trace_id.clone(),
                    pr_number: item.pr_number,
                    owner_agent: item.owner_agent.clone(),
                    handoff_at: item.handoff_at,
                    merged_by: item.merged_by.clone(),
                    effective_merged_at: item.effective_recency_at(),
                })
                .collect();

            matched.sort_by(|a, b| {
                b.effective_merged_at
                    .cmp(&a.effective_merged_at)
                    .then_with(|| a.repo.cmp(&b.repo))
                    .then_with(|| b.issue_number.cmp(&a.issue_number))
            });
            Ok(matched)
        })
    }

    fn upsert_issue_lifecycle<'a>(
        &'a self,
        summary: &'a IssueLifecycleSummary,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            if let Some(msg) = state.fail_next_lifecycle_upsert.take() {
                return Err(TelemetryStoreError::Connection(msg));
            }
            state.lifecycles.insert(
                (summary.repo.clone(), summary.issue_number),
                summary.clone(),
            );
            Ok(())
        })
    }

    fn delete_issue_lifecycle<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<bool, TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            if let Some(msg) = state.fail_next_lifecycle_delete.take() {
                return Err(TelemetryStoreError::Connection(msg));
            }
            let removed_lifecycle = state
                .lifecycles
                .remove(&(repo.to_string(), issue_number))
                .is_some();
            let before_participants = state.participants.len();
            state
                .participants
                .retain(|(r, n, _, _), _| !(r == repo && *n == issue_number));
            let removed_participants = state.participants.len() < before_participants;
            Ok(removed_lifecycle || removed_participants)
        })
    }

    fn upsert_issue_participants<'a>(
        &'a self,
        participants: &'a [IssueParticipantRecord],
    ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            let mut upserted = 0usize;
            for participant in participants {
                let key = (
                    participant.repo.clone(),
                    participant.issue_number,
                    participant.agent.clone(),
                    participant.role,
                );
                if let Some(existing) = state.participants.get_mut(&key) {
                    if participant.first_seen_at < existing.first_seen_at {
                        existing.first_seen_at = participant.first_seen_at;
                    }
                    if participant.last_seen_at > existing.last_seen_at {
                        existing.last_seen_at = participant.last_seen_at;
                    }
                    if !participant.issue_trace_id.trim().is_empty() {
                        existing.issue_trace_id = participant.issue_trace_id.clone();
                    }
                } else {
                    state.participants.insert(key, participant.clone());
                    upserted += 1;
                }
            }
            Ok(upserted)
        })
    }

    fn list_issue_participants<'a>(
        &'a self,
        query: &'a TimeRangeQuery,
        role: Option<AgentIssueRole>,
    ) -> BoxFuture<'a, Result<Vec<IssueParticipantRecord>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let list = state
                .participants
                .values()
                .filter(|p| query.repo.as_deref().is_none_or(|r| p.repo == r))
                .filter(|p| query.agent.as_deref().is_none_or(|a| p.agent == a))
                .filter(|p| role.is_none_or(|r| p.role == r))
                .filter(|p| query.from.is_none_or(|from| p.last_seen_at >= from))
                .filter(|p| query.to.is_none_or(|to| p.first_seen_at <= to))
                .cloned()
                .collect();
            Ok(list)
        })
    }

    fn insert_execution_baselines<'a>(
        &'a self,
        baselines: &'a [ExecutionBaselineRecord],
    ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            let mut inserted = 0usize;
            for baseline in baselines {
                if state.baseline_event_ids.insert(baseline.event_id.clone()) {
                    state.baselines.push(baseline.clone());
                    inserted += 1;
                }
            }
            Ok(inserted)
        })
    }

    fn query_execution_baselines<'a>(
        &'a self,
        source: Option<BaselineSourceFilter<'a>>,
        query: &'a TimeRangeQuery,
    ) -> BoxFuture<'a, Result<Vec<ExecutionBaselineRecord>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let list = state
                .baselines
                .iter()
                .filter(|b| source.is_none_or(|f| f.matches(&b.source)))
                .filter(|b| query.repo.as_deref().is_none_or(|r| b.repo == r))
                .filter(|b| query.agent.as_deref().is_none_or(|a| b.agent == a))
                .filter(|b| query.from.is_none_or(|from| b.ts >= from))
                .filter(|b| query.to.is_none_or(|to| b.ts <= to))
                .cloned()
                .collect();
            Ok(list)
        })
    }

    fn list_events_by_names<'a>(
        &'a self,
        event_names: &'a [&'a str],
        query: &'a TimeRangeQuery,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            if event_names.is_empty() {
                return Ok(Vec::new());
            }
            let state = self.inner.lock().unwrap();
            let mut list: Vec<StoredTelemetryEvent> = state
                .events
                .iter()
                .filter(|e| event_names.contains(&e.record.event.as_str()))
                .filter(|e| query.repo.as_deref().is_none_or(|r| e.record.repo == r))
                .filter(|e| query.agent.as_deref().is_none_or(|a| e.record.agent == a))
                .filter(|e| query.from.is_none_or(|from| e.record.ts >= from))
                .filter(|e| query.to.is_none_or(|to| e.record.ts <= to))
                .cloned()
                .collect();
            list.sort_by_key(|e| (e.record.ts, e.seq));
            Ok(list)
        })
    }

    fn list_events_for_work_items<'a>(
        &'a self,
        event_names: &'a [&'a str],
        work_items: &'a [EventWorkItemFilter],
        to: Option<DateTime<Utc>>,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            if event_names.is_empty() || work_items.is_empty() {
                return Ok(Vec::new());
            }
            let state = self.inner.lock().unwrap();
            let mut list: Vec<StoredTelemetryEvent> = state
                .events
                .iter()
                .filter(|e| event_names.contains(&e.record.event.as_str()))
                .filter(|e| to.is_none_or(|end| e.record.ts <= end))
                .filter(|e| {
                    work_items.iter().any(|target| match target {
                        EventWorkItemFilter::Pr { repo, pr_number } => {
                            e.record.repo == *repo && e.record.pr_number == Some(*pr_number)
                        }
                        EventWorkItemFilter::IssueTrace {
                            repo,
                            issue_trace_id,
                        } => {
                            e.record.repo == *repo
                                && e.record.issue_trace_id.as_deref()
                                    == Some(issue_trace_id.as_str())
                        }
                        EventWorkItemFilter::Issue { repo, issue_number } => {
                            e.record.repo == *repo && e.record.issue_number == Some(*issue_number)
                        }
                    })
                })
                .cloned()
                .collect();
            list.sort_by_key(|e| (e.record.ts, e.seq));
            Ok(list)
        })
    }

    fn get_issue_lifecycle<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Option<IssueLifecycleSummary>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            Ok(state
                .lifecycles
                .get(&(repo.to_string(), issue_number))
                .cloned())
        })
    }

    fn get_issue_lifecycles_batch<'a>(
        &'a self,
        keys: &'a [IssueLifecycleKey],
    ) -> BoxFuture<'a, Result<IssueLifecycleMap, TelemetryStoreError>> {
        Box::pin(async move {
            if keys.is_empty() {
                return Ok(BTreeMap::new());
            }
            let state = self.inner.lock().unwrap();
            let mut out = BTreeMap::new();
            for key in keys {
                if let Some(summary) = state.lifecycles.get(key) {
                    out.insert(key.clone(), summary.clone());
                }
            }
            Ok(out)
        })
    }

    fn list_known_repos(&self) -> BoxFuture<'_, Result<Vec<String>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let mut repos = std::collections::BTreeSet::new();
            for (repo, _) in state.fleet_state.keys() {
                if !repo.trim().is_empty() {
                    repos.insert(repo.clone());
                }
            }
            for (repo, _) in state.lifecycles.keys() {
                if !repo.trim().is_empty() {
                    repos.insert(repo.clone());
                }
            }
            for ev in &state.events {
                if !ev.record.repo.trim().is_empty() {
                    repos.insert(ev.record.repo.clone());
                }
            }
            Ok(repos.into_iter().collect())
        })
    }
}

pub(crate) fn dt(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .with_timezone(&Utc)
}

pub(crate) fn sample_log_record(event_id: &str, event: &str, ts: DateTime<Utc>) -> LogRecord {
    let corr = CorrelationContext {
        agent: "octo-agent-alejandro[bot]".to_string(),
        repo: "octo/demo".to_string(),
        run_id: "run-1".to_string(),
        stage: Some(Stage::Implementation.into()),
        issue_number: Some(44),
        ..Default::default()
    };
    let mut rec = LogRecord::new(LogLevel::Info, event, &corr, ts, Map::new());
    rec.event_id = event_id.to_string();
    rec
}

pub(crate) fn sample_metric(
    event_id: &str,
    value: f64,
    labels: BTreeMap<String, String>,
    ts: DateTime<Utc>,
) -> MetricRecord {
    MetricRecord {
        telemetry_schema_version: TELEMETRY_SCHEMA_VERSION,
        event_id: event_id.to_string(),
        ts,
        name: "fabrica.stage.duration_ms".to_string(),
        kind: MetricKind::Histogram,
        value,
        labels,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn sample_heartbeat_event(
    event_id: &str,
    repo: &str,
    agent: &str,
    run_id: &str,
    runner_state: RunnerState,
    stage: Option<Stage>,
    stage_started_at: Option<DateTime<Utc>>,
    heartbeat_interval_seconds: u64,
    ts: DateTime<Utc>,
) -> LogRecord {
    let corr = CorrelationContext {
        agent: agent.to_string(),
        repo: repo.to_string(),
        run_id: run_id.to_string(),
        stage: stage.map(Into::into),
        issue_number: Some(44),
        ..Default::default()
    };
    let payload = RunnerHeartbeatFields {
        state: runner_state,
        runner_version: "0.1.0".to_string(),
        host_profile: HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        },
        stage_started_at,
        model: Some("gemini-4-neon".to_string()),
        active_issue_count: u32::from(runner_state == RunnerState::Active),
        polling_interval_seconds: 60,
        heartbeat_interval_seconds,
        max_active_backlog_items: Some(3),
        last_error: None,
    };
    let mut rec = LogRecord::new(
        LogLevel::Info,
        events::RUNNER_HEARTBEAT,
        &corr,
        ts,
        fields_from_serialize(&payload),
    );
    rec.event_id = event_id.to_string();
    rec
}

pub(crate) fn sample_stopped_event(
    event_id: &str,
    repo: &str,
    agent: &str,
    run_id: &str,
    ts: DateTime<Utc>,
) -> LogRecord {
    let corr = CorrelationContext {
        agent: agent.to_string(),
        repo: repo.to_string(),
        run_id: run_id.to_string(),
        ..Default::default()
    };
    let payload = RunnerStoppedFields {
        reason: RunnerStopReason::Signal,
        exit_code: 0,
        uptime_ms: 120_000,
    };
    let mut rec = LogRecord::new(
        LogLevel::Info,
        events::RUNNER_STOPPED,
        &corr,
        ts,
        fields_from_serialize(&payload),
    );
    rec.event_id = event_id.to_string();
    rec
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn sample_command_event(
    event_id: &str,
    repo: &str,
    command_fingerprint: &str,
    cache_state: &str,
    host_profile: &HostProfile,
    branch_context: &str,
    duration_ms: u64,
    exit_code: i32,
    ts: DateTime<Utc>,
) -> LogRecord {
    let corr = CorrelationContext {
        agent: "octo-agent-alejandro[bot]".to_string(),
        repo: repo.to_string(),
        run_id: "run-1".to_string(),
        stage: Some(Stage::Implementation.into()),
        pr_number: Some(10),
        head_sha: Some("abc123".to_string()),
        ..Default::default()
    };
    let mut fields = Map::new();
    fields.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
    fields.insert("category".to_string(), json!("test"));
    fields.insert(
        "command_fingerprint".to_string(),
        json!(command_fingerprint),
    );
    fields.insert("cache_state".to_string(), json!(cache_state));
    fields.insert("host_profile".to_string(), json!(host_profile));
    fields.insert("branch_context".to_string(), json!(branch_context));
    fields.insert("exit_code".to_string(), json!(exit_code));
    fields.insert("passed".to_string(), json!(exit_code == 0));
    fields.insert(event_fields::DURATION_MS.to_string(), json!(duration_ms));

    let mut rec = LogRecord::new(LogLevel::Info, events::COMMAND_COMPLETED, &corr, ts, fields);
    rec.event_id = event_id.to_string();
    rec
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn sample_ci_check_event(
    event_id: &str,
    repo: &str,
    check_name: &str,
    runner_label: &str,
    branch_context: &str,
    conclusion: &str,
    duration_ms: u64,
    ts: DateTime<Utc>,
) -> LogRecord {
    let corr = CorrelationContext {
        agent: "octo-agent-alejandro[bot]".to_string(),
        repo: repo.to_string(),
        run_id: "run-1".to_string(),
        stage: Some(Stage::CiFix.into()),
        pr_number: Some(10),
        head_sha: Some("abc123".to_string()),
        ..Default::default()
    };
    let mut fields = Map::new();
    fields.insert("check_name".to_string(), json!(check_name));
    fields.insert("runner_label".to_string(), json!(runner_label));
    fields.insert("branch_context".to_string(), json!(branch_context));
    fields.insert("conclusion".to_string(), json!(conclusion));
    fields.insert(event_fields::DURATION_MS.to_string(), json!(duration_ms));

    let mut rec = LogRecord::new(
        LogLevel::Info,
        events::CI_CHECK_COMPLETED,
        &corr,
        ts,
        fields,
    );
    rec.event_id = event_id.to_string();
    rec
}

pub(crate) fn sample_ci_run_event(
    event_id: &str,
    repo: &str,
    branch_context: &str,
    outcome: &str,
    wait_ms: u64,
    ts: DateTime<Utc>,
) -> LogRecord {
    let corr = CorrelationContext {
        agent: "octo-agent-alejandro[bot]".to_string(),
        repo: repo.to_string(),
        run_id: "run-1".to_string(),
        stage: Some(Stage::CiFix.into()),
        pr_number: Some(10),
        head_sha: Some("abc123".to_string()),
        ..Default::default()
    };
    let mut fields = Map::new();
    fields.insert("branch_context".to_string(), json!(branch_context));
    fields.insert("outcome".to_string(), json!(outcome));
    fields.insert(event_fields::WAIT_MS.to_string(), json!(wait_ms));

    let mut rec = LogRecord::new(LogLevel::Info, events::CI_RUN_COMPLETED, &corr, ts, fields);
    rec.event_id = event_id.to_string();
    rec
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabrica_core::telemetry::WorkflowId;
    use fabrica_core::telemetry_api::IssueLifecycleStatus;

    #[tokio::test]
    async fn in_memory_store_supports_filtered_events_lifecycle_lookup_and_known_repos() {
        let store = InMemoryTelemetryStore::new();
        let t0 = dt("2026-12-12T10:00:00Z");
        let t1 = dt("2026-12-12T10:01:00Z");
        let t2 = dt("2026-12-12T10:02:00Z");

        let mut ev_late = sample_log_record("ev-late", events::PR_MERGED, t2);
        ev_late.repo = "octo/alpha".to_string();
        let mut ev_early = sample_log_record("ev-early", events::PR_MERGED, t0);
        ev_early.repo = "octo/alpha".to_string();
        let mut ev_hb = sample_log_record("ev-hb", events::RUNNER_HEARTBEAT, t1);
        ev_hb.repo = "octo/beta".to_string();
        store
            .ingest_events(&[ev_late, ev_early, ev_hb])
            .await
            .unwrap();

        let empty = store
            .list_events_by_names(&[], &TimeRangeQuery::default())
            .await
            .unwrap();
        assert_eq!(empty, Vec::new());

        let merged = store
            .list_events_by_names(&[events::PR_MERGED], &TimeRangeQuery::default())
            .await
            .unwrap();
        let ids: Vec<&str> = merged.iter().map(|e| e.record.event_id.as_str()).collect();
        assert_eq!(ids, vec!["ev-early", "ev-late"]);

        let summary = IssueLifecycleSummary {
            repo: "octo/gamma".to_string(),
            issue_number: 7,
            issue_trace_id: "trace-7".to_string(),
            status: IssueLifecycleStatus::Open,
            owner_agent: None,
            pr_number: None,
            issue_created_at: Some(t0),
            triage_completed_at: None,
            first_claimed_at: None,
            pr_opened_at: None,
            handoff_at: None,
            merged_at: None,
            closed_at: None,
            merged_by: None,
            lead_time_ms: None,
            cycle_time_ms: None,
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: 0,
            active_agent_execution_ms: 0,
            remote_ci_wait_ms: 0,
            peer_review_queue_wait_ms: 0,
            human_wait_ms: 0,
            unattributed_gap_ms: 0,
            rework_ms: 0,
            rework_active_agent_execution_ms: 0,
            rework_remote_ci_wait_ms: 0,
            rework_peer_review_queue_wait_ms: 0,
            rework_rounds: 0,
            review_rounds: 0,
            escalation_count: 0,
            total_ai_credits: 0.0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            updated_at: t1,
        };
        store.upsert_issue_lifecycle(&summary).await.unwrap();
        assert_eq!(
            store.get_issue_lifecycle("octo/gamma", 7).await.unwrap(),
            Some(summary)
        );
        assert!(
            store
                .get_issue_lifecycle("octo/gamma", 99)
                .await
                .unwrap()
                .is_none()
        );

        let fleet = AgentFleetStateRecord {
            repo: "octo/delta".to_string(),
            agent: "octo-agent-beatriz[bot]".to_string(),
            run_id: "run-2".to_string(),
            runner_version: "0.1.0".to_string(),
            host_profile: HostProfile {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                cpu_count: 4,
                containerized: true,
            },
            reported_state: RunnerState::Idle,
            workflow: WorkflowId::default(),
            stage: None,
            stage_started_at: None,
            issue_number: None,
            issue_trace_id: None,
            pr_number: None,
            model: None,
            active_issue_count: 0,
            polling_interval_seconds: 60,
            heartbeat_interval_seconds: 30,
            max_active_backlog_items: None,
            last_error: None,
            last_seen_at: t2,
            stopped_at: None,
        };
        store.upsert_fleet_state(&fleet).await.unwrap();

        assert_eq!(
            store.list_known_repos().await.unwrap(),
            vec![
                "octo/alpha".to_string(),
                "octo/beta".to_string(),
                "octo/delta".to_string(),
                "octo/gamma".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn list_issue_lifecycles_orders_filters_and_paginates_by_effective_recency() {
        let store = InMemoryTelemetryStore::new();
        let t1 = DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t2 = DateTime::parse_from_rfc3339("2026-12-02T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t3 = DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t4 = DateTime::parse_from_rfc3339("2026-12-04T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let bumped_now = DateTime::parse_from_rfc3339("2026-12-13T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let make = |num: u64,
                    status: IssueLifecycleStatus,
                    merged_at: Option<DateTime<Utc>>,
                    closed_at: Option<DateTime<Utc>>,
                    updated_at: DateTime<Utc>| IssueLifecycleSummary {
            repo: "octo/demo".to_string(),
            issue_number: num,
            issue_trace_id: format!("trace-{num}"),
            status,
            owner_agent: None,
            pr_number: None,
            issue_created_at: Some(t1),
            triage_completed_at: None,
            first_claimed_at: None,
            pr_opened_at: None,
            handoff_at: None,
            merged_at,
            closed_at,
            merged_by: None,
            lead_time_ms: None,
            cycle_time_ms: None,
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: 0,
            active_agent_execution_ms: 0,
            remote_ci_wait_ms: 0,
            peer_review_queue_wait_ms: 0,
            human_wait_ms: 0,
            unattributed_gap_ms: 0,
            rework_ms: 0,
            rework_active_agent_execution_ms: 0,
            rework_remote_ci_wait_ms: 0,
            rework_peer_review_queue_wait_ms: 0,
            rework_rounds: 0,
            review_rounds: 0,
            escalation_count: 0,
            total_ai_credits: 0.0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            updated_at,
        };

        for item in [
            make(
                1,
                IssueLifecycleStatus::Merged,
                Some(t1),
                Some(t1),
                bumped_now,
            ),
            make(2, IssueLifecycleStatus::Closed, None, Some(t2), bumped_now),
            make(3, IssueLifecycleStatus::InProgress, None, None, t3),
            make(4, IssueLifecycleStatus::Merged, Some(t4), Some(t4), t4),
        ] {
            store.upsert_issue_lifecycle(&item).await.unwrap();
        }

        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let page = store
                .list_issue_lifecycles(
                    &IssuesQuery::default(),
                    &PaginationQuery {
                        limit: Some(1),
                        cursor,
                    },
                )
                .await
                .unwrap();
            seen.extend(page.issues.into_iter().map(|i| i.issue_number));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen, vec![4, 3, 2, 1]);

        let windowed = store
            .list_issue_lifecycles(
                &IssuesQuery {
                    range: TimeRangeQuery {
                        from: Some(t2),
                        to: Some(t3),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                &PaginationQuery::default(),
            )
            .await
            .unwrap();
        let windowed_nums: Vec<u64> = windowed
            .issues
            .into_iter()
            .map(|i| i.issue_number)
            .collect();
        assert_eq!(windowed_nums, vec![3, 2]);
    }
}
