use chrono::{DateTime, Utc};
use fabrica_core::telemetry::{event_fields, events};
use fabrica_core::telemetry_api::{
    AgentActivityResponse, AgentActivityTotals, AgentIssueRole, AgentIssueWorkItem,
    AgentRepoActivitySummary, AgentRosterSummary, AgentsSummaryResponse, FleetAgentStatus,
    FleetAgentView, IssueLifecycleStatus, PaginationQuery, TelemetryStore, TelemetryStoreError,
    TimeRangeQuery, aggregate_fleet_status, compute_fleet_liveness,
};
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const ROSTER_EVENT_NAMES: &[&str] = &[
    events::COPILOT_COMPLETED,
    events::REVIEW_SUBMITTED,
    events::ESCALATION_TRIGGERED,
    events::PR_MERGED,
];

const ACTIVITY_EVENT_NAMES: &[&str] = &[
    events::COPILOT_COMPLETED,
    events::COMMAND_COMPLETED,
    events::REVIEW_SUBMITTED,
    events::ESCALATION_TRIGGERED,
    events::PR_MERGED,
];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum MergedPrKey {
    Issue(String, u64),
    Pr(String, u64),
    Event(String),
}

#[derive(Default)]
struct RosterAccumulator {
    statuses: Vec<FleetAgentStatus>,
    repos: BTreeSet<String>,
    active_issue_count: u32,
    authored_issues: BTreeSet<(String, u64)>,
    merged_prs: BTreeSet<MergedPrKey>,
    reviews_submitted: u64,
    escalations: u64,
    total_ai_credits: f64,
    last_seen_at: Option<DateTime<Utc>>,
}

impl RosterAccumulator {
    fn observe_seen(&mut self, ts: DateTime<Utc>) {
        self.last_seen_at = Some(match self.last_seen_at {
            Some(existing) if existing >= ts => existing,
            _ => ts,
        });
    }
}

#[derive(Default)]
struct RepoActivityAccumulator {
    authored_issues: BTreeSet<u64>,
    merged_prs: BTreeSet<MergedPrKey>,
    reviews_submitted: u64,
    escalations: u64,
    active_execution_ms: u64,
    total_ai_credits: f64,
    total_input_tokens: u64,
    total_output_tokens: u64,
    last_seen_at: Option<DateTime<Utc>>,
}

impl RepoActivityAccumulator {
    fn observe_seen(&mut self, ts: DateTime<Utc>) {
        self.last_seen_at = Some(match self.last_seen_at {
            Some(existing) if existing >= ts => existing,
            _ => ts,
        });
    }
}

struct ParticipatedIssueAccumulator {
    issue_trace_id: String,
    roles: BTreeSet<AgentIssueRole>,
    last_seen_at: DateTime<Utc>,
}

/// Analytical query service for `GET /v1/agents` and `GET /v1/agents/{agent}/activity`
/// programmed strictly against [`TelemetryStore`] read primitives.
pub struct AgentAnalyticsService<S: TelemetryStore + ?Sized> {
    store: Arc<S>,
}

