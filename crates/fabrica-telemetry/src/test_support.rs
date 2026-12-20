use chrono::{DateTime, Utc};
use fabrica_core::active_throughput::{
    ActiveEvidence, ActiveScope, Completion, Execution, snapshot_pr,
};
use fabrica_core::activity_spend::{ActivitySpendQuery, ActivitySpendSnapshot, SpendEvidence};
use fabrica_core::delivery_cost::{
    CostVisit, DeliveryCostQuery, DeliveryCostSnapshot, DeliveryEvidence, MAX_COST_ROWS,
};
use fabrica_core::escalations::{
    Escalation, EscalationStatus, FleetEscalationPage, FleetEscalationQuery, FleetEscalations,
    affects_escalations, derive_escalations,
};
use fabrica_core::merge_ci::{MERGE_CI_BATCH, MergeCi, MergeCiUpdate, MergeKey, VerifiedMerge};
use fabrica_core::quality::{QualityContributor, QualityEvidence};
use fabrica_core::regression::{REGRESSION_BATCH, RegressionEvidence, RegressionUpdate};
use fabrica_core::requirement_cost::{
    RequirementCostQuery, RequirementCostSnapshot, RequirementRead,
};
use fabrica_core::reversal::{REVERSAL_BATCH, ReversalEvidence, ReversalUpdate};
#[cfg(test)]
use fabrica_core::telemetry::{
    CorrelationContext, HostProfile, MetricKind, RunnerHeartbeatFields, RunnerState,
    RunnerStopReason, RunnerStoppedFields, event_fields, events, fields_from_serialize,
};
use fabrica_core::telemetry::{DEFAULT_WORKFLOW, LogRecord, MetricRecord, WorkflowId};
use fabrica_core::telemetry_api::{
    AgentFleetStateRecord, AgentIssueRole, AgentRoleFilter, BaselineSourceFilter, BoxFuture,
    EventWorkItemFilter, EventsPageResponse, ExecutionBaselineRecord, GitHubSweepCheckpoint,
    GitHubTimelineBatch, GitHubTimelineTarget, IngestEventsOutcome, IngestResponse,
    IssueLifecycleKey, IssueLifecycleMap, IssueLifecycleStatus, IssueLifecycleSummary,
    IssueParticipantRecord, IssuesListResponse, IssuesQuery, LegacyIssuesCursor,
    MAX_TOPOLOGY_UNITS, MergedIssueThroughputRecord, ObservedWorkflow, PaginationQuery,
    StoredGitHubTimelineEvent, StoredTelemetryEvent, TelemetryStore, TelemetryStoreError,
    TimeRangeQuery, TimelineRepairKey, TopologyBackfillUnit, TopologyEventUnit,
    TopologyProjectionPage, TopologyQuery, TopologyStatus, TopologyWrite, UnitTopologyProjection,
    normalize_issue_lifecycle_statuses,
};
use fabrica_core::webhook::{
    MAX_PENDING_WEBHOOKS, PendingWebhook, WebhookDelivery, WebhookDeliveryKey, WebhookInsert,
};
#[cfg(test)]
use fabrica_core::{TELEMETRY_SCHEMA_VERSION, config::LogLevel, stage::Stage};
#[cfg(test)]
use serde_json::{Map, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Mutex;

type UnitKey = (WorkflowId, String, String);

#[derive(Default)]
struct IndexedUnit {
    issue_number: Option<u64>,
    run_event_indices: Vec<usize>,
    latest_activity: Option<DateTime<Utc>>,
    completed: bool,
    projection: Option<UnitTopologyProjection>,
}

fn matches_range(range: &TimeRangeQuery, at: DateTime<Utc>, agent: Option<&str>) -> bool {
    range.from.is_none_or(|from| at >= from)
        && range.to.is_none_or(|to| at <= to)
        && range.agent.as_deref().is_none_or(|a| Some(a) == agent)
}

impl IndexedUnit {
    fn matching_activity(
        &self,
        range: &TimeRangeQuery,
        model: Option<&str>,
        mut observe_model: impl FnMut(&str),
    ) -> Option<DateTime<Utc>> {
        if let Some(p) = &self.projection
            && p.has_rows()
        {
            let visits = p
                .stage_executions
                .iter()
                .map(|v| (v.started_at, v.ended_at, &v.agent, &v.model));
            let transitions = p
                .transitions
                .iter()
                .map(|t| (t.occurred_at, t.occurred_at, &t.agent, &t.model));
            let cycles = p
                .loop_cycles
                .iter()
                .map(|c| (c.started_at, c.ended_at, &c.agent, &c.model));
            return visits
                .chain(transitions)
                .chain(cycles)
                .filter(|(start, _, agent, _)| matches_range(range, *start, agent.as_deref()))
                .filter_map(|(_, end, _, row_model)| {
                    if let Some(name) = row_model {
                        observe_model(name);
                    }
                    model
                        .is_none_or(|m| Some(m) == row_model.as_deref())
                        .then_some(end)
                })
                .max();
        }
        // Empty projections (including GitHub-only lifecycles) still have a unit timestamp.
        self.latest_activity
            .filter(|at| model.is_none() && matches_range(range, *at, None))
    }
}

#[derive(Default)]
struct StoreState {
    merge_ci: BTreeMap<MergeKey, Option<MergeCiUpdate>>,
    regressions: BTreeMap<MergeKey, RegressionUpdate>,
    reversals: BTreeMap<MergeKey, ReversalUpdate>,
    sweeps: BTreeMap<String, GitHubSweepCheckpoint>,
    pending_webhooks: BTreeMap<WebhookDeliveryKey, PendingWebhook>,
    repairs: BTreeSet<TimelineRepairKey>,
    completed_webhooks: BTreeMap<WebhookDeliveryKey, DateTime<Utc>>,
    next_seq: i64,
    event_ids: HashSet<String>,
    events: Vec<StoredTelemetryEvent>,
    topology: BTreeMap<UnitKey, IndexedUnit>,
    metric_ids: HashSet<String>,
    metrics: Vec<MetricRecord>,
    fleet_state: BTreeMap<(String, String), AgentFleetStateRecord>,
    escalations: BTreeMap<String, Vec<Escalation>>,
    baseline_event_ids: HashSet<String>,
    baselines: Vec<ExecutionBaselineRecord>,
    github_events: Vec<StoredGitHubTimelineEvent>,
    lifecycles: BTreeMap<(String, u64), IssueLifecycleSummary>,
    participants: BTreeMap<(String, u64, String, AgentIssueRole), IssueParticipantRecord>,
    fail_next_github_timeline_upsert: Option<String>,
    fail_next_lifecycle_upsert: Option<String>,
    fail_next_lifecycle_delete: Option<String>,
    fail_next_latest_event_seq: Option<String>,
    fleet_agent_read_failures: usize,
}

impl StoreState {
    fn refresh_escalations(&mut self, repo: &str) {
        let Some(latest) = self.escalations.get_mut(repo) else {
            return;
        };
        let snapshot = derive_escalations(
            repo,
            &self.events,
            &self.events,
            &self.github_events,
            &self.lifecycles,
        );
        *latest = snapshot
            .items
            .into_values()
            .map(|item| item.latest)
            .collect();
        latest.sort_by(|a, b| (b.occurred_at, &b.event_id).cmp(&(a.occurred_at, &a.event_id)));
    }

    fn agent_escalations(&self, repo: &str, agent: &str) -> impl Iterator<Item = &Escalation> {
        self.escalations
            .get(repo)
            .into_iter()
            .flatten()
            .filter(move |e| e.agent == agent)
    }

    fn completions<'a>(
        &'a self,
        scope: &ActiveScope,
        terminals: &mut BTreeMap<(&'a String, u64), DateTime<Utc>>,
    ) -> Vec<Completion> {
        use fabrica_core::telemetry::events;
        let mut merges = Vec::new();
        for (key, update) in &self.merge_ci {
            if scope.repo.as_ref().is_some_and(|r| r != &key.repo) {
                continue;
            }
            let mut completion = Completion {
                repo: key.repo.clone(),
                pr_number: key.pr_number,
                issue_number: None,
                owner: None,
                merged_at: None,
                actor: None,
                sha: None,
                runner: None,
                untracked: true,
            };
            if let Some(ci) = update.as_ref().and_then(|u| u.evidence.delivery.as_ref()) {
                completion.merged_at = Some(ci.merged_at);
                completion.actor = Some(ci.merged_by.clone());
                completion.sha = Some(ci.sha.clone());
            } else if let Some(snapshot) = self
                .github_events
                .iter()
                .rev()
                .find(|e| e.repo == key.repo && snapshot_pr(e) == Some(key.pr_number))
            {
                completion.merged_at = Some(snapshot.occurred_at);
                completion.actor.clone_from(&snapshot.actor);
                completion.sha.clone_from(&snapshot.merge_commit_sha);
            }
            if let Some(at) = completion.merged_at {
                terminals.insert((&key.repo, key.pr_number), at);
                if !(scope.from..scope.to).contains(&at) {
                    continue;
                }
            }
            let links: Vec<_> = self
                .lifecycles
                .values()
                .filter(|l| {
                    l.repo == key.repo
                        && l.pr_number == Some(key.pr_number)
                        && l.workflow.as_str() == DEFAULT_WORKFLOW
                })
                .collect();
            if let [l] = links.as_slice() {
                completion.issue_number = Some(l.issue_number);
            }
            let records = self.events.iter().map(|e| &e.record).filter(|e| {
                e.repo == key.repo
                    && e.pr_number == Some(key.pr_number)
                    && e.workflow.as_str() == DEFAULT_WORKFLOW
            });
            completion.untracked = !links.iter().any(|l| l.has_runner_telemetry)
                && !records.clone().any(|e| {
                    matches!(
                        e.event.as_str(),
                        events::PR_OPENED
                            | events::PR_MERGED
                            | events::COPILOT_COMPLETED
                            | events::STAGE_COMPLETED
                            | events::COMMAND_COMPLETED
                    )
                });
            let mut owners: BTreeSet<_> = links
                .iter()
                .filter_map(|l| l.owner_agent.as_ref().map(|s| s.to_ascii_lowercase()))
                .collect();
            if owners.is_empty() {
                owners.extend(
                    records
                        .clone()
                        .filter(|e| e.event == events::PR_OPENED)
                        .map(|e| e.agent.to_ascii_lowercase()),
                );
            }
            if owners.len() == 1 {
                completion.owner = owners.into_iter().next();
            }
            if scope.agent.is_some() && scope.agent != completion.owner {
                continue;
            }
            completion.runner = records
                .filter(|e| {
                    e.event == events::PR_MERGED
                        && completion.sha.as_ref().is_some_and(|sha| !sha.is_empty())
                        && e.merge_commit_sha == completion.sha
                        && completion
                            .actor
                            .as_ref()
                            .is_some_and(|a| a.eq_ignore_ascii_case(&e.agent))
                })
                .map(|e| e.agent.clone())
                .min();
            merges.push(completion);
        }
        merges
    }

    fn active_evidence(&self, scope: &ActiveScope) -> ActiveEvidence {
        use fabrica_core::telemetry::events;
        let mut terminals = BTreeMap::new();
        let mut evidence = ActiveEvidence {
            merges: self.completions(scope, &mut terminals),
            activity: vec![],
        };
        for stored in &self.events {
            let e = &stored.record;
            let Some(mut x) = Execution::project(e) else {
                continue;
            };
            if scope.agent.as_ref().is_some_and(|a| a != &x.agent)
                || scope.repo.as_ref().is_some_and(|r| r != &x.repo)
                || x.end_ms < scope.from.timestamp_millis()
                || x.start_ms.unwrap_or(x.end_ms) >= scope.to.timestamp_millis()
            {
                continue;
            }
            if e.event == events::COPILOT_INVOKED
                && self
                    .events
                    .iter()
                    .filter(|next| {
                        let n = &next.record;
                        n.repo == e.repo
                            && n.agent == e.agent
                            && n.run_id == e.run_id
                            && n.stage == e.stage
                            && n.issue_number == e.issue_number
                            && n.pr_number == e.pr_number
                            && n.workflow == e.workflow
                            && n.copilot_session_id == e.copilot_session_id
                            && matches!(
                                n.event.as_str(),
                                events::COPILOT_INVOKED | events::COPILOT_COMPLETED
                            )
                            && (n.ts, next.seq) > (e.ts, stored.seq)
                    })
                    .min_by_key(|n| (n.record.ts, n.seq))
                    .is_some_and(|n| n.record.event == events::COPILOT_COMPLETED)
            {
                continue;
            }
            let link = e
                .issue_number
                .and_then(|n| self.lifecycles.get(&(e.repo.clone(), n)))
                .filter(|l| {
                    l.workflow == e.workflow && e.pr_number.is_none_or(|p| Some(p) == l.pr_number)
                });
            x.pr_number = x.pr_number.or_else(|| link.and_then(|l| l.pr_number));
            let terminal = x
                .pr_number
                .and_then(|p| terminals.get(&(&x.repo, p)).copied())
                .or_else(|| link.and_then(|l| l.merged_at));
            evidence.activity.push(x.before_merge(terminal));
        }
        evidence
    }

    fn quality(
        &self,
        scope: &ActiveScope,
        filter: Option<&str>,
        now: DateTime<Utc>,
    ) -> Vec<QualityContributor> {
        let mut revisions = BTreeMap::new();
        for update in self.merge_ci.values().flatten() {
            if let Some(d) = &update.evidence.delivery {
                revisions
                    .entry((&d.key.repo, &d.sha))
                    .and_modify(|prev| *prev = None)
                    .or_insert(Some(&update.evidence));
            }
        }
        self.completions(scope, &mut BTreeMap::new())
            .into_iter()
            .filter_map(|m| {
                let trace = m
                    .issue_number
                    .and_then(|n| self.lifecycles.get(&(m.repo.clone(), n)));
                let model = self
                    .events
                    .iter()
                    .filter(|stored| {
                        let e = &stored.record;
                        e.repo == m.repo
                            && e.workflow.as_str() == DEFAULT_WORKFLOW
                            && e.event == fabrica_core::telemetry::events::COPILOT_INVOKED
                            && e.stage
                                .as_ref()
                                .is_some_and(|s| s.as_str() == "implementation")
                            && m.merged_at.is_some_and(|at| e.ts <= at)
                            && match e.pr_number {
                                Some(pr) => pr == m.pr_number,
                                None => trace.is_some_and(|l| {
                                    e.issue_trace_id.as_ref() == Some(&l.issue_trace_id)
                                }),
                            }
                    })
                    .min_by_key(|s| (s.record.ts, s.seq))
                    .and_then(|s| s.record.fields.get("model")?.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if filter.is_some() && filter != model {
                    return None;
                }
                let key = MergeKey {
                    repo: m.repo,
                    pr_number: m.pr_number,
                };
                let ci = self.merge_ci.get(&key)?.as_ref().map(|u| &u.evidence);
                let parent = ci
                    .and_then(|c| c.delivery.as_ref())
                    .and_then(|d| revisions.get(&(&key.repo, &d.first_parent)))
                    .copied()
                    .flatten()
                    .cloned();
                let shared_sha = m
                    .sha
                    .as_ref()
                    .is_some_and(|sha| revisions.get(&(&key.repo, sha)) == Some(&None));
                Some(
                    QualityEvidence {
                        regression: self.regressions.get(&key).map(|r| r.evidence.clone()),
                        reversal: self.reversals.get(&key).map(|r| r.evidence.clone()),
                        ci: ci.cloned(),
                        parent,
                        shared_sha,
                        key,
                        model: model.map(str::to_owned),
                        issue_number: m.issue_number,
                        author: m.owner,
                        merged_at: m.merged_at,
                        sha: m.sha,
                        untracked: m.untracked,
                    }
                    .observe(now),
                )
            })
            .take(MAX_TOPOLOGY_UNITS + 1)
            .collect()
    }

    fn index_event(&mut self, record: &LogRecord) {
        if let Some(key) = MergeKey::from_record(record) {
            self.merge_ci.entry(key).or_default();
        }
        let Some(event) = TopologyEventUnit::from_record(record) else {
            return;
        };
        let unit = self
            .topology
            .entry((
                record.workflow.clone(),
                record.repo.clone(),
                event.key.to_string(),
            ))
            .or_default();
        unit.latest_activity = unit.latest_activity.max(Some(record.ts));
        if event.workflow_run_id().is_some() {
            unit.run_event_indices.push(self.events.len());
            unit.completed |= event.completed;
        } else {
            unit.issue_number = record.issue_number;
        }
    }

    fn upsert_lifecycle(
        &mut self,
        summary: &IssueLifecycleSummary,
    ) -> Result<(), TelemetryStoreError> {
        if let Some(msg) = self.fail_next_lifecycle_upsert.take() {
            return Err(TelemetryStoreError::Connection(msg));
        }
        if let Some(key) = MergeKey::from_lifecycle(summary) {
            self.merge_ci.entry(key).or_default();
        }
        let unit = self
            .topology
            .entry((
                summary.workflow.clone(),
                summary.repo.clone(),
                summary.issue_trace_id.clone(),
            ))
            .or_default();
        unit.issue_number = Some(summary.issue_number);
        unit.completed = matches!(
            summary.status,
            IssueLifecycleStatus::Merged | IssueLifecycleStatus::Closed
        );
        unit.latest_activity = Some(summary.effective_recency_at());
        self.lifecycles.insert(
            (summary.repo.clone(), summary.issue_number),
            summary.clone(),
        );
        self.refresh_escalations(&summary.repo);
        Ok(())
    }
}

/// In-memory [`TelemetryStore`] contract double for unit testing `fabrica-telemetry`
/// without any database driver dependencies.
#[derive(Default)]
pub struct InMemoryTelemetryStore {
    inner: Mutex<StoreState>,
}

#[cfg(test)]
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

    pub(crate) fn fail_fleet_agent_reads(&self, count: usize) {
        self.inner.lock().unwrap().fleet_agent_read_failures = count;
    }
}

impl TelemetryStore for InMemoryTelemetryStore {
    fn quality_evidence<'a>(
        &'a self,
        scope: &'a ActiveScope,
        model: Option<&'a str>,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<QualityContributor>, TelemetryStoreError>> {
        Box::pin(async move { Ok(self.inner.lock().unwrap().quality(scope, model, now)) })
    }

    fn active_evidence<'a>(
        &'a self,
        scope: &'a ActiveScope,
    ) -> BoxFuture<'a, Result<ActiveEvidence, TelemetryStoreError>> {
        Box::pin(async move { Ok(self.inner.lock().unwrap().active_evidence(scope)) })
    }

    fn backend_name(&self) -> &'static str {
        "in-memory"
    }

    fn schema_version(&self) -> BoxFuture<'_, Result<u32, TelemetryStoreError>> {
        Box::pin(async { Ok(1) })
    }

    fn due_merge_ci<'a>(
        &'a self,
        repos: &'a [String],
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<MergeKey>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let mut due = Vec::new();
            for (key, update) in &state.merge_ci {
                let at = update
                    .as_ref()
                    .map_or(Some(DateTime::UNIX_EPOCH), |v| v.next_check);
                if at.is_some_and(|t| t <= now) && (repos.is_empty() || repos.contains(&key.repo)) {
                    due.push((at, Reverse(key.pr_number), key.clone()));
                }
            }
            due.sort();
            Ok(due
                .into_iter()
                .take(MERGE_CI_BATCH as usize)
                .map(|(_, _, k)| k)
                .collect())
        })
    }

    fn record_merge_ci(
        &self,
        update: MergeCiUpdate,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            if let Some(row) = state.merge_ci.get_mut(&update.key)
                && row
                    .as_ref()
                    .is_none_or(|v| v.checked_at < update.checked_at)
            {
                let previous = row.replace(update);
                if let Some(previous) = previous
                    && previous.evidence.delivery != row.as_ref().unwrap().evidence.delivery
                {
                    state.regressions.remove(&previous.key);
                    state.reversals.remove(&previous.key);
                }
            }
            Ok(())
        })
    }

    fn merge_ci<'a>(
        &'a self,
        key: &'a MergeKey,
    ) -> BoxFuture<'a, Result<Option<MergeCi>, TelemetryStoreError>> {
        Box::pin(async move {
            Ok(self
                .inner
                .lock()
                .unwrap()
                .merge_ci
                .get(key)
                .and_then(Option::as_ref)
                .map(|v| v.evidence.clone()))
        })
    }

    fn due_regressions<'a>(
        &'a self,
        repos: &'a [String],
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<VerifiedMerge>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let mut due = Vec::new();
            for (key, update) in &state.merge_ci {
                let at = state
                    .regressions
                    .get(key)
                    .map_or(DateTime::UNIX_EPOCH, |r| r.next_check);
                if at <= now
                    && (repos.is_empty() || repos.contains(&key.repo))
                    && let Some(merge) = update.as_ref().and_then(|u| u.evidence.delivery.as_ref())
                {
                    due.push((at, Reverse(key.pr_number), key, merge));
                }
            }
            due.sort_by_key(|&(at, number, key, _)| (at, number, key));
            Ok(due
                .into_iter()
                .take(REGRESSION_BATCH as usize)
                .map(|(_, _, _, m)| m.clone())
                .collect())
        })
    }

    fn record_regressions(
        &self,
        update: RegressionUpdate,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            let key = &update.evidence.delivery.key;
            if state
                .merge_ci
                .get(key)
                .and_then(Option::as_ref)
                .and_then(|u| u.evidence.delivery.as_ref())
                == Some(&update.evidence.delivery)
                && state
                    .regressions
                    .get(key)
                    .is_none_or(|r| r.checked_at < update.checked_at)
            {
                state.regressions.insert(key.clone(), update);
            }
            Ok(())
        })
    }

    fn regressions<'a>(
        &'a self,
        key: &'a MergeKey,
    ) -> BoxFuture<'a, Result<Option<RegressionEvidence>, TelemetryStoreError>> {
        Box::pin(async move {
            Ok(self
                .inner
                .lock()
                .unwrap()
                .regressions
                .get(key)
                .map(|r| r.evidence.clone()))
        })
    }

    fn due_reversals<'a>(
        &'a self,
        repos: &'a [String],
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<VerifiedMerge>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let mut due = Vec::new();
            for (key, update) in &state.merge_ci {
                let at = state
                    .reversals
                    .get(key)
                    .map_or(Some(DateTime::UNIX_EPOCH), |r| r.next_check);
                if at.is_some_and(|t| t <= now)
                    && (repos.is_empty() || repos.contains(&key.repo))
                    && let Some(merge) = update.as_ref().and_then(|u| u.evidence.delivery.as_ref())
                {
                    due.push((at, Reverse(key.pr_number), key, merge));
                }
            }
            due.sort_by_key(|&(at, number, key, _)| (at, number, key));
            Ok(due
                .into_iter()
                .take(REVERSAL_BATCH as usize)
                .map(|(_, _, _, m)| m.clone())
                .collect())
        })
    }

    fn record_reversals(
        &self,
        update: ReversalUpdate,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            let key = &update.evidence.delivery.key;
            if state
                .merge_ci
                .get(key)
                .and_then(Option::as_ref)
                .and_then(|u| u.evidence.delivery.as_ref())
                == Some(&update.evidence.delivery)
                && state
                    .reversals
                    .get(key)
                    .is_none_or(|r| r.checked_at < update.checked_at)
            {
                state.reversals.insert(key.clone(), update);
            }
            Ok(())
        })
    }

    fn reversals<'a>(
        &'a self,
        key: &'a MergeKey,
    ) -> BoxFuture<'a, Result<Option<ReversalEvidence>, TelemetryStoreError>> {
        Box::pin(async move {
            Ok(self
                .inner
                .lock()
                .unwrap()
                .reversals
                .get(key)
                .map(|r| r.evidence.clone()))
        })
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
            let mut refresh = BTreeSet::new();

            for record in events {
                if !state.event_ids.insert(record.event_id.clone()) {
                    duplicates += 1;
                    continue;
                }
                state.next_seq += 1;
                let seq = state.next_seq;
                state.index_event(record);
                if affects_escalations(&record.event) {
                    if record.event == fabrica_core::telemetry::events::ESCALATION_TRIGGERED {
                        state.escalations.entry(record.repo.clone()).or_default();
                    }
                    refresh.insert(&record.repo);
                }
                state.events.push(StoredTelemetryEvent {
                    seq,
                    record: record.clone(),
                });
                accepted_event_ids.push(record.event_id.clone());
                accepted_event_seqs.push((record.event_id.clone(), seq));
                accepted += 1;
            }

            for repo in refresh {
                state.refresh_escalations(repo);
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

    fn insert_webhook(
        &self,
        delivery: WebhookDelivery,
    ) -> BoxFuture<'_, Result<WebhookInsert, TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            if state.completed_webhooks.contains_key(&delivery.key)
                || state.pending_webhooks.contains_key(&delivery.key)
            {
                return Ok(WebhookInsert::Duplicate);
            }
            state.pending_webhooks.insert(
                delivery.key,
                PendingWebhook {
                    delivery,
                    attempts: 0,
                    last_attempt_at: None,
                },
            );
            Ok(WebhookInsert::Inserted)
        })
    }

    fn pending_webhooks(
        &self,
        retry_before: DateTime<Utc>,
        limit: u32,
    ) -> BoxFuture<'_, Result<Vec<PendingWebhook>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let mut rows: Vec<_> = state
                .pending_webhooks
                .values()
                .filter(|row| row.last_attempt_at.is_none_or(|t| t < retry_before))
                .collect();
            rows.sort_unstable_by_key(|row| (row.delivery.received_at, row.delivery.key));
            Ok(rows
                .into_iter()
                .take(limit.min(MAX_PENDING_WEBHOOKS) as usize)
                .cloned()
                .collect())
        })
    }

    fn checkpoint_github_sweep<'a>(
        &'a self,
        repo: &'a str,
        checkpoint: GitHubSweepCheckpoint,
    ) -> BoxFuture<'a, Result<GitHubSweepCheckpoint, TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            let stored = state.sweeps.entry(repo.into()).or_insert(checkpoint);
            if checkpoint.last_synced_at > stored.last_synced_at {
                *stored = checkpoint;
            }
            Ok(*stored)
        })
    }

    fn oldest_pending_webhook(
        &self,
    ) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, TelemetryStoreError>> {
        Box::pin(async move {
            Ok(self
                .inner
                .lock()
                .unwrap()
                .pending_webhooks
                .values()
                .map(|row| row.delivery.received_at)
                .min())
        })
    }

    fn record_webhook_attempt(
        &self,
        key: WebhookDeliveryKey,
        attempted_at: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            let row = state
                .pending_webhooks
                .get_mut(&key)
                .filter(|row| row.last_attempt_at.is_none_or(|t| t < attempted_at))
                .ok_or_else(|| TelemetryStoreError::Query("webhook attempt not recorded".into()))?;
            row.attempts = row
                .attempts
                .checked_add(1)
                .ok_or_else(|| TelemetryStoreError::Query("webhook attempt overflow".into()))?;
            row.last_attempt_at = Some(attempted_at);
            Ok(())
        })
    }

    fn complete_webhook(
        &self,
        key: WebhookDeliveryKey,
        attempted_at: DateTime<Utc>,
        completed_at: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            if state
                .pending_webhooks
                .get(&key)
                .and_then(|row| row.last_attempt_at)
                != Some(attempted_at)
            {
                return Err(TelemetryStoreError::Query(
                    "webhook attempt no longer pending".into(),
                ));
            }
            state.pending_webhooks.remove(&key);
            state.completed_webhooks.insert(key, completed_at);
            Ok(())
        })
    }

    fn expire_webhooks(
        &self,
        completed_before: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<usize, TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            let count = state.completed_webhooks.len();
            state
                .completed_webhooks
                .retain(|_, t| *t >= completed_before);
            Ok(count - state.completed_webhooks.len())
        })
    }

    fn pending_timeline_repairs<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BTreeSet<GitHubTimelineTarget>, TelemetryStoreError>> {
        Box::pin(async move {
            self.inner
                .lock()
                .unwrap()
                .github_events
                .iter()
                .filter(|row| row.repo == repo && row.is_provisional())
                .map(|row| GitHubTimelineTarget::from_entity(&row.entity_type, row.entity_number))
                .collect()
        })
    }

    fn timeline_repair_batch(
        &self,
        after: Option<TimelineRepairKey>,
        limit: u32,
    ) -> BoxFuture<'_, Result<Vec<TimelineRepairKey>, TelemetryStoreError>> {
        Box::pin(async move {
            Ok(self
                .inner
                .lock()
                .unwrap()
                .repairs
                .iter()
                .filter(|key| after.as_ref().is_none_or(|cursor| *key > cursor))
                .take(limit.min(MAX_PENDING_WEBHOOKS) as usize)
                .cloned()
                .collect())
        })
    }

    fn set_timeline_repair<'a>(
        &'a self,
        repo: &'a str,
        target: GitHubTimelineTarget,
        pending: bool,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            let key = (repo.to_owned(), target);
            if pending {
                state.repairs.insert(key);
            } else {
                state.repairs.remove(&key);
            }
            Ok(())
        })
    }

    fn apply_github_timeline(
        &self,
        batch: GitHubTimelineBatch,
    ) -> BoxFuture<'_, Result<usize, TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            if let Some(msg) = state.fail_next_github_timeline_upsert.take() {
                return Err(TelemetryStoreError::Connection(msg));
            }
            let mut refresh = BTreeSet::new();
            if let Some(coverage) = batch.replacement_coverage()? {
                refresh.insert(coverage.repo.clone());
                state.github_events.retain(|row| {
                    !(row.repo == coverage.repo
                        && row.entity_type == coverage.target.entity_type()
                        && row.entity_number == coverage.target.number()
                        && row.occurred_at < coverage.before
                        && row.is_provisional())
                });
            }
            let mut inserted = 0usize;
            for ev in batch.events {
                refresh.insert(ev.repo.clone());
                if ev.is_provisional() {
                    state.repairs.insert((
                        ev.repo.clone(),
                        GitHubTimelineTarget::from_entity(&ev.entity_type, ev.entity_number)?,
                    ));
                }
                if let Some(link) = batch.legacy_links.get(&ev.github_event_id) {
                    let legacy = StoredGitHubTimelineEvent {
                        github_event_id: link.github_event_id.clone(),
                        event_type: "connected".into(),
                        pr_number: Some(link.source_pr),
                        ..ev.clone()
                    };
                    state.github_events.retain(|row| row != &legacy);
                }
                if let Some(row) = state.github_events.iter_mut().find(|existing| {
                    existing.repo == ev.repo
                        && existing.entity_type == ev.entity_type
                        && existing.entity_number == ev.entity_number
                        && existing.github_event_id == ev.github_event_id
                }) {
                    *row = ev;
                } else {
                    state.github_events.push(ev);
                    inserted += 1;
                }
            }
            for repo in refresh {
                state.refresh_escalations(&repo);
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

    fn list_fleet_escalations<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<fabrica_core::escalations::FleetEscalations, TelemetryStoreError>>
    {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let mut result = FleetEscalations::new();
            for (r, a) in state.fleet_state.keys() {
                if repo.is_some_and(|v| v != r) || agent.is_some_and(|v| v != a) {
                    continue;
                }
                let mut outstanding = state
                    .agent_escalations(r, a)
                    .filter(|e| e.status == EscalationStatus::Outstanding);
                if let Some(first) = outstanding.next() {
                    result.insert(
                        (r.clone(), a.clone()),
                        (first.clone().into(), 1 + outstanding.count() as u64),
                    );
                } else if let Some(first) = state.agent_escalations(r, a).next() {
                    result.insert((r.clone(), a.clone()), (first.clone().into(), 0));
                }
            }
            Ok(result)
        })
    }

    fn page_fleet_escalations(
        &self,
        query: FleetEscalationQuery,
    ) -> BoxFuture<'_, Result<FleetEscalationPage, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let mut items = Vec::new();
            let (mut total, mut issue_count) = (0, 0);
            for e in state
                .agent_escalations(&query.repo, &query.agent)
                .filter(|e| e.status == EscalationStatus::Outstanding)
            {
                total += 1;
                issue_count += u64::from(e.issue_number.is_some());
                if items.len() < query.fetch_limit()
                    && query
                        .before
                        .as_ref()
                        .is_none_or(|(at, id)| (e.occurred_at, &e.event_id) < (*at, id))
                {
                    items.push(e.clone().into());
                }
            }
            query.finish(items, total, issue_count)
        })
    }

    fn list_fleet_agents<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<AgentFleetStateRecord>, TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            if state.fleet_agent_read_failures > 0 {
                state.fleet_agent_read_failures -= 1;
                return Err(TelemetryStoreError::Query("snapshot unavailable".into()));
            }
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

    fn get_workflow_run_events<'a>(
        &'a self,
        repo: &'a str,
        workflow: &'a WorkflowId,
        workflow_run_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let key = (
                workflow.clone(),
                repo.to_string(),
                workflow_run_id.to_string(),
            );
            let Some(unit) = state.topology.get(&key) else {
                return Ok(Vec::new());
            };
            let mut events: Vec<_> = unit
                .run_event_indices
                .iter()
                .map(|&i| state.events[i].clone())
                .collect();
            events.sort_by_key(|e| (e.record.ts, e.seq));
            Ok(events)
        })
    }

    fn write_unit_topology_projection<'a>(
        &'a self,
        projection: &'a UnitTopologyProjection,
        lifecycle: Option<&'a IssueLifecycleSummary>,
        mode: TopologyWrite,
    ) -> BoxFuture<'a, Result<bool, TelemetryStoreError>> {
        Box::pin(async move {
            let mut state = self.inner.lock().unwrap();
            let key = (
                projection.workflow.clone(),
                projection.repo.clone(),
                projection.unit_key.clone(),
            );
            if let TopologyWrite::ReworkOnly(previous) = &mode {
                let Some(summary) = lifecycle else {
                    return Err(TelemetryStoreError::Validation(
                        "missing rework lifecycle".into(),
                    ));
                };
                projection.validate_lifecycle(summary)?;
                if !previous.needs_rework_backfill()
                    || state
                        .lifecycles
                        .get(&(summary.repo.clone(), summary.issue_number))
                        != Some(previous.as_ref())
                {
                    return Ok(false);
                }
                state.upsert_lifecycle(summary)?;
                return Ok(true);
            }
            if let TopologyWrite::Backfill(previous) = mode {
                if state.topology.get(&key).is_none_or(|unit| {
                    unit.projection.is_some() || unit.issue_number != projection.issue_number
                }) {
                    return Ok(false);
                }
                if let Some(summary) = lifecycle
                    && state
                        .lifecycles
                        .get(&(summary.repo.clone(), summary.issue_number))
                        != previous.as_deref()
                {
                    return Ok(false);
                }
            }
            if let Some(summary) = lifecycle {
                projection.validate_lifecycle(summary)?;
                state.upsert_lifecycle(summary)?;
            }
            let unit = state.topology.entry(key).or_default();
            unit.issue_number = projection.issue_number;
            unit.projection = Some(projection.clone());
            Ok(true)
        })
    }

    fn list_observed_workflows<'a>(
        &'a self,
        range: &'a TimeRangeQuery,
    ) -> BoxFuture<'a, Result<Vec<ObservedWorkflow>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let mut observed = BTreeMap::new();
            for ((workflow, repo, _), unit) in &state.topology {
                if range.repo.as_ref().is_some_and(|r| r != repo) {
                    continue;
                }
                let Some(at) = unit.matching_activity(range, None, |_| {}) else {
                    continue;
                };
                let entry = observed
                    .entry(workflow)
                    .or_insert_with(|| ObservedWorkflow {
                        workflow: workflow.clone(),
                        observed_unit_count: 0,
                        last_activity_at: at,
                    });
                entry.observed_unit_count += 1;
                entry.last_activity_at = entry.last_activity_at.max(at);
            }
            Ok(observed.into_values().collect())
        })
    }

    fn query_topology_projections<'a>(
        &'a self,
        query: &'a TopologyQuery,
        unit_limit: usize,
    ) -> BoxFuture<'a, Result<TopologyProjectionPage, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let limit = unit_limit.min(MAX_TOPOLOGY_UNITS);
            let mut recent = BTreeMap::new();
            let mut models = BTreeSet::new();
            let mut page = TopologyProjectionPage::default();
            let start = (query.workflow.clone(), String::new(), String::new());
            for ((workflow, repo, key), unit) in state.topology.range(start..) {
                if *workflow != query.workflow {
                    break;
                }
                let Some(projection) = &unit.projection else {
                    continue;
                };
                if query.range.repo.as_ref().is_some_and(|r| r != repo)
                    || (query.status == TopologyStatus::Completed && !unit.completed)
                    || (query.status == TopologyStatus::Active && unit.completed)
                {
                    continue;
                }
                let activity =
                    unit.matching_activity(&query.range, query.model.as_deref(), |name| {
                        if projection.has_runner_telemetry {
                            models.insert(name.to_string());
                        }
                    });
                let Some(at) = activity else { continue };
                if !projection.has_runner_telemetry {
                    page.untracked_units_excluded += 1;
                    continue;
                }
                recent.insert((Reverse(at), repo, key), projection);
                if recent.len() > limit {
                    recent.pop_last();
                    page.truncated = true;
                }
            }
            let matches = |at, agent: &Option<String>, model: &Option<String>| {
                matches_range(&query.range, at, agent.as_deref())
                    && query
                        .model
                        .as_ref()
                        .is_none_or(|m| Some(m) == model.as_ref())
            };
            for mut unit in recent.into_values().cloned() {
                unit.stage_executions
                    .retain(|v| matches(v.started_at, &v.agent, &v.model));
                unit.transitions
                    .retain(|t| matches(t.occurred_at, &t.agent, &t.model));
                unit.loop_cycles
                    .retain(|c| matches(c.started_at, &c.agent, &c.model));
                page.units.push(unit);
            }
            page.available_models = models.into_iter().collect();
            Ok(page)
        })
    }

    fn topology_backfill_batch<'a>(
        &'a self,
        repos: &'a [String],
        after: Option<&'a TopologyBackfillUnit>,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<TopologyBackfillUnit>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            Ok(state
                .topology
                .iter()
                .filter(|((workflow, r, key), unit)| {
                    (unit.projection.is_none()
                        || unit.issue_number.is_some_and(|n| {
                            state.lifecycles.get(&(r.clone(), n)).is_some_and(|lc| {
                                lc.workflow == *workflow
                                    && lc.issue_trace_id == *key
                                    && lc.needs_rework_backfill()
                            })
                        }))
                        && (repos.is_empty() || repos.contains(r))
                        && after.is_none_or(|a| {
                            (workflow, r, key) > (&a.workflow, &a.repo, &a.unit_key)
                        })
                })
                .take(limit)
                .map(|((workflow, repo, key), unit)| TopologyBackfillUnit {
                    repo: repo.clone(),
                    workflow: workflow.clone(),
                    unit_key: key.clone(),
                    issue_number: unit.issue_number,
                    rework_only: unit.projection.is_some(),
                })
                .collect())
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
                            || (e.entity_type == "pr"
                                && linked_pr == Some(e.entity_number)
                                && e.github_event_id
                                    != format!("snapshot:pr:{}:merged", e.entity_number)))
                })
                .cloned()
                .collect();
            list.sort_by(StoredGitHubTimelineEvent::cmp_replay_order);
            Ok(list)
        })
    }

    fn list_pr_issue_candidates<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
    ) -> BoxFuture<'a, Result<BTreeSet<u64>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            let runner = state
                .events
                .iter()
                .map(|e| &e.record)
                .filter(|e| e.repo == repo && e.pr_number == Some(pr))
                .filter_map(|e| e.issue_number.filter(|n| *n > 0));
            let github = state
                .github_events
                .iter()
                .filter(|e| {
                    e.repo == repo
                        && e.entity_type == "issue"
                        && e.entity_number != pr
                        && e.pr_number == Some(pr)
                        && e.event_type.eq_ignore_ascii_case("connected")
                })
                .map(|e| e.entity_number);
            Ok(runner.chain(github).collect())
        })
    }

    fn list_github_work_events<'a>(
        &'a self,
        repo: &'a str,
        numbers: &'a [u64],
    ) -> BoxFuture<'a, Result<Vec<StoredGitHubTimelineEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            if numbers.is_empty() {
                return Ok(Vec::new());
            }
            let numbers: BTreeSet<_> = numbers.iter().copied().collect();
            let state = self.inner.lock().unwrap();
            Ok(state
                .github_events
                .iter()
                .filter(|e| {
                    e.repo == repo
                        && matches!(e.entity_type.as_str(), "issue" | "pr")
                        && matches!(
                            e.event_type.as_str(),
                            "labeled" | "unlabeled" | "closed" | "reopened" | "merged" | "reviewed"
                        )
                        && (numbers.contains(&e.entity_number)
                            || (e.event_type == "merged"
                                && e.pr_number.is_some_and(|n| numbers.contains(&n))))
                })
                .cloned()
                .collect())
        })
    }

    fn list_issue_lifecycles_scoped<'a>(
        &'a self,
        query: &'a IssuesQuery,
        pagination: &'a PaginationQuery,
        keys: Option<&'a BTreeSet<IssueLifecycleKey>>,
    ) -> BoxFuture<'a, Result<IssuesListResponse, TelemetryStoreError>> {
        fn key(item: &IssueLifecycleSummary) -> (Reverse<DateTime<Utc>>, &str, Reverse<u64>) {
            (
                Reverse(item.effective_recency_at()),
                &item.repo,
                Reverse(item.issue_number),
            )
        }

        Box::pin(async move {
            let cursor = query.decode_cursor(pagination, LegacyIssuesCursor::Delimited)?;
            if pagination.limit == Some(0) {
                return Ok(IssuesListResponse::default());
            }

            let state = self.inner.lock().unwrap();
            let limit = pagination.limit.unwrap_or(50);
            let role_filter = query.role.unwrap_or_default();
            let statuses = normalize_issue_lifecycle_statuses(&query.statuses);
            let mut matched: Vec<IssueLifecycleSummary> = state
                .lifecycles
                .iter()
                .filter(|(key, _)| keys.is_none_or(|keys| keys.contains(*key)))
                .map(|(_, item)| item)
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

            if let Some(cursor) = cursor {
                let after = (
                    Reverse(cursor.updated_at),
                    cursor.repo.as_str(),
                    Reverse(cursor.issue_number.unsigned_abs()),
                );
                matched.retain(|item| key(item) > after);
            }
            matched.sort_by(|a, b| key(a).cmp(&key(b)));
            query.finish_page(matched, limit)
        })
    }

    fn activity_spend<'a>(
        &'a self,
        query: &'a ActivitySpendQuery,
    ) -> BoxFuture<'a, Result<ActivitySpendSnapshot, TelemetryStoreError>> {
        use fabrica_core::telemetry::events;
        Box::pin(async move {
            query.validate()?;
            let state = self.inner.lock().unwrap();
            let calls = state
                .events
                .iter()
                .map(|e| &e.record)
                .filter(|e| {
                    e.event == events::COPILOT_COMPLETED
                        && e.workflow.as_str() == DEFAULT_WORKFLOW
                        && (query.from..query.to).contains(&e.ts)
                        && query.repo.as_ref().is_none_or(|r| r == &e.repo)
                        && query.agent.as_ref().is_none_or(|a| a == &e.agent)
                })
                .take(MAX_COST_ROWS + 1)
                .cloned()
                .collect();
            let mut evidence = SpendEvidence::new(calls);
            let replaced: BTreeSet<_> = state
                .events
                .iter()
                .map(|e| &e.record)
                .filter(|e| {
                    e.event == events::DECOMPOSITION_MATERIALIZED
                        && e.workflow.as_str() == DEFAULT_WORKFLOW
                        && e.fields.get("parent_disposition").and_then(|v| v.as_str())
                            == Some("replace_with_children")
                })
                .map(|e| (&e.repo, e.issue_number))
                .collect();
            let keys = evidence
                .lifecycle_keys()
                .into_iter()
                .map(|(repo, issue, trace, pr)| {
                    (repo.to_owned(), issue, trace.map(str::to_owned), pr)
                })
                .collect::<BTreeSet<_>>();
            for lc in state
                .lifecycles
                .values()
                .filter(|lc| lc.workflow.as_str() == DEFAULT_WORKFLOW)
            {
                for key in [
                    (lc.repo.clone(), Some(lc.issue_number), None, None),
                    (lc.repo.clone(), None, Some(lc.issue_trace_id.clone()), None),
                    (lc.repo.clone(), None, None, lc.pr_number),
                ] {
                    if keys.contains(&key) && evidence.lifecycle_limit() > 0 {
                        evidence.add_lifecycle(
                            lc.clone(),
                            replaced.contains(&(&lc.repo, Some(lc.issue_number))),
                        );
                    }
                }
            }
            let threads = evidence.threads();
            let snapshots: BTreeMap<_, _> = state
                .github_events
                .iter()
                .filter_map(|ev| Some(((&ev.repo, snapshot_pr(ev)?), ev.occurred_at)))
                .collect();
            for (repo, kind, n) in &threads {
                if *kind == "pr"
                    && evidence.remaining() > 0
                    && let Some(at) = state
                        .merge_ci
                        .get(&MergeKey {
                            repo: repo.clone(),
                            pr_number: *n,
                        })
                        .and_then(Option::as_ref)
                        .and_then(|u| u.evidence.delivery.as_ref())
                        .map(|d| d.merged_at)
                        .or_else(|| snapshots.get(&(repo, *n)).copied())
                {
                    evidence.add_merge(repo.clone(), *n, at);
                }
            }
            for ev in &state.github_events {
                if evidence.remaining() > 0
                    && matches!(ev.event_type.as_str(), "closed" | "reopened" | "merged")
                    && threads.contains(&(
                        ev.repo.clone(),
                        ev.entity_type.as_str(),
                        ev.entity_number,
                    ))
                {
                    evidence.add_transition(ev);
                }
            }
            Ok(evidence.finish(query.clone(), state.next_seq))
        })
    }

    fn delivery_costs<'a>(
        &'a self,
        query: &'a DeliveryCostQuery,
    ) -> BoxFuture<'a, Result<DeliveryCostSnapshot, TelemetryStoreError>> {
        Box::pin(async move {
            query.validate()?;
            let state = self.inner.lock().unwrap();
            let mut prs = BTreeMap::new();
            let mut traces = BTreeMap::new();
            let mut units = Vec::new();
            for lc in state.lifecycles.values().filter(|lc| {
                lc.status == IssueLifecycleStatus::Merged
                    && lc.workflow.as_str() == DEFAULT_WORKFLOW
            }) {
                *prs.entry((&lc.repo, lc.pr_number)).or_insert(0) += 1;
                *traces.entry((&lc.repo, &lc.issue_trace_id)).or_insert(0) += 1;
                if lc
                    .merged_at
                    .is_some_and(|t| t >= query.from && t < query.to)
                    && query.repo.as_ref().is_none_or(|r| r == &lc.repo)
                    && query
                        .author
                        .as_ref()
                        .is_none_or(|a| Some(a) == lc.owner_agent.as_ref())
                {
                    units.push(DeliveryEvidence {
                        lifecycle: lc.clone(),
                        ambiguous: false,
                        backfilling: false,
                        visits: Vec::new(),
                        events: Vec::new(),
                    });
                    if units.len() > MAX_TOPOLOGY_UNITS {
                        return Ok(DeliveryCostSnapshot::calculate(
                            query.clone(),
                            state.next_seq,
                            units,
                        ));
                    }
                }
            }
            let mut by_trace = BTreeMap::new();
            let mut by_pr = BTreeMap::new();
            let mut remaining = MAX_COST_ROWS + 1;
            for (i, unit) in units.iter_mut().enumerate() {
                let lc = &unit.lifecycle;
                let key = (
                    lc.workflow.clone(),
                    lc.repo.clone(),
                    lc.issue_trace_id.clone(),
                );
                let indexed = state.topology.get(&key);
                unit.backfilling = indexed.is_some_and(|u| u.projection.is_none());
                unit.ambiguous = prs[&(&lc.repo, lc.pr_number)] > 1
                    || traces[&(&lc.repo, &lc.issue_trace_id)] > 1;
                if unit.ambiguous || !lc.has_runner_telemetry {
                    continue;
                }
                let Some(pr) = lc.pr_number.filter(|n| *n > 0) else {
                    continue;
                };
                by_trace.insert((lc.repo.clone(), lc.issue_trace_id.clone()), i);
                by_pr.insert((lc.repo.clone(), pr), i);
                if let Some(p) = indexed.and_then(|u| u.projection.as_ref()) {
                    for v in p.stage_executions.iter().take(remaining) {
                        unit.visits.push(CostVisit {
                            stage: v.stage.as_ref().map(ToString::to_string),
                            local_checks: v.node_id == "local_checks",
                            started_at: v.started_at,
                            ended_at: v.ended_at,
                            pass: v.pass_kind,
                        });
                        remaining -= 1;
                    }
                }
            }
            for stored in &state.events {
                if remaining == 0 {
                    break;
                }
                let e = &stored.record;
                if e.workflow.as_str() != DEFAULT_WORKFLOW
                    || !matches!(e.event.as_str(), "copilot.invoked" | "copilot.completed")
                {
                    continue;
                }
                let idx = match e.pr_number {
                    Some(pr) => by_pr.get(&(e.repo.clone(), pr)),
                    None => e
                        .issue_trace_id
                        .as_ref()
                        .and_then(|t| by_trace.get(&(e.repo.clone(), t.clone()))),
                };
                if let Some(&i) = idx
                    && Some(e.ts) <= units[i].lifecycle.merged_at
                {
                    units[i].events.push(e.clone());
                    remaining -= 1;
                }
            }
            Ok(DeliveryCostSnapshot::calculate(
                query.clone(),
                state.next_seq,
                units,
            ))
        })
    }

    fn requirement_costs<'a>(
        &'a self,
        query: &'a RequirementCostQuery,
    ) -> BoxFuture<'a, Result<RequirementCostSnapshot, TelemetryStoreError>> {
        Box::pin(async move {
            use fabrica_core::telemetry::events;
            query.validate()?;
            let state = self.inner.lock().unwrap();
            let scope = &query.scope;
            let scoped = |repo: &str| scope.repo.as_ref().is_none_or(|r| r == repo);
            let records = state
                .events
                .iter()
                .map(|s| &s.record)
                .filter(|e| {
                    e.workflow.as_str() == DEFAULT_WORKFLOW
                        && scoped(&e.repo)
                        && e.ts < scope.to
                        && (matches!(
                            e.event.as_str(),
                            events::DECOMPOSITION_STARTED
                                | events::DECOMPOSITION_PROPOSED
                                | events::DECOMPOSITION_CRITIQUE_COMPLETED
                                | events::DECOMPOSITION_APPROVED
                                | events::DECOMPOSITION_MATERIALIZED
                        ) || (e.event == events::MARKER_REJECTED
                            && e.fields.get("marker_kind").is_some_and(|v| v == "lineage")))
                })
                .take(MAX_COST_ROWS + 1)
                .cloned()
                .collect();
            let mut read = RequirementRead::new(query, state.next_seq, records);
            if read.overflow() {
                return Ok(read.finish());
            }
            let earlier: BTreeSet<_> = read.earlier_keys().into_iter().cloned().collect();
            let candidates = state.lifecycles.values().filter(|lc| {
                lc.workflow.as_str() == DEFAULT_WORKFLOW
                    && lc.status == IssueLifecycleStatus::Merged
                    && scoped(&lc.repo)
            });
            let mut prs = BTreeMap::new();
            let mut traces = BTreeMap::new();
            for lc in candidates.clone() {
                *prs.entry((&lc.repo, lc.pr_number)).or_insert(0) += 1;
                *traces.entry((&lc.repo, &lc.issue_trace_id)).or_insert(0) += 1;
            }
            for lc in candidates.filter(|lc| {
                lc.merged_at.is_some_and(|t| {
                    t < scope.to
                        && (t >= scope.from
                            || earlier.contains(&(lc.repo.clone(), lc.issue_number)))
                })
            }) {
                let key = (
                    lc.workflow.clone(),
                    lc.repo.clone(),
                    lc.issue_trace_id.clone(),
                );
                read.add_delivery(DeliveryEvidence {
                    lifecycle: lc.clone(),
                    ambiguous: prs[&(&lc.repo, lc.pr_number)] > 1
                        || traces[&(&lc.repo, &lc.issue_trace_id)] > 1,
                    backfilling: state
                        .topology
                        .get(&key)
                        .is_some_and(|u| u.projection.is_none()),
                    visits: Vec::new(),
                    events: Vec::new(),
                });
                if read.overflow() {
                    return Ok(read.finish());
                }
            }
            read.select();
            let mut remaining = read.remaining();
            let mut sources = read.sources();
            let mut by_pr = BTreeMap::new();
            let mut by_trace = BTreeMap::new();
            for (i, source) in sources.iter().enumerate() {
                by_trace.insert((source.repo.clone(), source.trace.clone()), i);
                if let Some(pr) = source.pr {
                    by_pr.insert((source.repo.clone(), pr), i);
                }
            }
            for e in state.events.iter().map(|s| &s.record).filter(|e| {
                e.workflow.as_str() == DEFAULT_WORKFLOW
                    && matches!(
                        e.event.as_str(),
                        events::COPILOT_INVOKED | events::COPILOT_COMPLETED
                    )
            }) {
                let index = match e.pr_number {
                    Some(pr) => by_pr.get(&(e.repo.clone(), pr)),
                    None => e
                        .issue_trace_id
                        .as_ref()
                        .and_then(|t| by_trace.get(&(e.repo.clone(), t.clone()))),
                };
                if let Some(&i) = index
                    && e.ts <= sources[i].through
                {
                    sources[i].events.push(e.clone());
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
            Ok(read.finish())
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
        Box::pin(async move { self.inner.lock().unwrap().upsert_lifecycle(summary) })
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
            if removed_lifecycle {
                state.refresh_escalations(repo);
            }
            state
                .topology
                .retain(|(_, r, _), unit| !(r == repo && unit.issue_number == Some(issue_number)));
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
                        existing
                            .issue_trace_id
                            .clone_from(&participant.issue_trace_id);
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

    fn list_issue_authors_for_keys<'a>(
        &'a self,
        keys: &'a BTreeSet<IssueLifecycleKey>,
    ) -> BoxFuture<'a, Result<Vec<IssueParticipantRecord>, TelemetryStoreError>> {
        Box::pin(async move {
            let state = self.inner.lock().unwrap();
            Ok(state
                .participants
                .values()
                .filter(|p| {
                    p.role == AgentIssueRole::Author
                        && keys.contains(&(p.repo.clone(), p.issue_number))
                })
                .cloned()
                .collect())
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

#[cfg(test)]
pub(crate) fn dt(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .with_timezone(&Utc)
}

#[cfg(test)]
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

#[cfg(test)]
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
#[cfg(test)]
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
        revision: None,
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

#[cfg(test)]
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
#[cfg(test)]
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
#[cfg(test)]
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

#[cfg(test)]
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
    use crate::reconciler::{IssueEvidence, materialize_issue_projection};
    use fabrica_core::telemetry::WorkflowId;
    use fabrica_core::telemetry_api::{
        IssueLifecycleStatus, SpanPassKind, TopologyEdgeKind, TopologyLoopKind,
        WorkflowLoopCycleItem, WorkflowStageExecutionRecord, WorkflowTransitionItem,
    };

    fn projection(num: u64, time: DateTime<Utc>) -> UnitTopologyProjection {
        let agent = Some("author".to_string());
        let model = Some(format!("model-{num}"));
        UnitTopologyProjection {
            repo: "octo/demo".into(),
            workflow: WorkflowId::default(),
            unit_key: format!("trace-{num}"),
            issue_number: Some(num),
            has_runner_telemetry: true,
            stage_executions: vec![WorkflowStageExecutionRecord {
                visit_index: 1,
                node_id: "feedback".into(),
                stage: Some(Stage::Feedback.into()),
                agent: agent.clone(),
                model: model.clone(),
                pass_kind: SpanPassKind::BackwardLoop,
                loop_id: Some("review_feedback".into()),
                loop_cycle: Some(1),
                started_at: time,
                ended_at: time + chrono::Duration::seconds(1),
                wall_clock_ms: 1000,
                active_duration_ms: 500,
                ai_credits: 0.25,
            }],
            transitions: vec![WorkflowTransitionItem {
                transition_index: 1,
                from_node: "review".into(),
                to_node: "feedback".into(),
                edge_kind: TopologyEdgeKind::BackwardLoop,
                loop_id: Some("review_feedback".into()),
                loop_cycle: Some(1),
                agent: agent.clone(),
                model: model.clone(),
                occurred_at: time,
            }],
            loop_cycles: vec![WorkflowLoopCycleItem {
                loop_id: "review_feedback".into(),
                loop_kind: TopologyLoopKind::Backward,
                cycle_number: 1,
                trigger_node: "review".into(),
                return_node: "feedback".into(),
                agent,
                model,
                started_at: time,
                ended_at: time + chrono::Duration::seconds(1),
                wall_clock_ms: 1000,
                active_duration_ms: 500,
            }],
        }
    }

    #[tokio::test]
    async fn topology_replacement_is_atomic_idempotent_and_completes_backfill() {
        struct Wrapper(InMemoryTelemetryStore);
        impl TelemetryStore for Wrapper {
            fabrica_core::delegate_telemetry_store!(self => self.0);
        }
        let store = Wrapper(InMemoryTelemetryStore::new());
        let now = dt("2026-12-10T09:00:00Z");
        let original = projection(1, now);
        let (mut summary, _) = materialize_issue_projection(
            &original.repo,
            1,
            &original.unit_key,
            IssueEvidence::default(),
            now,
        );
        store.upsert_issue_lifecycle(&summary).await.unwrap();
        let pending = store.list_topology_backfill_units(None, 1).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].issue_number, Some(1));
        summary.has_runner_telemetry = true;
        for _ in 0..2 {
            store
                .replace_unit_topology_projection(&original, Some(&summary))
                .await
                .unwrap();
        }
        assert_eq!(
            store.list_topology_backfill_units(None, 1).await.unwrap(),
            Vec::new()
        );
        let query = TopologyQuery::default();
        let mut revised = original.clone();
        revised.transitions.clear();
        revised.loop_cycles.clear();
        revised.stage_executions[0].model = Some("replacement".into());
        let mut merged = summary.clone();
        merged.status = IssueLifecycleStatus::Merged;
        store.0.fail_next_lifecycle_upsert("injected failure");
        assert!(
            store
                .replace_unit_topology_projection(&revised, Some(&merged))
                .await
                .is_err()
        );
        assert_eq!(
            store.get_issue_lifecycle(&original.repo, 1).await.unwrap(),
            Some(summary)
        );
        assert_eq!(
            store
                .query_topology_projections(&query, 10)
                .await
                .unwrap()
                .units,
            [original]
        );
        store
            .replace_unit_topology_projection(&revised, Some(&merged))
            .await
            .unwrap();
        let completed = TopologyQuery {
            status: TopologyStatus::Completed,
            ..query
        };
        let page = store
            .query_topology_projections(&completed, 10)
            .await
            .unwrap();
        assert_eq!(page.units, [revised]);
        assert_eq!(page.available_models, ["replacement"]);
        let active = TopologyQuery {
            status: TopologyStatus::Active,
            ..completed
        };
        assert_eq!(
            store
                .query_topology_projections(&active, 10)
                .await
                .unwrap()
                .units,
            Vec::new()
        );
    }

    #[tokio::test]
    async fn workflow_run_events_are_indexed_across_batches_and_scoped_to_repo_and_workflow() {
        let store = InMemoryTelemetryStore::new();
        let now = dt("2026-12-10T09:00:00Z");
        let workflow = WorkflowId::new("security_review").unwrap();
        let mut end = sample_log_record("end", "security_review.completed", now);
        end.issue_number = None;
        end.issue_trace_id = None;
        end.workflow = workflow.clone();
        end.fields.insert("workflow_run_id".into(), json!("run-a"));
        store
            .ingest_events(std::slice::from_ref(&end))
            .await
            .unwrap();
        let mut start = end.clone();
        start.event_id = "start".into();
        start.event = "security_review.started".into();
        start.ts -= chrono::Duration::minutes(1);
        let mut other_repo = end.clone();
        other_repo.event_id = "other-repo".into();
        other_repo.repo = "octo/other".into();
        let mut other_workflow = end.clone();
        other_workflow.event_id = "other-workflow".into();
        other_workflow.workflow = WorkflowId::new("custom").unwrap();
        let mut other_run = end.clone();
        other_run.event_id = "other-run".into();
        other_run
            .fields
            .insert("workflow_run_id".into(), json!("run-b"));
        store
            .ingest_events(&[start, other_repo, other_workflow, other_run, end])
            .await
            .unwrap();
        let events = store
            .get_workflow_run_events("octo/demo", &workflow, "run-a")
            .await
            .unwrap();
        assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), [2, 1]);
        let pending = store
            .list_topology_backfill_units(Some("octo/demo"), 2)
            .await
            .unwrap();
        assert_eq!(pending.len(), 2);
        assert!(
            pending
                .iter()
                .all(|u| u.issue_number.is_none() && u.repo == "octo/demo")
        );
        let mut unit = projection(1, now);
        unit.workflow = workflow.clone();
        unit.issue_number = None;
        unit.unit_key = "run-a".into();
        store
            .replace_unit_topology_projection(&unit, None)
            .await
            .unwrap();
        let query = TopologyQuery {
            workflow,
            status: TopologyStatus::Completed,
            ..Default::default()
        };
        assert_eq!(
            store
                .query_topology_projections(&query, 1)
                .await
                .unwrap()
                .units,
            [unit]
        );
    }

    #[tokio::test]
    async fn topology_queries_filter_rows_before_capping_distinct_recent_units() {
        let store = InMemoryTelemetryStore::new();
        let now = dt("2026-12-10T09:00:00Z");
        let earlier = now - chrono::Duration::minutes(1);
        let mut first = projection(1, earlier);
        first.transitions[0].agent = Some("peer".into());
        let second = projection(2, now);
        let mut other = second.clone();
        other.repo = "octo/other".into();
        let mut custom = second.clone();
        custom.workflow = WorkflowId::new("custom").unwrap();
        for unit in [&first, &second, &other, &custom] {
            store
                .replace_unit_topology_projection(unit, None)
                .await
                .unwrap();
        }
        let range = TimeRangeQuery {
            repo: Some(first.repo.clone()),
            ..Default::default()
        };
        let observed = store.list_observed_workflows(&range).await.unwrap();
        assert_eq!(observed.len(), 2);
        let feature = observed
            .iter()
            .find(|o| o.workflow == first.workflow)
            .unwrap();
        assert_eq!(feature.observed_unit_count, 2);
        assert_eq!(
            feature.last_activity_at,
            second.stage_executions[0].ended_at
        );
        let mut query = TopologyQuery {
            range,
            status: TopologyStatus::Active,
            ..Default::default()
        };
        let page = store.query_topology_projections(&query, 1).await.unwrap();
        assert!(page.truncated);
        assert_eq!(page.units, [second]);
        query.model = Some("model-1".into());
        query.range.agent = Some("author".into());
        let page = store.query_topology_projections(&query, 1).await.unwrap();
        assert!(!page.truncated);
        assert_eq!(page.available_models, ["model-1", "model-2"]);
        first.transitions.clear();
        assert_eq!(page.units, [first]);
        query.range.from = Some(now);
        assert_eq!(
            store
                .query_topology_projections(&query, 1)
                .await
                .unwrap()
                .units,
            Vec::new()
        );
        query.range.from = None;
        query.range.to = Some(earlier);
        query.model = None;
        assert_eq!(
            store
                .query_topology_projections(&query, 10)
                .await
                .unwrap()
                .units
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn untracked_lifecycle_is_excluded_without_consuming_the_unit_cap() {
        let store = InMemoryTelemetryStore::new();
        let now = dt("2026-12-10T09:00:00Z");
        let (summary, untracked) =
            materialize_issue_projection("octo/demo", 1, "trace-1", IssueEvidence::default(), now);
        store
            .replace_unit_topology_projection(&untracked, Some(&summary))
            .await
            .unwrap();
        let tracked = projection(2, now - chrono::Duration::minutes(1));
        store
            .replace_unit_topology_projection(&tracked, None)
            .await
            .unwrap();
        let page = store
            .query_topology_projections(&TopologyQuery::default(), 1)
            .await
            .unwrap();
        assert_eq!(page.untracked_units_excluded, 1);
        assert!(!page.truncated);
        assert_eq!(page.units, [tracked]);
    }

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
            rework_unavailable: false,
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
            revision: None,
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
            rework_unavailable: false,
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
