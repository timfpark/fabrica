use crate::escalations::blocker;
#[cfg(test)]
use crate::output::ReviewVerdict;
use crate::stage::{Stage, StageId};
use crate::telemetry::{
    CiBranchContext, HostProfile, LogRecord, MetricRecord, RevisionStatus, RunnerHeartbeatFields,
    RunnerRevision, RunnerState, WorkflowId, compute_issue_trace_id,
    deserialize_workflow_or_default, event_fields, events, sha256_hex,
    truncate_error_for_heartbeat,
};
pub use crate::topology::{
    IssueLoopSummary, IssuesSortMode, SECURITY_REVIEW_WORKFLOW, SpanPassKind,
    TOPOLOGY_DESCRIPTOR_VERSION, TopologyDescriptor, TopologyDescriptorSource,
    TopologyEdgeDescriptor, TopologyEdgeKind, TopologyEventUnit, TopologyLoopDescriptor,
    TopologyLoopKind, TopologyNodeDescriptor, TopologyNodeKind, TopologyNodeLane, TopologyUnitKind,
    UnitTopologyProjection, WorkflowLoopCycleItem, WorkflowStageExecutionRecord,
    WorkflowTransitionItem, WorkflowUnitAttributionInput, attribute_workflow_unit,
    builtin_topology_descriptor, builtin_topology_descriptors,
    feature_delivery_topology_descriptor, security_review_topology_descriptor,
};
use crate::topology::{
    ResolvedWaitIntervals, UnitAttributionBounds, attribute_unit_with_waits,
    correlate_local_gate_repairs, is_active_command_source, split_spans_with_pass_kind,
};
use crate::webhook::{PendingWebhook, WebhookDelivery, WebhookDeliveryKey, WebhookInsert};
use chrono::{DateTime, Datelike, Duration, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;

mod issues_cursor;
pub use issues_cursor::{IssuesCursor, LegacyIssuesCursor};

/// Type alias for boxed async port futures in `fabrica-core` (keeps the contract crate
/// free of Tokio runtime dependencies).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ---------- Ingestion batch DTOs (ADR 0007 Section 1 & 6) ----------

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct IngestEventsRequest {
    pub events: Vec<LogRecord>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct IngestMetricsRequest {
    pub metrics: Vec<MetricRecord>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct IngestResponse {
    pub accepted: usize,
    pub duplicates: usize,
    pub rejected: usize,
}

/// Result of persisting a validated event batch into [`TelemetryStore`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestEventsOutcome {
    pub response: IngestResponse,
    /// `event_id`s of records newly inserted (non-duplicate) by this call.
    pub accepted_event_ids: Vec<String>,
    /// `(event_id, seq)` pairs for newly inserted records in insertion order.
    pub accepted_event_seqs: Vec<(String, i64)>,
    /// `true` when the store atomically projected `agent_fleet_state`,
    /// `issue_participants`, and `execution_baselines` inside `ingest_events`.
    ///
    /// When `true`, callers such as `TelemetryIngestionService` skip redundant
    /// post-ingest re-projection and publish live SSE `fleet.updated` notifications
    /// directly from [`Self::updated_fleet_states`].
    pub projections_applied: bool,
    /// Committed `(state, max_seq)` fleet snapshots updated atomically during
    /// `ingest_events`, carrying the maximum accepted `telemetry_events.seq` for each
    /// updated `(repo, agent)` key.
    pub updated_fleet_states: Vec<(AgentFleetStateRecord, Option<i64>)>,
}

// ---------- Fleet liveness model (ADR 0007 Section 2) ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum FleetAgentStatus {
    Active,
    Idle,
    Stale,
    Offline,
    Unmonitored,
}

/// Persisted snapshot row in `agent_fleet_state` keyed by `(repo, agent)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentFleetStateRecord {
    pub repo: String,
    pub agent: String,
    pub run_id: String,
    pub runner_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<RunnerRevision>,
    pub host_profile: HostProfile,
    pub reported_state: RunnerState,
    #[serde(default, deserialize_with = "deserialize_workflow_or_default")]
    pub workflow: WorkflowId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<StageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage_started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub active_issue_count: u32,
    pub polling_interval_seconds: u64,
    pub heartbeat_interval_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_backlog_items: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub last_seen_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped_at: Option<DateTime<Utc>>,
}

/// Computes effective fleet liveness deterministically from `agent_fleet_state`
/// and server time `now` per ADR 0007 Section 2:
/// - `stale_threshold = max(3 * heartbeat_interval_seconds, 90s)`
/// - `offline_threshold = max(10 * heartbeat_interval_seconds, 300s)`
pub fn compute_fleet_liveness(
    state: &AgentFleetStateRecord,
    now: DateTime<Utc>,
) -> FleetAgentStatus {
    if state.stopped_at.is_some() {
        return FleetAgentStatus::Offline;
    }
    if state.heartbeat_interval_seconds == 0 {
        return FleetAgentStatus::Unmonitored;
    }

    let stale_threshold_secs = state.heartbeat_interval_seconds.saturating_mul(3).max(90);
    let offline_threshold_secs = state.heartbeat_interval_seconds.saturating_mul(10).max(300);

    let elapsed_secs = now
        .signed_duration_since(state.last_seen_at)
        .num_seconds()
        .max(0)
        .cast_unsigned();

    if elapsed_secs > offline_threshold_secs {
        FleetAgentStatus::Offline
    } else if elapsed_secs > stale_threshold_secs {
        FleetAgentStatus::Stale
    } else {
        match state.reported_state {
            RunnerState::Active => FleetAgentStatus::Active,
            RunnerState::Idle | RunnerState::Draining => FleetAgentStatus::Idle,
        }
    }
}

/// Query view returned by `GET /v1/fleet/agents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FleetAgentView {
    pub repo: String,
    pub agent: String,
    pub run_id: String,
    pub runner_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<RunnerRevision>,
    #[serde(default)]
    pub revision_status: RevisionStatus,
    /// Last instant the revision classification is supported by fresh evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision_valid_until: Option<DateTime<Utc>>,
    pub status: FleetAgentStatus,
    #[serde(default, deserialize_with = "deserialize_workflow_or_default")]
    pub workflow: WorkflowId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<StageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage_started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_stage_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub active_issue_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_backlog_items: Option<u32>,
    pub host_profile: HostProfile,
    pub last_seen_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Newest outstanding escalation, otherwise the newest known trigger.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub escalation: Option<crate::escalations::FleetEscalationSummary>,
    /// Distinct work items confirmed outstanding, not historical trigger count.
    #[serde(default)]
    pub outstanding_escalation_count: u64,
}

impl FleetAgentView {
    pub fn from_state(state: &AgentFleetStateRecord, now: DateTime<Utc>) -> Self {
        let status = compute_fleet_liveness(state, now);
        let (revision_status, revision_valid_until) = state
            .revision
            .as_ref()
            .map_or((RevisionStatus::Unknown, None), |revision| {
                revision.classify(state.polling_interval_seconds, now)
            });
        let elapsed_stage_ms = if status == FleetAgentStatus::Active {
            state.stage_started_at.map(|started| {
                now.signed_duration_since(started)
                    .num_milliseconds()
                    .max(0)
                    .cast_unsigned()
            })
        } else {
            None
        };

        Self {
            repo: state.repo.clone(),
            agent: state.agent.clone(),
            run_id: state.run_id.clone(),
            runner_version: state.runner_version.clone(),
            revision: state.revision.clone(),
            revision_status,
            revision_valid_until,
            status,
            workflow: state.workflow.clone(),
            stage: state.stage.clone(),
            stage_started_at: state.stage_started_at,
            elapsed_stage_ms,
            issue_number: state.issue_number,
            issue_trace_id: state.issue_trace_id.clone(),
            pr_number: state.pr_number,
            model: state.model.clone(),
            active_issue_count: state.active_issue_count,
            max_active_backlog_items: state.max_active_backlog_items,
            host_profile: state.host_profile.clone(),
            last_seen_at: state.last_seen_at,
            last_error: state.last_error.clone(),
            escalation: None,
            outstanding_escalation_count: 0,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FleetAgentsResponse {
    pub agents: Vec<FleetAgentView>,
}

/// Computes a single rolled-up liveness status for an agent running across one or more
/// repositories, prioritizing active work and actionable staleness over idle/offline rows:
/// `Active > Stale > Idle > Unmonitored > Offline`.
pub fn aggregate_fleet_status(statuses: &[FleetAgentStatus]) -> FleetAgentStatus {
    const fn priority(status: FleetAgentStatus) -> u8 {
        match status {
            FleetAgentStatus::Offline => 0,
            FleetAgentStatus::Unmonitored => 1,
            FleetAgentStatus::Idle => 2,
            FleetAgentStatus::Stale => 3,
            FleetAgentStatus::Active => 4,
        }
    }

    statuses
        .iter()
        .copied()
        .max_by_key(|&s| priority(s))
        .unwrap_or(FleetAgentStatus::Offline)
}

/// Minimum lead time (in seconds) required before a strictly newer heartbeat or stop event
/// from a different `run_id` can replace an existing non-stopped snapshot for the same
/// `(repo, agent)`.
///
/// Prevents a leftover or draining process from an earlier run (for example, during a
/// container rolling restart or runner self-update overlap, or minor clock skew) from
/// overwriting or marking offline the active run's snapshot, while allowing a restarted run
/// to take over promptly after an ungraceful crash.
///
/// # Determinism and flapping limits
///
/// * Heartbeats from different `run_id`s at the exact same timestamp tie-break
///   deterministically by `run_id` (`record.run_id > prev.run_id`), and batch projection
///   ([`project_fleet_events`] / [`project_fleet_states`]) sorts events chronologically before
///   folding so within-batch results are arrival-order independent.
/// * Across separate ingestion batches, because [`AgentFleetStateRecord`] does not track a
///   run start time or monotonic run generation and [`TelemetryStore::upsert_fleet_state`]
///   enforces monotonic `last_seen_at`, two concurrent runs whose timestamps fall within
///   `RUN_TAKEOVER_GRACE_SECONDS` of each other remain arrival-order sensitive.
/// * This window does not prevent steady flapping if a leftover process continues emitting
///   heartbeats offset by more than `RUN_TAKEOVER_GRACE_SECONDS` from the active run's
///   heartbeats; eliminating flapping completely requires run-start/generation metadata in
///   the heartbeat schema or external process fencing.
pub const RUN_TAKEOVER_GRACE_SECONDS: i64 = 5;

/// Canonical placeholder `runner_version` used when a `runner.stopped` event arrives before
/// any `runner.heartbeat` has been recorded for `(repo, agent)`, consistent with
/// [`unknown_host_profile`].
pub const UNKNOWN_RUNNER_VERSION: &str = "unknown";

/// Canonical placeholder [`HostProfile`] used when a `runner.stopped` event arrives before
/// any `runner.heartbeat` has been recorded for `(repo, agent)`.
pub fn unknown_host_profile() -> HostProfile {
    HostProfile {
        os: "unknown".to_string(),
        arch: "unknown".to_string(),
        cpu_count: 0,
        containerized: false,
    }
}

/// Sorts fleet lifecycle events into a deterministic chronological fold order so batch
/// projection does not depend on input arrival order.
pub fn sort_fleet_events(records: &mut [&LogRecord]) {
    records.sort_by(|a, b| fleet_event_sort_key(a).cmp(&fleet_event_sort_key(b)));
}

fn fleet_event_sort_key(record: &LogRecord) -> (DateTime<Utc>, u8, &str, &str) {
    let kind_rank = match record.event.as_str() {
        events::RUNNER_HEARTBEAT => 0,
        events::RUNNER_STOPPED => 1,
        _ => 2,
    };
    (
        record.ts,
        kind_rank,
        record.run_id.as_str(),
        record.event_id.as_str(),
    )
}

fn resolve_fleet_issue_trace_id(record: &LogRecord) -> Option<String> {
    record
        .issue_trace_id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .or_else(|| {
            record
                .issue_number
                .map(|n| compute_issue_trace_id(&record.repo, n))
        })
}

/// Projects a single [`LogRecord`] (`runner.heartbeat` or `runner.stopped`) onto an optional
/// existing [`AgentFleetStateRecord`] for the same `(repo, agent)` key.
///
/// Returns `Some(updated)` when the event advances or replaces the agent's live snapshot, or
/// `None` when the event is unrelated, malformed, strictly older than `existing.last_seen_at`,
/// or an overlapping heartbeat or stop event from a different `run_id` within
/// [`RUN_TAKEOVER_GRACE_SECONDS`] of a non-stopped snapshot.
pub fn project_fleet_event(
    existing: Option<&AgentFleetStateRecord>,
    record: &LogRecord,
) -> Option<AgentFleetStateRecord> {
    if record.repo.trim().is_empty() || record.agent.trim().is_empty() {
        return None;
    }

    match record.event.as_str() {
        events::RUNNER_HEARTBEAT => project_fleet_heartbeat(existing, record),
        events::RUNNER_STOPPED => project_fleet_stopped(existing, record),
        _ => None,
    }
}

fn project_fleet_heartbeat(
    existing: Option<&AgentFleetStateRecord>,
    record: &LogRecord,
) -> Option<AgentFleetStateRecord> {
    if let Some(prev) = existing {
        if record.ts < prev.last_seen_at {
            return None;
        }
        if let Some(stopped_at) = prev.stopped_at {
            if record.run_id == prev.run_id && record.ts <= stopped_at {
                return None;
            }
        } else if record.run_id != prev.run_id {
            if record.ts == prev.last_seen_at {
                if record.run_id <= prev.run_id {
                    return None;
                }
            } else if record.ts <= prev.last_seen_at + Duration::seconds(RUN_TAKEOVER_GRACE_SECONDS)
            {
                return None;
            }
        }
    }

    let hb: RunnerHeartbeatFields =
        serde_json::from_value(serde_json::Value::Object(record.fields.clone())).ok()?;

    let stage_started_at = if hb.state == RunnerState::Active {
        hb.stage_started_at
    } else {
        None
    };

    Some(AgentFleetStateRecord {
        repo: record.repo.clone(),
        agent: record.agent.clone(),
        run_id: record.run_id.clone(),
        runner_version: hb.runner_version,
        revision: hb.revision,
        host_profile: hb.host_profile,
        reported_state: hb.state,
        workflow: record.workflow.clone(),
        stage: record.stage.clone(),
        stage_started_at,
        issue_number: record.issue_number,
        issue_trace_id: resolve_fleet_issue_trace_id(record),
        pr_number: record.pr_number,
        model: hb.model,
        active_issue_count: hb.active_issue_count,
        polling_interval_seconds: hb.polling_interval_seconds,
        heartbeat_interval_seconds: hb.heartbeat_interval_seconds,
        max_active_backlog_items: hb.max_active_backlog_items,
        last_error: hb.last_error.map(|e| truncate_error_for_heartbeat(&e)),
        last_seen_at: record.ts,
        stopped_at: None,
    })
}

fn project_fleet_stopped(
    existing: Option<&AgentFleetStateRecord>,
    record: &LogRecord,
) -> Option<AgentFleetStateRecord> {
    if let Some(prev) = existing {
        if record.ts < prev.last_seen_at {
            return None;
        }
        // Do not let a draining run's overlapping stop within RUN_TAKEOVER_GRACE_SECONDS
        // overwrite an active restarted run, and tie-break simultaneous stops from different
        // runs deterministically by run_id when already stopped.
        if prev.run_id != record.run_id {
            if prev.stopped_at.is_none() {
                if record.ts <= prev.last_seen_at + Duration::seconds(RUN_TAKEOVER_GRACE_SECONDS) {
                    return None;
                }
            } else if record.ts == prev.last_seen_at && record.run_id <= prev.run_id {
                return None;
            }
        }
        let mut next = prev.clone();
        if prev.run_id != record.run_id {
            next.revision = None;
        }
        next.run_id.clone_from(&record.run_id);
        next.workflow.clone_from(&record.workflow);
        next.reported_state = RunnerState::Idle;
        next.stage = None;
        next.stage_started_at = None;
        next.active_issue_count = 0;
        next.last_seen_at = record.ts;
        next.stopped_at = Some(record.ts);
        return Some(next);
    }

    Some(AgentFleetStateRecord {
        repo: record.repo.clone(),
        agent: record.agent.clone(),
        run_id: record.run_id.clone(),
        runner_version: UNKNOWN_RUNNER_VERSION.to_string(),
        revision: None,
        host_profile: unknown_host_profile(),
        reported_state: RunnerState::Idle,
        workflow: record.workflow.clone(),
        stage: None,
        stage_started_at: None,
        issue_number: record.issue_number,
        issue_trace_id: resolve_fleet_issue_trace_id(record),
        pr_number: record.pr_number,
        model: None,
        active_issue_count: 0,
        polling_interval_seconds: 0,
        heartbeat_interval_seconds: 0,
        max_active_backlog_items: None,
        last_error: None,
        last_seen_at: record.ts,
        stopped_at: Some(record.ts),
    })
}

/// Sorts `records` via [`sort_fleet_events`] and folds them onto an optional `existing`
/// [`AgentFleetStateRecord`] for the same `(repo, agent)` key via [`project_fleet_event`].
///
/// Returns `Some(updated)` only if at least one event advanced or replaced the snapshot.
pub fn project_fleet_events(
    existing: Option<&AgentFleetStateRecord>,
    records: &mut [&LogRecord],
) -> Option<AgentFleetStateRecord> {
    sort_fleet_events(records);
    let mut current = existing.cloned();
    let mut changed = false;
    for record in records.iter() {
        if let Some(updated) = project_fleet_event(current.as_ref(), record) {
            current = Some(updated);
            changed = true;
        }
    }
    if changed { current } else { None }
}

/// Projects a stream of [`LogRecord`] events into deterministic sorted `(repo, agent)`
/// [`AgentFleetStateRecord`] snapshots.
pub fn project_fleet_states(records: &[LogRecord]) -> Vec<AgentFleetStateRecord> {
    let mut ordered: Vec<&LogRecord> = records.iter().collect();
    sort_fleet_events(&mut ordered);

    let mut by_key: BTreeMap<(String, String), AgentFleetStateRecord> = BTreeMap::new();

    for record in ordered {
        let key = (record.repo.clone(), record.agent.clone());
        let existing = by_key.get(&key);
        if let Some(updated) = project_fleet_event(existing, record) {
            by_key.insert(key, updated);
        }
    }

    by_key.into_values().collect()
}

// ---------- Stored records & query DTOs (ADR 0007 Section 1 & 6) ----------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeRangeQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<DateTime<Utc>>,
}

/// Correlation key selecting telemetry events belonging to a specific repository work item.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum EventWorkItemFilter {
    Pr {
        repo: String,
        pr_number: u64,
    },
    IssueTrace {
        repo: String,
        issue_trace_id: String,
    },
    Issue {
        repo: String,
        issue_number: u64,
    },
}

/// Role an agent played on a tracked issue/PR (`issue_participants` table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AgentIssueRole {
    Author,
    Reviewer,
}

/// Query filter for `/v1/issues?agent=<actor>&role=...`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AgentRoleFilter {
    #[default]
    Any,
    Author,
    Reviewer,
}

/// Work-level filter independent of lifecycle status and current fleet assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum IssueEscalationFilter {
    Outstanding,
}

/// Query parameters for `GET /v1/issues`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuesQuery {
    #[serde(flatten)]
    pub range: TimeRangeQuery,
    #[serde(default)]
    pub sort: IssuesSortMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statuses: Vec<IssueLifecycleStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<AgentRoleFilter>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaginationQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct StoredTelemetryEvent {
    pub seq: i64,
    pub record: LogRecord,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EventsPageResponse {
    pub events: Vec<StoredTelemetryEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Persisted participation row in `issue_participants` keyed by `(repo, issue_number, agent, role)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueParticipantRecord {
    pub repo: String,
    pub issue_number: u64,
    pub issue_trace_id: String,
    pub agent: String,
    pub role: AgentIssueRole,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
}

/// Derives an [`IssueParticipantRecord`] (`author` or `reviewer`) from a canonical runner event
/// when the record attributes work on a specific issue to an agent.
pub fn derive_issue_participant(record: &LogRecord) -> Option<IssueParticipantRecord> {
    if record.repo.trim().is_empty() || record.agent.trim().is_empty() {
        return None;
    }
    let issue_number = record.issue_number?;

    if matches!(
        record.event.as_str(),
        events::RUNNER_STARTED
            | events::RUNNER_HEARTBEAT
            | events::RUNNER_STOPPED
            | events::TELEMETRY_SHIP_DROPPED
            | events::LOCK_ACQUIRED
            | events::LOCK_CONTENTION
            | events::LOCK_RELEASED
            | events::LOCK_STALE_DELETED
            | events::LOCK_OWNERSHIP_LOST
            | events::LOCK_ACQUIRE_EXHAUSTED
            | events::BACKLOG_UPDATED
            | events::BACKLOG_RECONCILED
            | events::BACKLOG_SCHEMA_ERROR
            | events::BACKLOG_ROW_MALFORMED
            | events::BACKLOG_PREREQUISITE_ANOMALY
            | events::BACKLOG_CONFLICT_RETRYING
            | events::BACKLOG_CONFLICT_ABORTED
            | events::BACKLOG_NOT_OWNED
            | events::BACKLOG_VERIFICATION_FAILED
    ) {
        return None;
    }

    let is_pr_claim = record.event == events::WORK_CLAIMED
        && record
            .fields
            .get("target_type")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case("pr"));

    let known_stage = record.stage.as_ref().and_then(StageId::as_known_stage);
    let role = if known_stage == Some(Stage::Review)
        || record.event == events::REVIEW_SUBMITTED
        || is_pr_claim
    {
        AgentIssueRole::Reviewer
    } else if matches!(
        known_stage,
        Some(
            Stage::Readiness
                | Stage::Implementation
                | Stage::Feedback
                | Stage::CiFix
                | Stage::ConflictResolution
                | Stage::Followup
        )
    ) || matches!(
        record.event.as_str(),
        events::WORK_CLAIMED
            | events::PR_OPENED
            | events::FEEDBACK_COMPLETED
            | events::PR_HANDOFF_HUMAN_MERGE
            | events::PR_MERGED
            | events::ISSUE_COMPLETED
    ) {
        AgentIssueRole::Author
    } else {
        return None;
    };

    let issue_trace_id = record
        .issue_trace_id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| compute_issue_trace_id(&record.repo, issue_number));

    Some(IssueParticipantRecord {
        repo: record.repo.clone(),
        issue_number,
        issue_trace_id,
        agent: record.agent.clone(),
        role,
        first_seen_at: record.ts,
        last_seen_at: record.ts,
    })
}

/// Per-agent roster row returned by `GET /v1/agents` (grouped across one or all repositories).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentRosterSummary {
    pub agent: String,
    pub overall_status: FleetAgentStatus,
    pub repos: Vec<String>,
    pub active_issue_count: u32,
    pub authored_issues: u64,
    pub merged_prs: u64,
    pub reviews_submitted: u64,
    pub escalations: u64,
    pub total_ai_credits: f64,
    pub last_seen_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentsSummaryResponse {
    pub agents: Vec<AgentRosterSummary>,
}

/// Per-repository activity breakdown for a single agent in `GET /v1/agents/{agent}/activity`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentRepoActivitySummary {
    pub repo: String,
    pub authored_issues: u64,
    pub merged_prs: u64,
    pub reviews_submitted: u64,
    pub escalations: u64,
    pub active_execution_ms: u64,
    pub total_ai_credits: f64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<DateTime<Utc>>,
}

/// Aggregate activity totals across matched repositories in `GET /v1/agents/{agent}/activity`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentActivityTotals {
    pub authored_issues: u64,
    pub merged_prs: u64,
    pub reviews_submitted: u64,
    pub escalations: u64,
    pub active_execution_ms: u64,
    pub total_ai_credits: f64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
}

/// Cross-repo participated issue/PR row in `GET /v1/agents/{agent}/activity`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentIssueWorkItem {
    pub repo: String,
    pub issue_number: u64,
    pub issue_trace_id: String,
    pub roles: Vec<AgentIssueRole>,
    pub status: IssueLifecycleStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    pub updated_at: DateTime<Utc>,
}

/// Cross-repo drill-down response for `GET /v1/agents/{agent}/activity`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentActivityResponse {
    pub agent: String,
    pub overall_status: FleetAgentStatus,
    pub fleet_states: Vec<FleetAgentView>,
    pub repos: Vec<AgentRepoActivitySummary>,
    pub totals: AgentActivityTotals,
    pub recent_issues: Vec<AgentIssueWorkItem>,
    pub recent_events: Vec<StoredTelemetryEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// GitHub serves both kinds of thread at the same timeline endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GitHubTimelineTarget {
    Issue(u64),
    Pr(u64),
}

pub type TimelineRepairKey = (String, GitHubTimelineTarget);

impl GitHubTimelineTarget {
    pub fn entity_type(self) -> &'static str {
        match self {
            Self::Issue(_) => "issue",
            Self::Pr(_) => "pr",
        }
    }

    pub fn from_entity(kind: &str, number: u64) -> Result<Self, TelemetryStoreError> {
        match kind {
            "issue" => Ok(Self::Issue(number)),
            "pr" => Ok(Self::Pr(number)),
            _ => Err(TelemetryStoreError::Validation(
                "invalid timeline entity".into(),
            )),
        }
    }

    pub fn number(self) -> u64 {
        match self {
            Self::Issue(n) | Self::Pr(n) => n,
        }
    }
}

/// Complete history of this thread from inception up to (excluding) `before`.
/// Later or simultaneous transitions may have raced the first page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubTimelineCoverage {
    pub repo: String,
    pub target: GitHubTimelineTarget,
    pub before: DateTime<Utc>,
}

/// One thread's observations. Only a complete, authoritative fetch can identify
/// unambiguous former synthetic connections, keyed by the replacement event ID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitHubTimelineBatch {
    pub events: Vec<StoredGitHubTimelineEvent>,
    /// Only positive coverage permits retiring provisional webhook transitions.
    /// Neither the presence of events nor the cache validator provides coverage.
    pub coverage: Option<GitHubTimelineCoverage>,
    pub legacy_links: BTreeMap<String, LegacyTimelineLink>,
    /// At least one PR's linkage evidence was unavailable. An absent REST
    /// `ETag` alone says nothing about the completeness of this evidence.
    pub incomplete_linkage: bool,
}

impl GitHubTimelineBatch {
    /// An empty complete history can also supersede provisional evidence.
    pub fn replacement_coverage(
        &self,
    ) -> Result<Option<&GitHubTimelineCoverage>, TelemetryStoreError> {
        let Some(coverage) = &self.coverage else {
            return Ok(None);
        };
        if self.incomplete_linkage
            || self.events.iter().any(|event| {
                event.repo != coverage.repo
                    || event.entity_type != coverage.target.entity_type()
                    || event.entity_number != coverage.target.number()
                    || event.is_provisional()
            })
        {
            return Err(TelemetryStoreError::Validation(
                "inconsistent timeline coverage".into(),
            ));
        }
        Ok(Some(coverage))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyTimelineLink {
    pub github_event_id: String,
    pub source_pr: u64,
}

/// Normalized milestone fetched from GitHub (`github_timeline_events` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredGitHubTimelineEvent {
    pub repo: String,
    pub entity_type: String,
    pub entity_number: u64,
    pub github_event_id: String,
    pub event_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_commit_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_reason: Option<String>,
    pub occurred_at: DateTime<Utc>,
}

impl StoredGitHubTimelineEvent {
    pub fn is_transition(&self) -> bool {
        matches!(
            self.event_type.as_str(),
            "labeled" | "unlabeled" | "closed" | "reopened"
        )
    }

    pub fn is_provisional(&self) -> bool {
        self.is_transition()
            && self
                .github_event_id
                .starts_with(crate::webhook::PROVISIONAL_TIMELINE_PREFIX)
    }

    /// Replay within one repository by time, then lexical ID. IDs can repeat across threads.
    pub fn cmp_replay_order(&self, other: &Self) -> std::cmp::Ordering {
        self.occurred_at
            .cmp(&other.occurred_at)
            .then_with(|| self.github_event_id.cmp(&other.github_event_id))
            .then_with(|| self.entity_type.cmp(&other.entity_type))
            .then_with(|| self.entity_number.cmp(&other.entity_number))
    }

    pub fn is_issue_triage_removal(&self) -> bool {
        self.entity_type == "issue"
            && self.event_type.eq_ignore_ascii_case("unlabeled")
            && self
                .label_name
                .as_deref()
                .is_some_and(|label| label.eq_ignore_ascii_case(crate::agent::LABEL_NEEDS_TRIAGE))
    }
}

/// Normalized projection of `command.completed`, `ci.check.completed`, and `ci.run.completed`.
///
/// For `source = "ci_run"` rows projected from `ci.run.completed`, `duration_ms` stores the
/// aggregate CI wall-clock wait time (`wait_ms`, falling back to `ci_wait_ms` and then
/// `duration_ms`) rather than individual check execution time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionBaselineRecord {
    pub event_id: String,
    pub repo: String,
    #[serde(default)]
    pub agent: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_profile_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_commit_sha: Option<String>,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<String>,
    pub ts: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RepoSyncStatus {
    pub repo: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_synced_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HealthResponse {
    pub status: String,
    pub storage_backend: String,
    pub schema_version: u32,
    pub repo_sync: Vec<RepoSyncStatus>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DurationDistribution {
    pub count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mean_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p50_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p90_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p95_ms: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PhaseBreakdownSummary {
    pub pre_claim_triage_wait_ms: DurationDistribution,
    pub pre_claim_backlog_wait_ms: DurationDistribution,
    pub active_agent_execution_ms: DurationDistribution,
    pub remote_ci_wait_ms: DurationDistribution,
    pub peer_review_queue_wait_ms: DurationDistribution,
    pub human_wait_ms: DurationDistribution,
    pub unattributed_gap_ms: DurationDistribution,
    pub rework_ms: DurationDistribution,
    /// Additive Option A first-pass execution (`active_agent_execution_ms - rework_active_agent_execution_ms`, ADR 0018 §3.3).
    #[serde(default)]
    pub first_pass_active_agent_execution_ms: DurationDistribution,
    /// Additive Option A first-pass remote CI wait (`remote_ci_wait_ms - rework_remote_ci_wait_ms`, ADR 0018 §3.3).
    #[serde(default)]
    pub first_pass_remote_ci_wait_ms: DurationDistribution,
    /// Additive Option A first-pass peer review queue wait (`peer_review_queue_wait_ms - rework_peer_review_queue_wait_ms`, ADR 0018 §3.3).
    #[serde(default)]
    pub first_pass_peer_review_queue_wait_ms: DurationDistribution,
    /// Disjoint backward-loop rework share of `active_agent_execution_ms` (ADR 0018 §3.3).
    #[serde(default)]
    pub rework_active_agent_execution_ms: DurationDistribution,
    /// Disjoint backward-loop rework share of `remote_ci_wait_ms` (ADR 0018 §3.3).
    #[serde(default)]
    pub rework_remote_ci_wait_ms: DurationDistribution,
    /// Disjoint backward-loop rework share of `peer_review_queue_wait_ms` (ADR 0018 §3.3).
    #[serde(default)]
    pub rework_peer_review_queue_wait_ms: DurationDistribution,
    /// Non-additive Copilot LLM time across all passes including rework, per tracked merge
    /// with a measured Copilot completion through the merge.
    #[serde(default)]
    pub copilot_llm_ms: DurationDistribution,
    /// Non-additive local check time across all passes including rework, per tracked merge
    /// with a measured command completion through the merge.
    #[serde(default)]
    pub local_checks_ms: DurationDistribution,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ActiveWorkSummary {
    pub issue_count: u64,
    pub in_progress_count: u64,
    pub awaiting_human_merge_count: u64,
    pub escalated_count: u64,
    pub total_active_agent_execution_ms: u64,
    pub total_human_wait_ms: u64,
}

/// Per-repository live CONWIP capacity rollup reported on `GET /v1/kpis/summary` (ADR 0018 §3.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RepoConwipCapacity {
    pub repo: String,
    pub active_conwip: u64,
    pub in_flight_count: u64,
    pub awaiting_human_merge_count: u64,
    pub escalated_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_backlog_items: Option<u32>,
    pub cap_conflict: bool,
    pub over_capacity: bool,
}

/// Aggregate repository-scoped live CONWIP capacity rollup on `GET /v1/kpis/summary` (ADR 0018 §3.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ConwipCapacitySummary {
    pub active_conwip: u64,
    pub in_flight_count: u64,
    pub awaiting_human_merge_count: u64,
    pub escalated_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_backlog_items: Option<u64>,
    pub repos_with_cap: u64,
    pub repos_total: u64,
    pub over_capacity: bool,
    pub repos: Vec<RepoConwipCapacity>,
}

/// Stage 7 coverage and rates per distinct parent in the inclusive completion window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FollowupSummary {
    pub completions: u64,
    /// Parents with a validated proposal count, including zero.
    pub measured_discoveries: u64,
    /// Parents with known successful create counts, including legacy evidence but not skips.
    pub measured_filings: u64,
    pub total_proposed: u64,
    pub total_filed: u64,
    pub mean_proposed: Option<f64>,
    pub mean_filed: Option<f64>,
    pub zero_proposals: u64,
    /// Share of measured discoveries proposing nothing, or null without samples.
    pub zero_proposal_fraction: Option<f64>,
    pub skipped_or_failed: u64,
    pub unknown_discoveries: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct KpisSummaryResponse {
    #[serde(default)]
    pub followups: FollowupSummary,
    pub merged_prs: u64,
    pub human_merged_prs: u64,
    pub lead_time_ms: DurationDistribution,
    pub cycle_time_ms: DurationDistribution,
    pub phase_breakdown: PhaseBreakdownSummary,
    #[serde(default)]
    pub active_work: ActiveWorkSummary,
    pub escalations_by_reason: BTreeMap<String, u64>,
    pub total_ai_credits: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits_per_merge: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_per_merge: Option<f64>,
    pub active_conwip: u64,
    #[serde(default)]
    pub conwip_capacity: ConwipCapacitySummary,
    pub backlog_row_malformed_count: u64,
    pub backlog_prerequisite_anomaly_count: u64,
}

/// Maximum number of contiguous UTC buckets permitted by `GET /v1/kpis/throughput` (ADR 0018 §3.2).
pub const MAX_THROUGHPUT_BUCKETS: usize = 366;

/// Default lookback window in days when `from` is omitted on `GET /v1/kpis/throughput`.
pub const DEFAULT_THROUGHPUT_WINDOW_DAYS: i64 = 30;

/// Time bucket granularity for `GET /v1/kpis/throughput` (ADR 0018 §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ThroughputBucketUnit {
    Hour,
    Day,
    Week,
}

impl ThroughputBucketUnit {
    /// Returns the canonical `snake_case` query/JSON representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
        }
    }

    /// Returns the fixed UTC duration of one bucket of this granularity.
    #[must_use]
    pub const fn duration(self) -> Duration {
        match self {
            Self::Hour => Duration::hours(1),
            Self::Day => Duration::days(1),
            Self::Week => Duration::days(7),
        }
    }
}

impl fmt::Display for ThroughputBucketUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ThroughputBucketUnit {
    type Err = TelemetryStoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "hour" => Ok(Self::Hour),
            "day" => Ok(Self::Day),
            "week" => Ok(Self::Week),
            other => Err(TelemetryStoreError::Validation(format!(
                "unknown throughput bucket unit '{other}'; expected one of: hour, day, week"
            ))),
        }
    }
}

/// Filter and granularity parameters for `GET /v1/kpis/throughput` (ADR 0018 §3.2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThroughputQuery {
    pub repo: Option<String>,
    pub agent: Option<String>,
    pub workflow: Option<WorkflowId>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub bucket: Option<ThroughputBucketUnit>,
}

/// Single UTC-aligned half-open time bucket `[bucket_start, bucket_end)` in
/// `GET /v1/kpis/throughput` (ADR 0018 §3.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ThroughputBucket {
    pub bucket_start: DateTime<Utc>,
    pub bucket_end: DateTime<Utc>,
    pub merged_prs: u64,
    pub autonomous_merged_prs: u64,
    pub human_merged_prs: u64,
    pub is_partial: bool,
}

/// Server-side UTC time-bucketed merge throughput series returned by
/// `GET /v1/kpis/throughput` (ADR 0018 §3.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ThroughputSeriesResponse {
    pub bucket: ThroughputBucketUnit,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub total_merged_prs: u64,
    pub total_autonomous_merged_prs: u64,
    pub total_human_merged_prs: u64,
    pub rate_per_bucket: f64,
    pub autonomous_rate_per_bucket: f64,
    pub human_rate_per_bucket: f64,
    pub buckets: Vec<ThroughputBucket>,
}

/// Lightweight merged-issue projection returned by
/// [`TelemetryStore::list_merged_issue_throughput_records`] for `GET /v1/kpis/throughput`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedIssueThroughputRecord {
    pub repo: String,
    pub issue_number: u64,
    pub issue_trace_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_by: Option<String>,
    /// Effective merge timestamp (`COALESCE(merged_at, closed_at, updated_at)`).
    pub effective_merged_at: DateTime<Utc>,
}

/// Selects the deterministic default [`ThroughputBucketUnit`] for a `[from, to]` span
/// per ADR 0018 §3.2:
/// * `<= 48h` -> `Hour`
/// * `> 48h && <= 45d` -> `Day`
/// * `> 45d` -> `Week`
#[must_use]
pub fn default_throughput_bucket(from: DateTime<Utc>, to: DateTime<Utc>) -> ThroughputBucketUnit {
    let span = to.signed_duration_since(from);
    if span <= Duration::hours(48) {
        ThroughputBucketUnit::Hour
    } else if span <= Duration::days(45) {
        ThroughputBucketUnit::Day
    } else {
        ThroughputBucketUnit::Week
    }
}

/// Checked version of [`floor_utc_bucket`] that returns `None` when flooring to an ISO 8601
/// Monday would underflow [`DateTime::<Utc>::MIN_UTC`].
#[must_use]
pub fn checked_floor_utc_bucket(
    ts: DateTime<Utc>,
    unit: ThroughputBucketUnit,
) -> Option<DateTime<Utc>> {
    match unit {
        ThroughputBucketUnit::Hour => ts
            .date_naive()
            .and_hms_opt(ts.hour(), 0, 0)
            .map(|dt| dt.and_utc()),
        ThroughputBucketUnit::Day => ts.date_naive().and_hms_opt(0, 0, 0).map(|dt| dt.and_utc()),
        ThroughputBucketUnit::Week => {
            let days_since_monday = i64::from(ts.weekday().num_days_from_monday());
            let monday = ts
                .date_naive()
                .checked_sub_signed(Duration::days(days_since_monday))?;
            monday.and_hms_opt(0, 0, 0).map(|dt| dt.and_utc())
        }
    }
}

/// Floors a UTC timestamp to the start of its UTC-aligned bucket:
/// * `Hour`: `YYYY-MM-DDTHH:00:00Z`
/// * `Day`: `YYYY-MM-DDT00:00:00Z`
/// * `Week`: ISO 8601 week starting Monday `00:00:00Z`
///
/// Prefer [`checked_floor_utc_bucket`] for untrusted or extreme boundary timestamps.
#[must_use]
pub fn floor_utc_bucket(ts: DateTime<Utc>, unit: ThroughputBucketUnit) -> DateTime<Utc> {
    checked_floor_utc_bucket(ts, unit).expect("timestamp within representable UTC bucket range")
}

/// Validates `[from, to]` ordering, representable UTC bucket boundaries, and the
/// `MAX_THROUGHPUT_BUCKETS` (`366`) ceiling, returning the exact inclusive count of UTC buckets
/// spanning `floor_utc_bucket(from, unit)` through `floor_utc_bucket(to, unit)`.
pub fn validate_throughput_bucket_count(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    unit: ThroughputBucketUnit,
) -> Result<usize, TelemetryStoreError> {
    if from > to {
        return Err(TelemetryStoreError::Validation(
            "`from` must not be later than `to`".to_string(),
        ));
    }

    let first_start = checked_floor_utc_bucket(from, unit).ok_or_else(|| {
        TelemetryStoreError::Validation(format!(
            "`from` timestamp is outside the representable UTC `{}` bucket range",
            unit.as_str()
        ))
    })?;
    let last_start = checked_floor_utc_bucket(to, unit).ok_or_else(|| {
        TelemetryStoreError::Validation(format!(
            "`to` timestamp is outside the representable UTC `{}` bucket range",
            unit.as_str()
        ))
    })?;
    let step = unit.duration();
    if last_start.checked_add_signed(step).is_none() {
        return Err(TelemetryStoreError::Validation(format!(
            "`to` timestamp is outside the representable UTC `{}` bucket range",
            unit.as_str()
        )));
    }
    let step_secs = step.num_seconds();
    let diff_steps = (last_start.signed_duration_since(first_start)).num_seconds() / step_secs;
    let bucket_count_i64 = diff_steps.checked_add(1).ok_or_else(|| {
        TelemetryStoreError::Validation(format!(
            "requested time range exceeds maximum of {MAX_THROUGHPUT_BUCKETS} `{}` buckets",
            unit.as_str()
        ))
    })?;

    let bucket_count = usize::try_from(bucket_count_i64).unwrap_or(usize::MAX);
    if bucket_count > MAX_THROUGHPUT_BUCKETS {
        return Err(TelemetryStoreError::Validation(format!(
            "requested time range spans {bucket_count_i64} `{}` buckets, which exceeds the \
             maximum of {MAX_THROUGHPUT_BUCKETS}; choose a coarser `bucket` unit or a narrower \
             `[from, to]` window",
            unit.as_str()
        )));
    }

    Ok(bucket_count)
}

/// Computes the exact elapsed window duration in bucket units clamped to at least `1.0`
/// (`max((to - from) / unit_duration, 1.0)`) per ADR 0018 §3.2.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn compute_throughput_window_units(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    unit: ThroughputBucketUnit,
) -> f64 {
    let elapsed = to.signed_duration_since(from);
    let elapsed_secs =
        elapsed.num_seconds() as f64 + f64::from(elapsed.subsec_nanos()) / 1_000_000_000.0;
    let unit_secs = unit.duration().num_seconds() as f64;
    (elapsed_secs / unit_secs).max(1.0)
}

/// Builds a contiguous, zero-filled [`ThroughputSeriesResponse`] over `[from, to]` inclusive
/// from `(effective_merged_at, is_human_merged)` samples.
///
/// Samples outside `[from, to]` are strictly ignored so merges sharing a boundary UTC clock
/// bucket never leak into the window. Leading/trailing buckets clipped by `from` or `to` are
/// marked `is_partial: true`, and headline rates divide by the exact elapsed window duration.
#[allow(clippy::cast_precision_loss)]
pub fn build_throughput_series(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    bucket: Option<ThroughputBucketUnit>,
    samples: &[(DateTime<Utc>, bool)],
) -> Result<ThroughputSeriesResponse, TelemetryStoreError> {
    if from > to {
        return Err(TelemetryStoreError::Validation(
            "`from` must not be later than `to`".to_string(),
        ));
    }

    let unit = bucket.unwrap_or_else(|| default_throughput_bucket(from, to));
    let bucket_count = validate_throughput_bucket_count(from, to, unit)?;
    let first_start = checked_floor_utc_bucket(from, unit).ok_or_else(|| {
        TelemetryStoreError::Validation(format!(
            "`from` timestamp is outside the representable UTC `{}` bucket range",
            unit.as_str()
        ))
    })?;
    let step = unit.duration();
    let step_secs = step.num_seconds();

    let mut buckets = Vec::with_capacity(bucket_count);
    for idx in 0..bucket_count {
        let offset = i64::try_from(idx).expect("idx <= MAX_THROUGHPUT_BUCKETS");
        let delta = offset
            .checked_mul(step_secs)
            .and_then(Duration::try_seconds)
            .ok_or_else(|| {
                TelemetryStoreError::Validation(format!(
                    "requested `{}` bucket range overflows UTC timestamp bounds",
                    unit.as_str()
                ))
            })?;
        let bucket_start = first_start.checked_add_signed(delta).ok_or_else(|| {
            TelemetryStoreError::Validation(format!(
                "requested `{}` bucket range overflows UTC timestamp bounds",
                unit.as_str()
            ))
        })?;
        let bucket_end = bucket_start.checked_add_signed(step).ok_or_else(|| {
            TelemetryStoreError::Validation(format!(
                "requested `{}` bucket end overflows UTC timestamp bounds",
                unit.as_str()
            ))
        })?;
        let is_partial = from > bucket_start || to < bucket_end;
        buckets.push(ThroughputBucket {
            bucket_start,
            bucket_end,
            merged_prs: 0,
            autonomous_merged_prs: 0,
            human_merged_prs: 0,
            is_partial,
        });
    }

    let mut total_merged_prs: u64 = 0;
    let mut total_autonomous_merged_prs: u64 = 0;
    let mut total_human_merged_prs: u64 = 0;

    for &(ts, is_human) in samples {
        if ts < from || ts > to {
            continue;
        }
        let Some(sample_start) = checked_floor_utc_bucket(ts, unit) else {
            continue;
        };
        let idx_i64 = sample_start
            .signed_duration_since(first_start)
            .num_seconds()
            / step_secs;
        if let Ok(idx) = usize::try_from(idx_i64)
            && let Some(slot) = buckets.get_mut(idx)
        {
            slot.merged_prs = slot.merged_prs.saturating_add(1);
            total_merged_prs = total_merged_prs.saturating_add(1);
            if is_human {
                slot.human_merged_prs = slot.human_merged_prs.saturating_add(1);
                total_human_merged_prs = total_human_merged_prs.saturating_add(1);
            } else {
                slot.autonomous_merged_prs = slot.autonomous_merged_prs.saturating_add(1);
                total_autonomous_merged_prs = total_autonomous_merged_prs.saturating_add(1);
            }
        }
    }

    let window_units = compute_throughput_window_units(from, to, unit);

    Ok(ThroughputSeriesResponse {
        bucket: unit,
        from,
        to,
        total_merged_prs,
        total_autonomous_merged_prs,
        total_human_merged_prs,
        rate_per_bucket: (total_merged_prs as f64) / window_units,
        autonomous_rate_per_bucket: (total_autonomous_merged_prs as f64) / window_units,
        human_rate_per_bucket: (total_human_merged_prs as f64) / window_units,
        buckets,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum IssueLifecycleStatus {
    Open,
    InProgress,
    AwaitingReview,
    AwaitingHumanMerge,
    Merged,
    Closed,
    Escalated,
}

impl IssueLifecycleStatus {
    /// Returns the canonical `snake_case` string representation of this status.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::InProgress => "in_progress",
            Self::AwaitingReview => "awaiting_review",
            Self::AwaitingHumanMerge => "awaiting_human_merge",
            Self::Merged => "merged",
            Self::Closed => "closed",
            Self::Escalated => "escalated",
        }
    }
}

impl fmt::Display for IssueLifecycleStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for IssueLifecycleStatus {
    type Err = TelemetryStoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "open" => Ok(Self::Open),
            "in_progress" => Ok(Self::InProgress),
            "awaiting_review" => Ok(Self::AwaitingReview),
            "awaiting_human_merge" => Ok(Self::AwaitingHumanMerge),
            "merged" => Ok(Self::Merged),
            "closed" => Ok(Self::Closed),
            "escalated" => Ok(Self::Escalated),
            other => Err(TelemetryStoreError::Validation(format!(
                "unknown issue lifecycle status '{other}'; expected one of: \
                 open, in_progress, awaiting_review, awaiting_human_merge, merged, closed, escalated"
            ))),
        }
    }
}

/// Deduplicates [`IssueLifecycleStatus`] values while preserving first-seen order.
#[must_use]
pub fn normalize_issue_lifecycle_statuses(
    statuses: &[IssueLifecycleStatus],
) -> Vec<IssueLifecycleStatus> {
    let mut normalized = Vec::with_capacity(statuses.len());
    for &status in statuses {
        if !normalized.contains(&status) {
            normalized.push(status);
        }
    }
    normalized
}

/// Parses a single or comma-separated `status` query parameter into deduplicated
/// [`IssueLifecycleStatus`] values preserving first-seen order.
///
/// Rejects empty tokens (for example `""`, `"in_progress,"`, `",escalated"`, or
/// `"in_progress,,escalated"`) and unknown status names with [`TelemetryStoreError::Validation`].
pub fn parse_issue_lifecycle_statuses(
    raw: &str,
) -> Result<Vec<IssueLifecycleStatus>, TelemetryStoreError> {
    let mut statuses = Vec::new();
    for segment in raw.split(',') {
        let token = segment.trim();
        if token.is_empty() {
            return Err(TelemetryStoreError::Validation(
                "status query parameter must not contain empty tokens".to_string(),
            ));
        }
        let parsed = IssueLifecycleStatus::from_str(token)?;
        if !statuses.contains(&parsed) {
            statuses.push(parsed);
        }
    }
    Ok(statuses)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct IssueLifecycleSummary {
    pub repo: String,
    pub issue_number: u64,
    pub issue_trace_id: String,
    #[serde(default, deserialize_with = "deserialize_workflow_or_default")]
    pub workflow: WorkflowId,
    #[serde(default)]
    pub has_runner_telemetry: bool,
    pub status: IssueLifecycleStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_created_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triage_completed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_claimed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_opened_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lead_time_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_time_ms: Option<u64>,
    pub pre_claim_triage_wait_ms: u64,
    pub pre_claim_backlog_wait_ms: u64,
    pub active_agent_execution_ms: u64,
    pub remote_ci_wait_ms: u64,
    pub peer_review_queue_wait_ms: u64,
    pub human_wait_ms: u64,
    pub unattributed_gap_ms: u64,
    pub rework_ms: u64,
    /// Local replay could not recover a split. Keep the historical total for issue reads.
    #[serde(skip)]
    pub rework_unavailable: bool,
    #[serde(default)]
    pub rework_active_agent_execution_ms: u64,
    #[serde(default)]
    pub rework_remote_ci_wait_ms: u64,
    #[serde(default)]
    pub rework_peer_review_queue_wait_ms: u64,
    pub rework_rounds: u32,
    #[serde(default)]
    pub pre_claim_human_wait_ms: u64,
    #[serde(default)]
    pub first_pass_ms: u64,
    #[serde(default)]
    pub backward_loop_ms: u64,
    #[serde(default)]
    pub intra_phase_loop_ms: u64,
    #[serde(default)]
    pub backward_loop_cycles: u32,
    #[serde(default)]
    pub intra_phase_loop_cycles: u32,
    #[serde(default)]
    pub loop_breakdown: Vec<IssueLoopSummary>,
    pub review_rounds: u32,
    pub escalation_count: u32,
    pub total_ai_credits: f64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub updated_at: DateTime<Utc>,
}

impl IssueLifecycleSummary {
    #[must_use]
    pub fn needs_rework_backfill(&self) -> bool {
        !self.rework_unavailable
            && self.rework_ms > 0
            && self.rework_active_agent_execution_ms == 0
            && self.rework_remote_ci_wait_ms == 0
            && self.rework_peer_review_queue_wait_ms == 0
    }

    /// Returns the effective recency timestamp (`merged_at`, else `closed_at`, else `updated_at`)
    /// used for `/v1/issues` time-window filtering, ordering, and keyset cursor pagination.
    #[must_use]
    pub fn effective_recency_at(&self) -> DateTime<Utc> {
        self.merged_at.or(self.closed_at).unwrap_or(self.updated_at)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct IssuesListResponse {
    pub issues: Vec<IssueLifecycleSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PhaseBucket {
    PreClaimTriageWait,
    PreClaimBacklogWait,
    ActiveAgentExecution,
    RemoteCiWait,
    PeerReviewQueueWait,
    HumanWait,
    UnattributedGap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PhaseSpan {
    pub bucket: PhaseBucket,
    pub start_at: DateTime<Utc>,
    pub end_at: DateTime<Utc>,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<StageId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_kind: Option<SpanPassKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_cycle: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TimelineEntrySource {
    Runner,
    GitHub,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TimelineEntry {
    pub source: TimelineEntrySource,
    pub ts: DateTime<Utc>,
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_or_actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<WorkflowId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<StageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    pub details: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct StageBreakdownItem {
    pub stage: StageId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tier: Option<String>,
    pub invocations: u64,
    pub total_duration_ms: u64,
    pub total_ai_credits: f64,
    /// Invocations with measured AI credits, including zero.
    #[serde(default)]
    pub measured_ai_credits: u64,
    pub total_input_tokens: u64,
    /// Invocations with a measured input token count, including zero.
    #[serde(default)]
    pub measured_input_tokens: u64,
    pub total_output_tokens: u64,
    /// Invocations with a measured output token count, including zero.
    #[serde(default)]
    pub measured_output_tokens: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum FollowupDiscoveryOutcome {
    Measured,
    /// The runner reports skipped and unavailable discovery together.
    SkippedOrFailed,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum FollowupFilingOutcome {
    NotAttempted,
    NotNeeded,
    Filed,
    Partial,
    Failed,
}

/// Stage 7 evidence from the parent completion. Null means unreported, not zero.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct IssueFollowups {
    pub discovery_outcome: FollowupDiscoveryOutcome,
    pub proposed: Option<u64>,
    pub filing_outcome: Option<FollowupFilingOutcome>,
    pub filed: Option<u64>,
    pub issue_numbers: Option<Vec<u64>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct IssueTimelineResponse {
    pub summary: IssueLifecycleSummary,
    #[serde(default)]
    pub followups: IssueFollowups,
    pub entries: Vec<TimelineEntry>,
    pub phase_spans: Vec<PhaseSpan>,
    /// Non-additive portion of `unattributed_gap_ms` spent awaiting Tier 3 reclaim
    /// after the final human blocker was removed. Zero without matching evidence.
    #[serde(default)]
    pub post_escalation_requeue_ms: u64,
    pub stage_breakdown: Vec<StageBreakdownItem>,
    #[serde(default)]
    pub transitions: Vec<WorkflowTransitionItem>,
    #[serde(default)]
    pub loop_cycles: Vec<WorkflowLoopCycleItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ReviewEffectivenessGroup {
    pub author_model: String,
    pub reviewer_model: String,
    pub review_count: u64,
    pub blocking_findings: u64,
    pub non_blocking_findings: u64,
    pub fixed_count: u64,
    pub disputed_count: u64,
    pub deferred_count: u64,
    pub first_pass_approval_rate: f64,
    pub mean_rework_rounds: f64,
    pub review_queue_wait_ms: DurationDistribution,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ReviewsEffectivenessResponse {
    pub groups: Vec<ReviewEffectivenessGroup>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LocksHealthResponse {
    pub acquisitions: u64,
    pub contention_events: u64,
    pub contention_rate: f64,
    pub stale_locks_deleted: u64,
    pub acquire_exhausted_count: u64,
    pub conflict_retries: u64,
    pub lock_wait_ms: DurationDistribution,
    pub lock_hold_ms: DurationDistribution,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CommandBaselineSample {
    pub ts: DateTime<Utc>,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_commit_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CommandBaselineGroup {
    pub repo: String,
    pub command_fingerprint: String,
    pub cache_state: String,
    pub host_profile_hash: String,
    pub branch_context: String,
    pub distribution: DurationDistribution,
    pub recent_samples: Vec<CommandBaselineSample>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CommandBaselinesResponse {
    pub groups: Vec<CommandBaselineGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CiBaselineSample {
    pub ts: DateTime<Utc>,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_commit_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CiBaselineGroup {
    pub repo: String,
    pub check_name: String,
    pub runner_label: String,
    pub branch_context: String,
    pub distribution: DurationDistribution,
    pub recent_samples: Vec<CiBaselineSample>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CiBaselinesResponse {
    pub groups: Vec<CiBaselineGroup>,
}

// ---------- Pure timeline phase-decomposition calculator (ADR 0007 Section 5) ----------

/// Input bundle for pure wall-clock issue timeline decomposition.
#[derive(Debug, Clone)]
pub struct TimelineDecompositionInput {
    pub issue_created_at: DateTime<Utc>,
    pub triage_completed_at: Option<DateTime<Utc>>,
    pub merged_at: Option<DateTime<Utc>>,
    pub closed_at: Option<DateTime<Utc>>,
    /// Optional reference timestamp for still-open issues.
    pub as_of: Option<DateTime<Utc>>,
    pub runner_events: Vec<LogRecord>,
    pub github_events: Vec<StoredGitHubTimelineEvent>,
}

/// Deterministic wall-clock decomposition of an issue's lifecycle (ADR 0007 Section 5).
///
/// All 7 wall-clock phase buckets are strictly clamped to `[issue_created_at, terminal_at]`
/// (or `[issue_created_at, as_of]` for still-open issues), are mutually non-overlapping, and
/// satisfy the additive invariant `sum(7 buckets) == lead_time_ms` when `lead_time_ms` is
/// `Some(lt)` (without distorting `lead_time_ms` or `cycle_time_ms`).
///
/// `cycle_time_ms` remains anchored at the earliest `work.claimed` event (`None` when absent).
/// Accordingly, `sum(5 post-claim buckets) == cycle_time_ms` holds only when no pre-claim
/// `human_wait` (`needs-human` / `needs-clarification`) or Tier 2 `peer_review_queue_wait`
/// interval occurs before `first_claimed_at`; any pre-claim portion of those intervals is
/// subtracted from `pre_claim_backlog_wait_ms` so the 7-bucket `lead_time_ms` sum always holds.
///
/// Post-merge Stage 7 (`followup`) execution after `terminal_at` is excluded from the 7
/// wall-clock buckets and captured orthogonally in `post_merge_agent_execution_ms` (and
/// `copilot_llm_ms`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TimelinePhaseBreakdown {
    pub lead_time_ms: Option<u64>,
    pub cycle_time_ms: Option<u64>,
    pub pre_claim_triage_wait_ms: u64,
    pub pre_claim_backlog_wait_ms: u64,
    pub active_agent_execution_ms: u64,
    pub remote_ci_wait_ms: u64,
    pub peer_review_queue_wait_ms: u64,
    pub human_wait_ms: u64,
    pub unattributed_gap_ms: u64,
    /// Subset of `unattributed_gap_ms`, not an additional wall-clock phase.
    #[serde(default)]
    pub post_escalation_requeue_ms: u64,
    pub copilot_llm_ms: u64,
    pub local_checks_ms: u64,
    /// Orthogonal non-overlapping Stage 7 (`followup`) agent execution (`copilot.completed` and
    /// `runner_gate` intervals) occurring after `terminal_at`, excluded from the 7 wall-clock
    /// phase buckets so `sum(7 buckets) == lead_time_ms` holds.
    #[serde(default)]
    pub post_merge_agent_execution_ms: u64,
    pub rework_ms: u64,
    #[serde(default)]
    pub rework_active_agent_execution_ms: u64,
    #[serde(default)]
    pub rework_remote_ci_wait_ms: u64,
    #[serde(default)]
    pub rework_peer_review_queue_wait_ms: u64,
    pub rework_rounds: u32,
    #[serde(default)]
    pub pre_claim_human_wait_ms: u64,
    #[serde(default)]
    pub first_pass_ms: u64,
    #[serde(default)]
    pub backward_loop_ms: u64,
    #[serde(default)]
    pub intra_phase_loop_ms: u64,
    #[serde(default)]
    pub backward_loop_cycles: u32,
    #[serde(default)]
    pub intra_phase_loop_cycles: u32,
    #[serde(default)]
    pub loop_breakdown: Vec<IssueLoopSummary>,
    #[serde(default)]
    pub stage_executions: Vec<WorkflowStageExecutionRecord>,
    #[serde(default)]
    pub transitions: Vec<WorkflowTransitionItem>,
    #[serde(default)]
    pub loop_cycles: Vec<WorkflowLoopCycleItem>,
    pub spans: Vec<PhaseSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Interval {
    pub(crate) start_ms: i64,
    pub(crate) end_ms: i64,
}

impl Interval {
    pub(crate) fn new(start_ms: i64, end_ms: i64) -> Option<Self> {
        if end_ms > start_ms {
            Some(Self { start_ms, end_ms })
        } else {
            None
        }
    }

    pub(crate) fn clamp(self, min_ms: i64, max_ms: i64) -> Option<Self> {
        Self::new(self.start_ms.max(min_ms), self.end_ms.min(max_ms))
    }

    pub(crate) const fn duration_ms(self) -> u64 {
        (self.end_ms - self.start_ms).cast_unsigned()
    }
}

pub(crate) fn merge_intervals(mut intervals: Vec<Interval>) -> Vec<Interval> {
    if intervals.is_empty() {
        return Vec::new();
    }
    intervals.sort_by_key(|iv| (iv.start_ms, iv.end_ms));
    let mut merged: Vec<Interval> = Vec::with_capacity(intervals.len());
    for iv in intervals {
        if let Some(last) = merged.last_mut()
            && iv.start_ms <= last.end_ms
        {
            last.end_ms = last.end_ms.max(iv.end_ms);
            continue;
        }
        merged.push(iv);
    }
    merged
}

/// Subtracts sorted, non-overlapping `subtract` intervals from sorted, non-overlapping `source`.
pub(crate) fn subtract_intervals(source: &[Interval], subtract: &[Interval]) -> Vec<Interval> {
    let mut result = Vec::new();
    for &src in source {
        let mut cur_start = src.start_ms;
        for &sub in subtract {
            if sub.end_ms <= cur_start {
                continue;
            }
            if sub.start_ms >= src.end_ms {
                break;
            }
            if sub.start_ms > cur_start {
                result.push(Interval {
                    start_ms: cur_start,
                    end_ms: sub.start_ms,
                });
            }
            cur_start = cur_start.max(sub.end_ms);
            if cur_start >= src.end_ms {
                break;
            }
        }
        if cur_start < src.end_ms {
            result.push(Interval {
                start_ms: cur_start,
                end_ms: src.end_ms,
            });
        }
    }
    result
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StagedInterval {
    interval: Interval,
    stage: Option<StageId>,
}

/// Resolves stage-attributed intervals into sorted, mutually non-overlapping spans whose union
/// equals `merge_intervals` of the raw intervals.
///
/// Overlapping or contiguous intervals with the same stage coalesce into one span, while stage
/// boundaries are preserved. When intervals from different stages overlap, stage-attributed
/// intervals take precedence over unattributed ones, then earlier start / shorter end / lexical
/// stage order claims the overlap deterministically so no time is double-counted or dropped.
fn merge_staged_intervals(mut intervals: Vec<StagedInterval>) -> Vec<StagedInterval> {
    if intervals.is_empty() {
        return Vec::new();
    }

    intervals.sort_by(|a, b| {
        a.stage
            .is_none()
            .cmp(&b.stage.is_none())
            .then_with(|| a.interval.start_ms.cmp(&b.interval.start_ms))
            .then_with(|| a.interval.end_ms.cmp(&b.interval.end_ms))
            .then_with(|| {
                a.stage
                    .as_ref()
                    .map(StageId::as_str)
                    .cmp(&b.stage.as_ref().map(StageId::as_str))
            })
    });

    let mut claimed: Vec<Interval> = Vec::new();
    let mut resolved: Vec<StagedInterval> = Vec::with_capacity(intervals.len());

    for item in intervals {
        let remainder = subtract_intervals(&[item.interval], &claimed);
        if remainder.is_empty() {
            continue;
        }
        for piece in remainder {
            resolved.push(StagedInterval {
                interval: piece,
                stage: item.stage.clone(),
            });
        }
        claimed.push(item.interval);
        claimed = merge_intervals(claimed);
    }

    resolved.sort_by_key(|s| (s.interval.start_ms, s.interval.end_ms));

    let mut coalesced: Vec<StagedInterval> = Vec::with_capacity(resolved.len());
    for item in resolved {
        if let Some(last) = coalesced.last_mut()
            && last.stage == item.stage
            && item.interval.start_ms <= last.interval.end_ms
        {
            last.interval.end_ms = last.interval.end_ms.max(item.interval.end_ms);
            continue;
        }
        coalesced.push(item);
    }

    coalesced
}

/// Maximum gap (exclusive, `< 1_000 ms`) between two adjacent same-stage
/// `active_agent_execution` intervals coalesced across pure `unattributed_gap`
/// slivers in [`decompose_issue_timeline`].
pub const ACTIVE_SLIVER_COALESCE_THRESHOLD_MS: u64 = 1_000;

fn intervals_overlap(target: Interval, sorted: &[Interval]) -> bool {
    sorted
        .iter()
        .any(|iv| iv.start_ms < target.end_ms && iv.end_ms > target.start_ms)
}

/// Coalesces adjacent `active_agent_execution` spans belonging to the same explicit `stage`
/// when separated by a sub-second sliver (`< ACTIVE_SLIVER_COALESCE_THRESHOLD_MS`) that does
/// not overlap any higher-precedence wait (`human_wait`, `peer_review_queue_wait`, or
/// `remote_ci_wait`) or extend an interrupted invocation past its last observation.
fn coalesce_active_slivers(
    intervals: Vec<StagedInterval>,
    higher_precedence_waits: &[Interval],
    interruption_points: &[i64],
) -> Vec<StagedInterval> {
    let mut coalesced: Vec<StagedInterval> = Vec::with_capacity(intervals.len());
    for item in intervals {
        if let Some(last) = coalesced.last_mut()
            && matches!((&last.stage, &item.stage), (Some(a), Some(b)) if a == b)
            && let Some(sliver) = Interval::new(last.interval.end_ms, item.interval.start_ms)
            && sliver.duration_ms() < ACTIVE_SLIVER_COALESCE_THRESHOLD_MS
            && !intervals_overlap(sliver, higher_precedence_waits)
            && !interruption_points
                .iter()
                .any(|&ms| (sliver.start_ms..sliver.end_ms).contains(&ms))
        {
            last.interval.end_ms = item.interval.end_ms;
            continue;
        }
        coalesced.push(item);
    }
    coalesced
}

/// On the private, sorted attribution copy only, represent interrupted work at its last
/// heartbeat so stage visits, loop attribution and phase buckets use the same interval.
/// No completion is persisted and no model time or usage is inferred.
pub(crate) fn recover_interrupted_copilot(
    mut records: &mut [LogRecord],
    claim_ms: i64,
    end_at: DateTime<Utc>,
) -> Vec<i64> {
    let mut interruptions = Vec::new();
    'invocations: while let Some((invoked, rest)) = records.split_first_mut() {
        records = rest;
        if invoked.ts > end_at {
            break;
        }
        let start_ms = invoked.ts.timestamp_millis();
        if invoked.event != events::COPILOT_INVOKED
            || invoked.stage.is_none()
            || invoked.agent.is_empty()
            || start_ms < claim_ms
        {
            continue;
        }

        // Lookaheads are disjoint: even another agent's invocation starts a new window.
        let mut last_heartbeat = None;
        for ev in records.iter_mut() {
            if ev.ts > end_at
                || matches!(
                    ev.event.as_str(),
                    events::WORK_CLAIMED
                        | events::STAGE_TRANSITION
                        | events::COPILOT_INVOKED
                        | events::PR_MERGED
                        | events::PR_MERGED_RECONCILED
                        | events::ISSUE_COMPLETED
                        | events::ISSUE_COMPLETED_RECONCILED
                )
            {
                break;
            }
            if ev.agent == invoked.agent && ev.stage == invoked.stage {
                match ev.event.as_str() {
                    events::COPILOT_COMPLETED => continue 'invocations,
                    events::RUNNER_HEARTBEAT => last_heartbeat = Some(ev),
                    _ => {}
                }
            }
        }
        let end_ms = last_heartbeat
            .as_ref()
            .map_or(start_ms, |ev| ev.ts.timestamp_millis());
        interruptions.push(end_ms);
        if let Some(projected) = last_heartbeat
            && let Some(interval) = Interval::new(start_ms, end_ms)
        {
            projected.event = events::COPILOT_COMPLETED.into();
            projected.fields.clear();
            if let Some(model) = invoked.fields.get("model") {
                projected.fields.insert("model".into(), model.clone());
            }
            projected.fields.insert(
                event_fields::DURATION_MS.into(),
                interval.duration_ms().into(),
            );
            projected
                .fields
                .insert(event_fields::COPILOT_LLM_MS.into(), 0.into());
        }
    }
    interruptions
}

pub(crate) fn sum_intervals_ms(intervals: &[Interval]) -> u64 {
    intervals
        .iter()
        .fold(0u64, |acc, iv| acc.saturating_add(iv.duration_ms()))
}

pub(crate) fn ms_to_dt(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
}

pub(crate) fn is_pr_review_claim(ev: &LogRecord) -> bool {
    let target_is_pr = ev
        .fields
        .get("target_type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("pr"));
    let stage_is_review =
        ev.stage.as_ref().and_then(StageId::as_known_stage) == Some(Stage::Review);
    target_is_pr || stage_is_review
}

/// Tier 1 PR reclaims measure resumption, not time waiting for a peer.
/// Older review claims have no tier and still supply a queue wait.
pub fn peer_review_claim_wait_ms(ev: &LogRecord) -> Option<u64> {
    if ev.fields.get("tier").and_then(serde_json::Value::as_u64) == Some(1) {
        return None;
    }
    ev.fields.get(event_fields::QUEUE_WAIT_MS)?.as_u64()
}

/// Inclusive-endpoint CI observation window (`end_ms >= start_ms`), preserving valid
/// zero-duration check completions for chronological ordering and replay deduplication
/// independently of positive-duration [`Interval`] wait accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CiWindow {
    pub(crate) start_ms: i64,
    pub(crate) end_ms: i64,
}

impl CiWindow {
    pub(crate) fn new(start_ms: i64, end_ms: i64) -> Option<Self> {
        if end_ms >= start_ms {
            Some(Self { start_ms, end_ms })
        } else {
            None
        }
    }

    pub(crate) fn into_positive_interval(self) -> Option<Interval> {
        Interval::new(self.start_ms, self.end_ms)
    }
}

pub(crate) fn extract_ci_window(ev: &LogRecord) -> Option<CiWindow> {
    let ev_ms = ev.ts.timestamp_millis();
    let explicit_window = ev
        .fields
        .get(event_fields::CI_STARTED_AT)
        .and_then(serde_json::Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .zip(
            ev.fields
                .get(event_fields::CI_COMPLETED_AT)
                .and_then(serde_json::Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok()),
        )
        .and_then(|(start_dt, end_dt)| {
            CiWindow::new(start_dt.timestamp_millis(), end_dt.timestamp_millis())
        });

    explicit_window.or_else(|| {
        // Canonical field emitted by stage5 is `wait_ms`; keep explicit fallbacks
        // for legacy/synthetic payloads (`ci_wait_ms`, `duration_ms`).
        let wait_ms = ev
            .fields
            .get(event_fields::WAIT_MS)
            .or_else(|| ev.fields.get("ci_wait_ms"))
            .or_else(|| ev.fields.get(event_fields::DURATION_MS))
            .and_then(serde_json::Value::as_u64)?;
        let wait_i64 = i64::try_from(wait_ms).unwrap_or(i64::MAX);
        let start = ev_ms.saturating_sub(wait_i64);
        CiWindow::new(start, ev_ms)
    })
}

pub(crate) fn extract_ci_interval(ev: &LogRecord) -> Option<Interval> {
    extract_ci_window(ev).and_then(CiWindow::into_positive_interval)
}

/// Extracts the active execution interval for a canonical `stage.completed` orchestration event,
/// preferring explicit RFC3339 `started_at`/`completed_at` bounds and falling back to
/// `ev.ts - duration_ms`.
pub(crate) fn extract_stage_completed_interval(ev: &LogRecord) -> Option<Interval> {
    let ev_ms = ev.ts.timestamp_millis();
    let explicit_start = ev
        .fields
        .get(event_fields::STARTED_AT)
        .and_then(serde_json::Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp_millis());
    let explicit_end = ev
        .fields
        .get(event_fields::COMPLETED_AT)
        .and_then(serde_json::Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp_millis());

    let explicit = match (explicit_start, explicit_end) {
        (Some(start_ms), Some(end_ms)) => Interval::new(start_ms, end_ms),
        (Some(start_ms), None) => Interval::new(start_ms, ev_ms),
        (None, Some(end_ms)) => ev
            .fields
            .get(event_fields::DURATION_MS)
            .and_then(serde_json::Value::as_u64)
            .and_then(|dur| {
                let dur_i64 = i64::try_from(dur).unwrap_or(i64::MAX);
                Interval::new(end_ms.saturating_sub(dur_i64), end_ms)
            }),
        (None, None) => None,
    };

    explicit.or_else(|| {
        let dur = ev
            .fields
            .get(event_fields::DURATION_MS)
            .and_then(serde_json::Value::as_u64)?;
        let dur_i64 = i64::try_from(dur).unwrap_or(i64::MAX);
        let start = ev_ms.saturating_sub(dur_i64);
        Interval::new(start, ev_ms)
    })
}

pub(crate) fn collect_human_label_intervals(
    github_events: &[StoredGitHubTimelineEvent],
    min_ms: i64,
    max_ms: i64,
) -> Vec<Interval> {
    let mut intervals = Vec::new();
    let mut open_human_labels = BTreeMap::new();
    for ev in github_events {
        let Some(label) = ev.label_name.as_deref().and_then(blocker) else {
            continue;
        };
        let ts_ms = ev.occurred_at.timestamp_millis();
        // A dual post can carry the same blocker on two independent threads.
        let key = (&ev.entity_type, ev.entity_number, label);
        if ev.event_type.eq_ignore_ascii_case("labeled") {
            open_human_labels.entry(key).or_insert(ts_ms);
        } else if ev.event_type.eq_ignore_ascii_case("unlabeled")
            && let Some(start_ms) = open_human_labels.remove(&key)
            && let Some(iv) = Interval::new(start_ms, ts_ms).and_then(|i| i.clamp(min_ms, max_ms))
        {
            intervals.push(iv);
        }
    }
    for start_ms in open_human_labels.into_values() {
        if let Some(iv) = Interval::new(start_ms, max_ms).and_then(|i| i.clamp(min_ms, max_ms)) {
            intervals.push(iv);
        }
    }
    intervals
}

fn is_issue_claim(ev: &LogRecord) -> bool {
    ev.event == events::WORK_CLAIMED
        && !is_pr_review_claim(ev)
        && ev.issue_number.is_some_and(|n| n > 0)
        && ev.fields.get("target_type").map_or_else(
            || ev.pr_number.is_none(),
            |v| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("issue")),
        )
        && ev
            .fields
            .get("target_number")
            .is_none_or(|v| v.as_u64() == ev.issue_number)
}

/// Replay issue blockers between claims. All releases awaiting the same reclaim
/// have the same right endpoint, so their union starts at the first full clearance.
fn post_escalation_requeue_ms(
    runner: &[LogRecord],
    github: &[StoredGitHubTimelineEvent],
    gaps: &[Interval],
    end_at: DateTime<Utc>,
) -> u64 {
    if gaps.is_empty() {
        return 0;
    }
    let mut records = runner.iter().take_while(|e| e.ts <= end_at);
    let Some(first) = records.find(|e| is_issue_claim(e)) else {
        return 0;
    };
    let mut labels = github
        .iter()
        .filter(|e| {
            e.repo == first.repo
                && e.entity_type == "issue"
                && Some(e.entity_number) == first.issue_number
        })
        .peekable();
    let mut blockers = BTreeSet::new();
    let mut escalated = false;
    let mut released_at = None;
    let mut total = 0;
    for ev in records.filter(|e| {
        e.repo == first.repo
            && e.issue_number == first.issue_number
            && e.ts > first.ts
            && e.issue_trace_id == first.issue_trace_id
    }) {
        let trigger = ev.event == events::ESCALATION_TRIGGERED;
        // Older first claims may lack a target type; never infer a resume or reclaim.
        let tier = ev.fields.get("tier").and_then(serde_json::Value::as_u64);
        let claim = matches!(tier, Some(1 | 3))
            && ev.fields.contains_key("target_type")
            && is_issue_claim(ev);
        if !trigger && !claim {
            continue;
        }
        // Consume tied removals before a trigger: they cannot prove a later release.
        while let Some(change) = labels.next_if(|e| e.occurred_at <= ev.ts) {
            let Some(label) = change.label_name.as_deref().and_then(blocker) else {
                continue;
            };
            if change.event_type.eq_ignore_ascii_case("labeled") {
                blockers.insert(label);
            } else if change.event_type.eq_ignore_ascii_case("unlabeled")
                && blockers.remove(label)
                && blockers.is_empty()
                && escalated
            {
                released_at.get_or_insert(change.occurred_at.timestamp_millis());
                escalated = false;
            }
        }
        if trigger {
            let Some(label) = ev
                .fields
                .get("label")
                .and_then(serde_json::Value::as_str)
                .and_then(blocker)
            else {
                continue;
            };
            blockers.insert(label);
            escalated = true;
            continue;
        }

        // Both tiers consume the episode, but only a Tier 3 reclaim earns requeue time.
        blockers.clear();
        escalated = false;
        if let (Some(3), Some(start)) = (tier, released_at.take()) {
            let end = ev.ts.timestamp_millis();
            let from = gaps.partition_point(|gap| gap.end_ms <= start);
            for gap in gaps[from..].iter().take_while(|gap| gap.start_ms < end) {
                if let Some(overlap) = gap.clamp(start, end) {
                    total += overlap.duration_ms();
                }
            }
        }
    }
    total
}

/// Per-trace, non-additive execution totals. Missing measurements are distinct from zero.
#[derive(Debug, Default)]
pub struct ExecutionDiagnostics {
    pub copilot_llm_ms: Option<u64>,
    pub local_checks_ms: Option<u64>,
}

impl ExecutionDiagnostics {
    /// Accumulates a measured completion and returns its full duration for interval attribution.
    pub fn record_completion(&mut self, event: &LogRecord) -> Option<u64> {
        let millis = |key: &str| event.fields.get(key).and_then(serde_json::Value::as_u64);
        let duration = millis(event_fields::DURATION_MS)?;
        let (total, sample) = match event.event.as_str() {
            events::COPILOT_COMPLETED => {
                let llm = millis(event_fields::COPILOT_LLM_MS).unwrap_or_else(|| {
                    duration
                        .saturating_sub(millis(event_fields::LOCAL_BUILD_MS).unwrap_or(0))
                        .saturating_sub(millis(event_fields::LOCAL_TEST_MS).unwrap_or(0))
                        .saturating_sub(millis(event_fields::LOCAL_CHECK_MS).unwrap_or(0))
                });
                (&mut self.copilot_llm_ms, llm)
            }
            events::COMMAND_COMPLETED => (&mut self.local_checks_ms, duration),
            _ => return None,
        };
        *total = Some(total.unwrap_or(0).saturating_add(sample));
        Some(duration)
    }
}

/// Decomposes sorted runner events and GitHub timeline milestones for an `issue_trace_id`
/// into non-overlapping wall-clock phase buckets strictly clamped to
/// `[issue_created_at, terminal_at]` (or `[issue_created_at, as_of]` while open) per
/// ADR 0007 Section 5—preserving `sum(7 buckets) == lead_time_ms`—plus orthogonal rework
/// and post-merge Stage 7 (`followup`) execution attribution.
pub fn decompose_issue_timeline(input: &TimelineDecompositionInput) -> TimelinePhaseBreakdown {
    let mut breakdown = TimelinePhaseBreakdown::default();

    let created_ms = input.issue_created_at.timestamp_millis();
    let terminal_at = input.merged_at.or(input.closed_at);
    let window_end_at = terminal_at.or(input.as_of);

    let mut runner_events = input.runner_events.clone();
    runner_events.sort_by_key(|e| e.ts);

    let mut github_events = input.github_events.clone();
    github_events.sort_by(StoredGitHubTimelineEvent::cmp_replay_order);

    let first_claimed_ms = runner_events
        .iter()
        .find(|e| e.event == events::WORK_CLAIMED && window_end_at.is_none_or(|end| e.ts <= end))
        .map(|e| e.ts.timestamp_millis().max(created_ms));

    let terminal_ms = terminal_at.map(|dt| dt.timestamp_millis().max(created_ms));
    if let Some(term_ms) = terminal_ms {
        breakdown.lead_time_ms = Some((term_ms - created_ms).cast_unsigned());
        if let Some(claim_ms) = first_claimed_ms {
            breakdown.cycle_time_ms = Some((term_ms.max(claim_ms) - claim_ms).cast_unsigned());
        }
    }

    let Some(end_at) = window_end_at else {
        return breakdown;
    };
    let end_ms = end_at.timestamp_millis().max(created_ms);

    // 1. Pre-claim triage wait (`needs-triage` removal)
    let inferred_triage_end_ms = input
        .triage_completed_at
        .map(|dt| dt.timestamp_millis())
        .or_else(|| {
            github_events
                .iter()
                .find(|ev| ev.is_issue_triage_removal())
                .map(|ev| ev.occurred_at.timestamp_millis())
        });

    let pre_claim_limit_ms = first_claimed_ms.unwrap_or(end_ms).min(end_ms);
    let triage_end_ms =
        inferred_triage_end_ms.map_or(created_ms, |t| t.clamp(created_ms, pre_claim_limit_ms));

    let triage_interval = Interval::new(created_ms, triage_end_ms);
    if let Some(iv) = triage_interval {
        breakdown.pre_claim_triage_wait_ms = iv.duration_ms();
    }

    let pre_claim_backlog_window = Interval::new(triage_end_ms, pre_claim_limit_ms);
    let post_claim_window = Interval::new(pre_claim_limit_ms, end_ms);

    // 2. Collect raw wall-clock intervals across `[triage_end_ms, end_ms]` (human wait & Tier 2
    //    review queue wait) and `[cycle_start_ms, end_ms]` (active execution & remote CI wait),
    //    plus orthogonal post-merge Stage 7 (`followup`) execution after `terminal_at`.
    let mut raw_active: Vec<StagedInterval> = Vec::new();
    let mut raw_post_merge_active = Vec::new();
    let mut raw_ci = Vec::new();
    let mut raw_review_queue = Vec::new();
    let mut raw_human = Vec::new();
    let mut diagnostics = ExecutionDiagnostics::default();

    let interruptions = post_claim_window.map_or_default(|window| {
        recover_interrupted_copilot(&mut runner_events, window.start_ms, end_at)
    });
    let local_repair_origins = correlate_local_gate_repairs(&runner_events);

    for (idx, ev) in runner_events.iter().enumerate() {
        let ev_ms = ev.ts.timestamp_millis();
        if terminal_ms.is_none() && ev_ms > end_ms {
            continue;
        }
        let effective_stage = local_repair_origins[idx]
            .as_deref()
            .and_then(|s| StageId::new(s).ok())
            .or_else(|| ev.stage.clone());
        match ev.event.as_str() {
            events::COPILOT_COMPLETED | events::COMMAND_COMPLETED => {
                if let Some(dur) = diagnostics.record_completion(ev)
                    && (ev.event == events::COPILOT_COMPLETED
                        || ev
                            .fields
                            .get(event_fields::SOURCE)
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(is_active_command_source))
                {
                    let dur_i64 = i64::try_from(dur).unwrap_or(i64::MAX);
                    let start = ev_ms.saturating_sub(dur_i64);
                    if let Some(window) = post_claim_window
                        && let Some(iv) = Interval::new(start, ev_ms)
                            .and_then(|i| i.clamp(window.start_ms, window.end_ms))
                    {
                        raw_active.push(StagedInterval {
                            interval: iv,
                            stage: effective_stage.clone(),
                        });
                    }
                    if let Some(term_ms) = terminal_ms
                        && let Some(iv) = Interval::new(start.max(term_ms), ev_ms)
                    {
                        raw_post_merge_active.push(iv);
                    }
                }
            }
            events::STAGE_COMPLETED => {
                if let Some(iv) = extract_stage_completed_interval(ev) {
                    if let Some(window) = post_claim_window
                        && let Some(clamped) = iv.clamp(window.start_ms, window.end_ms)
                    {
                        raw_active.push(StagedInterval {
                            interval: clamped,
                            stage: effective_stage.clone(),
                        });
                    }
                    if let Some(term_ms) = terminal_ms
                        && let Some(post) = Interval::new(iv.start_ms.max(term_ms), iv.end_ms)
                    {
                        raw_post_merge_active.push(post);
                    }
                }
            }
            events::CI_RUN_COMPLETED => {
                if let Some(window) = post_claim_window
                    && let Some(iv) = extract_ci_interval(ev)
                        .and_then(|i| i.clamp(window.start_ms, window.end_ms))
                {
                    raw_ci.push(iv);
                }
            }
            events::WORK_CLAIMED if is_pr_review_claim(ev) => {
                if let Some(wait_ms) = peer_review_claim_wait_ms(ev) {
                    let wait_i64 = i64::try_from(wait_ms).unwrap_or(i64::MAX);
                    let start = ev_ms.saturating_sub(wait_i64);
                    if let Some(iv) =
                        Interval::new(start, ev_ms).and_then(|i| i.clamp(triage_end_ms, end_ms))
                    {
                        raw_review_queue.push(iv);
                    }
                }
            }
            events::PR_HANDOFF_HUMAN_MERGE => {
                let merge_end = input
                    .merged_at
                    .map_or(end_ms, |dt| dt.timestamp_millis().min(end_ms));
                if let Some(iv) =
                    Interval::new(ev_ms, merge_end).and_then(|i| i.clamp(triage_end_ms, end_ms))
                {
                    raw_human.push(iv);
                }
            }
            _ => {}
        }
    }

    // Human-wait label intervals from GitHub timeline (`needs-clarification`, `needs-human`)
    // preserved across `[triage_end_ms, end_ms]` even before `first_claimed_ms` or when unclaimed.
    raw_human.extend(collect_human_label_intervals(
        &github_events,
        triage_end_ms,
        end_ms,
    ));

    // 3. Merge & enforce non-overlapping precedence across `[triage_end_ms, end_ms]`:
    //    active_agent_execution > human_wait > peer_review_queue_wait > remote_ci_wait
    //    > (pre_claim_backlog_wait | unattributed_gap)
    let active_staged = merge_staged_intervals(raw_active);
    let active = merge_intervals(active_staged.iter().map(|s| s.interval).collect());
    let human = subtract_intervals(&merge_intervals(raw_human), &active);

    let mut claimed = merge_intervals([active.as_slice(), human.as_slice()].concat());
    let review_queue = subtract_intervals(&merge_intervals(raw_review_queue), &claimed);

    claimed = merge_intervals([claimed.as_slice(), review_queue.as_slice()].concat());
    let ci = subtract_intervals(&merge_intervals(raw_ci), &claimed);

    // Coalesce sub-second (< 1_000 ms) slivers between adjacent same-stage active intervals
    // only across pure unattributed gaps, never across higher-precedence waits.
    let waits_claimed =
        merge_intervals([human.as_slice(), review_queue.as_slice(), ci.as_slice()].concat());
    let active_staged = coalesce_active_slivers(active_staged, &waits_claimed, &interruptions);
    let active = merge_intervals(active_staged.iter().map(|s| s.interval).collect());
    claimed = merge_intervals([active.as_slice(), waits_claimed.as_slice()].concat());

    let pre_claim_backlog =
        pre_claim_backlog_window.map_or_default(|w| subtract_intervals(&[w], &claimed));
    let unattributed = post_claim_window.map_or_default(|w| subtract_intervals(&[w], &claimed));

    breakdown.copilot_llm_ms = diagnostics.copilot_llm_ms.unwrap_or(0);
    breakdown.local_checks_ms = diagnostics.local_checks_ms.unwrap_or(0);
    breakdown.pre_claim_backlog_wait_ms = sum_intervals_ms(&pre_claim_backlog);
    breakdown.active_agent_execution_ms = sum_intervals_ms(&active);
    breakdown.human_wait_ms = sum_intervals_ms(&human);
    breakdown.peer_review_queue_wait_ms = sum_intervals_ms(&review_queue);
    breakdown.remote_ci_wait_ms = sum_intervals_ms(&ci);
    breakdown.unattributed_gap_ms = sum_intervals_ms(&unattributed);
    breakdown.post_escalation_requeue_ms =
        post_escalation_requeue_ms(&runner_events, &github_events, &unattributed, end_at);
    breakdown.post_merge_agent_execution_ms =
        sum_intervals_ms(&merge_intervals(raw_post_merge_active));

    // 4. Deterministic ADR 0017 §2 stage, transition, and loop attribution.
    let workflow = runner_events
        .first()
        .map_or_else(WorkflowId::feature_delivery, |e| e.workflow.clone());
    let waits = ResolvedWaitIntervals {
        human: human.clone(),
        review_queue: review_queue.clone(),
        ci: ci.clone(),
    };
    let merged_ms = input
        .merged_at
        .map(|dt| dt.timestamp_millis().max(created_ms));
    let claim_floor_ms = first_claimed_ms.map(|c| c.min(end_ms));
    let details = attribute_unit_with_waits(
        &workflow,
        &runner_events,
        UnitAttributionBounds {
            claim_floor_ms,
            pre_claim_limit_ms: Some(pre_claim_limit_ms),
            merged_ms,
            terminal_ms,
            window_end_ms: end_ms,
        },
        &waits,
    );

    // 5. Split all 7-bucket spans at `pre_claim_limit_ms` and loop boundaries to assign
    //    orthogonal `pass_kind`, `loop_id`, and `loop_cycle` without altering any bucket sum.
    let mut raw_spans: Vec<(PhaseBucket, Interval, Option<StageId>)> = Vec::new();
    if let Some(iv) = triage_interval {
        raw_spans.push((PhaseBucket::PreClaimTriageWait, iv, None));
    }
    for staged in active_staged {
        raw_spans.push((
            PhaseBucket::ActiveAgentExecution,
            staged.interval,
            staged.stage,
        ));
    }
    for (bucket, list) in [
        (PhaseBucket::PreClaimBacklogWait, &pre_claim_backlog),
        (PhaseBucket::HumanWait, &human),
        (PhaseBucket::PeerReviewQueueWait, &review_queue),
        (PhaseBucket::RemoteCiWait, &ci),
        (PhaseBucket::UnattributedGap, &unattributed),
    ] {
        for &iv in list {
            raw_spans.push((bucket, iv, None));
        }
    }
    breakdown.spans =
        split_spans_with_pass_kind(raw_spans, pre_claim_limit_ms, end_ms, &details.loop_cycles);

    // 6. Derive orthogonal pass-kind partition totals and ADR 0018 §3.3 Option A rework
    //    sub-totals directly from attributed `PhaseSpan`s (strictly excluding `local_check_retry`,
    //    `human_wait_ms`, `unattributed_gap_ms`, and post-merge Stage 7 bleed).
    for span in &breakdown.spans {
        match span.pass_kind {
            Some(SpanPassKind::PreClaim) => {
                if span.bucket == PhaseBucket::HumanWait {
                    breakdown.pre_claim_human_wait_ms = breakdown
                        .pre_claim_human_wait_ms
                        .saturating_add(span.duration_ms);
                }
            }
            Some(SpanPassKind::FirstPass) => {
                breakdown.first_pass_ms = breakdown.first_pass_ms.saturating_add(span.duration_ms);
            }
            Some(SpanPassKind::BackwardLoop) => {
                breakdown.backward_loop_ms =
                    breakdown.backward_loop_ms.saturating_add(span.duration_ms);
                match span.bucket {
                    PhaseBucket::ActiveAgentExecution => {
                        breakdown.rework_active_agent_execution_ms = breakdown
                            .rework_active_agent_execution_ms
                            .saturating_add(span.duration_ms);
                    }
                    PhaseBucket::RemoteCiWait => {
                        breakdown.rework_remote_ci_wait_ms = breakdown
                            .rework_remote_ci_wait_ms
                            .saturating_add(span.duration_ms);
                    }
                    PhaseBucket::PeerReviewQueueWait => {
                        breakdown.rework_peer_review_queue_wait_ms = breakdown
                            .rework_peer_review_queue_wait_ms
                            .saturating_add(span.duration_ms);
                    }
                    _ => {}
                }
            }
            Some(SpanPassKind::IntraPhaseLoop) => {
                breakdown.intra_phase_loop_ms = breakdown
                    .intra_phase_loop_ms
                    .saturating_add(span.duration_ms);
            }
            None => {}
        }
    }

    breakdown.rework_ms = breakdown
        .rework_active_agent_execution_ms
        .saturating_add(breakdown.rework_remote_ci_wait_ms)
        .saturating_add(breakdown.rework_peer_review_queue_wait_ms);
    breakdown.rework_rounds = details.backward_loop_cycles;
    breakdown.backward_loop_cycles = details.backward_loop_cycles;
    breakdown.intra_phase_loop_cycles = details.intra_phase_loop_cycles;
    breakdown.loop_breakdown = details.loop_breakdown;
    breakdown.stage_executions = details.stage_executions;
    breakdown.transitions = details.transitions;
    breakdown.loop_cycles = details.loop_cycles;

    breakdown
}

// ---------- Pure rolling-baseline & percentile calculators (ADR 0007 Section 6) ----------

/// Computes count, mean, p50, p90, and p95 (nearest-rank percentile) over duration samples in ms.
pub fn compute_duration_distribution(durations_ms: &[u64]) -> DurationDistribution {
    if durations_ms.is_empty() {
        return DurationDistribution::default();
    }

    let mut sorted = durations_ms.to_vec();
    sorted.sort_unstable();

    let count = sorted.len() as u64;
    let sum: u128 = sorted.iter().map(|&v| u128::from(v)).sum();
    #[allow(clippy::cast_precision_loss)]
    let mean_ms = (sum as f64) / (count as f64);

    DurationDistribution {
        count,
        mean_ms: Some(mean_ms),
        p50_ms: Some(percentile_nearest_rank(&sorted, 50)),
        p90_ms: Some(percentile_nearest_rank(&sorted, 90)),
        p95_ms: Some(percentile_nearest_rank(&sorted, 95)),
    }
}

fn percentile_nearest_rank(sorted: &[u64], pct: usize) -> f64 {
    let n = sorted.len();
    debug_assert!(n > 0);
    // Nearest-rank index: ceil(pct / 100 * n) - 1
    let rank = (pct * n).div_ceil(100);
    let idx = rank.saturating_sub(1).min(n - 1);
    #[allow(clippy::cast_precision_loss)]
    {
        sorted[idx] as f64
    }
}

/// Canonical `command.completed` `source` value excluded from `execution_baselines`
/// projections and rolling command baseline queries per ADR 0010.
pub const TEST_VALIDITY_SOURCE: &str = "test_validity";

/// Canonical `ci.run.completed` `source` value emitted during Stage 1 Tier 2 peer-review
/// claiming when reusing already-fetched terminal PR checks.
///
/// Excluded from `execution_baselines` projections so Tier 2 observations do not
/// double-count commits already measured by Stage 5b while still attributing bounced PR
/// commit CI windows in [`decompose_issue_timeline`].
pub const TIER2_REVIEW_CLAIM_SOURCE: &str = "tier2_review_claim";

/// Canonical `execution_baselines.source` values matched by
/// [`BaselineSourceFilter::CommandFamily`].
///
/// Excludes [`TEST_VALIDITY_SOURCE`] per ADR 0010.
pub const COMMAND_BASELINE_SOURCES: &[&str] = &["command", "runner_gate", "copilot_tool"];

/// Canonical `execution_baselines.source` values matched by
/// [`BaselineSourceFilter::CiFamily`].
pub const CI_BASELINE_SOURCES: &[&str] = &["ci", "ci_check", "ci_run"];

/// Explicit `source` filter contract for [`TelemetryStore::query_execution_baselines`].
///
/// All [`TelemetryStore`] implementations MUST enforce identical matching semantics:
/// * [`Self::Exact`] matches rows whose `source` equals the literal string verbatim
///   (never expanding `"command"` or `"ci"` into multi-source groups).
/// * [`Self::CommandFamily`] matches rows whose `source` is in
///   [`COMMAND_BASELINE_SOURCES`] (`"command"`, `"runner_gate"`, `"copilot_tool"`),
///   excluding [`TEST_VALIDITY_SOURCE`] and CI sources.
/// * [`Self::CiFamily`] matches rows whose `source` is in
///   [`CI_BASELINE_SOURCES`] (`"ci"`, `"ci_check"`, `"ci_run"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaselineSourceFilter<'a> {
    /// Matches rows whose `source` equals the given literal string verbatim.
    Exact(&'a str),
    /// Matches all canonical command baseline sources ([`COMMAND_BASELINE_SOURCES`]).
    CommandFamily,
    /// Matches all canonical CI baseline sources ([`CI_BASELINE_SOURCES`]).
    CiFamily,
}

impl BaselineSourceFilter<'_> {
    /// Returns `true` when `source` satisfies this filter.
    #[must_use]
    pub fn matches(&self, source: &str) -> bool {
        match self {
            Self::Exact(expected) => source == *expected,
            Self::CommandFamily => COMMAND_BASELINE_SOURCES.contains(&source),
            Self::CiFamily => CI_BASELINE_SOURCES.contains(&source),
        }
    }

    /// Returns the canonical slice of source strings for family filters, or `None` for
    /// [`Self::Exact`].
    #[must_use]
    pub const fn family_sources(&self) -> Option<&'static [&'static str]> {
        match self {
            Self::Exact(_) => None,
            Self::CommandFamily => Some(COMMAND_BASELINE_SOURCES),
            Self::CiFamily => Some(CI_BASELINE_SOURCES),
        }
    }
}

/// Computes a deterministic `host:<16-hex>` comparability key for a [`HostProfile`].
pub fn compute_host_profile_hash(profile: &HostProfile) -> String {
    let canonical = format!(
        "{}|{}|{}|{}",
        profile.os.trim().to_ascii_lowercase(),
        profile.arch.trim().to_ascii_lowercase(),
        profile.cpu_count,
        profile.containerized
    );
    let digest = sha256_hex(canonical.as_bytes());
    format!("host:{}", &digest[..16])
}

/// Projects a [`LogRecord`] (`command.completed`, `ci.check.completed`, or `ci.run.completed`)
/// into a normalized [`ExecutionBaselineRecord`] for rolling baseline storage and queries.
///
/// Per ADR 0010, `command.completed` events with `source == "test_validity"` are excluded
/// and return `None`. `ci.run.completed` events with `source == "tier2_review_claim"` are
/// likewise excluded so Stage 1 Tier 2 peer-review observations do not double-count
/// `execution_baselines` rows for commits measured by Stage 5b. Only `pr` and `main`
/// are valid explicit run contexts. A timed-out watch or `main_baseline` measures
/// a partial polling wait, not a full CI run.
///
/// For `ci.run.completed` (`source = "ci_run"`), [`ExecutionBaselineRecord::duration_ms`] records
/// aggregate CI wall-clock wait time (`wait_ms`, falling back to `ci_wait_ms` and then
/// `duration_ms`) rather than individual check execution time.
pub fn project_execution_baseline(record: &LogRecord) -> Option<ExecutionBaselineRecord> {
    if record.repo.trim().is_empty() || record.event_id.trim().is_empty() {
        return None;
    }

    match record.event.as_str() {
        events::COMMAND_COMPLETED => project_command_completed(record),
        events::CI_CHECK_COMPLETED => project_ci_check_completed(record),
        events::CI_RUN_COMPLETED => project_ci_run_completed(record),
        _ => None,
    }
}

/// Projects a slice of [`LogRecord`] events into normalized [`ExecutionBaselineRecord`] rows.
pub fn project_execution_baselines(records: &[LogRecord]) -> Vec<ExecutionBaselineRecord> {
    records
        .iter()
        .filter_map(project_execution_baseline)
        .collect()
}

fn baseline_str_field(record: &LogRecord, key: &str) -> Option<String> {
    record
        .fields
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn infer_baseline_branch_context(record: &LogRecord) -> Option<String> {
    baseline_str_field(record, "branch_context").or_else(|| {
        if record
            .merge_commit_sha
            .as_deref()
            .is_some_and(|sha| !sha.trim().is_empty())
        {
            Some("main".to_string())
        } else if record.pr_number.is_some() {
            Some("pr".to_string())
        } else {
            None
        }
    })
}

fn project_command_completed(record: &LogRecord) -> Option<ExecutionBaselineRecord> {
    let duration_ms = record
        .fields
        .get(event_fields::DURATION_MS)
        .and_then(serde_json::Value::as_u64)?;

    let source =
        baseline_str_field(record, event_fields::SOURCE).unwrap_or_else(|| "command".to_string());
    if source == TEST_VALIDITY_SOURCE {
        return None;
    }

    let category = baseline_str_field(record, "category");
    let command_fingerprint = baseline_str_field(record, "command_fingerprint");
    let cache_state = baseline_str_field(record, "cache_state");

    let host_profile_hash = baseline_str_field(record, "host_profile_hash").or_else(|| {
        record
            .fields
            .get("host_profile")
            .and_then(|v| serde_json::from_value::<HostProfile>(v.clone()).ok())
            .map(|p| compute_host_profile_hash(&p))
    });

    let branch_context = infer_baseline_branch_context(record);

    let exit_code = record
        .fields
        .get("exit_code")
        .and_then(serde_json::Value::as_i64)
        .and_then(|v| i32::try_from(v).ok());

    let conclusion = baseline_str_field(record, "conclusion").or_else(|| {
        record
            .fields
            .get("passed")
            .and_then(serde_json::Value::as_bool)
            .map(|passed| if passed { "passed" } else { "failed" }.to_string())
    });

    Some(ExecutionBaselineRecord {
        event_id: record.event_id.clone(),
        repo: record.repo.clone(),
        agent: record.agent.clone(),
        source,
        category,
        command_fingerprint,
        check_name: None,
        cache_state,
        host_profile_hash,
        runner_label: None,
        branch_context,
        base_sha: record.base_sha.clone(),
        head_sha: record.head_sha.clone(),
        merge_commit_sha: record.merge_commit_sha.clone(),
        duration_ms,
        exit_code,
        conclusion,
        ts: record.ts,
    })
}

fn project_ci_check_completed(record: &LogRecord) -> Option<ExecutionBaselineRecord> {
    let duration_ms = record
        .fields
        .get(event_fields::DURATION_MS)
        .and_then(serde_json::Value::as_u64)?;

    let check_name = baseline_str_field(record, "check_name")?;
    let runner_label = baseline_str_field(record, "runner_label");
    let branch_context = infer_baseline_branch_context(record);
    let conclusion = baseline_str_field(record, "conclusion");

    Some(ExecutionBaselineRecord {
        event_id: record.event_id.clone(),
        repo: record.repo.clone(),
        agent: record.agent.clone(),
        source: "ci_check".to_string(),
        category: Some("ci".to_string()),
        command_fingerprint: None,
        check_name: Some(check_name),
        cache_state: None,
        host_profile_hash: None,
        runner_label,
        branch_context,
        base_sha: record.base_sha.clone(),
        head_sha: record.head_sha.clone(),
        merge_commit_sha: record.merge_commit_sha.clone(),
        duration_ms,
        exit_code: None,
        conclusion,
        ts: record.ts,
    })
}

/// Whether an explicit branch context represents a full CI run for baseline purposes.
pub fn is_full_ci_run_context(context: &str) -> bool {
    context == CiBranchContext::Pr.as_str() || context == CiBranchContext::Main.as_str()
}

fn project_ci_run_completed(record: &LogRecord) -> Option<ExecutionBaselineRecord> {
    if baseline_str_field(record, event_fields::SOURCE).as_deref()
        == Some(TIER2_REVIEW_CLAIM_SOURCE)
        || record
            .fields
            .get("timed_out")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    {
        return None;
    }

    // Only infer a missing legacy context; never reinterpret an unknown value as a PR run.
    if let Some(value) = record.fields.get("branch_context")
        && !is_full_ci_run_context(value.as_str()?)
    {
        return None;
    }

    let duration_ms = record
        .fields
        .get(event_fields::WAIT_MS)
        .and_then(serde_json::Value::as_u64)
        .or_else(|| {
            record
                .fields
                .get("ci_wait_ms")
                .and_then(serde_json::Value::as_u64)
        })
        .or_else(|| {
            record
                .fields
                .get(event_fields::DURATION_MS)
                .and_then(serde_json::Value::as_u64)
        })?;

    let check_name = baseline_str_field(record, "check_name")
        .or_else(|| baseline_str_field(record, "workflow_name"))
        .or_else(|| Some("ci_run".to_string()));

    let runner_label = baseline_str_field(record, "runner_label");
    let branch_context = infer_baseline_branch_context(record);
    let conclusion =
        baseline_str_field(record, "conclusion").or_else(|| baseline_str_field(record, "outcome"));

    Some(ExecutionBaselineRecord {
        event_id: record.event_id.clone(),
        repo: record.repo.clone(),
        agent: record.agent.clone(),
        source: "ci_run".to_string(),
        category: Some("ci".to_string()),
        command_fingerprint: None,
        check_name,
        cache_state: None,
        host_profile_hash: None,
        runner_label,
        branch_context,
        base_sha: record.base_sha.clone(),
        head_sha: record.head_sha.clone(),
        merge_commit_sha: record.merge_commit_sha.clone(),
        duration_ms,
        exit_code: None,
        conclusion,
        ts: record.ts,
    })
}

/// Groups command baseline records by
/// `(repo, command_fingerprint, cache_state, host_profile_hash, branch_context)`
/// and computes rolling duration distributions and most-recent samples.
pub fn compute_command_baselines(
    records: &[ExecutionBaselineRecord],
    max_recent_samples: usize,
) -> Vec<CommandBaselineGroup> {
    let mut grouped: BTreeMap<
        (String, String, String, String, String),
        Vec<&ExecutionBaselineRecord>,
    > = BTreeMap::new();

    for rec in records {
        let Some(fp) = rec.command_fingerprint.as_deref() else {
            continue;
        };
        let key = (
            rec.repo.clone(),
            fp.to_string(),
            rec.cache_state
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
            rec.host_profile_hash
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
            rec.branch_context
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
        );
        grouped.entry(key).or_default().push(rec);
    }

    grouped
        .into_iter()
        .map(
            |(
                (repo, command_fingerprint, cache_state, host_profile_hash, branch_context),
                mut items,
            )| {
                items.sort_by_key(|r| std::cmp::Reverse(r.ts));
                let durations: Vec<u64> = items.iter().map(|r| r.duration_ms).collect();
                let distribution = compute_duration_distribution(&durations);
                let recent_samples = items
                    .into_iter()
                    .take(max_recent_samples)
                    .map(|r| CommandBaselineSample {
                        ts: r.ts,
                        duration_ms: r.duration_ms,
                        head_sha: r.head_sha.clone(),
                        merge_commit_sha: r.merge_commit_sha.clone(),
                        exit_code: r.exit_code,
                    })
                    .collect();
                CommandBaselineGroup {
                    repo,
                    command_fingerprint,
                    cache_state,
                    host_profile_hash,
                    branch_context,
                    distribution,
                    recent_samples,
                }
            },
        )
        .collect()
}

/// Groups CI baseline records by `(repo, check_name, runner_label, branch_context)`
/// and computes rolling duration distributions and most-recent samples.
pub fn compute_ci_baselines(
    records: &[ExecutionBaselineRecord],
    max_recent_samples: usize,
) -> Vec<CiBaselineGroup> {
    let mut grouped: BTreeMap<(String, String, String, String), Vec<&ExecutionBaselineRecord>> =
        BTreeMap::new();

    for rec in records {
        let Some(check_name) = rec.check_name.as_deref() else {
            continue;
        };
        let key = (
            rec.repo.clone(),
            check_name.to_string(),
            rec.runner_label
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
            rec.branch_context
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
        );
        grouped.entry(key).or_default().push(rec);
    }

    grouped
        .into_iter()
        .map(
            |((repo, check_name, runner_label, branch_context), mut items)| {
                items.sort_by_key(|r| std::cmp::Reverse(r.ts));
                let durations: Vec<u64> = items.iter().map(|r| r.duration_ms).collect();
                let distribution = compute_duration_distribution(&durations);
                let recent_samples = items
                    .into_iter()
                    .take(max_recent_samples)
                    .map(|r| CiBaselineSample {
                        ts: r.ts,
                        duration_ms: r.duration_ms,
                        head_sha: r.head_sha.clone(),
                        merge_commit_sha: r.merge_commit_sha.clone(),
                        conclusion: r.conclusion.clone(),
                    })
                    .collect();
                CiBaselineGroup {
                    repo,
                    check_name,
                    runner_label,
                    branch_context,
                    distribution,
                    recent_samples,
                }
            },
        )
        .collect()
}

// ---------- Outbound port traits (ADR 0007 Section 1 & 5) ----------

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TelemetryStoreError {
    #[error("telemetry storage connection error: {0}")]
    Connection(String),

    #[error("telemetry schema migration error: {0}")]
    Migration(String),

    #[error("telemetry query error: {0}")]
    Query(String),

    #[error("invalid telemetry payload: {0}")]
    Validation(String),
}

/// REST backfill boundary. An initial pinned lookback is not a successful sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitHubSweepCheckpoint {
    pub since: DateTime<Utc>,
    pub last_synced_at: Option<DateTime<Utc>>,
}

/// Primary-key `(repo, issue_number)` tuple for `issue_lifecycles` lookups.
pub type IssueLifecycleKey = (String, u64);

/// Batch lookup result mapping `(repo, issue_number)` keys to [`IssueLifecycleSummary`].
pub type IssueLifecycleMap = BTreeMap<IssueLifecycleKey, IssueLifecycleSummary>;

/// ADR 0017 ceiling on distinct units, not individual visits or cycles.
pub const MAX_TOPOLOGY_UNITS: usize = 10_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TopologyStatus {
    #[default]
    All,
    Completed,
    Active,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TopologyQuery {
    pub workflow: WorkflowId,
    pub range: TimeRangeQuery,
    pub model: Option<String>,
    pub status: TopologyStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedWorkflow {
    pub workflow: WorkflowId,
    pub observed_unit_count: usize,
    pub last_activity_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TopologyProjectionPage {
    pub units: Vec<UnitTopologyProjection>,
    /// Distinct sorted models in scope before applying the model selector and unit cap.
    pub available_models: Vec<String>,
    pub untracked_units_excluded: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopologyBackfillUnit {
    pub repo: String,
    pub workflow: WorkflowId,
    /// Issue trace ID for issue units, workflow run ID otherwise.
    pub unit_key: String,
    pub issue_number: Option<u64>,
    /// Only the legacy rework split is pending. Do not replace completed topology.
    pub rework_only: bool,
}

/// Historical writers must still own a pending unit and the lifecycle snapshot
/// used for attribution (including its absence for an event-only trace).
#[derive(Debug)]
pub enum TopologyWrite {
    Live,
    Backfill(Option<Box<IssueLifecycleSummary>>),
    /// Update the lifecycle only if it still matches the snapshot used for replay.
    ReworkOnly(Box<IssueLifecycleSummary>),
}

/// Storage port trait implemented by SQLite (WAL) and PostgreSQL adapters in
/// `fabrica-telemetry-sqlite` and `fabrica-telemetry-postgres`.
///
/// When adding or changing methods on this trait, update [`delegate_telemetry_store!`]
/// alongside real and base store implementations.
pub trait TelemetryStore: Send + Sync {
    fn backend_name(&self) -> &'static str;

    fn schema_version(&self) -> BoxFuture<'_, Result<u32, TelemetryStoreError>>;

    /// One snapshot, bounded to `MAX_TOPOLOGY_UNITS` plus an overflow sentinel.
    fn active_evidence<'a>(
        &'a self,
        scope: &'a crate::active_throughput::ActiveScope,
    ) -> BoxFuture<'a, Result<crate::active_throughput::ActiveEvidence, TelemetryStoreError>>;

    /// One original-merge snapshot, bounded to `MAX_TOPOLOGY_UNITS` plus a sentinel.
    fn quality_evidence<'a>(
        &'a self,
        scope: &'a crate::active_throughput::ActiveScope,
        model: Option<&'a str>,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<crate::quality::QualityContributor>, TelemetryStoreError>>;

    /// At most `MERGE_CI_BATCH` due deliveries, across all repos if the allowlist is empty.
    fn due_merge_ci<'a>(
        &'a self,
        repos: &'a [String],
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<crate::merge_ci::MergeKey>, TelemetryStoreError>>;

    fn record_merge_ci(
        &self,
        update: crate::merge_ci::MergeCiUpdate,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>>;

    fn merge_ci<'a>(
        &'a self,
        key: &'a crate::merge_ci::MergeKey,
    ) -> BoxFuture<'a, Result<Option<crate::merge_ci::MergeCi>, TelemetryStoreError>>;

    /// Only verified deliveries, including those whose CI checks have retired.
    fn due_regressions<'a>(
        &'a self,
        repos: &'a [String],
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<crate::merge_ci::VerifiedMerge>, TelemetryStoreError>>;

    fn record_regressions(
        &self,
        update: crate::regression::RegressionUpdate,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>>;

    fn regressions<'a>(
        &'a self,
        key: &'a crate::merge_ci::MergeKey,
    ) -> BoxFuture<'a, Result<Option<crate::regression::RegressionEvidence>, TelemetryStoreError>>;

    fn due_reversals<'a>(
        &'a self,
        repos: &'a [String],
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<crate::merge_ci::VerifiedMerge>, TelemetryStoreError>>;

    fn record_reversals(
        &self,
        update: crate::reversal::ReversalUpdate,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>>;

    fn reversals<'a>(
        &'a self,
        key: &'a crate::merge_ci::MergeKey,
    ) -> BoxFuture<'a, Result<Option<crate::reversal::ReversalEvidence>, TelemetryStoreError>>;

    /// Persists validated [`LogRecord`] events idempotently by `event_id`
    /// (`ON CONFLICT DO NOTHING`) and returns the newly inserted `event_id`s.
    ///
    /// Adapters that persist raw events and their `agent_fleet_state`, `issue_participants`,
    /// and `execution_baselines` projections atomically within a single storage transaction
    /// should set [`IngestEventsOutcome::projections_applied`] to `true` and populate
    /// [`IngestEventsOutcome::updated_fleet_states`] with each committed fleet snapshot and
    /// its max accepted `seq`. Non-transactional adapters leave `projections_applied` as
    /// `false` so callers run [`TelemetryStore`] projection methods and retry/recovery
    /// re-projection.
    fn ingest_events<'a>(
        &'a self,
        events: &'a [LogRecord],
    ) -> BoxFuture<'a, Result<IngestEventsOutcome, TelemetryStoreError>>;

    fn ingest_metrics<'a>(
        &'a self,
        metrics: &'a [MetricRecord],
    ) -> BoxFuture<'a, Result<IngestResponse, TelemetryStoreError>>;

    /// Pin the first lookback or return the existing checkpoint. Only a completed
    /// REST sweep (`last_synced_at` set) may advance the stored boundary.
    fn checkpoint_github_sweep<'a>(
        &'a self,
        repo: &'a str,
        checkpoint: GitHubSweepCheckpoint,
    ) -> BoxFuture<'a, Result<GitHubSweepCheckpoint, TelemetryStoreError>>;

    /// Commit a normalized delivery once. A duplicate never changes the existing row.
    fn insert_webhook(
        &self,
        delivery: WebhookDelivery,
    ) -> BoxFuture<'_, Result<WebhookInsert, TelemetryStoreError>>;

    /// Oldest first, at most `min(limit, MAX_PENDING_WEBHOOKS)`. Include unattempted
    /// work and attempts strictly before the current reconciliation tick.
    fn pending_webhooks(
        &self,
        retry_before: DateTime<Utc>,
        limit: u32,
    ) -> BoxFuture<'_, Result<Vec<PendingWebhook>, TelemetryStoreError>>;

    /// Original receipt time, including work awaiting its next retry.
    fn oldest_pending_webhook(
        &self,
    ) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, TelemetryStoreError>>;

    /// Record a strictly newer attempt before starting idempotent projection work.
    fn record_webhook_attempt(
        &self,
        key: WebhookDeliveryKey,
        attempted_at: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>>;

    /// After durable projection, purge the receipt only for the latest recorded
    /// attempt. Missing, completed and superseded attempts return an error.
    fn complete_webhook(
        &self,
        key: WebhookDeliveryKey,
        attempted_at: DateTime<Utc>,
        completed_at: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>>;

    /// Remove only keys completed strictly before the operator's retention cutoff.
    fn expire_webhooks(
        &self,
        completed_before: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<usize, TelemetryStoreError>>;

    fn upsert_github_timeline_events<'a>(
        &'a self,
        events: &'a [StoredGitHubTimelineEvent],
    ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
        self.apply_github_timeline(GitHubTimelineBatch {
            events: events.to_vec(),
            ..Default::default()
        })
    }

    /// Discover outstanding repairs independently of receipts and lifecycle state.
    fn pending_timeline_repairs<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BTreeSet<GitHubTimelineTarget>, TelemetryStoreError>>;

    /// Page durable obligations across repositories, strictly after the last key.
    /// Unlike provisional rows these survive replacement until lifecycle publication.
    fn timeline_repair_batch(
        &self,
        after: Option<TimelineRepairKey>,
        limit: u32,
    ) -> BoxFuture<'_, Result<Vec<TimelineRepairKey>, TelemetryStoreError>>;

    /// Schedule missing evidence or acknowledge a fully rebuilt thread. Provisional
    /// writes also schedule their own thread in the timeline transaction.
    fn set_timeline_repair<'a>(
        &'a self,
        repo: &'a str,
        target: GitHubTimelineTarget,
        pending: bool,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>>;

    /// Atomically upsert observations, retire provisional transitions strictly
    /// within replacement coverage and refresh affected work projections.
    /// Retire legacy `connected` rows only with the same target, former ID,
    /// occurrence time, actor and source PR.
    fn apply_github_timeline(
        &self,
        batch: GitHubTimelineBatch,
    ) -> BoxFuture<'_, Result<usize, TelemetryStoreError>>;

    fn get_fleet_state<'a>(
        &'a self,
        repo: &'a str,
        agent: &'a str,
    ) -> BoxFuture<'a, Result<Option<AgentFleetStateRecord>, TelemetryStoreError>>;

    /// Upserts the latest [`AgentFleetStateRecord`] snapshot keyed by `(repo, agent)`.
    ///
    /// Adapters MUST enforce monotonic `last_seen_at` semantics when updating an existing
    /// row—only overwriting when the incoming `last_seen_at` is greater than or equal to
    /// the stored `last_seen_at` (for example,
    /// `ON CONFLICT (repo, agent) DO UPDATE SET ... WHERE excluded.last_seen_at >= agent_fleet_state.last_seen_at`)
    /// so concurrent writers cannot regress a newer snapshot to an older one.
    fn upsert_fleet_state<'a>(
        &'a self,
        state: &'a AgentFleetStateRecord,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>>;

    fn list_fleet_agents<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<AgentFleetStateRecord>, TelemetryStoreError>>;

    /// Read the work-level projection without replaying event histories.
    fn list_fleet_escalations<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<crate::escalations::FleetEscalations, TelemetryStoreError>>;

    /// Page outstanding work newest first, with full-scope counts from the same snapshot.
    fn page_fleet_escalations(
        &self,
        query: crate::escalations::FleetEscalationQuery,
    ) -> BoxFuture<'_, Result<crate::escalations::FleetEscalationPage, TelemetryStoreError>>;

    /// Returns the highest persisted `telemetry_events.seq` across the store, or `0` when no
    /// telemetry events have been persisted yet.
    fn latest_event_seq(&self) -> BoxFuture<'_, Result<i64, TelemetryStoreError>>;

    fn list_events_after_seq<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
        after_seq: i64,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>>;

    fn list_agent_events<'a>(
        &'a self,
        query: &'a TimeRangeQuery,
        pagination: &'a PaginationQuery,
    ) -> BoxFuture<'a, Result<EventsPageResponse, TelemetryStoreError>>;

    /// Returns chronologically ordered `(ts, seq)` events whose canonical `event`
    /// matches any entry in `event_names`, filtered by optional `repo`, `agent`,
    /// `from`, and `to` (inclusive).
    ///
    /// An empty `event_names` slice returns an empty `Vec` without scanning.
    fn list_events_by_names<'a>(
        &'a self,
        event_names: &'a [&'a str],
        query: &'a TimeRangeQuery,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>>;

    /// Returns chronologically ordered `(ts, seq)` events whose canonical `event`
    /// matches any entry in `event_names`, whose correlation columns match at least
    /// one [`EventWorkItemFilter`] in `work_items`, and whose timestamp satisfies
    /// optional `to` (inclusive).
    ///
    /// Results are deduplicated by `seq`. An empty `event_names` or `work_items`
    /// slice returns an empty `Vec` without scanning.
    fn list_events_for_work_items<'a>(
        &'a self,
        event_names: &'a [&'a str],
        work_items: &'a [EventWorkItemFilter],
        to: Option<DateTime<Utc>>,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>>;

    fn get_issue_events<'a>(
        &'a self,
        repo: &'a str,
        issue_trace_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>>;

    /// Read all batches via the indexed run ID captured at ingest, ordered by `(ts, seq)`.
    fn get_workflow_run_events<'a>(
        &'a self,
        repo: &'a str,
        workflow: &'a WorkflowId,
        workflow_run_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>>;

    /// Replace all three row sets for `(repo, workflow, unit_key)` and optionally
    /// upsert the corresponding lifecycle in the same transaction.
    fn replace_unit_topology_projection<'a>(
        &'a self,
        projection: &'a UnitTopologyProjection,
        lifecycle: Option<&'a IssueLifecycleSummary>,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            self.write_unit_topology_projection(projection, lifecycle, TopologyWrite::Live)
                .await?;
            Ok(())
        })
    }

    /// Check the write condition and replace the unit in one transaction.
    /// Return false without changes if a historical writer lost the race.
    fn write_unit_topology_projection<'a>(
        &'a self,
        projection: &'a UnitTopologyProjection,
        lifecycle: Option<&'a IssueLifecycleSummary>,
        mode: TopologyWrite,
    ) -> BoxFuture<'a, Result<bool, TelemetryStoreError>>;

    /// Count distinct observed units per workflow in the requested scope.
    fn list_observed_workflows<'a>(
        &'a self,
        range: &'a TimeRangeQuery,
    ) -> BoxFuture<'a, Result<Vec<ObservedWorkflow>, TelemetryStoreError>>;

    /// Filter visits/cycles by start and transitions by occurrence (inclusive bounds),
    /// agent and model. Return matching rows grouped by tracked unit, most recent
    /// activity first, limited to `min(unit_limit, MAX_TOPOLOGY_UNITS)`.
    fn query_topology_projections<'a>(
        &'a self,
        query: &'a TopologyQuery,
        unit_limit: usize,
    ) -> BoxFuture<'a, Result<TopologyProjectionPage, TelemetryStoreError>>;

    /// Return pending projections and legacy rework repairs in a single deterministic batch.
    fn list_topology_backfill_units<'a>(
        &'a self,
        repo: Option<&'a str>,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<TopologyBackfillUnit>, TelemetryStoreError>> {
        Box::pin(async move {
            let repos = repo.map(str::to_owned);
            self.topology_backfill_batch(repos.as_slice(), None, limit)
                .await
        })
    }

    /// Same pending selector, strictly after `(workflow, repo, unit_key)`.
    /// An empty allowlist includes all repositories.
    fn topology_backfill_batch<'a>(
        &'a self,
        repos: &'a [String],
        after: Option<&'a TopologyBackfillUnit>,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<TopologyBackfillUnit>, TelemetryStoreError>>;

    /// Read an issue timeline together with milestones on its currently linked PR.
    /// Return events in [`StoredGitHubTimelineEvent::cmp_replay_order`] order.
    fn get_issue_github_timeline<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Vec<StoredGitHubTimelineEvent>, TelemetryStoreError>>;

    /// Candidate issues from runner correlations and verified GitHub connections.
    /// Recheck the current link against the issue's ordered evidence before use.
    fn list_pr_issue_candidates<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
    ) -> BoxFuture<'a, Result<BTreeSet<u64>, TelemetryStoreError>>;

    /// Read label, review and completion evidence for explicit issue/PR numbers, including
    /// PR merges recorded on issue timelines. Never follow current lifecycle links.
    /// Empty input returns no rows. Callers order rows by occurrence and stable ID.
    fn list_github_work_events<'a>(
        &'a self,
        repo: &'a str,
        numbers: &'a [u64],
    ) -> BoxFuture<'a, Result<Vec<StoredGitHubTimelineEvent>, TelemetryStoreError>>;

    /// Direct primary-key lookup on `(repo, issue_number)` in `issue_lifecycles`.
    fn get_issue_lifecycle<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Option<IssueLifecycleSummary>, TelemetryStoreError>>;

    /// Batch primary-key lookup on `(repo, issue_number)` pairs in `issue_lifecycles`.
    ///
    /// Returns a map containing an entry for each matched key; missing keys are omitted.
    /// Duplicate keys are deduplicated, and an empty `keys` slice returns an empty map
    /// without querying storage.
    fn get_issue_lifecycles_batch<'a>(
        &'a self,
        keys: &'a [IssueLifecycleKey],
    ) -> BoxFuture<'a, Result<IssueLifecycleMap, TelemetryStoreError>>;

    fn list_issue_lifecycles<'a>(
        &'a self,
        query: &'a IssuesQuery,
        pagination: &'a PaginationQuery,
    ) -> BoxFuture<'a, Result<IssuesListResponse, TelemetryStoreError>> {
        self.list_issue_lifecycles_scoped(query, pagination, None)
    }

    /// Intersect the usual filters with the supplied issue keys before cursor pagination.
    /// `None` permits all keys; an empty set matches no issues.
    fn list_issue_lifecycles_scoped<'a>(
        &'a self,
        query: &'a IssuesQuery,
        pagination: &'a PaginationQuery,
        keys: Option<&'a BTreeSet<IssueLifecycleKey>>,
    ) -> BoxFuture<'a, Result<IssuesListResponse, TelemetryStoreError>>;

    /// ADR 0032 activity-clock charges, classified by the latest known disposition.
    fn activity_spend<'a>(
        &'a self,
        query: &'a crate::activity_spend::ActivitySpendQuery,
    ) -> BoxFuture<'a, Result<crate::activity_spend::ActivitySpendSnapshot, TelemetryStoreError>>;

    /// ADR 0032 merge-clock costs from a single bounded lifecycle, visit and usage snapshot.
    fn delivery_costs<'a>(
        &'a self,
        query: &'a crate::delivery_cost::DeliveryCostQuery,
    ) -> BoxFuture<'a, Result<crate::delivery_cost::DeliveryCostSnapshot, TelemetryStoreError>>;

    /// ADR 0032 final-required-merge cohort, including pre-window family costs.
    fn requirement_costs<'a>(
        &'a self,
        query: &'a crate::requirement_cost::RequirementCostQuery,
    ) -> BoxFuture<'a, Result<crate::requirement_cost::RequirementCostSnapshot, TelemetryStoreError>>;

    /// Lists merged issue lifecycle records whose effective merge timestamp
    /// (`COALESCE(merged_at, closed_at, updated_at)`) falls within `[from, to]` inclusive,
    /// optionally filtered by `repo`, author `agent` (`owner_agent` or `issue_participants`
    /// with `role = 'author'`), and `workflow` (ADR 0018 §3.2).
    ///
    /// When `workflow` is `None`, adapters MUST query `issue_lifecycles` directly without
    /// joining `telemetry_events`. When `workflow` is `Some(w)`, adapters match via
    /// `telemetry_events.workflow` on `(repo, issue_trace_id)`, treating lifecycle rows with
    /// no matching `telemetry_events` rows as `feature_delivery`.
    fn list_merged_issue_throughput_records<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
        workflow: Option<&'a WorkflowId>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<MergedIssueThroughputRecord>, TelemetryStoreError>>;

    /// Returns a sorted, deduplicated list of repository slugs observed across
    /// persisted telemetry (`agent_fleet_state`, `issue_lifecycles`, and
    /// `telemetry_events`).
    fn list_known_repos(&self) -> BoxFuture<'_, Result<Vec<String>, TelemetryStoreError>>;

    fn upsert_issue_lifecycle<'a>(
        &'a self,
        summary: &'a IssueLifecycleSummary,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>>;

    /// Atomically deletes the `issue_lifecycles` row and any `issue_participants` rows
    /// keyed by `(repo, issue_number)` inside a single storage transaction.
    ///
    /// Returns `Ok(true)` if at least one row existed in `issue_lifecycles` or
    /// `issue_participants` and was deleted, or `Ok(false)` if no row matched in either
    /// table.
    fn delete_issue_lifecycle<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<bool, TelemetryStoreError>>;

    fn upsert_issue_participants<'a>(
        &'a self,
        participants: &'a [IssueParticipantRecord],
    ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>>;

    /// Lists participants whose `[first_seen_at, last_seen_at]` interval overlaps
    /// the query range inclusively: `last_seen_at >= from` when `from` is set
    /// and `first_seen_at <= to` when `to` is set.
    fn list_issue_participants<'a>(
        &'a self,
        query: &'a TimeRangeQuery,
        role: Option<AgentIssueRole>,
    ) -> BoxFuture<'a, Result<Vec<IssueParticipantRecord>, TelemetryStoreError>>;

    /// Returns all author participants for the supplied issue keys, independent of
    /// when they participated. An empty set matches no participants.
    fn list_issue_authors_for_keys<'a>(
        &'a self,
        keys: &'a BTreeSet<IssueLifecycleKey>,
    ) -> BoxFuture<'a, Result<Vec<IssueParticipantRecord>, TelemetryStoreError>>;

    /// Persists normalized [`ExecutionBaselineRecord`] rows idempotently keyed by
    /// `event_id`.
    ///
    /// Adapters MUST deduplicate by `event_id` (for example,
    /// `ON CONFLICT (event_id) DO NOTHING`) and return only the count of newly inserted
    /// rows so retries and crash-recovery reprojections never double-count baseline
    /// samples.
    fn insert_execution_baselines<'a>(
        &'a self,
        baselines: &'a [ExecutionBaselineRecord],
    ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>>;

    /// Queries persisted [`ExecutionBaselineRecord`] rows filtered by optional
    /// [`BaselineSourceFilter`] and [`TimeRangeQuery`].
    ///
    /// Adapters MUST enforce identical `source` semantics across SQLite, PostgreSQL, and
    /// in-memory implementations:
    /// * `None` returns all baseline rows matching `query` regardless of `source`.
    /// * `Some(BaselineSourceFilter::Exact(s))` matches only rows where `source == s` verbatim
    ///   (never expanding `"command"` or `"ci"` into multi-source groups).
    /// * `Some(BaselineSourceFilter::CommandFamily)` matches rows where `source` is in
    ///   [`COMMAND_BASELINE_SOURCES`].
    /// * `Some(BaselineSourceFilter::CiFamily)` matches rows where `source` is in
    ///   [`CI_BASELINE_SOURCES`].
    fn query_execution_baselines<'a>(
        &'a self,
        source: Option<BaselineSourceFilter<'a>>,
        query: &'a TimeRangeQuery,
    ) -> BoxFuture<'a, Result<Vec<ExecutionBaselineRecord>, TelemetryStoreError>>;
}

/// Internal type alias allowing [`delegate_telemetry_store!`] to reference `DateTime<Utc>`
/// without requiring callers to depend directly on `chrono`.
#[doc(hidden)]
pub type __DelegateUtcDateTime = DateTime<Utc>;

/// Generates pass-through [`TelemetryStore`] method implementations inside an
/// `impl TelemetryStore for Wrapper` block, delegating untouched methods to an inner store.
///
/// Intended for test-only decorators, spies, counting wrappers, and fault-injection doubles.
/// Production adapters (`SqliteTelemetryStore`, `PostgresTelemetryStore`) and base in-memory
/// stores should remain explicit full implementations of [`TelemetryStore`].
///
/// # Usage
///
/// Delegate all methods:
///
/// ```rust,ignore
/// impl<S: TelemetryStore> TelemetryStore for PassThroughStore<S> {
///     fabrica_core::delegate_telemetry_store!(self => self.inner);
/// }
/// ```
///
/// Override specific methods while delegating the rest (unknown method names in `except`
/// fail at compile time):
///
/// ```rust,ignore
/// impl<S: TelemetryStore> TelemetryStore for CountingStore<S> {
///     fabrica_core::delegate_telemetry_store!(
///         self => self.inner,
///         except: [get_fleet_state, upsert_fleet_state]
///     );
///
///     fn get_fleet_state<'a>(
///         &'a self,
///         repo: &'a str,
///         agent: &'a str,
///     ) -> BoxFuture<'a, Result<Option<AgentFleetStateRecord>, TelemetryStoreError>> {
///         self.inner.get_fleet_state(repo, agent)
///     }
///
///     fn upsert_fleet_state<'a>(
///         &'a self,
///         state: &'a AgentFleetStateRecord,
///     ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
///         self.inner.upsert_fleet_state(state)
///     }
/// }
/// ```
#[macro_export]
macro_rules! delegate_telemetry_store {
    ($self:ident => $inner:expr $(,)?) => {
        $crate::delegate_telemetry_store!($self => $inner, except: []);
    };
    ($self:ident => $inner:expr, except: [$($except:ident),* $(,)?] $(,)?) => {
        $crate::delegate_telemetry_store!(@validate_except $($except)*);

        $crate::delegate_telemetry_store!(@if_not_excluded backend_name [$($except)*] {
            fn backend_name(&$self) -> &'static str {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.backend_name()
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded schema_version [$($except)*] {
            fn schema_version(
                &$self,
            ) -> $crate::telemetry_api::BoxFuture<
                '_,
                ::core::result::Result<u32, $crate::telemetry_api::TelemetryStoreError>,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.schema_version()
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded active_evidence [$($except)*] {
            fn active_evidence<'a>(&'a $self, scope: &'a $crate::active_throughput::ActiveScope)
                -> $crate::telemetry_api::BoxFuture<'a, Result<$crate::active_throughput::ActiveEvidence, $crate::telemetry_api::TelemetryStoreError>> {
                $inner.active_evidence(scope)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded quality_evidence [$($except)*] {
            fn quality_evidence<'a>(&'a $self, scope: &'a $crate::active_throughput::ActiveScope,
                model: Option<&'a str>, now: $crate::telemetry_api::__DelegateUtcDateTime)
                -> $crate::telemetry_api::BoxFuture<'a, Result<Vec<$crate::quality::QualityContributor>, $crate::telemetry_api::TelemetryStoreError>> {
                $inner.quality_evidence(scope, model, now)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded due_merge_ci [$($except)*] {
            fn due_merge_ci<'a>(&'a $self, repos: &'a [String], now: $crate::telemetry_api::__DelegateUtcDateTime)
                -> $crate::telemetry_api::BoxFuture<'a, Result<Vec<$crate::merge_ci::MergeKey>, $crate::telemetry_api::TelemetryStoreError>> {
                $inner.due_merge_ci(repos, now)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded record_merge_ci [$($except)*] {
            fn record_merge_ci(&$self, update: $crate::merge_ci::MergeCiUpdate)
                -> $crate::telemetry_api::BoxFuture<'_, Result<(), $crate::telemetry_api::TelemetryStoreError>> {
                $inner.record_merge_ci(update)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded merge_ci [$($except)*] {
            fn merge_ci<'a>(&'a $self, key: &'a $crate::merge_ci::MergeKey)
                -> $crate::telemetry_api::BoxFuture<'a, Result<Option<$crate::merge_ci::MergeCi>, $crate::telemetry_api::TelemetryStoreError>> {
                $inner.merge_ci(key)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded due_regressions [$($except)*] {
            fn due_regressions<'a>(&'a $self, repos: &'a [String], now: $crate::telemetry_api::__DelegateUtcDateTime)
                -> $crate::telemetry_api::BoxFuture<'a, Result<Vec<$crate::merge_ci::VerifiedMerge>, $crate::telemetry_api::TelemetryStoreError>> {
                $inner.due_regressions(repos, now)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded record_regressions [$($except)*] {
            fn record_regressions(&$self, update: $crate::regression::RegressionUpdate)
                -> $crate::telemetry_api::BoxFuture<'_, Result<(), $crate::telemetry_api::TelemetryStoreError>> {
                $inner.record_regressions(update)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded regressions [$($except)*] {
            fn regressions<'a>(&'a $self, key: &'a $crate::merge_ci::MergeKey)
                -> $crate::telemetry_api::BoxFuture<'a, Result<Option<$crate::regression::RegressionEvidence>, $crate::telemetry_api::TelemetryStoreError>> {
                $inner.regressions(key)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded due_reversals [$($except)*] {
            fn due_reversals<'a>(&'a $self, repos: &'a [String], now: $crate::telemetry_api::__DelegateUtcDateTime)
                -> $crate::telemetry_api::BoxFuture<'a, Result<Vec<$crate::merge_ci::VerifiedMerge>, $crate::telemetry_api::TelemetryStoreError>> {
                $inner.due_reversals(repos, now)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded record_reversals [$($except)*] {
            fn record_reversals(&$self, update: $crate::reversal::ReversalUpdate)
                -> $crate::telemetry_api::BoxFuture<'_, Result<(), $crate::telemetry_api::TelemetryStoreError>> {
                $inner.record_reversals(update)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded reversals [$($except)*] {
            fn reversals<'a>(&'a $self, key: &'a $crate::merge_ci::MergeKey)
                -> $crate::telemetry_api::BoxFuture<'a, Result<Option<$crate::reversal::ReversalEvidence>, $crate::telemetry_api::TelemetryStoreError>> {
                $inner.reversals(key)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded ingest_events [$($except)*] {
            fn ingest_events<'a>(
                &'a $self,
                events: &'a [$crate::telemetry::LogRecord],
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    $crate::telemetry_api::IngestEventsOutcome,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.ingest_events(events)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded ingest_metrics [$($except)*] {
            fn ingest_metrics<'a>(
                &'a $self,
                metrics: &'a [$crate::telemetry::MetricRecord],
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    $crate::telemetry_api::IngestResponse,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.ingest_metrics(metrics)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded checkpoint_github_sweep [$($except)*] {
            fn checkpoint_github_sweep<'a>(
                &'a $self,
                repo: &'a str,
                checkpoint: $crate::telemetry_api::GitHubSweepCheckpoint,
            ) -> $crate::telemetry_api::BoxFuture<'a, ::core::result::Result<$crate::telemetry_api::GitHubSweepCheckpoint, $crate::telemetry_api::TelemetryStoreError>> {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.checkpoint_github_sweep(repo, checkpoint)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded insert_webhook [$($except)*] {
            fn insert_webhook(
                &$self,
                delivery: $crate::webhook::WebhookDelivery,
            ) -> $crate::telemetry_api::BoxFuture<'_, ::core::result::Result<$crate::webhook::WebhookInsert, $crate::telemetry_api::TelemetryStoreError>> {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.insert_webhook(delivery)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded pending_webhooks [$($except)*] {
            fn pending_webhooks(
                &$self,
                retry_before: $crate::telemetry_api::__DelegateUtcDateTime,
                limit: u32,
            ) -> $crate::telemetry_api::BoxFuture<'_, ::core::result::Result<::std::vec::Vec<$crate::webhook::PendingWebhook>, $crate::telemetry_api::TelemetryStoreError>> {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.pending_webhooks(retry_before, limit)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded oldest_pending_webhook [$($except)*] {
            fn oldest_pending_webhook(
                &$self,
            ) -> $crate::telemetry_api::BoxFuture<'_, ::core::result::Result<::core::option::Option<$crate::telemetry_api::__DelegateUtcDateTime>, $crate::telemetry_api::TelemetryStoreError>> {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.oldest_pending_webhook()
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded record_webhook_attempt [$($except)*] {
            fn record_webhook_attempt(
                &$self,
                key: $crate::webhook::WebhookDeliveryKey,
                attempted_at: $crate::telemetry_api::__DelegateUtcDateTime,
            ) -> $crate::telemetry_api::BoxFuture<'_, ::core::result::Result<(), $crate::telemetry_api::TelemetryStoreError>> {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.record_webhook_attempt(key, attempted_at)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded complete_webhook [$($except)*] {
            fn complete_webhook(
                &$self,
                key: $crate::webhook::WebhookDeliveryKey,
                attempted_at: $crate::telemetry_api::__DelegateUtcDateTime,
                completed_at: $crate::telemetry_api::__DelegateUtcDateTime,
            ) -> $crate::telemetry_api::BoxFuture<'_, ::core::result::Result<(), $crate::telemetry_api::TelemetryStoreError>> {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.complete_webhook(key, attempted_at, completed_at)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded expire_webhooks [$($except)*] {
            fn expire_webhooks(
                &$self,
                completed_before: $crate::telemetry_api::__DelegateUtcDateTime,
            ) -> $crate::telemetry_api::BoxFuture<'_, ::core::result::Result<usize, $crate::telemetry_api::TelemetryStoreError>> {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.expire_webhooks(completed_before)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded upsert_github_timeline_events [$($except)*] {
            fn upsert_github_timeline_events<'a>(
                &'a $self,
                events: &'a [$crate::telemetry_api::StoredGitHubTimelineEvent],
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<usize, $crate::telemetry_api::TelemetryStoreError>,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.upsert_github_timeline_events(events)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded pending_timeline_repairs [$($except)*] {
            fn pending_timeline_repairs<'a>(
                &'a $self,
                repo: &'a str,
            ) -> $crate::telemetry_api::BoxFuture<'a, ::core::result::Result<
                ::std::collections::BTreeSet<$crate::telemetry_api::GitHubTimelineTarget>,
                $crate::telemetry_api::TelemetryStoreError,
            >> {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.pending_timeline_repairs(repo)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded timeline_repair_batch [$($except)*] {
            fn timeline_repair_batch(
                &$self,
                after: Option<$crate::telemetry_api::TimelineRepairKey>,
                limit: u32,
            ) -> $crate::telemetry_api::BoxFuture<'_, ::core::result::Result<Vec<$crate::telemetry_api::TimelineRepairKey>, $crate::telemetry_api::TelemetryStoreError>> {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.timeline_repair_batch(after, limit)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded set_timeline_repair [$($except)*] {
            fn set_timeline_repair<'a>(
                &'a $self,
                repo: &'a str,
                target: $crate::telemetry_api::GitHubTimelineTarget,
                pending: bool,
            ) -> $crate::telemetry_api::BoxFuture<'a, ::core::result::Result<(), $crate::telemetry_api::TelemetryStoreError>> {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.set_timeline_repair(repo, target, pending)
            }
        });
        $crate::delegate_telemetry_store!(@if_not_excluded apply_github_timeline [$($except)*] {
            fn apply_github_timeline(
                &$self,
                batch: $crate::telemetry_api::GitHubTimelineBatch,
            ) -> $crate::telemetry_api::BoxFuture<
                '_,
                ::core::result::Result<usize, $crate::telemetry_api::TelemetryStoreError>,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.apply_github_timeline(batch)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded get_fleet_state [$($except)*] {
            fn get_fleet_state<'a>(
                &'a $self,
                repo: &'a str,
                agent: &'a str,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::core::option::Option<$crate::telemetry_api::AgentFleetStateRecord>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.get_fleet_state(repo, agent)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded upsert_fleet_state [$($except)*] {
            fn upsert_fleet_state<'a>(
                &'a $self,
                state: &'a $crate::telemetry_api::AgentFleetStateRecord,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<(), $crate::telemetry_api::TelemetryStoreError>,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.upsert_fleet_state(state)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_fleet_agents [$($except)*] {
            fn list_fleet_agents<'a>(
                &'a $self,
                repo: ::core::option::Option<&'a str>,
                agent: ::core::option::Option<&'a str>,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::AgentFleetStateRecord>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_fleet_agents(repo, agent)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_fleet_escalations [$($except)*] {
            fn list_fleet_escalations<'a>(
                &'a $self,
                repo: ::core::option::Option<&'a str>,
                agent: ::core::option::Option<&'a str>,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    $crate::escalations::FleetEscalations,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_fleet_escalations(repo, agent)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded page_fleet_escalations [$($except)*] {
            fn page_fleet_escalations(
                &$self,
                query: $crate::escalations::FleetEscalationQuery,
            ) -> $crate::telemetry_api::BoxFuture<
                '_,
                ::core::result::Result<
                    $crate::escalations::FleetEscalationPage,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.page_fleet_escalations(query)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded latest_event_seq [$($except)*] {
            fn latest_event_seq(
                &$self,
            ) -> $crate::telemetry_api::BoxFuture<
                '_,
                ::core::result::Result<i64, $crate::telemetry_api::TelemetryStoreError>,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.latest_event_seq()
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_events_after_seq [$($except)*] {
            fn list_events_after_seq<'a>(
                &'a $self,
                repo: ::core::option::Option<&'a str>,
                agent: ::core::option::Option<&'a str>,
                after_seq: i64,
                limit: usize,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::StoredTelemetryEvent>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_events_after_seq(repo, agent, after_seq, limit)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_agent_events [$($except)*] {
            fn list_agent_events<'a>(
                &'a $self,
                query: &'a $crate::telemetry_api::TimeRangeQuery,
                pagination: &'a $crate::telemetry_api::PaginationQuery,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    $crate::telemetry_api::EventsPageResponse,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_agent_events(query, pagination)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_events_by_names [$($except)*] {
            fn list_events_by_names<'a>(
                &'a $self,
                event_names: &'a [&'a str],
                query: &'a $crate::telemetry_api::TimeRangeQuery,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::StoredTelemetryEvent>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_events_by_names(event_names, query)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_events_for_work_items [$($except)*] {
            fn list_events_for_work_items<'a>(
                &'a $self,
                event_names: &'a [&'a str],
                work_items: &'a [$crate::telemetry_api::EventWorkItemFilter],
                to: ::core::option::Option<$crate::telemetry_api::__DelegateUtcDateTime>,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::StoredTelemetryEvent>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_events_for_work_items(event_names, work_items, to)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded get_issue_events [$($except)*] {
            fn get_issue_events<'a>(
                &'a $self,
                repo: &'a str,
                issue_trace_id: &'a str,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::StoredTelemetryEvent>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.get_issue_events(repo, issue_trace_id)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded get_workflow_run_events [$($except)*] {
            fn get_workflow_run_events<'a>(
                &'a $self,
                repo: &'a str,
                workflow: &'a $crate::telemetry::WorkflowId,
                workflow_run_id: &'a str,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::StoredTelemetryEvent>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.get_workflow_run_events(repo, workflow, workflow_run_id)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded replace_unit_topology_projection [$($except)*] {
            fn replace_unit_topology_projection<'a>(
                &'a $self,
                projection: &'a $crate::telemetry_api::UnitTopologyProjection,
                lifecycle: ::core::option::Option<&'a $crate::telemetry_api::IssueLifecycleSummary>,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<(), $crate::telemetry_api::TelemetryStoreError>,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.replace_unit_topology_projection(projection, lifecycle)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded write_unit_topology_projection [$($except)*] {
            fn write_unit_topology_projection<'a>(
                &'a $self,
                projection: &'a $crate::telemetry_api::UnitTopologyProjection,
                lifecycle: ::core::option::Option<&'a $crate::telemetry_api::IssueLifecycleSummary>,
                mode: $crate::telemetry_api::TopologyWrite,
            ) -> $crate::telemetry_api::BoxFuture<'a, ::core::result::Result<bool, $crate::telemetry_api::TelemetryStoreError>> {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.write_unit_topology_projection(projection, lifecycle, mode)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_observed_workflows [$($except)*] {
            fn list_observed_workflows<'a>(
                &'a $self,
                range: &'a $crate::telemetry_api::TimeRangeQuery,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::ObservedWorkflow>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_observed_workflows(range)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded query_topology_projections [$($except)*] {
            fn query_topology_projections<'a>(
                &'a $self,
                query: &'a $crate::telemetry_api::TopologyQuery,
                unit_limit: usize,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    $crate::telemetry_api::TopologyProjectionPage,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.query_topology_projections(query, unit_limit)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_topology_backfill_units [$($except)*] {
            fn list_topology_backfill_units<'a>(
                &'a $self,
                repo: ::core::option::Option<&'a str>,
                limit: usize,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::TopologyBackfillUnit>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_topology_backfill_units(repo, limit)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded topology_backfill_batch [$($except)*] {
            fn topology_backfill_batch<'a>(
                &'a $self,
                repos: &'a [::std::string::String],
                after: ::core::option::Option<&'a $crate::telemetry_api::TopologyBackfillUnit>,
                limit: usize,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::TopologyBackfillUnit>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.topology_backfill_batch(repos, after, limit)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded get_issue_github_timeline [$($except)*] {
            fn get_issue_github_timeline<'a>(
                &'a $self,
                repo: &'a str,
                issue_number: u64,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::StoredGitHubTimelineEvent>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.get_issue_github_timeline(repo, issue_number)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_pr_issue_candidates [$($except)*] {
            fn list_pr_issue_candidates<'a>(
                &'a $self,
                repo: &'a str,
                pr: u64,
            ) -> $crate::telemetry_api::BoxFuture<'a, ::core::result::Result<
                ::std::collections::BTreeSet<u64>,
                $crate::telemetry_api::TelemetryStoreError,
            >> {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_pr_issue_candidates(repo, pr)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_github_work_events [$($except)*] {
            fn list_github_work_events<'a>(
                &'a $self,
                repo: &'a str,
                numbers: &'a [u64],
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::StoredGitHubTimelineEvent>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_github_work_events(repo, numbers)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded get_issue_lifecycle [$($except)*] {
            fn get_issue_lifecycle<'a>(
                &'a $self,
                repo: &'a str,
                issue_number: u64,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::core::option::Option<$crate::telemetry_api::IssueLifecycleSummary>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.get_issue_lifecycle(repo, issue_number)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded get_issue_lifecycles_batch [$($except)*] {
            fn get_issue_lifecycles_batch<'a>(
                &'a $self,
                keys: &'a [$crate::telemetry_api::IssueLifecycleKey],
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    $crate::telemetry_api::IssueLifecycleMap,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.get_issue_lifecycles_batch(keys)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_issue_lifecycles [$($except)*] {
            fn list_issue_lifecycles<'a>(
                &'a $self,
                query: &'a $crate::telemetry_api::IssuesQuery,
                pagination: &'a $crate::telemetry_api::PaginationQuery,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    $crate::telemetry_api::IssuesListResponse,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_issue_lifecycles(query, pagination)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_issue_lifecycles_scoped [$($except)*] {
            fn list_issue_lifecycles_scoped<'a>(
                &'a $self,
                query: &'a $crate::telemetry_api::IssuesQuery,
                pagination: &'a $crate::telemetry_api::PaginationQuery,
                keys: Option<&'a ::std::collections::BTreeSet<$crate::telemetry_api::IssueLifecycleKey>>,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    $crate::telemetry_api::IssuesListResponse,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_issue_lifecycles_scoped(query, pagination, keys)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded activity_spend [$($except)*] {
            fn activity_spend<'a>(
                &'a $self,
                query: &'a $crate::activity_spend::ActivitySpendQuery,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<$crate::activity_spend::ActivitySpendSnapshot, $crate::telemetry_api::TelemetryStoreError>,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.activity_spend(query)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded delivery_costs [$($except)*] {
            fn delivery_costs<'a>(
                &'a $self,
                query: &'a $crate::delivery_cost::DeliveryCostQuery,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<$crate::delivery_cost::DeliveryCostSnapshot, $crate::telemetry_api::TelemetryStoreError>,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.delivery_costs(query)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded requirement_costs [$($except)*] {
            fn requirement_costs<'a>(
                &'a $self,
                query: &'a $crate::requirement_cost::RequirementCostQuery,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<$crate::requirement_cost::RequirementCostSnapshot, $crate::telemetry_api::TelemetryStoreError>,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.requirement_costs(query)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_merged_issue_throughput_records [$($except)*] {
            fn list_merged_issue_throughput_records<'a>(
                &'a $self,
                repo: ::core::option::Option<&'a str>,
                agent: ::core::option::Option<&'a str>,
                workflow: ::core::option::Option<&'a $crate::telemetry::WorkflowId>,
                from: $crate::telemetry_api::__DelegateUtcDateTime,
                to: $crate::telemetry_api::__DelegateUtcDateTime,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::MergedIssueThroughputRecord>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_merged_issue_throughput_records(repo, agent, workflow, from, to)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_known_repos [$($except)*] {
            fn list_known_repos(
                &$self,
            ) -> $crate::telemetry_api::BoxFuture<
                '_,
                ::core::result::Result<
                    ::std::vec::Vec<::std::string::String>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_known_repos()
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded upsert_issue_lifecycle [$($except)*] {
            fn upsert_issue_lifecycle<'a>(
                &'a $self,
                summary: &'a $crate::telemetry_api::IssueLifecycleSummary,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<(), $crate::telemetry_api::TelemetryStoreError>,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.upsert_issue_lifecycle(summary)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded delete_issue_lifecycle [$($except)*] {
            fn delete_issue_lifecycle<'a>(
                &'a $self,
                repo: &'a str,
                issue_number: u64,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<bool, $crate::telemetry_api::TelemetryStoreError>,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.delete_issue_lifecycle(repo, issue_number)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded upsert_issue_participants [$($except)*] {
            fn upsert_issue_participants<'a>(
                &'a $self,
                participants: &'a [$crate::telemetry_api::IssueParticipantRecord],
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<usize, $crate::telemetry_api::TelemetryStoreError>,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.upsert_issue_participants(participants)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_issue_participants [$($except)*] {
            fn list_issue_participants<'a>(
                &'a $self,
                query: &'a $crate::telemetry_api::TimeRangeQuery,
                role: ::core::option::Option<$crate::telemetry_api::AgentIssueRole>,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::IssueParticipantRecord>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_issue_participants(query, role)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded list_issue_authors_for_keys [$($except)*] {
            fn list_issue_authors_for_keys<'a>(
                &'a $self,
                keys: &'a ::std::collections::BTreeSet<$crate::telemetry_api::IssueLifecycleKey>,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::IssueParticipantRecord>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.list_issue_authors_for_keys(keys)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded insert_execution_baselines [$($except)*] {
            fn insert_execution_baselines<'a>(
                &'a $self,
                baselines: &'a [$crate::telemetry_api::ExecutionBaselineRecord],
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<usize, $crate::telemetry_api::TelemetryStoreError>,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.insert_execution_baselines(baselines)
            }
        });

        $crate::delegate_telemetry_store!(@if_not_excluded query_execution_baselines [$($except)*] {
            fn query_execution_baselines<'a>(
                &'a $self,
                source: ::core::option::Option<$crate::telemetry_api::BaselineSourceFilter<'a>>,
                query: &'a $crate::telemetry_api::TimeRangeQuery,
            ) -> $crate::telemetry_api::BoxFuture<
                'a,
                ::core::result::Result<
                    ::std::vec::Vec<$crate::telemetry_api::ExecutionBaselineRecord>,
                    $crate::telemetry_api::TelemetryStoreError,
                >,
            > {
                #[allow(unused_imports)]
                use $crate::telemetry_api::TelemetryStore as _;
                $inner.query_execution_baselines(source, query)
            }
        });
    };

    (@validate_except) => {};
    (@validate_except backend_name $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except schema_version $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except ingest_events $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except ingest_metrics $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except active_evidence $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except quality_evidence $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except due_merge_ci $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except record_merge_ci $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except merge_ci $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except due_regressions $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except record_regressions $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except regressions $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except due_reversals $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except record_reversals $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except reversals $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except checkpoint_github_sweep $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except insert_webhook $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except pending_webhooks $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except oldest_pending_webhook $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except record_webhook_attempt $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except complete_webhook $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except expire_webhooks $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except upsert_github_timeline_events $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except pending_timeline_repairs $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except timeline_repair_batch $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except set_timeline_repair $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except apply_github_timeline $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except get_fleet_state $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except upsert_fleet_state $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_fleet_agents $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_fleet_escalations $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except page_fleet_escalations $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except latest_event_seq $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_events_after_seq $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_agent_events $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_events_by_names $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_events_for_work_items $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except get_issue_events $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except get_workflow_run_events $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except replace_unit_topology_projection $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except write_unit_topology_projection $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_observed_workflows $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except query_topology_projections $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_topology_backfill_units $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except topology_backfill_batch $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except get_issue_github_timeline $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_pr_issue_candidates $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_github_work_events $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except get_issue_lifecycle $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except get_issue_lifecycles_batch $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_issue_lifecycles $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_issue_lifecycles_scoped $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except activity_spend $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except delivery_costs $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except requirement_costs $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_merged_issue_throughput_records $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_known_repos $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except upsert_issue_lifecycle $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except delete_issue_lifecycle $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except upsert_issue_participants $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_issue_participants $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except list_issue_authors_for_keys $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except insert_execution_baselines $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };
    (@validate_except query_execution_baselines $($rest:ident)*) => {
        $crate::delegate_telemetry_store!(@validate_except $($rest)*);
    };

    (@if_not_excluded backend_name [backend_name $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded schema_version [schema_version $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded ingest_events [ingest_events $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded ingest_metrics [ingest_metrics $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded checkpoint_github_sweep [checkpoint_github_sweep $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded insert_webhook [insert_webhook $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded active_evidence [active_evidence $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded quality_evidence [quality_evidence $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded due_merge_ci [due_merge_ci $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded record_merge_ci [record_merge_ci $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded merge_ci [merge_ci $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded due_regressions [due_regressions $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded record_regressions [record_regressions $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded regressions [regressions $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded due_reversals [due_reversals $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded record_reversals [record_reversals $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded reversals [reversals $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded pending_webhooks [pending_webhooks $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded oldest_pending_webhook [oldest_pending_webhook $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded record_webhook_attempt [record_webhook_attempt $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded complete_webhook [complete_webhook $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded expire_webhooks [expire_webhooks $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded upsert_github_timeline_events [upsert_github_timeline_events $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded pending_timeline_repairs [pending_timeline_repairs $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded timeline_repair_batch [timeline_repair_batch $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded set_timeline_repair [set_timeline_repair $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded apply_github_timeline [apply_github_timeline $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded get_fleet_state [get_fleet_state $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded upsert_fleet_state [upsert_fleet_state $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_fleet_agents [list_fleet_agents $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_fleet_escalations [list_fleet_escalations $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded page_fleet_escalations [page_fleet_escalations $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded latest_event_seq [latest_event_seq $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_events_after_seq [list_events_after_seq $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_agent_events [list_agent_events $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_events_by_names [list_events_by_names $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_events_for_work_items [list_events_for_work_items $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded get_issue_events [get_issue_events $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded get_workflow_run_events [get_workflow_run_events $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded replace_unit_topology_projection [replace_unit_topology_projection $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded write_unit_topology_projection [write_unit_topology_projection $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_observed_workflows [list_observed_workflows $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded query_topology_projections [query_topology_projections $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_topology_backfill_units [list_topology_backfill_units $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded topology_backfill_batch [topology_backfill_batch $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded get_issue_github_timeline [get_issue_github_timeline $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_pr_issue_candidates [list_pr_issue_candidates $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_github_work_events [list_github_work_events $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded get_issue_lifecycle [get_issue_lifecycle $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded get_issue_lifecycles_batch [get_issue_lifecycles_batch $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_issue_lifecycles [list_issue_lifecycles $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_issue_lifecycles_scoped [list_issue_lifecycles_scoped $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded activity_spend [activity_spend $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded delivery_costs [delivery_costs $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded requirement_costs [requirement_costs $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_merged_issue_throughput_records [list_merged_issue_throughput_records $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_known_repos [list_known_repos $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded upsert_issue_lifecycle [upsert_issue_lifecycle $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded delete_issue_lifecycle [delete_issue_lifecycle $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded upsert_issue_participants [upsert_issue_participants $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_issue_participants [list_issue_participants $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded list_issue_authors_for_keys [list_issue_authors_for_keys $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded insert_execution_baselines [insert_execution_baselines $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded query_execution_baselines [query_execution_baselines $($rest:ident)*] { $($item:tt)* }) => {};
    (@if_not_excluded $method:ident [$other:ident $($rest:ident)*] { $($item:tt)* }) => {
        $crate::delegate_telemetry_store!(@if_not_excluded $method [$($rest)*] { $($item)* });
    };
    (@if_not_excluded $method:ident [] { $($item:tt)* }) => {
        $($item)*
    };
}

pub use crate::delegate_telemetry_store;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GitHubTimelineClientError {
    #[error("GitHub timeline authentication failed: {0}")]
    Auth(String),

    #[error("GitHub timeline rate limited: {0}")]
    RateLimited(String),

    #[error("GitHub timeline request failed: {0}")]
    Request(String),
}

/// Conditional `ETag` response wrapper for read-only GitHub timeline polling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConditionalResponse<T> {
    NotModified,
    Modified { value: T, etag: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubIssueSnapshot {
    pub number: u64,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_reason: Option<String>,
    pub labels: Vec<String>,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubPrSnapshot {
    pub number: u64,
    pub state: String,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_commit_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

/// Read-only GitHub timeline/ETag port trait implemented by `fabrica-github`
/// and injected into `fabrica-telemetry` by `fabrica-telemetry-api`.
pub trait GitHubTimelineClient: Send + Sync {
    fn fetch_reversals<'a>(
        &'a self,
        _prior: &'a crate::reversal::ReversalEvidence,
    ) -> BoxFuture<'a, Result<crate::reversal::ReversalEvidence, GitHubTimelineClientError>> {
        Box::pin(async {
            Err(GitHubTimelineClientError::Request(
                "reversal reconciliation not supported".into(),
            ))
        })
    }

    fn fetch_regressions<'a>(
        &'a self,
        _merge: &'a crate::merge_ci::VerifiedMerge,
    ) -> BoxFuture<'a, Result<crate::regression::RegressionEvidence, GitHubTimelineClientError>>
    {
        Box::pin(async {
            Err(GitHubTimelineClientError::Request(
                "regression reconciliation not supported".into(),
            ))
        })
    }

    fn verify_merge<'a>(
        &'a self,
        _key: &'a crate::merge_ci::MergeKey,
    ) -> BoxFuture<'a, Result<Option<crate::merge_ci::VerifiedMerge>, GitHubTimelineClientError>>
    {
        Box::pin(async {
            Err(GitHubTimelineClientError::Request(
                "merge verification not supported".into(),
            ))
        })
    }

    fn fetch_merge_ci<'a>(
        &'a self,
        _merge: &'a crate::merge_ci::VerifiedMerge,
    ) -> BoxFuture<'a, Result<crate::merge_ci::MergeCi, GitHubTimelineClientError>> {
        Box::pin(async {
            Err(GitHubTimelineClientError::Request(
                "merge CI not supported".into(),
            ))
        })
    }

    /// Pass `None` for an unconditional refresh of a specific thread, including
    /// a closed PR. Even a modified result need not supply replacement coverage.
    fn fetch_timeline<'a>(
        &'a self,
        repo: &'a str,
        target: GitHubTimelineTarget,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubTimelineBatch>, GitHubTimelineClientError>>;

    fn fetch_issue_timeline<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubTimelineBatch>, GitHubTimelineClientError>>
    {
        self.fetch_timeline(repo, GitHubTimelineTarget::Issue(issue_number), etag)
    }

    fn fetch_issue_snapshot<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubIssueSnapshot>, GitHubTimelineClientError>>;

    fn fetch_pr_snapshot<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubPrSnapshot>, GitHubTimelineClientError>>;

    fn list_recently_updated_issues<'a>(
        &'a self,
        repo: &'a str,
        since: DateTime<Utc>,
        etag: Option<&'a str>,
    ) -> BoxFuture<
        'a,
        Result<ConditionalResponse<Vec<GitHubIssueSnapshot>>, GitHubTimelineClientError>,
    >;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LogLevel;
    use crate::telemetry::CorrelationContext;
    use chrono::Duration as ChronoDuration;
    use serde_json::{Map, json};

    fn dt(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn sample_fleet_state(
        reported_state: RunnerState,
        heartbeat_interval_seconds: u64,
        last_seen_at: DateTime<Utc>,
        stopped_at: Option<DateTime<Utc>>,
    ) -> AgentFleetStateRecord {
        AgentFleetStateRecord {
            repo: "octo/demo".to_string(),
            agent: "octo-agent-alejandro[bot]".to_string(),
            run_id: "run-1".to_string(),
            runner_version: "0.1.0".to_string(),
            revision: None,
            host_profile: HostProfile {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                cpu_count: 4,
                containerized: true,
            },
            reported_state,
            workflow: WorkflowId::feature_delivery(),
            stage: Some(StageId::from(Stage::Implementation)),
            stage_started_at: Some(last_seen_at - ChronoDuration::seconds(15)),
            issue_number: Some(43),
            issue_trace_id: Some("trace-43".to_string()),
            pr_number: None,
            model: Some("gemini-4-neon".to_string()),
            active_issue_count: 1,
            polling_interval_seconds: 60,
            heartbeat_interval_seconds,
            max_active_backlog_items: Some(3),
            last_error: None,
            last_seen_at,
            stopped_at,
        }
    }

    #[test]
    fn fleet_revision_needs_fresh_boundary_evidence_independent_of_liveness() {
        use crate::telemetry::{RunnerRevision, UpdateMode, UpdateObservation};
        use RevisionStatus::{Current, Mismatch, Pending, Stale, Unknown};

        let now = dt("2026-12-11T12:00:00Z");
        let mut state = sample_fleet_state(RunnerState::Active, 30, now, None);
        let status = |state: &AgentFleetStateRecord, time| {
            FleetAgentView::from_state(state, time).revision_status
        };
        assert_eq!(status(&state, now), Unknown);
        let mut revision = RunnerRevision::new("aaaaaaaaaaaa", UpdateMode::Auto);
        state.revision = Some(revision.clone());
        assert_eq!(status(&state, now), Unknown);
        let mut observation = UpdateObservation {
            default_branch_sha: "b".repeat(40),
            observed_at: now,
            previous_mismatch_at: None,
            restart_pending: false,
        };
        revision.observation = Some(observation.clone());
        state.revision = Some(revision.clone());
        assert_eq!(status(&state, now + Duration::seconds(100)), Mismatch);
        observation.previous_mismatch_at = Some(now - Duration::seconds(59));
        revision.observation = Some(observation.clone());
        state.revision = Some(revision.clone());
        assert_eq!(status(&state, now), Mismatch);
        observation.previous_mismatch_at = Some(now - Duration::seconds(60));
        revision.observation = Some(observation.clone());
        state.revision = Some(revision.clone());
        assert_eq!(status(&state, now), Stale);
        assert_eq!(status(&state, now + Duration::seconds(241)), Mismatch);
        state.last_seen_at = now + Duration::seconds(301);
        assert_eq!(status(&state, state.last_seen_at), Unknown);
        observation.restart_pending = true;
        revision.observation = Some(observation.clone());
        state.revision = Some(revision.clone());
        assert_eq!(status(&state, now), Pending);

        // Same package version, new binary. The embedded prefix matches the full fetch.
        observation.restart_pending = false;
        revision = RunnerRevision::new("BBBBBBBBBBBB", UpdateMode::Auto);
        revision.observation = Some(observation);
        state.polling_interval_seconds = 120;
        state.revision = Some(revision.clone());
        assert_eq!(status(&state, now + Duration::seconds(360)), Current);
        assert_eq!(status(&state, now + Duration::seconds(361)), Unknown);
        revision.build_sha = None;
        state.revision = Some(revision);
        assert_eq!(status(&state, now), Unknown);
    }

    #[test]
    fn fleet_liveness_classifies_all_five_statuses_and_thresholds() {
        let now = dt("2026-12-11T12:00:00Z");

        // Active within stale_threshold (max(3*30, 90) = 90s)
        let active = sample_fleet_state(
            RunnerState::Active,
            30,
            now - ChronoDuration::seconds(90),
            None,
        );
        assert_eq!(
            compute_fleet_liveness(&active, now),
            FleetAgentStatus::Active
        );

        // Idle & draining within stale_threshold -> Idle
        let idle = sample_fleet_state(
            RunnerState::Draining,
            30,
            now - ChronoDuration::seconds(10),
            None,
        );
        assert_eq!(compute_fleet_liveness(&idle, now), FleetAgentStatus::Idle);

        // Past stale_threshold (91s), within offline_threshold (300s) -> Stale
        let stale = sample_fleet_state(
            RunnerState::Active,
            30,
            now - ChronoDuration::seconds(91),
            None,
        );
        assert_eq!(compute_fleet_liveness(&stale, now), FleetAgentStatus::Stale);

        // Past offline_threshold (301s) -> Offline
        let offline_timeout = sample_fleet_state(
            RunnerState::Active,
            30,
            now - ChronoDuration::seconds(301),
            None,
        );
        assert_eq!(
            compute_fleet_liveness(&offline_timeout, now),
            FleetAgentStatus::Offline
        );

        // Explicit stopped_at -> Offline even if recently seen
        let stopped = sample_fleet_state(
            RunnerState::Idle,
            30,
            now - ChronoDuration::seconds(5),
            Some(now - ChronoDuration::seconds(2)),
        );
        assert_eq!(
            compute_fleet_liveness(&stopped, now),
            FleetAgentStatus::Offline
        );

        // Defensive unmonitored when heartbeat_interval_seconds == 0 and not stopped
        let unmonitored = sample_fleet_state(
            RunnerState::Idle,
            0,
            now - ChronoDuration::seconds(9999),
            None,
        );
        assert_eq!(
            compute_fleet_liveness(&unmonitored, now),
            FleetAgentStatus::Unmonitored
        );
    }

    #[test]
    fn timeline_decomposition_sums_cleanly_to_lead_and_cycle_time_with_rework() {
        let created = dt("2026-12-11T10:00:00Z");
        let triage_done = dt("2026-12-11T10:05:00Z"); // 300_000 ms triage
        let claimed = dt("2026-12-11T10:15:00Z"); // 600_000 ms backlog wait
        let merged = dt("2026-12-11T11:15:00Z"); // 3_600_000 ms cycle, 4_500_000 ms lead

        let corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-1".to_string(),
            stage: Some(StageId::from(Stage::Implementation)),
            issue_number: Some(43),
            ..Default::default()
        };

        let mut impl_fields = Map::new();
        impl_fields.insert(event_fields::DURATION_MS.to_string(), json!(600_000u64));
        impl_fields.insert(event_fields::LOCAL_BUILD_MS.to_string(), json!(40_000u64));
        impl_fields.insert(event_fields::LOCAL_TEST_MS.to_string(), json!(50_000u64));
        impl_fields.insert(event_fields::LOCAL_CHECK_MS.to_string(), json!(10_000u64));

        let mut ci_fields = Map::new();
        ci_fields.insert(event_fields::WAIT_MS.to_string(), json!(300_000u64));

        let mut review_claim_fields = Map::new();
        review_claim_fields.insert("target_type".to_string(), json!("pr"));
        review_claim_fields.insert(event_fields::QUEUE_WAIT_MS.to_string(), json!(180_000u64));

        let mut review_changes_fields = Map::new();
        review_changes_fields.insert(
            event_fields::VERDICT.to_string(),
            json!(ReviewVerdict::RequestChanges.as_str()),
        );

        let mut feedback_corr = corr.clone();
        feedback_corr.stage = Some(StageId::from(Stage::Feedback));
        let mut feedback_fields = Map::new();
        feedback_fields.insert(event_fields::DURATION_MS.to_string(), json!(240_000u64));
        feedback_fields.insert(event_fields::LOCAL_BUILD_MS.to_string(), json!(0u64));
        feedback_fields.insert(event_fields::LOCAL_TEST_MS.to_string(), json!(0u64));
        feedback_fields.insert(event_fields::LOCAL_CHECK_MS.to_string(), json!(0u64));

        let runner_events = vec![
            LogRecord::new(
                LogLevel::Info,
                events::WORK_CLAIMED,
                &corr,
                claimed,
                Map::new(),
            ),
            LogRecord::new(
                LogLevel::Info,
                events::COPILOT_COMPLETED,
                &corr,
                dt("2026-12-11T10:25:00Z"),
                impl_fields,
            ),
            LogRecord::new(
                LogLevel::Info,
                events::CI_RUN_COMPLETED,
                &corr,
                dt("2026-12-11T10:30:00Z"),
                ci_fields,
            ),
            LogRecord::new(
                LogLevel::Info,
                events::WORK_CLAIMED,
                &corr,
                dt("2026-12-11T10:33:00Z"),
                review_claim_fields,
            ),
            LogRecord::new(
                LogLevel::Info,
                events::REVIEW_SUBMITTED,
                &corr,
                dt("2026-12-11T10:35:00Z"),
                review_changes_fields,
            ),
            LogRecord::new(
                LogLevel::Info,
                events::COPILOT_COMPLETED,
                &feedback_corr,
                dt("2026-12-11T10:40:00Z"),
                feedback_fields,
            ),
            LogRecord::new(
                LogLevel::Info,
                events::PR_HANDOFF_HUMAN_MERGE,
                &corr,
                dt("2026-12-11T10:55:00Z"),
                Map::new(),
            ),
        ];

        let github_events = vec![StoredGitHubTimelineEvent {
            repo: "octo/demo".to_string(),
            entity_type: "issue".to_string(),
            entity_number: 43,
            github_event_id: "ev-1".to_string(),
            event_type: "unlabeled".to_string(),
            actor: Some("maintainer".to_string()),
            label_name: Some("needs-triage".to_string()),
            pr_number: None,
            merge_commit_sha: None,
            state_reason: None,
            occurred_at: triage_done,
        }];

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events,
            github_events,
        });

        assert_eq!(result.lead_time_ms, Some(4_500_000));
        assert_eq!(result.cycle_time_ms, Some(3_600_000));
        assert_eq!(result.pre_claim_triage_wait_ms, 300_000);
        assert_eq!(result.pre_claim_backlog_wait_ms, 600_000);
        assert_eq!(result.active_agent_execution_ms, 840_000);
        assert_eq!(result.remote_ci_wait_ms, 300_000);
        assert_eq!(result.peer_review_queue_wait_ms, 180_000);
        assert_eq!(result.human_wait_ms, 1_200_000); // 10:55 -> 11:15

        let post_claim_sum = result.active_agent_execution_ms
            + result.remote_ci_wait_ms
            + result.peer_review_queue_wait_ms
            + result.human_wait_ms
            + result.unattributed_gap_ms;
        assert_eq!(post_claim_sum, 3_600_000);

        let total_sum =
            result.pre_claim_triage_wait_ms + result.pre_claim_backlog_wait_ms + post_claim_sum;
        assert_eq!(total_sum, 4_500_000);

        assert_eq!(result.rework_rounds, 1);
        assert_eq!(result.rework_ms, 240_000);
        // 600_000 - (40_000 + 50_000 + 10_000) = 500_000 from impl + 240_000 from feedback
        assert_eq!(result.copilot_llm_ms, 740_000);
        assert_eq!(result.post_merge_agent_execution_ms, 0);
    }

    fn gh_label_event(
        id: &str,
        issue_number: u64,
        event_type: &str,
        label_name: &str,
        occurred_at: DateTime<Utc>,
    ) -> StoredGitHubTimelineEvent {
        StoredGitHubTimelineEvent {
            repo: "octo/demo".to_string(),
            entity_type: "issue".to_string(),
            entity_number: issue_number,
            github_event_id: id.to_string(),
            event_type: event_type.to_string(),
            actor: Some("maintainer".to_string()),
            label_name: Some(label_name.to_string()),
            pr_number: None,
            merge_commit_sha: None,
            state_reason: None,
            occurred_at,
        }
    }

    fn sum_seven_buckets(b: &TimelinePhaseBreakdown) -> u64 {
        b.pre_claim_triage_wait_ms
            + b.pre_claim_backlog_wait_ms
            + b.active_agent_execution_ms
            + b.remote_ci_wait_ms
            + b.peer_review_queue_wait_ms
            + b.human_wait_ms
            + b.unattributed_gap_ms
    }

    fn requeue_event(ms: i64, event: &str, fields: serde_json::Value) -> LogRecord {
        let serde_json::Value::Object(fields) = fields else {
            panic!("expected event fields");
        };
        LogRecord::new(
            LogLevel::Info,
            event,
            &CorrelationContext {
                repo: "octo/demo".into(),
                issue_number: Some(42),
                ..Default::default()
            },
            ms_to_dt(ms),
            fields,
        )
    }

    fn issue_claim(ms: i64) -> LogRecord {
        requeue_event(
            ms,
            events::WORK_CLAIMED,
            json!({"tier": 3, "target_type": "issue", "target_number": 42, "queue_wait_ms": ms}),
        )
    }

    #[test]
    fn requeue_unions_repeated_escalations_only_inside_resolved_gaps() {
        let trigger = |ms, label: &str| {
            requeue_event(ms, events::ESCALATION_TRIGGERED, json!({"label": label}))
        };
        let label =
            |ms: i64, action, name| gh_label_event(&ms.to_string(), 42, action, name, ms_to_dt(ms));
        let mut unrelated = issue_claim(56_000);
        unrelated.issue_number = Some(43);
        unrelated.fields.insert("target_number".into(), json!(43));
        let mut feedback = requeue_event(
            60_000,
            events::COPILOT_COMPLETED,
            json!({"duration_ms": 4_000}),
        );
        feedback.stage = Some(Stage::Feedback.into());
        let input = TimelineDecompositionInput {
            issue_created_at: ms_to_dt(0),
            triage_completed_at: None,
            merged_at: Some(ms_to_dt(120_000)),
            closed_at: None,
            as_of: None,
            runner_events: vec![
                issue_claim(10_000),
                trigger(21_000, "needs-human"),
                trigger(22_000, "needs-human"),
                trigger(26_000, "needs-clarification"),
                requeue_event(45_000, events::CI_RUN_COMPLETED, json!({"wait_ms": 2_000})),
                requeue_event(
                    50_000,
                    events::WORK_CLAIMED,
                    json!({"tier": 2, "target_type": "pr", "queue_wait_ms": 3_000}),
                ),
                requeue_event(
                    51_000,
                    events::REVIEW_SUBMITTED,
                    json!({"verdict": "request_changes"}),
                ),
                unrelated,
                feedback,
                trigger(66_000, "needs-human"),
                issue_claim(80_000),
                trigger(91_000, "needs-human"),
                issue_claim(110_000),
            ],
            github_events: vec![
                label(20_000, "labeled", "needs-human"),
                label(25_000, "labeled", "needs-clarification"),
                label(30_000, "unlabeled", "needs-human"),
                label(40_000, "unlabeled", "needs-clarification"),
                label(65_000, "labeled", "needs-human"),
                label(70_000, "unlabeled", "needs-human"),
                label(90_000, "labeled", "needs-human"),
                label(100_000, "unlabeled", "needs-human"),
            ],
        };
        let b = decompose_issue_timeline(&input);
        // 40..80 less CI (2), review queue (3), execution (4) and hold (5), plus 100..110.
        assert_eq!(b.post_escalation_requeue_ms, 36_000);
        assert!(b.post_escalation_requeue_ms <= b.unattributed_gap_ms);
        assert_eq!(b.human_wait_ms, 35_000);
        assert_eq!(b.pre_claim_backlog_wait_ms, 10_000);
        assert_eq!(b.lead_time_ms, Some(120_000));
        assert_eq!(sum_seven_buckets(&b), 120_000);
        assert_eq!(b.cycle_time_ms, Some(110_000));
        assert_eq!(
            b.first_pass_ms + b.backward_loop_ms + b.intra_phase_loop_ms,
            110_000
        );
        assert_eq!(b.rework_ms, 4_000);
        assert_eq!(
            b.rework_ms,
            b.rework_active_agent_execution_ms
                + b.rework_remote_ci_wait_ms
                + b.rework_peer_review_queue_wait_ms
        );
        let mut baseline = input;
        baseline
            .runner_events
            .retain(|e| e.event != events::ESCALATION_TRIGGERED);
        assert_eq!(b.spans, decompose_issue_timeline(&baseline).spans);
    }

    #[test]
    fn requeue_tier_one_issue_resume_consumes_pending_or_released_escalation() {
        let mut resume = issue_claim(40);
        resume.fields["tier"] = json!(1);
        let mut input = TimelineDecompositionInput {
            issue_created_at: ms_to_dt(0),
            triage_completed_at: None,
            merged_at: Some(ms_to_dt(120)),
            closed_at: None,
            as_of: None,
            runner_events: vec![
                issue_claim(10),
                requeue_event(
                    20,
                    events::ESCALATION_TRIGGERED,
                    json!({"label": "needs-human"}),
                ),
                resume,
                issue_claim(80),
            ],
            github_events: vec![gh_label_event(
                "release",
                42,
                "unlabeled",
                "needs-human",
                ms_to_dt(30),
            )],
        };
        for resume_at in [40, 25] {
            input.runner_events[2].ts = ms_to_dt(resume_at);
            assert_eq!(
                decompose_issue_timeline(&input).post_escalation_requeue_ms,
                0
            );
        }

        input.runner_events[2].ts = ms_to_dt(40);
        input.runner_events.extend([
            requeue_event(
                90,
                events::ESCALATION_TRIGGERED,
                json!({"label": "needs-clarification"}),
            ),
            requeue_event(
                105,
                events::WORK_CLAIMED,
                json!({"tier": 1, "target_type": "pr", "target_number": 77}),
            ),
            issue_claim(120),
        ]);
        input.github_events.push(gh_label_event(
            "second-release",
            42,
            "unlabeled",
            "needs-clarification",
            ms_to_dt(100),
        ));
        assert_eq!(
            decompose_issue_timeline(&input).post_escalation_requeue_ms,
            20
        );
    }

    #[test]
    fn requeue_requires_a_recognized_trigger_label_even_with_a_github_blocker() {
        let mut input = TimelineDecompositionInput {
            issue_created_at: ms_to_dt(0),
            triage_completed_at: None,
            merged_at: Some(ms_to_dt(80)),
            closed_at: None,
            as_of: None,
            runner_events: vec![
                issue_claim(10),
                requeue_event(20, events::ESCALATION_TRIGGERED, json!({})),
                requeue_event(
                    25,
                    events::ESCALATION_TRIGGERED,
                    json!({"label": "needs-triage"}),
                ),
                issue_claim(80),
            ],
            github_events: vec![
                gh_label_event("hold", 42, "labeled", "needs-human", ms_to_dt(15)),
                gh_label_event("release", 42, "unlabeled", "needs-human", ms_to_dt(30)),
            ],
        };
        assert_eq!(
            decompose_issue_timeline(&input).post_escalation_requeue_ms,
            0
        );

        input.runner_events.extend([
            requeue_event(
                16,
                events::ESCALATION_TRIGGERED,
                json!({"label": "needs-human"}),
            ),
            requeue_event(35, events::ESCALATION_TRIGGERED, json!({})),
        ]);
        assert_eq!(
            decompose_issue_timeline(&input).post_escalation_requeue_ms,
            50
        );
    }

    #[test]
    fn requeue_requires_ordered_same_issue_evidence_and_a_tier_three_reclaim() {
        let input = TimelineDecompositionInput {
            issue_created_at: ms_to_dt(0),
            triage_completed_at: None,
            merged_at: None,
            closed_at: None,
            as_of: Some(ms_to_dt(100)),
            runner_events: vec![
                issue_claim(10),
                requeue_event(
                    20,
                    events::ESCALATION_TRIGGERED,
                    json!({"label": "needs-human"}),
                ),
                issue_claim(60),
            ],
            github_events: vec![gh_label_event(
                "release",
                42,
                "unlabeled",
                "needs-human",
                ms_to_dt(30),
            )],
        };
        assert_eq!(
            decompose_issue_timeline(&input).post_escalation_requeue_ms,
            30
        );
        let cases: &[fn(&mut TimelineDecompositionInput)] = &[
            |i| {
                i.runner_events.remove(0);
            },
            |i| {
                i.runner_events.remove(1);
            },
            |i| {
                i.runner_events.pop();
            },
            |i| i.github_events.clear(),
            |i| i.github_events[0].occurred_at = ms_to_dt(19),
            |i| i.github_events[0].occurred_at = ms_to_dt(20),
            |i| i.github_events[0].occurred_at = ms_to_dt(60),
            |i| i.github_events[0].entity_type = "pr".into(),
            |i| i.github_events[0].entity_number = 43,
            |i| i.github_events[0].label_name = Some("needs-clarification".into()),
            |i| i.runner_events[1].issue_number = None,
            |i| i.runner_events[1].repo = "octo/other".into(),
            |i| i.runner_events[1].fields["label"] = json!("needs-triage"),
            |i| i.runner_events[2].issue_trace_id = Some("other-trace".into()),
            |i| i.runner_events[2].stage = Some(Stage::Review.into()),
            |i| {
                i.runner_events[2].fields.remove("target_type");
            },
            |i| i.runner_events[2].fields["target_number"] = json!(43),
            |i| i.runner_events[2].fields["target_type"] = json!("pr"),
            |i| i.runner_events[2].fields["tier"] = json!(1),
            |i| i.runner_events[2].ts = ms_to_dt(101),
            |i| i.runner_events.insert(2, issue_claim(25)),
        ];
        for (index, modify) in cases.iter().enumerate() {
            let mut invalid = input.clone();
            modify(&mut invalid);
            assert_eq!(
                decompose_issue_timeline(&invalid).post_escalation_requeue_ms,
                0,
                "case {index}"
            );
        }
    }

    #[test]
    fn orphaned_copilot_stops_at_last_matching_heartbeat_before_each_boundary() {
        let corr = CorrelationContext {
            agent: "agent-a".into(),
            stage: Some(Stage::Implementation.into()),
            ..Default::default()
        };
        let event =
            |name, ms| LogRecord::new(LogLevel::Info, name, &corr, ms_to_dt(ms), Map::new());
        let mut other_agent = event(events::RUNNER_HEARTBEAT, 6_000);
        other_agent.agent = "agent-b".into();
        let mut other_stage = event(events::RUNNER_HEARTBEAT, 7_000);
        other_stage.stage = Some(Stage::Readiness.into());
        let mut completed = event(events::COPILOT_COMPLETED, 13_000);
        completed
            .fields
            .insert(event_fields::DURATION_MS.into(), json!(700));
        let input = TimelineDecompositionInput {
            issue_created_at: ms_to_dt(0),
            triage_completed_at: None,
            merged_at: Some(ms_to_dt(20_000)),
            closed_at: None,
            as_of: None,
            runner_events: vec![
                event(events::WORK_CLAIMED, 1_000),
                event(events::COPILOT_INVOKED, 2_000),
                event(events::RUNNER_HEARTBEAT, 5_000),
                event(events::RUNNER_HEARTBEAT, 3_000),
                other_agent,
                other_stage,
                event(events::WORK_CLAIMED, 8_000),
                event(events::RUNNER_HEARTBEAT, 9_000),
                event(events::COPILOT_INVOKED, 10_000),
                event(events::RUNNER_HEARTBEAT, 11_900),
                event(events::COPILOT_INVOKED, 12_000),
                event(events::RUNNER_HEARTBEAT, 12_200),
                completed,
                event(events::RUNNER_HEARTBEAT, 14_000),
                event(events::COPILOT_INVOKED, 15_000),
                event(events::STAGE_TRANSITION, 16_000),
                event(events::RUNNER_HEARTBEAT, 17_000),
                event(events::COPILOT_INVOKED, 18_000),
                event(events::RUNNER_HEARTBEAT, 21_000),
            ],
            github_events: Vec::new(),
        };
        let result = decompose_issue_timeline(&input);
        let active: Vec<_> = result
            .spans
            .iter()
            .filter(|s| s.bucket == PhaseBucket::ActiveAgentExecution)
            .map(|s| {
                assert_eq!(s.stage, corr.stage);
                (s.start_at.timestamp_millis(), s.end_at.timestamp_millis())
            })
            .collect();
        assert_eq!(active, [(2_000, 5_000), (10_000, 11_900), (12_300, 13_000)]);
        assert_eq!(result.copilot_llm_ms, 700);
        assert_eq!(result.unattributed_gap_ms, 13_400);
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);
    }

    #[test]
    fn orphaned_copilot_respects_snapshot_and_rework_boundaries() {
        let corr = CorrelationContext {
            agent: "agent-a".into(),
            stage: Some(Stage::Feedback.into()),
            ..Default::default()
        };
        let event =
            |name, ms| LogRecord::new(LogLevel::Info, name, &corr, ms_to_dt(ms), Map::new());
        let mut transition = event(events::STAGE_TRANSITION, 2_000);
        transition.fields.insert("to".into(), json!("feedback"));
        let mut input = TimelineDecompositionInput {
            issue_created_at: ms_to_dt(0),
            triage_completed_at: None,
            merged_at: None,
            closed_at: None,
            as_of: Some(ms_to_dt(6_000)),
            runner_events: vec![
                event(events::WORK_CLAIMED, 1_000),
                transition,
                event(events::COPILOT_INVOKED, 3_000),
                event(events::RUNNER_HEARTBEAT, 5_000),
                event(events::RUNNER_HEARTBEAT, 7_000),
                event(events::PR_MERGED, 8_000),
                event(events::RUNNER_HEARTBEAT, 9_000),
            ],
            github_events: Vec::new(),
        };
        let open = decompose_issue_timeline(&input);
        assert_eq!(open.active_agent_execution_ms, 2_000);
        assert_eq!(open.unattributed_gap_ms, 3_000);
        input.closed_at = Some(ms_to_dt(10_000));
        let closed = decompose_issue_timeline(&input);
        assert_eq!(closed.active_agent_execution_ms, 4_000);
        assert_eq!(closed.rework_active_agent_execution_ms, 4_000);
        assert_eq!(closed.rework_ms, 4_000);
        assert_eq!(Some(sum_seven_buckets(&closed)), closed.lead_time_ms);
        let unit = crate::topology::attribute_workflow_unit(
            &crate::topology::WorkflowUnitAttributionInput {
                repo: "octo/demo".into(),
                workflow: WorkflowId::feature_delivery(),
                unit_key: "issue:1".into(),
                issue_number: Some(1),
                merged_at: None,
                closed_at: input.closed_at,
                as_of: input.as_of,
                runner_events: input.runner_events,
                github_events: Vec::new(),
            },
        );
        assert_eq!(unit.stage_executions, closed.stage_executions);
        assert_eq!(unit.loop_cycles, closed.loop_cycles);
        assert_eq!(unit.loop_cycles[0].active_duration_ms, 4_000);
    }

    #[test]
    fn timeline_decomposition_preserves_human_wait_without_work_claimed() {
        let created = dt("2026-12-11T08:00:00Z");
        let triage_done = dt("2026-12-11T08:10:00Z"); // 10m = 600_000 ms
        let closed = dt("2026-12-11T17:00:00Z"); // 9h = 32_400_000 ms

        let github_events = vec![
            gh_label_event("ev-triage", 66, "unlabeled", "needs-triage", triage_done),
            gh_label_event(
                "ev-nh-on",
                66,
                "labeled",
                "needs-human",
                dt("2026-12-11T08:40:00Z"),
            ),
            gh_label_event(
                "ev-nh-off",
                66,
                "unlabeled",
                "needs-human",
                dt("2026-12-11T15:40:00Z"),
            ),
            gh_label_event(
                "ev-nc-on",
                66,
                "labeled",
                "needs-clarification",
                dt("2026-12-11T16:00:00Z"),
            ),
        ];

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: None,
            closed_at: Some(closed),
            as_of: None,
            runner_events: Vec::new(),
            github_events,
        });

        assert_eq!(result.lead_time_ms, Some(32_400_000));
        assert_eq!(result.cycle_time_ms, None);
        assert_eq!(result.pre_claim_triage_wait_ms, 600_000);
        // 7h (needs-human) + 1h (open needs-clarification until closed) = 8h
        assert_eq!(result.human_wait_ms, 28_800_000);
        // 30m (08:10..08:40) + 20m (15:40..16:00) = 50m
        assert_eq!(result.pre_claim_backlog_wait_ms, 3_000_000);
        assert_eq!(result.active_agent_execution_ms, 0);
        assert_eq!(result.remote_ci_wait_ms, 0);
        assert_eq!(result.peer_review_queue_wait_ms, 0);
        assert_eq!(result.unattributed_gap_ms, 0);
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);
        let span_sum: u64 = result.spans.iter().map(|s| s.duration_ms).sum();
        assert_eq!(Some(span_sum), result.lead_time_ms);
    }

    #[test]
    fn timeline_decomposition_preserves_pre_claim_human_wait_before_first_claim() {
        let created = dt("2026-12-11T08:00:00Z");
        let triage_done = dt("2026-12-11T08:05:00Z"); // 5m = 300_000 ms
        let first_claim = dt("2026-12-11T09:45:00Z");
        let merged = dt("2026-12-11T10:45:00Z"); // lead = 2h45m = 9_900_000 ms; cycle = 1h = 3_600_000 ms

        let corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-128".to_string(),
            stage: Some(StageId::from(Stage::Implementation)),
            issue_number: Some(128),
            ..Default::default()
        };

        let runner_events = vec![LogRecord::new(
            LogLevel::Info,
            events::WORK_CLAIMED,
            &corr,
            first_claim,
            Map::new(),
        )];

        // needs-human straddles first_claim: 08:15..09:45 (pre-claim 90m) + 09:45..10:15 (post-claim 30m)
        let github_events = vec![
            gh_label_event("ev-triage", 128, "unlabeled", "needs-triage", triage_done),
            gh_label_event(
                "ev-nh-on",
                128,
                "labeled",
                "needs-human",
                dt("2026-12-11T08:15:00Z"),
            ),
            gh_label_event(
                "ev-nh-off",
                128,
                "unlabeled",
                "needs-human",
                dt("2026-12-11T10:15:00Z"),
            ),
        ];

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events,
            github_events,
        });

        assert_eq!(result.lead_time_ms, Some(9_900_000));
        assert_eq!(result.cycle_time_ms, Some(3_600_000));
        assert_eq!(result.pre_claim_triage_wait_ms, 300_000);
        // Only 08:05..08:15 (10m) remains after subtracting pre-claim human wait (08:15..09:45)
        assert_eq!(result.pre_claim_backlog_wait_ms, 600_000);
        assert_eq!(result.human_wait_ms, 7_200_000); // full 2h preserved
        assert_eq!(result.unattributed_gap_ms, 1_800_000); // 10:15..10:45 (30m)
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);
        let span_sum: u64 = result.spans.iter().map(|s| s.duration_ms).sum();
        assert_eq!(Some(span_sum), result.lead_time_ms);
    }

    #[test]
    fn timeline_decomposition_preserves_tier2_review_queue_wait_and_ignores_tier3_claim_queue_wait()
    {
        let created = dt("2026-12-11T10:00:00Z");
        let triage_done = dt("2026-12-11T10:05:00Z"); // 5m = 300_000 ms
        let merged = dt("2026-12-11T10:45:00Z"); // 45m = 2_700_000 ms

        // Case 1: First captured work.claimed is a Tier 2 PR review claim with queue_wait_ms.
        let review_corr = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-179".to_string(),
            stage: Some(StageId::from(Stage::Review)),
            issue_number: Some(179),
            pr_number: Some(180),
            ..Default::default()
        };
        let mut tier2_fields = Map::new();
        tier2_fields.insert("tier".to_string(), json!(2));
        tier2_fields.insert("target_type".to_string(), json!("pr"));
        tier2_fields.insert(event_fields::QUEUE_WAIT_MS.to_string(), json!(180_000u64));

        let tier2_result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: Some(triage_done),
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![LogRecord::new(
                LogLevel::Info,
                events::WORK_CLAIMED,
                &review_corr,
                dt("2026-12-11T10:33:00Z"),
                tier2_fields,
            )],
            github_events: Vec::new(),
        });

        assert_eq!(tier2_result.lead_time_ms, Some(2_700_000));
        assert_eq!(tier2_result.cycle_time_ms, Some(720_000)); // 10:33..10:45 (12m)
        assert_eq!(tier2_result.pre_claim_triage_wait_ms, 300_000);
        // 10:30..10:33 (3m) preserved and subtracted from 10:05..10:33 (28m -> 25m)
        assert_eq!(tier2_result.peer_review_queue_wait_ms, 180_000);
        assert_eq!(tier2_result.pre_claim_backlog_wait_ms, 1_500_000);
        assert_eq!(tier2_result.unattributed_gap_ms, 720_000);
        assert_eq!(
            Some(sum_seven_buckets(&tier2_result)),
            tier2_result.lead_time_ms
        );
        let tier2_span_sum: u64 = tier2_result.spans.iter().map(|s| s.duration_ms).sum();
        assert_eq!(Some(tier2_span_sum), tier2_result.lead_time_ms);

        // Case 2: Tier 3 issue claims with queue_wait_ms must NOT be misattributed to peer_review_queue_wait_ms.
        let issue_corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-181".to_string(),
            stage: Some(StageId::from(Stage::Readiness)),
            issue_number: Some(181),
            ..Default::default()
        };
        let mut tier3_initial_fields = Map::new();
        tier3_initial_fields.insert("tier".to_string(), json!(3));
        tier3_initial_fields.insert("target_type".to_string(), json!("issue"));
        tier3_initial_fields.insert(event_fields::QUEUE_WAIT_MS.to_string(), json!(600_000u64));

        let mut tier3_reclaim_fields = Map::new();
        tier3_reclaim_fields.insert("tier".to_string(), json!(3));
        tier3_reclaim_fields.insert("target_type".to_string(), json!("issue"));
        tier3_reclaim_fields.insert(event_fields::QUEUE_WAIT_MS.to_string(), json!(300_000u64));

        let tier3_result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: Some(triage_done),
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &issue_corr,
                    dt("2026-12-11T10:15:00Z"),
                    tier3_initial_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &issue_corr,
                    dt("2026-12-11T10:25:00Z"),
                    tier3_reclaim_fields,
                ),
            ],
            github_events: Vec::new(),
        });

        assert_eq!(tier3_result.peer_review_queue_wait_ms, 0);
        assert_eq!(tier3_result.pre_claim_backlog_wait_ms, 600_000);
        assert_eq!(
            Some(sum_seven_buckets(&tier3_result)),
            tier3_result.lead_time_ms
        );
    }

    #[test]
    fn timeline_decomposition_prioritizes_peer_review_queue_wait_over_remote_ci_wait() {
        let created = dt("2026-12-11T10:00:00Z");
        let claimed = dt("2026-12-11T10:05:00Z");
        let merged = dt("2026-12-11T10:30:00Z");

        let author_corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-220-a".to_string(),
            stage: Some(StageId::from(Stage::Implementation)),
            issue_number: Some(220),
            pr_number: Some(236),
            ..Default::default()
        };
        let reviewer_corr = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-220-r".to_string(),
            stage: Some(StageId::from(Stage::Review)),
            issue_number: Some(220),
            pr_number: Some(236),
            ..Default::default()
        };

        // CI wait spans 10:10:00..10:15:00 (300_000 ms, including Stage 5 polling slack).
        let mut ci_fields = Map::new();
        ci_fields.insert(event_fields::WAIT_MS.to_string(), json!(300_000u64));

        // Subsequent Tier 2 review claim at 10:15:30 with 90_000 ms queue_wait (10:14:00..10:15:30),
        // overlapping CI wait across 10:14:00..10:15:00.
        let mut review_claim_fields = Map::new();
        review_claim_fields.insert("tier".to_string(), json!(2));
        review_claim_fields.insert("target_type".to_string(), json!("pr"));
        review_claim_fields.insert(event_fields::QUEUE_WAIT_MS.to_string(), json!(90_000u64));

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &author_corr,
                    claimed,
                    Map::new(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::CI_RUN_COMPLETED,
                    &author_corr,
                    dt("2026-12-11T10:15:00Z"),
                    ci_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &reviewer_corr,
                    dt("2026-12-11T10:15:30Z"),
                    review_claim_fields,
                ),
            ],
            github_events: Vec::new(),
        });

        assert_eq!(result.peer_review_queue_wait_ms, 90_000);
        // 10:10:00..10:14:00 = 240_000 ms after ceding 10:14:00..10:15:00 to peer_review_queue_wait
        assert_eq!(result.remote_ci_wait_ms, 240_000);
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);
        let post_claim_sum = result.active_agent_execution_ms
            + result.remote_ci_wait_ms
            + result.peer_review_queue_wait_ms
            + result.human_wait_ms
            + result.unattributed_gap_ms;
        assert_eq!(Some(post_claim_sum), result.cycle_time_ms);
    }

    #[test]
    fn timeline_decomposition_tracks_post_merge_stage7_execution_orthogonally() {
        let created = dt("2026-12-11T10:00:00Z");
        let claimed = dt("2026-12-11T10:10:00Z");
        let merged = dt("2026-12-11T10:30:00Z"); // lead = 30m = 1_800_000 ms; cycle = 20m = 1_200_000 ms

        let impl_corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-220".to_string(),
            stage: Some(StageId::from(Stage::Implementation)),
            issue_number: Some(220),
            pr_number: Some(236),
            ..Default::default()
        };
        let followup_corr = CorrelationContext {
            stage: Some(StageId::from(Stage::Followup)),
            ..impl_corr.clone()
        };

        let mut impl_fields = Map::new();
        impl_fields.insert(event_fields::DURATION_MS.to_string(), json!(300_000u64));
        impl_fields.insert(event_fields::LOCAL_CHECK_MS.to_string(), json!(60_000u64));

        // Post-merge Stage 7 copilot.completed: 10:30:05..10:32:00 (115_000 ms)
        let mut stage7_copilot_fields = Map::new();
        stage7_copilot_fields.insert(event_fields::DURATION_MS.to_string(), json!(115_000u64));
        stage7_copilot_fields.insert(event_fields::COPILOT_LLM_MS.to_string(), json!(115_000u64));

        // Overlapping post-merge runner_gate: 10:31:50..10:32:10 (20_000 ms) -> union = 125_000 ms
        let mut stage7_gate_fields = Map::new();
        stage7_gate_fields.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        stage7_gate_fields.insert(event_fields::DURATION_MS.to_string(), json!(20_000u64));

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &impl_corr,
                    claimed,
                    Map::new(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &impl_corr,
                    dt("2026-12-11T10:20:00Z"),
                    impl_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &followup_corr,
                    dt("2026-12-11T10:32:00Z"),
                    stage7_copilot_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COMMAND_COMPLETED,
                    &followup_corr,
                    dt("2026-12-11T10:32:10Z"),
                    stage7_gate_fields,
                ),
            ],
            github_events: Vec::new(),
        });

        assert_eq!(result.lead_time_ms, Some(1_800_000));
        assert_eq!(result.cycle_time_ms, Some(1_200_000));
        assert_eq!(result.active_agent_execution_ms, 300_000);
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);
        assert!(result.spans.iter().all(|s| s.end_at <= merged));
        assert_eq!(result.post_merge_agent_execution_ms, 125_000);
        // 240_000 (pre-merge impl) + 115_000 (post-merge Stage 7)
        assert_eq!(result.copilot_llm_ms, 355_000);
    }

    #[test]
    fn timeline_decomposition_attributes_active_execution_spans_by_stage_and_merges_same_stage() {
        let created = dt("2026-12-11T10:00:00Z");
        let claimed = dt("2026-12-11T10:05:00Z");
        let merged = dt("2026-12-11T10:30:00Z"); // lead = 25m = 1_500_000 ms

        let base_corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-318".to_string(),
            issue_number: Some(318),
            pr_number: Some(320),
            ..Default::default()
        };
        let readiness_corr = CorrelationContext {
            stage: Some(StageId::from(Stage::Readiness)),
            ..base_corr.clone()
        };
        let impl_corr = CorrelationContext {
            stage: Some(StageId::from(Stage::Implementation)),
            ..base_corr.clone()
        };
        let review_corr = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            stage: Some(StageId::from(Stage::Review)),
            ..base_corr.clone()
        };
        let custom_corr = CorrelationContext {
            stage: Some(StageId::new("custom_verify").unwrap()),
            ..base_corr.clone()
        };

        let mut readiness_fields = Map::new();
        readiness_fields.insert(event_fields::DURATION_MS.to_string(), json!(60_000u64));

        // Contiguous with readiness at 10:06:00, must remain a separate span.
        let mut impl_fields = Map::new();
        impl_fields.insert(event_fields::DURATION_MS.to_string(), json!(180_000u64));

        // Contiguous runner_gate in the same `implementation` stage (10:09:00..10:10:00)
        // must coalesce into the implementation span.
        let mut gate_fields = Map::new();
        gate_fields.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        gate_fields.insert(event_fields::DURATION_MS.to_string(), json!(60_000u64));

        let mut review_fields = Map::new();
        review_fields.insert(event_fields::DURATION_MS.to_string(), json!(120_000u64));

        let mut custom_fields = Map::new();
        custom_fields.insert(event_fields::DURATION_MS.to_string(), json!(60_000u64));

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &readiness_corr,
                    claimed,
                    Map::new(),
                ),
                // Readiness: 10:05:00..10:06:00 (60s)
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &readiness_corr,
                    dt("2026-12-11T10:06:00Z"),
                    readiness_fields,
                ),
                // Implementation copilot: 10:06:00..10:09:00 (180s)
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &impl_corr,
                    dt("2026-12-11T10:09:00Z"),
                    impl_fields,
                ),
                // Implementation runner_gate: 10:09:00..10:10:00 (60s) -> merged into 10:06:00..10:10:00 (240s)
                LogRecord::new(
                    LogLevel::Info,
                    events::COMMAND_COMPLETED,
                    &impl_corr,
                    dt("2026-12-11T10:10:00Z"),
                    gate_fields,
                ),
                // Review: 10:15:00..10:17:00 (120s)
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &review_corr,
                    dt("2026-12-11T10:17:00Z"),
                    review_fields,
                ),
                // Custom stage: 10:20:00..10:21:00 (60s)
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &custom_corr,
                    dt("2026-12-11T10:21:00Z"),
                    custom_fields,
                ),
            ],
            github_events: Vec::new(),
        });

        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);
        assert_eq!(result.active_agent_execution_ms, 480_000);

        let active_spans: Vec<&PhaseSpan> = result
            .spans
            .iter()
            .filter(|s| s.bucket == PhaseBucket::ActiveAgentExecution)
            .collect();
        assert_eq!(active_spans.len(), 4);
        assert_eq!(
            active_spans[0].stage.as_ref().map(StageId::as_str),
            Some("readiness")
        );
        assert_eq!(active_spans[0].duration_ms, 60_000);
        assert_eq!(
            active_spans[1].stage.as_ref().map(StageId::as_str),
            Some("implementation")
        );
        assert_eq!(active_spans[1].duration_ms, 240_000);
        assert_eq!(
            active_spans[2].stage.as_ref().map(StageId::as_str),
            Some("review")
        );
        assert_eq!(active_spans[2].duration_ms, 120_000);
        assert_eq!(
            active_spans[3].stage.as_ref().map(StageId::as_str),
            Some("custom_verify")
        );
        assert_eq!(active_spans[3].duration_ms, 60_000);

        // Non-execution spans remain unattributed and omit `stage` in JSON.
        for span in result
            .spans
            .iter()
            .filter(|s| s.bucket != PhaseBucket::ActiveAgentExecution)
        {
            assert_eq!(span.stage, None);
            let serialized = serde_json::to_value(span).unwrap();
            assert!(serialized.get("stage").is_none());
        }
    }

    #[test]
    fn timeline_decomposition_clips_overlapping_stages_deterministically_without_double_counting() {
        let created = dt("2026-12-11T10:00:00Z");
        let claimed = dt("2026-12-11T10:00:00Z");
        let merged = dt("2026-12-11T10:10:00Z"); // lead = 600_000 ms

        let base_corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-318-overlap".to_string(),
            issue_number: Some(318),
            pr_number: Some(321),
            ..Default::default()
        };
        let impl_corr = CorrelationContext {
            stage: Some(StageId::from(Stage::Implementation)),
            ..base_corr.clone()
        };
        let review_corr = CorrelationContext {
            stage: Some(StageId::from(Stage::Review)),
            ..base_corr.clone()
        };
        let unstaged_corr = CorrelationContext {
            stage: None,
            ..base_corr
        };

        let mut impl_fields = Map::new();
        impl_fields.insert(event_fields::DURATION_MS.to_string(), json!(120_000u64)); // 10:01..10:03

        let mut review_fields = Map::new();
        review_fields.insert(event_fields::DURATION_MS.to_string(), json!(120_000u64)); // 10:02..10:04

        // Unattributed interval 10:05..10:08 overlapped by a staged runner_gate 10:06..10:07.
        let mut unstaged_fields = Map::new();
        unstaged_fields.insert(event_fields::DURATION_MS.to_string(), json!(180_000u64));
        let mut gate_fields = Map::new();
        gate_fields.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        gate_fields.insert(event_fields::DURATION_MS.to_string(), json!(60_000u64));

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &impl_corr,
                    claimed,
                    Map::new(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &impl_corr,
                    dt("2026-12-11T10:03:00Z"),
                    impl_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &review_corr,
                    dt("2026-12-11T10:04:00Z"),
                    review_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &unstaged_corr,
                    dt("2026-12-11T10:08:00Z"),
                    unstaged_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COMMAND_COMPLETED,
                    &impl_corr,
                    dt("2026-12-11T10:07:00Z"),
                    gate_fields,
                ),
            ],
            github_events: Vec::new(),
        });

        // Union of active intervals = [10:01..10:04] (180s) + [10:05..10:08] (180s) = 360_000 ms
        assert_eq!(result.active_agent_execution_ms, 360_000);
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);

        // Verify all spans across all buckets are strictly sorted, non-overlapping, and sum to lead_time_ms.
        let span_sum: u64 = result.spans.iter().map(|s| s.duration_ms).sum();
        assert_eq!(Some(span_sum), result.lead_time_ms);
        for pair in result.spans.windows(2) {
            assert!(pair[0].end_at <= pair[1].start_at);
        }

        let active_spans: Vec<&PhaseSpan> = result
            .spans
            .iter()
            .filter(|s| s.bucket == PhaseBucket::ActiveAgentExecution)
            .collect();
        assert_eq!(active_spans.len(), 5);
        // 10:01..10:03 implementation (120s), 10:03..10:04 review (60s)
        assert_eq!(
            active_spans[0].stage.as_ref().map(StageId::as_str),
            Some("implementation")
        );
        assert_eq!(active_spans[0].duration_ms, 120_000);
        assert_eq!(
            active_spans[1].stage.as_ref().map(StageId::as_str),
            Some("review")
        );
        assert_eq!(active_spans[1].duration_ms, 60_000);
        // 10:05..10:06 None (60s), 10:06..10:07 implementation (60s), 10:07..10:08 None (60s)
        assert_eq!(active_spans[2].stage, None);
        assert_eq!(active_spans[2].duration_ms, 60_000);
        assert_eq!(
            active_spans[3].stage.as_ref().map(StageId::as_str),
            Some("implementation")
        );
        assert_eq!(active_spans[3].duration_ms, 60_000);
        assert_eq!(active_spans[4].stage, None);
        assert_eq!(active_spans[4].duration_ms, 60_000);
    }

    #[test]
    fn timeline_decomposition_computes_disjoint_option_a_rework_subtotals_and_8_bucket_identity() {
        let created = dt("2026-12-14T10:00:00Z");
        let triage_done = dt("2026-12-14T10:05:00Z"); // 5m = 300_000 ms
        let claimed = dt("2026-12-14T10:15:00Z"); // 10m backlog = 600_000 ms
        let merged = dt("2026-12-14T11:15:00Z"); // 75m lead = 4_500_000 ms, 60m cycle = 3_600_000 ms

        let base_corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-371".to_string(),
            issue_number: Some(371),
            pr_number: Some(471),
            ..Default::default()
        };
        let impl_corr = CorrelationContext {
            stage: Some(StageId::from(Stage::Implementation)),
            ..base_corr.clone()
        };
        let review_corr = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            stage: Some(StageId::from(Stage::Review)),
            ..base_corr.clone()
        };
        let feedback_corr = CorrelationContext {
            stage: Some(StageId::from(Stage::Feedback)),
            ..base_corr.clone()
        };

        // First-pass Stage 3 implementation + intra-phase local_check_retry (must stay in first_pass_active):
        // 10:15..10:20 (5m copilot) + 10:20..10:21 (1m runner_gate failure) + 10:21..10:23 (2m retry copilot) = 8m = 480_000 ms
        let mut impl_1_fields = Map::new();
        impl_1_fields.insert(event_fields::DURATION_MS.to_string(), json!(300_000u64));
        let mut impl_gate_fields = Map::new();
        impl_gate_fields.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        impl_gate_fields.insert(event_fields::DURATION_MS.to_string(), json!(60_000u64));
        let mut impl_retry_fields = Map::new();
        impl_retry_fields.insert(event_fields::DURATION_MS.to_string(), json!(120_000u64));

        // First-pass CI wait: 10:23..10:28 (5m = 300_000 ms)
        let mut ci_1_fields = Map::new();
        ci_1_fields.insert(event_fields::WAIT_MS.to_string(), json!(300_000u64));

        // First-pass PR review queue wait: 10:28..10:31 (3m = 180_000 ms)
        let mut review_claim_1 = Map::new();
        review_claim_1.insert("tier".to_string(), json!(2));
        review_claim_1.insert("target_type".to_string(), json!("pr"));
        review_claim_1.insert(event_fields::QUEUE_WAIT_MS.to_string(), json!(180_000u64));

        // Backward loop begins at 10:35:00 via REQUEST_CHANGES
        let mut req_changes = Map::new();
        req_changes.insert(event_fields::VERDICT.to_string(), json!("request_changes"));

        // Rework active execution: 10:36..10:40 (4m feedback copilot) + 10:40..10:41 (1m feedback runner_gate) = 5m = 300_000 ms
        let mut fb_copilot = Map::new();
        fb_copilot.insert(event_fields::DURATION_MS.to_string(), json!(240_000u64));
        let mut fb_gate = Map::new();
        fb_gate.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        fb_gate.insert(event_fields::DURATION_MS.to_string(), json!(60_000u64));

        // Rework CI wait: raw 10:40..10:44 (4m), overlapping 1m with active 10:40..10:41 -> disjoint 10:41..10:44 = 3m = 180_000 ms
        let mut ci_2_fields = Map::new();
        ci_2_fields.insert(event_fields::WAIT_MS.to_string(), json!(240_000u64));

        // Rework PR review queue wait: 10:45..10:47 (2m = 120_000 ms)
        let mut review_claim_2 = Map::new();
        review_claim_2.insert("tier".to_string(), json!(2));
        review_claim_2.insert("target_type".to_string(), json!("pr"));
        review_claim_2.insert(event_fields::QUEUE_WAIT_MS.to_string(), json!(120_000u64));

        // Post-rework human wait via `needs-human` (10:50..10:56 = 6m = 360_000 ms) and Stage 6 handoff (11:05..11:15 = 10m = 600_000 ms),
        // plus unattributed inter-poll gaps after 10:35:00 (must NOT be attributed to rework_ms).
        let github_events = vec![
            gh_label_event("ev-triage", 371, "unlabeled", "needs-triage", triage_done),
            gh_label_event(
                "ev-nh-on",
                371,
                "labeled",
                "needs-human",
                dt("2026-12-14T10:50:00Z"),
            ),
            gh_label_event(
                "ev-nh-off",
                371,
                "unlabeled",
                "needs-human",
                dt("2026-12-14T10:56:00Z"),
            ),
        ];

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &impl_corr,
                    claimed,
                    Map::new(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &impl_corr,
                    dt("2026-12-14T10:20:00Z"),
                    impl_1_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COMMAND_COMPLETED,
                    &impl_corr,
                    dt("2026-12-14T10:21:00Z"),
                    impl_gate_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &impl_corr,
                    dt("2026-12-14T10:23:00Z"),
                    impl_retry_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::CI_RUN_COMPLETED,
                    &impl_corr,
                    dt("2026-12-14T10:28:00Z"),
                    ci_1_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &review_corr,
                    dt("2026-12-14T10:31:00Z"),
                    review_claim_1,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::REVIEW_SUBMITTED,
                    &review_corr,
                    dt("2026-12-14T10:35:00Z"),
                    req_changes,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &feedback_corr,
                    dt("2026-12-14T10:40:00Z"),
                    fb_copilot,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COMMAND_COMPLETED,
                    &feedback_corr,
                    dt("2026-12-14T10:41:00Z"),
                    fb_gate,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::CI_RUN_COMPLETED,
                    &feedback_corr,
                    dt("2026-12-14T10:44:00Z"),
                    ci_2_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &review_corr,
                    dt("2026-12-14T10:47:00Z"),
                    review_claim_2,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::PR_HANDOFF_HUMAN_MERGE,
                    &base_corr,
                    dt("2026-12-14T11:05:00Z"),
                    Map::new(),
                ),
            ],
            github_events,
        });

        assert_eq!(result.lead_time_ms, Some(4_500_000));
        assert_eq!(result.pre_claim_triage_wait_ms, 300_000);
        assert_eq!(result.pre_claim_backlog_wait_ms, 600_000);
        // Raw totals include first-pass + rework
        assert_eq!(result.active_agent_execution_ms, 780_000); // 480k first-pass (incl. local_check_retry) + 300k rework
        assert_eq!(result.remote_ci_wait_ms, 480_000); // 300k first-pass + 180k disjoint rework
        assert_eq!(result.peer_review_queue_wait_ms, 300_000); // 180k first-pass + 120k rework
        assert_eq!(result.human_wait_ms, 960_000); // 360k needs-human + 600k handoff (excluded from rework)
        assert!(result.unattributed_gap_ms > 0);

        // Exact disjoint Option A rework sub-totals
        assert_eq!(result.rework_active_agent_execution_ms, 300_000);
        assert_eq!(result.rework_remote_ci_wait_ms, 180_000);
        assert_eq!(result.rework_peer_review_queue_wait_ms, 120_000);
        assert_eq!(
            result.rework_active_agent_execution_ms
                + result.rework_remote_ci_wait_ms
                + result.rework_peer_review_queue_wait_ms,
            result.rework_ms
        );
        assert_eq!(result.rework_ms, 600_000);

        // Exact 8-bucket 100% Lead Time additive identity (zero double-counting)
        let first_pass_active =
            result.active_agent_execution_ms - result.rework_active_agent_execution_ms;
        let first_pass_ci = result.remote_ci_wait_ms - result.rework_remote_ci_wait_ms;
        let first_pass_review =
            result.peer_review_queue_wait_ms - result.rework_peer_review_queue_wait_ms;
        assert_eq!(first_pass_active, 480_000);
        assert_eq!(first_pass_ci, 300_000);
        assert_eq!(first_pass_review, 180_000);

        let eight_bucket_sum = result.pre_claim_triage_wait_ms
            + result.pre_claim_backlog_wait_ms
            + first_pass_active
            + first_pass_ci
            + first_pass_review
            + result.rework_ms
            + result.human_wait_ms
            + result.unattributed_gap_ms;
        assert_eq!(Some(eight_bucket_sum), result.lead_time_ms);
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);
    }

    #[test]
    fn timeline_decomposition_splits_interval_straddling_rework_boundary_and_handles_zero_rework() {
        let created = dt("2026-12-14T10:00:00Z");
        let claimed = dt("2026-12-14T10:05:00Z");
        let merged = dt("2026-12-14T10:30:00Z");

        let corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-371-straddle".to_string(),
            stage: Some(StageId::from(Stage::Implementation)),
            issue_number: Some(372),
            pr_number: Some(472),
            ..Default::default()
        };

        // Zero-rework case: all rework sub-totals must be 0.
        let mut impl_fields = Map::new();
        impl_fields.insert(event_fields::DURATION_MS.to_string(), json!(180_000u64));
        let no_rework = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &corr,
                    claimed,
                    Map::new(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &corr,
                    dt("2026-12-14T10:10:00Z"),
                    impl_fields.clone(),
                ),
            ],
            github_events: Vec::new(),
        });
        assert_eq!(no_rework.rework_ms, 0);
        assert_eq!(no_rework.rework_active_agent_execution_ms, 0);
        assert_eq!(no_rework.rework_remote_ci_wait_ms, 0);
        assert_eq!(no_rework.rework_peer_review_queue_wait_ms, 0);

        // CI wait straddling `first_rework_ms` (10:12..10:18, transition to ci_fix at 10:15):
        // 10:12..10:15 (180s) stays first-pass CI; 10:15..10:18 (180s) is rework CI.
        let mut straddle_ci = Map::new();
        straddle_ci.insert(event_fields::WAIT_MS.to_string(), json!(360_000u64));
        let mut transition_fields = Map::new();
        transition_fields.insert("to".to_string(), json!("ci_fix"));

        let straddled = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &corr,
                    claimed,
                    Map::new(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &corr,
                    dt("2026-12-14T10:10:00Z"),
                    impl_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::STAGE_TRANSITION,
                    &corr,
                    dt("2026-12-14T10:15:00Z"),
                    transition_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::CI_RUN_COMPLETED,
                    &corr,
                    dt("2026-12-14T10:18:00Z"),
                    straddle_ci,
                ),
            ],
            github_events: Vec::new(),
        });

        assert_eq!(straddled.remote_ci_wait_ms, 360_000);
        assert_eq!(straddled.rework_active_agent_execution_ms, 0);
        assert_eq!(straddled.rework_remote_ci_wait_ms, 180_000);
        assert_eq!(straddled.rework_peer_review_queue_wait_ms, 0);
        assert_eq!(straddled.rework_ms, 180_000);
        assert_eq!(
            Some(
                straddled.pre_claim_triage_wait_ms
                    + straddled.pre_claim_backlog_wait_ms
                    + (straddled.active_agent_execution_ms
                        - straddled.rework_active_agent_execution_ms)
                    + (straddled.remote_ci_wait_ms - straddled.rework_remote_ci_wait_ms)
                    + (straddled.peer_review_queue_wait_ms
                        - straddled.rework_peer_review_queue_wait_ms)
                    + straddled.rework_ms
                    + straddled.human_wait_ms
                    + straddled.unattributed_gap_ms
            ),
            straddled.lead_time_ms
        );
    }

    #[test]
    fn timeline_decomposition_prefers_explicit_ci_interval_over_event_ts_fallback() {
        let created = dt("2026-12-11T10:00:00Z");
        let claimed = dt("2026-12-11T10:05:00Z");
        let merged = dt("2026-12-11T10:40:00Z");

        let corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-465".to_string(),
            stage: Some(StageId::from(Stage::CiFix)),
            issue_number: Some(465),
            pr_number: Some(470),
            ..Default::default()
        };

        // PR CI ran 10:08..10:12 (4m) but ci.run.completed was emitted at 10:30 after 18m idle.
        // Even with a deliberately larger legacy wait_ms, explicit [ci_started_at, ci_completed_at]
        // must govern interval placement and Option A rework attribution.
        let mut pr_ci_fields = Map::new();
        pr_ci_fields.insert("branch_context".to_string(), json!("pr"));
        pr_ci_fields.insert(
            event_fields::CI_STARTED_AT.to_string(),
            json!("2026-12-11T10:08:00.000Z"),
        );
        pr_ci_fields.insert(
            event_fields::CI_COMPLETED_AT.to_string(),
            json!("2026-12-11T10:12:00.000Z"),
        );
        pr_ci_fields.insert(event_fields::WAIT_MS.to_string(), json!(1_320_000u64));

        let mut req_changes = Map::new();
        req_changes.insert(event_fields::VERDICT.to_string(), json!("request_changes"));

        // Post-rework main_baseline wait: 10:31..10:34 (3m).
        let mut main_ci_fields = Map::new();
        main_ci_fields.insert("branch_context".to_string(), json!("main_baseline"));
        main_ci_fields.insert(
            event_fields::CI_STARTED_AT.to_string(),
            json!("2026-12-11T10:31:00.000Z"),
        );
        main_ci_fields.insert(
            event_fields::CI_COMPLETED_AT.to_string(),
            json!("2026-12-11T10:34:00.000Z"),
        );
        main_ci_fields.insert(event_fields::WAIT_MS.to_string(), json!(180_000u64));

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &corr,
                    claimed,
                    Map::new(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::REVIEW_SUBMITTED,
                    &corr,
                    dt("2026-12-11T10:20:00Z"),
                    req_changes,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::CI_RUN_COMPLETED,
                    &corr,
                    dt("2026-12-11T10:30:00Z"),
                    pr_ci_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::CI_RUN_COMPLETED,
                    &corr,
                    dt("2026-12-11T10:34:00Z"),
                    main_ci_fields,
                ),
            ],
            github_events: Vec::new(),
        });

        assert_eq!(result.remote_ci_wait_ms, 420_000);
        // Only the 10:31..10:34 span falls after first rework at 10:20; 10:08..10:12 is first-pass.
        assert_eq!(result.rework_remote_ci_wait_ms, 180_000);
        assert_eq!(result.rework_ms, 180_000);
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);
        assert_eq!(
            result.rework_ms,
            result.rework_active_agent_execution_ms
                + result.rework_remote_ci_wait_ms
                + result.rework_peer_review_queue_wait_ms
        );

        let ci_spans: Vec<_> = result
            .spans
            .iter()
            .filter(|s| s.bucket == PhaseBucket::RemoteCiWait)
            .collect();
        assert_eq!(ci_spans.len(), 2);
        assert_eq!(ci_spans[0].start_at, dt("2026-12-11T10:08:00Z"));
        assert_eq!(ci_spans[0].end_at, dt("2026-12-11T10:12:00Z"));
        assert_eq!(ci_spans[1].start_at, dt("2026-12-11T10:31:00Z"));
        assert_eq!(ci_spans[1].end_at, dt("2026-12-11T10:34:00Z"));
    }

    #[test]
    fn timeline_decomposition_falls_back_to_wait_ms_for_legacy_or_invalid_ci_timestamps() {
        let created = dt("2026-12-11T10:00:00Z");
        let claimed = dt("2026-12-11T10:05:00Z");
        let merged = dt("2026-12-11T10:30:00Z");

        let corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-465-legacy".to_string(),
            stage: Some(StageId::from(Stage::CiFix)),
            issue_number: Some(465),
            pr_number: Some(471),
            ..Default::default()
        };

        // 1. Legacy record without ci_started_at/ci_completed_at: [10:13..10:15] (120s)
        let mut legacy = Map::new();
        legacy.insert(event_fields::WAIT_MS.to_string(), json!(120_000u64));

        // 2. Malformed ci_started_at -> fallback [10:19..10:20] (60s)
        let mut malformed = Map::new();
        malformed.insert(
            event_fields::CI_STARTED_AT.to_string(),
            json!("not-a-timestamp"),
        );
        malformed.insert(
            event_fields::CI_COMPLETED_AT.to_string(),
            json!("2026-12-11T10:20:00Z"),
        );
        malformed.insert(event_fields::WAIT_MS.to_string(), json!(60_000u64));

        // 3. Inverted ci_completed_at <= ci_started_at -> fallback [10:24..10:25] (60s)
        let mut inverted = Map::new();
        inverted.insert(
            event_fields::CI_STARTED_AT.to_string(),
            json!("2026-12-11T10:25:00Z"),
        );
        inverted.insert(
            event_fields::CI_COMPLETED_AT.to_string(),
            json!("2026-12-11T10:24:00Z"),
        );
        inverted.insert(event_fields::WAIT_MS.to_string(), json!(60_000u64));

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &corr,
                    claimed,
                    Map::new(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::CI_RUN_COMPLETED,
                    &corr,
                    dt("2026-12-11T10:15:00Z"),
                    legacy,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::CI_RUN_COMPLETED,
                    &corr,
                    dt("2026-12-11T10:20:00Z"),
                    malformed,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::CI_RUN_COMPLETED,
                    &corr,
                    dt("2026-12-11T10:25:00Z"),
                    inverted,
                ),
            ],
            github_events: Vec::new(),
        });

        assert_eq!(result.remote_ci_wait_ms, 240_000);
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);
    }

    #[test]
    fn timeline_decomposition_attributes_tier2_bounced_pr_ci_and_deduplicates_stage5b_and_baselines()
     {
        let created = dt("2026-12-11T10:00:00Z");
        let claimed = dt("2026-12-11T10:05:00Z");
        let merged = dt("2026-12-11T10:30:00Z");
        let sha_v1 = "a".repeat(40);
        let sha_v2 = "b".repeat(40);

        let author_corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-466-author".to_string(),
            stage: Some(StageId::from(Stage::CiFix)),
            issue_number: Some(466),
            pr_number: Some(472),
            head_sha: Some(sha_v2.clone()),
            ..Default::default()
        };
        let reviewer_corr_v1 = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-466-reviewer-1".to_string(),
            stage: Some(StageId::from(Stage::Review)),
            issue_number: Some(466),
            pr_number: Some(472),
            head_sha: Some(sha_v1),
            ..Default::default()
        };
        let reviewer_corr_v2 = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-466-reviewer-2".to_string(),
            stage: Some(StageId::from(Stage::Review)),
            issue_number: Some(466),
            pr_number: Some(472),
            head_sha: Some(sha_v2),
            ..Default::default()
        };

        // Commit v1: CI ran 10:08:00..10:10:47 (167s), claimed in Tier 2 at 10:12:00 (73s queue wait),
        // then bounced in Stage 4 with REQUEST_CHANGES at 10:14:00 (Stage 5b never ran on v1).
        let mut tier2_v1_fields = Map::new();
        tier2_v1_fields.insert("branch_context".to_string(), json!("pr"));
        tier2_v1_fields.insert(
            event_fields::CI_STARTED_AT.to_string(),
            json!("2026-12-11T10:08:00.000Z"),
        );
        tier2_v1_fields.insert(
            event_fields::CI_COMPLETED_AT.to_string(),
            json!("2026-12-11T10:10:47.000Z"),
        );
        tier2_v1_fields.insert(event_fields::WAIT_MS.to_string(), json!(167_000u64));
        tier2_v1_fields.insert("outcome".to_string(), json!("passed"));
        tier2_v1_fields.insert("check_count".to_string(), json!(2u64));
        tier2_v1_fields.insert("failed_count".to_string(), json!(0u64));
        tier2_v1_fields.insert(
            event_fields::SOURCE.to_string(),
            json!(TIER2_REVIEW_CLAIM_SOURCE),
        );
        let mut tier2_v1_ev = LogRecord::new(
            LogLevel::Info,
            events::CI_RUN_COMPLETED,
            &reviewer_corr_v1,
            dt("2026-12-11T10:12:00Z"),
            tier2_v1_fields,
        );
        tier2_v1_ev.event_id = "ev-tier2-v1".to_string();

        let mut tier2_claim_v1 = Map::new();
        tier2_claim_v1.insert("tier".to_string(), json!(2u64));
        tier2_claim_v1.insert("target_type".to_string(), json!("pr"));
        tier2_claim_v1.insert("target_number".to_string(), json!(472u64));
        tier2_claim_v1.insert(event_fields::QUEUE_WAIT_MS.to_string(), json!(73_000u64));

        let mut req_changes = Map::new();
        req_changes.insert(
            event_fields::VERDICT.to_string(),
            json!(ReviewVerdict::RequestChanges.as_str()),
        );

        // Commit v2: CI ran 10:18:00..10:21:00 (180s), observed by BOTH Tier 2 and Stage 5b.
        let mut tier2_v2_fields = Map::new();
        tier2_v2_fields.insert("branch_context".to_string(), json!("pr"));
        tier2_v2_fields.insert(
            event_fields::CI_STARTED_AT.to_string(),
            json!("2026-12-11T10:18:00.000Z"),
        );
        tier2_v2_fields.insert(
            event_fields::CI_COMPLETED_AT.to_string(),
            json!("2026-12-11T10:21:00.000Z"),
        );
        tier2_v2_fields.insert(event_fields::WAIT_MS.to_string(), json!(180_000u64));
        tier2_v2_fields.insert("outcome".to_string(), json!("passed"));
        tier2_v2_fields.insert(
            event_fields::SOURCE.to_string(),
            json!(TIER2_REVIEW_CLAIM_SOURCE),
        );
        let mut tier2_v2_ev = LogRecord::new(
            LogLevel::Info,
            events::CI_RUN_COMPLETED,
            &reviewer_corr_v2,
            dt("2026-12-11T10:22:00Z"),
            tier2_v2_fields,
        );
        tier2_v2_ev.event_id = "ev-tier2-v2".to_string();

        let mut stage5b_v2_fields = Map::new();
        stage5b_v2_fields.insert("branch_context".to_string(), json!("pr"));
        stage5b_v2_fields.insert(
            event_fields::CI_STARTED_AT.to_string(),
            json!("2026-12-11T10:18:00.000Z"),
        );
        stage5b_v2_fields.insert(
            event_fields::CI_COMPLETED_AT.to_string(),
            json!("2026-12-11T10:21:00.000Z"),
        );
        stage5b_v2_fields.insert(event_fields::WAIT_MS.to_string(), json!(180_000u64));
        stage5b_v2_fields.insert("outcome".to_string(), json!("passed"));
        let mut stage5b_v2_ev = LogRecord::new(
            LogLevel::Info,
            events::CI_RUN_COMPLETED,
            &author_corr,
            dt("2026-12-11T10:26:00Z"),
            stage5b_v2_fields,
        );
        stage5b_v2_ev.event_id = "ev-stage5b-v2".to_string();

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &author_corr,
                    claimed,
                    Map::new(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &reviewer_corr_v1,
                    dt("2026-12-11T10:12:00Z"),
                    tier2_claim_v1,
                ),
                tier2_v1_ev.clone(),
                LogRecord::new(
                    LogLevel::Info,
                    events::REVIEW_SUBMITTED,
                    &reviewer_corr_v1,
                    dt("2026-12-11T10:14:00Z"),
                    req_changes,
                ),
                tier2_v2_ev.clone(),
                stage5b_v2_ev.clone(),
            ],
            github_events: Vec::new(),
        });

        // 167s (bounced v1 from Tier 2) + 180s (deduplicated v2 from Tier 2 + Stage 5b) = 347s.
        assert_eq!(result.remote_ci_wait_ms, 347_000);
        assert_eq!(result.peer_review_queue_wait_ms, 73_000);
        assert_eq!(result.rework_remote_ci_wait_ms, 180_000);
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);

        let ci_spans: Vec<_> = result
            .spans
            .iter()
            .filter(|s| s.bucket == PhaseBucket::RemoteCiWait)
            .collect();
        assert_eq!(ci_spans.len(), 2);
        assert_eq!(ci_spans[0].start_at, dt("2026-12-11T10:08:00Z"));
        assert_eq!(ci_spans[0].end_at, dt("2026-12-11T10:10:47Z"));
        assert_eq!(ci_spans[1].start_at, dt("2026-12-11T10:18:00Z"));
        assert_eq!(ci_spans[1].end_at, dt("2026-12-11T10:21:00Z"));

        // Bounced v1 CI window must not appear in unattributed_gap.
        assert!(
            !result.spans.iter().any(|s| {
                s.bucket == PhaseBucket::UnattributedGap
                    && s.start_at < dt("2026-12-11T10:10:47Z")
                    && s.end_at > dt("2026-12-11T10:08:00Z")
            }),
            "v1 CI window must be attributed to remote_ci_wait rather than unattributed_gap"
        );

        // Tier 2 ci.run.completed observations must not project into execution_baselines,
        // preventing double-counting alongside Stage 5b.
        assert!(project_execution_baseline(&tier2_v1_ev).is_none());
        assert!(project_execution_baseline(&tier2_v2_ev).is_none());
        let baselines = project_execution_baselines(&[tier2_v1_ev, tier2_v2_ev, stage5b_v2_ev]);
        assert_eq!(baselines.len(), 1);
        assert_eq!(baselines[0].event_id, "ev-stage5b-v2");
        assert_eq!(baselines[0].source, "ci_run");
        assert_eq!(baselines[0].duration_ms, 180_000);
    }

    #[test]
    fn timeline_decomposition_coalesces_subsecond_same_stage_slivers_and_preserves_boundaries() {
        let created = dt("2026-12-15T10:00:00Z");
        let claimed = dt("2026-12-15T10:01:00Z");
        let merged = dt("2026-12-15T10:10:00Z"); // lead = 540_000 ms, cycle = 480_000 ms

        let base_corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-540-slivers".to_string(),
            issue_number: Some(540),
            pr_number: Some(541),
            ..Default::default()
        };
        let impl_corr = CorrelationContext {
            stage: Some(StageId::from(Stage::Implementation)),
            ..base_corr.clone()
        };
        let review_corr = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            stage: Some(StageId::from(Stage::Review)),
            ..base_corr.clone()
        };
        let unstaged_corr = CorrelationContext {
            stage: None,
            ..base_corr
        };

        // 1. Same-stage sub-second slivers:
        //    - copilot.completed: 10:01:00.000..10:02:00.000 (60_000 ms, llm=50_000 ms)
        //    - 45ms sliver -> runner_gate: 10:02:00.045..10:02:30.045 (30_000 ms)
        //    - 999ms boundary sliver -> runner_gate: 10:02:31.044..10:02:41.044 (10_000 ms)
        //    Coalesced span: 10:01:00.000..10:02:41.044 = 101_044 ms (includes 45 + 999 = 1_044 ms slivers).
        let mut impl_copilot = Map::new();
        impl_copilot.insert(event_fields::DURATION_MS.to_string(), json!(60_000u64));
        impl_copilot.insert(event_fields::COPILOT_LLM_MS.to_string(), json!(50_000u64));

        let mut impl_gate_1 = Map::new();
        impl_gate_1.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        impl_gate_1.insert(event_fields::DURATION_MS.to_string(), json!(30_000u64));

        let mut impl_gate_2 = Map::new();
        impl_gate_2.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        impl_gate_2.insert(event_fields::DURATION_MS.to_string(), json!(10_000u64));

        // 2. Exact 1_000 ms same-stage gap: MUST NOT coalesce.
        //    10:02:42.044..10:02:52.044 (10_000 ms), gap = 1_000 ms.
        let mut impl_gate_3 = Map::new();
        impl_gate_3.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        impl_gate_3.insert(event_fields::DURATION_MS.to_string(), json!(10_000u64));

        // 3. Cross-stage sub-second gap (30 ms): implementation -> review MUST NOT coalesce.
        //    review copilot: 10:02:52.074..10:03:52.074 (60_000 ms, llm=60_000 ms).
        let mut review_copilot = Map::new();
        review_copilot.insert(event_fields::DURATION_MS.to_string(), json!(60_000u64));
        review_copilot.insert(event_fields::COPILOT_LLM_MS.to_string(), json!(60_000u64));

        // 4. Two unstaged (stage: None) intervals separated by 40 ms: MUST NOT coalesce.
        //    10:05:00.000..10:05:10.000 (10_000 ms) and 10:05:10.040..10:05:20.040 (10_000 ms).
        let mut unstaged_1 = Map::new();
        unstaged_1.insert(event_fields::DURATION_MS.to_string(), json!(10_000u64));
        unstaged_1.insert(event_fields::COPILOT_LLM_MS.to_string(), json!(10_000u64));
        let mut unstaged_2 = Map::new();
        unstaged_2.insert(event_fields::DURATION_MS.to_string(), json!(10_000u64));
        unstaged_2.insert(event_fields::COPILOT_LLM_MS.to_string(), json!(10_000u64));

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &impl_corr,
                    claimed,
                    Map::new(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:02:00.000Z"),
                    impl_copilot,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COMMAND_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:02:30.045Z"),
                    impl_gate_1,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COMMAND_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:02:41.044Z"),
                    impl_gate_2,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COMMAND_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:02:52.044Z"),
                    impl_gate_3,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &review_corr,
                    dt("2026-12-15T10:03:52.074Z"),
                    review_copilot,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &unstaged_corr,
                    dt("2026-12-15T10:05:10.000Z"),
                    unstaged_1,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &unstaged_corr,
                    dt("2026-12-15T10:05:20.040Z"),
                    unstaged_2,
                ),
            ],
            github_events: Vec::new(),
        });

        // Active total: 101_044 + 10_000 + 60_000 + 10_000 + 10_000 = 191_044 ms
        assert_eq!(result.active_agent_execution_ms, 191_044);
        // Sub-attributions remain exact and uninflated by coalesced slivers:
        assert_eq!(result.copilot_llm_ms, 130_000);
        assert_eq!(result.local_checks_ms, 50_000);
        // Exact 7-bucket Lead Time & 5-bucket Cycle Time identities:
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);
        let post_claim_sum = result.active_agent_execution_ms
            + result.remote_ci_wait_ms
            + result.peer_review_queue_wait_ms
            + result.human_wait_ms
            + result.unattributed_gap_ms;
        assert_eq!(Some(post_claim_sum), result.cycle_time_ms);

        let active_spans: Vec<&PhaseSpan> = result
            .spans
            .iter()
            .filter(|s| s.bucket == PhaseBucket::ActiveAgentExecution)
            .collect();
        assert_eq!(active_spans.len(), 5);
        assert_eq!(
            active_spans[0].stage.as_ref().map(StageId::as_str),
            Some("implementation")
        );
        assert_eq!(active_spans[0].duration_ms, 101_044);
        assert_eq!(
            active_spans[1].stage.as_ref().map(StageId::as_str),
            Some("implementation")
        );
        assert_eq!(active_spans[1].duration_ms, 10_000);
        assert_eq!(
            active_spans[2].stage.as_ref().map(StageId::as_str),
            Some("review")
        );
        assert_eq!(active_spans[2].duration_ms, 60_000);
        assert_eq!(active_spans[3].stage, None);
        assert_eq!(active_spans[3].duration_ms, 10_000);
        assert_eq!(active_spans[4].stage, None);
        assert_eq!(active_spans[4].duration_ms, 10_000);

        let gap_durations: Vec<u64> = result
            .spans
            .iter()
            .filter(|s| s.bucket == PhaseBucket::UnattributedGap)
            .map(|s| s.duration_ms)
            .collect();
        // 1_000 ms (exact boundary), 30 ms (cross-stage), ~67_926 ms (review->unstaged),
        // 40 ms (unstaged->unstaged), and trailing gap to merge.
        assert!(gap_durations.contains(&1_000));
        assert!(gap_durations.contains(&30));
        assert!(gap_durations.contains(&40));
        assert!(!gap_durations.contains(&45));
        assert!(!gap_durations.contains(&999));
    }

    #[test]
    fn timeline_decomposition_does_not_coalesce_sliver_overlapping_higher_precedence_waits() {
        let created = dt("2026-12-15T10:00:00Z");
        let claimed = dt("2026-12-15T10:01:00Z");
        let merged = dt("2026-12-15T10:10:00Z");

        let impl_corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-540-wait".to_string(),
            stage: Some(StageId::from(Stage::Implementation)),
            issue_number: Some(540),
            pr_number: Some(542),
            ..Default::default()
        };
        let reviewer_corr = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            stage: Some(StageId::from(Stage::Review)),
            ..impl_corr.clone()
        };

        // Pair 1 (human_wait overlap): 10:01:00..10:01:10 and 10:01:10.500..10:01:20.500
        // with `needs-human` spanning 10:01:10.100..10:01:10.400 (300 ms inside 500 ms gap).
        let mut dur_10s = Map::new();
        dur_10s.insert(event_fields::DURATION_MS.to_string(), json!(10_000u64));

        // Pair 2 (peer_review_queue_wait overlap): 10:02:00..10:02:10 and 10:02:10.500..10:02:20.500
        // with Tier 2 review queue wait spanning 10:02:10.000..10:02:10.500 (500 ms).
        let mut review_claim = Map::new();
        review_claim.insert("tier".to_string(), json!(2));
        review_claim.insert("target_type".to_string(), json!("pr"));
        review_claim.insert(event_fields::QUEUE_WAIT_MS.to_string(), json!(500u64));

        // Pair 3 (remote_ci_wait overlap): 10:03:00..10:03:10 and 10:03:10.400..10:03:20.400
        // with remote CI wait spanning 10:03:10.000..10:03:10.400 (400 ms).
        let mut ci_fields = Map::new();
        ci_fields.insert(
            event_fields::CI_STARTED_AT.to_string(),
            json!("2026-12-15T10:03:10.000Z"),
        );
        ci_fields.insert(
            event_fields::CI_COMPLETED_AT.to_string(),
            json!("2026-12-15T10:03:10.400Z"),
        );

        let github_events = vec![
            gh_label_event(
                "ev-nh-1",
                540,
                "labeled",
                "needs-human",
                dt("2026-12-15T10:01:10.100Z"),
            ),
            gh_label_event(
                "ev-nh-2",
                540,
                "unlabeled",
                "needs-human",
                dt("2026-12-15T10:01:10.400Z"),
            ),
        ];

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &impl_corr,
                    claimed,
                    Map::new(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:01:10.000Z"),
                    dur_10s.clone(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:01:20.500Z"),
                    dur_10s.clone(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:02:10.000Z"),
                    dur_10s.clone(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &reviewer_corr,
                    dt("2026-12-15T10:02:10.500Z"),
                    review_claim,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:02:20.500Z"),
                    dur_10s.clone(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:03:10.000Z"),
                    dur_10s.clone(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::CI_RUN_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:03:10.400Z"),
                    ci_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:03:20.400Z"),
                    dur_10s,
                ),
            ],
            github_events,
        });

        assert_eq!(result.active_agent_execution_ms, 60_000);
        assert_eq!(result.human_wait_ms, 300);
        assert_eq!(result.peer_review_queue_wait_ms, 500);
        assert_eq!(result.remote_ci_wait_ms, 400);
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);

        let active_count = result
            .spans
            .iter()
            .filter(|s| s.bucket == PhaseBucket::ActiveAgentExecution)
            .count();
        assert_eq!(active_count, 6);
    }

    #[test]
    fn timeline_decomposition_attributes_stage_completed_intervals_and_post_merge_clamping() {
        let created = dt("2026-12-15T10:00:00Z");
        let claimed = dt("2026-12-15T10:05:00Z");
        let merged = dt("2026-12-15T10:20:00Z"); // lead = 1_200_000 ms, cycle = 900_000 ms

        let base_corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-540-stage-completed".to_string(),
            issue_number: Some(540),
            pr_number: Some(543),
            ..Default::default()
        };
        let impl_corr = CorrelationContext {
            stage: Some(StageId::from(Stage::Implementation)),
            ..base_corr.clone()
        };
        let merge_corr = CorrelationContext {
            stage: Some(StageId::merge()),
            ..base_corr.clone()
        };
        let followup_corr = CorrelationContext {
            stage: Some(StageId::from(Stage::Followup)),
            ..base_corr
        };

        // 1. Explicit started_at / completed_at with lagged ev.ts:
        //    Stage 3 setup: 10:05:00.000..10:05:10.000 (10_000 ms)
        let mut setup_fields = Map::new();
        setup_fields.insert(event_fields::PHASE.to_string(), json!("setup"));
        setup_fields.insert(
            event_fields::STARTED_AT.to_string(),
            json!("2026-12-15T10:05:00.000Z"),
        );
        setup_fields.insert(
            event_fields::COMPLETED_AT.to_string(),
            json!("2026-12-15T10:05:10.000Z"),
        );
        setup_fields.insert(event_fields::DURATION_MS.to_string(), json!(10_000u64));

        // 2. Copilot execution 35ms after setup: 10:05:10.035..10:08:10.035 (180_000 ms, llm=150_000 ms)
        let mut impl_copilot = Map::new();
        impl_copilot.insert(event_fields::DURATION_MS.to_string(), json!(180_000u64));
        impl_copilot.insert(event_fields::COPILOT_LLM_MS.to_string(), json!(150_000u64));

        // 3. Runner gate 25ms after copilot: 10:08:10.060..10:09:10.060 (60_000 ms)
        let mut impl_gate = Map::new();
        impl_gate.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        impl_gate.insert(event_fields::DURATION_MS.to_string(), json!(60_000u64));

        // 4. Fallback `ts - duration_ms` (no explicit started_at/completed_at):
        //    PR push/open 40ms after runner_gate: 10:09:10.100..10:09:20.100 (10_000 ms)
        //    Total coalesced implementation span: 10:05:00.000..10:09:20.100 = 260_100 ms.
        let mut pr_open_fields = Map::new();
        pr_open_fields.insert(event_fields::PHASE.to_string(), json!("pr_open"));
        pr_open_fields.insert(event_fields::DURATION_MS.to_string(), json!(10_000u64));

        // 5. Stage 6 `merge` orchestration straddling `merged_at` (10:20:00):
        //    10:19:52.000..10:20:03.000 (11_000 ms) -> 8_000 ms pre-merge + 3_000 ms post-merge.
        let mut merge_fields = Map::new();
        merge_fields.insert(event_fields::PHASE.to_string(), json!("merge"));
        merge_fields.insert(
            event_fields::STARTED_AT.to_string(),
            json!("2026-12-15T10:19:52.000Z"),
        );
        merge_fields.insert(
            event_fields::COMPLETED_AT.to_string(),
            json!("2026-12-15T10:20:03.000Z"),
        );
        merge_fields.insert(event_fields::DURATION_MS.to_string(), json!(11_000u64));

        // 6. Post-merge Stage 7 `followup` orchestration (10:20:10..10:20:25 = 15_000 ms)
        //    overlapping a Stage 7 copilot.completed (10:20:20..10:21:00 = 40_000 ms, llm=40_000 ms)
        //    -> union of [10:20:00..10:20:03] (3s) + [10:20:10..10:21:00] (50s) = 53_000 ms post-merge.
        let mut followup_stage = Map::new();
        followup_stage.insert(event_fields::PHASE.to_string(), json!("setup"));
        followup_stage.insert(
            event_fields::STARTED_AT.to_string(),
            json!("2026-12-15T10:20:10.000Z"),
        );
        followup_stage.insert(
            event_fields::COMPLETED_AT.to_string(),
            json!("2026-12-15T10:20:25.000Z"),
        );
        let mut followup_copilot = Map::new();
        followup_copilot.insert(event_fields::DURATION_MS.to_string(), json!(40_000u64));
        followup_copilot.insert(event_fields::COPILOT_LLM_MS.to_string(), json!(40_000u64));
        followup_copilot.insert("ai_credits".to_string(), json!(0.75f64));

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: vec![
                LogRecord::new(
                    LogLevel::Info,
                    events::WORK_CLAIMED,
                    &impl_corr,
                    claimed,
                    Map::new(),
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::STAGE_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:05:10.050Z"), // lagged ev.ts; explicit timestamps win
                    setup_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:08:10.035Z"),
                    impl_copilot,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COMMAND_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:09:10.060Z"),
                    impl_gate,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::STAGE_COMPLETED,
                    &impl_corr,
                    dt("2026-12-15T10:09:20.100Z"),
                    pr_open_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::STAGE_COMPLETED,
                    &merge_corr,
                    dt("2026-12-15T10:20:03.000Z"),
                    merge_fields,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::STAGE_COMPLETED,
                    &followup_corr,
                    dt("2026-12-15T10:20:25.000Z"),
                    followup_stage,
                ),
                LogRecord::new(
                    LogLevel::Info,
                    events::COPILOT_COMPLETED,
                    &followup_corr,
                    dt("2026-12-15T10:21:00.000Z"),
                    followup_copilot,
                ),
            ],
            github_events: Vec::new(),
        });

        // Pre-merge active execution: 260_100 ms (implementation) + 8_000 ms (merge) = 268_100 ms
        assert_eq!(result.active_agent_execution_ms, 268_100);
        // Post-merge active execution: 3_000 ms (merge tail) + 50_000 ms (followup union) = 53_000 ms
        assert_eq!(result.post_merge_agent_execution_ms, 53_000);
        // `stage.completed` MUST NOT alter `copilot_llm_ms` or `local_checks_ms`:
        assert_eq!(result.copilot_llm_ms, 190_000); // 150_000 + 40_000
        assert_eq!(result.local_checks_ms, 60_000);
        // Exact 7-bucket Lead Time & 5-bucket Cycle Time identities, all spans <= merged:
        assert_eq!(result.lead_time_ms, Some(1_200_000));
        assert_eq!(result.cycle_time_ms, Some(900_000));
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);
        assert!(result.spans.iter().all(|s| s.end_at <= merged));

        let active_spans: Vec<&PhaseSpan> = result
            .spans
            .iter()
            .filter(|s| s.bucket == PhaseBucket::ActiveAgentExecution)
            .collect();
        assert_eq!(active_spans.len(), 2);
        assert_eq!(
            active_spans[0].stage.as_ref().map(StageId::as_str),
            Some("implementation")
        );
        assert_eq!(active_spans[0].duration_ms, 260_100);
        assert_eq!(
            active_spans[1].stage.as_ref().map(StageId::as_str),
            Some("merge")
        );
        assert_eq!(active_spans[1].duration_ms, 8_000);

        // ADR 0017 stage-visit attribution: orchestration time reaches `implementation`,
        // `local_checks` (post-gate `pr_open` without spurious backward edge), and post-merge
        // `followup` (merging 15s orchestration + overlapping 40s Copilot into 50s without
        // inflating Copilot credits).
        let impl_visit = result
            .stage_executions
            .iter()
            .find(|v| v.node_id == "implementation")
            .expect("implementation visit recorded");
        assert_eq!(impl_visit.active_duration_ms, 190_000);
        let local_checks_visit = result
            .stage_executions
            .iter()
            .find(|v| v.node_id == "local_checks")
            .expect("local_checks visit recorded");
        assert_eq!(local_checks_visit.active_duration_ms, 70_000);
        let followup_visit = result
            .stage_executions
            .iter()
            .find(|v| v.node_id == "followup")
            .expect("followup visit recorded");
        assert_eq!(followup_visit.pass_kind, SpanPassKind::FirstPass);
        assert_eq!(
            followup_visit.stage.as_ref().map(StageId::as_str),
            Some("followup")
        );
        assert_eq!(followup_visit.wall_clock_ms, 50_000);
        assert_eq!(followup_visit.active_duration_ms, 50_000);
        assert!((followup_visit.ai_credits - 0.75).abs() < f64::EPSILON);
        assert!(
            !result
                .transitions
                .iter()
                .any(|t| t.from_node == "local_checks" && t.to_node == "implementation"),
            "post-gate pr_open orchestration must not emit a spurious backward edge: {:?}",
            result.transitions
        );
    }

    #[test]
    fn timeline_decomposition_preserves_option_a_rework_and_topology_parity_with_stage_completed() {
        let created = dt("2026-12-15T10:00:00Z");
        let claimed = dt("2026-12-15T10:05:00Z");
        let merged = dt("2026-12-15T10:30:00Z"); // lead = 1_500_000 ms, cycle = 1_200_000 ms

        let base_corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-540-rework".to_string(),
            issue_number: Some(540),
            pr_number: Some(544),
            ..Default::default()
        };
        let impl_corr = CorrelationContext {
            stage: Some(StageId::from(Stage::Implementation)),
            ..base_corr.clone()
        };
        let review_corr = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            stage: Some(StageId::from(Stage::Review)),
            ..base_corr.clone()
        };
        let feedback_corr = CorrelationContext {
            stage: Some(StageId::from(Stage::Feedback)),
            ..base_corr
        };

        // First pass: implementation copilot 10:05:00..10:08:00 (180_000 ms) + 40ms sliver +
        // runner_gate 10:08:00.040..10:09:00.040 (60_000 ms) -> 240_040 ms first-pass active.
        let mut impl_copilot = Map::new();
        impl_copilot.insert(event_fields::DURATION_MS.to_string(), json!(180_000u64));
        impl_copilot.insert(event_fields::COPILOT_LLM_MS.to_string(), json!(180_000u64));
        let mut impl_gate = Map::new();
        impl_gate.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        impl_gate.insert(event_fields::DURATION_MS.to_string(), json!(60_000u64));

        // Backward loop begins at 10:12:00 via REQUEST_CHANGES.
        let mut req_changes = Map::new();
        req_changes.insert(event_fields::VERDICT.to_string(), json!("request_changes"));

        // Rework inside backward loop:
        //   - feedback stage.completed (setup): 10:12:10.000..10:12:20.000 (10_000 ms)
        //   - 30ms sliver -> feedback copilot: 10:12:20.030..10:15:20.030 (180_000 ms)
        //   - 20ms sliver -> feedback runner_gate: 10:15:20.050..10:16:20.050 (60_000 ms)
        //   Coalesced rework active = 10:12:10.000..10:16:20.050 = 250_050 ms.
        let mut fb_setup = Map::new();
        fb_setup.insert(event_fields::PHASE.to_string(), json!("setup"));
        fb_setup.insert(
            event_fields::STARTED_AT.to_string(),
            json!("2026-12-15T10:12:10.000Z"),
        );
        fb_setup.insert(
            event_fields::COMPLETED_AT.to_string(),
            json!("2026-12-15T10:12:20.000Z"),
        );
        let mut fb_copilot = Map::new();
        fb_copilot.insert(event_fields::DURATION_MS.to_string(), json!(180_000u64));
        fb_copilot.insert(event_fields::COPILOT_LLM_MS.to_string(), json!(180_000u64));
        let mut fb_gate = Map::new();
        fb_gate.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        fb_gate.insert(event_fields::DURATION_MS.to_string(), json!(60_000u64));

        let mut approve = Map::new();
        approve.insert(event_fields::VERDICT.to_string(), json!("approve"));

        let runner_events = vec![
            LogRecord::new(
                LogLevel::Info,
                events::WORK_CLAIMED,
                &impl_corr,
                claimed,
                Map::new(),
            ),
            LogRecord::new(
                LogLevel::Info,
                events::COPILOT_COMPLETED,
                &impl_corr,
                dt("2026-12-15T10:08:00.000Z"),
                impl_copilot,
            ),
            LogRecord::new(
                LogLevel::Info,
                events::COMMAND_COMPLETED,
                &impl_corr,
                dt("2026-12-15T10:09:00.040Z"),
                impl_gate,
            ),
            LogRecord::new(
                LogLevel::Info,
                events::REVIEW_SUBMITTED,
                &review_corr,
                dt("2026-12-15T10:12:00.000Z"),
                req_changes,
            ),
            LogRecord::new(
                LogLevel::Info,
                events::STAGE_COMPLETED,
                &feedback_corr,
                dt("2026-12-15T10:12:20.000Z"),
                fb_setup,
            ),
            LogRecord::new(
                LogLevel::Info,
                events::COPILOT_COMPLETED,
                &feedback_corr,
                dt("2026-12-15T10:15:20.030Z"),
                fb_copilot,
            ),
            LogRecord::new(
                LogLevel::Info,
                events::COMMAND_COMPLETED,
                &feedback_corr,
                dt("2026-12-15T10:16:20.050Z"),
                fb_gate,
            ),
            LogRecord::new(
                LogLevel::Info,
                events::REVIEW_SUBMITTED,
                &review_corr,
                dt("2026-12-15T10:18:00.000Z"),
                approve,
            ),
        ];

        let result = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: created,
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: runner_events.clone(),
            github_events: Vec::new(),
        });

        assert_eq!(result.active_agent_execution_ms, 490_090); // 240_040 + 250_050
        assert_eq!(result.rework_active_agent_execution_ms, 250_050);
        assert_eq!(
            result.active_agent_execution_ms - result.rework_active_agent_execution_ms,
            240_040
        );
        assert_eq!(result.rework_ms, 250_050);
        assert_eq!(result.copilot_llm_ms, 360_000);
        assert_eq!(result.local_checks_ms, 120_000);
        assert_eq!(Some(sum_seven_buckets(&result)), result.lead_time_ms);

        // Option A 8-bucket identity:
        let eight_bucket_sum = result.pre_claim_triage_wait_ms
            + result.pre_claim_backlog_wait_ms
            + (result.active_agent_execution_ms - result.rework_active_agent_execution_ms)
            + (result.remote_ci_wait_ms - result.rework_remote_ci_wait_ms)
            + (result.peer_review_queue_wait_ms - result.rework_peer_review_queue_wait_ms)
            + result.rework_ms
            + result.human_wait_ms
            + result.unattributed_gap_ms;
        assert_eq!(Some(eight_bucket_sum), result.lead_time_ms);

        // ADR 0017 workflow-unit attribution parity:
        let unit = crate::topology::attribute_workflow_unit(
            &crate::topology::WorkflowUnitAttributionInput {
                repo: "octo/demo".to_string(),
                workflow: WorkflowId::feature_delivery(),
                unit_key: "issue:540".to_string(),
                issue_number: Some(540),
                merged_at: Some(merged),
                closed_at: Some(merged),
                as_of: None,
                runner_events,
                github_events: Vec::new(),
            },
        );
        assert_eq!(unit.stage_executions, result.stage_executions);
        assert_eq!(unit.transitions, result.transitions);
        assert_eq!(unit.loop_cycles, result.loop_cycles);
        assert_eq!(result.loop_cycles.len(), 1);
        assert_eq!(result.loop_cycles[0].active_duration_ms, 250_000);

        let feedback_visit = result
            .stage_executions
            .iter()
            .find(|v| v.node_id == "feedback")
            .expect("feedback visit recorded");
        assert_eq!(feedback_visit.active_duration_ms, 190_000); // 10s setup + 180s copilot
        assert_eq!(feedback_visit.pass_kind, SpanPassKind::BackwardLoop);
        assert_eq!(feedback_visit.loop_id.as_deref(), Some("review_feedback"));
    }

    #[test]
    fn phase_breakdown_summary_and_lifecycle_deserialize_legacy_payloads_with_defaults() {
        let legacy_breakdown = json!({
            "pre_claim_triage_wait_ms": { "count": 1, "mean_ms": 100.0, "p50_ms": 100.0, "p90_ms": 100.0, "p95_ms": 100.0 },
            "pre_claim_backlog_wait_ms": { "count": 1, "mean_ms": 200.0, "p50_ms": 200.0, "p90_ms": 200.0, "p95_ms": 200.0 },
            "active_agent_execution_ms": { "count": 1, "mean_ms": 300.0, "p50_ms": 300.0, "p90_ms": 300.0, "p95_ms": 300.0 },
            "remote_ci_wait_ms": { "count": 1, "mean_ms": 400.0, "p50_ms": 400.0, "p90_ms": 400.0, "p95_ms": 400.0 },
            "peer_review_queue_wait_ms": { "count": 1, "mean_ms": 500.0, "p50_ms": 500.0, "p90_ms": 500.0, "p95_ms": 500.0 },
            "human_wait_ms": { "count": 1, "mean_ms": 0.0, "p50_ms": 0.0, "p90_ms": 0.0, "p95_ms": 0.0 },
            "unattributed_gap_ms": { "count": 1, "mean_ms": 50.0, "p50_ms": 50.0, "p90_ms": 50.0, "p95_ms": 50.0 },
            "rework_ms": { "count": 1, "mean_ms": 150.0, "p50_ms": 150.0, "p90_ms": 150.0, "p95_ms": 150.0 }
        });
        let parsed: PhaseBreakdownSummary =
            serde_json::from_value(legacy_breakdown).expect("legacy PhaseBreakdownSummary parses");
        assert_eq!(parsed.rework_ms.mean_ms, Some(150.0));
        assert_eq!(parsed.first_pass_active_agent_execution_ms.count, 0);
        assert_eq!(parsed.first_pass_remote_ci_wait_ms.count, 0);
        assert_eq!(parsed.first_pass_peer_review_queue_wait_ms.count, 0);
        assert_eq!(parsed.rework_active_agent_execution_ms.count, 0);
        assert_eq!(parsed.rework_remote_ci_wait_ms.count, 0);
        assert_eq!(parsed.rework_peer_review_queue_wait_ms.count, 0);
        assert_eq!(parsed.copilot_llm_ms, DurationDistribution::default());
        assert_eq!(parsed.local_checks_ms, DurationDistribution::default());

        let legacy_lifecycle = json!({
            "repo": "octo/demo",
            "issue_number": 9,
            "issue_trace_id": "trace-9",
            "status": "merged",
            "pre_claim_triage_wait_ms": 0,
            "pre_claim_backlog_wait_ms": 0,
            "active_agent_execution_ms": 500,
            "remote_ci_wait_ms": 200,
            "peer_review_queue_wait_ms": 100,
            "human_wait_ms": 0,
            "unattributed_gap_ms": 0,
            "rework_ms": 250,
            "rework_rounds": 1,
            "review_rounds": 1,
            "escalation_count": 0,
            "total_ai_credits": 1.0,
            "total_input_tokens": 100,
            "total_output_tokens": 50,
            "updated_at": "2026-12-14T10:00:00Z"
        });
        let timeline: IssueTimelineResponse = serde_json::from_value(json!({
            "summary": legacy_lifecycle,
            "entries": [],
            "phase_spans": [],
            "stage_breakdown": []
        }))
        .expect("legacy timeline and lifecycle parse");
        let serialized = serde_json::to_value(&timeline).unwrap();
        assert_eq!(serialized["transitions"], json!([]));
        assert_eq!(serialized["loop_cycles"], json!([]));
        assert_eq!(serialized["post_escalation_requeue_ms"], 0);
        let mut legacy = serde_json::to_value(TimelinePhaseBreakdown::default()).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("post_escalation_requeue_ms");
        let breakdown: TimelinePhaseBreakdown = serde_json::from_value(legacy).unwrap();
        assert_eq!(breakdown.post_escalation_requeue_ms, 0);
        let summary = &serialized["summary"];
        assert_eq!(summary["workflow"], "feature_delivery");
        assert_eq!(summary["has_runner_telemetry"], false);
        assert_eq!(summary["loop_breakdown"], json!([]));
        for key in [
            "pre_claim_human_wait_ms",
            "first_pass_ms",
            "backward_loop_ms",
            "intra_phase_loop_ms",
            "backward_loop_cycles",
            "intra_phase_loop_cycles",
        ] {
            assert_eq!(summary[key], 0, "{key}");
        }
        let lc = timeline.summary;
        assert_eq!(lc.rework_ms, 250);
        assert_eq!(lc.rework_active_agent_execution_ms, 0);
        assert_eq!(lc.rework_remote_ci_wait_ms, 0);
        assert_eq!(lc.rework_peer_review_queue_wait_ms, 0);
    }

    #[test]
    fn duration_distribution_and_rolling_baselines_group_and_sort_correctly() {
        let dist =
            compute_duration_distribution(&[100, 200, 300, 400, 500, 600, 700, 800, 900, 1000]);
        assert_eq!(dist.count, 10);
        assert_eq!(dist.mean_ms, Some(550.0));
        assert_eq!(dist.p50_ms, Some(500.0));
        assert_eq!(dist.p90_ms, Some(900.0));
        assert_eq!(dist.p95_ms, Some(1000.0));

        let empty = compute_duration_distribution(&[]);
        assert_eq!(empty.count, 0);
        assert_eq!(empty.p50_ms, None);

        let records = vec![
            ExecutionBaselineRecord {
                event_id: "evt-cmd-1".to_string(),
                repo: "octo/demo".to_string(),
                agent: "octo-agent-alejandro[bot]".to_string(),
                source: "runner_gate".to_string(),
                category: Some("check".to_string()),
                command_fingerprint: Some("cmd:abc".to_string()),
                check_name: None,
                cache_state: Some("warm".to_string()),
                host_profile_hash: Some("host-1".to_string()),
                runner_label: None,
                branch_context: Some("pr".to_string()),
                base_sha: None,
                head_sha: Some("sha-1".to_string()),
                merge_commit_sha: None,
                duration_ms: 1200,
                exit_code: Some(0),
                conclusion: None,
                ts: dt("2026-12-11T10:00:00Z"),
            },
            ExecutionBaselineRecord {
                event_id: "evt-cmd-2".to_string(),
                repo: "octo/demo".to_string(),
                agent: "octo-agent-alejandro[bot]".to_string(),
                source: "runner_gate".to_string(),
                category: Some("check".to_string()),
                command_fingerprint: Some("cmd:abc".to_string()),
                check_name: None,
                cache_state: Some("warm".to_string()),
                host_profile_hash: Some("host-1".to_string()),
                runner_label: None,
                branch_context: Some("pr".to_string()),
                base_sha: None,
                head_sha: Some("sha-2".to_string()),
                merge_commit_sha: None,
                duration_ms: 800,
                exit_code: Some(0),
                conclusion: None,
                ts: dt("2026-12-11T11:00:00Z"),
            },
            ExecutionBaselineRecord {
                event_id: "evt-ci-1".to_string(),
                repo: "octo/demo".to_string(),
                agent: "octo-agent-beatriz[bot]".to_string(),
                source: "ci_check".to_string(),
                category: None,
                command_fingerprint: None,
                check_name: Some("rust-test".to_string()),
                cache_state: None,
                host_profile_hash: None,
                runner_label: Some("ubuntu-latest".to_string()),
                branch_context: Some("main".to_string()),
                base_sha: None,
                head_sha: None,
                merge_commit_sha: Some("merge-1".to_string()),
                duration_ms: 45_000,
                exit_code: None,
                conclusion: Some("success".to_string()),
                ts: dt("2026-12-11T12:00:00Z"),
            },
        ];

        let cmd_groups = compute_command_baselines(&records, 1);
        assert_eq!(cmd_groups.len(), 1);
        assert_eq!(cmd_groups[0].repo, "octo/demo");
        assert_eq!(cmd_groups[0].distribution.count, 2);
        assert_eq!(cmd_groups[0].distribution.mean_ms, Some(1000.0));
        assert_eq!(cmd_groups[0].recent_samples.len(), 1);
        assert_eq!(
            cmd_groups[0].recent_samples[0].head_sha.as_deref(),
            Some("sha-2")
        );

        let ci_groups = compute_ci_baselines(&records, 5);
        assert_eq!(ci_groups.len(), 1);
        assert_eq!(ci_groups[0].repo, "octo/demo");
        assert_eq!(ci_groups[0].check_name, "rust-test");
        assert_eq!(ci_groups[0].runner_label, "ubuntu-latest");
        assert_eq!(ci_groups[0].distribution.p50_ms, Some(45_000.0));
    }

    #[test]
    fn aggregate_fleet_status_prioritizes_active_and_stale_across_repos() {
        assert_eq!(aggregate_fleet_status(&[]), FleetAgentStatus::Offline);
        assert_eq!(
            aggregate_fleet_status(&[FleetAgentStatus::Offline, FleetAgentStatus::Unmonitored]),
            FleetAgentStatus::Unmonitored
        );
        assert_eq!(
            aggregate_fleet_status(&[FleetAgentStatus::Offline, FleetAgentStatus::Idle]),
            FleetAgentStatus::Idle
        );
        assert_eq!(
            aggregate_fleet_status(&[FleetAgentStatus::Idle, FleetAgentStatus::Stale]),
            FleetAgentStatus::Stale
        );
        assert_eq!(
            aggregate_fleet_status(&[
                FleetAgentStatus::Offline,
                FleetAgentStatus::Stale,
                FleetAgentStatus::Active,
            ]),
            FleetAgentStatus::Active
        );
    }

    #[test]
    fn derive_issue_participant_classifies_author_reviewer_and_ignores_non_work_events() {
        let ts = dt("2026-12-11T12:00:00Z");

        let author_ctx = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/app-a".to_string(),
            run_id: "run-1".to_string(),
            stage: Some(StageId::from(Stage::Implementation)),
            issue_number: Some(12),
            ..Default::default()
        };
        let author_ev = LogRecord::new(
            LogLevel::Info,
            events::PR_OPENED,
            &author_ctx,
            ts,
            Map::new(),
        );
        let author_p = derive_issue_participant(&author_ev).expect("author participant");
        assert_eq!(author_p.repo, "octo/app-a");
        assert_eq!(author_p.issue_number, 12);
        assert_eq!(author_p.agent, "octo-agent-alejandro[bot]");
        assert_eq!(author_p.role, AgentIssueRole::Author);
        assert_eq!(
            author_p.issue_trace_id,
            compute_issue_trace_id("octo/app-a", 12)
        );

        // Stage 4 review claim (`target_type = "pr"`) without stage still classifies as Reviewer
        let reviewer_ctx = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            repo: "octo/app-b".to_string(),
            run_id: "run-2".to_string(),
            stage: None,
            issue_number: Some(77),
            ..Default::default()
        };
        let mut pr_claim_fields = Map::new();
        pr_claim_fields.insert("target_type".to_string(), json!("pr"));
        let pr_claim_ev = LogRecord::new(
            LogLevel::Info,
            events::WORK_CLAIMED,
            &reviewer_ctx,
            ts,
            pr_claim_fields,
        );
        let reviewer_p = derive_issue_participant(&pr_claim_ev).expect("reviewer participant");
        assert_eq!(reviewer_p.role, AgentIssueRole::Reviewer);

        // Heartbeats and lock events do not generate issue participation rows
        let heartbeat_ev = LogRecord::new(
            LogLevel::Debug,
            events::RUNNER_HEARTBEAT,
            &author_ctx,
            ts,
            Map::new(),
        );
        assert!(derive_issue_participant(&heartbeat_ev).is_none());

        let lock_ev = LogRecord::new(
            LogLevel::Info,
            events::LOCK_ACQUIRED,
            &author_ctx,
            ts,
            Map::new(),
        );
        assert!(derive_issue_participant(&lock_ev).is_none());

        let not_owned_ev = LogRecord::new(
            LogLevel::Warn,
            events::BACKLOG_NOT_OWNED,
            &author_ctx,
            ts,
            Map::new(),
        );
        assert!(derive_issue_participant(&not_owned_ev).is_none());
    }

    #[test]
    fn host_profile_hash_normalizes_case_and_distinguishes_hosts() {
        let linux_4 = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        };
        let linux_4_upper = HostProfile {
            os: "  Linux ".to_string(),
            arch: " X86_64 ".to_string(),
            cpu_count: 4,
            containerized: true,
        };
        let mac_8 = HostProfile {
            os: "macos".to_string(),
            arch: "aarch64".to_string(),
            cpu_count: 8,
            containerized: false,
        };

        let hash = compute_host_profile_hash(&linux_4);
        assert!(hash.starts_with("host:"));
        assert_eq!(hash.len(), "host:".len() + 16);
        assert_eq!(hash, compute_host_profile_hash(&linux_4_upper));
        assert_ne!(hash, compute_host_profile_hash(&mac_8));
    }

    #[test]
    fn ci_run_baselines_only_accept_known_full_run_contexts_when_explicit() {
        let corr = CorrelationContext {
            repo: "octo/demo".to_string(),
            pr_number: Some(42),
            head_sha: Some("pr-head".to_string()),
            ..Default::default()
        };
        let mut run = LogRecord::new(
            LogLevel::Info,
            events::CI_RUN_COMPLETED,
            &corr,
            dt("2026-12-11T13:00:00Z"),
            Map::new(),
        );
        run.fields
            .insert(event_fields::WAIT_MS.to_string(), json!(30_000));

        for branch in ["pr", "main"] {
            run.fields
                .insert("branch_context".to_string(), json!(branch));
            let row = project_execution_baseline(&run).expect("full CI run");
            assert_eq!(row.branch_context.as_deref(), Some(branch));
        }
        run.fields.insert("branch_context".to_string(), json!("pr"));
        run.fields.insert("timed_out".to_string(), json!(true));
        assert!(project_execution_baseline(&run).is_none());
        run.fields.remove("timed_out");
        for branch in [
            json!("main_baseline"),
            json!("future_context"),
            json!(""),
            json!(null),
        ] {
            run.fields
                .insert("branch_context".to_string(), branch.clone());
            assert!(project_execution_baseline(&run).is_none(), "{branch}");
        }
    }

    #[test]
    fn project_execution_baseline_aligns_precedence_and_excludes_test_validity() {
        let ts = dt("2026-12-11T13:00:00Z");
        let host = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 8,
            containerized: true,
        };

        // 1. command.completed: infers branch_context="pr", computes host_profile_hash, maps passed->conclusion
        let pr_corr = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-1".to_string(),
            stage: Some(StageId::from(Stage::Implementation)),
            pr_number: Some(42),
            head_sha: Some("head-1".to_string()),
            ..Default::default()
        };
        let mut cmd_fields = Map::new();
        cmd_fields.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        cmd_fields.insert("category".to_string(), json!("check"));
        cmd_fields.insert("command_fingerprint".to_string(), json!("cmd:check"));
        cmd_fields.insert("cache_state".to_string(), json!("warm"));
        cmd_fields.insert("host_profile".to_string(), json!(host));
        cmd_fields.insert("exit_code".to_string(), json!(0));
        cmd_fields.insert("passed".to_string(), json!(true));
        cmd_fields.insert(event_fields::DURATION_MS.to_string(), json!(1_250));
        let mut cmd_ev = LogRecord::new(
            LogLevel::Info,
            events::COMMAND_COMPLETED,
            &pr_corr,
            ts,
            cmd_fields,
        );
        cmd_ev.event_id = "ev-cmd-1".to_string();

        let cmd_row = project_execution_baseline(&cmd_ev).expect("command baseline");
        assert_eq!(cmd_row.agent, "octo-agent-beatriz[bot]");
        assert_eq!(cmd_row.source, "runner_gate");
        assert_eq!(cmd_row.category.as_deref(), Some("check"));
        assert_eq!(cmd_row.command_fingerprint.as_deref(), Some("cmd:check"));
        assert_eq!(cmd_row.branch_context.as_deref(), Some("pr"));
        assert_eq!(
            cmd_row.host_profile_hash.as_deref(),
            Some(compute_host_profile_hash(&host).as_str())
        );
        assert_eq!(cmd_row.exit_code, Some(0));
        assert_eq!(cmd_row.conclusion.as_deref(), Some("passed"));
        assert_eq!(cmd_row.duration_ms, 1_250);

        // 2. command.completed with source="test_validity" is excluded per ADR 0010
        let mut tv_fields = Map::new();
        tv_fields.insert(event_fields::SOURCE.to_string(), json!("test_validity"));
        tv_fields.insert("command_fingerprint".to_string(), json!("cmd:verify"));
        tv_fields.insert(event_fields::DURATION_MS.to_string(), json!(900));
        let mut tv_ev = LogRecord::new(
            LogLevel::Info,
            events::COMMAND_COMPLETED,
            &pr_corr,
            ts,
            tv_fields,
        );
        tv_ev.event_id = "ev-tv-1".to_string();
        assert!(project_execution_baseline(&tv_ev).is_none());

        // 3. ci.check.completed: infers branch_context="main" from merge_commit_sha, ignores fields.source, sets category="ci"
        let main_corr = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-2".to_string(),
            pr_number: Some(42),
            merge_commit_sha: Some("merge-sha-1".to_string()),
            ..Default::default()
        };
        let mut check_fields = Map::new();
        check_fields.insert(event_fields::SOURCE.to_string(), json!("custom_source"));
        check_fields.insert("check_name".to_string(), json!("rust-test"));
        check_fields.insert("runner_label".to_string(), json!("ubuntu-latest"));
        check_fields.insert("conclusion".to_string(), json!("success"));
        check_fields.insert(event_fields::DURATION_MS.to_string(), json!(18_000));
        let mut check_ev = LogRecord::new(
            LogLevel::Info,
            events::CI_CHECK_COMPLETED,
            &main_corr,
            ts,
            check_fields,
        );
        check_ev.event_id = "ev-check-1".to_string();

        let check_row = project_execution_baseline(&check_ev).expect("ci check baseline");
        assert_eq!(check_row.agent, "octo-agent-beatriz[bot]");
        assert_eq!(check_row.source, "ci_check");
        assert_eq!(check_row.category.as_deref(), Some("ci"));
        assert_eq!(check_row.check_name.as_deref(), Some("rust-test"));
        assert_eq!(check_row.runner_label.as_deref(), Some("ubuntu-latest"));
        assert_eq!(check_row.branch_context.as_deref(), Some("main"));
        assert_eq!(check_row.conclusion.as_deref(), Some("success"));
        assert_eq!(check_row.duration_ms, 18_000);

        // ci.check.completed without check_name is skipped
        let mut missing_check_name = Map::new();
        missing_check_name.insert(event_fields::DURATION_MS.to_string(), json!(5_000));
        let mut missing_check_ev = LogRecord::new(
            LogLevel::Info,
            events::CI_CHECK_COMPLETED,
            &main_corr,
            ts,
            missing_check_name,
        );
        missing_check_ev.event_id = "ev-check-missing".to_string();
        assert!(project_execution_baseline(&missing_check_ev).is_none());

        // 4. ci.run.completed: duration wait_ms > ci_wait_ms > duration_ms, conclusion > outcome, inferred branch_context
        let mut run_fields = Map::new();
        run_fields.insert(event_fields::WAIT_MS.to_string(), json!(null));
        run_fields.insert("ci_wait_ms".to_string(), json!(41_000));
        run_fields.insert(event_fields::DURATION_MS.to_string(), json!(99_000));
        run_fields.insert("workflow_name".to_string(), json!("CI"));
        run_fields.insert("runner_label".to_string(), json!("ubuntu-latest"));
        run_fields.insert("conclusion".to_string(), json!("failure"));
        run_fields.insert("outcome".to_string(), json!("passed"));
        let mut run_ev = LogRecord::new(
            LogLevel::Info,
            events::CI_RUN_COMPLETED,
            &pr_corr,
            ts,
            run_fields,
        );
        run_ev.event_id = "ev-run-1".to_string();

        let run_row = project_execution_baseline(&run_ev).expect("ci run baseline");
        assert_eq!(run_row.agent, "octo-agent-beatriz[bot]");
        assert_eq!(run_row.source, "ci_run");
        assert_eq!(run_row.category.as_deref(), Some("ci"));
        assert_eq!(run_row.check_name.as_deref(), Some("CI"));
        assert_eq!(run_row.runner_label.as_deref(), Some("ubuntu-latest"));
        assert_eq!(run_row.branch_context.as_deref(), Some("pr"));
        assert_eq!(run_row.conclusion.as_deref(), Some("failure"));
        assert_eq!(run_row.duration_ms, 41_000);

        // ci.run.completed falls back to outcome when conclusion is absent and "ci_run" when names are absent
        let mut run_fallback_fields = Map::new();
        run_fallback_fields.insert(event_fields::DURATION_MS.to_string(), json!(12_000));
        run_fallback_fields.insert("outcome".to_string(), json!("passed"));
        let mut run_fallback_ev = LogRecord::new(
            LogLevel::Info,
            events::CI_RUN_COMPLETED,
            &main_corr,
            ts,
            run_fallback_fields,
        );
        run_fallback_ev.event_id = "ev-run-2".to_string();

        let run_fallback_row =
            project_execution_baseline(&run_fallback_ev).expect("ci run fallback baseline");
        assert_eq!(run_fallback_row.agent, "octo-agent-beatriz[bot]");
        assert_eq!(run_fallback_row.check_name.as_deref(), Some("ci_run"));
        assert_eq!(run_fallback_row.branch_context.as_deref(), Some("main"));
        assert_eq!(run_fallback_row.conclusion.as_deref(), Some("passed"));
        assert_eq!(run_fallback_row.duration_ms, 12_000);

        // Deserializing a legacy JSON payload without `agent` defaults to empty string
        let legacy_json = json!({
            "event_id": "ev-legacy-1",
            "repo": "octo/demo",
            "source": "runner_gate",
            "duration_ms": 500,
            "ts": ts,
        });
        let legacy_row: ExecutionBaselineRecord =
            serde_json::from_value(legacy_json).expect("deserialize without agent");
        assert_eq!(legacy_row.agent, "");

        // Batch helper returns only projected non-excluded rows
        let projected =
            project_execution_baselines(&[cmd_ev, tv_ev, check_ev, missing_check_ev, run_ev]);
        let ids: Vec<&str> = projected.iter().map(|r| r.event_id.as_str()).collect();
        assert_eq!(ids, vec!["ev-cmd-1", "ev-check-1", "ev-run-1"]);
    }

    #[test]
    fn baseline_source_filter_distinguishes_exact_from_family_matching() {
        let exact_command = BaselineSourceFilter::Exact("command");
        assert!(exact_command.matches("command"));
        assert!(!exact_command.matches("runner_gate"));
        assert!(!exact_command.matches("copilot_tool"));
        assert_eq!(exact_command.family_sources(), None);

        let exact_ci = BaselineSourceFilter::Exact("ci");
        assert!(exact_ci.matches("ci"));
        assert!(!exact_ci.matches("ci_check"));
        assert!(!exact_ci.matches("ci_run"));
        assert_eq!(exact_ci.family_sources(), None);

        let cmd_family = BaselineSourceFilter::CommandFamily;
        assert!(cmd_family.matches("command"));
        assert!(cmd_family.matches("runner_gate"));
        assert!(cmd_family.matches("copilot_tool"));
        assert!(!cmd_family.matches(TEST_VALIDITY_SOURCE));
        assert!(!cmd_family.matches("ci_check"));
        assert!(!cmd_family.matches("ci_run"));
        assert_eq!(cmd_family.family_sources(), Some(COMMAND_BASELINE_SOURCES));

        let ci_family = BaselineSourceFilter::CiFamily;
        assert!(ci_family.matches("ci"));
        assert!(ci_family.matches("ci_check"));
        assert!(ci_family.matches("ci_run"));
        assert!(!ci_family.matches("command"));
        assert!(!ci_family.matches("runner_gate"));
        assert!(!ci_family.matches(TEST_VALIDITY_SOURCE));
        assert_eq!(ci_family.family_sources(), Some(CI_BASELINE_SOURCES));
    }

    #[test]
    fn project_fleet_event_enforces_all_canonical_projection_rules_and_takeover_guards() {
        use crate::telemetry::{
            MAX_HEARTBEAT_ERROR_BYTES, RunnerStopReason, RunnerStoppedFields, fields_from_serialize,
        };

        let t0 = dt("2026-12-13T10:00:00Z");
        let host = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 8,
            containerized: true,
        };

        // Rule 1 (issue_trace_id fallback), Rule 2 (active preserves stage_started_at),
        // Rule 3 (last_error truncation via truncate_error_for_heartbeat).
        let long_error = format!(
            "line1\n  {}\nline2",
            "x".repeat(MAX_HEARTBEAT_ERROR_BYTES + 40)
        );
        let corr_active = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-2".to_string(),
            stage: Some(StageId::from(Stage::Implementation)),
            issue_number: Some(284),
            issue_trace_id: None,
            pr_number: Some(300),
            ..Default::default()
        };
        let mut hb_active = LogRecord::new(
            LogLevel::Info,
            events::RUNNER_HEARTBEAT,
            &corr_active,
            t0,
            fields_from_serialize(&RunnerHeartbeatFields {
                state: RunnerState::Active,
                runner_version: "0.2.0".to_string(),
                revision: None,
                host_profile: host.clone(),
                stage_started_at: Some(t0 - Duration::seconds(15)),
                model: Some("gemini-4-neon".to_string()),
                active_issue_count: 2,
                polling_interval_seconds: 60,
                heartbeat_interval_seconds: 30,
                max_active_backlog_items: Some(4),
                last_error: Some(long_error.clone()),
            }),
        );
        hb_active.event_id = "ev-hb-active".to_string();

        let active_state = project_fleet_event(None, &hb_active).expect("active heartbeat");
        assert_eq!(active_state.max_active_backlog_items, Some(4));
        assert_eq!(
            FleetAgentView::from_state(&active_state, t0).max_active_backlog_items,
            Some(4)
        );
        assert_eq!(
            active_state.issue_trace_id,
            Some(compute_issue_trace_id("octo/demo", 284))
        );
        assert_eq!(
            active_state.stage_started_at,
            Some(t0 - Duration::seconds(15))
        );
        assert_eq!(
            active_state.last_error,
            Some(truncate_error_for_heartbeat(&long_error))
        );
        assert!(
            active_state
                .last_error
                .as_ref()
                .is_some_and(|e| e.len() <= MAX_HEARTBEAT_ERROR_BYTES && !e.contains('\n'))
        );

        // Rule 2: non-active heartbeat clears stage_started_at to None.
        let mut hb_idle = LogRecord::new(
            LogLevel::Info,
            events::RUNNER_HEARTBEAT,
            &corr_active,
            t0 + Duration::seconds(2),
            fields_from_serialize(&RunnerHeartbeatFields {
                state: RunnerState::Draining,
                runner_version: "0.2.0".to_string(),
                revision: None,
                host_profile: host.clone(),
                stage_started_at: Some(t0),
                model: None,
                active_issue_count: 1,
                polling_interval_seconds: 60,
                heartbeat_interval_seconds: 30,
                max_active_backlog_items: None,
                last_error: None,
            }),
        );
        hb_idle.event_id = "ev-hb-draining".to_string();
        let draining_state =
            project_fleet_event(Some(&active_state), &hb_idle).expect("draining heartbeat");
        assert_eq!(draining_state.stage_started_at, None);
        assert_eq!(draining_state.max_active_backlog_items, None);

        // Takeover grace window: different run_id within RUN_TAKEOVER_GRACE_SECONDS is ignored;
        // strictly past RUN_TAKEOVER_GRACE_SECONDS replaces the snapshot.
        let corr_other = CorrelationContext {
            run_id: "run-1".to_string(),
            ..corr_active.clone()
        };
        let mut hb_overlap = LogRecord::new(
            LogLevel::Info,
            events::RUNNER_HEARTBEAT,
            &corr_other,
            t0 + Duration::seconds(RUN_TAKEOVER_GRACE_SECONDS),
            fields_from_serialize(&RunnerHeartbeatFields {
                state: RunnerState::Idle,
                runner_version: "0.1.9".to_string(),
                revision: None,
                host_profile: host.clone(),
                stage_started_at: None,
                model: None,
                active_issue_count: 0,
                polling_interval_seconds: 60,
                heartbeat_interval_seconds: 30,
                max_active_backlog_items: Some(5),
                last_error: None,
            }),
        );
        hb_overlap.event_id = "ev-hb-overlap".to_string();
        assert!(project_fleet_event(Some(&active_state), &hb_overlap).is_none());

        let mut hb_takeover = hb_overlap.clone();
        hb_takeover.event_id = "ev-hb-takeover".to_string();
        hb_takeover.ts = t0 + Duration::seconds(RUN_TAKEOVER_GRACE_SECONDS + 1);
        let taken_over =
            project_fleet_event(Some(&active_state), &hb_takeover).expect("takeover after grace");
        assert_eq!(taken_over.run_id, "run-1");
        assert_eq!(taken_over.max_active_backlog_items, Some(5));

        // Rule 4: runner.stopped on existing snapshot resets active_issue_count = 0 AND updates run_id
        // while preserving prior max_active_backlog_items.
        let corr_stop_new = CorrelationContext {
            run_id: "run-3".to_string(),
            ..corr_active.clone()
        };
        let mut stop_ev = LogRecord::new(
            LogLevel::Info,
            events::RUNNER_STOPPED,
            &corr_stop_new,
            t0 + Duration::seconds(10),
            fields_from_serialize(&RunnerStoppedFields {
                reason: RunnerStopReason::Signal,
                exit_code: 0,
                uptime_ms: 10_000,
            }),
        );
        stop_ev.event_id = "ev-stop-1".to_string();
        let stopped_state =
            project_fleet_event(Some(&active_state), &stop_ev).expect("stopped update");
        assert_eq!(stopped_state.active_issue_count, 0);
        assert_eq!(stopped_state.run_id, "run-3");
        assert_eq!(stopped_state.reported_state, RunnerState::Idle);
        assert_eq!(stopped_state.stage, None);
        assert_eq!(stopped_state.stage_started_at, None);
        assert_eq!(stopped_state.stopped_at, Some(t0 + Duration::seconds(10)));
        assert_eq!(stopped_state.runner_version, "0.2.0");
        assert_eq!(stopped_state.max_active_backlog_items, Some(4));

        // Out-of-order strictly older runner.stopped (even for the same run_id) is ignored.
        let mut stale_same_run_stop = LogRecord::new(
            LogLevel::Info,
            events::RUNNER_STOPPED,
            &corr_active,
            t0 - Duration::seconds(5),
            fields_from_serialize(&RunnerStoppedFields {
                reason: RunnerStopReason::CompletedOnce,
                exit_code: 0,
                uptime_ms: 1_000,
            }),
        );
        stale_same_run_stop.event_id = "ev-stop-stale".to_string();
        assert!(project_fleet_event(Some(&active_state), &stale_same_run_stop).is_none());

        // Rule 5: first-seen runner.stopped uses UNKNOWN_RUNNER_VERSION ("unknown") and unknown_host_profile().
        let first_stop = project_fleet_event(None, &stop_ev).expect("first-seen stop");
        assert_eq!(first_stop.runner_version, UNKNOWN_RUNNER_VERSION);
        assert_eq!(first_stop.runner_version, "unknown");
        assert_eq!(first_stop.host_profile, unknown_host_profile());
        assert_eq!(first_stop.active_issue_count, 0);
        assert_eq!(first_stop.max_active_backlog_items, None);
        assert_eq!(first_stop.stopped_at, Some(t0 + Duration::seconds(10)));
        assert_eq!(
            first_stop.issue_trace_id,
            Some(compute_issue_trace_id("octo/demo", 284))
        );

        // project_fleet_events sorts deterministically so reversed arrival order yields identical state.
        let mut forward = vec![&hb_active, &hb_overlap];
        let mut reversed = vec![&hb_overlap, &hb_active];
        assert_eq!(
            project_fleet_events(None, &mut forward),
            project_fleet_events(None, &mut reversed)
        );
        assert_eq!(
            project_fleet_events(None, &mut reversed)
                .expect("folded state")
                .run_id,
            "run-2"
        );
    }

    #[test]
    fn project_fleet_stopped_guards_overlapping_different_run_within_grace_window() {
        use crate::telemetry::{RunnerStopReason, RunnerStoppedFields, fields_from_serialize};

        let t0 = dt("2026-12-13T10:00:00Z");
        let host = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 8,
            containerized: true,
        };
        let make_corr = |run_id: &str| CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: run_id.to_string(),
            stage: Some(StageId::from(Stage::Implementation)),
            issue_number: Some(345),
            pr_number: Some(400),
            ..Default::default()
        };
        let make_stop = |event_id: &str, run_id: &str, ts: DateTime<Utc>| {
            let mut ev = LogRecord::new(
                LogLevel::Info,
                events::RUNNER_STOPPED,
                &make_corr(run_id),
                ts,
                fields_from_serialize(&RunnerStoppedFields {
                    reason: RunnerStopReason::Signal,
                    exit_code: 0,
                    uptime_ms: 5_000,
                }),
            );
            ev.event_id = event_id.to_string();
            ev
        };

        let mut hb_active = LogRecord::new(
            LogLevel::Info,
            events::RUNNER_HEARTBEAT,
            &make_corr("run-2"),
            t0,
            fields_from_serialize(&RunnerHeartbeatFields {
                state: RunnerState::Active,
                runner_version: "0.2.0".to_string(),
                revision: None,
                host_profile: host,
                stage_started_at: Some(t0 - Duration::seconds(10)),
                model: Some("gemini-4-neon".to_string()),
                active_issue_count: 2,
                polling_interval_seconds: 60,
                heartbeat_interval_seconds: 30,
                max_active_backlog_items: Some(4),
                last_error: None,
            }),
        );
        hb_active.event_id = "ev-hb-active".to_string();
        let active_state = project_fleet_event(None, &hb_active).expect("active heartbeat");

        // Overlapping different-run stops at t0, +1ms, and exact +RUN_TAKEOVER_GRACE_SECONDS
        // must all be ignored regardless of whether the stopping run_id sorts before or after.
        for (idx, (run_id, offset)) in [
            ("run-1", Duration::zero()),
            ("run-9", Duration::zero()),
            ("run-1", Duration::milliseconds(1)),
            ("run-9", Duration::milliseconds(1)),
            ("run-1", Duration::seconds(RUN_TAKEOVER_GRACE_SECONDS)),
            ("run-9", Duration::seconds(RUN_TAKEOVER_GRACE_SECONDS)),
        ]
        .into_iter()
        .enumerate()
        {
            let overlap_stop = make_stop(&format!("ev-stop-overlap-{idx}"), run_id, t0 + offset);
            assert!(
                project_fleet_event(Some(&active_state), &overlap_stop).is_none(),
                "expected overlapping stop for {run_id} at +{offset} to be ignored"
            );
        }

        // Within-batch folding stays arrival-order independent when an overlapping stop arrives
        // in the same batch as the restarted run's heartbeat.
        let overlap_in_batch = make_stop("ev-stop-batch", "run-1", t0 + Duration::seconds(2));
        let mut forward = vec![&hb_active, &overlap_in_batch];
        let mut reversed = vec![&overlap_in_batch, &hb_active];
        let folded_fwd = project_fleet_events(None, &mut forward).expect("forward fold");
        let folded_rev = project_fleet_events(None, &mut reversed).expect("reversed fold");
        assert_eq!(folded_fwd, folded_rev);
        assert_eq!(folded_fwd.run_id, "run-2");
        assert_eq!(folded_fwd.stopped_at, None);
        assert_eq!(folded_fwd.active_issue_count, 2);

        // Same-run stops at t0 or inside the grace window are accepted immediately.
        let same_run_same_ts = make_stop("ev-stop-same-t0", "run-2", t0);
        let stopped_same_t0 = project_fleet_event(Some(&active_state), &same_run_same_ts)
            .expect("same-run stop at t0");
        assert_eq!(stopped_same_t0.run_id, "run-2");
        assert_eq!(stopped_same_t0.stopped_at, Some(t0));
        assert_eq!(stopped_same_t0.active_issue_count, 0);
        assert_eq!(stopped_same_t0.stage, None);
        assert_eq!(stopped_same_t0.stage_started_at, None);

        let same_run_in_grace = make_stop("ev-stop-same-1s", "run-2", t0 + Duration::seconds(1));
        let stopped_same_1s = project_fleet_event(Some(&active_state), &same_run_in_grace)
            .expect("same-run stop inside grace window");
        assert_eq!(stopped_same_1s.run_id, "run-2");
        assert_eq!(stopped_same_1s.stopped_at, Some(t0 + Duration::seconds(1)));

        // Different-run stop strictly past RUN_TAKEOVER_GRACE_SECONDS (by 1ms) transitions state.
        let past_grace_ts =
            t0 + Duration::seconds(RUN_TAKEOVER_GRACE_SECONDS) + Duration::milliseconds(1);
        let past_grace_stop = make_stop("ev-stop-past-grace", "run-1", past_grace_ts);
        let stopped_past = project_fleet_event(Some(&active_state), &past_grace_stop)
            .expect("different-run stop past grace window");
        assert_eq!(stopped_past.run_id, "run-1");
        assert_eq!(stopped_past.stopped_at, Some(past_grace_ts));
        assert_eq!(stopped_past.active_issue_count, 0);
        assert_eq!(stopped_past.stage, None);
        assert_eq!(stopped_past.stage_started_at, None);

        // Already-stopped snapshot preserves deterministic same-timestamp run_id tie-breaking
        // and accepts strictly newer stops from a different run even within 5s.
        let sim_lower = make_stop("ev-stop-sim-lower", "run-1", t0);
        assert!(project_fleet_event(Some(&stopped_same_t0), &sim_lower).is_none());

        let sim_higher = make_stop("ev-stop-sim-higher", "run-3", t0);
        let tied = project_fleet_event(Some(&stopped_same_t0), &sim_higher)
            .expect("higher run_id wins simultaneous stopped tie-break");
        assert_eq!(tied.run_id, "run-3");
        assert_eq!(tied.stopped_at, Some(t0));

        let later_while_stopped = make_stop("ev-stop-later", "run-1", t0 + Duration::seconds(1));
        let updated_stopped = project_fleet_event(Some(&stopped_same_t0), &later_while_stopped)
            .expect("later stop on already-stopped snapshot");
        assert_eq!(updated_stopped.run_id, "run-1");
        assert_eq!(updated_stopped.stopped_at, Some(t0 + Duration::seconds(1)));
    }

    #[test]
    fn parse_and_normalize_issue_lifecycle_statuses_handles_single_multi_duplicates_and_invalid() {
        assert_eq!(
            parse_issue_lifecycle_statuses("escalated").unwrap(),
            vec![IssueLifecycleStatus::Escalated]
        );
        assert_eq!(
            parse_issue_lifecycle_statuses("in_progress,awaiting_review").unwrap(),
            vec![
                IssueLifecycleStatus::InProgress,
                IssueLifecycleStatus::AwaitingReview,
            ]
        );
        assert_eq!(
            parse_issue_lifecycle_statuses(" awaiting_review , in_progress , awaiting_review ")
                .unwrap(),
            vec![
                IssueLifecycleStatus::AwaitingReview,
                IssueLifecycleStatus::InProgress,
            ]
        );
        assert_eq!(
            normalize_issue_lifecycle_statuses(&[
                IssueLifecycleStatus::Escalated,
                IssueLifecycleStatus::Open,
                IssueLifecycleStatus::Escalated,
                IssueLifecycleStatus::Merged,
                IssueLifecycleStatus::Open,
            ]),
            vec![
                IssueLifecycleStatus::Escalated,
                IssueLifecycleStatus::Open,
                IssueLifecycleStatus::Merged,
            ]
        );

        for invalid in [
            "",
            "   ",
            ",",
            "in_progress,",
            ",escalated",
            "in_progress,,awaiting_review",
            "in_progress, ,awaiting_review",
            "not_a_status",
            "in_progress,not_a_status",
            "IN_PROGRESS",
        ] {
            let err = parse_issue_lifecycle_statuses(invalid)
                .expect_err(&format!("expected '{invalid}' to be rejected"));
            assert!(
                matches!(err, TelemetryStoreError::Validation(_)),
                "expected Validation error for '{invalid}', got {err:?}"
            );
        }

        // Round-trip all variants through Display / FromStr.
        for status in [
            IssueLifecycleStatus::Open,
            IssueLifecycleStatus::InProgress,
            IssueLifecycleStatus::AwaitingReview,
            IssueLifecycleStatus::AwaitingHumanMerge,
            IssueLifecycleStatus::Merged,
            IssueLifecycleStatus::Closed,
            IssueLifecycleStatus::Escalated,
        ] {
            assert_eq!(
                IssueLifecycleStatus::from_str(&status.to_string()).unwrap(),
                status
            );
        }
    }

    #[test]
    fn throughput_helpers_select_default_buckets_floor_utc_and_enforce_ceiling() {
        // Default bucket thresholds: <= 48h -> Hour, <= 45d -> Day, > 45d -> Week
        let base = dt("2026-12-01T00:00:00Z");
        assert_eq!(
            default_throughput_bucket(base, base),
            ThroughputBucketUnit::Hour
        );
        assert_eq!(
            default_throughput_bucket(base, base + Duration::hours(24)),
            ThroughputBucketUnit::Hour
        );
        assert_eq!(
            default_throughput_bucket(base, base + Duration::hours(48)),
            ThroughputBucketUnit::Hour
        );
        assert_eq!(
            default_throughput_bucket(base, base + Duration::hours(48) + Duration::seconds(1)),
            ThroughputBucketUnit::Day
        );
        assert_eq!(
            default_throughput_bucket(base, base + Duration::days(30)),
            ThroughputBucketUnit::Day
        );
        assert_eq!(
            default_throughput_bucket(base, base + Duration::days(45)),
            ThroughputBucketUnit::Day
        );
        assert_eq!(
            default_throughput_bucket(base, base + Duration::days(45) + Duration::seconds(1)),
            ThroughputBucketUnit::Week
        );

        // UTC flooring: hour, day, ISO 8601 Monday 00:00:00Z week (including year/leap boundaries)
        assert_eq!(
            floor_utc_bucket(dt("2026-12-14T15:42:59.999Z"), ThroughputBucketUnit::Hour),
            dt("2026-12-14T15:00:00Z")
        );
        assert_eq!(
            floor_utc_bucket(dt("2026-12-14T15:42:59.999Z"), ThroughputBucketUnit::Day),
            dt("2026-12-14T00:00:00Z")
        );
        // 2026-12-14 is Monday; 2026-12-20 is Sunday -> both floor to Monday 2026-12-14T00:00:00Z
        assert_eq!(
            floor_utc_bucket(dt("2026-12-14T00:00:00Z"), ThroughputBucketUnit::Week),
            dt("2026-12-14T00:00:00Z")
        );
        assert_eq!(
            floor_utc_bucket(dt("2026-12-20T23:59:59Z"), ThroughputBucketUnit::Week),
            dt("2026-12-14T00:00:00Z")
        );
        // Year boundary: Thursday 2026-01-01 -> Monday 2025-12-29
        assert_eq!(
            floor_utc_bucket(dt("2026-01-01T12:00:00Z"), ThroughputBucketUnit::Week),
            dt("2025-12-29T00:00:00Z")
        );
        // Leap-year boundary: Sunday 2024-03-03 -> Monday 2024-02-26
        assert_eq!(
            floor_utc_bucket(dt("2024-03-03T10:00:00Z"), ThroughputBucketUnit::Week),
            dt("2024-02-26T00:00:00Z")
        );

        // Ceiling enforcement: 366 days (leap year) allowed, 367 rejected; 30d in hours (721) rejected
        assert_eq!(
            validate_throughput_bucket_count(
                dt("2024-01-01T00:00:00Z"),
                dt("2024-12-31T23:59:59Z"),
                ThroughputBucketUnit::Day,
            )
            .unwrap(),
            MAX_THROUGHPUT_BUCKETS
        );
        let overflow_days = validate_throughput_bucket_count(
            dt("2024-01-01T00:00:00Z"),
            dt("2025-01-01T00:00:00Z"),
            ThroughputBucketUnit::Day,
        )
        .expect_err("367 day buckets must be rejected");
        assert!(matches!(overflow_days, TelemetryStoreError::Validation(_)));

        let overflow_hours = validate_throughput_bucket_count(
            dt("2026-12-01T00:00:00Z"),
            dt("2026-12-31T00:00:00Z"),
            ThroughputBucketUnit::Hour,
        )
        .expect_err("30d in hours must be rejected");
        assert!(matches!(overflow_hours, TelemetryStoreError::Validation(_)));

        let inverted = validate_throughput_bucket_count(
            dt("2026-12-02T00:00:00Z"),
            dt("2026-12-01T00:00:00Z"),
            ThroughputBucketUnit::Day,
        )
        .expect_err("from > to must be rejected");
        assert!(matches!(inverted, TelemetryStoreError::Validation(_)));
    }

    #[test]
    fn build_throughput_series_zero_fills_clips_boundaries_and_uses_exact_elapsed_window_rates() {
        // Rolling 24h window straddling 25 UTC hour buckets (12:30Z -> next day 12:30Z).
        let from = dt("2026-12-10T12:30:00Z");
        let to = dt("2026-12-11T12:30:00Z");

        let samples = vec![
            // Outside [from, to] in leading partial hour -> must be clipped out
            (dt("2026-12-10T12:15:00Z"), false),
            // Inside leading partial hour
            (dt("2026-12-10T12:30:00Z"), false),
            // Inside interior full hour
            (dt("2026-12-10T15:10:00Z"), true),
            (dt("2026-12-10T15:59:59Z"), false),
            // Inside trailing partial hour at exact `to`
            (dt("2026-12-11T12:30:00Z"), true),
            // Outside [from, to] in trailing partial hour -> must be clipped out
            (dt("2026-12-11T12:45:00Z"), true),
        ];

        let hourly = build_throughput_series(from, to, None, &samples).unwrap();
        assert_eq!(hourly.bucket, ThroughputBucketUnit::Hour);
        assert_eq!(hourly.buckets.len(), 25);
        assert!(hourly.buckets[0].is_partial);
        assert!(!hourly.buckets[1].is_partial);
        assert!(!hourly.buckets[23].is_partial);
        assert!(hourly.buckets[24].is_partial);

        // Totals exclude clipped boundary samples (4 in-range: 2 autonomous, 2 human)
        assert_eq!(hourly.total_merged_prs, 4);
        assert_eq!(hourly.total_autonomous_merged_prs, 2);
        assert_eq!(hourly.total_human_merged_prs, 2);

        // Exact elapsed rate divides by 24.0 hours (not 25 partial UTC buckets)
        assert!((hourly.rate_per_bucket - (4.0 / 24.0)).abs() < 1e-9);
        assert!((hourly.autonomous_rate_per_bucket - (2.0 / 24.0)).abs() < 1e-9);
        assert!((hourly.human_rate_per_bucket - (2.0 / 24.0)).abs() < 1e-9);

        // Zero-filled empty buckets exist contiguously
        assert_eq!(hourly.buckets[0].merged_prs, 1);
        assert_eq!(hourly.buckets[0].autonomous_merged_prs, 1);
        assert_eq!(hourly.buckets[1].merged_prs, 0);
        assert_eq!(hourly.buckets[3].merged_prs, 2);
        assert_eq!(hourly.buckets[3].autonomous_merged_prs, 1);
        assert_eq!(hourly.buckets[3].human_merged_prs, 1);
        assert_eq!(hourly.buckets[24].merged_prs, 1);
        assert_eq!(hourly.buckets[24].human_merged_prs, 1);

        // Same 24h window viewed by Day divides cleanly by 1.0 day (clamped >= 1.0),
        // even though it spans 2 partial UTC day buckets.
        let daily =
            build_throughput_series(from, to, Some(ThroughputBucketUnit::Day), &samples).unwrap();
        assert_eq!(daily.bucket, ThroughputBucketUnit::Day);
        assert_eq!(daily.buckets.len(), 2);
        assert!(daily.buckets[0].is_partial);
        assert!(daily.buckets[1].is_partial);
        assert!((daily.rate_per_bucket - 4.0).abs() < 1e-9);

        // Sub-unit window (10m with Hour) clamps denominator to 1.0
        let short_from = dt("2026-12-10T12:00:00Z");
        let short_to = dt("2026-12-10T12:10:00Z");
        let short_series = build_throughput_series(
            short_from,
            short_to,
            Some(ThroughputBucketUnit::Hour),
            &[(dt("2026-12-10T12:05:00Z"), false)],
        )
        .unwrap();
        assert_eq!(short_series.buckets.len(), 1);
        assert!(short_series.buckets[0].is_partial);
        assert!((short_series.rate_per_bucket - 1.0).abs() < 1e-9);
    }

    #[test]
    fn throughput_helpers_reject_unrepresentable_utc_boundary_timestamps() {
        // One-bucket windows ending at MAX_UTC must fail with Validation instead of panicking
        // when computing exclusive `bucket_end`.
        let max_utc = DateTime::<Utc>::MAX_UTC;
        for unit in [
            ThroughputBucketUnit::Hour,
            ThroughputBucketUnit::Day,
            ThroughputBucketUnit::Week,
        ] {
            let count_err = validate_throughput_bucket_count(max_utc, max_utc, unit)
                .expect_err("MAX_UTC exclusive bucket_end must fail validation");
            assert!(
                matches!(count_err, TelemetryStoreError::Validation(_)),
                "expected Validation error for MAX_UTC with {unit:?}, got {count_err:?}"
            );

            let series_err = build_throughput_series(max_utc, max_utc, Some(unit), &[])
                .expect_err("MAX_UTC build_throughput_series must fail validation");
            assert!(
                matches!(series_err, TelemetryStoreError::Validation(_)),
                "expected Validation error from build_throughput_series for MAX_UTC with {unit:?}, got {series_err:?}"
            );
        }

        // The penultimate UTC hour bucket before MAX_UTC has a representable exclusive end
        // (`+262142-12-31T23:00:00Z`) and must succeed cleanly.
        let penultimate_hour_start =
            floor_utc_bucket(max_utc, ThroughputBucketUnit::Hour) - Duration::hours(1);
        let penultimate_hour_end_sample =
            penultimate_hour_start + Duration::minutes(59) + Duration::seconds(59);
        let penultimate = build_throughput_series(
            penultimate_hour_start,
            penultimate_hour_end_sample,
            Some(ThroughputBucketUnit::Hour),
            &[(penultimate_hour_end_sample, false)],
        )
        .expect("penultimate UTC hour bucket should be representable");
        assert_eq!(penultimate.buckets.len(), 1);
        assert_eq!(
            penultimate.buckets[0].bucket_end,
            floor_utc_bucket(max_utc, ThroughputBucketUnit::Hour)
        );
        assert_eq!(penultimate.total_merged_prs, 1);

        // Lower-bound MIN_UTC: Hour and Day flooring never underflow; Week flooring either
        // returns a valid Monday (if MIN_UTC is Monday) or rejects cleanly with Validation.
        let min_utc = DateTime::<Utc>::MIN_UTC;
        let min_hour =
            build_throughput_series(min_utc, min_utc, Some(ThroughputBucketUnit::Hour), &[])
                .expect("MIN_UTC hour bucket should be representable");
        assert_eq!(min_hour.buckets.len(), 1);
        let min_day =
            build_throughput_series(min_utc, min_utc, Some(ThroughputBucketUnit::Day), &[])
                .expect("MIN_UTC day bucket should be representable");
        assert_eq!(min_day.buckets.len(), 1);

        if min_utc.weekday().num_days_from_monday() > 0 {
            assert!(checked_floor_utc_bucket(min_utc, ThroughputBucketUnit::Week).is_none());
            let min_week_err =
                build_throughput_series(min_utc, min_utc, Some(ThroughputBucketUnit::Week), &[])
                    .expect_err("non-Monday MIN_UTC week flooring must return Validation");
            assert!(matches!(min_week_err, TelemetryStoreError::Validation(_)));
        } else {
            let min_week =
                build_throughput_series(min_utc, min_utc, Some(ThroughputBucketUnit::Week), &[])
                    .expect("Monday MIN_UTC week bucket should be representable");
            assert_eq!(min_week.buckets.len(), 1);
        }
    }

    #[test]
    fn delegate_telemetry_store_forwards_all_methods_and_supports_selective_overrides() {
        use std::future::ready;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Poll, Waker};

        fn poll_ready<T>(mut fut: BoxFuture<'_, T>) -> T {
            let mut cx = Context::from_waker(Waker::noop());
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(val) => val,
                Poll::Pending => panic!("stub TelemetryStore future must resolve immediately"),
            }
        }

        struct StubStore {
            schema_version_calls: AtomicUsize,
            latest_event_seq_calls: AtomicUsize,
            known_repos_calls: AtomicUsize,
            baselines_calls: AtomicUsize,
        }

        impl StubStore {
            fn new() -> Self {
                Self {
                    schema_version_calls: AtomicUsize::new(0),
                    latest_event_seq_calls: AtomicUsize::new(0),
                    known_repos_calls: AtomicUsize::new(0),
                    baselines_calls: AtomicUsize::new(0),
                }
            }
        }

        impl TelemetryStore for StubStore {
            fn quality_evidence<'a>(
                &'a self,
                _: &'a crate::active_throughput::ActiveScope,
                _: Option<&'a str>,
                _: DateTime<Utc>,
            ) -> BoxFuture<'a, Result<Vec<crate::quality::QualityContributor>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn active_evidence<'a>(
                &'a self,
                _: &'a crate::active_throughput::ActiveScope,
            ) -> BoxFuture<'a, Result<crate::active_throughput::ActiveEvidence, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(
                    crate::active_throughput::ActiveEvidence::default(),
                )))
            }
            fn due_merge_ci<'a>(
                &'a self,
                _: &'a [String],
                _: DateTime<Utc>,
            ) -> BoxFuture<'a, Result<Vec<crate::merge_ci::MergeKey>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(Vec::new())))
            }
            fn record_merge_ci(
                &self,
                _: crate::merge_ci::MergeCiUpdate,
            ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
                Box::pin(ready(Ok(())))
            }
            fn merge_ci<'a>(
                &'a self,
                _: &'a crate::merge_ci::MergeKey,
            ) -> BoxFuture<'a, Result<Option<crate::merge_ci::MergeCi>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(None)))
            }
            fn due_regressions<'a>(
                &'a self,
                _: &'a [String],
                _: DateTime<Utc>,
            ) -> BoxFuture<'a, Result<Vec<crate::merge_ci::VerifiedMerge>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(Vec::new())))
            }
            fn record_regressions(
                &self,
                _: crate::regression::RegressionUpdate,
            ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
                Box::pin(ready(Ok(())))
            }
            fn regressions<'a>(
                &'a self,
                _: &'a crate::merge_ci::MergeKey,
            ) -> BoxFuture<
                'a,
                Result<Option<crate::regression::RegressionEvidence>, TelemetryStoreError>,
            > {
                Box::pin(ready(Ok(None)))
            }

            fn due_reversals<'a>(
                &'a self,
                _: &'a [String],
                _: DateTime<Utc>,
            ) -> BoxFuture<'a, Result<Vec<crate::merge_ci::VerifiedMerge>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(Vec::new())))
            }
            fn record_reversals(
                &self,
                _: crate::reversal::ReversalUpdate,
            ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
                Box::pin(ready(Ok(())))
            }
            fn reversals<'a>(
                &'a self,
                _: &'a crate::merge_ci::MergeKey,
            ) -> BoxFuture<'a, Result<Option<crate::reversal::ReversalEvidence>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(None)))
            }

            fn checkpoint_github_sweep<'a>(
                &'a self,
                _: &'a str,
                checkpoint: GitHubSweepCheckpoint,
            ) -> BoxFuture<'a, Result<GitHubSweepCheckpoint, TelemetryStoreError>> {
                Box::pin(ready(Ok(checkpoint)))
            }

            fn insert_webhook(
                &self,
                _: WebhookDelivery,
            ) -> BoxFuture<'_, Result<WebhookInsert, TelemetryStoreError>> {
                Box::pin(ready(Ok(WebhookInsert::Inserted)))
            }

            fn pending_webhooks(
                &self,
                _: DateTime<Utc>,
                _: u32,
            ) -> BoxFuture<'_, Result<Vec<PendingWebhook>, TelemetryStoreError>> {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn oldest_pending_webhook(
                &self,
            ) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, TelemetryStoreError>> {
                Box::pin(ready(Ok(None)))
            }

            fn record_webhook_attempt(
                &self,
                _: WebhookDeliveryKey,
                _: DateTime<Utc>,
            ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
                Box::pin(ready(Ok(())))
            }

            fn complete_webhook(
                &self,
                _: WebhookDeliveryKey,
                _: DateTime<Utc>,
                _: DateTime<Utc>,
            ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
                Box::pin(ready(Ok(())))
            }

            fn expire_webhooks(
                &self,
                _: DateTime<Utc>,
            ) -> BoxFuture<'_, Result<usize, TelemetryStoreError>> {
                Box::pin(ready(Ok(0)))
            }

            fn get_workflow_run_events<'a>(
                &'a self,
                _: &'a str,
                _: &'a WorkflowId,
                _: &'a str,
            ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn write_unit_topology_projection<'a>(
                &'a self,
                _: &'a UnitTopologyProjection,
                _: Option<&'a IssueLifecycleSummary>,
                _: TopologyWrite,
            ) -> BoxFuture<'a, Result<bool, TelemetryStoreError>> {
                Box::pin(ready(Ok(true)))
            }

            fn list_observed_workflows<'a>(
                &'a self,
                _: &'a TimeRangeQuery,
            ) -> BoxFuture<'a, Result<Vec<ObservedWorkflow>, TelemetryStoreError>> {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn query_topology_projections<'a>(
                &'a self,
                _: &'a TopologyQuery,
                _: usize,
            ) -> BoxFuture<'a, Result<TopologyProjectionPage, TelemetryStoreError>> {
                Box::pin(ready(Ok(TopologyProjectionPage::default())))
            }

            fn topology_backfill_batch<'a>(
                &'a self,
                _: &'a [String],
                _: Option<&'a TopologyBackfillUnit>,
                _: usize,
            ) -> BoxFuture<'a, Result<Vec<TopologyBackfillUnit>, TelemetryStoreError>> {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn backend_name(&self) -> &'static str {
                "stub-store"
            }

            fn schema_version(&self) -> BoxFuture<'_, Result<u32, TelemetryStoreError>> {
                self.schema_version_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(ready(Ok(4)))
            }

            fn ingest_events<'a>(
                &'a self,
                _events: &'a [LogRecord],
            ) -> BoxFuture<'a, Result<IngestEventsOutcome, TelemetryStoreError>> {
                Box::pin(ready(Ok(IngestEventsOutcome::default())))
            }

            fn ingest_metrics<'a>(
                &'a self,
                _metrics: &'a [MetricRecord],
            ) -> BoxFuture<'a, Result<IngestResponse, TelemetryStoreError>> {
                Box::pin(ready(Ok(IngestResponse::default())))
            }

            fn pending_timeline_repairs<'a>(
                &'a self,
                _repo: &'a str,
            ) -> BoxFuture<'a, Result<BTreeSet<GitHubTimelineTarget>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(BTreeSet::new())))
            }

            fn timeline_repair_batch(
                &self,
                _: Option<TimelineRepairKey>,
                _: u32,
            ) -> BoxFuture<'_, Result<Vec<TimelineRepairKey>, TelemetryStoreError>> {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn set_timeline_repair<'a>(
                &'a self,
                _: &'a str,
                _: GitHubTimelineTarget,
                _: bool,
            ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
                Box::pin(ready(Ok(())))
            }

            fn apply_github_timeline(
                &self,
                _batch: GitHubTimelineBatch,
            ) -> BoxFuture<'_, Result<usize, TelemetryStoreError>> {
                Box::pin(ready(Ok(0)))
            }

            fn get_fleet_state<'a>(
                &'a self,
                _repo: &'a str,
                _agent: &'a str,
            ) -> BoxFuture<'a, Result<Option<AgentFleetStateRecord>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(None)))
            }

            fn upsert_fleet_state<'a>(
                &'a self,
                _state: &'a AgentFleetStateRecord,
            ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
                Box::pin(ready(Ok(())))
            }

            fn list_fleet_agents<'a>(
                &'a self,
                _repo: Option<&'a str>,
                _agent: Option<&'a str>,
            ) -> BoxFuture<'a, Result<Vec<AgentFleetStateRecord>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn list_fleet_escalations<'a>(
                &'a self,
                _repo: Option<&'a str>,
                _agent: Option<&'a str>,
            ) -> BoxFuture<'a, Result<crate::escalations::FleetEscalations, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(BTreeMap::new())))
            }

            fn page_fleet_escalations(
                &self,
                _query: crate::escalations::FleetEscalationQuery,
            ) -> BoxFuture<'_, Result<crate::escalations::FleetEscalationPage, TelemetryStoreError>>
            {
                Box::pin(ready(
                    Ok(crate::escalations::FleetEscalationPage::default()),
                ))
            }

            fn latest_event_seq(&self) -> BoxFuture<'_, Result<i64, TelemetryStoreError>> {
                self.latest_event_seq_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(ready(Ok(42)))
            }

            fn list_events_after_seq<'a>(
                &'a self,
                _repo: Option<&'a str>,
                _agent: Option<&'a str>,
                _after_seq: i64,
                _limit: usize,
            ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn list_agent_events<'a>(
                &'a self,
                _query: &'a TimeRangeQuery,
                _pagination: &'a PaginationQuery,
            ) -> BoxFuture<'a, Result<EventsPageResponse, TelemetryStoreError>> {
                Box::pin(ready(Ok(EventsPageResponse {
                    events: Vec::new(),
                    next_cursor: None,
                })))
            }

            fn list_events_by_names<'a>(
                &'a self,
                _event_names: &'a [&'a str],
                _query: &'a TimeRangeQuery,
            ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn list_events_for_work_items<'a>(
                &'a self,
                _event_names: &'a [&'a str],
                _work_items: &'a [EventWorkItemFilter],
                _to: Option<DateTime<Utc>>,
            ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn get_issue_events<'a>(
                &'a self,
                _repo: &'a str,
                _issue_trace_id: &'a str,
            ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn list_pr_issue_candidates<'a>(
                &'a self,
                _repo: &'a str,
                _pr: u64,
            ) -> BoxFuture<'a, Result<BTreeSet<u64>, TelemetryStoreError>> {
                Box::pin(ready(Ok(BTreeSet::new())))
            }

            fn list_github_work_events<'a>(
                &'a self,
                _repo: &'a str,
                _numbers: &'a [u64],
            ) -> BoxFuture<'a, Result<Vec<StoredGitHubTimelineEvent>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn get_issue_github_timeline<'a>(
                &'a self,
                _repo: &'a str,
                _issue_number: u64,
            ) -> BoxFuture<'a, Result<Vec<StoredGitHubTimelineEvent>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn get_issue_lifecycle<'a>(
                &'a self,
                _repo: &'a str,
                _issue_number: u64,
            ) -> BoxFuture<'a, Result<Option<IssueLifecycleSummary>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(None)))
            }

            fn get_issue_lifecycles_batch<'a>(
                &'a self,
                _keys: &'a [IssueLifecycleKey],
            ) -> BoxFuture<'a, Result<IssueLifecycleMap, TelemetryStoreError>> {
                Box::pin(ready(Ok(IssueLifecycleMap::new())))
            }

            fn list_issue_lifecycles_scoped<'a>(
                &'a self,
                _query: &'a IssuesQuery,
                _pagination: &'a PaginationQuery,
                _keys: Option<&'a BTreeSet<IssueLifecycleKey>>,
            ) -> BoxFuture<'a, Result<IssuesListResponse, TelemetryStoreError>> {
                Box::pin(ready(Ok(IssuesListResponse {
                    issues: Vec::new(),
                    next_cursor: None,
                })))
            }

            fn activity_spend<'a>(
                &'a self,
                _query: &'a crate::activity_spend::ActivitySpendQuery,
            ) -> BoxFuture<
                'a,
                Result<crate::activity_spend::ActivitySpendSnapshot, TelemetryStoreError>,
            > {
                unreachable!()
            }

            fn delivery_costs<'a>(
                &'a self,
                _query: &'a crate::delivery_cost::DeliveryCostQuery,
            ) -> BoxFuture<
                'a,
                Result<crate::delivery_cost::DeliveryCostSnapshot, TelemetryStoreError>,
            > {
                unreachable!()
            }

            fn requirement_costs<'a>(
                &'a self,
                _query: &'a crate::requirement_cost::RequirementCostQuery,
            ) -> BoxFuture<
                'a,
                Result<crate::requirement_cost::RequirementCostSnapshot, TelemetryStoreError>,
            > {
                unreachable!()
            }

            fn list_merged_issue_throughput_records<'a>(
                &'a self,
                _repo: Option<&'a str>,
                _agent: Option<&'a str>,
                _workflow: Option<&'a WorkflowId>,
                _from: DateTime<Utc>,
                _to: DateTime<Utc>,
            ) -> BoxFuture<'a, Result<Vec<MergedIssueThroughputRecord>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn list_known_repos(&self) -> BoxFuture<'_, Result<Vec<String>, TelemetryStoreError>> {
                self.known_repos_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(ready(Ok(vec!["octo/demo".to_string()])))
            }

            fn upsert_issue_lifecycle<'a>(
                &'a self,
                _summary: &'a IssueLifecycleSummary,
            ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
                Box::pin(ready(Ok(())))
            }

            fn delete_issue_lifecycle<'a>(
                &'a self,
                _repo: &'a str,
                _issue_number: u64,
            ) -> BoxFuture<'a, Result<bool, TelemetryStoreError>> {
                Box::pin(ready(Ok(false)))
            }

            fn upsert_issue_participants<'a>(
                &'a self,
                _participants: &'a [IssueParticipantRecord],
            ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
                Box::pin(ready(Ok(0)))
            }

            fn list_issue_participants<'a>(
                &'a self,
                _query: &'a TimeRangeQuery,
                _role: Option<AgentIssueRole>,
            ) -> BoxFuture<'a, Result<Vec<IssueParticipantRecord>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn list_issue_authors_for_keys<'a>(
                &'a self,
                _keys: &'a BTreeSet<IssueLifecycleKey>,
            ) -> BoxFuture<'a, Result<Vec<IssueParticipantRecord>, TelemetryStoreError>>
            {
                Box::pin(ready(Ok(Vec::new())))
            }

            fn insert_execution_baselines<'a>(
                &'a self,
                _baselines: &'a [ExecutionBaselineRecord],
            ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
                Box::pin(ready(Ok(0)))
            }

            fn query_execution_baselines<'a>(
                &'a self,
                _source: Option<BaselineSourceFilter<'a>>,
                _query: &'a TimeRangeQuery,
            ) -> BoxFuture<'a, Result<Vec<ExecutionBaselineRecord>, TelemetryStoreError>>
            {
                self.baselines_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(ready(Ok(Vec::new())))
            }
        }

        // Full zero-override delegation over an owned inner store.
        struct FullPassThrough {
            inner: StubStore,
        }

        impl TelemetryStore for FullPassThrough {
            crate::delegate_telemetry_store!(self => self.inner);
        }

        // Selective override delegation over a generic `Arc<S>` inner store.
        struct SelectiveSpy<S> {
            inner: Arc<S>,
            intercepted_seq_calls: AtomicUsize,
        }

        impl<S: TelemetryStore> TelemetryStore for SelectiveSpy<S> {
            crate::telemetry_api::delegate_telemetry_store!(
                self => self.inner,
                except: [backend_name, latest_event_seq,]
            );

            fn backend_name(&self) -> &'static str {
                "selective-spy"
            }

            fn latest_event_seq(&self) -> BoxFuture<'_, Result<i64, TelemetryStoreError>> {
                self.intercepted_seq_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(ready(Ok(99)))
            }
        }

        let full = FullPassThrough {
            inner: StubStore::new(),
        };
        assert_eq!(full.backend_name(), "stub-store");
        assert_eq!(poll_ready(full.schema_version()).unwrap(), 4);
        assert_eq!(poll_ready(full.latest_event_seq()).unwrap(), 42);
        assert_eq!(
            poll_ready(full.list_known_repos()).unwrap(),
            vec!["octo/demo".to_string()]
        );
        assert_eq!(
            poll_ready(full.query_execution_baselines(
                Some(BaselineSourceFilter::CommandFamily),
                &TimeRangeQuery::default(),
            ))
            .unwrap(),
            Vec::new()
        );
        assert_eq!(full.inner.schema_version_calls.load(Ordering::SeqCst), 1);
        assert_eq!(full.inner.latest_event_seq_calls.load(Ordering::SeqCst), 1);
        assert_eq!(full.inner.known_repos_calls.load(Ordering::SeqCst), 1);
        assert_eq!(full.inner.baselines_calls.load(Ordering::SeqCst), 1);

        let backing = Arc::new(StubStore::new());
        let spy = SelectiveSpy {
            inner: backing.clone(),
            intercepted_seq_calls: AtomicUsize::new(0),
        };
        assert_eq!(spy.backend_name(), "selective-spy");
        assert_eq!(poll_ready(spy.latest_event_seq()).unwrap(), 99);
        assert_eq!(spy.intercepted_seq_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backing.latest_event_seq_calls.load(Ordering::SeqCst), 0);
        // Non-overridden methods still forward cleanly through `Arc<S>`.
        assert_eq!(poll_ready(spy.schema_version()).unwrap(), 4);
        assert_eq!(
            poll_ready(spy.list_known_repos()).unwrap(),
            vec!["octo/demo".to_string()]
        );
        assert_eq!(backing.schema_version_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backing.known_repos_calls.load(Ordering::SeqCst), 1);
    }
}