impl<S: TelemetryStore + ?Sized> AgentAnalyticsService<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self { store }
    }

    /// Returns the cross-repo (when `query.repo` is `None`) or single-repo agent roster
    /// grouped by unique agent identity with rolled-up liveness and activity totals.
    pub async fn list_agents(
        &self,
        query: &TimeRangeQuery,
        now: DateTime<Utc>,
    ) -> Result<AgentsSummaryResponse, TelemetryStoreError> {
        let repo = normalize_filter(query.repo.as_deref());
        let effective_query = TimeRangeQuery {
            repo: repo.map(ToString::to_string),
            agent: None,
            from: query.from,
            to: query.to,
        };

        let fleet_states = self.store.list_fleet_agents(repo, None).await?;
        let participants = self
            .store
            .list_issue_participants(&effective_query, None)
            .await?;
        let events = self
            .store
            .list_events_by_names(ROSTER_EVENT_NAMES, &effective_query)
            .await?;

        let mut agents: BTreeMap<String, RosterAccumulator> = BTreeMap::new();

        for state in fleet_states {
            if state.agent.trim().is_empty() {
                continue;
            }
            let status = compute_fleet_liveness(&state, now);
            let acc = agents.entry(state.agent.clone()).or_default();
            acc.statuses.push(status);
            if !state.repo.trim().is_empty() {
                acc.repos.insert(state.repo.clone());
            }
            if status != FleetAgentStatus::Offline {
                acc.active_issue_count = acc
                    .active_issue_count
                    .saturating_add(state.active_issue_count);
            }
            acc.observe_seen(state.last_seen_at);
        }

        for participant in participants {
            if participant.agent.trim().is_empty() {
                continue;
            }
            let acc = agents.entry(participant.agent.clone()).or_default();
            if !participant.repo.trim().is_empty() {
                acc.repos.insert(participant.repo.clone());
            }
            acc.observe_seen(participant.last_seen_at);
            if participant.role == AgentIssueRole::Author {
                acc.authored_issues
                    .insert((participant.repo, participant.issue_number));
            }
        }

        for stored in events {
            let rec = &stored.record;
            if rec.agent.trim().is_empty() {
                continue;
            }
            let acc = agents.entry(rec.agent.clone()).or_default();
            if !rec.repo.trim().is_empty() {
                acc.repos.insert(rec.repo.clone());
            }
            acc.observe_seen(rec.ts);
            match rec.event.as_str() {
                events::COPILOT_COMPLETED => {
                    acc.total_ai_credits += extract_ai_credits(&rec.fields);
                }
                events::REVIEW_SUBMITTED => {
                    acc.reviews_submitted = acc.reviews_submitted.saturating_add(1);
                }
                events::ESCALATION_TRIGGERED => {
                    acc.escalations = acc.escalations.saturating_add(1);
                }
                events::PR_MERGED => {
                    acc.merged_prs.insert(merged_pr_key(
                        &rec.repo,
                        rec.issue_number,
                        rec.pr_number,
                        &rec.event_id,
                    ));
                }
                _ => {}
            }
        }

        // Reconciled human-merged PRs emit `pr.merged_reconciled` under the reconciler identity
        // rather than the author agent, so check `issue_lifecycles` for authored issues not
        // already counted via a direct `pr.merged` event in a single batched store query.
        let candidate_keys: BTreeSet<(String, u64)> = agents
            .values()
            .flat_map(|acc| {
                acc.authored_issues
                    .iter()
                    .filter(|(r, n)| !acc.merged_prs.contains(&MergedPrKey::Issue(r.clone(), *n)))
                    .cloned()
            })
            .collect();

        if !candidate_keys.is_empty() {
            let keys: Vec<(String, u64)> = candidate_keys.into_iter().collect();
            let lifecycles = self.store.get_issue_lifecycles_batch(&keys).await?;
            for acc in agents.values_mut() {
                let reconciled_merges: Vec<(String, u64)> = acc
                    .authored_issues
                    .iter()
                    .filter(|(r, n)| !acc.merged_prs.contains(&MergedPrKey::Issue(r.clone(), *n)))
                    .filter(|key| {
                        lifecycles.get(*key).is_some_and(|lc| {
                            lc.status == IssueLifecycleStatus::Merged
                                && timestamp_in_range(
                                    lc.merged_at,
                                    effective_query.from,
                                    effective_query.to,
                                )
                        })
                    })
                    .cloned()
                    .collect();
                for (issue_repo, issue_number) in reconciled_merges {
                    acc.merged_prs
                        .insert(MergedPrKey::Issue(issue_repo, issue_number));
                }
            }
        }

        let summaries = agents
            .into_iter()
            .filter_map(|(agent, acc)| {
                let last_seen_at = acc.last_seen_at?;
                Some(AgentRosterSummary {
                    agent,
                    overall_status: aggregate_fleet_status(&acc.statuses),
                    repos: acc.repos.into_iter().collect(),
                    active_issue_count: acc.active_issue_count,
                    authored_issues: acc.authored_issues.len() as u64,
                    merged_prs: acc.merged_prs.len() as u64,
                    reviews_submitted: acc.reviews_submitted,
                    escalations: acc.escalations,
                    total_ai_credits: acc.total_ai_credits,
                    last_seen_at,
                })
            })
            .collect();

        Ok(AgentsSummaryResponse { agents: summaries })
    }

    /// Returns the cross-repo (or single-repo) activity drill-down for a single `agent`.
    pub async fn get_agent_activity(
        &self,
        agent: &str,
        query: &TimeRangeQuery,
        pagination: &PaginationQuery,
        now: DateTime<Utc>,
    ) -> Result<AgentActivityResponse, TelemetryStoreError> {
        let agent = agent.trim();
        if agent.is_empty() {
            return Err(TelemetryStoreError::Validation(
                "agent identifier must not be empty".to_string(),
            ));
        }

        let repo = normalize_filter(query.repo.as_deref());
        let effective_query = TimeRangeQuery {
            repo: repo.map(ToString::to_string),
            agent: Some(agent.to_string()),
            from: query.from,
            to: query.to,
        };

        let mut raw_fleet_states = self.store.list_fleet_agents(repo, Some(agent)).await?;
        raw_fleet_states.sort_by(|a, b| a.repo.cmp(&b.repo));
        let fleet_states: Vec<FleetAgentView> = raw_fleet_states
            .iter()
            .map(|state| FleetAgentView::from_state(state, now))
            .collect();
        let statuses: Vec<FleetAgentStatus> = fleet_states.iter().map(|s| s.status).collect();
        let overall_status = aggregate_fleet_status(&statuses);

        let participants = self
            .store
            .list_issue_participants(&effective_query, None)
            .await?;
        let activity_events = self
            .store
            .list_events_by_names(ACTIVITY_EVENT_NAMES, &effective_query)
            .await?;
        let events_page = self
            .store
            .list_agent_events(&effective_query, pagination)
            .await?;

        let mut repo_map: BTreeMap<String, RepoActivityAccumulator> = BTreeMap::new();
        for view in &fleet_states {
            if !view.repo.trim().is_empty() {
                repo_map
                    .entry(view.repo.clone())
                    .or_default()
                    .observe_seen(view.last_seen_at);
            }
        }

        let mut participated_issues: BTreeMap<(String, u64), ParticipatedIssueAccumulator> =
            BTreeMap::new();
        for participant in participants {
            if !participant.repo.trim().is_empty() {
                let repo_acc = repo_map.entry(participant.repo.clone()).or_default();
                repo_acc.observe_seen(participant.last_seen_at);
                if participant.role == AgentIssueRole::Author {
                    repo_acc.authored_issues.insert(participant.issue_number);
                }
            }

            let key = (participant.repo, participant.issue_number);
            participated_issues
                .entry(key)
                .and_modify(|existing| {
                    existing.roles.insert(participant.role);
                    if participant.last_seen_at > existing.last_seen_at {
                        existing.last_seen_at = participant.last_seen_at;
                    }
                    if existing.issue_trace_id.trim().is_empty()
                        && !participant.issue_trace_id.trim().is_empty()
                    {
                        existing
                            .issue_trace_id
                            .clone_from(&participant.issue_trace_id);
                    }
                })
                .or_insert_with(|| {
                    let mut roles = BTreeSet::new();
                    roles.insert(participant.role);
                    ParticipatedIssueAccumulator {
                        issue_trace_id: participant.issue_trace_id,
                        roles,
                        last_seen_at: participant.last_seen_at,
                    }
                });
        }

        let mut direct_merged_issues: BTreeSet<(String, u64)> = BTreeSet::new();
        let mut fallback_pr_numbers: BTreeMap<(String, u64), u64> = BTreeMap::new();

        for stored in activity_events {
            let rec = &stored.record;
            if let (Some(issue_number), Some(pr_number)) = (rec.issue_number, rec.pr_number) {
                fallback_pr_numbers.insert((rec.repo.clone(), issue_number), pr_number);
            }
            if rec.repo.trim().is_empty() {
                continue;
            }
            let repo_acc = repo_map.entry(rec.repo.clone()).or_default();
            repo_acc.observe_seen(rec.ts);
            match rec.event.as_str() {
                events::COPILOT_COMPLETED => {
                    repo_acc.total_ai_credits += extract_ai_credits(&rec.fields);
                    if let Some(inp) = rec.fields.get("input_tokens").and_then(Value::as_u64) {
                        repo_acc.total_input_tokens =
                            repo_acc.total_input_tokens.saturating_add(inp);
                    }
                    if let Some(out) = rec.fields.get("output_tokens").and_then(Value::as_u64) {
                        repo_acc.total_output_tokens =
                            repo_acc.total_output_tokens.saturating_add(out);
                    }
                    if let Some(dur) = rec
                        .fields
                        .get(event_fields::DURATION_MS)
                        .and_then(Value::as_u64)
                    {
                        repo_acc.active_execution_ms =
                            repo_acc.active_execution_ms.saturating_add(dur);
                    }
                }
                events::COMMAND_COMPLETED => {
                    let source = rec
                        .fields
                        .get(event_fields::SOURCE)
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if source == "runner_gate"
                        && let Some(dur) = rec
                            .fields
                            .get(event_fields::DURATION_MS)
                            .and_then(Value::as_u64)
                    {
                        repo_acc.active_execution_ms =
                            repo_acc.active_execution_ms.saturating_add(dur);
                    }
                }
                events::REVIEW_SUBMITTED => {
                    repo_acc.reviews_submitted = repo_acc.reviews_submitted.saturating_add(1);
                }
                events::ESCALATION_TRIGGERED => {
                    repo_acc.escalations = repo_acc.escalations.saturating_add(1);
                }
                events::PR_MERGED => {
                    if let Some(issue_number) = rec.issue_number {
                        direct_merged_issues.insert((rec.repo.clone(), issue_number));
                    }
                    repo_acc.merged_prs.insert(merged_pr_key(
                        &rec.repo,
                        rec.issue_number,
                        rec.pr_number,
                        &rec.event_id,
                    ));
                }
                _ => {}
            }
        }

        let mut lifecycles = if participated_issues.is_empty() {
            BTreeMap::new()
        } else {
            let keys: Vec<(String, u64)> = participated_issues.keys().cloned().collect();
            self.store.get_issue_lifecycles_batch(&keys).await?
        };

        let mut recent_issues = Vec::with_capacity(participated_issues.len());
        for ((issue_repo, issue_number), acc) in participated_issues {
            let lifecycle = lifecycles.remove(&(issue_repo.clone(), issue_number));
            let is_author = acc.roles.contains(&AgentIssueRole::Author);
            if is_author
                && let Some(lc) = lifecycle.as_ref()
                && lc.status == IssueLifecycleStatus::Merged
                && timestamp_in_range(lc.merged_at, effective_query.from, effective_query.to)
            {
                repo_map
                    .entry(issue_repo.clone())
                    .or_default()
                    .merged_prs
                    .insert(MergedPrKey::Issue(issue_repo.clone(), issue_number));
            }

            let issue_trace_id = lifecycle
                .as_ref()
                .map(|lc| lc.issue_trace_id.clone())
                .unwrap_or(acc.issue_trace_id);
            let status = lifecycle.as_ref().map_or_else(
                || {
                    if direct_merged_issues.contains(&(issue_repo.clone(), issue_number)) {
                        IssueLifecycleStatus::Merged
                    } else {
                        IssueLifecycleStatus::InProgress
                    }
                },
                |lc| lc.status,
            );
            let pr_number = lifecycle.as_ref().and_then(|lc| lc.pr_number).or_else(|| {
                fallback_pr_numbers
                    .get(&(issue_repo.clone(), issue_number))
                    .copied()
            });
            let updated_at = lifecycle
                .as_ref()
                .map_or(acc.last_seen_at, |lc| lc.updated_at);

            recent_issues.push(AgentIssueWorkItem {
                repo: issue_repo,
                issue_number,
                issue_trace_id,
                roles: acc.roles.into_iter().collect(),
                status,
                pr_number,
                updated_at,
            });
        }

        recent_issues.sort_by(|a, b| {
            (
                Reverse(a.updated_at),
                a.repo.as_str(),
                Reverse(a.issue_number),
            )
                .cmp(&(
                    Reverse(b.updated_at),
                    b.repo.as_str(),
                    Reverse(b.issue_number),
                ))
        });

        let mut totals = AgentActivityTotals::default();
        let repos: Vec<AgentRepoActivitySummary> = repo_map
            .into_iter()
            .map(|(repo_name, acc)| {
                let summary = AgentRepoActivitySummary {
                    repo: repo_name,
                    authored_issues: acc.authored_issues.len() as u64,
                    merged_prs: acc.merged_prs.len() as u64,
                    reviews_submitted: acc.reviews_submitted,
                    escalations: acc.escalations,
                    active_execution_ms: acc.active_execution_ms,
                    total_ai_credits: acc.total_ai_credits,
                    total_input_tokens: acc.total_input_tokens,
                    total_output_tokens: acc.total_output_tokens,
                    last_seen_at: acc.last_seen_at,
                };
                totals.authored_issues = totals
                    .authored_issues
                    .saturating_add(summary.authored_issues);
                totals.merged_prs = totals.merged_prs.saturating_add(summary.merged_prs);
                totals.reviews_submitted = totals
                    .reviews_submitted
                    .saturating_add(summary.reviews_submitted);
                totals.escalations = totals.escalations.saturating_add(summary.escalations);
                totals.active_execution_ms = totals
                    .active_execution_ms
                    .saturating_add(summary.active_execution_ms);
                totals.total_ai_credits += summary.total_ai_credits;
                totals.total_input_tokens = totals
                    .total_input_tokens
                    .saturating_add(summary.total_input_tokens);
                totals.total_output_tokens = totals
                    .total_output_tokens
                    .saturating_add(summary.total_output_tokens);
                summary
            })
            .collect();

        Ok(AgentActivityResponse {
            agent: agent.to_string(),
            overall_status,
            fleet_states,
            repos,
            totals,
            recent_issues,
            recent_events: events_page.events,
            next_cursor: events_page.next_cursor,
        })
    }
}

fn normalize_filter(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

fn extract_ai_credits(fields: &serde_json::Map<String, Value>) -> f64 {
    fields
        .get("ai_credits")
        .or_else(|| fields.get("credits"))
        .and_then(Value::as_f64)
        .filter(|credits| credits.is_finite() && *credits >= 0.0)
        .unwrap_or(0.0)
}

fn merged_pr_key(
    repo: &str,
    issue_number: Option<u64>,
    pr_number: Option<u64>,
    event_id: &str,
) -> MergedPrKey {
    if let Some(issue) = issue_number {
        MergedPrKey::Issue(repo.to_string(), issue)
    } else if let Some(pr) = pr_number {
        MergedPrKey::Pr(repo.to_string(), pr)
    } else {
        MergedPrKey::Event(event_id.to_string())
    }
}

fn timestamp_in_range(
    ts: Option<DateTime<Utc>>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
) -> bool {
    if from.is_none() && to.is_none() {
        return true;
    }
    let Some(t) = ts else {
        return true;
    };
    from.is_none_or(|f| t >= f) && to.is_none_or(|end| t <= end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingestion::TelemetryIngestionService;
    use crate::test_support::{
        InMemoryTelemetryStore, dt, sample_heartbeat_event, sample_stopped_event,
    };
    use chrono::Duration as ChronoDuration;
    use fabrica_core::config::LogLevel;
    use fabrica_core::stage::{Stage, StageId};
    use fabrica_core::telemetry::{
        CorrelationContext, LogRecord, MetricRecord, RunnerState, compute_issue_trace_id,
    };
    use fabrica_core::telemetry_api::{
        AgentFleetStateRecord, BoxFuture, EventWorkItemFilter, EventsPageResponse,
        ExecutionBaselineRecord, IngestEventsOutcome, IngestEventsRequest, IngestResponse,
        IssueLifecycleKey, IssueLifecycleMap, IssueLifecycleSummary, IssueParticipantRecord,
        IssuesListResponse, IssuesQuery, StoredGitHubTimelineEvent, StoredTelemetryEvent,
    };
    use serde_json::{Map, json};
    use std::sync::Mutex;

    struct RecordingLifecycleStore {
        inner: Arc<InMemoryTelemetryStore>,
        single_lookups: Mutex<Vec<(String, u64)>>,
        batch_lookups: Mutex<Vec<Vec<(String, u64)>>>,
    }

    impl RecordingLifecycleStore {
        fn new(inner: Arc<InMemoryTelemetryStore>) -> Self {
            Self {
                inner,
                single_lookups: Mutex::new(Vec::new()),
                batch_lookups: Mutex::new(Vec::new()),
            }
        }

        fn reset_counts(&self) {
            self.single_lookups.lock().unwrap().clear();
            self.batch_lookups.lock().unwrap().clear();
        }

        fn single_lookup_count(&self) -> usize {
            self.single_lookups.lock().unwrap().len()
        }

        fn batch_lookups(&self) -> Vec<Vec<(String, u64)>> {
            self.batch_lookups.lock().unwrap().clone()
        }
    }

    impl TelemetryStore for RecordingLifecycleStore {
        fn backend_name(&self) -> &'static str {
            self.inner.backend_name()
        }

        fn schema_version(&self) -> BoxFuture<'_, Result<u32, TelemetryStoreError>> {
            self.inner.schema_version()
        }

        fn ingest_events<'a>(
            &'a self,
            events: &'a [LogRecord],
        ) -> BoxFuture<'a, Result<IngestEventsOutcome, TelemetryStoreError>> {
            self.inner.ingest_events(events)
        }

        fn ingest_metrics<'a>(
            &'a self,
            metrics: &'a [MetricRecord],
        ) -> BoxFuture<'a, Result<IngestResponse, TelemetryStoreError>> {
            self.inner.ingest_metrics(metrics)
        }

        fn upsert_github_timeline_events<'a>(
            &'a self,
            events: &'a [StoredGitHubTimelineEvent],
        ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
            self.inner.upsert_github_timeline_events(events)
        }

        fn get_fleet_state<'a>(
            &'a self,
            repo: &'a str,
            agent: &'a str,
        ) -> BoxFuture<'a, Result<Option<AgentFleetStateRecord>, TelemetryStoreError>> {
            self.inner.get_fleet_state(repo, agent)
        }

        fn upsert_fleet_state<'a>(
            &'a self,
            state: &'a AgentFleetStateRecord,
        ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
            self.inner.upsert_fleet_state(state)
        }

        fn list_fleet_agents<'a>(
            &'a self,
            repo: Option<&'a str>,
            agent: Option<&'a str>,
        ) -> BoxFuture<'a, Result<Vec<AgentFleetStateRecord>, TelemetryStoreError>> {
            self.inner.list_fleet_agents(repo, agent)
        }

        fn latest_event_seq(&self) -> BoxFuture<'_, Result<i64, TelemetryStoreError>> {
            self.inner.latest_event_seq()
        }

        fn list_events_after_seq<'a>(
            &'a self,
            repo: Option<&'a str>,
            agent: Option<&'a str>,
            after_seq: i64,
            limit: usize,
        ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
            self.inner
                .list_events_after_seq(repo, agent, after_seq, limit)
        }

        fn list_agent_events<'a>(
            &'a self,
            query: &'a TimeRangeQuery,
            pagination: &'a PaginationQuery,
        ) -> BoxFuture<'a, Result<EventsPageResponse, TelemetryStoreError>> {
            self.inner.list_agent_events(query, pagination)
        }

        fn list_events_by_names<'a>(
            &'a self,
            event_names: &'a [&'a str],
            query: &'a TimeRangeQuery,
        ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
            self.inner.list_events_by_names(event_names, query)
        }

        fn list_events_for_work_items<'a>(
            &'a self,
            event_names: &'a [&'a str],
            work_items: &'a [EventWorkItemFilter],
            to: Option<DateTime<Utc>>,
        ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
            self.inner
                .list_events_for_work_items(event_names, work_items, to)
        }

        fn get_issue_events<'a>(
            &'a self,
            repo: &'a str,
            issue_trace_id: &'a str,
        ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
            self.inner.get_issue_events(repo, issue_trace_id)
        }

        fn get_issue_github_timeline<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
        ) -> BoxFuture<'a, Result<Vec<StoredGitHubTimelineEvent>, TelemetryStoreError>> {
            self.inner.get_issue_github_timeline(repo, issue_number)
        }

        fn get_issue_lifecycle<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
        ) -> BoxFuture<'a, Result<Option<IssueLifecycleSummary>, TelemetryStoreError>> {
            self.single_lookups
                .lock()
                .unwrap()
                .push((repo.to_string(), issue_number));
            self.inner.get_issue_lifecycle(repo, issue_number)
        }

        fn get_issue_lifecycles_batch<'a>(
            &'a self,
            keys: &'a [IssueLifecycleKey],
        ) -> BoxFuture<'a, Result<IssueLifecycleMap, TelemetryStoreError>> {
            self.batch_lookups.lock().unwrap().push(keys.to_vec());
            self.inner.get_issue_lifecycles_batch(keys)
        }

        fn list_issue_lifecycles<'a>(
            &'a self,
            query: &'a IssuesQuery,
            pagination: &'a PaginationQuery,
        ) -> BoxFuture<'a, Result<IssuesListResponse, TelemetryStoreError>> {
            self.inner.list_issue_lifecycles(query, pagination)
        }

        fn list_merged_issue_throughput_records<'a>(
            &'a self,
            repo: Option<&'a str>,
            agent: Option<&'a str>,
            workflow: Option<&'a fabrica_core::telemetry::WorkflowId>,
            from: DateTime<Utc>,
            to: DateTime<Utc>,
        ) -> BoxFuture<
            'a,
            Result<
                Vec<fabrica_core::telemetry_api::MergedIssueThroughputRecord>,
                TelemetryStoreError,
            >,
        > {
            self.inner
                .list_merged_issue_throughput_records(repo, agent, workflow, from, to)
        }

        fn list_known_repos(&self) -> BoxFuture<'_, Result<Vec<String>, TelemetryStoreError>> {
            self.inner.list_known_repos()
        }

        fn upsert_issue_lifecycle<'a>(
            &'a self,
            summary: &'a IssueLifecycleSummary,
        ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
            self.inner.upsert_issue_lifecycle(summary)
        }

        fn delete_issue_lifecycle<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
        ) -> BoxFuture<'a, Result<bool, TelemetryStoreError>> {
            self.inner.delete_issue_lifecycle(repo, issue_number)
        }

        fn upsert_issue_participants<'a>(
            &'a self,
            participants: &'a [IssueParticipantRecord],
        ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
            self.inner.upsert_issue_participants(participants)
        }

        fn list_issue_participants<'a>(
            &'a self,
            query: &'a TimeRangeQuery,
            role: Option<AgentIssueRole>,
        ) -> BoxFuture<'a, Result<Vec<IssueParticipantRecord>, TelemetryStoreError>> {
            self.inner.list_issue_participants(query, role)
        }

        fn insert_execution_baselines<'a>(
            &'a self,
            baselines: &'a [ExecutionBaselineRecord],
        ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
            self.inner.insert_execution_baselines(baselines)
        }

        fn query_execution_baselines<'a>(
            &'a self,
            source: Option<fabrica_core::telemetry_api::BaselineSourceFilter<'a>>,
            query: &'a TimeRangeQuery,
        ) -> BoxFuture<'a, Result<Vec<ExecutionBaselineRecord>, TelemetryStoreError>> {
            self.inner.query_execution_baselines(source, query)
        }
    }

    struct TestEvent<'a> {
        event_id: &'a str,
        repo: &'a str,
        agent: &'a str,
        event: &'a str,
        stage: Option<Stage>,
        issue_number: Option<u64>,
        pr_number: Option<u64>,
        ts: DateTime<Utc>,
        fields: Map<String, Value>,
    }

    fn make_event(spec: TestEvent<'_>) -> LogRecord {
        let corr = CorrelationContext {
            agent: spec.agent.to_string(),
            repo: spec.repo.to_string(),
            run_id: "run-1".to_string(),
            stage: spec.stage.map(StageId::from),
            issue_number: spec.issue_number,
            issue_trace_id: spec
                .issue_number
                .map(|n| compute_issue_trace_id(spec.repo, n)),
            pr_number: spec.pr_number,
            ..Default::default()
        };
        let mut rec = LogRecord::new(LogLevel::Info, spec.event, &corr, spec.ts, spec.fields);
        rec.event_id = spec.event_id.to_string();
        rec
    }

    fn sample_lifecycle(
        repo: &str,
        issue_number: u64,
        status: IssueLifecycleStatus,
        owner_agent: Option<&str>,
        pr_number: Option<u64>,
        merged_at: Option<DateTime<Utc>>,
        updated_at: DateTime<Utc>,
    ) -> IssueLifecycleSummary {
        IssueLifecycleSummary {
            repo: repo.to_string(),
            issue_number,
            issue_trace_id: compute_issue_trace_id(repo, issue_number),
            status,
            owner_agent: owner_agent.map(ToString::to_string),
            pr_number,
            issue_created_at: None,
            triage_completed_at: None,
            first_claimed_at: None,
            pr_opened_at: None,
            handoff_at: None,
            merged_at,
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
            updated_at,
        }
    }

    #[tokio::test]
    async fn list_agents_aggregates_cross_repo_and_single_repo_roster() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(store.clone());
        let service = AgentAnalyticsService::new(store.clone());

        let now = dt("2026-12-12T12:00:00Z");

        // Agent Alejandro is Active on repo-a and Stale on repo-b -> rolled-up status Active.
        let hb_a = sample_heartbeat_event(
            "hb-a",
            "octo/repo-a",
            "octo-agent-alejandro[bot]",
            "run-a",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now - ChronoDuration::seconds(20)),
            30,
            now - ChronoDuration::seconds(10),
        );
        let hb_b = sample_heartbeat_event(
            "hb-b",
            "octo/repo-b",
            "octo-agent-alejandro[bot]",
            "run-b",
            RunnerState::Active,
            Some(Stage::Review),
            Some(now - ChronoDuration::seconds(180)),
            30,
            now - ChronoDuration::seconds(120),
        );

        // Agent Beatriz is Stopped (Offline) on repo-a -> active_issue_count must not count.
        let hb_beatriz = sample_heartbeat_event(
            "hb-beatriz",
            "octo/repo-a",
            "octo-agent-beatriz[bot]",
            "run-c",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now - ChronoDuration::seconds(300)),
            30,
            now - ChronoDuration::seconds(200),
        );
        let stop_beatriz = sample_stopped_event(
            "stop-beatriz",
            "octo/repo-a",
            "octo-agent-beatriz[bot]",
            "run-c",
            now - ChronoDuration::seconds(150),
        );

        // Activity for Alejandro across repo-a (issue #10 authored + merged directly) and
        // repo-b (issue #20 authored + human-merged via lifecycle, issue #21 reviewed).
        let claim_10 = make_event(TestEvent {
            event_id: "ev-claim-10",
            repo: "octo/repo-a",
            agent: "octo-agent-alejandro[bot]",
            event: events::WORK_CLAIMED,
            stage: Some(Stage::Implementation),
            issue_number: Some(10),
            pr_number: None,
            ts: now - ChronoDuration::minutes(20),
            fields: Map::new(),
        });
        let mut copilot_fields = Map::new();
        copilot_fields.insert("ai_credits".to_string(), json!(2.5));
        copilot_fields.insert("input_tokens".to_string(), json!(1000));
        copilot_fields.insert("output_tokens".to_string(), json!(400));
        copilot_fields.insert(event_fields::DURATION_MS.to_string(), json!(12_000));
        let copilot_10 = make_event(TestEvent {
            event_id: "ev-copilot-10",
            repo: "octo/repo-a",
            agent: "octo-agent-alejandro[bot]",
            event: events::COPILOT_COMPLETED,
            stage: Some(Stage::Implementation),
            issue_number: Some(10),
            pr_number: Some(100),
            ts: now - ChronoDuration::minutes(15),
            fields: copilot_fields,
        });
        let merged_10 = make_event(TestEvent {
            event_id: "ev-merged-10",
            repo: "octo/repo-a",
            agent: "octo-agent-alejandro[bot]",
            event: events::PR_MERGED,
            stage: None,
            issue_number: Some(10),
            pr_number: Some(100),
            ts: now - ChronoDuration::minutes(10),
            fields: Map::new(),
        });

        let claim_20 = make_event(TestEvent {
            event_id: "ev-claim-20",
            repo: "octo/repo-b",
            agent: "octo-agent-alejandro[bot]",
            event: events::WORK_CLAIMED,
            stage: Some(Stage::Implementation),
            issue_number: Some(20),
            pr_number: None,
            ts: now - ChronoDuration::minutes(12),
            fields: Map::new(),
        });
        let review_21 = make_event(TestEvent {
            event_id: "ev-review-21",
            repo: "octo/repo-b",
            agent: "octo-agent-alejandro[bot]",
            event: events::REVIEW_SUBMITTED,
            stage: Some(Stage::Review),
            issue_number: Some(21),
            pr_number: Some(210),
            ts: now - ChronoDuration::minutes(5),
            fields: Map::new(),
        });
        let escalation_20 = make_event(TestEvent {
            event_id: "ev-esc-20",
            repo: "octo/repo-b",
            agent: "octo-agent-alejandro[bot]",
            event: events::ESCALATION_TRIGGERED,
            stage: Some(Stage::Feedback),
            issue_number: Some(20),
            pr_number: Some(200),
            ts: now - ChronoDuration::minutes(4),
            fields: Map::new(),
        });

        ingestion
            .ingest_events(IngestEventsRequest {
                events: vec![
                    hb_a,
                    hb_b,
                    hb_beatriz,
                    stop_beatriz,
                    claim_10,
                    copilot_10,
                    merged_10,
                    claim_20,
                    review_21,
                    escalation_20,
                ],
            })
            .await
            .unwrap();

        // Issue #10 already has a direct `pr.merged` event; adding a Merged lifecycle must NOT
        // double-count it. Issue #20 was human-merged (lifecycle Merged, no author `pr.merged`).
        store
            .upsert_issue_lifecycle(&sample_lifecycle(
                "octo/repo-a",
                10,
                IssueLifecycleStatus::Merged,
                Some("octo-agent-alejandro[bot]"),
                Some(100),
                Some(now - ChronoDuration::minutes(10)),
                now - ChronoDuration::minutes(10),
            ))
            .await
            .unwrap();
        store
            .upsert_issue_lifecycle(&sample_lifecycle(
                "octo/repo-b",
                20,
                IssueLifecycleStatus::Merged,
                Some("octo-agent-alejandro[bot]"),
                Some(200),
                Some(now - ChronoDuration::minutes(3)),
                now - ChronoDuration::minutes(3),
            ))
            .await
            .unwrap();

        // All-repo roster
        let all = service
            .list_agents(&TimeRangeQuery::default(), now)
            .await
            .unwrap();
        assert_eq!(all.agents.len(), 2);

        let alejandro = &all.agents[0];
        assert_eq!(alejandro.agent, "octo-agent-alejandro[bot]");
        assert_eq!(alejandro.overall_status, FleetAgentStatus::Active);
        assert_eq!(alejandro.repos, vec!["octo/repo-a", "octo/repo-b"]);
        assert_eq!(alejandro.active_issue_count, 2);
        assert_eq!(alejandro.authored_issues, 2);
        assert_eq!(alejandro.merged_prs, 2);
        assert_eq!(alejandro.reviews_submitted, 1);
        assert_eq!(alejandro.escalations, 1);
        assert!((alejandro.total_ai_credits - 2.5).abs() < f64::EPSILON);
        assert_eq!(alejandro.last_seen_at, now - ChronoDuration::seconds(10));

        let beatriz = &all.agents[1];
        assert_eq!(beatriz.agent, "octo-agent-beatriz[bot]");
        assert_eq!(beatriz.overall_status, FleetAgentStatus::Offline);
        assert_eq!(beatriz.active_issue_count, 0);

        // Single-repo roster (octo/repo-b only)
        let repo_b = service
            .list_agents(
                &TimeRangeQuery {
                    repo: Some("octo/repo-b".to_string()),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(repo_b.agents.len(), 1);
        assert_eq!(repo_b.agents[0].agent, "octo-agent-alejandro[bot]");
        assert_eq!(repo_b.agents[0].overall_status, FleetAgentStatus::Stale);
        assert_eq!(repo_b.agents[0].repos, vec!["octo/repo-b"]);
        assert_eq!(repo_b.agents[0].authored_issues, 1);
        assert_eq!(repo_b.agents[0].merged_prs, 1);
        assert_eq!(repo_b.agents[0].reviews_submitted, 1);
        assert_eq!(repo_b.agents[0].escalations, 1);
    }

    #[tokio::test]
    async fn get_agent_activity_computes_per_repo_totals_roles_execution_ms_and_pagination() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(store.clone());
        let service = AgentAnalyticsService::new(store.clone());

        let now = dt("2026-12-12T12:00:00Z");
        let agent = "octo-agent-alejandro[bot]";

        let hb_a = sample_heartbeat_event(
            "hb-a",
            "octo/repo-a",
            agent,
            "run-a",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now - ChronoDuration::seconds(20)),
            30,
            now - ChronoDuration::seconds(5),
        );

        let claim_1 = make_event(TestEvent {
            event_id: "ev-1",
            repo: "octo/repo-a",
            agent,
            event: events::WORK_CLAIMED,
            stage: Some(Stage::Implementation),
            issue_number: Some(1),
            pr_number: None,
            ts: now - ChronoDuration::minutes(30),
            fields: Map::new(),
        });
        let review_1 = make_event(TestEvent {
            event_id: "ev-2",
            repo: "octo/repo-a",
            agent,
            event: events::REVIEW_SUBMITTED,
            stage: Some(Stage::Review),
            issue_number: Some(1),
            pr_number: Some(11),
            ts: now - ChronoDuration::minutes(25),
            fields: Map::new(),
        });
        let mut copilot_fields = Map::new();
        copilot_fields.insert("ai_credits".to_string(), json!(3.0));
        copilot_fields.insert("input_tokens".to_string(), json!(2000));
        copilot_fields.insert("output_tokens".to_string(), json!(800));
        copilot_fields.insert(event_fields::DURATION_MS.to_string(), json!(10_000));
        let copilot_1 = make_event(TestEvent {
            event_id: "ev-3",
            repo: "octo/repo-a",
            agent,
            event: events::COPILOT_COMPLETED,
            stage: Some(Stage::Implementation),
            issue_number: Some(1),
            pr_number: Some(11),
            ts: now - ChronoDuration::minutes(20),
            fields: copilot_fields,
        });

        // Runner gate command counts toward active_execution_ms; copilot_tool does NOT.
        let mut gate_fields = Map::new();
        gate_fields.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        gate_fields.insert(event_fields::DURATION_MS.to_string(), json!(5_000));
        let cmd_gate = make_event(TestEvent {
            event_id: "ev-4",
            repo: "octo/repo-a",
            agent,
            event: events::COMMAND_COMPLETED,
            stage: Some(Stage::Implementation),
            issue_number: Some(1),
            pr_number: Some(11),
            ts: now - ChronoDuration::minutes(19),
            fields: gate_fields,
        });

        let mut tool_fields = Map::new();
        tool_fields.insert(event_fields::SOURCE.to_string(), json!("copilot_tool"));
        tool_fields.insert(event_fields::DURATION_MS.to_string(), json!(7_000));
        let cmd_tool = make_event(TestEvent {
            event_id: "ev-5",
            repo: "octo/repo-a",
            agent,
            event: events::COMMAND_COMPLETED,
            stage: Some(Stage::Implementation),
            issue_number: Some(1),
            pr_number: Some(11),
            ts: now - ChronoDuration::minutes(18),
            fields: tool_fields,
        });

        let review_b = make_event(TestEvent {
            event_id: "ev-6",
            repo: "octo/repo-b",
            agent,
            event: events::REVIEW_SUBMITTED,
            stage: Some(Stage::Review),
            issue_number: Some(2),
            pr_number: Some(22),
            ts: now - ChronoDuration::minutes(10),
            fields: Map::new(),
        });

        ingestion
            .ingest_events(IngestEventsRequest {
                events: vec![
                    hb_a, claim_1, review_1, copilot_1, cmd_gate, cmd_tool, review_b,
                ],
            })
            .await
            .unwrap();

        store
            .upsert_issue_lifecycle(&sample_lifecycle(
                "octo/repo-a",
                1,
                IssueLifecycleStatus::AwaitingReview,
                Some(agent),
                Some(11),
                None,
                now - ChronoDuration::minutes(15),
            ))
            .await
            .unwrap();
        store
            .upsert_issue_lifecycle(&sample_lifecycle(
                "octo/repo-b",
                2,
                IssueLifecycleStatus::Merged,
                Some("other-agent[bot]"),
                Some(22),
                Some(now - ChronoDuration::minutes(5)),
                now - ChronoDuration::minutes(5),
            ))
            .await
            .unwrap();

        let page1 = service
            .get_agent_activity(
                agent,
                &TimeRangeQuery::default(),
                &PaginationQuery {
                    limit: Some(3),
                    cursor: None,
                },
                now,
            )
            .await
            .unwrap();

        assert_eq!(page1.agent, agent);
        assert_eq!(page1.overall_status, FleetAgentStatus::Active);
        assert_eq!(page1.fleet_states.len(), 1);
        assert_eq!(page1.repos.len(), 2);

        // Totals across repo-a and repo-b
        assert_eq!(page1.totals.authored_issues, 1);
        // Issue #2 on repo-b was Merged, but Alejandro was only a Reviewer (not Author) -> 0 merged_prs.
        assert_eq!(page1.totals.merged_prs, 0);
        assert_eq!(page1.totals.reviews_submitted, 2);
        assert_eq!(page1.totals.active_execution_ms, 15_000);
        assert!((page1.totals.total_ai_credits - 3.0).abs() < f64::EPSILON);
        assert_eq!(page1.totals.total_input_tokens, 2000);
        assert_eq!(page1.totals.total_output_tokens, 800);

        // recent_issues sorted by updated_at DESC: repo-b #2 (5m ago) then repo-a #1 (15m ago)
        assert_eq!(page1.recent_issues.len(), 2);
        assert_eq!(page1.recent_issues[0].repo, "octo/repo-b");
        assert_eq!(page1.recent_issues[0].issue_number, 2);
        assert_eq!(page1.recent_issues[0].roles, vec![AgentIssueRole::Reviewer]);
        assert_eq!(page1.recent_issues[0].status, IssueLifecycleStatus::Merged);

        assert_eq!(page1.recent_issues[1].repo, "octo/repo-a");
        assert_eq!(page1.recent_issues[1].issue_number, 1);
        assert_eq!(
            page1.recent_issues[1].roles,
            vec![AgentIssueRole::Author, AgentIssueRole::Reviewer]
        );
        assert_eq!(
            page1.recent_issues[1].status,
            IssueLifecycleStatus::AwaitingReview
        );
        assert_eq!(page1.recent_issues[1].pr_number, Some(11));

        // Pagination returned 3 events + cursor for next page
        assert_eq!(page1.recent_events.len(), 3);
        let cursor = page1.next_cursor.expect("expected next_cursor");
        let page2 = service
            .get_agent_activity(
                agent,
                &TimeRangeQuery::default(),
                &PaginationQuery {
                    limit: Some(3),
                    cursor: Some(cursor),
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(page2.recent_events.len(), 3);
        assert!(page2.next_cursor.is_some());
    }

    #[tokio::test]
    async fn list_agents_issues_at_most_one_batched_lifecycle_query() {
        let inner = Arc::new(InMemoryTelemetryStore::new());
        let recording = Arc::new(RecordingLifecycleStore::new(inner.clone()));
        let ingestion = TelemetryIngestionService::new(inner.clone());
        let service = AgentAnalyticsService::new(recording.clone());

        let now = dt("2026-12-12T12:00:00Z");

        // Empty store -> zero lifecycle queries.
        let empty = service
            .list_agents(&TimeRangeQuery::default(), now)
            .await
            .unwrap();
        assert_eq!(empty.agents.len(), 0);
        assert_eq!(recording.single_lookup_count(), 0);
        assert_eq!(recording.batch_lookups().len(), 0);

        // Agent A authors #10 (direct pr.merged), #11 (human-merged via lifecycle), #12 (shared).
        // Agent B authors #12 (shared with A) and #20 on repo-b (missing lifecycle).
        let events_to_ingest = vec![
            make_event(TestEvent {
                event_id: "b-claim-10",
                repo: "octo/repo-a",
                agent: "agent-a[bot]",
                event: events::WORK_CLAIMED,
                stage: Some(Stage::Implementation),
                issue_number: Some(10),
                pr_number: None,
                ts: now - ChronoDuration::minutes(30),
                fields: Map::new(),
            }),
            make_event(TestEvent {
                event_id: "b-merged-10",
                repo: "octo/repo-a",
                agent: "agent-a[bot]",
                event: events::PR_MERGED,
                stage: None,
                issue_number: Some(10),
                pr_number: Some(110),
                ts: now - ChronoDuration::minutes(25),
                fields: Map::new(),
            }),
            make_event(TestEvent {
                event_id: "b-claim-11",
                repo: "octo/repo-a",
                agent: "agent-a[bot]",
                event: events::WORK_CLAIMED,
                stage: Some(Stage::Implementation),
                issue_number: Some(11),
                pr_number: None,
                ts: now - ChronoDuration::minutes(20),
                fields: Map::new(),
            }),
            make_event(TestEvent {
                event_id: "b-claim-12-a",
                repo: "octo/repo-a",
                agent: "agent-a[bot]",
                event: events::WORK_CLAIMED,
                stage: Some(Stage::Implementation),
                issue_number: Some(12),
                pr_number: None,
                ts: now - ChronoDuration::minutes(15),
                fields: Map::new(),
            }),
            make_event(TestEvent {
                event_id: "b-claim-12-b",
                repo: "octo/repo-a",
                agent: "agent-b[bot]",
                event: events::WORK_CLAIMED,
                stage: Some(Stage::Implementation),
                issue_number: Some(12),
                pr_number: None,
                ts: now - ChronoDuration::minutes(14),
                fields: Map::new(),
            }),
            make_event(TestEvent {
                event_id: "b-claim-20-b",
                repo: "octo/repo-b",
                agent: "agent-b[bot]",
                event: events::WORK_CLAIMED,
                stage: Some(Stage::Implementation),
                issue_number: Some(20),
                pr_number: None,
                ts: now - ChronoDuration::minutes(10),
                fields: Map::new(),
            }),
        ];
        ingestion
            .ingest_events(IngestEventsRequest {
                events: events_to_ingest,
            })
            .await
            .unwrap();

        inner
            .upsert_issue_lifecycle(&sample_lifecycle(
                "octo/repo-a",
                11,
                IssueLifecycleStatus::Merged,
                Some("agent-a[bot]"),
                Some(111),
                Some(now - ChronoDuration::minutes(5)),
                now - ChronoDuration::minutes(5),
            ))
            .await
            .unwrap();
        inner
            .upsert_issue_lifecycle(&sample_lifecycle(
                "octo/repo-a",
                12,
                IssueLifecycleStatus::Merged,
                Some("agent-b[bot]"),
                Some(112),
                Some(now - ChronoDuration::minutes(4)),
                now - ChronoDuration::minutes(4),
            ))
            .await
            .unwrap();

        recording.reset_counts();
        let roster = service
            .list_agents(&TimeRangeQuery::default(), now)
            .await
            .unwrap();

        assert_eq!(recording.single_lookup_count(), 0);
        let batches = recording.batch_lookups();
        assert_eq!(batches.len(), 1);
        // Issue #10 already has a direct pr.merged event so it is excluded; #12 is deduplicated.
        assert_eq!(
            batches[0],
            vec![
                ("octo/repo-a".to_string(), 11),
                ("octo/repo-a".to_string(), 12),
                ("octo/repo-b".to_string(), 20),
            ]
        );

        let agent_a = roster
            .agents
            .iter()
            .find(|a| a.agent == "agent-a[bot]")
            .expect("agent-a present");
        assert_eq!(agent_a.authored_issues, 3);
        assert_eq!(agent_a.merged_prs, 3);

        let agent_b = roster
            .agents
            .iter()
            .find(|a| a.agent == "agent-b[bot]")
            .expect("agent-b present");
        assert_eq!(agent_b.authored_issues, 2);
        assert_eq!(agent_b.merged_prs, 1);
    }

    #[tokio::test]
    async fn get_agent_activity_issues_at_most_one_batched_lifecycle_query() {
        let inner = Arc::new(InMemoryTelemetryStore::new());
        let recording = Arc::new(RecordingLifecycleStore::new(inner.clone()));
        let ingestion = TelemetryIngestionService::new(inner.clone());
        let service = AgentAnalyticsService::new(recording.clone());

        let now = dt("2026-12-12T12:00:00Z");
        let agent = "agent-a[bot]";

        // Agent with no participated issues -> zero lifecycle queries.
        let empty = service
            .get_agent_activity(
                agent,
                &TimeRangeQuery::default(),
                &PaginationQuery::default(),
                now,
            )
            .await
            .unwrap();
        assert_eq!(empty.recent_issues.len(), 0);
        assert_eq!(recording.single_lookup_count(), 0);
        assert_eq!(recording.batch_lookups().len(), 0);

        // Participate in 3 distinct issues across 2 repos (author on 2, reviewer on 1).
        ingestion
            .ingest_events(IngestEventsRequest {
                events: vec![
                    make_event(TestEvent {
                        event_id: "act-1",
                        repo: "octo/repo-a",
                        agent,
                        event: events::WORK_CLAIMED,
                        stage: Some(Stage::Implementation),
                        issue_number: Some(1),
                        pr_number: None,
                        ts: now - ChronoDuration::minutes(30),
                        fields: Map::new(),
                    }),
                    make_event(TestEvent {
                        event_id: "act-2",
                        repo: "octo/repo-a",
                        agent,
                        event: events::WORK_CLAIMED,
                        stage: Some(Stage::Implementation),
                        issue_number: Some(2),
                        pr_number: None,
                        ts: now - ChronoDuration::minutes(20),
                        fields: Map::new(),
                    }),
                    make_event(TestEvent {
                        event_id: "act-2-copilot",
                        repo: "octo/repo-a",
                        agent,
                        event: events::COPILOT_COMPLETED,
                        stage: Some(Stage::Implementation),
                        issue_number: Some(2),
                        pr_number: Some(102),
                        ts: now - ChronoDuration::minutes(19),
                        fields: Map::new(),
                    }),
                    make_event(TestEvent {
                        event_id: "act-3",
                        repo: "octo/repo-b",
                        agent,
                        event: events::REVIEW_SUBMITTED,
                        stage: Some(Stage::Review),
                        issue_number: Some(3),
                        pr_number: Some(203),
                        ts: now - ChronoDuration::minutes(10),
                        fields: Map::new(),
                    }),
                ],
            })
            .await
            .unwrap();

        inner
            .upsert_issue_lifecycle(&sample_lifecycle(
                "octo/repo-a",
                1,
                IssueLifecycleStatus::Merged,
                Some(agent),
                Some(101),
                Some(now - ChronoDuration::minutes(5)),
                now - ChronoDuration::minutes(5),
            ))
            .await
            .unwrap();
        inner
            .upsert_issue_lifecycle(&sample_lifecycle(
                "octo/repo-b",
                3,
                IssueLifecycleStatus::Merged,
                Some("other[bot]"),
                Some(203),
                Some(now - ChronoDuration::minutes(2)),
                now - ChronoDuration::minutes(2),
            ))
            .await
            .unwrap();

        recording.reset_counts();
        let activity = service
            .get_agent_activity(
                agent,
                &TimeRangeQuery::default(),
                &PaginationQuery::default(),
                now,
            )
            .await
            .unwrap();

        assert_eq!(recording.single_lookup_count(), 0);
        let batches = recording.batch_lookups();
        assert_eq!(batches.len(), 1);
        assert_eq!(
            batches[0],
            vec![
                ("octo/repo-a".to_string(), 1),
                ("octo/repo-a".to_string(), 2),
                ("octo/repo-b".to_string(), 3),
            ]
        );

        assert_eq!(activity.totals.authored_issues, 2);
        assert_eq!(activity.totals.merged_prs, 1);
        assert_eq!(activity.recent_issues.len(), 3);
        // Issue #2 has no persisted lifecycle -> falls back to InProgress and event pr_number.
        let issue_2 = activity
            .recent_issues
            .iter()
            .find(|i| i.repo == "octo/repo-a" && i.issue_number == 2)
            .expect("issue #2 present");
        assert_eq!(issue_2.status, IssueLifecycleStatus::InProgress);
        assert_eq!(issue_2.pr_number, Some(102));
    }
}
