use crate::output::ReviewVerdict;
use crate::stage::{Stage, StageId};
use crate::telemetry::{
    DEFAULT_WORKFLOW, LogRecord, WorkflowId, deserialize_workflow_or_default, event_fields, events,
};
use crate::telemetry_api::{
    CiWindow, Interval, PhaseBucket, PhaseSpan, StoredGitHubTimelineEvent, TEST_VALIDITY_SOURCE,
    TelemetryStoreError, collect_human_label_intervals, extract_ci_interval, extract_ci_window,
    extract_stage_completed_interval, is_pr_review_claim, merge_intervals, ms_to_dt,
    peer_review_claim_wait_ms, recover_interrupted_copilot, subtract_intervals, sum_intervals_ms,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

/// Current schema revision for [`TopologyDescriptor`] payloads (ADR 0017 §1).
pub const TOPOLOGY_DESCRIPTOR_VERSION: u32 = 1;

/// Canonical [`WorkflowId`] string for the periodic security review workflow (ADR 0015).
pub const SECURITY_REVIEW_WORKFLOW: &str = "security_review";

/// Unit identity captured when a raw event is accepted, before attribution.
#[derive(Debug, Clone, Copy)]
pub struct TopologyEventUnit<'a> {
    pub key: &'a str,
    pub issue_number: Option<u64>,
    pub completed: bool,
}

impl<'a> TopologyEventUnit<'a> {
    #[must_use]
    pub fn from_record(record: &'a LogRecord) -> Option<Self> {
        if let Some(key) = record
            .fields
            .get("workflow_run_id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
        {
            return Some(Self {
                key,
                issue_number: None,
                completed: record.workflow.as_str() == SECURITY_REVIEW_WORKFLOW
                    && matches!(
                        record.event.as_str(),
                        SECURITY_REVIEW_COMPLETED | SECURITY_REVIEW_FAILED
                    ),
            });
        }
        Some(Self {
            key: record.issue_trace_id.as_deref()?,
            issue_number: Some(record.issue_number?),
            completed: false,
        })
    }

    #[must_use]
    pub fn workflow_run_id(self) -> Option<&'a str> {
        self.issue_number.is_none().then_some(self.key)
    }
}

// ---------- Read-side topology descriptor contracts (ADR 0017 §1) ----------

/// Origin of a [`TopologyDescriptor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TopologyDescriptorSource {
    BuiltIn,
    ObservedFallback,
}

impl TopologyDescriptorSource {
    /// Returns the canonical `snake_case` representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BuiltIn => "built_in",
            Self::ObservedFallback => "observed_fallback",
        }
    }
}

impl fmt::Display for TopologyDescriptorSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Correlation unit executed by a workflow topology.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TopologyUnitKind {
    Issue,
    WorkflowRun,
}

impl TopologyUnitKind {
    /// Returns the canonical `snake_case` representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::WorkflowRun => "workflow_run",
        }
    }
}

impl fmt::Display for TopologyUnitKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Functional classification of a node in a [`TopologyDescriptor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TopologyNodeKind {
    Stage,
    Gate,
    Wait,
    Milestone,
}

impl TopologyNodeKind {
    /// Returns the canonical `snake_case` representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stage => "stage",
            Self::Gate => "gate",
            Self::Wait => "wait",
            Self::Milestone => "milestone",
        }
    }
}

impl fmt::Display for TopologyNodeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Visual layout lane assigned to a node in a [`TopologyDescriptor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TopologyNodeLane {
    Primary,
    Rework,
    Human,
}

impl TopologyNodeLane {
    /// Returns the canonical `snake_case` representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Rework => "rework",
            Self::Human => "human",
        }
    }
}

impl fmt::Display for TopologyNodeLane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Ordered node descriptor inside a [`TopologyDescriptor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TopologyNodeDescriptor {
    pub id: String,
    pub label: String,
    pub kind: TopologyNodeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_id: Option<StageId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_bucket: Option<PhaseBucket>,
    pub ordinal: u32,
    pub lane: TopologyNodeLane,
}

/// Directed edge classification inside a [`TopologyDescriptor`] and recorded transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TopologyEdgeKind {
    Forward,
    BackwardLoop,
    IntraPhaseLoop,
    Escalation,
}

impl TopologyEdgeKind {
    /// Returns the canonical `snake_case` representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Forward => "forward",
            Self::BackwardLoop => "backward_loop",
            Self::IntraPhaseLoop => "intra_phase_loop",
            Self::Escalation => "escalation",
        }
    }
}

impl fmt::Display for TopologyEdgeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TopologyEdgeKind {
    type Err = TelemetryStoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "forward" => Ok(Self::Forward),
            "backward_loop" => Ok(Self::BackwardLoop),
            "intra_phase_loop" => Ok(Self::IntraPhaseLoop),
            "escalation" => Ok(Self::Escalation),
            other => Err(TelemetryStoreError::Validation(format!(
                "unknown topology edge kind '{other}'; expected one of: \
                 forward, backward_loop, intra_phase_loop, escalation"
            ))),
        }
    }
}

/// Directed connector between two nodes in a [`TopologyDescriptor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TopologyEdgeDescriptor {
    pub id: String,
    pub from: String,
    pub to: String,
    pub kind: TopologyEdgeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_id: Option<String>,
    pub label: String,
}

/// Classification separating backward PR rework loops from intra-phase retry loops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TopologyLoopKind {
    Backward,
    IntraPhase,
}

impl TopologyLoopKind {
    /// Returns the canonical `snake_case` representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Backward => "backward",
            Self::IntraPhase => "intra_phase",
        }
    }
}

impl fmt::Display for TopologyLoopKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TopologyLoopKind {
    type Err = TelemetryStoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "backward" => Ok(Self::Backward),
            "intra_phase" => Ok(Self::IntraPhase),
            other => Err(TelemetryStoreError::Validation(format!(
                "unknown topology loop kind '{other}'; expected one of: backward, intra_phase"
            ))),
        }
    }
}

/// Named cycle descriptor inside a [`TopologyDescriptor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TopologyLoopDescriptor {
    pub id: String,
    pub label: String,
    pub kind: TopologyLoopKind,
    pub trigger_node: String,
    pub return_node: String,
    pub reentry_node: String,
    pub phase_buckets: Vec<PhaseBucket>,
}

/// Pure, read-side workflow topology descriptor (ADR 0017 §1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TopologyDescriptor {
    pub workflow_id: WorkflowId,
    pub display_name: String,
    pub description: String,
    pub descriptor_version: u32,
    pub source: TopologyDescriptorSource,
    pub unit_kind: TopologyUnitKind,
    pub nodes: Vec<TopologyNodeDescriptor>,
    pub edges: Vec<TopologyEdgeDescriptor>,
    pub loops: Vec<TopologyLoopDescriptor>,
}

// ---------- Shared attribution, sort, and projection value types (ADR 0017 §2–§3) ----------

/// Orthogonal pass classification partitioning `PhaseSpan` intervals
/// without breaking ADR 0007's non-overlapping 7-bucket wall-clock partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SpanPassKind {
    PreClaim,
    FirstPass,
    BackwardLoop,
    IntraPhaseLoop,
}

impl SpanPassKind {
    /// Returns the canonical `snake_case` representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreClaim => "pre_claim",
            Self::FirstPass => "first_pass",
            Self::BackwardLoop => "backward_loop",
            Self::IntraPhaseLoop => "intra_phase_loop",
        }
    }
}

impl fmt::Display for SpanPassKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SpanPassKind {
    type Err = TelemetryStoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "pre_claim" => Ok(Self::PreClaim),
            "first_pass" => Ok(Self::FirstPass),
            "backward_loop" => Ok(Self::BackwardLoop),
            "intra_phase_loop" => Ok(Self::IntraPhaseLoop),
            other => Err(TelemetryStoreError::Validation(format!(
                "unknown span pass kind '{other}'; expected one of: \
                 pre_claim, first_pass, backward_loop, intra_phase_loop"
            ))),
        }
    }
}

/// Compact per-loop summary stored on `issue_lifecycles.loop_summary_json` and returned on
/// `GET /v1/issues` so the Longitudinal Issue Execution View requires zero N+1 requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct IssueLoopSummary {
    pub loop_id: String,
    pub kind: TopologyLoopKind,
    pub cycles: u32,
    pub wall_clock_ms: u64,
}

/// Keyset-paginated sort ordering modes for `GET /v1/issues` (ADR 0017 §3 & §5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum IssuesSortMode {
    #[default]
    UpdatedDesc,
    LeadTimeDesc,
    CycleTimeDesc,
    LoopImpactDesc,
    ReworkCyclesDesc,
}

impl IssuesSortMode {
    /// Returns the canonical `snake_case` query/JSON representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UpdatedDesc => "updated_desc",
            Self::LeadTimeDesc => "lead_time_desc",
            Self::CycleTimeDesc => "cycle_time_desc",
            Self::LoopImpactDesc => "loop_impact_desc",
            Self::ReworkCyclesDesc => "rework_cycles_desc",
        }
    }
}

impl fmt::Display for IssuesSortMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for IssuesSortMode {
    type Err = TelemetryStoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "updated_desc" => Ok(Self::UpdatedDesc),
            "lead_time_desc" => Ok(Self::LeadTimeDesc),
            "cycle_time_desc" => Ok(Self::CycleTimeDesc),
            "loop_impact_desc" => Ok(Self::LoopImpactDesc),
            "rework_cycles_desc" => Ok(Self::ReworkCyclesDesc),
            other => Err(TelemetryStoreError::Validation(format!(
                "unknown issues sort mode '{other}'; expected one of: \
                 updated_desc, lead_time_desc, cycle_time_desc, loop_impact_desc, rework_cycles_desc"
            ))),
        }
    }
}

/// Per-visit stage execution record projected into `workflow_stage_executions` (ADR 0017 §3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WorkflowStageExecutionRecord {
    pub visit_index: u32,
    pub node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<StageId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub pass_kind: SpanPassKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_cycle: Option<u32>,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub wall_clock_ms: u64,
    pub active_duration_ms: u64,
    pub ai_credits: f64,
}

/// Directed node-to-node transition projected into `workflow_transitions` and returned on
/// `GET /v1/issues/{issue_number}/timeline` (ADR 0017 §3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WorkflowTransitionItem {
    pub transition_index: u32,
    pub from_node: String,
    pub to_node: String,
    pub edge_kind: TopologyEdgeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_cycle: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub occurred_at: DateTime<Utc>,
}

/// Attributed loop cycle projected into `workflow_loop_cycles` and returned on
/// `GET /v1/issues/{issue_number}/timeline` (ADR 0017 §3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WorkflowLoopCycleItem {
    pub loop_id: String,
    pub loop_kind: TopologyLoopKind,
    pub cycle_number: u32,
    pub trigger_node: String,
    pub return_node: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub wall_clock_ms: u64,
    pub active_duration_ms: u64,
}

/// Atomic per-unit topology projection bundle keyed by `(repo, workflow, unit_key)` (ADR 0017 §3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UnitTopologyProjection {
    pub repo: String,
    #[serde(default, deserialize_with = "deserialize_workflow_or_default")]
    pub workflow: WorkflowId,
    pub unit_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_number: Option<u64>,
    #[serde(default)]
    pub has_runner_telemetry: bool,
    #[serde(default)]
    pub stage_executions: Vec<WorkflowStageExecutionRecord>,
    #[serde(default)]
    pub transitions: Vec<WorkflowTransitionItem>,
    #[serde(default)]
    pub loop_cycles: Vec<WorkflowLoopCycleItem>,
}

impl UnitTopologyProjection {
    #[must_use]
    pub fn has_rows(&self) -> bool {
        !self.stage_executions.is_empty()
            || !self.transitions.is_empty()
            || !self.loop_cycles.is_empty()
    }

    pub fn validate_lifecycle(
        &self,
        summary: &crate::telemetry_api::IssueLifecycleSummary,
    ) -> Result<(), TelemetryStoreError> {
        if self.repo != summary.repo
            || self.workflow != summary.workflow
            || self.unit_key != summary.issue_trace_id
            || self.issue_number != Some(summary.issue_number)
        {
            return Err(TelemetryStoreError::Validation(
                "projection and lifecycle unit keys differ".into(),
            ));
        }
        Ok(())
    }
}

// ---------- Built-in workflow topology catalog (ADR 0017 §1) ----------

fn node(
    id: &str,
    label: &str,
    kind: TopologyNodeKind,
    stage_id: Option<StageId>,
    phase_bucket: Option<PhaseBucket>,
    ordinal: u32,
    lane: TopologyNodeLane,
) -> TopologyNodeDescriptor {
    TopologyNodeDescriptor {
        id: id.to_string(),
        label: label.to_string(),
        kind,
        stage_id,
        phase_bucket,
        ordinal,
        lane,
    }
}

fn edge(
    from: &str,
    to: &str,
    kind: TopologyEdgeKind,
    loop_id: Option<&str>,
    label: &str,
) -> TopologyEdgeDescriptor {
    TopologyEdgeDescriptor {
        id: format!("{from}->{to}"),
        from: from.to_string(),
        to: to.to_string(),
        kind,
        loop_id: loop_id.map(str::to_string),
        label: label.to_string(),
    }
}

fn loop_descriptor(
    id: &str,
    label: &str,
    kind: TopologyLoopKind,
    trigger_node: &str,
    return_node: &str,
    reentry_node: &str,
    phase_buckets: Vec<PhaseBucket>,
) -> TopologyLoopDescriptor {
    TopologyLoopDescriptor {
        id: id.to_string(),
        label: label.to_string(),
        kind,
        trigger_node: trigger_node.to_string(),
        return_node: return_node.to_string(),
        reentry_node: reentry_node.to_string(),
        phase_buckets,
    }
}

/// Returns the deterministic built-in [`TopologyDescriptor`] for `feature_delivery` (ADR 0002).
#[must_use]
pub fn feature_delivery_topology_descriptor() -> TopologyDescriptor {
    use PhaseBucket::{ActiveAgentExecution, HumanWait, PeerReviewQueueWait, RemoteCiWait};
    use TopologyEdgeKind::{BackwardLoop, Escalation, Forward, IntraPhaseLoop};
    use TopologyLoopKind::{Backward, IntraPhase};
    use TopologyNodeKind::{Gate, Milestone, Stage as StageKind, Wait};
    use TopologyNodeLane::{Human, Primary, Rework};

    TopologyDescriptor {
        workflow_id: WorkflowId::feature_delivery(),
        display_name: "Feature Delivery".to_string(),
        description: "Seven-stage autonomous issue-to-PR delivery lifecycle with peer review, \
                      CI convergence, and human merge gates."
            .to_string(),
        descriptor_version: TOPOLOGY_DESCRIPTOR_VERSION,
        source: TopologyDescriptorSource::BuiltIn,
        unit_kind: TopologyUnitKind::Issue,
        nodes: vec![
            node("claim", "Claim", Milestone, None, None, 10, Primary),
            node(
                "readiness",
                "Readiness",
                StageKind,
                Some(Stage::Readiness.into()),
                Some(ActiveAgentExecution),
                20,
                Primary,
            ),
            node(
                "implementation",
                "Implementation",
                StageKind,
                Some(Stage::Implementation.into()),
                Some(ActiveAgentExecution),
                30,
                Primary,
            ),
            node(
                "ci_fix",
                "CI Fix",
                StageKind,
                Some(Stage::CiFix.into()),
                Some(ActiveAgentExecution),
                35,
                Rework,
            ),
            node(
                "local_checks",
                "Local Checks",
                Gate,
                None,
                Some(ActiveAgentExecution),
                40,
                Primary,
            ),
            node(
                "feedback",
                "Review Feedback",
                StageKind,
                Some(Stage::Feedback.into()),
                Some(ActiveAgentExecution),
                45,
                Rework,
            ),
            node(
                "remote_ci",
                "Remote CI",
                Wait,
                None,
                Some(RemoteCiWait),
                50,
                Primary,
            ),
            node(
                "conflict_resolution",
                "Conflict Resolution",
                StageKind,
                Some(Stage::ConflictResolution.into()),
                Some(ActiveAgentExecution),
                55,
                Rework,
            ),
            node(
                "review_queue",
                "Review Queue",
                Wait,
                None,
                Some(PeerReviewQueueWait),
                60,
                Primary,
            ),
            node(
                "review",
                "Peer Review",
                StageKind,
                Some(Stage::Review.into()),
                Some(ActiveAgentExecution),
                70,
                Primary,
            ),
            node(
                "human_gate",
                "Human Gate",
                Wait,
                None,
                Some(HumanWait),
                75,
                Human,
            ),
            node("merge", "Merge", Milestone, None, None, 80, Primary),
            node(
                "followup",
                "Follow-up",
                StageKind,
                Some(Stage::Followup.into()),
                Some(ActiveAgentExecution),
                90,
                Primary,
            ),
        ],
        edges: vec![
            // Primary forward spine
            edge("claim", "readiness", Forward, None, "Start readiness"),
            edge(
                "readiness",
                "implementation",
                Forward,
                None,
                "Ready for implementation",
            ),
            edge(
                "implementation",
                "local_checks",
                Forward,
                None,
                "Run local checks",
            ),
            edge(
                "local_checks",
                "remote_ci",
                Forward,
                None,
                "Push and run CI",
            ),
            edge("remote_ci", "review_queue", Forward, None, "CI green"),
            edge("review_queue", "review", Forward, None, "Peer claims PR"),
            edge("review", "merge", Forward, None, "Approved"),
            edge("merge", "followup", Forward, None, "Merged"),
            // Human gate escalations and merge completion
            edge(
                "readiness",
                "human_gate",
                Escalation,
                None,
                "Needs clarification",
            ),
            edge(
                "implementation",
                "human_gate",
                Escalation,
                None,
                "Escalated to human",
            ),
            edge("review", "human_gate", Escalation, None, "Human merge gate"),
            edge("human_gate", "merge", Forward, None, "Human merged"),
            // Backward rework loops
            edge(
                "review",
                "feedback",
                BackwardLoop,
                Some("review_feedback"),
                "Changes requested",
            ),
            edge(
                "feedback",
                "local_checks",
                BackwardLoop,
                Some("review_feedback"),
                "Re-verify feedback",
            ),
            edge(
                "remote_ci",
                "ci_fix",
                BackwardLoop,
                Some("ci_fix"),
                "CI regression",
            ),
            edge(
                "ci_fix",
                "local_checks",
                BackwardLoop,
                Some("ci_fix"),
                "Re-verify CI fix",
            ),
            edge(
                "merge",
                "conflict_resolution",
                BackwardLoop,
                Some("conflict_resolution"),
                "Main diverged",
            ),
            edge(
                "remote_ci",
                "conflict_resolution",
                BackwardLoop,
                Some("conflict_resolution"),
                "Merge conflict",
            ),
            edge(
                "conflict_resolution",
                "local_checks",
                BackwardLoop,
                Some("conflict_resolution"),
                "Re-verify rebase",
            ),
            // Intra-phase retry loop
            edge(
                "local_checks",
                "local_checks",
                IntraPhaseLoop,
                Some("local_check_retry"),
                "Local check retry",
            ),
        ],
        loops: vec![
            loop_descriptor(
                "review_feedback",
                "Review -> Feedback",
                Backward,
                "review",
                "feedback",
                "review",
                vec![ActiveAgentExecution, RemoteCiWait, PeerReviewQueueWait],
            ),
            loop_descriptor(
                "ci_fix",
                "CI Fix",
                Backward,
                "remote_ci",
                "ci_fix",
                "remote_ci",
                vec![ActiveAgentExecution, RemoteCiWait],
            ),
            loop_descriptor(
                "conflict_resolution",
                "Conflict Resolution",
                Backward,
                "merge",
                "conflict_resolution",
                "remote_ci",
                vec![ActiveAgentExecution, RemoteCiWait],
            ),
            loop_descriptor(
                "local_check_retry",
                "Local Check Retry",
                IntraPhase,
                "local_checks",
                "local_checks",
                "local_checks",
                vec![ActiveAgentExecution],
            ),
        ],
    }
}

/// Returns the deterministic built-in [`TopologyDescriptor`] for `security_review` (ADR 0015).
#[must_use]
pub fn security_review_topology_descriptor() -> TopologyDescriptor {
    use PhaseBucket::ActiveAgentExecution;
    use TopologyEdgeKind::Forward;
    use TopologyNodeKind::{Milestone, Stage as StageKind};
    use TopologyNodeLane::Primary;

    TopologyDescriptor {
        workflow_id: WorkflowId::new(SECURITY_REVIEW_WORKFLOW)
            .expect("SECURITY_REVIEW_WORKFLOW is a valid WorkflowId"),
        display_name: "Security Review".to_string(),
        description: "Periodic read-only security scan, adversarial cross-model verification, \
                      and confidential finding filing."
            .to_string(),
        descriptor_version: TOPOLOGY_DESCRIPTOR_VERSION,
        source: TopologyDescriptorSource::BuiltIn,
        unit_kind: TopologyUnitKind::WorkflowRun,
        nodes: vec![
            node(
                "security_scan",
                "Security Scan",
                StageKind,
                Some(StageId::new("security_scan").expect("security_scan is a valid StageId")),
                Some(ActiveAgentExecution),
                10,
                Primary,
            ),
            node(
                "security_verify",
                "Cross-Model Verify",
                StageKind,
                Some(StageId::new("security_verify").expect("security_verify is a valid StageId")),
                Some(ActiveAgentExecution),
                20,
                Primary,
            ),
            node(
                "finding_filing",
                "Finding Filing",
                Milestone,
                None,
                None,
                30,
                Primary,
            ),
        ],
        edges: vec![
            edge(
                "security_scan",
                "security_verify",
                Forward,
                None,
                "Verify candidates",
            ),
            edge(
                "security_verify",
                "finding_filing",
                Forward,
                None,
                "File confirmed findings",
            ),
        ],
        loops: Vec::new(),
    }
}

/// Returns all built-in workflow [`TopologyDescriptor`]s in deterministic catalog order.
#[must_use]
pub fn builtin_topology_descriptors() -> Vec<TopologyDescriptor> {
    vec![
        feature_delivery_topology_descriptor(),
        security_review_topology_descriptor(),
    ]
}

/// Looks up a built-in [`TopologyDescriptor`] by [`WorkflowId`], returning `None` for
/// unrecognized workflows (which fall back to `observed_fallback` synthesis in `fabrica-telemetry`).
#[must_use]
pub fn builtin_topology_descriptor(workflow: &WorkflowId) -> Option<TopologyDescriptor> {
    match workflow.as_str() {
        DEFAULT_WORKFLOW => Some(feature_delivery_topology_descriptor()),
        SECURITY_REVIEW_WORKFLOW => Some(security_review_topology_descriptor()),
        _ => None,
    }
}

/// Pure input bundle for [`attribute_workflow_unit`] supporting both `issue`
/// (`feature_delivery`) and `workflow_run` (`security_review` / custom) workflow units
/// (ADR 0017 §2).
#[derive(Debug, Clone)]
pub struct WorkflowUnitAttributionInput {
    pub repo: String,
    pub workflow: WorkflowId,
    pub unit_key: String,
    pub issue_number: Option<u64>,
    pub merged_at: Option<DateTime<Utc>>,
    pub closed_at: Option<DateTime<Utc>>,
    pub as_of: Option<DateTime<Utc>>,
    pub runner_events: Vec<LogRecord>,
    pub github_events: Vec<StoredGitHubTimelineEvent>,
}

/// Resolved non-overlapping wait-node intervals shared between [`decompose_issue_timeline`]
/// and [`attribute_workflow_unit`].
#[derive(Debug, Clone, Default)]
pub(crate) struct ResolvedWaitIntervals {
    pub(crate) human: Vec<Interval>,
    pub(crate) review_queue: Vec<Interval>,
    pub(crate) ci: Vec<Interval>,
}

/// Window and claim boundaries passed into [`attribute_unit_with_waits`].
///
/// Separates the actual optional `claim_floor_ms` (from an observed `work.claimed` event,
/// used as the lower bound for raw loop timestamps so missing-claim partial traces retain
/// observed loop durations) from `pre_claim_limit_ms` (which falls back to `window_end_ms`
/// for unclaimed `feature_delivery` units so pre-claim wait classification stays `PreClaim`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct UnitAttributionBounds {
    pub(crate) claim_floor_ms: Option<i64>,
    pub(crate) pre_claim_limit_ms: Option<i64>,
    pub(crate) merged_ms: Option<i64>,
    pub(crate) terminal_ms: Option<i64>,
    pub(crate) window_end_ms: i64,
}

/// Complete per-unit stage, transition, and loop attribution details shared between
/// [`attribute_workflow_unit`] and [`decompose_issue_timeline`].
#[derive(Debug, Clone, Default)]
pub(crate) struct AttributedUnitDetails {
    pub(crate) stage_executions: Vec<WorkflowStageExecutionRecord>,
    pub(crate) transitions: Vec<WorkflowTransitionItem>,
    pub(crate) loop_cycles: Vec<WorkflowLoopCycleItem>,
    pub(crate) loop_breakdown: Vec<IssueLoopSummary>,
    pub(crate) backward_loop_cycles: u32,
    pub(crate) intra_phase_loop_cycles: u32,
}

const LOOP_REVIEW_FEEDBACK: &str = "review_feedback";
const LOOP_CI_FIX: &str = "ci_fix";
const LOOP_CONFLICT_RESOLUTION: &str = "conflict_resolution";
const LOOP_LOCAL_CHECK_RETRY: &str = "local_check_retry";

const SECURITY_REVIEW_STARTED: &str = "security_review.started";
const SECURITY_REVIEW_SCAN_COMPLETED: &str = "security_review.scan_completed";
const SECURITY_REVIEW_VERIFY_COMPLETED: &str = "security_review.verify_completed";
const SECURITY_REVIEW_FINDING_FILED: &str = "security_review.finding_filed";
const SECURITY_REVIEW_FINDING_DEDUPLICATED: &str = "security_review.finding_deduplicated";
const SECURITY_REVIEW_FINDING_RATE_LIMITED: &str = "security_review.finding_rate_limited";
const SECURITY_REVIEW_FILING_BLOCKED: &str = "security_review.filing_blocked";
const SECURITY_REVIEW_COMPLETED: &str = "security_review.completed";
const SECURITY_REVIEW_FAILED: &str = "security_review.failed";

fn non_empty_str(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn non_empty_field(ev: &LogRecord, key: &str) -> Option<String> {
    ev.fields
        .get(key)
        .and_then(Value::as_str)
        .and_then(non_empty_str)
}

fn event_duration_ms(ev: &LogRecord) -> Option<u64> {
    ev.fields
        .get(event_fields::DURATION_MS)
        .and_then(Value::as_u64)
}

fn event_ai_credits(ev: &LogRecord) -> f64 {
    ev.fields
        .get("ai_credits")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0)
}

pub(crate) fn is_active_command_source(source: &str) -> bool {
    source == "runner_gate" || source == TEST_VALIDITY_SOURCE
}

fn is_runner_gate_command(ev: &LogRecord) -> bool {
    ev.event == events::COMMAND_COMPLETED
        && ev
            .fields
            .get(event_fields::SOURCE)
            .and_then(Value::as_str)
            .is_some_and(|s| s == "runner_gate")
}

fn is_failed_runner_gate(ev: &LogRecord) -> bool {
    if !is_runner_gate_command(ev) {
        return false;
    }
    let passed_false = ev
        .fields
        .get("passed")
        .and_then(Value::as_bool)
        .is_some_and(|passed| !passed);
    let nonzero_exit = ev
        .fields
        .get("exit_code")
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0);
    passed_false || nonzero_exit
}

fn is_request_changes(ev: &LogRecord) -> bool {
    ev.event == events::REVIEW_SUBMITTED
        && ev
            .fields
            .get(event_fields::VERDICT)
            .and_then(Value::as_str)
            .is_some_and(|v| {
                v.eq_ignore_ascii_case(ReviewVerdict::RequestChanges.as_str())
                    || v.eq_ignore_ascii_case("changes_requested")
            })
}

fn is_write_stage(stage: &str) -> bool {
    matches!(
        stage,
        "implementation" | "feedback" | "ci_fix" | "conflict_resolution"
    )
}

fn is_main_baseline_ci(ev: &LogRecord) -> bool {
    ev.fields
        .get("branch_context")
        .and_then(Value::as_str)
        .is_some_and(|b| b.eq_ignore_ascii_case("main_baseline"))
}

fn event_start_ms(ev: &LogRecord) -> i64 {
    let ev_ms = ev.ts.timestamp_millis();
    event_duration_ms(ev).map_or(ev_ms, |dur| {
        ev_ms.saturating_sub(i64::try_from(dur).unwrap_or(i64::MAX))
    })
}

#[derive(Debug, Clone)]
struct LoopOverlay {
    interval: Interval,
    pass_kind: SpanPassKind,
    loop_id: String,
    loop_cycle: u32,
}

/// Builds strictly sorted, mutually non-overlapping post-claim loop overlays on
/// `[floor_ms, ceil_ms]`. Backward loops always take precedence over nested intra-phase
/// loops so `PhaseSpan.pass_kind` never double-counts `local_check_retry` inside a
/// backward-loop stage (`feedback`, `ci_fix`, `conflict_resolution`).
fn build_post_claim_loop_overlays(
    loop_cycles: &[WorkflowLoopCycleItem],
    floor_ms: i64,
    ceil_ms: i64,
) -> Vec<LoopOverlay> {
    let mut backward_overlays: Vec<LoopOverlay> = Vec::new();
    let mut backward_claimed: Vec<Interval> = Vec::new();

    for cycle in loop_cycles
        .iter()
        .filter(|c| c.loop_kind == TopologyLoopKind::Backward)
    {
        let Some(clamped) = Interval::new(
            cycle.started_at.timestamp_millis(),
            cycle.ended_at.timestamp_millis(),
        )
        .and_then(|iv| iv.clamp(floor_ms, ceil_ms)) else {
            continue;
        };
        let remainder = subtract_intervals(&[clamped], &backward_claimed);
        for piece in remainder {
            backward_overlays.push(LoopOverlay {
                interval: piece,
                pass_kind: SpanPassKind::BackwardLoop,
                loop_id: cycle.loop_id.clone(),
                loop_cycle: cycle.cycle_number,
            });
        }
        backward_claimed.push(clamped);
        backward_claimed = merge_intervals(backward_claimed);
    }

    let mut all_claimed = backward_claimed;
    let mut overlays = backward_overlays;

    for cycle in loop_cycles
        .iter()
        .filter(|c| c.loop_kind == TopologyLoopKind::IntraPhase)
    {
        let Some(clamped) = Interval::new(
            cycle.started_at.timestamp_millis(),
            cycle.ended_at.timestamp_millis(),
        )
        .and_then(|iv| iv.clamp(floor_ms, ceil_ms)) else {
            continue;
        };
        let remainder = subtract_intervals(&[clamped], &all_claimed);
        for piece in remainder {
            overlays.push(LoopOverlay {
                interval: piece,
                pass_kind: SpanPassKind::IntraPhaseLoop,
                loop_id: cycle.loop_id.clone(),
                loop_cycle: cycle.cycle_number,
            });
        }
        all_claimed.push(clamped);
        all_claimed = merge_intervals(all_claimed);
    }

    overlays.sort_by_key(|ov| (ov.interval.start_ms, ov.interval.end_ms));
    overlays
}

/// Splits raw 7-bucket spans at `pre_claim_limit_ms` and post-claim loop boundaries, assigning
/// an orthogonal [`SpanPassKind`], `loop_id`, and `loop_cycle` to every resulting [`PhaseSpan`]
/// without altering any bucket sum or introducing overlap.
pub(crate) fn split_spans_with_pass_kind(
    raw_spans: Vec<(PhaseBucket, Interval, Option<StageId>)>,
    pre_claim_limit_ms: i64,
    end_ms: i64,
    loop_cycles: &[WorkflowLoopCycleItem],
) -> Vec<PhaseSpan> {
    let overlays = build_post_claim_loop_overlays(loop_cycles, pre_claim_limit_ms, end_ms);
    let mut out: Vec<PhaseSpan> = Vec::with_capacity(raw_spans.len() + overlays.len());

    for (bucket, iv, stage) in raw_spans {
        if let Some(pre) = Interval::new(iv.start_ms, iv.end_ms.min(pre_claim_limit_ms)) {
            out.push(PhaseSpan {
                bucket,
                start_at: ms_to_dt(pre.start_ms),
                end_at: ms_to_dt(pre.end_ms),
                duration_ms: pre.duration_ms(),
                stage: stage.clone(),
                pass_kind: Some(SpanPassKind::PreClaim),
                loop_id: None,
                loop_cycle: None,
            });
        }

        if let Some(post) = Interval::new(iv.start_ms.max(pre_claim_limit_ms), iv.end_ms) {
            let mut cur = post.start_ms;
            for ov in &overlays {
                if ov.interval.end_ms <= cur {
                    continue;
                }
                if ov.interval.start_ms >= post.end_ms {
                    break;
                }
                if ov.interval.start_ms > cur {
                    let first_iv = Interval {
                        start_ms: cur,
                        end_ms: ov.interval.start_ms,
                    };
                    out.push(PhaseSpan {
                        bucket,
                        start_at: ms_to_dt(first_iv.start_ms),
                        end_at: ms_to_dt(first_iv.end_ms),
                        duration_ms: first_iv.duration_ms(),
                        stage: stage.clone(),
                        pass_kind: Some(SpanPassKind::FirstPass),
                        loop_id: None,
                        loop_cycle: None,
                    });
                }
                let seg_start = cur.max(ov.interval.start_ms);
                let seg_end = post.end_ms.min(ov.interval.end_ms);
                if let Some(seg_iv) = Interval::new(seg_start, seg_end) {
                    out.push(PhaseSpan {
                        bucket,
                        start_at: ms_to_dt(seg_iv.start_ms),
                        end_at: ms_to_dt(seg_iv.end_ms),
                        duration_ms: seg_iv.duration_ms(),
                        stage: stage.clone(),
                        pass_kind: Some(ov.pass_kind),
                        loop_id: Some(ov.loop_id.clone()),
                        loop_cycle: Some(ov.loop_cycle),
                    });
                }
                cur = seg_end;
                if cur >= post.end_ms {
                    break;
                }
            }
            if cur < post.end_ms {
                let tail_iv = Interval {
                    start_ms: cur,
                    end_ms: post.end_ms,
                };
                out.push(PhaseSpan {
                    bucket,
                    start_at: ms_to_dt(tail_iv.start_ms),
                    end_at: ms_to_dt(tail_iv.end_ms),
                    duration_ms: tail_iv.duration_ms(),
                    stage,
                    pass_kind: Some(SpanPassKind::FirstPass),
                    loop_id: None,
                    loop_cycle: None,
                });
            }
        }
    }

    out.sort_by_key(|s| (s.start_at, s.end_at));
    out
}

#[derive(Debug, Clone)]
struct OpenBackwardLoop {
    loop_id: &'static str,
    cycle_number: u32,
    trigger_node: String,
    return_node: &'static str,
    started_ms: i64,
    seen_return_stage_work: bool,
    seen_post_work_verification: bool,
    agent: Option<String>,
    model: Option<String>,
    return_stage_meta_set: bool,
}

#[derive(Debug, Clone)]
struct RawLoopCycle {
    loop_id: String,
    loop_kind: TopologyLoopKind,
    cycle_number: u32,
    trigger_node: String,
    return_node: String,
    agent: Option<String>,
    model: Option<String>,
    started_ms: i64,
    ended_ms: i64,
}

#[derive(Debug, Clone)]
struct PreparedEvent<'a> {
    ev: &'a LogRecord,
    local_repair_origin: Option<String>,
    is_advancing_same_sha_rerun: bool,
}

struct NonCiEntry<'a> {
    eff_ms: i64,
    ts_rank: u8,
    interval_start_ms: i64,
    orig_idx: usize,
    ev: &'a LogRecord,
}

/// Correlates pre-push local verification gate repair events (`retry.checked` with
/// `counter == "local_fix_attempts"`, `stage.transition(to = "ci_fix")`, corrective
/// `copilot.completed(stage = "ci_fix")`, and follow-up `command.completed(stage = "ci_fix")`
/// emitted by `run_local_check_gate`) back to the originating write stage
/// (`implementation`, `feedback`, `ci_fix`, or `conflict_resolution`).
///
/// Returns a vector parallel to `runner_events` where `Some(origin_stage)` marks an event
/// as belonging to a local-gate repair episode for `origin_stage`, and `None` leaves the
/// event with its normal stage semantics (including genuine remote-CI `ci_fix` loops).
pub(crate) fn correlate_local_gate_repairs(runner_events: &[LogRecord]) -> Vec<Option<String>> {
    let mut origins: Vec<Option<String>> = vec![None; runner_events.len()];
    let mut current_write_stage: Option<String> = None;
    let mut pending_failed_gate: Option<String> = None;
    let mut in_local_repair: Option<String> = None;

    for (idx, ev) in runner_events.iter().enumerate() {
        match ev.event.as_str() {
            events::RETRY_CHECKED => {
                let counter = ev.fields.get("counter").and_then(Value::as_str);
                let exceeded = ev
                    .fields
                    .get("exceeded")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                match counter {
                    Some("local_fix_attempts") => {
                        if exceeded {
                            pending_failed_gate = None;
                            in_local_repair = None;
                        } else {
                            let origin = in_local_repair
                                .clone()
                                .or_else(|| pending_failed_gate.clone())
                                .or_else(|| {
                                    ev.stage
                                        .as_ref()
                                        .map(StageId::as_str)
                                        .filter(|s| is_write_stage(s))
                                        .map(str::to_string)
                                })
                                .or_else(|| current_write_stage.clone());
                            if let Some(orig) = origin {
                                pending_failed_gate = Some(orig.clone());
                                origins[idx] = Some(orig);
                            }
                        }
                    }
                    Some("local_flake_retries") => {
                        if let Some(orig) = in_local_repair
                            .clone()
                            .or_else(|| pending_failed_gate.clone())
                        {
                            origins[idx] = Some(orig);
                        }
                    }
                    Some(
                        "ci_fix_attempts" | "review_rounds" | "sync_attempts" | "stage6_merge_race",
                    ) => {
                        pending_failed_gate = None;
                        in_local_repair = None;
                    }
                    _ => {}
                }
            }
            events::STAGE_TRANSITION => {
                if let Some(to) = ev.fields.get("to").and_then(Value::as_str) {
                    if to == "ci_fix" {
                        if let Some(orig) = in_local_repair
                            .clone()
                            .or_else(|| pending_failed_gate.clone())
                        {
                            in_local_repair = Some(orig.clone());
                            origins[idx] = Some(orig);
                        } else {
                            current_write_stage = Some("ci_fix".to_string());
                        }
                    } else {
                        pending_failed_gate = None;
                        in_local_repair = None;
                        current_write_stage = is_write_stage(to).then(|| to.to_string());
                    }
                }
            }
            events::COPILOT_COMPLETED => {
                let stage_str = ev.stage.as_ref().map(StageId::as_str);
                if stage_str == Some("ci_fix")
                    && let Some(orig) = in_local_repair
                        .clone()
                        .or_else(|| pending_failed_gate.clone())
                {
                    in_local_repair = Some(orig.clone());
                    origins[idx] = Some(orig);
                } else if let Some(s) = stage_str
                    && current_write_stage.as_deref() != Some(s)
                {
                    pending_failed_gate = None;
                    in_local_repair = None;
                    current_write_stage = is_write_stage(s).then(|| s.to_string());
                }
            }
            events::COMMAND_COMPLETED => {
                let source = ev
                    .fields
                    .get(event_fields::SOURCE)
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !is_active_command_source(source) {
                    continue;
                }
                let stage_str = ev.stage.as_ref().map(StageId::as_str);
                let is_gate = source == "runner_gate";
                let failed = is_failed_runner_gate(ev);

                if stage_str == Some("ci_fix")
                    && let Some(orig) = in_local_repair.clone()
                {
                    origins[idx] = Some(orig.clone());
                    if is_gate {
                        if failed {
                            pending_failed_gate = Some(orig);
                        } else {
                            pending_failed_gate = None;
                            in_local_repair = None;
                        }
                    }
                } else {
                    let effective_stage = stage_str
                        .filter(|s| is_write_stage(s))
                        .map(str::to_string)
                        .or_else(|| current_write_stage.clone());
                    if let Some(s) = stage_str
                        && current_write_stage.as_deref() != Some(s)
                    {
                        pending_failed_gate = None;
                        in_local_repair = None;
                        current_write_stage = is_write_stage(s).then(|| s.to_string());
                    }
                    if is_gate {
                        if failed {
                            pending_failed_gate = effective_stage;
                        } else {
                            pending_failed_gate = None;
                            in_local_repair = None;
                        }
                    }
                }
            }
            events::STAGE_COMPLETED => {
                let stage_str = ev.stage.as_ref().map(StageId::as_str);
                if stage_str == Some("ci_fix")
                    && let Some(orig) = in_local_repair
                        .clone()
                        .or_else(|| pending_failed_gate.clone())
                {
                    in_local_repair = Some(orig.clone());
                    origins[idx] = Some(orig);
                }
            }
            events::PR_OPENED
            | events::CI_FAILURE_CLASSIFIED
            | events::REVIEW_SUBMITTED
            | events::ESCALATION_TRIGGERED
            | events::PR_HANDOFF_HUMAN_MERGE
            | events::PR_MERGED
            | events::PR_MERGED_RECONCILED
            | events::ISSUE_COMPLETED
            | events::ISSUE_COMPLETED_RECONCILED => {
                pending_failed_gate = None;
                in_local_repair = None;
                current_write_stage = None;
            }
            events::CI_RUN_COMPLETED if !is_main_baseline_ci(ev) => {
                pending_failed_gate = None;
                in_local_repair = None;
                current_write_stage = None;
            }
            events::WORK_CLAIMED if is_pr_review_claim(ev) => {
                pending_failed_gate = None;
                in_local_repair = None;
                current_write_stage = None;
            }
            _ => {}
        }
    }

    origins
}

fn is_pre_ci_event_at_same_ts(ev: &LogRecord) -> bool {
    match ev.event.as_str() {
        events::COPILOT_COMPLETED
        | events::COMMAND_COMPLETED
        | events::STAGE_COMPLETED
        | events::PR_OPENED => true,
        events::WORK_CLAIMED => !is_pr_review_claim(ev),
        events::STAGE_TRANSITION => {
            let to = ev.fields.get("to").and_then(Value::as_str);
            let from = ev.fields.get("from").and_then(Value::as_str);
            from != Some("remote_ci") && !matches!(to, Some("ci_fix" | "followup"))
        }
        _ => false,
    }
}

/// Applies the snapshot cutoff (`window_end_ms`, retaining explicit post-merge Stage 7
/// `followup` events for merged `feature_delivery` issues as well as terminal-overlapping or
/// lagged pre-terminal `stage.completed` orchestration intervals once a terminal boundary exists),
/// deduplicates repeated PR `ci.run.completed` observations of the same run (including
/// zero-duration check completions), orders explicit CI windows and pre-terminal `stage.completed`
/// intervals chronologically at their effective completion time, and attaches local-gate repair
/// correlation metadata.
fn prepare_events_for_attribution<'a>(
    runner_events: &'a [LogRecord],
    is_feature_delivery: bool,
    bounds: &UnitAttributionBounds,
) -> Vec<PreparedEvent<'a>> {
    let UnitAttributionBounds {
        claim_floor_ms,
        merged_ms,
        terminal_ms,
        window_end_ms,
        ..
    } = *bounds;
    let stage_completed_floor = if is_feature_delivery {
        claim_floor_ms.unwrap_or(i64::MIN)
    } else {
        i64::MIN
    };
    let stage_completed_ceil = terminal_ms.map_or(window_end_ms, |t| t.min(window_end_ms));

    // 1. Honor `window_end_ms` (`as_of` / terminal) cutoff while retaining explicit
    //    post-merge Stage 7 (`followup`) telemetry for merged `feature_delivery` issues
    //    and pre-terminal clamped `stage.completed` orchestration emitted after `terminal_ms`.
    let mut scoped: Vec<(&'a LogRecord, bool)> = Vec::with_capacity(runner_events.len());
    let mut seen_post_merge_followup = false;
    for ev in runner_events {
        let ev_ms = ev.ts.timestamp_millis();
        if ev_ms <= window_end_ms {
            let mut is_post_merge_followup = false;
            if is_feature_delivery && merged_ms.is_some() {
                let enters_followup = (ev.event == events::STAGE_TRANSITION
                    && ev.fields.get("to").and_then(Value::as_str) == Some("followup"))
                    || (matches!(
                        ev.event.as_str(),
                        events::COPILOT_COMPLETED
                            | events::COMMAND_COMPLETED
                            | events::STAGE_COMPLETED
                    ) && ev.stage.as_ref().map(StageId::as_str) == Some("followup"));
                if enters_followup {
                    seen_post_merge_followup = true;
                    is_post_merge_followup = ev.event == events::STAGE_COMPLETED;
                }
            }
            scoped.push((ev, is_post_merge_followup));
            continue;
        }
        if is_feature_delivery && merged_ms.is_some() {
            let allow = match ev.event.as_str() {
                events::STAGE_TRANSITION => {
                    if ev.fields.get("to").and_then(Value::as_str) == Some("followup") {
                        seen_post_merge_followup = true;
                        true
                    } else {
                        false
                    }
                }
                events::COPILOT_COMPLETED | events::COMMAND_COMPLETED => {
                    match ev.stage.as_ref().map(StageId::as_str) {
                        Some("followup") => {
                            seen_post_merge_followup = true;
                            true
                        }
                        None => seen_post_merge_followup,
                        Some(_) => false,
                    }
                }
                events::STAGE_COMPLETED => match ev.stage.as_ref().map(StageId::as_str) {
                    Some("followup") => {
                        seen_post_merge_followup = true;
                        true
                    }
                    None => {
                        seen_post_merge_followup
                            && extract_stage_completed_interval(ev)
                                .is_none_or(|iv| terminal_ms.is_none_or(|t| iv.start_ms >= t))
                    }
                    Some(_) => false,
                },
                events::ISSUE_COMPLETED | events::ISSUE_COMPLETED_RECONCILED => {
                    seen_post_merge_followup
                }
                _ => false,
            };
            if allow {
                scoped.push((ev, ev.event == events::STAGE_COMPLETED));
                continue;
            }
        }
        if terminal_ms.is_some()
            && ev.event == events::STAGE_COMPLETED
            && extract_stage_completed_interval(ev)
                .and_then(|iv| iv.clamp(stage_completed_floor, stage_completed_ceil))
                .is_some()
        {
            scoped.push((ev, false));
        }
    }

    // 2. Deduplicate repeated PR `ci.run.completed` replays (including valid zero-duration
    //    check completions) while preserving advancing same-SHA CI snapshots (e.g. Stage 5
    //    transient-flake job reruns where previously passing checks retain the earlier
    //    `ci_started_at` while `ci_completed_at` advances), chronologically place CI
    //    completions at `win.end_ms`, and place pre-terminal `stage.completed` events at their
    //    effective clamped completion time (ahead of same-timestamp closing/transition events).
    let mut non_ci: Vec<NonCiEntry<'a>> = Vec::with_capacity(scoped.len());
    let mut pr_ci: Vec<(i64, usize, &'a LogRecord, bool)> = Vec::new();
    let mut seen_pr_ci: Vec<(CiWindow, Option<String>, Option<String>)> = Vec::new();
    for (orig_idx, (ev, is_post_merge_followup)) in scoped.into_iter().enumerate() {
        let ev_ms = ev.ts.timestamp_millis();
        if is_feature_delivery
            && ev.event == events::CI_RUN_COMPLETED
            && !is_main_baseline_ci(ev)
            && let Some(win) = extract_ci_window(ev)
        {
            let head_sha = ev
                .head_sha
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase);
            let outcome = non_empty_field(ev, "outcome").map(|s| s.to_ascii_lowercase());
            let is_dup = seen_pr_ci.iter().any(|(prev_win, prev_sha, prev_outcome)| {
                let same_outcome =
                    prev_outcome.is_none() || outcome.is_none() || prev_outcome == &outcome;
                let exact_window = *prev_win == win
                    && same_outcome
                    && (prev_sha.is_none() || head_sha.is_none() || prev_sha == &head_sha);
                let same_sha_subsumed = prev_sha.is_some()
                    && prev_sha == &head_sha
                    && same_outcome
                    && prev_win.start_ms <= win.end_ms
                    && win.start_ms <= prev_win.end_ms
                    && win.end_ms <= prev_win.end_ms;
                exact_window || same_sha_subsumed
            });
            if is_dup {
                continue;
            }
            let is_advancing_same_sha_rerun = seen_pr_ci.iter().any(|(prev_win, prev_sha, _)| {
                prev_sha.is_some()
                    && prev_sha == &head_sha
                    && prev_win.start_ms <= win.end_ms
                    && win.start_ms <= prev_win.end_ms
                    && win.end_ms > prev_win.end_ms
            });
            seen_pr_ci.push((win, head_sha, outcome));
            pr_ci.push((
                win.end_ms.min(window_end_ms),
                orig_idx,
                ev,
                is_advancing_same_sha_rerun,
            ));
        } else if ev.event == events::STAGE_COMPLETED
            && !is_post_merge_followup
            && let Some(clamped) = extract_stage_completed_interval(ev)
                .and_then(|iv| iv.clamp(stage_completed_floor, stage_completed_ceil))
        {
            non_ci.push(NonCiEntry {
                eff_ms: clamped.end_ms,
                ts_rank: 0,
                interval_start_ms: clamped.start_ms,
                orig_idx,
                ev,
            });
        } else {
            non_ci.push(NonCiEntry {
                eff_ms: ev_ms,
                ts_rank: 1,
                interval_start_ms: i64::MAX,
                orig_idx,
                ev,
            });
        }
    }
    non_ci.sort_by_key(|e| (e.eff_ms, e.ts_rank, e.interval_start_ms, e.orig_idx));
    pr_ci.sort_by_key(|(eff_ms, idx, _, _)| (*eff_ms, *idx));

    let mut ordered: Vec<(&'a LogRecord, bool)> = Vec::with_capacity(non_ci.len() + pr_ci.len());
    let mut ci_iter = pr_ci.into_iter().peekable();
    for entry in non_ci {
        while let Some(&(ci_eff_ms, _, _, _)) = ci_iter.peek() {
            if ci_eff_ms < entry.eff_ms
                || (ci_eff_ms == entry.eff_ms && !is_pre_ci_event_at_same_ts(entry.ev))
            {
                let Some((_, _, ci_ev, is_advancing)) = ci_iter.next() else {
                    break;
                };
                ordered.push((ci_ev, is_advancing));
            } else {
                break;
            }
        }
        ordered.push((entry.ev, false));
    }
    for (_, _, ci_ev, is_advancing) in ci_iter {
        ordered.push((ci_ev, is_advancing));
    }

    // 3. Correlate pre-push local-gate repair transitions/executions back to their
    //    originating write stage across the deduplicated, chronologically ordered stream.
    let ordered_records: Vec<LogRecord> = ordered.iter().map(|(ev, _)| (*ev).clone()).collect();
    let repair_origins = if is_feature_delivery {
        correlate_local_gate_repairs(&ordered_records)
    } else {
        vec![None; ordered_records.len()]
    };

    ordered
        .into_iter()
        .zip(repair_origins)
        .map(
            |((ev, is_advancing_same_sha_rerun), local_repair_origin)| PreparedEvent {
                ev,
                local_repair_origin,
                is_advancing_same_sha_rerun,
            },
        )
        .collect()
}

fn attribute_feature_delivery_backward_loops(
    prepared_events: &[PreparedEvent<'_>],
    floor_ms: Option<i64>,
    terminal_ms: Option<i64>,
    window_end_ms: i64,
) -> Vec<RawLoopCycle> {
    let mut open: Option<OpenBackwardLoop> = None;
    let mut counters: BTreeMap<&'static str, u32> = BTreeMap::new();
    let mut closed: Vec<RawLoopCycle> = Vec::new();
    let mut last_closed_end_ms: Option<i64> = floor_ms;
    let mut last_node: Option<String> = None;

    let close_open = |open: &mut Option<OpenBackwardLoop>,
                      close_ms: i64,
                      closed: &mut Vec<RawLoopCycle>,
                      last_closed_end_ms: &mut Option<i64>| {
        if let Some(cur) = open.take() {
            let ended_ms = close_ms.min(window_end_ms).max(cur.started_ms);
            *last_closed_end_ms =
                Some(last_closed_end_ms.map_or(ended_ms, |prev| prev.max(ended_ms)));
            closed.push(RawLoopCycle {
                loop_id: cur.loop_id.to_string(),
                loop_kind: TopologyLoopKind::Backward,
                cycle_number: cur.cycle_number,
                trigger_node: cur.trigger_node,
                return_node: cur.return_node.to_string(),
                agent: cur.agent,
                model: cur.model,
                started_ms: cur.started_ms,
                ended_ms,
            });
        }
    };

    let open_or_handoff = |open: &mut Option<OpenBackwardLoop>,
                           counters: &mut BTreeMap<&'static str, u32>,
                           closed: &mut Vec<RawLoopCycle>,
                           last_closed_end_ms: &mut Option<i64>,
                           loop_id: &'static str,
                           trigger_node: &str,
                           return_node: &'static str,
                           raw_start_ms: i64,
                           agent: Option<String>,
                           model: Option<String>,
                           from_return_stage: bool| {
        let clamped_trigger = raw_start_ms.min(window_end_ms);
        if open.is_some() {
            close_open(open, clamped_trigger, closed, last_closed_end_ms);
        }
        let start_ms = last_closed_end_ms
            .map_or(clamped_trigger, |min_start| clamped_trigger.max(min_start))
            .min(window_end_ms);
        let counter = counters.entry(loop_id).or_insert(0);
        *counter = counter.saturating_add(1);
        *open = Some(OpenBackwardLoop {
            loop_id,
            cycle_number: *counter,
            trigger_node: trigger_node.to_string(),
            return_node,
            started_ms: start_ms,
            seen_return_stage_work: from_return_stage,
            seen_post_work_verification: false,
            agent,
            model,
            return_stage_meta_set: from_return_stage,
        });
    };

    for prep in prepared_events {
        let ev = prep.ev;
        let ev_ms = ev.ts.timestamp_millis();
        if terminal_ms.is_some_and(|t| ev_ms > t) || ev_ms > window_end_ms {
            continue;
        }

        // Pre-push local-gate repairs (`local_fix_attempts` -> `ci_fix`) belong to the
        // originating write stage as an intra-phase `local_check_retry`, never a backward
        // remote-CI loop.
        if let Some(origin) = prep.local_repair_origin.as_deref() {
            if ev.event == events::COPILOT_COMPLETED
                && let Some(cur) = &mut open
                && cur.return_node == origin
            {
                cur.seen_return_stage_work = true;
            }
            continue;
        }

        let ev_agent = non_empty_str(&ev.agent);
        let ev_model = non_empty_field(ev, "model");

        match ev.event.as_str() {
            events::REVIEW_SUBMITTED => {
                if is_request_changes(ev) {
                    open_or_handoff(
                        &mut open,
                        &mut counters,
                        &mut closed,
                        &mut last_closed_end_ms,
                        LOOP_REVIEW_FEEDBACK,
                        "review",
                        "feedback",
                        ev_ms,
                        ev_agent,
                        ev_model,
                        false,
                    );
                } else if open
                    .as_ref()
                    .is_some_and(|l| l.loop_id == LOOP_REVIEW_FEEDBACK)
                {
                    close_open(&mut open, ev_ms, &mut closed, &mut last_closed_end_ms);
                }
                last_node = Some("review".to_string());
            }
            events::STAGE_TRANSITION => {
                if let Some(to) = ev.fields.get("to").and_then(Value::as_str) {
                    match to {
                        "feedback" => {
                            let should_open = match &mut open {
                                Some(cur) if cur.loop_id == LOOP_REVIEW_FEEDBACK => {
                                    if cur.seen_return_stage_work && cur.seen_post_work_verification
                                    {
                                        true
                                    } else {
                                        if !cur.return_stage_meta_set
                                            && let Some(a) = ev_agent.clone()
                                        {
                                            cur.agent = Some(a);
                                        }
                                        false
                                    }
                                }
                                _ => true,
                            };
                            if should_open {
                                open_or_handoff(
                                    &mut open,
                                    &mut counters,
                                    &mut closed,
                                    &mut last_closed_end_ms,
                                    LOOP_REVIEW_FEEDBACK,
                                    "review",
                                    "feedback",
                                    ev_ms,
                                    ev_agent,
                                    ev_model,
                                    false,
                                );
                            }
                        }
                        "ci_fix" => {
                            let should_open = match &mut open {
                                Some(cur) if cur.loop_id == LOOP_CI_FIX => {
                                    cur.seen_return_stage_work
                                }
                                _ => true,
                            };
                            if should_open {
                                open_or_handoff(
                                    &mut open,
                                    &mut counters,
                                    &mut closed,
                                    &mut last_closed_end_ms,
                                    LOOP_CI_FIX,
                                    "remote_ci",
                                    "ci_fix",
                                    ev_ms,
                                    ev_agent,
                                    ev_model,
                                    false,
                                );
                            }
                        }
                        "conflict_resolution" => {
                            let should_open = match &mut open {
                                Some(cur) if cur.loop_id == LOOP_CONFLICT_RESOLUTION => {
                                    cur.seen_return_stage_work
                                }
                                _ => true,
                            };
                            if should_open {
                                let explicit_from = ev.fields.get("from").and_then(Value::as_str);
                                let trigger = if explicit_from == Some("remote_ci")
                                    || last_node.as_deref() == Some("remote_ci")
                                {
                                    "remote_ci"
                                } else {
                                    "merge"
                                };
                                open_or_handoff(
                                    &mut open,
                                    &mut counters,
                                    &mut closed,
                                    &mut last_closed_end_ms,
                                    LOOP_CONFLICT_RESOLUTION,
                                    trigger,
                                    "conflict_resolution",
                                    ev_ms,
                                    ev_agent,
                                    ev_model,
                                    false,
                                );
                            }
                        }
                        _ => {}
                    }
                    last_node = Some(to.to_string());
                }
            }
            events::COPILOT_COMPLETED => {
                if let Some(stage_str) = ev.stage.as_ref().map(StageId::as_str) {
                    let start_ms = event_start_ms(ev);
                    let mapped: Option<(&'static str, &str, &'static str)> = match stage_str {
                        "feedback" => Some((LOOP_REVIEW_FEEDBACK, "review", "feedback")),
                        "ci_fix" => Some((LOOP_CI_FIX, "remote_ci", "ci_fix")),
                        "conflict_resolution" => {
                            let trigger = if last_node.as_deref() == Some("remote_ci") {
                                "remote_ci"
                            } else {
                                "merge"
                            };
                            Some((LOOP_CONFLICT_RESOLUTION, trigger, "conflict_resolution"))
                        }
                        _ => None,
                    };
                    if let Some((loop_id, trigger, return_node)) = mapped {
                        if let Some(cur) = &mut open
                            && cur.loop_id == loop_id
                        {
                            cur.seen_return_stage_work = true;
                            if !cur.return_stage_meta_set {
                                if let Some(a) = ev_agent {
                                    cur.agent = Some(a);
                                }
                                if let Some(m) = ev_model {
                                    cur.model = Some(m);
                                }
                                cur.return_stage_meta_set = true;
                            }
                        } else {
                            open_or_handoff(
                                &mut open,
                                &mut counters,
                                &mut closed,
                                &mut last_closed_end_ms,
                                loop_id,
                                trigger,
                                return_node,
                                start_ms,
                                ev_agent,
                                ev_model,
                                true,
                            );
                        }
                    }
                    last_node = Some(stage_str.to_string());
                }
            }
            events::CI_RUN_COMPLETED => {
                if !is_main_baseline_ci(ev) {
                    let ci_end_ms = extract_ci_window(ev).map_or(ev_ms, |win| win.end_ms);
                    if let Some(cur) = &mut open {
                        if matches!(cur.loop_id, LOOP_CI_FIX | LOOP_CONFLICT_RESOLUTION)
                            && ci_end_ms >= cur.started_ms
                        {
                            close_open(&mut open, ci_end_ms, &mut closed, &mut last_closed_end_ms);
                        } else if cur.loop_id == LOOP_REVIEW_FEEDBACK && cur.seen_return_stage_work
                        {
                            cur.seen_post_work_verification = true;
                        }
                    }
                    last_node = Some("remote_ci".to_string());
                }
            }
            events::WORK_CLAIMED if is_pr_review_claim(ev) => {
                if let Some(cur) = &mut open
                    && cur.loop_id == LOOP_REVIEW_FEEDBACK
                    && cur.seen_return_stage_work
                {
                    cur.seen_post_work_verification = true;
                }
                last_node = Some("review".to_string());
            }
            events::PR_HANDOFF_HUMAN_MERGE => {
                close_open(&mut open, ev_ms, &mut closed, &mut last_closed_end_ms);
                last_node = Some("human_gate".to_string());
            }
            events::PR_MERGED | events::PR_MERGED_RECONCILED => {
                close_open(&mut open, ev_ms, &mut closed, &mut last_closed_end_ms);
                last_node = Some("merge".to_string());
            }
            events::ISSUE_COMPLETED | events::ISSUE_COMPLETED_RECONCILED => {
                close_open(&mut open, ev_ms, &mut closed, &mut last_closed_end_ms);
            }
            events::PR_OPENED => {
                last_node = Some("remote_ci".to_string());
            }
            _ => {}
        }
    }

    close_open(
        &mut open,
        window_end_ms,
        &mut closed,
        &mut last_closed_end_ms,
    );
    closed
}

#[derive(Debug, Clone)]
struct PendingFailedGate {
    start_ms: i64,
    last_work_end_ms: i64,
    had_corrective_work: bool,
    gate_agent: Option<String>,
    corrective_agent: Option<String>,
    corrective_model: Option<String>,
    chained_prev_cycle_idx: Option<usize>,
}

fn attribute_feature_delivery_intra_phase_loops(
    prepared_events: &[PreparedEvent<'_>],
    floor_ms: Option<i64>,
    terminal_ms: Option<i64>,
    window_end_ms: i64,
) -> Vec<RawLoopCycle> {
    let mut current_write_stage: Option<String> = None;
    let mut pending: Option<PendingFailedGate> = None;
    let mut cycles: Vec<RawLoopCycle> = Vec::new();
    let mut counter: u32 = 0;

    let finalize_cycle = |pending_gate: PendingFailedGate,
                          ended_ms: i64,
                          counter: &mut u32,
                          cycles: &mut Vec<RawLoopCycle>|
     -> usize {
        if let Some(prev_idx) = pending_gate.chained_prev_cycle_idx
            && let Some(prev) = cycles.get_mut(prev_idx)
        {
            prev.ended_ms = prev
                .ended_ms
                .min(pending_gate.start_ms)
                .max(prev.started_ms);
        }
        *counter = counter.saturating_add(1);
        let start = floor_ms.map_or(pending_gate.start_ms, |f| pending_gate.start_ms.max(f));
        let end = ended_ms.min(window_end_ms).max(start);
        cycles.push(RawLoopCycle {
            loop_id: LOOP_LOCAL_CHECK_RETRY.to_string(),
            loop_kind: TopologyLoopKind::IntraPhase,
            cycle_number: *counter,
            trigger_node: "local_checks".to_string(),
            return_node: "local_checks".to_string(),
            agent: pending_gate.corrective_agent.or(pending_gate.gate_agent),
            model: pending_gate.corrective_model,
            started_ms: start,
            ended_ms: end,
        });
        cycles.len() - 1
    };

    let flush_pending = |pending: &mut Option<PendingFailedGate>,
                         counter: &mut u32,
                         cycles: &mut Vec<RawLoopCycle>| {
        if let Some(p) = pending.take()
            && p.had_corrective_work
        {
            let end_ms = p.last_work_end_ms;
            let _ = finalize_cycle(p, end_ms, counter, cycles);
        }
    };

    for prep in prepared_events {
        let ev = prep.ev;
        let ev_ms = ev.ts.timestamp_millis();
        if terminal_ms.is_some_and(|t| ev_ms > t) || ev_ms > window_end_ms {
            continue;
        }

        match ev.event.as_str() {
            events::STAGE_TRANSITION => {
                if prep.local_repair_origin.is_some() {
                    continue;
                }
                if let Some(to) = ev.fields.get("to").and_then(Value::as_str)
                    && current_write_stage.as_deref() != Some(to)
                {
                    flush_pending(&mut pending, &mut counter, &mut cycles);
                    current_write_stage = is_write_stage(to).then(|| to.to_string());
                }
            }
            events::PR_OPENED
            | events::REVIEW_SUBMITTED
            | events::PR_HANDOFF_HUMAN_MERGE
            | events::PR_MERGED
            | events::PR_MERGED_RECONCILED
            | events::ISSUE_COMPLETED
            | events::ISSUE_COMPLETED_RECONCILED => {
                flush_pending(&mut pending, &mut counter, &mut cycles);
                current_write_stage = None;
            }
            events::CI_RUN_COMPLETED if !is_main_baseline_ci(ev) => {
                flush_pending(&mut pending, &mut counter, &mut cycles);
                current_write_stage = None;
            }
            events::WORK_CLAIMED if is_pr_review_claim(ev) => {
                flush_pending(&mut pending, &mut counter, &mut cycles);
                current_write_stage = None;
            }
            events::COPILOT_COMPLETED => {
                let effective_stage = prep
                    .local_repair_origin
                    .as_deref()
                    .or_else(|| ev.stage.as_ref().map(StageId::as_str));
                if let Some(stage_str) = effective_stage
                    && current_write_stage.as_deref() != Some(stage_str)
                {
                    flush_pending(&mut pending, &mut counter, &mut cycles);
                    current_write_stage = is_write_stage(stage_str).then(|| stage_str.to_string());
                }
                if current_write_stage.is_some()
                    && let Some(p) = &mut pending
                {
                    p.had_corrective_work = true;
                    p.last_work_end_ms = ev_ms;
                    if p.corrective_agent.is_none() {
                        p.corrective_agent = non_empty_str(&ev.agent);
                    }
                    if p.corrective_model.is_none() {
                        p.corrective_model = non_empty_field(ev, "model");
                    }
                }
            }
            events::COMMAND_COMPLETED if is_runner_gate_command(ev) => {
                let effective_stage = prep
                    .local_repair_origin
                    .as_deref()
                    .or_else(|| ev.stage.as_ref().map(StageId::as_str));
                if let Some(stage_str) = effective_stage
                    && current_write_stage.as_deref() != Some(stage_str)
                {
                    flush_pending(&mut pending, &mut counter, &mut cycles);
                    current_write_stage = is_write_stage(stage_str).then(|| stage_str.to_string());
                }
                if current_write_stage.is_none() {
                    continue;
                }

                let gate_start_ms = event_start_ms(ev);
                let failed = is_failed_runner_gate(ev);

                if let Some(prev) = pending.take() {
                    let confirmed_idx = finalize_cycle(prev, ev_ms, &mut counter, &mut cycles);
                    if failed {
                        pending = Some(PendingFailedGate {
                            start_ms: gate_start_ms,
                            last_work_end_ms: ev_ms,
                            had_corrective_work: false,
                            gate_agent: non_empty_str(&ev.agent),
                            corrective_agent: None,
                            corrective_model: None,
                            chained_prev_cycle_idx: Some(confirmed_idx),
                        });
                    }
                } else if failed {
                    pending = Some(PendingFailedGate {
                        start_ms: gate_start_ms,
                        last_work_end_ms: ev_ms,
                        had_corrective_work: false,
                        gate_agent: non_empty_str(&ev.agent),
                        corrective_agent: None,
                        corrective_model: None,
                        chained_prev_cycle_idx: None,
                    });
                }
            }
            _ => {}
        }
    }

    flush_pending(&mut pending, &mut counter, &mut cycles);
    cycles
}

fn loop_summary_rank(loop_id: &str) -> u8 {
    match loop_id {
        LOOP_REVIEW_FEEDBACK => 0,
        LOOP_CI_FIX => 1,
        LOOP_CONFLICT_RESOLUTION => 2,
        LOOP_LOCAL_CHECK_RETRY => 3,
        _ => 4,
    }
}

fn classify_visit_pass(
    started_ms: i64,
    ended_ms: i64,
    is_post_merge: bool,
    pre_claim_limit_ms: Option<i64>,
    overlays: &[LoopOverlay],
) -> (SpanPassKind, Option<String>, Option<u32>) {
    if is_post_merge {
        return (SpanPassKind::FirstPass, None, None);
    }
    if let Some(claim_ms) = pre_claim_limit_ms
        && ended_ms <= claim_ms
        && started_ms < claim_ms
    {
        return (SpanPassKind::PreClaim, None, None);
    }

    // Check backward loops first, then surviving intra-phase loops.
    for target_kind in [SpanPassKind::BackwardLoop, SpanPassKind::IntraPhaseLoop] {
        let mut best: Option<(u64, &LoopOverlay)> = None;
        for ov in overlays.iter().filter(|o| o.pass_kind == target_kind) {
            if started_ms == ended_ms {
                if started_ms >= ov.interval.start_ms && started_ms < ov.interval.end_ms {
                    return (ov.pass_kind, Some(ov.loop_id.clone()), Some(ov.loop_cycle));
                }
            } else if let Some(overlap) = Interval::new(
                started_ms.max(ov.interval.start_ms),
                ended_ms.min(ov.interval.end_ms),
            ) {
                let dur = overlap.duration_ms();
                if best.is_none_or(|(best_dur, _)| dur > best_dur) {
                    best = Some((dur, ov));
                }
            }
        }
        if let Some((_, ov)) = best {
            return (ov.pass_kind, Some(ov.loop_id.clone()), Some(ov.loop_cycle));
        }
    }

    (SpanPassKind::FirstPass, None, None)
}

fn active_loop_at(
    ts_ms: i64,
    overlays: &[LoopOverlay],
    loop_cycles: &[WorkflowLoopCycleItem],
    preferred_loop_id: Option<&str>,
) -> (Option<String>, Option<u32>) {
    if let Some(pref) = preferred_loop_id {
        // Prefer half-open `[start, end)` match so back-to-back cycles at the exact boundary
        // millisecond map to the newly opened cycle rather than the just-closed one.
        if let Some(cycle) = loop_cycles.iter().find(|c| {
            c.loop_id == pref
                && ts_ms >= c.started_at.timestamp_millis()
                && ts_ms < c.ended_at.timestamp_millis()
        }) {
            return (Some(cycle.loop_id.clone()), Some(cycle.cycle_number));
        }
        // Fallback to inclusive end (for closing events such as `local_checks -> local_checks`
        // emitted on the completing gate timestamp, or 0ms open cycles).
        if let Some(cycle) = loop_cycles.iter().rev().find(|c| {
            c.loop_id == pref
                && ts_ms >= c.started_at.timestamp_millis()
                && ts_ms <= c.ended_at.timestamp_millis()
        }) {
            return (Some(cycle.loop_id.clone()), Some(cycle.cycle_number));
        }
    }
    for target_kind in [SpanPassKind::BackwardLoop, SpanPassKind::IntraPhaseLoop] {
        if let Some(ov) = overlays.iter().find(|o| {
            o.pass_kind == target_kind && ts_ms >= o.interval.start_ms && ts_ms < o.interval.end_ms
        }) {
            return (Some(ov.loop_id.clone()), Some(ov.loop_cycle));
        }
    }
    (None, None)
}

fn classify_transition_edge(
    descriptor: Option<&TopologyDescriptor>,
    observed_ordinals: &BTreeMap<String, u32>,
    from_node: &str,
    to_node: &str,
    occurred_ms: i64,
    overlays: &[LoopOverlay],
    loop_cycles: &[WorkflowLoopCycleItem],
) -> (TopologyEdgeKind, Option<String>, Option<u32>) {
    if let Some(desc) = descriptor
        && let Some(edge_desc) = desc
            .edges
            .iter()
            .find(|e| e.from == from_node && e.to == to_node)
    {
        let (loop_id, loop_cycle) = if let Some(expected_lid) = edge_desc.loop_id.as_deref() {
            let (matched_id, matched_cycle) =
                active_loop_at(occurred_ms, overlays, loop_cycles, Some(expected_lid));
            (
                matched_id.or_else(|| Some(expected_lid.to_string())),
                matched_cycle,
            )
        } else {
            (None, None)
        };
        return (edge_desc.kind, loop_id, loop_cycle);
    }

    if to_node == "human_gate" {
        return (TopologyEdgeKind::Escalation, None, None);
    }
    if from_node == to_node {
        let (lid, lcyc) = active_loop_at(
            occurred_ms,
            overlays,
            loop_cycles,
            (to_node == "local_checks").then_some(LOOP_LOCAL_CHECK_RETRY),
        );
        return (TopologyEdgeKind::IntraPhaseLoop, lid, lcyc);
    }
    let rework_loop_id = |node_id: &str| -> Option<&'static str> {
        match node_id {
            "feedback" => Some(LOOP_REVIEW_FEEDBACK),
            "ci_fix" => Some(LOOP_CI_FIX),
            "conflict_resolution" => Some(LOOP_CONFLICT_RESOLUTION),
            _ => None,
        }
    };
    if let Some(lid) = rework_loop_id(to_node).or_else(|| rework_loop_id(from_node)) {
        let (matched_id, matched_cycle) =
            active_loop_at(occurred_ms, overlays, loop_cycles, Some(lid));
        return (
            TopologyEdgeKind::BackwardLoop,
            matched_id.or_else(|| Some(lid.to_string())),
            matched_cycle,
        );
    }

    let ordinal_of = |node_id: &str| -> Option<u32> {
        descriptor
            .and_then(|d| d.nodes.iter().find(|n| n.id == node_id).map(|n| n.ordinal))
            .or_else(|| observed_ordinals.get(node_id).copied())
    };
    if let (Some(from_ord), Some(to_ord)) = (ordinal_of(from_node), ordinal_of(to_node))
        && to_ord < from_ord
    {
        let (lid, lcyc) = active_loop_at(occurred_ms, overlays, loop_cycles, None);
        return (TopologyEdgeKind::BackwardLoop, lid, lcyc);
    }

    (TopologyEdgeKind::Forward, None, None)
}

#[derive(Debug, Clone)]
struct OpenStageVisit {
    node_id: String,
    stage: Option<StageId>,
    owning_write_stage: Option<String>,
    agent: Option<String>,
    model: Option<String>,
    started_ms: i64,
    last_event_ms: i64,
    active_intervals: Vec<Interval>,
    ai_credits: f64,
    has_copilot_completed: bool,
    had_failed_gate: bool,
    retry_transition_emitted: bool,
    is_post_merge: bool,
}

fn finalize_open_visit(
    visit: OpenStageVisit,
    close_ms: i64,
    pre_claim_limit_ms: Option<i64>,
    overlays: &[LoopOverlay],
) -> WorkflowStageExecutionRecord {
    let ended_ms = close_ms.max(visit.started_ms);
    let clamped_active: Vec<Interval> = visit
        .active_intervals
        .into_iter()
        .filter_map(|iv| iv.clamp(visit.started_ms, ended_ms))
        .collect();
    let merged_active = merge_intervals(clamped_active);
    let active_duration_ms = sum_intervals_ms(&merged_active);
    let wall_clock_ms = (ended_ms - visit.started_ms).cast_unsigned();
    let (pass_kind, loop_id, loop_cycle) = classify_visit_pass(
        visit.started_ms,
        ended_ms,
        visit.is_post_merge,
        pre_claim_limit_ms,
        overlays,
    );

    WorkflowStageExecutionRecord {
        visit_index: 0,
        node_id: visit.node_id,
        stage: visit.stage,
        agent: visit.agent,
        model: visit.model,
        pass_kind,
        loop_id,
        loop_cycle,
        started_at: ms_to_dt(visit.started_ms),
        ended_at: ms_to_dt(ended_ms),
        wall_clock_ms,
        active_duration_ms,
        ai_credits: visit.ai_credits,
    }
}

fn record_milestone_visit(
    node_id: &str,
    ts_ms: i64,
    agent: Option<String>,
    pre_claim_limit_ms: Option<i64>,
    overlays: &[LoopOverlay],
) -> WorkflowStageExecutionRecord {
    let (pass_kind, loop_id, loop_cycle) =
        classify_visit_pass(ts_ms, ts_ms, false, pre_claim_limit_ms, overlays);
    WorkflowStageExecutionRecord {
        visit_index: 0,
        node_id: node_id.to_string(),
        stage: None,
        agent,
        model: None,
        pass_kind,
        loop_id,
        loop_cycle,
        started_at: ms_to_dt(ts_ms),
        ended_at: ms_to_dt(ts_ms),
        wall_clock_ms: 0,
        active_duration_ms: 0,
        ai_credits: 0.0,
    }
}

pub(crate) fn attribute_unit_with_waits(
    workflow: &WorkflowId,
    runner_events: &[LogRecord],
    bounds: UnitAttributionBounds,
    waits: &ResolvedWaitIntervals,
) -> AttributedUnitDetails {
    let UnitAttributionBounds {
        claim_floor_ms,
        pre_claim_limit_ms,
        merged_ms,
        terminal_ms,
        window_end_ms,
    } = bounds;
    let descriptor = builtin_topology_descriptor(workflow);
    let is_feature_delivery = workflow.as_str() == DEFAULT_WORKFLOW;
    let is_security_review = workflow.as_str() == SECURITY_REVIEW_WORKFLOW;

    // 1. Prepare events (snapshot cutoff with post-merge Stage 7 exception, deduplicated &
    //    chronologically placed explicit PR CI intervals, and local-gate repair correlation)
    //    and attribute backward + intra-phase loop cycles using the actual optional claim floor.
    let prepared_events =
        prepare_events_for_attribution(runner_events, is_feature_delivery, &bounds);

    let mut raw_loops: Vec<RawLoopCycle> = Vec::new();
    if is_feature_delivery {
        raw_loops.extend(attribute_feature_delivery_backward_loops(
            &prepared_events,
            claim_floor_ms,
            terminal_ms,
            window_end_ms,
        ));
        raw_loops.extend(attribute_feature_delivery_intra_phase_loops(
            &prepared_events,
            claim_floor_ms,
            terminal_ms,
            window_end_ms,
        ));
    }

    let loop_active_floor = claim_floor_ms.unwrap_or(i64::MIN);
    let loop_active_ceil = terminal_ms.map_or(window_end_ms, |t| t.min(window_end_ms));
    // Scan `runner_events` directly (independent of the transition snapshot filter) so
    // `stage.completed` intervals that overlap the terminal boundary or carry a lagged
    // event timestamp still contribute their clamped pre-terminal active time to loops.
    let loop_active = merge_intervals(
        runner_events
            .iter()
            .filter_map(|ev| {
                let ev_ms = ev.ts.timestamp_millis();
                if terminal_ms.is_none() && ev_ms > window_end_ms {
                    return None;
                }
                match ev.event.as_str() {
                    events::COPILOT_COMPLETED => {
                        if ev_ms > loop_active_ceil {
                            return None;
                        }
                        Interval::new(event_start_ms(ev), ev_ms)
                            .and_then(|iv| iv.clamp(loop_active_floor, loop_active_ceil))
                    }
                    events::COMMAND_COMPLETED => {
                        if ev_ms > loop_active_ceil {
                            return None;
                        }
                        let source = ev
                            .fields
                            .get(event_fields::SOURCE)
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !is_active_command_source(source) {
                            return None;
                        }
                        Interval::new(event_start_ms(ev), ev_ms)
                            .and_then(|iv| iv.clamp(loop_active_floor, loop_active_ceil))
                    }
                    events::STAGE_COMPLETED => extract_stage_completed_interval(ev)
                        .and_then(|iv| iv.clamp(loop_active_floor, loop_active_ceil)),
                    _ => None,
                }
            })
            .collect(),
    );

    let mut loop_cycles: Vec<WorkflowLoopCycleItem> = raw_loops
        .into_iter()
        .map(|raw| {
            let ended_ms = raw.ended_ms.max(raw.started_ms);
            let active_in_loop: Vec<Interval> = loop_active
                .iter()
                .copied()
                .filter_map(|iv| iv.clamp(raw.started_ms, ended_ms))
                .collect();
            let active_duration_ms = sum_intervals_ms(&active_in_loop);
            let wall_clock_ms = (ended_ms - raw.started_ms).cast_unsigned();
            WorkflowLoopCycleItem {
                loop_id: raw.loop_id,
                loop_kind: raw.loop_kind,
                cycle_number: raw.cycle_number,
                trigger_node: raw.trigger_node,
                return_node: raw.return_node,
                agent: raw.agent,
                model: raw.model,
                started_at: ms_to_dt(raw.started_ms),
                ended_at: ms_to_dt(ended_ms),
                wall_clock_ms,
                active_duration_ms,
            }
        })
        .collect();

    loop_cycles.sort_by(|a, b| {
        a.started_at
            .cmp(&b.started_at)
            .then_with(|| a.ended_at.cmp(&b.ended_at))
            .then_with(|| a.loop_id.cmp(&b.loop_id))
            .then_with(|| a.cycle_number.cmp(&b.cycle_number))
    });

    // 2. Summarize loop counts & breakdown.
    let mut backward_loop_cycles: u32 = 0;
    let mut intra_phase_loop_cycles: u32 = 0;
    let mut grouped_loops: BTreeMap<(String, TopologyLoopKind), (u32, u64)> = BTreeMap::new();
    for cycle in &loop_cycles {
        match cycle.loop_kind {
            TopologyLoopKind::Backward => {
                backward_loop_cycles = backward_loop_cycles.saturating_add(1);
            }
            TopologyLoopKind::IntraPhase => {
                intra_phase_loop_cycles = intra_phase_loop_cycles.saturating_add(1);
            }
        }
        let entry = grouped_loops
            .entry((cycle.loop_id.clone(), cycle.loop_kind))
            .or_insert((0, 0));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = entry.1.saturating_add(cycle.wall_clock_ms);
    }
    let mut loop_breakdown: Vec<IssueLoopSummary> = grouped_loops
        .into_iter()
        .map(
            |((loop_id, kind), (cycles, wall_clock_ms))| IssueLoopSummary {
                loop_id,
                kind,
                cycles,
                wall_clock_ms,
            },
        )
        .collect();
    loop_breakdown.sort_by(|a, b| {
        loop_summary_rank(&a.loop_id)
            .cmp(&loop_summary_rank(&b.loop_id))
            .then_with(|| a.loop_id.cmp(&b.loop_id))
    });

    // 3. Build post-claim loop overlays for stage-visit & transition tagging.
    let overlay_floor_ms = pre_claim_limit_ms.unwrap_or(i64::MIN);
    let overlays = build_post_claim_loop_overlays(&loop_cycles, overlay_floor_ms, window_end_ms);

    // 4. Walk runner events to derive stage/gate/milestone visits and directed transitions.
    let mut stage_executions: Vec<WorkflowStageExecutionRecord> = Vec::new();
    let mut transitions: Vec<WorkflowTransitionItem> = Vec::new();
    let mut observed_ordinals: BTreeMap<String, u32> = BTreeMap::new();
    let mut next_observed_ordinal: u32 = 10;

    let mut current_visit: Option<OpenStageVisit> = None;
    let mut last_node_id: Option<String> = None;
    let mut last_node_ms: Option<i64> = None;
    let mut claim_recorded = false;
    let mut merge_recorded = false;
    let mut finding_filing_recorded = false;

    // Optional model hints from `security_review.started`.
    let mut security_scan_model: Option<String> = None;
    let mut security_verify_model: Option<String> = None;

    let mut register_observed = |node_id: &str, ordinals: &mut BTreeMap<String, u32>| {
        if !ordinals.contains_key(node_id) {
            ordinals.insert(node_id.to_string(), next_observed_ordinal);
            next_observed_ordinal = next_observed_ordinal.saturating_add(10);
        }
    };

    let emit_transition = |transitions: &mut Vec<WorkflowTransitionItem>,
                           ordinals: &BTreeMap<String, u32>,
                           from_node: &str,
                           to_node: &str,
                           occurred_ms: i64,
                           agent: Option<String>,
                           model: Option<String>| {
        let (edge_kind, loop_id, loop_cycle) = classify_transition_edge(
            descriptor.as_ref(),
            ordinals,
            from_node,
            to_node,
            occurred_ms,
            &overlays,
            &loop_cycles,
        );
        transitions.push(WorkflowTransitionItem {
            transition_index: 0,
            from_node: from_node.to_string(),
            to_node: to_node.to_string(),
            edge_kind,
            loop_id,
            loop_cycle,
            agent,
            model,
            occurred_at: ms_to_dt(occurred_ms),
        });
    };

    let ensure_merge_milestone = |current_visit: &mut Option<OpenStageVisit>,
                                  last_node_id: &mut Option<String>,
                                  last_node_ms: &mut Option<i64>,
                                  merge_recorded: &mut bool,
                                  stage_executions: &mut Vec<WorkflowStageExecutionRecord>,
                                  transitions: &mut Vec<WorkflowTransitionItem>,
                                  ordinals: &BTreeMap<String, u32>,
                                  at_ms: i64,
                                  agent: Option<String>| {
        if *merge_recorded {
            return;
        }
        let mut closed_merge_visit = false;
        if let Some(prev) = current_visit.take() {
            closed_merge_visit = prev.node_id == "merge";
            let close_at = if prev.is_post_merge {
                prev.last_event_ms
            } else {
                at_ms
            };
            stage_executions.push(finalize_open_visit(
                prev,
                close_at,
                pre_claim_limit_ms,
                &overlays,
            ));
        }
        if let Some(prev_node) = last_node_id.as_deref()
            && prev_node != "merge"
        {
            emit_transition(
                transitions,
                ordinals,
                prev_node,
                "merge",
                at_ms,
                agent.clone(),
                None,
            );
        }
        if !closed_merge_visit {
            stage_executions.push(record_milestone_visit(
                "merge",
                at_ms,
                agent,
                pre_claim_limit_ms,
                &overlays,
            ));
        }
        *last_node_id = Some("merge".to_string());
        *last_node_ms = Some(last_node_ms.map_or(at_ms, |prev| prev.max(at_ms)));
        *merge_recorded = true;
    };

    for prep in &prepared_events {
        let ev = prep.ev;
        let ev_ms = ev.ts.timestamp_millis();
        let ev_agent = non_empty_str(&ev.agent);
        let ev_model = non_empty_field(ev, "model");

        if is_security_review {
            match ev.event.as_str() {
                SECURITY_REVIEW_STARTED => {
                    security_scan_model = non_empty_field(ev, "scan_model");
                    security_verify_model = non_empty_field(ev, "verify_model");
                    continue;
                }
                SECURITY_REVIEW_SCAN_COMPLETED | SECURITY_REVIEW_VERIFY_COMPLETED => {
                    let target_node = if ev.event == SECURITY_REVIEW_SCAN_COMPLETED {
                        "security_scan"
                    } else {
                        "security_verify"
                    };
                    let fallback_model = if target_node == "security_scan" {
                        security_scan_model.clone()
                    } else {
                        security_verify_model.clone()
                    };
                    let start_ms = event_start_ms(ev);
                    let active_iv = Interval::new(start_ms, ev_ms);
                    let credits = event_ai_credits(ev);

                    register_observed(target_node, &mut observed_ordinals);
                    if current_visit
                        .as_ref()
                        .is_none_or(|v| v.node_id != target_node)
                    {
                        if let Some(prev) = current_visit.take() {
                            stage_executions
                                .push(finalize_open_visit(prev, start_ms, None, &overlays));
                        }
                        if let Some(prev_node) = last_node_id.as_deref()
                            && prev_node != target_node
                        {
                            emit_transition(
                                &mut transitions,
                                &observed_ordinals,
                                prev_node,
                                target_node,
                                start_ms,
                                ev_agent.clone(),
                                fallback_model.clone(),
                            );
                        }
                        current_visit = Some(OpenStageVisit {
                            node_id: target_node.to_string(),
                            stage: StageId::new(target_node).ok(),
                            owning_write_stage: None,
                            agent: ev_agent,
                            model: fallback_model,
                            started_ms: start_ms,
                            last_event_ms: ev_ms,
                            active_intervals: active_iv.into_iter().collect(),
                            ai_credits: credits,
                            has_copilot_completed: false,
                            had_failed_gate: false,
                            retry_transition_emitted: false,
                            is_post_merge: false,
                        });
                        last_node_id = Some(target_node.to_string());
                    } else if let Some(cur) = &mut current_visit {
                        cur.started_ms = cur.started_ms.min(start_ms);
                        cur.last_event_ms = cur.last_event_ms.max(ev_ms);
                        if !cur.has_copilot_completed {
                            if let Some(iv) = active_iv {
                                cur.active_intervals.push(iv);
                            }
                            cur.ai_credits += credits;
                        }
                        if cur.model.is_none() {
                            cur.model = fallback_model;
                        }
                    }
                    continue;
                }
                SECURITY_REVIEW_FINDING_FILED
                | SECURITY_REVIEW_FINDING_DEDUPLICATED
                | SECURITY_REVIEW_FINDING_RATE_LIMITED
                | SECURITY_REVIEW_FILING_BLOCKED => {
                    if !finding_filing_recorded {
                        if let Some(prev) = current_visit.take() {
                            stage_executions
                                .push(finalize_open_visit(prev, ev_ms, None, &overlays));
                        }
                        if let Some(prev_node) = last_node_id.as_deref()
                            && prev_node != "finding_filing"
                        {
                            emit_transition(
                                &mut transitions,
                                &observed_ordinals,
                                prev_node,
                                "finding_filing",
                                ev_ms,
                                ev_agent.clone(),
                                None,
                            );
                        }
                        stage_executions.push(record_milestone_visit(
                            "finding_filing",
                            ev_ms,
                            ev_agent,
                            None,
                            &overlays,
                        ));
                        last_node_id = Some("finding_filing".to_string());
                        finding_filing_recorded = true;
                    }
                    continue;
                }
                SECURITY_REVIEW_COMPLETED | SECURITY_REVIEW_FAILED => {
                    let filed_count = ev
                        .fields
                        .get("filed_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if ev.event == SECURITY_REVIEW_COMPLETED
                        && filed_count > 0
                        && !finding_filing_recorded
                    {
                        if let Some(prev) = current_visit.take() {
                            stage_executions
                                .push(finalize_open_visit(prev, ev_ms, None, &overlays));
                        }
                        if let Some(prev_node) = last_node_id.as_deref()
                            && prev_node != "finding_filing"
                        {
                            emit_transition(
                                &mut transitions,
                                &observed_ordinals,
                                prev_node,
                                "finding_filing",
                                ev_ms,
                                ev_agent.clone(),
                                None,
                            );
                        }
                        stage_executions.push(record_milestone_visit(
                            "finding_filing",
                            ev_ms,
                            ev_agent,
                            None,
                            &overlays,
                        ));
                        last_node_id = Some("finding_filing".to_string());
                        finding_filing_recorded = true;
                    } else if let Some(prev) = current_visit.take() {
                        stage_executions.push(finalize_open_visit(prev, ev_ms, None, &overlays));
                    }
                    continue;
                }
                _ => {}
            }
        }

        match ev.event.as_str() {
            events::WORK_CLAIMED if is_feature_delivery => {
                if is_pr_review_claim(ev) {
                    let queue_wait = peer_review_claim_wait_ms(ev).unwrap_or(0);
                    if queue_wait > 0 {
                        let q_start =
                            ev_ms.saturating_sub(i64::try_from(queue_wait).unwrap_or(i64::MAX));
                        if let Some(prev) = current_visit.take() {
                            let close_at = q_start.max(prev.started_ms);
                            stage_executions.push(finalize_open_visit(
                                prev,
                                close_at,
                                pre_claim_limit_ms,
                                &overlays,
                            ));
                        }
                        if let Some(prev_node) = last_node_id.as_deref()
                            && prev_node != "review_queue"
                        {
                            emit_transition(
                                &mut transitions,
                                &observed_ordinals,
                                prev_node,
                                "review_queue",
                                q_start,
                                ev_agent.clone(),
                                None,
                            );
                        }
                        emit_transition(
                            &mut transitions,
                            &observed_ordinals,
                            "review_queue",
                            "review",
                            ev_ms,
                            ev_agent.clone(),
                            None,
                        );
                    } else {
                        if let Some(prev) = current_visit.take() {
                            stage_executions.push(finalize_open_visit(
                                prev,
                                ev_ms,
                                pre_claim_limit_ms,
                                &overlays,
                            ));
                        }
                        if let Some(prev_node) = last_node_id.as_deref()
                            && prev_node != "review"
                        {
                            emit_transition(
                                &mut transitions,
                                &observed_ordinals,
                                prev_node,
                                "review",
                                ev_ms,
                                ev_agent.clone(),
                                None,
                            );
                        }
                    }
                    current_visit = Some(OpenStageVisit {
                        node_id: "review".to_string(),
                        stage: Some(StageId::from(Stage::Review)),
                        owning_write_stage: None,
                        agent: ev_agent,
                        model: None,
                        started_ms: ev_ms,
                        last_event_ms: ev_ms,
                        active_intervals: Vec::new(),
                        ai_credits: 0.0,
                        has_copilot_completed: false,
                        had_failed_gate: false,
                        retry_transition_emitted: false,
                        is_post_merge: false,
                    });
                    last_node_id = Some("review".to_string());
                    last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
                } else if !claim_recorded {
                    claim_recorded = true;
                    stage_executions.push(record_milestone_visit(
                        "claim",
                        ev_ms,
                        ev_agent,
                        pre_claim_limit_ms,
                        &overlays,
                    ));
                    last_node_id = Some("claim".to_string());
                    last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
                }
            }
            events::STAGE_TRANSITION => {
                // Pre-push local-gate repair (`stage.transition(to = "ci_fix")` after
                // `local_fix_attempts`) stays inside the active `local_checks` visit for
                // the originating write stage instead of transitioning to remote `ci_fix`.
                if is_feature_delivery && let Some(origin) = prep.local_repair_origin.as_deref() {
                    if let Some(cur) = &mut current_visit
                        && cur.node_id == "local_checks"
                        && cur.owning_write_stage.as_deref() == Some(origin)
                    {
                        cur.had_failed_gate = true;
                        cur.last_event_ms = cur.last_event_ms.max(ev_ms);
                        continue;
                    }
                    if let Some(prev) = current_visit.take() {
                        stage_executions.push(finalize_open_visit(
                            prev,
                            ev_ms,
                            pre_claim_limit_ms,
                            &overlays,
                        ));
                    }
                    if let Some(prev_node) = last_node_id.as_deref()
                        && prev_node != "local_checks"
                    {
                        emit_transition(
                            &mut transitions,
                            &observed_ordinals,
                            prev_node,
                            "local_checks",
                            ev_ms,
                            ev_agent.clone(),
                            None,
                        );
                    }
                    current_visit = Some(OpenStageVisit {
                        node_id: "local_checks".to_string(),
                        stage: StageId::new(origin).ok(),
                        owning_write_stage: Some(origin.to_string()),
                        agent: ev_agent,
                        model: None,
                        started_ms: ev_ms,
                        last_event_ms: ev_ms,
                        active_intervals: Vec::new(),
                        ai_credits: 0.0,
                        has_copilot_completed: false,
                        had_failed_gate: true,
                        retry_transition_emitted: false,
                        is_post_merge: false,
                    });
                    last_node_id = Some("local_checks".to_string());
                    last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
                    continue;
                }

                let Some(to) = ev.fields.get("to").and_then(Value::as_str) else {
                    continue;
                };
                let explicit_from = ev.fields.get("from").and_then(Value::as_str);
                register_observed(to, &mut observed_ordinals);
                if let Some(f) = explicit_from {
                    register_observed(f, &mut observed_ordinals);
                }

                let is_post_merge = is_feature_delivery
                    && (to == "followup" || terminal_ms.is_some_and(|t| ev_ms > t));
                if is_post_merge && let Some(m_ms) = merged_ms {
                    ensure_merge_milestone(
                        &mut current_visit,
                        &mut last_node_id,
                        &mut last_node_ms,
                        &mut merge_recorded,
                        &mut stage_executions,
                        &mut transitions,
                        &observed_ordinals,
                        m_ms,
                        ev_agent.clone(),
                    );
                }

                // Avoid spurious self-loop when already inside `to` without an explicit `from == to`.
                if current_visit.as_ref().is_some_and(|v| v.node_id == to)
                    && explicit_from != Some(to)
                {
                    if let Some(cur) = &mut current_visit {
                        if cur.agent.is_none() {
                            cur.agent = ev_agent;
                        }
                        cur.last_event_ms = cur.last_event_ms.max(ev_ms);
                    }
                    continue;
                }

                if let Some(prev) = current_visit.take() {
                    let close_at = if !prev.is_post_merge && is_post_merge {
                        terminal_ms.unwrap_or(ev_ms)
                    } else {
                        ev_ms
                    };
                    stage_executions.push(finalize_open_visit(
                        prev,
                        close_at,
                        pre_claim_limit_ms,
                        &overlays,
                    ));
                }

                let from_node = if explicit_from == Some(to) && last_node_id.as_deref() == Some(to)
                {
                    Some(to.to_string())
                } else {
                    last_node_id
                        .clone()
                        .or_else(|| explicit_from.map(str::to_string))
                };
                if let Some(from) = from_node
                    && (from != to || explicit_from == Some(to))
                {
                    emit_transition(
                        &mut transitions,
                        &observed_ordinals,
                        &from,
                        to,
                        ev_ms,
                        ev_agent.clone(),
                        ev_model.clone(),
                    );
                }

                if to == "finding_filing" && is_security_review {
                    stage_executions.push(record_milestone_visit(
                        "finding_filing",
                        ev_ms,
                        ev_agent,
                        None,
                        &overlays,
                    ));
                    finding_filing_recorded = true;
                    last_node_id = Some("finding_filing".to_string());
                } else {
                    let default_model = if is_security_review {
                        match to {
                            "security_scan" => security_scan_model.clone(),
                            "security_verify" => security_verify_model.clone(),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    current_visit = Some(OpenStageVisit {
                        node_id: to.to_string(),
                        stage: StageId::new(to).ok(),
                        owning_write_stage: is_write_stage(to).then(|| to.to_string()),
                        agent: ev_agent,
                        model: ev_model.or(default_model),
                        started_ms: ev_ms,
                        last_event_ms: ev_ms,
                        active_intervals: Vec::new(),
                        ai_credits: 0.0,
                        has_copilot_completed: false,
                        had_failed_gate: false,
                        retry_transition_emitted: false,
                        is_post_merge,
                    });
                    last_node_id = Some(to.to_string());
                    last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
                }
            }
            events::COPILOT_COMPLETED => {
                let start_ms = event_start_ms(ev);
                let active_iv = Interval::new(start_ms, ev_ms);
                let credits = event_ai_credits(ev);
                let stage_str = prep
                    .local_repair_origin
                    .as_deref()
                    .or_else(|| ev.stage.as_ref().map(StageId::as_str));

                if let Some(s) = stage_str {
                    register_observed(s, &mut observed_ordinals);
                }

                // Corrective copilot execution during a `local_checks` retry stays inside the
                // active `local_checks` visit for the same write stage so the topology graph
                // preserves the `local_checks -> local_checks` intra-phase self-loop.
                if is_feature_delivery
                    && let Some(cur) = &mut current_visit
                    && cur.node_id == "local_checks"
                    && cur.owning_write_stage.as_deref() == stage_str
                    && cur.had_failed_gate
                {
                    if !cur.retry_transition_emitted {
                        emit_transition(
                            &mut transitions,
                            &observed_ordinals,
                            "local_checks",
                            "local_checks",
                            start_ms,
                            ev_agent.clone(),
                            ev_model.clone(),
                        );
                        cur.retry_transition_emitted = true;
                    }
                    if let Some(iv) = active_iv {
                        cur.active_intervals.push(iv);
                    }
                    cur.started_ms = cur.started_ms.min(start_ms);
                    cur.last_event_ms = cur.last_event_ms.max(ev_ms);
                    cur.ai_credits += credits;
                    if cur.agent.is_none() {
                        cur.agent = ev_agent;
                    }
                    if cur.model.is_none() {
                        cur.model = ev_model;
                    }
                    last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
                    continue;
                }

                if let Some(s) = stage_str {
                    let is_post_merge = is_feature_delivery
                        && (s == "followup" || terminal_ms.is_some_and(|t| start_ms >= t));
                    if is_post_merge && let Some(m_ms) = merged_ms {
                        ensure_merge_milestone(
                            &mut current_visit,
                            &mut last_node_id,
                            &mut last_node_ms,
                            &mut merge_recorded,
                            &mut stage_executions,
                            &mut transitions,
                            &observed_ordinals,
                            m_ms,
                            ev_agent.clone(),
                        );
                    }

                    if current_visit.as_ref().is_none_or(|v| v.node_id != s) {
                        if let Some(prev) = current_visit.take() {
                            let close_at = if !prev.is_post_merge && is_post_merge {
                                terminal_ms.unwrap_or(start_ms)
                            } else {
                                start_ms
                            };
                            stage_executions.push(finalize_open_visit(
                                prev,
                                close_at,
                                pre_claim_limit_ms,
                                &overlays,
                            ));
                        }
                        if let Some(prev_node) = last_node_id.as_deref()
                            && prev_node != s
                        {
                            emit_transition(
                                &mut transitions,
                                &observed_ordinals,
                                prev_node,
                                s,
                                start_ms,
                                ev_agent.clone(),
                                ev_model.clone(),
                            );
                        }
                        current_visit = Some(OpenStageVisit {
                            node_id: s.to_string(),
                            stage: StageId::new(s).ok().or_else(|| ev.stage.clone()),
                            owning_write_stage: is_write_stage(s).then(|| s.to_string()),
                            agent: ev_agent.clone(),
                            model: ev_model.clone(),
                            started_ms: start_ms,
                            last_event_ms: ev_ms,
                            active_intervals: Vec::new(),
                            ai_credits: 0.0,
                            has_copilot_completed: false,
                            had_failed_gate: false,
                            retry_transition_emitted: false,
                            is_post_merge,
                        });
                        last_node_id = Some(s.to_string());
                    }

                    if let Some(cur) = &mut current_visit {
                        if let Some(iv) = active_iv {
                            cur.active_intervals.push(iv);
                        }
                        cur.started_ms = cur.started_ms.min(start_ms);
                        cur.last_event_ms = cur.last_event_ms.max(ev_ms);
                        cur.ai_credits += credits;
                        cur.has_copilot_completed = true;
                        if cur.agent.is_none() {
                            cur.agent = ev_agent;
                        }
                        if cur.model.is_none() {
                            cur.model = ev_model;
                        }
                    }
                    last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
                } else if let Some(cur) = &mut current_visit {
                    if let Some(iv) = active_iv {
                        cur.active_intervals.push(iv);
                    }
                    cur.started_ms = cur.started_ms.min(start_ms);
                    cur.last_event_ms = cur.last_event_ms.max(ev_ms);
                    cur.ai_credits += credits;
                    cur.has_copilot_completed = true;
                    if cur.model.is_none() {
                        cur.model = ev_model;
                    }
                    last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
                }
            }
            events::STAGE_COMPLETED => {
                let Some(raw_iv) = extract_stage_completed_interval(ev) else {
                    continue;
                };
                let stage_str = prep
                    .local_repair_origin
                    .as_deref()
                    .or_else(|| ev.stage.as_ref().map(StageId::as_str));
                let is_post_merge = is_feature_delivery
                    && merged_ms.is_some()
                    && (stage_str == Some("followup")
                        || (stage_str.is_none()
                            && current_visit.as_ref().is_some_and(|v| v.is_post_merge)
                            && terminal_ms.is_none_or(|t| raw_iv.start_ms >= t)));
                let active_iv = if is_post_merge {
                    raw_iv
                } else {
                    let floor = if is_feature_delivery {
                        claim_floor_ms.unwrap_or(i64::MIN)
                    } else {
                        i64::MIN
                    };
                    let Some(clamped) = raw_iv.clamp(floor, loop_active_ceil) else {
                        continue;
                    };
                    clamped
                };
                let start_ms = active_iv.start_ms;
                let end_ms = active_iv.end_ms;

                if let Some(s) = stage_str {
                    register_observed(s, &mut observed_ordinals);
                }

                // Orchestration steps belonging to the active `local_checks` visit for the same
                // write stage (failed-gate repairs and post-gate push/PR-open steps) remain inside
                // `local_checks` without emitting a spurious backward edge or a premature retry
                // self-loop before corrective Copilot execution or a subsequent runner gate.
                if is_feature_delivery
                    && !is_post_merge
                    && let Some(cur) = &mut current_visit
                    && cur.node_id == "local_checks"
                    && cur.owning_write_stage.as_deref() == stage_str
                {
                    cur.active_intervals.push(active_iv);
                    cur.started_ms = cur.started_ms.min(start_ms);
                    cur.last_event_ms = cur.last_event_ms.max(end_ms);
                    if cur.agent.is_none() {
                        cur.agent = ev_agent;
                    }
                    last_node_ms = Some(last_node_ms.map_or(end_ms, |prev| prev.max(end_ms)));
                    continue;
                }

                if let Some(s) = stage_str {
                    if is_post_merge && let Some(m_ms) = merged_ms {
                        ensure_merge_milestone(
                            &mut current_visit,
                            &mut last_node_id,
                            &mut last_node_ms,
                            &mut merge_recorded,
                            &mut stage_executions,
                            &mut transitions,
                            &observed_ordinals,
                            m_ms,
                            ev_agent.clone(),
                        );
                    }

                    if current_visit.as_ref().is_none_or(|v| v.node_id != s) {
                        if let Some(prev) = current_visit.take() {
                            let close_at = if !prev.is_post_merge && is_post_merge {
                                terminal_ms.unwrap_or(start_ms)
                            } else {
                                start_ms
                            };
                            stage_executions.push(finalize_open_visit(
                                prev,
                                close_at,
                                pre_claim_limit_ms,
                                &overlays,
                            ));
                        }
                        if let Some(prev_node) = last_node_id.as_deref()
                            && prev_node != s
                        {
                            emit_transition(
                                &mut transitions,
                                &observed_ordinals,
                                prev_node,
                                s,
                                start_ms,
                                ev_agent.clone(),
                                None,
                            );
                        }
                        current_visit = Some(OpenStageVisit {
                            node_id: s.to_string(),
                            stage: StageId::new(s).ok().or_else(|| ev.stage.clone()),
                            owning_write_stage: is_write_stage(s).then(|| s.to_string()),
                            agent: ev_agent.clone(),
                            model: None,
                            started_ms: start_ms,
                            last_event_ms: end_ms,
                            active_intervals: Vec::new(),
                            ai_credits: 0.0,
                            has_copilot_completed: false,
                            had_failed_gate: false,
                            retry_transition_emitted: false,
                            is_post_merge,
                        });
                        last_node_id = Some(s.to_string());
                    }

                    if let Some(cur) = &mut current_visit {
                        cur.active_intervals.push(active_iv);
                        cur.started_ms = cur.started_ms.min(start_ms);
                        cur.last_event_ms = cur.last_event_ms.max(end_ms);
                        if cur.agent.is_none() {
                            cur.agent = ev_agent;
                        }
                    }
                    last_node_ms = Some(last_node_ms.map_or(end_ms, |prev| prev.max(end_ms)));
                } else if let Some(cur) = &mut current_visit {
                    cur.active_intervals.push(active_iv);
                    cur.started_ms = cur.started_ms.min(start_ms);
                    cur.last_event_ms = cur.last_event_ms.max(end_ms);
                    if cur.agent.is_none() {
                        cur.agent = ev_agent;
                    }
                    last_node_ms = Some(last_node_ms.map_or(end_ms, |prev| prev.max(end_ms)));
                }
            }
            events::COMMAND_COMPLETED => {
                let source = ev
                    .fields
                    .get(event_fields::SOURCE)
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !is_active_command_source(source) {
                    continue;
                }
                let start_ms = event_start_ms(ev);
                let active_iv = Interval::new(start_ms, ev_ms);
                let failed_gate = is_failed_runner_gate(ev);
                let effective_stage = prep
                    .local_repair_origin
                    .as_deref()
                    .or_else(|| ev.stage.as_ref().map(StageId::as_str));

                if is_feature_delivery {
                    let is_post_merge = terminal_ms.is_some_and(|t| start_ms >= t)
                        || effective_stage == Some("followup");
                    if is_post_merge {
                        if let Some(cur) = &mut current_visit {
                            if let Some(iv) = active_iv {
                                cur.active_intervals.push(iv);
                            }
                            cur.last_event_ms = cur.last_event_ms.max(ev_ms);
                        }
                        continue;
                    }

                    let owning_write = effective_stage
                        .filter(|s| is_write_stage(s))
                        .map(str::to_string)
                        .or_else(|| {
                            current_visit
                                .as_ref()
                                .and_then(|v| v.owning_write_stage.clone())
                        });

                    if let Some(cur) = &mut current_visit
                        && cur.node_id == "local_checks"
                        && (owning_write.is_none() || cur.owning_write_stage == owning_write)
                    {
                        if cur.had_failed_gate
                            && !cur.retry_transition_emitted
                            && source == "runner_gate"
                        {
                            emit_transition(
                                &mut transitions,
                                &observed_ordinals,
                                "local_checks",
                                "local_checks",
                                start_ms,
                                ev_agent.clone(),
                                cur.model.clone(),
                            );
                        }
                        if let Some(iv) = active_iv {
                            cur.active_intervals.push(iv);
                        }
                        cur.started_ms = cur.started_ms.min(start_ms);
                        cur.last_event_ms = cur.last_event_ms.max(ev_ms);
                        if failed_gate {
                            cur.had_failed_gate = true;
                            cur.retry_transition_emitted = false;
                        } else if source == "runner_gate" {
                            cur.had_failed_gate = false;
                            cur.retry_transition_emitted = false;
                        }
                        last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
                    } else {
                        if let Some(prev) = current_visit.take() {
                            stage_executions.push(finalize_open_visit(
                                prev,
                                start_ms,
                                pre_claim_limit_ms,
                                &overlays,
                            ));
                        }
                        if let Some(prev_node) = last_node_id.as_deref()
                            && prev_node != "local_checks"
                        {
                            emit_transition(
                                &mut transitions,
                                &observed_ordinals,
                                prev_node,
                                "local_checks",
                                start_ms,
                                ev_agent.clone(),
                                None,
                            );
                        }
                        current_visit = Some(OpenStageVisit {
                            node_id: "local_checks".to_string(),
                            stage: effective_stage
                                .and_then(|s| StageId::new(s).ok())
                                .or_else(|| ev.stage.clone()),
                            owning_write_stage: owning_write,
                            agent: ev_agent,
                            model: None,
                            started_ms: start_ms,
                            last_event_ms: ev_ms,
                            active_intervals: active_iv.into_iter().collect(),
                            ai_credits: 0.0,
                            has_copilot_completed: false,
                            had_failed_gate: failed_gate,
                            retry_transition_emitted: false,
                            is_post_merge: false,
                        });
                        last_node_id = Some("local_checks".to_string());
                        last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
                    }
                } else if let Some(cur) = &mut current_visit {
                    if let Some(iv) = active_iv {
                        cur.active_intervals.push(iv);
                    }
                    cur.started_ms = cur.started_ms.min(start_ms);
                    cur.last_event_ms = cur.last_event_ms.max(ev_ms);
                    last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
                }
            }
            events::PR_OPENED if is_feature_delivery => {
                if let Some(prev) = current_visit.take() {
                    stage_executions.push(finalize_open_visit(
                        prev,
                        ev_ms,
                        pre_claim_limit_ms,
                        &overlays,
                    ));
                }
                if let Some(prev_node) = last_node_id.as_deref()
                    && prev_node != "remote_ci"
                {
                    emit_transition(
                        &mut transitions,
                        &observed_ordinals,
                        prev_node,
                        "remote_ci",
                        ev_ms,
                        ev_agent,
                        None,
                    );
                }
                last_node_id = Some("remote_ci".to_string());
                last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
            }
            events::CI_RUN_COMPLETED if is_feature_delivery => {
                if is_main_baseline_ci(ev) {
                    continue;
                }
                let ci_win = extract_ci_window(ev);
                // Ignore overlapping/stale CI runs from an earlier commit that began before
                // the current active visit or finished at or before an already-reached node,
                // while preserving advancing same-SHA reruns (e.g. Stage 5 transient-flake
                // reruns whose `earliest_start` reflects an earlier passing check).
                if let (Some(cur), Some(win)) = (&current_visit, ci_win)
                    && win.start_ms < cur.started_ms
                    && !(prep.is_advancing_same_sha_rerun && win.end_ms > cur.last_event_ms)
                {
                    continue;
                }
                if current_visit.is_none()
                    && let (Some(node_ms), Some(win)) = (last_node_ms, ci_win)
                    && win.end_ms <= node_ms
                {
                    continue;
                }
                let ci_start = ci_win.map_or(ev_ms, |win| win.start_ms);
                let ci_end = ci_win.map_or(ev_ms, |win| win.end_ms);
                let transition_ms = if let Some(prev) = current_visit.take() {
                    let close_at = if ci_start < prev.started_ms && prep.is_advancing_same_sha_rerun
                    {
                        prev.last_event_ms.min(ci_end)
                    } else {
                        ci_start.max(prev.started_ms)
                    };
                    stage_executions.push(finalize_open_visit(
                        prev,
                        close_at,
                        pre_claim_limit_ms,
                        &overlays,
                    ));
                    close_at
                } else if prep.is_advancing_same_sha_rerun {
                    last_node_ms
                        .map_or(ci_start, |ms| ci_start.max(ms))
                        .min(ci_end)
                } else {
                    ci_start
                };
                if let Some(prev_node) = last_node_id.as_deref()
                    && prev_node != "remote_ci"
                {
                    emit_transition(
                        &mut transitions,
                        &observed_ordinals,
                        prev_node,
                        "remote_ci",
                        transition_ms,
                        ev_agent,
                        None,
                    );
                }
                last_node_id = Some("remote_ci".to_string());
                last_node_ms = Some(last_node_ms.map_or(ci_end, |prev| prev.max(ci_end)));
            }
            events::REVIEW_SUBMITTED if is_feature_delivery => {
                if current_visit.as_ref().is_none_or(|v| v.node_id != "review") {
                    if let Some(prev) = current_visit.take() {
                        stage_executions.push(finalize_open_visit(
                            prev,
                            ev_ms,
                            pre_claim_limit_ms,
                            &overlays,
                        ));
                    }
                    if let Some(prev_node) = last_node_id.as_deref()
                        && prev_node != "review"
                    {
                        emit_transition(
                            &mut transitions,
                            &observed_ordinals,
                            prev_node,
                            "review",
                            ev_ms,
                            ev_agent.clone(),
                            ev_model.clone(),
                        );
                    }
                    last_node_id = Some("review".to_string());
                } else if let Some(prev) = current_visit.take() {
                    stage_executions.push(finalize_open_visit(
                        prev,
                        ev_ms,
                        pre_claim_limit_ms,
                        &overlays,
                    ));
                }
                last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
            }
            events::PR_HANDOFF_HUMAN_MERGE | events::ESCALATION_TRIGGERED
                if is_feature_delivery =>
            {
                if let Some(prev) = current_visit.take() {
                    stage_executions.push(finalize_open_visit(
                        prev,
                        ev_ms,
                        pre_claim_limit_ms,
                        &overlays,
                    ));
                }
                if let Some(prev_node) = last_node_id.as_deref()
                    && prev_node != "human_gate"
                {
                    emit_transition(
                        &mut transitions,
                        &observed_ordinals,
                        prev_node,
                        "human_gate",
                        ev_ms,
                        ev_agent,
                        None,
                    );
                }
                last_node_id = Some("human_gate".to_string());
                last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
            }
            events::PR_MERGED | events::PR_MERGED_RECONCILED if is_feature_delivery => {
                ensure_merge_milestone(
                    &mut current_visit,
                    &mut last_node_id,
                    &mut last_node_ms,
                    &mut merge_recorded,
                    &mut stage_executions,
                    &mut transitions,
                    &observed_ordinals,
                    ev_ms,
                    ev_agent,
                );
            }
            events::ISSUE_COMPLETED | events::ISSUE_COMPLETED_RECONCILED if is_feature_delivery => {
                if let Some(prev) = current_visit.take() {
                    stage_executions.push(finalize_open_visit(
                        prev,
                        ev_ms,
                        pre_claim_limit_ms,
                        &overlays,
                    ));
                }
                last_node_ms = Some(last_node_ms.map_or(ev_ms, |prev| prev.max(ev_ms)));
            }
            _ => {}
        }
    }

    // Reconciled GitHub merge milestone when no `pr.merged` runner event was captured.
    if is_feature_delivery
        && let Some(m_ms) = merged_ms
        && !merge_recorded
    {
        ensure_merge_milestone(
            &mut current_visit,
            &mut last_node_id,
            &mut last_node_ms,
            &mut merge_recorded,
            &mut stage_executions,
            &mut transitions,
            &observed_ordinals,
            m_ms,
            None,
        );
    }

    // Close any still-open stage visit cleanly.
    if let Some(prev) = current_visit.take() {
        let close_at = if prev.is_post_merge {
            prev.last_event_ms
        } else {
            window_end_ms
        };
        stage_executions.push(finalize_open_visit(
            prev,
            close_at,
            pre_claim_limit_ms,
            &overlays,
        ));
    }

    // 5. Append non-overlapping wait-node visits (`remote_ci`, `review_queue`, `human_gate`)
    //    with `active_duration_ms == 0` per ADR 0017 §2.
    if is_feature_delivery {
        let mut raw_wait_spans: Vec<(PhaseBucket, Interval, Option<StageId>)> = Vec::new();
        for &iv in &waits.ci {
            raw_wait_spans.push((PhaseBucket::RemoteCiWait, iv, None));
        }
        for &iv in &waits.review_queue {
            raw_wait_spans.push((PhaseBucket::PeerReviewQueueWait, iv, None));
        }
        for &iv in &waits.human {
            raw_wait_spans.push((PhaseBucket::HumanWait, iv, None));
        }
        let split_waits = split_spans_with_pass_kind(
            raw_wait_spans,
            pre_claim_limit_ms.unwrap_or(i64::MIN),
            window_end_ms,
            &loop_cycles,
        );
        for span in split_waits {
            let node_id = match span.bucket {
                PhaseBucket::RemoteCiWait => "remote_ci",
                PhaseBucket::PeerReviewQueueWait => "review_queue",
                PhaseBucket::HumanWait => "human_gate",
                _ => continue,
            };
            stage_executions.push(WorkflowStageExecutionRecord {
                visit_index: 0,
                node_id: node_id.to_string(),
                stage: None,
                agent: None,
                model: None,
                pass_kind: span.pass_kind.unwrap_or(SpanPassKind::FirstPass),
                loop_id: span.loop_id,
                loop_cycle: span.loop_cycle,
                started_at: span.start_at,
                ended_at: span.end_at,
                wall_clock_ms: span.duration_ms,
                active_duration_ms: 0,
                ai_credits: 0.0,
            });
        }
    }

    // 6. Deterministic sort and sequential 0-based index assignment.
    stage_executions.sort_by(|a, b| {
        a.started_at
            .cmp(&b.started_at)
            .then_with(|| a.ended_at.cmp(&b.ended_at))
            .then_with(|| a.node_id.cmp(&b.node_id))
    });
    for (idx, rec) in stage_executions.iter_mut().enumerate() {
        rec.visit_index = u32::try_from(idx).unwrap_or(u32::MAX);
    }

    transitions.sort_by_key(|t| t.occurred_at);
    for (idx, tr) in transitions.iter_mut().enumerate() {
        tr.transition_index = u32::try_from(idx).unwrap_or(u32::MAX);
    }

    AttributedUnitDetails {
        stage_executions,
        transitions,
        loop_cycles,
        loop_breakdown,
        backward_loop_cycles,
        intra_phase_loop_cycles,
    }
}

/// Pure, deterministic workflow-unit attribution engine supporting both `issue`
/// (`feature_delivery`) and `workflow_run` (`security_review` / custom) units (ADR 0017 §2).
///
/// Derives per-node `wall_clock_ms` and `active_duration_ms`, directed node-to-node transitions
/// (linking `stage.transition.from == null` to the most recent prior node in the trace), and
/// mutually non-overlapping backward (`review_feedback`, `ci_fix`, `conflict_resolution`) and
/// intra-phase (`local_check_retry`) loop cycles.
#[must_use]
pub fn attribute_workflow_unit(input: &WorkflowUnitAttributionInput) -> UnitTopologyProjection {
    let mut runner_events = input.runner_events.clone();
    runner_events.sort_by_key(|e| e.ts);

    let mut github_events = input.github_events.clone();
    github_events.sort_by(StoredGitHubTimelineEvent::cmp_replay_order);

    let has_runner_telemetry = !runner_events.is_empty();
    let is_feature_delivery = input.workflow.as_str() == DEFAULT_WORKFLOW;
    let is_security_review = input.workflow.as_str() == SECURITY_REVIEW_WORKFLOW;

    let as_of_ms = input.as_of.map(|dt| dt.timestamp_millis());
    let merged_ms = input.merged_at.map(|dt| dt.timestamp_millis());
    let security_terminal_ms = is_security_review
        .then(|| {
            runner_events
                .iter()
                .rev()
                .find(|e| {
                    matches!(
                        e.event.as_str(),
                        SECURITY_REVIEW_COMPLETED | SECURITY_REVIEW_FAILED
                    ) && as_of_ms.is_none_or(|cutoff| e.ts.timestamp_millis() <= cutoff)
                })
                .map(|e| e.ts.timestamp_millis())
        })
        .flatten();
    let terminal_ms = input
        .merged_at
        .or(input.closed_at)
        .map(|dt| dt.timestamp_millis())
        .or(security_terminal_ms);

    let latest_event_ms = runner_events
        .last()
        .map(|e| e.ts.timestamp_millis())
        .into_iter()
        .chain(
            github_events
                .last()
                .map(|e| e.occurred_at.timestamp_millis()),
        )
        .max();

    let Some(window_end_ms) = terminal_ms.or(as_of_ms).or(latest_event_ms) else {
        return UnitTopologyProjection {
            repo: input.repo.clone(),
            workflow: input.workflow.clone(),
            unit_key: input.unit_key.clone(),
            issue_number: input.issue_number,
            has_runner_telemetry,
            stage_executions: Vec::new(),
            transitions: Vec::new(),
            loop_cycles: Vec::new(),
        };
    };

    let first_claimed_ms = if is_feature_delivery {
        runner_events
            .iter()
            .find(|e| e.event == events::WORK_CLAIMED && e.ts.timestamp_millis() <= window_end_ms)
            .map(|e| e.ts.timestamp_millis())
    } else {
        None
    };

    let claim_floor_ms = first_claimed_ms.map(|c| c.min(window_end_ms));
    if let Some(floor) = claim_floor_ms {
        let end_at = input
            .merged_at
            .or(input.closed_at)
            .or(input.as_of)
            .unwrap_or_else(|| ms_to_dt(window_end_ms));
        recover_interrupted_copilot(&mut runner_events, floor, end_at);
    }

    // For `feature_delivery` issues without a `work.claimed` event, treat the entire
    // tracked window up to `window_end_ms` as `PreClaim` (matching `decompose_issue_timeline`)
    // while keeping `claim_floor_ms = None` so observed loop timestamps are not erased.
    let pre_claim_limit_ms =
        is_feature_delivery.then(|| first_claimed_ms.unwrap_or(window_end_ms).min(window_end_ms));

    // When no explicit `needs-triage` removal event is present, leave the wait floor
    // unbounded below (`i64::MIN`) so a first-event Tier 2 review claim preserves its
    // inferred `[claim - queue_wait_ms, claim]` interval (ADR 0017 / #243).
    let wait_floor_ms = if is_feature_delivery {
        let triage_ceiling = pre_claim_limit_ms.unwrap_or(window_end_ms);
        github_events
            .iter()
            .find(|ev| ev.is_issue_triage_removal())
            .map_or(i64::MIN, |ev| {
                ev.occurred_at.timestamp_millis().min(triage_ceiling)
            })
    } else {
        i64::MIN
    };

    // Resolve non-overlapping active and wait intervals using the exact same precedence as
    // `decompose_issue_timeline` (`active > human > review_queue > ci`).
    let mut raw_active: Vec<Interval> = Vec::new();
    let mut raw_ci: Vec<Interval> = Vec::new();
    let mut raw_review_queue: Vec<Interval> = Vec::new();
    let mut raw_human: Vec<Interval> = Vec::new();

    for ev in &runner_events {
        let ev_ms = ev.ts.timestamp_millis();
        if terminal_ms.is_none() && ev_ms > window_end_ms {
            continue;
        }
        match ev.event.as_str() {
            events::COPILOT_COMPLETED => {
                if let Some(iv) = Interval::new(event_start_ms(ev), ev_ms)
                    .and_then(|i| i.clamp(i64::MIN, window_end_ms))
                {
                    raw_active.push(iv);
                }
            }
            events::COMMAND_COMPLETED => {
                let source = ev
                    .fields
                    .get(event_fields::SOURCE)
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if is_active_command_source(source)
                    && let Some(iv) = Interval::new(event_start_ms(ev), ev_ms)
                        .and_then(|i| i.clamp(i64::MIN, window_end_ms))
                {
                    raw_active.push(iv);
                }
            }
            events::STAGE_COMPLETED => {
                let active_floor = pre_claim_limit_ms.unwrap_or(i64::MIN);
                if let Some(iv) = extract_stage_completed_interval(ev)
                    .and_then(|i| i.clamp(active_floor, window_end_ms))
                {
                    raw_active.push(iv);
                }
            }
            events::CI_RUN_COMPLETED if is_feature_delivery => {
                let ci_floor = pre_claim_limit_ms.unwrap_or(i64::MIN);
                if let Some(iv) =
                    extract_ci_interval(ev).and_then(|i| i.clamp(ci_floor, window_end_ms))
                {
                    raw_ci.push(iv);
                }
            }
            events::WORK_CLAIMED if is_feature_delivery && is_pr_review_claim(ev) => {
                if let Some(wait_ms) = peer_review_claim_wait_ms(ev) {
                    let start = ev_ms.saturating_sub(i64::try_from(wait_ms).unwrap_or(i64::MAX));
                    if let Some(iv) = Interval::new(start, ev_ms)
                        .and_then(|i| i.clamp(wait_floor_ms, window_end_ms))
                    {
                        raw_review_queue.push(iv);
                    }
                }
            }
            events::PR_HANDOFF_HUMAN_MERGE if is_feature_delivery => {
                let merge_end = merged_ms.map_or(window_end_ms, |m| m.min(window_end_ms));
                if let Some(iv) = Interval::new(ev_ms, merge_end)
                    .and_then(|i| i.clamp(wait_floor_ms, window_end_ms))
                {
                    raw_human.push(iv);
                }
            }
            _ => {}
        }
    }

    if is_feature_delivery {
        raw_human.extend(collect_human_label_intervals(
            &github_events,
            wait_floor_ms,
            window_end_ms,
        ));
    }

    let active = merge_intervals(raw_active);
    let human = subtract_intervals(&merge_intervals(raw_human), &active);
    let mut claimed = merge_intervals([active.as_slice(), human.as_slice()].concat());
    let review_queue = subtract_intervals(&merge_intervals(raw_review_queue), &claimed);
    claimed = merge_intervals([claimed.as_slice(), review_queue.as_slice()].concat());
    let ci = subtract_intervals(&merge_intervals(raw_ci), &claimed);

    let waits = ResolvedWaitIntervals {
        human,
        review_queue,
        ci,
    };

    let details = attribute_unit_with_waits(
        &input.workflow,
        &runner_events,
        UnitAttributionBounds {
            claim_floor_ms,
            pre_claim_limit_ms,
            merged_ms,
            terminal_ms,
            window_end_ms,
        },
        &waits,
    );

    UnitTopologyProjection {
        repo: input.repo.clone(),
        workflow: input.workflow.clone(),
        unit_key: input.unit_key.clone(),
        issue_number: input.issue_number,
        has_runner_telemetry,
        stage_executions: details.stage_executions,
        transitions: details.transitions,
        loop_cycles: details.loop_cycles,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry_api::{PhaseSpan, TimelinePhaseBreakdown};
    use std::collections::BTreeSet;

    fn assert_descriptor_structural_integrity(descriptor: &TopologyDescriptor) {
        assert_eq!(descriptor.descriptor_version, TOPOLOGY_DESCRIPTOR_VERSION);
        assert_eq!(descriptor.source, TopologyDescriptorSource::BuiltIn);
        assert_ne!(descriptor.display_name.trim(), "");
        assert_ne!(descriptor.description.trim(), "");
        assert_ne!(descriptor.nodes.len(), 0);

        let mut node_ids = BTreeSet::new();
        let mut prev_ordinal: Option<u32> = None;
        for node in &descriptor.nodes {
            assert_ne!(node.id.trim(), "");
            assert_ne!(node.label.trim(), "");
            assert!(
                node_ids.insert(node.id.as_str()),
                "duplicate node id '{}' in workflow '{}'",
                node.id,
                descriptor.workflow_id
            );
            if let Some(prev) = prev_ordinal {
                assert!(
                    node.ordinal > prev,
                    "node '{}' ordinal {} must be strictly monotonic after {}",
                    node.id,
                    node.ordinal,
                    prev
                );
            }
            prev_ordinal = Some(node.ordinal);
        }

        let mut loop_ids = BTreeSet::new();
        for loop_desc in &descriptor.loops {
            assert_ne!(loop_desc.id.trim(), "");
            assert_ne!(loop_desc.label.trim(), "");
            assert!(
                loop_ids.insert(loop_desc.id.as_str()),
                "duplicate loop id '{}' in workflow '{}'",
                loop_desc.id,
                descriptor.workflow_id
            );
            assert!(
                node_ids.contains(loop_desc.trigger_node.as_str()),
                "loop '{}' trigger_node '{}' missing from nodes",
                loop_desc.id,
                loop_desc.trigger_node
            );
            assert!(
                node_ids.contains(loop_desc.return_node.as_str()),
                "loop '{}' return_node '{}' missing from nodes",
                loop_desc.id,
                loop_desc.return_node
            );
            assert!(
                node_ids.contains(loop_desc.reentry_node.as_str()),
                "loop '{}' reentry_node '{}' missing from nodes",
                loop_desc.id,
                loop_desc.reentry_node
            );
            assert_ne!(
                loop_desc.phase_buckets.len(),
                0,
                "loop '{}' must declare at least one phase bucket",
                loop_desc.id
            );
        }

        let mut edge_ids = BTreeSet::new();
        for edge in &descriptor.edges {
            assert_ne!(edge.id.trim(), "");
            assert_ne!(edge.label.trim(), "");
            assert!(
                edge_ids.insert(edge.id.as_str()),
                "duplicate edge id '{}' in workflow '{}'",
                edge.id,
                descriptor.workflow_id
            );
            assert!(
                node_ids.contains(edge.from.as_str()),
                "edge '{}' from '{}' missing from nodes",
                edge.id,
                edge.from
            );
            assert!(
                node_ids.contains(edge.to.as_str()),
                "edge '{}' to '{}' missing from nodes",
                edge.id,
                edge.to
            );
            if let Some(loop_id) = &edge.loop_id {
                assert!(
                    loop_ids.contains(loop_id.as_str()),
                    "edge '{}' references unknown loop_id '{}'",
                    edge.id,
                    loop_id
                );
            }
        }
    }

    #[test]
    fn builtin_catalog_descriptors_are_structurally_valid_and_deterministic() {
        let first = builtin_topology_descriptors();
        let second = builtin_topology_descriptors();
        assert_eq!(first, second);
        assert_eq!(first.len(), 2);

        for descriptor in &first {
            assert_descriptor_structural_integrity(descriptor);
        }

        let fd = builtin_topology_descriptor(&WorkflowId::feature_delivery())
            .expect("feature_delivery descriptor");
        assert_eq!(fd.unit_kind, TopologyUnitKind::Issue);
        assert_eq!(fd.nodes.len(), 13);
        let primary_ids: Vec<&str> = fd
            .nodes
            .iter()
            .filter(|n| n.lane == TopologyNodeLane::Primary)
            .map(|n| n.id.as_str())
            .collect();
        assert_eq!(
            primary_ids,
            vec![
                "claim",
                "readiness",
                "implementation",
                "local_checks",
                "remote_ci",
                "review_queue",
                "review",
                "merge",
                "followup",
            ]
        );
        let rework_ids: Vec<&str> = fd
            .nodes
            .iter()
            .filter(|n| n.lane == TopologyNodeLane::Rework)
            .map(|n| n.id.as_str())
            .collect();
        assert_eq!(
            rework_ids,
            vec!["ci_fix", "feedback", "conflict_resolution"]
        );
        let human_ids: Vec<&str> = fd
            .nodes
            .iter()
            .filter(|n| n.lane == TopologyNodeLane::Human)
            .map(|n| n.id.as_str())
            .collect();
        assert_eq!(human_ids, vec!["human_gate"]);

        let loop_kinds: Vec<(&str, TopologyLoopKind)> =
            fd.loops.iter().map(|l| (l.id.as_str(), l.kind)).collect();
        assert_eq!(
            loop_kinds,
            vec![
                ("review_feedback", TopologyLoopKind::Backward),
                ("ci_fix", TopologyLoopKind::Backward),
                ("conflict_resolution", TopologyLoopKind::Backward),
                ("local_check_retry", TopologyLoopKind::IntraPhase),
            ]
        );

        let sr_id = WorkflowId::new(SECURITY_REVIEW_WORKFLOW).expect("valid workflow id");
        let sr = builtin_topology_descriptor(&sr_id).expect("security_review descriptor");
        assert_eq!(sr.unit_kind, TopologyUnitKind::WorkflowRun);
        let sr_node_ids: Vec<&str> = sr.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(
            sr_node_ids,
            vec!["security_scan", "security_verify", "finding_filing"]
        );
        assert_eq!(sr.loops, Vec::new());

        let unknown = WorkflowId::new("custom_workflow").expect("valid workflow id");
        assert!(builtin_topology_descriptor(&unknown).is_none());
    }

    #[test]
    fn issues_sort_mode_parses_and_roundtrips() {
        let cases = [
            ("updated_desc", IssuesSortMode::UpdatedDesc),
            ("lead_time_desc", IssuesSortMode::LeadTimeDesc),
            ("cycle_time_desc", IssuesSortMode::CycleTimeDesc),
            ("loop_impact_desc", IssuesSortMode::LoopImpactDesc),
            ("rework_cycles_desc", IssuesSortMode::ReworkCyclesDesc),
        ];

        assert_eq!(IssuesSortMode::default(), IssuesSortMode::UpdatedDesc);
        for (raw, expected) in cases {
            assert_eq!(IssuesSortMode::from_str(raw).unwrap(), expected);
            assert_eq!(expected.as_str(), raw);
            assert_eq!(expected.to_string(), raw);
            let json = serde_json::to_string(&expected).unwrap();
            assert_eq!(json, format!("\"{raw}\""));
            let parsed: IssuesSortMode = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, expected);
        }

        for invalid in [
            "",
            "updated_asc",
            "UPDATED_DESC",
            "loop_impact",
            " unknown ",
        ] {
            assert!(
                IssuesSortMode::from_str(invalid).is_err(),
                "expected '{invalid}' to be rejected"
            );
        }
    }

    #[test]
    fn span_pass_kind_edge_kind_and_loop_kind_parse_and_roundtrip() {
        for (raw, expected) in [
            ("pre_claim", SpanPassKind::PreClaim),
            ("first_pass", SpanPassKind::FirstPass),
            ("backward_loop", SpanPassKind::BackwardLoop),
            ("intra_phase_loop", SpanPassKind::IntraPhaseLoop),
        ] {
            assert_eq!(SpanPassKind::from_str(raw).unwrap(), expected);
            assert_eq!(expected.to_string(), raw);
            let json = serde_json::to_string(&expected).unwrap();
            assert_eq!(
                serde_json::from_str::<SpanPassKind>(&json).unwrap(),
                expected
            );
        }
        assert!(SpanPassKind::from_str("rework").is_err());

        for (raw, expected) in [
            ("forward", TopologyEdgeKind::Forward),
            ("backward_loop", TopologyEdgeKind::BackwardLoop),
            ("intra_phase_loop", TopologyEdgeKind::IntraPhaseLoop),
            ("escalation", TopologyEdgeKind::Escalation),
        ] {
            assert_eq!(TopologyEdgeKind::from_str(raw).unwrap(), expected);
            assert_eq!(expected.to_string(), raw);
        }
        assert!(TopologyEdgeKind::from_str("sideways").is_err());

        for (raw, expected) in [
            ("backward", TopologyLoopKind::Backward),
            ("intra_phase", TopologyLoopKind::IntraPhase),
        ] {
            assert_eq!(TopologyLoopKind::from_str(raw).unwrap(), expected);
            assert_eq!(expected.to_string(), raw);
        }
        assert!(TopologyLoopKind::from_str("forward").is_err());
    }

    #[test]
    fn phase_span_and_timeline_breakdown_serde_remain_backwards_compatible() {
        // Legacy PhaseSpan JSON without pass_kind, loop_id, or loop_cycle must deserialize cleanly.
        let legacy_span_json = r#"{
            "bucket": "active_agent_execution",
            "start_at": "2026-12-13T10:00:00Z",
            "end_at": "2026-12-13T10:05:00Z",
            "duration_ms": 300000,
            "stage": "implementation"
        }"#;
        let parsed_legacy: PhaseSpan = serde_json::from_str(legacy_span_json).unwrap();
        assert_eq!(parsed_legacy.pass_kind, None);
        assert_eq!(parsed_legacy.loop_id, None);
        assert_eq!(parsed_legacy.loop_cycle, None);

        // Serializing a PhaseSpan with None loop fields must omit those keys.
        let serialized_legacy = serde_json::to_value(&parsed_legacy).unwrap();
        assert!(serialized_legacy.get("pass_kind").is_none());
        assert!(serialized_legacy.get("loop_id").is_none());
        assert!(serialized_legacy.get("loop_cycle").is_none());

        // Populated loop-attribution fields round-trip cleanly.
        let attributed_span = PhaseSpan {
            bucket: PhaseBucket::ActiveAgentExecution,
            start_at: parsed_legacy.start_at,
            end_at: parsed_legacy.end_at,
            duration_ms: 300_000,
            stage: Some(StageId::from(Stage::Feedback)),
            pass_kind: Some(SpanPassKind::BackwardLoop),
            loop_id: Some("review_feedback".to_string()),
            loop_cycle: Some(2),
        };
        let attributed_json = serde_json::to_string(&attributed_span).unwrap();
        let attributed_roundtrip: PhaseSpan = serde_json::from_str(&attributed_json).unwrap();
        assert_eq!(attributed_roundtrip, attributed_span);

        // Legacy TimelinePhaseBreakdown JSON without Slice 1 additive fields must deserialize cleanly.
        let legacy_breakdown_json = r#"{
            "lead_time_ms": 600000,
            "cycle_time_ms": 300000,
            "pre_claim_triage_wait_ms": 100000,
            "pre_claim_backlog_wait_ms": 200000,
            "active_agent_execution_ms": 300000,
            "remote_ci_wait_ms": 0,
            "peer_review_queue_wait_ms": 0,
            "human_wait_ms": 0,
            "unattributed_gap_ms": 0,
            "copilot_llm_ms": 250000,
            "local_checks_ms": 50000,
            "rework_ms": 0,
            "rework_rounds": 0,
            "spans": []
        }"#;
        let parsed_breakdown: TimelinePhaseBreakdown =
            serde_json::from_str(legacy_breakdown_json).unwrap();
        assert_eq!(parsed_breakdown.pre_claim_human_wait_ms, 0);
        assert_eq!(parsed_breakdown.first_pass_ms, 0);
        assert_eq!(parsed_breakdown.backward_loop_ms, 0);
        assert_eq!(parsed_breakdown.intra_phase_loop_ms, 0);
        assert_eq!(parsed_breakdown.backward_loop_cycles, 0);
        assert_eq!(parsed_breakdown.intra_phase_loop_cycles, 0);
        assert_eq!(parsed_breakdown.loop_breakdown, Vec::new());
        assert_eq!(parsed_breakdown.stage_executions, Vec::new());
        assert_eq!(parsed_breakdown.transitions, Vec::new());
        assert_eq!(parsed_breakdown.loop_cycles, Vec::new());
    }

    #[test]
    fn topology_descriptor_and_projection_types_roundtrip_serde() {
        for descriptor in builtin_topology_descriptors() {
            let json = serde_json::to_string(&descriptor).unwrap();
            let roundtrip: TopologyDescriptor = serde_json::from_str(&json).unwrap();
            assert_eq!(roundtrip, descriptor);
        }

        let t0 = DateTime::parse_from_rfc3339("2026-12-13T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t1 = DateTime::parse_from_rfc3339("2026-12-13T10:10:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let projection = UnitTopologyProjection {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-abc".to_string(),
            issue_number: Some(42),
            has_runner_telemetry: true,
            stage_executions: vec![WorkflowStageExecutionRecord {
                visit_index: 0,
                node_id: "implementation".to_string(),
                stage: Some(StageId::from(Stage::Implementation)),
                agent: Some("octo-agent-beatriz[bot]".to_string()),
                model: Some("gemini-4-neon".to_string()),
                pass_kind: SpanPassKind::FirstPass,
                loop_id: None,
                loop_cycle: None,
                started_at: t0,
                ended_at: t1,
                wall_clock_ms: 600_000,
                active_duration_ms: 480_000,
                ai_credits: 1.5,
            }],
            transitions: vec![WorkflowTransitionItem {
                transition_index: 0,
                from_node: "review".to_string(),
                to_node: "feedback".to_string(),
                edge_kind: TopologyEdgeKind::BackwardLoop,
                loop_id: Some("review_feedback".to_string()),
                loop_cycle: Some(1),
                agent: Some("octo-agent-beatriz[bot]".to_string()),
                model: Some("gemini-4-neon".to_string()),
                occurred_at: t1,
            }],
            loop_cycles: vec![WorkflowLoopCycleItem {
                loop_id: "review_feedback".to_string(),
                loop_kind: TopologyLoopKind::Backward,
                cycle_number: 1,
                trigger_node: "review".to_string(),
                return_node: "feedback".to_string(),
                agent: Some("octo-agent-beatriz[bot]".to_string()),
                model: Some("gemini-4-neon".to_string()),
                started_at: t0,
                ended_at: t1,
                wall_clock_ms: 600_000,
                active_duration_ms: 480_000,
            }],
        };

        let json = serde_json::to_string(&projection).unwrap();
        let roundtrip: UnitTopologyProjection = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, projection);

        let summary = IssueLoopSummary {
            loop_id: "review_feedback".to_string(),
            kind: TopologyLoopKind::Backward,
            cycles: 2,
            wall_clock_ms: 900_000,
        };
        let summary_json = serde_json::to_string(&summary).unwrap();
        let summary_roundtrip: IssueLoopSummary = serde_json::from_str(&summary_json).unwrap();
        assert_eq!(summary_roundtrip, summary);
    }

    #[cfg(feature = "openapi")]
    #[test]
    fn openapi_schemas_derive_for_all_topology_and_projection_types() {
        use utoipa::PartialSchema;

        let _ = TopologyDescriptor::schema();
        let _ = TopologyDescriptorSource::schema();
        let _ = TopologyUnitKind::schema();
        let _ = TopologyNodeKind::schema();
        let _ = TopologyNodeLane::schema();
        let _ = TopologyNodeDescriptor::schema();
        let _ = TopologyEdgeKind::schema();
        let _ = TopologyEdgeDescriptor::schema();
        let _ = TopologyLoopKind::schema();
        let _ = TopologyLoopDescriptor::schema();
        let _ = SpanPassKind::schema();
        let _ = IssueLoopSummary::schema();
        let _ = IssuesSortMode::schema();
        let _ = WorkflowStageExecutionRecord::schema();
        let _ = WorkflowTransitionItem::schema();
        let _ = WorkflowLoopCycleItem::schema();
        let _ = UnitTopologyProjection::schema();
    }

    // ---------- ADR 0017 §2 attribution engine tests ----------

    use crate::config::LogLevel;
    use crate::telemetry::CorrelationContext;
    use crate::telemetry_api::{TimelineDecompositionInput, decompose_issue_timeline};
    use serde_json::{Map, json};

    fn dt(raw: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(raw)
            .expect("valid RFC3339 timestamp")
            .with_timezone(&Utc)
    }

    fn base_corr(
        agent: &str,
        stage: Option<StageId>,
        issue_number: Option<u64>,
        pr_number: Option<u64>,
    ) -> CorrelationContext {
        CorrelationContext {
            agent: agent.to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-433".to_string(),
            stage,
            issue_number,
            pr_number,
            ..Default::default()
        }
    }

    fn ev(
        event: &str,
        corr: &CorrelationContext,
        ts: &str,
        fields: serde_json::Value,
    ) -> LogRecord {
        let map = match fields {
            serde_json::Value::Object(map) => map,
            _ => Map::new(),
        };
        LogRecord::new(LogLevel::Info, event, corr, dt(ts), map)
    }

    fn gh_label(
        id: &str,
        issue_number: u64,
        event_type: &str,
        label_name: &str,
        ts: &str,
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
            occurred_at: dt(ts),
        }
    }

    fn assert_timeline_invariants(b: &TimelinePhaseBreakdown) {
        let seven_bucket_sum = b.pre_claim_triage_wait_ms
            + b.pre_claim_backlog_wait_ms
            + b.active_agent_execution_ms
            + b.remote_ci_wait_ms
            + b.peer_review_queue_wait_ms
            + b.human_wait_ms
            + b.unattributed_gap_ms;
        if let Some(lt) = b.lead_time_ms {
            assert_eq!(
                seven_bucket_sum, lt,
                "7-bucket Lead Time sum must equal lead_time_ms"
            );
        }

        // All PhaseSpans must be sorted, mutually non-overlapping, have pass_kind, and sum to total tracked wall-clock.
        for pair in b.spans.windows(2) {
            assert!(
                pair[0].end_at <= pair[1].start_at,
                "overlapping PhaseSpans: {:?} and {:?}",
                pair[0],
                pair[1]
            );
        }
        for span in &b.spans {
            assert!(
                span.pass_kind.is_some(),
                "PhaseSpan missing pass_kind: {span:?}"
            );
        }
        let span_sum: u64 = b.spans.iter().map(|s| s.duration_ms).sum();
        assert_eq!(span_sum, seven_bucket_sum);

        let pre_claim_span_sum: u64 = b
            .spans
            .iter()
            .filter(|s| s.pass_kind == Some(SpanPassKind::PreClaim))
            .map(|s| s.duration_ms)
            .sum();
        assert_eq!(
            pre_claim_span_sum + b.first_pass_ms + b.backward_loop_ms + b.intra_phase_loop_ms,
            seven_bucket_sum,
            "pre_claim + first_pass + backward_loop + intra_phase_loop must equal total tracked wall clock"
        );

        if let Some(ct) = b.cycle_time_ms {
            assert_eq!(
                b.first_pass_ms + b.backward_loop_ms + b.intra_phase_loop_ms,
                ct,
                "post-claim pass partition must equal cycle_time_ms"
            );
            let pre_claim_review_queue: u64 = b
                .spans
                .iter()
                .filter(|s| {
                    s.pass_kind == Some(SpanPassKind::PreClaim)
                        && s.bucket == PhaseBucket::PeerReviewQueueWait
                })
                .map(|s| s.duration_ms)
                .sum();
            let post_claim_bucket_sum = b.active_agent_execution_ms
                + b.remote_ci_wait_ms
                + (b.peer_review_queue_wait_ms - pre_claim_review_queue)
                + (b.human_wait_ms - b.pre_claim_human_wait_ms)
                + b.unattributed_gap_ms;
            assert_eq!(
                post_claim_bucket_sum, ct,
                "post-claim 5-bucket sum (minus pre-claim human/review wait) must equal cycle_time_ms"
            );
        }

        // ADR 0018 Option A additive rework sub-totals identity.
        assert_eq!(
            b.rework_active_agent_execution_ms
                + b.rework_remote_ci_wait_ms
                + b.rework_peer_review_queue_wait_ms,
            b.rework_ms,
            "Option A rework sub-totals must sum identically to rework_ms"
        );
        assert!(b.rework_active_agent_execution_ms <= b.active_agent_execution_ms);
        assert!(b.rework_remote_ci_wait_ms <= b.remote_ci_wait_ms);
        assert!(b.rework_peer_review_queue_wait_ms <= b.peer_review_queue_wait_ms);
        assert_eq!(b.rework_rounds, b.backward_loop_cycles);

        // Backward loop cycles must be mutually non-overlapping with active_duration_ms <= wall_clock_ms.
        let backward_cycles: Vec<&WorkflowLoopCycleItem> = b
            .loop_cycles
            .iter()
            .filter(|c| c.loop_kind == TopologyLoopKind::Backward)
            .collect();
        for pair in backward_cycles.windows(2) {
            assert!(
                pair[0].ended_at <= pair[1].started_at,
                "backward loop cycles overlap: {:?} and {:?}",
                pair[0],
                pair[1]
            );
        }
        for cycle in &b.loop_cycles {
            assert!(cycle.active_duration_ms <= cycle.wall_clock_ms);
        }
        for exec in &b.stage_executions {
            assert!(exec.active_duration_ms <= exec.wall_clock_ms);
        }
    }

    #[test]
    fn first_pass_approval_records_zero_loops_links_null_from_and_includes_test_validity_active() {
        let author = "octo-agent-alejandro[bot]";
        let reviewer = "octo-agent-beatriz[bot]";
        let c_claim = base_corr(author, None, Some(433), None);
        let c_ready = base_corr(author, Some(Stage::Readiness.into()), Some(433), None);
        let c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(433),
            Some(501),
        );
        let c_rev = base_corr(reviewer, Some(Stage::Review.into()), Some(433), Some(501));
        let c_follow = base_corr(author, Some(Stage::Followup.into()), Some(433), Some(501));

        let runner_events = vec![
            ev(
                events::WORK_CLAIMED,
                &c_claim,
                "2026-12-15T10:10:00Z",
                json!({"tier": 3, "target_type": "issue"}),
            ),
            // `from: null` after claim -> must link `claim -> readiness`.
            ev(
                events::STAGE_TRANSITION,
                &c_ready,
                "2026-12-15T10:10:05Z",
                json!({"from": null, "to": "readiness"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_ready,
                "2026-12-15T10:11:05Z",
                json!({"duration_ms": 60_000, "model": "claude-haiku-4.5", "ai_credits": 0.25}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_impl,
                "2026-12-15T10:11:05Z",
                json!({"from": "readiness", "to": "implementation"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:15:05Z",
                json!({"duration_ms": 240_000, "model": "gemini-4-neon", "ai_credits": 1.75}),
            ),
            ev(
                events::COMMAND_COMPLETED,
                &c_impl,
                "2026-12-15T10:16:05Z",
                json!({"source": "runner_gate", "passed": true, "exit_code": 0, "duration_ms": 60_000}),
            ),
            // ADR 0017 §2: `source == "test_validity"` counts toward active execution without triggering `local_check_retry`.
            ev(
                events::COMMAND_COMPLETED,
                &c_impl,
                "2026-12-15T10:16:35Z",
                json!({"source": "test_validity", "passed": true, "exit_code": 0, "duration_ms": 30_000}),
            ),
            ev(
                events::PR_OPENED,
                &c_impl,
                "2026-12-15T10:16:40Z",
                json!({}),
            ),
            ev(
                events::CI_RUN_COMPLETED,
                &c_impl,
                "2026-12-15T10:20:40Z",
                json!({
                    "branch_context": "pr",
                    "ci_started_at": "2026-12-15T10:16:40Z",
                    "ci_completed_at": "2026-12-15T10:20:40Z",
                    "wait_ms": 240_000
                }),
            ),
            ev(
                events::WORK_CLAIMED,
                &c_rev,
                "2026-12-15T10:22:40Z",
                json!({"tier": 2, "target_type": "pr", "queue_wait_ms": 120_000}),
            ),
            // Cross-agent `from: null` -> already inside `review`, must not emit duplicate self-loop.
            ev(
                events::STAGE_TRANSITION,
                &c_rev,
                "2026-12-15T10:22:41Z",
                json!({"from": null, "to": "review"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_rev,
                "2026-12-15T10:24:40Z",
                json!({"duration_ms": 119_000, "model": "gpt-5.3-codex", "ai_credits": 0.9}),
            ),
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:24:40Z",
                json!({"verdict": "APPROVE"}),
            ),
            ev(
                events::PR_MERGED,
                &c_impl,
                "2026-12-15T10:25:00Z",
                json!({}),
            ),
            // Post-merge Stage 7 followup after `merged_at` (with `as_of` days later!).
            ev(
                events::STAGE_TRANSITION,
                &c_follow,
                "2026-12-15T10:25:05Z",
                json!({"from": null, "to": "followup"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_follow,
                "2026-12-15T10:27:05Z",
                json!({"duration_ms": 120_000, "model": "claude-haiku-4.5", "ai_credits": 0.2}),
            ),
            ev(
                events::ISSUE_COMPLETED,
                &c_follow,
                "2026-12-15T10:27:10Z",
                json!({}),
            ),
        ];

        let github_events = vec![gh_label(
            "gh-triage",
            433,
            "unlabeled",
            "needs-triage",
            "2026-12-15T10:05:00Z",
        )];

        let breakdown = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: Some(dt("2026-12-15T10:25:00Z")),
            closed_at: Some(dt("2026-12-15T10:25:00Z")),
            as_of: Some(dt("2026-12-17T10:25:00Z")),
            runner_events: runner_events.clone(),
            github_events: github_events.clone(),
        });

        assert_timeline_invariants(&breakdown);
        assert_eq!(breakdown.lead_time_ms, Some(1_500_000)); // 25m
        assert_eq!(breakdown.cycle_time_ms, Some(900_000)); // 15m (NOT extended by Stage 7!)
        assert_eq!(breakdown.backward_loop_cycles, 0);
        assert_eq!(breakdown.intra_phase_loop_cycles, 0);
        assert_eq!(breakdown.backward_loop_ms, 0);
        assert_eq!(breakdown.intra_phase_loop_ms, 0);
        assert_eq!(breakdown.first_pass_ms, 900_000);
        assert_eq!(breakdown.rework_ms, 0);
        assert_eq!(breakdown.loop_cycles, Vec::new());
        assert_eq!(breakdown.loop_breakdown, Vec::new());

        // Active execution includes readiness (60s) + impl (240s) + runner_gate (60s) + test_validity (30s) + review (119s) = 509s.
        assert_eq!(breakdown.active_agent_execution_ms, 509_000);
        // Post-merge Stage 7 tracked orthogonally without extending pre-merge cycle_time_ms.
        assert_eq!(breakdown.post_merge_agent_execution_ms, 120_000);

        let followup = breakdown
            .stage_executions
            .iter()
            .find(|s| s.node_id == "followup")
            .expect("followup recorded in stage_executions");
        assert_eq!(followup.pass_kind, SpanPassKind::FirstPass);
        assert_eq!(followup.wall_clock_ms, 125_000); // 10:25:05..10:27:10 (NOT days to as_of!)
        assert_eq!(followup.active_duration_ms, 120_000);

        let local_checks = breakdown
            .stage_executions
            .iter()
            .find(|s| s.node_id == "local_checks")
            .expect("local_checks visit");
        assert_eq!(local_checks.active_duration_ms, 90_000); // 60s runner_gate + 30s test_validity

        let edges: Vec<(&str, &str, TopologyEdgeKind)> = breakdown
            .transitions
            .iter()
            .map(|t| (t.from_node.as_str(), t.to_node.as_str(), t.edge_kind))
            .collect();
        assert_eq!(
            edges,
            vec![
                ("claim", "readiness", TopologyEdgeKind::Forward),
                ("readiness", "implementation", TopologyEdgeKind::Forward),
                ("implementation", "local_checks", TopologyEdgeKind::Forward),
                ("local_checks", "remote_ci", TopologyEdgeKind::Forward),
                ("remote_ci", "review_queue", TopologyEdgeKind::Forward),
                ("review_queue", "review", TopologyEdgeKind::Forward),
                ("review", "merge", TopologyEdgeKind::Forward),
                ("merge", "followup", TopologyEdgeKind::Forward),
            ]
        );

        // `attribute_workflow_unit` produces matching stage_executions, transitions, and loop_cycles.
        let projection = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-433".to_string(),
            issue_number: Some(433),
            merged_at: Some(dt("2026-12-15T10:25:00Z")),
            closed_at: Some(dt("2026-12-15T10:25:00Z")),
            as_of: Some(dt("2026-12-17T10:25:00Z")),
            runner_events,
            github_events,
        });
        assert!(projection.has_runner_telemetry);
        assert_eq!(projection.stage_executions, breakdown.stage_executions);
        assert_eq!(projection.transitions, breakdown.transitions);
        assert_eq!(projection.loop_cycles, breakdown.loop_cycles);
    }

    #[test]
    fn review_feedback_deduplicates_correlated_events_and_tracks_multi_round_cycles() {
        let author = "octo-agent-alejandro[bot]";
        let reviewer = "octo-agent-beatriz[bot]";
        let c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(434),
            Some(502),
        );
        let c_rev = base_corr(reviewer, Some(Stage::Review.into()), Some(434), Some(502));
        let c_fb = base_corr(author, Some(Stage::Feedback.into()), Some(434), Some(502));

        let runner_events = vec![
            ev(
                events::WORK_CLAIMED,
                &c_impl,
                "2026-12-15T10:05:00Z",
                json!({"tier": 3}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:10:00Z",
                json!({"duration_ms": 300_000, "model": "gemini-4-neon"}),
            ),
            ev(
                events::CI_RUN_COMPLETED,
                &c_impl,
                "2026-12-15T10:13:00Z",
                json!({"wait_ms": 180_000}),
            ),
            ev(
                events::WORK_CLAIMED,
                &c_rev,
                "2026-12-15T10:15:00Z",
                json!({"tier": 2, "target_type": "pr", "queue_wait_ms": 120_000}),
            ),
            // Round 1: legacy `changes_requested` + correlated `retry.checked` + `stage.transition(from: null, to: "feedback")` + `copilot.completed(feedback)`
            // MUST count as exactly ONE `review_feedback` cycle!
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:17:00Z",
                json!({"verdict": "changes_requested"}),
            ),
            ev(
                events::RETRY_CHECKED,
                &c_fb,
                "2026-12-15T10:17:05Z",
                json!({"counter": "feedback", "current": 1, "limit": 3, "exceeded": false}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_fb,
                "2026-12-15T10:18:00Z",
                json!({"from": null, "to": "feedback"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_fb,
                "2026-12-15T10:21:00Z",
                json!({"duration_ms": 180_000, "model": "gemini-4-neon", "ai_credits": 1.1}),
            ),
            ev(
                events::CI_RUN_COMPLETED,
                &c_fb,
                "2026-12-15T10:23:00Z",
                json!({"wait_ms": 120_000}),
            ),
            ev(
                events::WORK_CLAIMED,
                &c_rev,
                "2026-12-15T10:24:00Z",
                json!({"tier": 2, "target_type": "pr", "queue_wait_ms": 60_000}),
            ),
            // Round 2: closes cycle #1 at 10:26:00 and opens cycle #2 at 10:26:00.
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:26:00Z",
                json!({"verdict": "REQUEST_CHANGES"}),
            ),
            ev(
                events::RETRY_CHECKED,
                &c_fb,
                "2026-12-15T10:26:05Z",
                json!({"counter": "feedback", "current": 2, "limit": 3, "exceeded": false}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_fb,
                "2026-12-15T10:26:00Z",
                json!({"from": null, "to": "feedback"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_fb,
                "2026-12-15T10:28:00Z",
                json!({"duration_ms": 120_000, "model": "gemini-4-neon"}),
            ),
            ev(
                events::CI_RUN_COMPLETED,
                &c_fb,
                "2026-12-15T10:30:00Z",
                json!({"wait_ms": 120_000}),
            ),
            ev(
                events::WORK_CLAIMED,
                &c_rev,
                "2026-12-15T10:31:00Z",
                json!({"tier": 2, "target_type": "pr", "queue_wait_ms": 60_000}),
            ),
            // Final approval closes cycle #2 at 10:33:00.
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:33:00Z",
                json!({"verdict": "APPROVE"}),
            ),
        ];

        let b = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: Some(dt("2026-12-15T10:35:00Z")),
            closed_at: Some(dt("2026-12-15T10:35:00Z")),
            as_of: None,
            runner_events,
            github_events: Vec::new(),
        });

        assert_timeline_invariants(&b);
        assert_eq!(b.backward_loop_cycles, 2);
        assert_eq!(b.rework_rounds, 2);
        assert_eq!(b.intra_phase_loop_cycles, 0);
        assert_eq!(b.loop_cycles.len(), 2);

        assert_eq!(b.loop_cycles[0].loop_id, "review_feedback");
        assert_eq!(b.loop_cycles[0].cycle_number, 1);
        assert_eq!(b.loop_cycles[0].started_at, dt("2026-12-15T10:17:00Z"));
        assert_eq!(b.loop_cycles[0].ended_at, dt("2026-12-15T10:26:00Z"));
        assert_eq!(b.loop_cycles[0].wall_clock_ms, 540_000);
        assert_eq!(b.loop_cycles[0].active_duration_ms, 180_000);
        assert_eq!(b.loop_cycles[0].agent.as_deref(), Some(author));
        assert_eq!(b.loop_cycles[0].model.as_deref(), Some("gemini-4-neon"));

        assert_eq!(b.loop_cycles[1].loop_id, "review_feedback");
        assert_eq!(b.loop_cycles[1].cycle_number, 2);
        assert_eq!(b.loop_cycles[1].started_at, dt("2026-12-15T10:26:00Z"));
        assert_eq!(b.loop_cycles[1].ended_at, dt("2026-12-15T10:33:00Z"));
        assert_eq!(b.loop_cycles[1].wall_clock_ms, 420_000);
        assert_eq!(b.loop_cycles[1].active_duration_ms, 120_000);

        // Verify boundary transition at 10:26:00 mapped to cycle #2 (not cycle #1).
        let round2_tr = b
            .transitions
            .iter()
            .filter(|t| t.from_node == "review" && t.to_node == "feedback")
            .collect::<Vec<_>>();
        assert_eq!(round2_tr.len(), 2);
        assert_eq!(round2_tr[0].loop_cycle, Some(1));
        assert_eq!(round2_tr[1].loop_cycle, Some(2));

        assert_eq!(
            b.loop_breakdown,
            vec![IssueLoopSummary {
                loop_id: "review_feedback".to_string(),
                kind: TopologyLoopKind::Backward,
                cycles: 2,
                wall_clock_ms: 960_000,
            }]
        );
        assert_eq!(b.backward_loop_ms, 960_000);
        // Option A rework sub-totals: active = 180s + 120s = 300s, ci = 120s + 120s = 240s, review_queue = 60s + 60s = 120s.
        assert_eq!(b.rework_active_agent_execution_ms, 300_000);
        assert_eq!(b.rework_remote_ci_wait_ms, 240_000);
        assert_eq!(b.rework_peer_review_queue_wait_ms, 120_000);
        assert_eq!(b.rework_ms, 660_000);
    }

    #[test]
    fn ci_fix_and_conflict_resolution_loops_close_cleanly_without_contaminating_first_pass_review()
    {
        let author = "octo-agent-alejandro[bot]";
        let reviewer = "octo-agent-beatriz[bot]";
        let c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(435),
            Some(503),
        );
        let c_ci = base_corr(author, Some(Stage::CiFix.into()), Some(435), Some(503));
        let c_rev = base_corr(reviewer, Some(Stage::Review.into()), Some(435), Some(503));
        let c_conf = base_corr(
            author,
            Some(Stage::ConflictResolution.into()),
            Some(435),
            Some(503),
        );

        let runner_events = vec![
            ev(
                events::WORK_CLAIMED,
                &c_impl,
                "2026-12-15T10:05:00Z",
                json!({"tier": 3}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:10:00Z",
                json!({"duration_ms": 300_000}),
            ),
            ev(
                events::CI_RUN_COMPLETED,
                &c_impl,
                "2026-12-15T10:13:00Z",
                json!({"branch_context": "pr", "wait_ms": 180_000, "outcome": "failed"}),
            ),
            ev(
                events::CI_FAILURE_CLASSIFIED,
                &c_ci,
                "2026-12-15T10:13:30Z",
                json!({"category": "pr_regression"}),
            ),
            ev(
                events::RETRY_CHECKED,
                &c_ci,
                "2026-12-15T10:13:35Z",
                json!({"counter": "ci_fix", "current": 1}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_ci,
                "2026-12-15T10:14:00Z",
                json!({"from": "implementation", "to": "ci_fix"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_ci,
                "2026-12-15T10:16:00Z",
                json!({"duration_ms": 120_000, "model": "gemini-4-neon"}),
            ),
            // Verification CI closes `ci_fix` at 10:19:00.
            ev(
                events::CI_RUN_COMPLETED,
                &c_ci,
                "2026-12-15T10:19:00Z",
                json!({"branch_context": "pr", "wait_ms": 180_000, "outcome": "passed"}),
            ),
            // First-pass peer review (10:19..10:23) MUST be `FirstPass`, NOT `BackwardLoop`!
            ev(
                events::WORK_CLAIMED,
                &c_rev,
                "2026-12-15T10:21:00Z",
                json!({"tier": 2, "target_type": "pr", "queue_wait_ms": 120_000}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_rev,
                "2026-12-15T10:23:00Z",
                json!({"duration_ms": 120_000, "model": "gpt-5.3-codex"}),
            ),
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:23:00Z",
                json!({"verdict": "APPROVE"}),
            ),
            // Stage 6 merge divergence triggers `conflict_resolution` at 10:24:00, verified by CI at 10:28:00.
            ev(
                events::RETRY_CHECKED,
                &c_conf,
                "2026-12-15T10:23:50Z",
                json!({"counter": "stage6_merge_race", "current": 1}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_conf,
                "2026-12-15T10:24:00Z",
                json!({"from": null, "to": "conflict_resolution"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_conf,
                "2026-12-15T10:26:00Z",
                json!({"duration_ms": 120_000, "model": "gemini-4-neon"}),
            ),
            ev(
                events::CI_RUN_COMPLETED,
                &c_conf,
                "2026-12-15T10:28:00Z",
                json!({"branch_context": "pr", "wait_ms": 120_000, "outcome": "passed"}),
            ),
            ev(
                events::PR_MERGED,
                &c_conf,
                "2026-12-15T10:30:00Z",
                json!({}),
            ),
        ];

        let b = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: Some(dt("2026-12-15T10:30:00Z")),
            closed_at: Some(dt("2026-12-15T10:30:00Z")),
            as_of: None,
            runner_events,
            github_events: Vec::new(),
        });

        assert_timeline_invariants(&b);
        assert_eq!(b.backward_loop_cycles, 2);
        assert_eq!(b.loop_cycles.len(), 2);

        assert_eq!(b.loop_cycles[0].loop_id, "ci_fix");
        assert_eq!(b.loop_cycles[0].trigger_node, "remote_ci");
        assert_eq!(b.loop_cycles[0].return_node, "ci_fix");
        assert_eq!(b.loop_cycles[0].wall_clock_ms, 300_000); // 10:14..10:19
        assert_eq!(b.loop_cycles[0].active_duration_ms, 120_000);

        assert_eq!(b.loop_cycles[1].loop_id, "conflict_resolution");
        assert_eq!(b.loop_cycles[1].trigger_node, "merge");
        assert_eq!(b.loop_cycles[1].return_node, "conflict_resolution");
        assert_eq!(b.loop_cycles[1].wall_clock_ms, 240_000); // 10:24..10:28
        assert_eq!(b.loop_cycles[1].active_duration_ms, 120_000);

        // First-pass peer review queue (10:19..10:21) and review execution (10:21..10:23) remain FirstPass!
        assert_eq!(b.rework_peer_review_queue_wait_ms, 0);
        assert_eq!(b.rework_active_agent_execution_ms, 240_000); // 120s ci_fix + 120s conflict_resolution
        assert_eq!(b.rework_remote_ci_wait_ms, 300_000); // 180s + 120s
        assert_eq!(b.rework_ms, 540_000);

        // Transition into ci_fix linked from `remote_ci` despite `stage.transition.from == "implementation"`.
        assert!(b.transitions.iter().any(|t| {
            t.from_node == "remote_ci"
                && t.to_node == "ci_fix"
                && t.edge_kind == TopologyEdgeKind::BackwardLoop
                && t.loop_id.as_deref() == Some("ci_fix")
                && t.loop_cycle == Some(1)
        }));
    }

    #[test]
    fn nested_backward_loops_hand_off_cleanly_without_overlap() {
        let author = "octo-agent-alejandro[bot]";
        let reviewer = "octo-agent-beatriz[bot]";
        let c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(436),
            Some(504),
        );
        let c_rev = base_corr(reviewer, Some(Stage::Review.into()), Some(436), Some(504));
        let c_fb = base_corr(author, Some(Stage::Feedback.into()), Some(436), Some(504));
        let c_ci = base_corr(author, Some(Stage::CiFix.into()), Some(436), Some(504));
        let c_conf = base_corr(
            author,
            Some(Stage::ConflictResolution.into()),
            Some(436),
            Some(504),
        );

        let runner_events = vec![
            ev(
                events::WORK_CLAIMED,
                &c_impl,
                "2026-12-15T10:05:00Z",
                json!({"tier": 3}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:10:00Z",
                json!({"duration_ms": 300_000}),
            ),
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:12:00Z",
                json!({"verdict": "REQUEST_CHANGES"}),
            ),
            // Outer `review_feedback` #1 starts at 10:12:00.
            ev(
                events::STAGE_TRANSITION,
                &c_fb,
                "2026-12-15T10:13:00Z",
                json!({"from": null, "to": "feedback"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_fb,
                "2026-12-15T10:16:00Z",
                json!({"duration_ms": 180_000}),
            ),
            ev(
                events::CI_RUN_COMPLETED,
                &c_fb,
                "2026-12-15T10:19:00Z",
                json!({"branch_context": "pr", "wait_ms": 180_000, "outcome": "failed"}),
            ),
            // Nested `ci_fix` #1 fires at 10:20:00 -> outer `review_feedback` #1 hands off at 10:20:00!
            ev(
                events::STAGE_TRANSITION,
                &c_ci,
                "2026-12-15T10:20:00Z",
                json!({"from": "feedback", "to": "ci_fix"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_ci,
                "2026-12-15T10:22:00Z",
                json!({"duration_ms": 120_000}),
            ),
            // Nested `conflict_resolution` #1 fires at 10:23:00 before CI finishes -> `ci_fix` #1 hands off at 10:23:00!
            ev(
                events::STAGE_TRANSITION,
                &c_conf,
                "2026-12-15T10:23:00Z",
                json!({"from": null, "to": "conflict_resolution"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_conf,
                "2026-12-15T10:25:00Z",
                json!({"duration_ms": 120_000}),
            ),
            ev(
                events::CI_RUN_COMPLETED,
                &c_conf,
                "2026-12-15T10:28:00Z",
                json!({"branch_context": "pr", "wait_ms": 180_000, "outcome": "passed"}),
            ),
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:30:00Z",
                json!({"verdict": "APPROVE"}),
            ),
        ];

        let b = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: Some(dt("2026-12-15T10:32:00Z")),
            closed_at: Some(dt("2026-12-15T10:32:00Z")),
            as_of: None,
            runner_events,
            github_events: Vec::new(),
        });

        assert_timeline_invariants(&b);
        assert_eq!(b.backward_loop_cycles, 3);
        assert_eq!(b.loop_cycles.len(), 3);

        // Strictly contiguous, mutually non-overlapping handoff intervals:
        // review_feedback [10:12..10:20], ci_fix [10:20..10:23], conflict_resolution [10:23..10:28].
        assert_eq!(b.loop_cycles[0].loop_id, "review_feedback");
        assert_eq!(b.loop_cycles[0].started_at, dt("2026-12-15T10:12:00Z"));
        assert_eq!(b.loop_cycles[0].ended_at, dt("2026-12-15T10:20:00Z"));
        assert_eq!(b.loop_cycles[0].wall_clock_ms, 480_000);

        assert_eq!(b.loop_cycles[1].loop_id, "ci_fix");
        assert_eq!(b.loop_cycles[1].started_at, dt("2026-12-15T10:20:00Z"));
        assert_eq!(b.loop_cycles[1].ended_at, dt("2026-12-15T10:23:00Z"));
        assert_eq!(b.loop_cycles[1].wall_clock_ms, 180_000);

        assert_eq!(b.loop_cycles[2].loop_id, "conflict_resolution");
        assert_eq!(b.loop_cycles[2].started_at, dt("2026-12-15T10:23:00Z"));
        assert_eq!(b.loop_cycles[2].ended_at, dt("2026-12-15T10:28:00Z"));
        assert_eq!(b.loop_cycles[2].wall_clock_ms, 300_000);

        assert_eq!(b.backward_loop_ms, 480_000 + 180_000 + 300_000);
        assert_eq!(
            b.rework_active_agent_execution_ms,
            180_000 + 120_000 + 120_000
        );
        assert_eq!(b.rework_remote_ci_wait_ms, 180_000 + 180_000);
        assert_eq!(b.rework_ms, 780_000);
    }

    #[test]
    fn local_check_retry_separates_initial_implementation_from_nested_feedback_retries() {
        let author = "octo-agent-alejandro[bot]";
        let reviewer = "octo-agent-beatriz[bot]";
        let c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(437),
            Some(505),
        );
        let c_rev = base_corr(reviewer, Some(Stage::Review.into()), Some(437), Some(505));
        let c_fb = base_corr(author, Some(Stage::Feedback.into()), Some(437), Some(505));

        let runner_events = vec![
            ev(
                events::WORK_CLAIMED,
                &c_impl,
                "2026-12-15T10:05:00Z",
                json!({"tier": 3}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_impl,
                "2026-12-15T10:05:00Z",
                json!({"from": null, "to": "implementation"}),
            ),
            // Initial implementation copilot: 10:05..10:08 (180s) -> FirstPass
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:08:00Z",
                json!({"duration_ms": 180_000, "model": "gemini-4-neon"}),
            ),
            // Two consecutive failed runner_gates in implementation:
            // Retry #1: [10:08..10:11] (180s: fail 10:08..10:09 + fix 10:09..10:11)
            // Retry #2: [10:11..10:14] (180s: fail 10:11..10:12 + fix 10:12..10:13 + pass 10:13..10:14)
            ev(
                events::COMMAND_COMPLETED,
                &c_impl,
                "2026-12-15T10:09:00Z",
                json!({"source": "runner_gate", "passed": false, "exit_code": 1, "duration_ms": 60_000}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:11:00Z",
                json!({"duration_ms": 120_000, "model": "gemini-4-neon"}),
            ),
            ev(
                events::COMMAND_COMPLETED,
                &c_impl,
                "2026-12-15T10:12:00Z",
                json!({"source": "runner_gate", "passed": false, "exit_code": 1, "duration_ms": 60_000}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:13:00Z",
                json!({"duration_ms": 60_000, "model": "gemini-4-neon"}),
            ),
            ev(
                events::COMMAND_COMPLETED,
                &c_impl,
                "2026-12-15T10:14:00Z",
                json!({"source": "runner_gate", "passed": true, "exit_code": 0, "duration_ms": 60_000}),
            ),
            ev(
                events::PR_OPENED,
                &c_impl,
                "2026-12-15T10:14:00Z",
                json!({}),
            ),
            // Review requests changes at 10:16:00 -> opens `review_feedback` #1.
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:16:00Z",
                json!({"verdict": "REQUEST_CHANGES"}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_fb,
                "2026-12-15T10:17:00Z",
                json!({"from": null, "to": "feedback"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_fb,
                "2026-12-15T10:19:00Z",
                json!({"duration_ms": 120_000, "model": "gemini-4-neon"}),
            ),
            // `local_check_retry` #3 inside `feedback`: [10:19..10:22] (180s).
            // Must be recorded in `loop_cycles` while PhaseSpan.pass_kind stays `BackwardLoop`!
            ev(
                events::COMMAND_COMPLETED,
                &c_fb,
                "2026-12-15T10:20:00Z",
                json!({"source": "runner_gate", "passed": false, "exit_code": 1, "duration_ms": 60_000}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_fb,
                "2026-12-15T10:21:00Z",
                json!({"duration_ms": 60_000, "model": "gemini-4-neon"}),
            ),
            ev(
                events::COMMAND_COMPLETED,
                &c_fb,
                "2026-12-15T10:22:00Z",
                json!({"source": "runner_gate", "passed": true, "exit_code": 0, "duration_ms": 60_000}),
            ),
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:25:00Z",
                json!({"verdict": "APPROVE"}),
            ),
        ];

        let b = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: Some(dt("2026-12-15T10:30:00Z")),
            closed_at: Some(dt("2026-12-15T10:30:00Z")),
            as_of: None,
            runner_events,
            github_events: Vec::new(),
        });

        assert_timeline_invariants(&b);
        assert_eq!(b.backward_loop_cycles, 1);
        assert_eq!(b.intra_phase_loop_cycles, 3);

        let local_retries: Vec<&WorkflowLoopCycleItem> = b
            .loop_cycles
            .iter()
            .filter(|c| c.loop_id == "local_check_retry")
            .collect();
        assert_eq!(local_retries.len(), 3);
        assert_eq!(local_retries[0].cycle_number, 1);
        assert_eq!(local_retries[0].started_at, dt("2026-12-15T10:08:00Z"));
        assert_eq!(local_retries[0].ended_at, dt("2026-12-15T10:11:00Z"));
        assert_eq!(local_retries[0].wall_clock_ms, 180_000);
        assert_eq!(local_retries[1].cycle_number, 2);
        assert_eq!(local_retries[1].started_at, dt("2026-12-15T10:11:00Z"));
        assert_eq!(local_retries[1].ended_at, dt("2026-12-15T10:14:00Z"));
        assert_eq!(local_retries[1].wall_clock_ms, 180_000);
        assert_eq!(local_retries[2].cycle_number, 3);
        assert_eq!(local_retries[2].started_at, dt("2026-12-15T10:19:00Z"));
        assert_eq!(local_retries[2].ended_at, dt("2026-12-15T10:22:00Z"));
        assert_eq!(local_retries[2].wall_clock_ms, 180_000);
        assert_eq!(local_retries[2].active_duration_ms, 180_000);

        // Only the two initial-implementation retries appear in `intra_phase_loop_ms` (360s);
        // the third retry inside `feedback` stays attributed to `BackwardLoop` (`review_feedback` #1)!
        assert_eq!(b.intra_phase_loop_ms, 360_000);
        assert_eq!(b.backward_loop_ms, 540_000); // 10:16..10:25

        // Verify PhaseSpans in `implementation` [10:05..10:14] split cleanly into FirstPass + IntraPhaseLoop #1 + #2.
        let impl_spans: Vec<&PhaseSpan> = b
            .spans
            .iter()
            .filter(|s| s.stage.as_ref().map(StageId::as_str) == Some("implementation"))
            .collect();
        assert_eq!(impl_spans.len(), 3);
        assert_eq!(impl_spans[0].pass_kind, Some(SpanPassKind::FirstPass));
        assert_eq!(impl_spans[0].duration_ms, 180_000);
        assert_eq!(impl_spans[1].pass_kind, Some(SpanPassKind::IntraPhaseLoop));
        assert_eq!(impl_spans[1].loop_id.as_deref(), Some("local_check_retry"));
        assert_eq!(impl_spans[1].loop_cycle, Some(1));
        assert_eq!(impl_spans[1].duration_ms, 180_000);
        assert_eq!(impl_spans[2].pass_kind, Some(SpanPassKind::IntraPhaseLoop));
        assert_eq!(impl_spans[2].loop_cycle, Some(2));
        assert_eq!(impl_spans[2].duration_ms, 180_000);

        // Verify ALL feedback spans stay attributed to `BackwardLoop` (`review_feedback` #1), never `IntraPhaseLoop`.
        let fb_spans: Vec<&PhaseSpan> = b
            .spans
            .iter()
            .filter(|s| s.stage.as_ref().map(StageId::as_str) == Some("feedback"))
            .collect();
        assert_eq!(fb_spans.len(), 1);
        assert_eq!(fb_spans[0].pass_kind, Some(SpanPassKind::BackwardLoop));
        assert_eq!(fb_spans[0].loop_id.as_deref(), Some("review_feedback"));
        assert_eq!(fb_spans[0].loop_cycle, Some(1));
        assert_eq!(fb_spans[0].duration_ms, 300_000); // 10:17..10:22 active = 10:17..10:19 (120s) + 10:19..10:22 (180s)

        // Option A rework strictly excludes the initial `implementation` local_check_retry (360s)
        // and includes the feedback active time (300s).
        assert_eq!(b.rework_active_agent_execution_ms, 300_000);
        assert_eq!(b.rework_ms, 300_000);

        // All 3 `local_checks -> local_checks` transitions carry their exact `loop_cycle`.
        let retry_trs: Vec<Option<u32>> = b
            .transitions
            .iter()
            .filter(|t| t.from_node == "local_checks" && t.to_node == "local_checks")
            .map(|t| t.loop_cycle)
            .collect();
        assert_eq!(retry_trs, vec![Some(1), Some(2), Some(3)]);
    }

    #[test]
    fn failed_runner_gate_without_follow_up_retry_does_not_open_local_check_retry() {
        let author = "octo-agent-alejandro[bot]";
        let c_impl = base_corr(author, Some(Stage::Implementation.into()), Some(438), None);

        let b = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: None,
            closed_at: Some(dt("2026-12-15T10:15:00Z")),
            as_of: None,
            runner_events: vec![
                ev(
                    events::WORK_CLAIMED,
                    &c_impl,
                    "2026-12-15T10:05:00Z",
                    json!({"tier": 3}),
                ),
                ev(
                    events::COPILOT_COMPLETED,
                    &c_impl,
                    "2026-12-15T10:08:00Z",
                    json!({"duration_ms": 180_000}),
                ),
                ev(
                    events::COMMAND_COMPLETED,
                    &c_impl,
                    "2026-12-15T10:09:00Z",
                    json!({"source": "runner_gate", "passed": false, "exit_code": 1, "duration_ms": 60_000}),
                ),
                ev(
                    events::ESCALATION_TRIGGERED,
                    &c_impl,
                    "2026-12-15T10:09:05Z",
                    json!({"reason": "max_local_fix_attempts"}),
                ),
            ],
            github_events: Vec::new(),
        });

        assert_timeline_invariants(&b);
        assert_eq!(b.intra_phase_loop_cycles, 0);
        assert_eq!(b.intra_phase_loop_ms, 0);
        assert_eq!(b.loop_cycles, Vec::new());
        assert!(b.transitions.iter().any(|t| {
            t.from_node == "local_checks"
                && t.to_node == "human_gate"
                && t.edge_kind == TopologyEdgeKind::Escalation
        }));
    }

    #[test]
    fn same_time_pr_blockers_reopen_in_lexical_order_in_both_phase_calculators() {
        let at = "2026-12-15T10:10:00Z";
        let end = dt("2026-12-15T10:15:00Z");
        let label = |id, action| StoredGitHubTimelineEvent {
            entity_type: "pr".into(),
            pr_number: Some(71),
            ..gh_label(id, 71, action, "needs-human", at)
        };
        // "10" removes the blocker before "2" reapplies it, despite input order.
        let github_events = vec![label("2", "labeled"), label("10", "unlabeled")];
        let timeline = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: None,
            closed_at: Some(end),
            as_of: None,
            runner_events: Vec::new(),
            github_events: github_events.clone(),
        });
        let projection = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".into(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-reopen".into(),
            issue_number: Some(45),
            merged_at: None,
            closed_at: Some(end),
            as_of: None,
            runner_events: Vec::new(),
            github_events,
        });
        assert_eq!(timeline.human_wait_ms, 300_000);
        assert_eq!(projection.stage_executions.len(), 1);
        assert_eq!(projection.stage_executions[0].node_id, "human_gate");
        assert_eq!(projection.stage_executions[0].wall_clock_ms, 300_000);
    }

    #[test]
    fn pre_claim_human_wait_and_untracked_issues_preserve_pass_kind_partition() {
        let author = "octo-agent-alejandro[bot]";
        let c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(439),
            Some(506),
        );

        // Straddling `needs-human`: 10:10..10:40 (pre-claim 20m: 10:10..10:30, post-claim 10m: 10:30..10:40).
        let b = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: Some(dt("2026-12-15T10:05:00Z")),
            merged_at: Some(dt("2026-12-15T11:00:00Z")),
            closed_at: Some(dt("2026-12-15T11:00:00Z")),
            as_of: None,
            runner_events: vec![
                ev(
                    events::WORK_CLAIMED,
                    &c_impl,
                    "2026-12-15T10:30:00Z",
                    json!({"tier": 3}),
                ),
                ev(
                    events::COPILOT_COMPLETED,
                    &c_impl,
                    "2026-12-15T10:50:00Z",
                    json!({"duration_ms": 600_000}),
                ),
            ],
            github_events: vec![
                gh_label(
                    "nh-1",
                    439,
                    "labeled",
                    "needs-human",
                    "2026-12-15T10:10:00Z",
                ),
                gh_label(
                    "nh-2",
                    439,
                    "unlabeled",
                    "needs-human",
                    "2026-12-15T10:40:00Z",
                ),
            ],
        });

        assert_timeline_invariants(&b);
        assert_eq!(b.lead_time_ms, Some(3_600_000)); // 60m
        assert_eq!(b.cycle_time_ms, Some(1_800_000)); // 30m
        assert_eq!(b.pre_claim_triage_wait_ms, 300_000); // 5m
        assert_eq!(b.pre_claim_backlog_wait_ms, 300_000); // 10:05..10:10 = 5m
        assert_eq!(b.human_wait_ms, 1_800_000); // 30m total
        assert_eq!(b.pre_claim_human_wait_ms, 1_200_000); // 20m pre-claim
        assert_eq!(b.first_pass_ms, 1_800_000); // 10m post-claim human + 10m active + 10m gap

        let human_spans: Vec<&PhaseSpan> = b
            .spans
            .iter()
            .filter(|s| s.bucket == PhaseBucket::HumanWait)
            .collect();
        assert_eq!(human_spans.len(), 2);
        assert_eq!(human_spans[0].pass_kind, Some(SpanPassKind::PreClaim));
        assert_eq!(human_spans[0].duration_ms, 1_200_000);
        assert_eq!(human_spans[1].pass_kind, Some(SpanPassKind::FirstPass));
        assert_eq!(human_spans[1].duration_ms, 600_000);

        // Untracked GitHub-only issue: `has_runner_telemetry == false`, human_gate preserved as PreClaim.
        let untracked = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-untracked".to_string(),
            issue_number: Some(440),
            merged_at: None,
            closed_at: Some(dt("2026-12-15T11:00:00Z")),
            as_of: None,
            runner_events: Vec::new(),
            github_events: vec![
                gh_label(
                    "nh-u1",
                    440,
                    "labeled",
                    "needs-clarification",
                    "2026-12-15T10:10:00Z",
                ),
                gh_label(
                    "nh-u2",
                    440,
                    "unlabeled",
                    "needs-clarification",
                    "2026-12-15T10:40:00Z",
                ),
            ],
        });
        assert!(!untracked.has_runner_telemetry);
        assert_eq!(untracked.loop_cycles, Vec::new());
        assert_eq!(untracked.stage_executions.len(), 1);
        assert_eq!(untracked.stage_executions[0].node_id, "human_gate");
        assert_eq!(
            untracked.stage_executions[0].pass_kind,
            SpanPassKind::PreClaim
        );
        assert_eq!(untracked.stage_executions[0].wall_clock_ms, 1_800_000);
        assert_eq!(untracked.stage_executions[0].active_duration_ms, 0);
    }

    #[test]
    fn security_review_workflow_run_attribution_handles_standard_and_domain_events() {
        let sr_workflow = WorkflowId::new(SECURITY_REVIEW_WORKFLOW).expect("valid workflow");
        let agent = "octo-agent-carlos[bot]";
        let c_base = CorrelationContext {
            agent: agent.to_string(),
            repo: "octo/demo".to_string(),
            run_id: "sr-run-1".to_string(),
            workflow: Some(sr_workflow.clone()),
            ..Default::default()
        };
        let c_scan = CorrelationContext {
            stage: Some(StageId::new("security_scan").unwrap()),
            ..c_base.clone()
        };
        let c_verify = CorrelationContext {
            stage: Some(StageId::new("security_verify").unwrap()),
            ..c_base.clone()
        };

        // Case 1: Standard `stage.transition` + `copilot.completed` paired with `security_review.*`
        // (must NOT double-count `ai_credits` or `active_duration_ms`!).
        let proj = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: sr_workflow.clone(),
            unit_key: "wf-sec-001".to_string(),
            issue_number: None,
            merged_at: None,
            closed_at: None,
            as_of: Some(dt("2026-12-16T00:00:00Z")),
            runner_events: vec![
                ev(
                    SECURITY_REVIEW_STARTED,
                    &c_base,
                    "2026-12-15T12:00:00Z",
                    json!({"workflow_run_id": "wf-sec-001", "scan_model": "claude-opus-5.5", "verify_model": "gpt-5.3-codex"}),
                ),
                ev(
                    events::STAGE_TRANSITION,
                    &c_scan,
                    "2026-12-15T12:00:01Z",
                    json!({"from": null, "to": "security_scan"}),
                ),
                ev(
                    events::COPILOT_COMPLETED,
                    &c_scan,
                    "2026-12-15T12:02:01Z",
                    json!({"duration_ms": 120_000, "model": "claude-opus-5.5", "ai_credits": 3.2}),
                ),
                ev(
                    SECURITY_REVIEW_SCAN_COMPLETED,
                    &c_scan,
                    "2026-12-15T12:02:02Z",
                    json!({"workflow_run_id": "wf-sec-001", "duration_ms": 120_000, "ai_credits": 3.2}),
                ),
                ev(
                    events::STAGE_TRANSITION,
                    &c_verify,
                    "2026-12-15T12:02:05Z",
                    json!({"from": null, "to": "security_verify"}),
                ),
                ev(
                    events::COPILOT_COMPLETED,
                    &c_verify,
                    "2026-12-15T12:03:35Z",
                    json!({"duration_ms": 90_000, "model": "gpt-5.3-codex", "ai_credits": 2.1}),
                ),
                ev(
                    SECURITY_REVIEW_VERIFY_COMPLETED,
                    &c_verify,
                    "2026-12-15T12:03:36Z",
                    json!({"workflow_run_id": "wf-sec-001", "duration_ms": 90_000, "ai_credits": 2.1}),
                ),
                ev(
                    SECURITY_REVIEW_FINDING_FILED,
                    &c_base,
                    "2026-12-15T12:03:40Z",
                    json!({"workflow_run_id": "wf-sec-001", "target_kind": "advisory_draft"}),
                ),
                ev(
                    SECURITY_REVIEW_COMPLETED,
                    &c_base,
                    "2026-12-15T12:03:45Z",
                    json!({"workflow_run_id": "wf-sec-001", "filed_count": 1}),
                ),
            ],
            github_events: Vec::new(),
        });

        assert!(proj.has_runner_telemetry);
        assert_eq!(proj.workflow, sr_workflow);
        assert_eq!(proj.unit_key, "wf-sec-001");
        assert_eq!(proj.issue_number, None);
        assert_eq!(proj.loop_cycles, Vec::new());

        assert_eq!(proj.stage_executions.len(), 3);
        assert_eq!(proj.stage_executions[0].node_id, "security_scan");
        assert_eq!(proj.stage_executions[0].wall_clock_ms, 124_000);
        assert_eq!(proj.stage_executions[0].active_duration_ms, 120_000);
        assert_eq!(
            proj.stage_executions[0].model.as_deref(),
            Some("claude-opus-5.5")
        );
        assert!((proj.stage_executions[0].ai_credits - 3.2).abs() < 1e-9);

        assert_eq!(proj.stage_executions[1].node_id, "security_verify");
        assert_eq!(proj.stage_executions[1].wall_clock_ms, 95_000);
        assert_eq!(proj.stage_executions[1].active_duration_ms, 90_000);
        assert_eq!(
            proj.stage_executions[1].model.as_deref(),
            Some("gpt-5.3-codex")
        );
        assert!((proj.stage_executions[1].ai_credits - 2.1).abs() < 1e-9);

        assert_eq!(proj.stage_executions[2].node_id, "finding_filing");
        assert_eq!(proj.stage_executions[2].wall_clock_ms, 0);
        assert_eq!(proj.stage_executions[2].active_duration_ms, 0);

        let tr_pairs: Vec<(&str, &str, TopologyEdgeKind)> = proj
            .transitions
            .iter()
            .map(|t| (t.from_node.as_str(), t.to_node.as_str(), t.edge_kind))
            .collect();
        assert_eq!(
            tr_pairs,
            vec![
                (
                    "security_scan",
                    "security_verify",
                    TopologyEdgeKind::Forward
                ),
                (
                    "security_verify",
                    "finding_filing",
                    TopologyEdgeKind::Forward
                ),
            ]
        );

        // Case 2: Domain-event-only `security_review.*` stream (no `stage.transition` / `copilot.completed`).
        let domain_only = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: sr_workflow,
            unit_key: "wf-sec-002".to_string(),
            issue_number: None,
            merged_at: None,
            closed_at: None,
            as_of: None,
            runner_events: vec![
                ev(
                    SECURITY_REVIEW_STARTED,
                    &c_base,
                    "2026-12-15T13:00:00Z",
                    json!({"scan_model": "claude-opus-5.5", "verify_model": "gpt-5.3-codex"}),
                ),
                ev(
                    SECURITY_REVIEW_SCAN_COMPLETED,
                    &c_scan,
                    "2026-12-15T13:02:00Z",
                    json!({"duration_ms": 100_000, "ai_credits": 2.5}),
                ),
                ev(
                    SECURITY_REVIEW_VERIFY_COMPLETED,
                    &c_verify,
                    "2026-12-15T13:03:30Z",
                    json!({"duration_ms": 80_000, "ai_credits": 1.5}),
                ),
                ev(
                    SECURITY_REVIEW_COMPLETED,
                    &c_base,
                    "2026-12-15T13:03:35Z",
                    json!({"filed_count": 0}),
                ),
            ],
            github_events: Vec::new(),
        });
        assert_eq!(domain_only.stage_executions.len(), 2);
        assert_eq!(domain_only.stage_executions[0].node_id, "security_scan");
        assert_eq!(domain_only.stage_executions[0].active_duration_ms, 100_000);
        assert_eq!(
            domain_only.stage_executions[0].model.as_deref(),
            Some("claude-opus-5.5")
        );
        assert_eq!(domain_only.stage_executions[1].node_id, "security_verify");
        assert_eq!(domain_only.stage_executions[1].active_duration_ms, 80_000);
        assert_eq!(
            domain_only.stage_executions[1].model.as_deref(),
            Some("gpt-5.3-codex")
        );
        assert_eq!(domain_only.transitions.len(), 1);
        assert_eq!(domain_only.transitions[0].from_node, "security_scan");
        assert_eq!(domain_only.transitions[0].to_node, "security_verify");
    }

    #[test]
    fn custom_workflow_links_null_from_and_classifies_observed_backward_and_self_transitions() {
        let wf = WorkflowId::new("signal_synthesis").expect("valid custom workflow");
        let c = CorrelationContext {
            agent: "octo-agent-diego[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-custom".to_string(),
            workflow: Some(wf.clone()),
            ..Default::default()
        };

        let proj = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: wf,
            unit_key: "wf-custom-1".to_string(),
            issue_number: None,
            merged_at: None,
            closed_at: None,
            as_of: None,
            runner_events: vec![
                ev(
                    events::STAGE_TRANSITION,
                    &c,
                    "2026-12-15T14:00:00Z",
                    json!({"from": null, "to": "gather"}),
                ),
                ev(
                    events::COPILOT_COMPLETED,
                    &CorrelationContext {
                        stage: Some(StageId::new("gather").unwrap()),
                        ..c.clone()
                    },
                    "2026-12-15T14:01:00Z",
                    json!({"duration_ms": 60_000}),
                ),
                ev(
                    events::STAGE_TRANSITION,
                    &c,
                    "2026-12-15T14:01:00Z",
                    json!({"from": null, "to": "synthesize"}),
                ),
                ev(
                    events::STAGE_TRANSITION,
                    &c,
                    "2026-12-15T14:02:00Z",
                    json!({"from": "synthesize", "to": "synthesize"}),
                ),
                ev(
                    events::STAGE_TRANSITION,
                    &c,
                    "2026-12-15T14:03:00Z",
                    json!({"from": null, "to": "gather"}),
                ),
                ev(
                    events::COPILOT_COMPLETED,
                    &CorrelationContext {
                        stage: Some(StageId::new("gather").unwrap()),
                        ..c
                    },
                    "2026-12-15T14:04:00Z",
                    json!({"duration_ms": 60_000}),
                ),
            ],
            github_events: Vec::new(),
        });

        let edges: Vec<(&str, &str, TopologyEdgeKind)> = proj
            .transitions
            .iter()
            .map(|t| (t.from_node.as_str(), t.to_node.as_str(), t.edge_kind))
            .collect();
        assert_eq!(
            edges,
            vec![
                ("gather", "synthesize", TopologyEdgeKind::Forward),
                ("synthesize", "synthesize", TopologyEdgeKind::IntraPhaseLoop),
                ("synthesize", "gather", TopologyEdgeKind::BackwardLoop),
            ]
        );
    }

    #[test]
    fn local_gate_repair_runner_sequence_attributes_intra_phase_retries_without_backward_ci_fix() {
        let author = "octo-agent-alejandro[bot]";
        let reviewer = "octo-agent-beatriz[bot]";
        let c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(441),
            Some(510),
        );
        let c_ci_fix = base_corr(author, Some(Stage::CiFix.into()), Some(441), Some(510));
        let c_rev = base_corr(reviewer, Some(Stage::Review.into()), Some(441), Some(510));
        let c_fb = base_corr(author, Some(Stage::Feedback.into()), Some(441), Some(510));

        // Actual `run_local_check_gate` sequence: failed `runner_gate` -> `retry.checked`
        // (`local_fix_attempts`) -> `stage.transition(to = "ci_fix")` -> corrective
        // `copilot.completed(stage = "ci_fix")` -> follow-up `command.completed(stage = "ci_fix")`.
        let runner_events = vec![
            ev(
                events::WORK_CLAIMED,
                &c_impl,
                "2026-12-15T10:05:00Z",
                json!({"tier": 3}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_impl,
                "2026-12-15T10:05:00Z",
                json!({"from": null, "to": "implementation"}),
            ),
            // Initial implementation copilot: 10:05..10:08 (180s) -> FirstPass
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:08:00Z",
                json!({"duration_ms": 180_000, "model": "gemini-4-neon", "ai_credits": 0.4}),
            ),
            // Retry #1 in initial implementation: [10:08..10:11] (180s)
            ev(
                events::COMMAND_COMPLETED,
                &c_impl,
                "2026-12-15T10:09:00Z",
                json!({"source": "runner_gate", "passed": false, "exit_code": 1, "duration_ms": 60_000}),
            ),
            ev(
                events::RETRY_CHECKED,
                &c_impl,
                "2026-12-15T10:09:00Z",
                json!({"counter": "local_fix_attempts", "current": 0, "limit": 3, "exceeded": false}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_ci_fix,
                "2026-12-15T10:09:00Z",
                json!({"from": "implementation", "to": "ci_fix"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_ci_fix,
                "2026-12-15T10:11:00Z",
                json!({"duration_ms": 120_000, "model": "gemini-4-neon", "ai_credits": 0.3}),
            ),
            // Retry #2 in initial implementation: [10:11..10:14] (180s)
            ev(
                events::COMMAND_COMPLETED,
                &c_ci_fix,
                "2026-12-15T10:12:00Z",
                json!({"source": "runner_gate", "passed": false, "exit_code": 1, "duration_ms": 60_000}),
            ),
            ev(
                events::RETRY_CHECKED,
                &c_ci_fix,
                "2026-12-15T10:12:00Z",
                json!({"counter": "local_fix_attempts", "current": 1, "limit": 3, "exceeded": false}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_ci_fix,
                "2026-12-15T10:12:00Z",
                json!({"from": "ci_fix", "to": "ci_fix"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_ci_fix,
                "2026-12-15T10:13:00Z",
                json!({"duration_ms": 60_000, "model": "gemini-4-neon", "ai_credits": 0.2}),
            ),
            ev(
                events::COMMAND_COMPLETED,
                &c_ci_fix,
                "2026-12-15T10:14:00Z",
                json!({"source": "runner_gate", "passed": true, "exit_code": 0, "duration_ms": 60_000}),
            ),
            ev(
                events::PR_OPENED,
                &c_impl,
                "2026-12-15T10:14:00Z",
                json!({}),
            ),
            // Peer review requests changes -> opens `review_feedback` #1 at 10:16:00.
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:16:00Z",
                json!({"verdict": "REQUEST_CHANGES"}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_fb,
                "2026-12-15T10:17:00Z",
                json!({"from": null, "to": "feedback"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_fb,
                "2026-12-15T10:19:00Z",
                json!({"duration_ms": 120_000, "model": "gemini-4-neon", "ai_credits": 0.3}),
            ),
            // Nested local-gate repair inside `feedback` using actual runner `ci_fix` sequence:
            // [10:19..10:22] (180s) -> must NOT terminate `review_feedback` #1 or open `ci_fix`!
            ev(
                events::COMMAND_COMPLETED,
                &c_fb,
                "2026-12-15T10:20:00Z",
                json!({"source": "runner_gate", "passed": false, "exit_code": 1, "duration_ms": 60_000}),
            ),
            ev(
                events::RETRY_CHECKED,
                &c_fb,
                "2026-12-15T10:20:00Z",
                json!({"counter": "local_fix_attempts", "current": 0, "limit": 3, "exceeded": false}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_ci_fix,
                "2026-12-15T10:20:00Z",
                json!({"from": "feedback", "to": "ci_fix"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_ci_fix,
                "2026-12-15T10:21:00Z",
                json!({"duration_ms": 60_000, "model": "gemini-4-neon", "ai_credits": 0.1}),
            ),
            ev(
                events::COMMAND_COMPLETED,
                &c_ci_fix,
                "2026-12-15T10:22:00Z",
                json!({"source": "runner_gate", "passed": true, "exit_code": 0, "duration_ms": 60_000}),
            ),
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:25:00Z",
                json!({"verdict": "APPROVE"}),
            ),
            ev(
                events::PR_MERGED,
                &c_impl,
                "2026-12-15T10:30:00Z",
                json!({}),
            ),
        ];

        let b = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: Some(dt("2026-12-15T10:30:00Z")),
            closed_at: Some(dt("2026-12-15T10:30:00Z")),
            as_of: None,
            runner_events: runner_events.clone(),
            github_events: Vec::new(),
        });

        assert_timeline_invariants(&b);
        assert_eq!(b.backward_loop_cycles, 1);
        assert_eq!(b.intra_phase_loop_cycles, 3);
        assert!(
            b.loop_cycles.iter().all(|c| c.loop_id != "ci_fix"),
            "local-gate repair must never open a backward ci_fix loop: {:?}",
            b.loop_cycles
        );

        let fb_loop = b
            .loop_cycles
            .iter()
            .find(|c| c.loop_id == "review_feedback")
            .expect("enclosing review_feedback cycle");
        assert_eq!(fb_loop.started_at, dt("2026-12-15T10:16:00Z"));
        assert_eq!(fb_loop.ended_at, dt("2026-12-15T10:25:00Z"));
        assert_eq!(fb_loop.wall_clock_ms, 540_000);

        assert_eq!(b.intra_phase_loop_ms, 360_000);
        assert_eq!(b.backward_loop_ms, 540_000);
        assert_eq!(b.rework_active_agent_execution_ms, 300_000);
        assert_eq!(b.rework_ms, 300_000);

        // No spurious `ci_fix` visits or transitions.
        assert!(b.stage_executions.iter().all(|e| e.node_id != "ci_fix"));
        assert!(
            b.transitions
                .iter()
                .all(|t| t.from_node != "ci_fix" && t.to_node != "ci_fix")
        );

        // All 3 `local_checks -> local_checks` retry self-edges carry their cycle number.
        let retry_trs: Vec<(TopologyEdgeKind, Option<&str>, Option<u32>)> = b
            .transitions
            .iter()
            .filter(|t| t.from_node == "local_checks" && t.to_node == "local_checks")
            .map(|t| (t.edge_kind, t.loop_id.as_deref(), t.loop_cycle))
            .collect();
        assert_eq!(
            retry_trs,
            vec![
                (
                    TopologyEdgeKind::IntraPhaseLoop,
                    Some("local_check_retry"),
                    Some(1)
                ),
                (
                    TopologyEdgeKind::IntraPhaseLoop,
                    Some("local_check_retry"),
                    Some(2)
                ),
                (
                    TopologyEdgeKind::IntraPhaseLoop,
                    Some("local_check_retry"),
                    Some(3)
                ),
            ]
        );

        // Initial implementation spans split into FirstPass + IntraPhaseLoop #1/#2;
        // nested feedback repair stays BackwardLoop (`review_feedback` #1).
        let impl_spans: Vec<(&PhaseSpan, Option<SpanPassKind>)> = b
            .spans
            .iter()
            .filter(|s| s.stage.as_ref().map(StageId::as_str) == Some("implementation"))
            .map(|s| (s, s.pass_kind))
            .collect();
        assert_eq!(impl_spans.len(), 3);
        assert_eq!(impl_spans[0].1, Some(SpanPassKind::FirstPass));
        assert_eq!(impl_spans[1].1, Some(SpanPassKind::IntraPhaseLoop));
        assert_eq!(impl_spans[2].1, Some(SpanPassKind::IntraPhaseLoop));

        let fb_spans: Vec<&PhaseSpan> = b
            .spans
            .iter()
            .filter(|s| s.stage.as_ref().map(StageId::as_str) == Some("feedback"))
            .collect();
        assert_eq!(fb_spans.len(), 1);
        assert_eq!(fb_spans[0].pass_kind, Some(SpanPassKind::BackwardLoop));
        assert_eq!(fb_spans[0].loop_id.as_deref(), Some("review_feedback"));
        assert_eq!(fb_spans[0].duration_ms, 300_000);

        let proj = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-441".to_string(),
            issue_number: Some(441),
            merged_at: Some(dt("2026-12-15T10:30:00Z")),
            closed_at: Some(dt("2026-12-15T10:30:00Z")),
            as_of: None,
            runner_events,
            github_events: Vec::new(),
        });
        assert_eq!(proj.stage_executions, b.stage_executions);
        assert_eq!(proj.transitions, b.transitions);
        assert_eq!(proj.loop_cycles, b.loop_cycles);
    }

    #[test]
    fn tier2_historical_ci_and_stage5b_replay_reconcile_chronologically_without_spurious_transitions()
     {
        let author = "octo-agent-alejandro[bot]";
        let reviewer = "octo-agent-beatriz[bot]";
        let sha_v2 = "2".repeat(40);
        let c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(442),
            Some(511),
        );
        let mut c_fb = base_corr(author, Some(Stage::Feedback.into()), Some(442), Some(511));
        c_fb.head_sha = Some(sha_v2.clone());
        let mut c_rev = base_corr(reviewer, Some(Stage::Review.into()), Some(442), Some(511));
        c_rev.head_sha = Some(sha_v2.clone());
        let mut c_ci_watch = base_corr(author, Some(Stage::CiFix.into()), Some(442), Some(511));
        c_ci_watch.head_sha = Some(sha_v2.clone());

        for (ci_started_at, ci_completed_at, wait_ms, expected_ci_wait_ms) in [
            (
                "2026-12-15T10:18:00.000Z",
                "2026-12-15T10:21:00.000Z",
                180_000u64,
                180_000u64,
            ),
            (
                "2026-12-15T10:18:00.000Z",
                "2026-12-15T10:18:00.000Z",
                0u64,
                0u64,
            ),
        ] {
            let runner_events = vec![
                ev(
                    events::WORK_CLAIMED,
                    &c_impl,
                    "2026-12-15T10:05:00Z",
                    json!({"tier": 3}),
                ),
                ev(
                    events::STAGE_TRANSITION,
                    &c_impl,
                    "2026-12-15T10:05:00Z",
                    json!({"from": null, "to": "implementation"}),
                ),
                ev(
                    events::COPILOT_COMPLETED,
                    &c_impl,
                    "2026-12-15T10:08:00Z",
                    json!({"duration_ms": 180_000}),
                ),
                ev(
                    events::PR_OPENED,
                    &c_impl,
                    "2026-12-15T10:08:00Z",
                    json!({}),
                ),
                ev(
                    events::REVIEW_SUBMITTED,
                    &c_rev,
                    "2026-12-15T10:12:00Z",
                    json!({"verdict": "REQUEST_CHANGES"}),
                ),
                // Feedback push (no `pr.opened` event because PR is already open):
                ev(
                    events::STAGE_TRANSITION,
                    &c_fb,
                    "2026-12-15T10:15:00Z",
                    json!({"from": null, "to": "feedback"}),
                ),
                ev(
                    events::COPILOT_COMPLETED,
                    &c_fb,
                    "2026-12-15T10:17:00Z",
                    json!({"duration_ms": 120_000}),
                ),
                ev(
                    events::COMMAND_COMPLETED,
                    &c_fb,
                    "2026-12-15T10:18:00Z",
                    json!({"source": "runner_gate", "passed": true, "exit_code": 0, "duration_ms": 60_000}),
                ),
                // Tier 2 reviewer claims PR at 10:23:00 BEFORE emitting its historical CI
                // observation covering `[ci_started_at, ci_completed_at]`.
                ev(
                    events::WORK_CLAIMED,
                    &c_rev,
                    "2026-12-15T10:23:00Z",
                    json!({"tier": 2, "target_type": "pr", "queue_wait_ms": 120_000}),
                ),
                ev(
                    events::CI_RUN_COMPLETED,
                    &c_rev,
                    "2026-12-15T10:23:01Z",
                    json!({
                        "branch_context": "pr",
                        "source": "tier2_review_claim",
                        "ci_started_at": ci_started_at,
                        "ci_completed_at": ci_completed_at,
                        "wait_ms": wait_ms,
                        "outcome": "passed"
                    }),
                ),
                ev(
                    events::COPILOT_COMPLETED,
                    &c_rev,
                    "2026-12-15T10:25:00Z",
                    json!({"duration_ms": 120_000}),
                ),
                ev(
                    events::REVIEW_SUBMITTED,
                    &c_rev,
                    "2026-12-15T10:25:00Z",
                    json!({"verdict": "APPROVE"}),
                ),
                // Stage 5b replays the exact same CI window after approval (with
                // `current_visit == None`).
                ev(
                    events::CI_RUN_COMPLETED,
                    &c_ci_watch,
                    "2026-12-15T10:25:30Z",
                    json!({
                        "branch_context": "pr",
                        "ci_started_at": ci_started_at,
                        "ci_completed_at": ci_completed_at,
                        "wait_ms": wait_ms,
                        "outcome": "passed"
                    }),
                ),
                ev(
                    events::PR_MERGED,
                    &c_impl,
                    "2026-12-15T10:26:00Z",
                    json!({}),
                ),
            ];

            let b = decompose_issue_timeline(&TimelineDecompositionInput {
                issue_created_at: dt("2026-12-15T10:00:00Z"),
                triage_completed_at: None,
                merged_at: Some(dt("2026-12-15T10:26:00Z")),
                closed_at: Some(dt("2026-12-15T10:26:00Z")),
                as_of: None,
                runner_events: runner_events.clone(),
                github_events: Vec::new(),
            });

            assert_timeline_invariants(&b);
            assert_eq!(b.remote_ci_wait_ms, expected_ci_wait_ms);
            assert_eq!(b.rework_remote_ci_wait_ms, expected_ci_wait_ms);

            // Preceding `local_checks` visit must close at CI start (10:18), NOT swallow [10:18..10:21].
            let local_check = b
                .stage_executions
                .iter()
                .find(|e| e.node_id == "local_checks")
                .expect("local_checks visit");
            assert_eq!(local_check.started_at, dt("2026-12-15T10:17:00Z"));
            assert_eq!(local_check.ended_at, dt("2026-12-15T10:18:00Z"));
            assert_eq!(local_check.wall_clock_ms, 60_000);
            assert_eq!(local_check.active_duration_ms, 60_000);

            let edges: Vec<(&str, &str)> = b
                .transitions
                .iter()
                .map(|t| (t.from_node.as_str(), t.to_node.as_str()))
                .collect();
            assert_eq!(
                edges,
                vec![
                    ("claim", "implementation"),
                    ("implementation", "remote_ci"),
                    ("remote_ci", "review"),
                    ("review", "feedback"),
                    ("feedback", "local_checks"),
                    ("local_checks", "remote_ci"),
                    ("remote_ci", "review_queue"),
                    ("review_queue", "review"),
                    ("review", "merge"),
                ],
                "unexpected edges for CI window [{ci_started_at}, {ci_completed_at}]"
            );
            assert!(
                !edges.contains(&("review", "remote_ci")),
                "Stage 5b replay must not emit spurious backward review -> remote_ci edge"
            );
            assert!(
                edges.contains(&("review", "merge")),
                "review -> merge edge must be preserved"
            );

            let proj = attribute_workflow_unit(&WorkflowUnitAttributionInput {
                repo: "octo/demo".to_string(),
                workflow: WorkflowId::feature_delivery(),
                unit_key: "trace-442".to_string(),
                issue_number: Some(442),
                merged_at: Some(dt("2026-12-15T10:26:00Z")),
                closed_at: Some(dt("2026-12-15T10:26:00Z")),
                as_of: None,
                runner_events,
                github_events: Vec::new(),
            });
            assert_eq!(proj.stage_executions, b.stage_executions);
            assert_eq!(proj.transitions, b.transitions);
            assert_eq!(proj.loop_cycles, b.loop_cycles);
        }
    }

    #[test]
    fn tier1_reclaim_wait_does_not_change_timeline_or_workflow_attribution() {
        let reviewer = base_corr("peer", Some(Stage::Review.into()), Some(443), Some(512));
        let author = base_corr("author", None, Some(443), Some(512));
        let calculate = |runner_events: Vec<LogRecord>| {
            let merged_at = Some(dt("2026-12-15T10:20:00Z"));
            let timeline = decompose_issue_timeline(&TimelineDecompositionInput {
                issue_created_at: dt("2026-12-15T10:00:00Z"),
                triage_completed_at: None,
                merged_at,
                closed_at: None,
                as_of: None,
                runner_events: runner_events.clone(),
                github_events: vec![],
            });
            let unit = attribute_workflow_unit(&WorkflowUnitAttributionInput {
                repo: "octo/demo".into(),
                workflow: WorkflowId::feature_delivery(),
                unit_key: "trace-443".into(),
                issue_number: Some(443),
                merged_at,
                closed_at: None,
                as_of: None,
                runner_events,
                github_events: vec![],
            });
            (timeline, unit)
        };
        for corr in [&reviewer, &author] {
            let mut records = vec![
                ev(
                    events::WORK_CLAIMED,
                    &author,
                    "2026-12-15T10:01:00Z",
                    json!({"target_type":"issue","tier":3}),
                ),
                ev(
                    events::WORK_CLAIMED,
                    &reviewer,
                    "2026-12-15T10:05:00Z",
                    json!({"target_type":"pr","tier":2,"queue_wait_ms":60_000}),
                ),
                ev(
                    events::WORK_CLAIMED,
                    &reviewer,
                    "2026-12-15T10:10:00Z",
                    json!({"target_type":"pr","queue_wait_ms":120_000}),
                ),
                ev(
                    events::WORK_CLAIMED,
                    corr,
                    "2026-12-15T10:15:00Z",
                    json!({"target_type":"pr","tier":1}),
                ),
            ];
            let baseline = calculate(records.clone());
            assert_eq!(baseline.0.peer_review_queue_wait_ms, 180_000);
            let fields = &mut records.last_mut().unwrap().fields;
            fields.insert("wait_trigger".into(), json!("review_submitted"));
            fields.insert("queue_wait_ms".into(), json!(90_000));
            assert_eq!(calculate(records), baseline);
        }
    }

    #[test]
    fn first_event_tier2_review_claim_without_github_events_preserves_review_queue_in_both_calculators()
     {
        let reviewer = "octo-agent-beatriz[bot]";
        let c_rev = base_corr(reviewer, Some(Stage::Review.into()), Some(443), Some(512));

        let runner_events = vec![
            ev(
                events::WORK_CLAIMED,
                &c_rev,
                "2026-12-15T10:15:00Z",
                json!({"tier": 2, "target_type": "pr", "queue_wait_ms": 180_000}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_rev,
                "2026-12-15T10:17:00Z",
                json!({"duration_ms": 120_000, "model": "gpt-5.3-codex"}),
            ),
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:17:00Z",
                json!({"verdict": "APPROVE"}),
            ),
            ev(events::PR_MERGED, &c_rev, "2026-12-15T10:20:00Z", json!({})),
        ];

        let timeline = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: Some(dt("2026-12-15T10:20:00Z")),
            closed_at: Some(dt("2026-12-15T10:20:00Z")),
            as_of: None,
            runner_events: runner_events.clone(),
            github_events: Vec::new(),
        });
        assert_timeline_invariants(&timeline);
        assert_eq!(timeline.peer_review_queue_wait_ms, 180_000);

        let unit = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-443".to_string(),
            issue_number: Some(443),
            merged_at: Some(dt("2026-12-15T10:20:00Z")),
            closed_at: Some(dt("2026-12-15T10:20:00Z")),
            as_of: None,
            runner_events,
            github_events: Vec::new(),
        });

        let timeline_queue = timeline
            .stage_executions
            .iter()
            .find(|e| e.node_id == "review_queue")
            .expect("timeline review_queue visit");
        let unit_queue = unit
            .stage_executions
            .iter()
            .find(|e| e.node_id == "review_queue")
            .expect("workflow-unit review_queue visit");
        assert_eq!(unit_queue, timeline_queue);
        assert_eq!(unit_queue.started_at, dt("2026-12-15T10:12:00Z"));
        assert_eq!(unit_queue.ended_at, dt("2026-12-15T10:15:00Z"));
        assert_eq!(unit_queue.wall_clock_ms, 180_000);
        assert_eq!(unit_queue.active_duration_ms, 0);
        assert_eq!(unit_queue.pass_kind, SpanPassKind::PreClaim);

        assert_eq!(unit.stage_executions, timeline.stage_executions);
        assert_eq!(unit.transitions, timeline.transitions);
        assert_eq!(unit.loop_cycles, timeline.loop_cycles);
    }

    #[test]
    fn active_unit_as_of_cutoff_excludes_future_transitions_and_completions_in_both_calculators() {
        let author = "octo-agent-alejandro[bot]";
        let reviewer = "octo-agent-beatriz[bot]";
        let c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(444),
            Some(513),
        );
        let c_rev = base_corr(reviewer, Some(Stage::Review.into()), Some(444), Some(513));

        let runner_events = vec![
            ev(
                events::WORK_CLAIMED,
                &c_impl,
                "2026-12-15T10:00:00Z",
                json!({"tier": 3}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_impl,
                "2026-12-15T10:00:00Z",
                json!({"from": null, "to": "implementation"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:03:00Z",
                json!({"duration_ms": 120_000, "model": "gemini-4-neon"}),
            ),
            // Events strictly beyond the `as_of` snapshot at 10:05:00Z:
            ev(
                events::STAGE_TRANSITION,
                &c_rev,
                "2026-12-15T10:10:00Z",
                json!({"from": "implementation", "to": "review"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_rev,
                "2026-12-15T10:12:00Z",
                json!({"duration_ms": 120_000, "model": "gpt-5.3-codex"}),
            ),
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:12:00Z",
                json!({"verdict": "REQUEST_CHANGES"}),
            ),
        ];

        let snapshot = dt("2026-12-15T10:05:00Z");

        let timeline = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T09:55:00Z"),
            triage_completed_at: None,
            merged_at: None,
            closed_at: None,
            as_of: Some(snapshot),
            runner_events: runner_events.clone(),
            github_events: Vec::new(),
        });
        assert_timeline_invariants(&timeline);

        let unit = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-444".to_string(),
            issue_number: Some(444),
            merged_at: None,
            closed_at: None,
            as_of: Some(snapshot),
            runner_events,
            github_events: Vec::new(),
        });

        assert_eq!(unit.stage_executions, timeline.stage_executions);
        assert_eq!(unit.transitions, timeline.transitions);
        assert_eq!(unit.loop_cycles, timeline.loop_cycles);

        let impl_visit = unit
            .stage_executions
            .iter()
            .find(|e| e.node_id == "implementation")
            .expect("implementation visit");
        assert_eq!(impl_visit.started_at, dt("2026-12-15T10:00:00Z"));
        assert_eq!(impl_visit.ended_at, snapshot);
        assert_eq!(impl_visit.wall_clock_ms, 300_000);
        assert_eq!(impl_visit.active_duration_ms, 120_000);

        assert!(
            unit.stage_executions.iter().all(|e| e.ended_at <= snapshot),
            "no stage visit may extend beyond active as_of cutoff: {:?}",
            unit.stage_executions
        );
        assert!(
            unit.transitions.iter().all(|t| t.occurred_at <= snapshot),
            "no transition may occur beyond active as_of cutoff: {:?}",
            unit.transitions
        );
        assert_eq!(unit.transitions.len(), 1);
        assert_eq!(unit.transitions[0].from_node, "claim");
        assert_eq!(unit.transitions[0].to_node, "implementation");
        assert_eq!(unit.loop_cycles, Vec::new());
    }

    #[test]
    fn same_sha_transient_flake_ci_rerun_with_overlapping_interval_closes_ci_fix_loop() {
        let author = "octo-agent-alejandro[bot]";
        let reviewer = "octo-agent-beatriz[bot]";
        let sha_v1 = "a".repeat(40);
        let mut c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(445),
            Some(514),
        );
        c_impl.head_sha = Some(sha_v1.clone());
        let mut c_ci_fix = base_corr(author, Some(Stage::CiFix.into()), Some(445), Some(514));
        c_ci_fix.head_sha = Some(sha_v1.clone());
        let mut c_rev = base_corr(reviewer, Some(Stage::Review.into()), Some(445), Some(514));
        c_rev.head_sha = Some(sha_v1.clone());

        let runner_events = vec![
            ev(
                events::WORK_CLAIMED,
                &c_impl,
                "2026-12-15T10:05:00Z",
                json!({"tier": 3}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_impl,
                "2026-12-15T10:05:00Z",
                json!({"from": null, "to": "implementation"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:08:00Z",
                json!({"duration_ms": 180_000, "model": "gemini-4-neon"}),
            ),
            ev(
                events::PR_OPENED,
                &c_impl,
                "2026-12-15T10:08:00Z",
                json!({}),
            ),
            // Initial failing CI observation on `sha_v1`: earliest_start=10:08, latest_completed=10:11.
            ev(
                events::CI_RUN_COMPLETED,
                &c_ci_fix,
                "2026-12-15T10:11:00Z",
                json!({
                    "branch_context": "pr",
                    "ci_started_at": "2026-12-15T10:08:00.000Z",
                    "ci_completed_at": "2026-12-15T10:11:00.000Z",
                    "wait_ms": 180_000,
                    "outcome": "failed",
                    "failed_count": 1
                }),
            ),
            // Stage 5 enters `ci_fix`, classifies transient flake, and reruns failed jobs without changing HEAD.
            ev(
                events::STAGE_TRANSITION,
                &c_ci_fix,
                "2026-12-15T10:11:30Z",
                json!({"from": "remote_ci", "to": "ci_fix"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_ci_fix,
                "2026-12-15T10:13:00Z",
                json!({"duration_ms": 90_000, "model": "gemini-4-neon"}),
            ),
            // Same-SHA rerun passes at 10:16:00; previously passing check preserves earliest_start=10:08:00.
            ev(
                events::CI_RUN_COMPLETED,
                &c_ci_fix,
                "2026-12-15T10:16:00Z",
                json!({
                    "branch_context": "pr",
                    "ci_started_at": "2026-12-15T10:08:00.000Z",
                    "ci_completed_at": "2026-12-15T10:16:00.000Z",
                    "wait_ms": 480_000,
                    "outcome": "passed",
                    "failed_count": 0
                }),
            ),
            // Tier 2 peer review approves cleanly on first pass after rerun succeeds.
            ev(
                events::WORK_CLAIMED,
                &c_rev,
                "2026-12-15T10:18:00Z",
                json!({"tier": 2, "target_type": "pr", "queue_wait_ms": 120_000}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_rev,
                "2026-12-15T10:20:00Z",
                json!({"duration_ms": 120_000, "model": "gpt-5.3-codex"}),
            ),
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:20:00Z",
                json!({"verdict": "APPROVE"}),
            ),
            // Stage 5b replays the exact same passing rerun snapshot after approval (must still be deduplicated).
            ev(
                events::CI_RUN_COMPLETED,
                &c_ci_fix,
                "2026-12-15T10:21:00Z",
                json!({
                    "branch_context": "pr",
                    "ci_started_at": "2026-12-15T10:08:00.000Z",
                    "ci_completed_at": "2026-12-15T10:16:00.000Z",
                    "wait_ms": 480_000,
                    "outcome": "passed",
                    "failed_count": 0
                }),
            ),
            ev(
                events::PR_MERGED,
                &c_impl,
                "2026-12-15T10:22:00Z",
                json!({}),
            ),
        ];

        let timeline = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: Some(dt("2026-12-15T10:22:00Z")),
            closed_at: Some(dt("2026-12-15T10:22:00Z")),
            as_of: None,
            runner_events: runner_events.clone(),
            github_events: Vec::new(),
        });
        assert_timeline_invariants(&timeline);

        assert_eq!(timeline.backward_loop_cycles, 1);
        assert_eq!(timeline.intra_phase_loop_cycles, 0);
        assert_eq!(timeline.loop_cycles.len(), 1);
        let ci_loop = &timeline.loop_cycles[0];
        assert_eq!(ci_loop.loop_id, LOOP_CI_FIX);
        assert_eq!(ci_loop.started_at, dt("2026-12-15T10:11:30Z"));
        assert_eq!(
            ci_loop.ended_at,
            dt("2026-12-15T10:16:00Z"),
            "ci_fix loop must close at the advancing same-SHA rerun completion"
        );
        assert_eq!(ci_loop.wall_clock_ms, 270_000);
        assert_eq!(ci_loop.active_duration_ms, 90_000);

        // Rework must cover only [10:11:30, 10:16:00] (90s active + 180s rerun CI), not post-rerun review.
        assert_eq!(timeline.backward_loop_ms, 270_000);
        assert_eq!(timeline.rework_active_agent_execution_ms, 90_000);
        assert_eq!(timeline.rework_remote_ci_wait_ms, 180_000);
        assert_eq!(timeline.rework_peer_review_queue_wait_ms, 0);
        assert_eq!(timeline.rework_ms, 270_000);

        // `ci_fix` visit closes cleanly at 10:13:00 and transitions to `remote_ci` (no spurious replay edge).
        let ci_fix_visit = timeline
            .stage_executions
            .iter()
            .find(|e| e.node_id == "ci_fix")
            .expect("ci_fix visit");
        assert_eq!(ci_fix_visit.started_at, dt("2026-12-15T10:11:30Z"));
        assert_eq!(ci_fix_visit.ended_at, dt("2026-12-15T10:13:00Z"));
        assert_eq!(ci_fix_visit.wall_clock_ms, 90_000);
        assert_eq!(ci_fix_visit.active_duration_ms, 90_000);

        let edges: Vec<(&str, &str)> = timeline
            .transitions
            .iter()
            .map(|t| (t.from_node.as_str(), t.to_node.as_str()))
            .collect();
        assert_eq!(
            edges,
            vec![
                ("claim", "implementation"),
                ("implementation", "remote_ci"),
                ("remote_ci", "ci_fix"),
                ("ci_fix", "remote_ci"),
                ("remote_ci", "review_queue"),
                ("review_queue", "review"),
                ("review", "merge"),
            ]
        );

        let unit = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-445".to_string(),
            issue_number: Some(445),
            merged_at: Some(dt("2026-12-15T10:22:00Z")),
            closed_at: Some(dt("2026-12-15T10:22:00Z")),
            as_of: None,
            runner_events,
            github_events: Vec::new(),
        });
        assert_eq!(unit.stage_executions, timeline.stage_executions);
        assert_eq!(unit.transitions, timeline.transitions);
        assert_eq!(unit.loop_cycles, timeline.loop_cycles);
    }

    #[test]
    fn missing_claim_partial_trace_preserves_observed_loop_timestamps_while_untracked_stays_pre_claim()
     {
        let author = "octo-agent-alejandro[bot]";
        let reviewer = "octo-agent-beatriz[bot]";
        let c_fb = base_corr(author, Some(Stage::Feedback.into()), Some(446), Some(515));
        let c_rev = base_corr(reviewer, Some(Stage::Review.into()), Some(446), Some(515));

        // Partial trace without a captured `work.claimed` event, containing both a backward
        // `review_feedback` cycle [10:05, 10:15] and an intra-phase `local_check_retry` [10:07, 10:11].
        let runner_events = vec![
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:05:00Z",
                json!({"verdict": "REQUEST_CHANGES"}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_fb,
                "2026-12-15T10:07:00Z",
                json!({"from": null, "to": "feedback"}),
            ),
            ev(
                events::COMMAND_COMPLETED,
                &c_fb,
                "2026-12-15T10:08:00Z",
                json!({"source": "runner_gate", "passed": false, "exit_code": 1, "duration_ms": 60_000}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_fb,
                "2026-12-15T10:10:00Z",
                json!({"duration_ms": 120_000, "model": "gemini-4-neon"}),
            ),
            ev(
                events::COMMAND_COMPLETED,
                &c_fb,
                "2026-12-15T10:11:00Z",
                json!({"source": "runner_gate", "passed": true, "exit_code": 0, "duration_ms": 60_000}),
            ),
            ev(
                events::REVIEW_SUBMITTED,
                &c_rev,
                "2026-12-15T10:15:00Z",
                json!({"verdict": "APPROVE"}),
            ),
        ];

        let snapshot = dt("2026-12-15T10:20:00Z");

        let timeline = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: None,
            closed_at: None,
            as_of: Some(snapshot),
            runner_events: runner_events.clone(),
            github_events: Vec::new(),
        });
        assert_timeline_invariants(&timeline);

        let unit = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-446".to_string(),
            issue_number: Some(446),
            merged_at: None,
            closed_at: None,
            as_of: Some(snapshot),
            runner_events,
            github_events: Vec::new(),
        });

        assert_eq!(unit.loop_cycles, timeline.loop_cycles);
        assert_eq!(unit.loop_cycles.len(), 2);

        let rf = unit
            .loop_cycles
            .iter()
            .find(|c| c.loop_id == LOOP_REVIEW_FEEDBACK)
            .expect("review_feedback cycle");
        assert_eq!(rf.started_at, dt("2026-12-15T10:05:00Z"));
        assert_eq!(rf.ended_at, dt("2026-12-15T10:15:00Z"));
        assert_eq!(rf.wall_clock_ms, 600_000);
        assert_eq!(rf.active_duration_ms, 240_000);

        let retry = unit
            .loop_cycles
            .iter()
            .find(|c| c.loop_id == LOOP_LOCAL_CHECK_RETRY)
            .expect("local_check_retry cycle");
        assert_eq!(retry.started_at, dt("2026-12-15T10:07:00Z"));
        assert_eq!(retry.ended_at, dt("2026-12-15T10:11:00Z"));
        assert_eq!(retry.wall_clock_ms, 240_000);
        assert_eq!(retry.active_duration_ms, 240_000);

        // GitHub-only unclaimed issue must still classify pre-claim human waits as `PreClaim`.
        let gh_only = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-446-gh-only".to_string(),
            issue_number: Some(446),
            merged_at: None,
            closed_at: None,
            as_of: Some(snapshot),
            runner_events: Vec::new(),
            github_events: vec![
                gh_label(
                    "nh-mc1",
                    446,
                    "labeled",
                    "needs-clarification",
                    "2026-12-15T10:02:00Z",
                ),
                gh_label(
                    "nh-mc2",
                    446,
                    "unlabeled",
                    "needs-clarification",
                    "2026-12-15T10:12:00Z",
                ),
            ],
        });
        assert!(!gh_only.has_runner_telemetry);
        assert_eq!(gh_only.stage_executions.len(), 1);
        assert_eq!(gh_only.stage_executions[0].node_id, "human_gate");
        assert_eq!(
            gh_only.stage_executions[0].pass_kind,
            SpanPassKind::PreClaim
        );
        assert_eq!(gh_only.stage_executions[0].wall_clock_ms, 600_000);
    }

    #[test]
    fn security_review_workflow_run_as_of_cutoff_excludes_future_verification_and_completion() {
        let sr_workflow = WorkflowId::new(SECURITY_REVIEW_WORKFLOW).expect("valid workflow");
        let agent = "octo-agent-carlos[bot]";
        let c_base = CorrelationContext {
            agent: agent.to_string(),
            repo: "octo/demo".to_string(),
            run_id: "sec-run-cutoff-1".to_string(),
            workflow: Some(sr_workflow.clone()),
            ..CorrelationContext::default()
        };
        let mut c_scan = c_base.clone();
        c_scan.stage = Some(StageId::new("security_scan").expect("stage"));
        let mut c_verify = c_base.clone();
        c_verify.stage = Some(StageId::new("security_verify").expect("stage"));

        let base_events = vec![
            ev(
                SECURITY_REVIEW_STARTED,
                &c_base,
                "2026-12-15T10:00:00Z",
                json!({"scan_model": "gemini-4-neon", "verify_model": "gpt-5.3-codex"}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_scan,
                "2026-12-15T10:00:00Z",
                json!({"from": null, "to": "security_scan"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_scan,
                "2026-12-15T10:03:00Z",
                json!({"duration_ms": 180_000, "model": "gemini-4-neon"}),
            ),
            ev(
                SECURITY_REVIEW_SCAN_COMPLETED,
                &c_scan,
                "2026-12-15T10:03:00Z",
                json!({"duration_ms": 180_000}),
            ),
            // Events strictly beyond the `as_of` cutoff at 10:04:00Z:
            ev(
                events::STAGE_TRANSITION,
                &c_verify,
                "2026-12-15T10:06:00Z",
                json!({"from": "security_scan", "to": "security_verify"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_verify,
                "2026-12-15T10:08:00Z",
                json!({"duration_ms": 120_000, "model": "gpt-5.3-codex"}),
            ),
            ev(
                SECURITY_REVIEW_VERIFY_COMPLETED,
                &c_verify,
                "2026-12-15T10:08:00Z",
                json!({"duration_ms": 120_000}),
            ),
            ev(
                SECURITY_REVIEW_FINDING_FILED,
                &c_base,
                "2026-12-15T10:09:00Z",
                json!({}),
            ),
        ];

        let mut completed_events = base_events.clone();
        completed_events.push(ev(
            SECURITY_REVIEW_COMPLETED,
            &c_base,
            "2026-12-15T10:10:00Z",
            json!({"filed_count": 1}),
        ));

        let mut failed_events = base_events;
        failed_events.push(ev(
            SECURITY_REVIEW_FAILED,
            &c_base,
            "2026-12-15T10:10:00Z",
            json!({"reason": "verifier_timeout"}),
        ));

        let cutoff = dt("2026-12-15T10:04:00Z");

        for (label, events_case) in [
            ("completed", completed_events.clone()),
            ("failed", failed_events),
        ] {
            let snap = attribute_workflow_unit(&WorkflowUnitAttributionInput {
                repo: "octo/demo".to_string(),
                workflow: sr_workflow.clone(),
                unit_key: format!("sec-run-cutoff-{label}"),
                issue_number: None,
                merged_at: None,
                closed_at: None,
                as_of: Some(cutoff),
                runner_events: events_case,
                github_events: Vec::new(),
            });

            assert_eq!(
                snap.stage_executions.len(),
                1,
                "{label}: snapshot before verification must contain only security_scan: {:?}",
                snap.stage_executions
            );
            assert_eq!(snap.stage_executions[0].node_id, "security_scan");
            assert_eq!(
                snap.stage_executions[0].started_at,
                dt("2026-12-15T10:00:00Z")
            );
            assert_eq!(snap.stage_executions[0].ended_at, cutoff);
            assert_eq!(snap.stage_executions[0].wall_clock_ms, 240_000);
            assert_eq!(snap.stage_executions[0].active_duration_ms, 180_000);
            assert!(
                snap.transitions.is_empty(),
                "{label}: no future transitions may appear before cutoff: {:?}",
                snap.transitions
            );
        }

        // A snapshot taken after completion still caps at the terminal completion timestamp (10:10:00Z).
        let post_complete = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: sr_workflow,
            unit_key: "sec-run-cutoff-after".to_string(),
            issue_number: None,
            merged_at: None,
            closed_at: None,
            as_of: Some(dt("2026-12-15T10:15:00Z")),
            runner_events: completed_events,
            github_events: Vec::new(),
        });
        let nodes: Vec<&str> = post_complete
            .stage_executions
            .iter()
            .map(|e| e.node_id.as_str())
            .collect();
        assert_eq!(
            nodes,
            vec!["security_scan", "security_verify", "finding_filing"]
        );
        assert!(
            post_complete
                .stage_executions
                .iter()
                .all(|e| e.ended_at <= dt("2026-12-15T10:10:00Z"))
        );
    }

    #[test]
    fn stage_completed_followup_visit_merges_overlap_and_supports_orchestration_only_followup() {
        let author = "octo-agent-alejandro[bot]";
        let c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(540),
            Some(558),
        );
        let c_followup = base_corr(author, Some(Stage::Followup.into()), Some(540), Some(558));
        let merged = dt("2026-12-15T10:20:00Z");

        // Case A: Orchestration-only Stage 7 followup (no copilot.completed event).
        let orch_only_events = vec![
            ev(
                events::WORK_CLAIMED,
                &c_impl,
                "2026-12-15T10:05:00Z",
                json!({"tier": 3}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:08:00Z",
                json!({"duration_ms": 180_000, "ai_credits": 1.25}),
            ),
            ev(
                events::PR_MERGED,
                &c_impl,
                "2026-12-15T10:20:00Z",
                json!({}),
            ),
            ev(
                events::STAGE_COMPLETED,
                &c_followup,
                "2026-12-15T10:20:25Z",
                json!({
                    "phase": "cleanup",
                    "started_at": "2026-12-15T10:20:10Z",
                    "completed_at": "2026-12-15T10:20:25Z",
                    "duration_ms": 15_000
                }),
            ),
        ];

        let orch_timeline = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: orch_only_events.clone(),
            github_events: Vec::new(),
        });
        assert_timeline_invariants(&orch_timeline);
        assert_eq!(orch_timeline.post_merge_agent_execution_ms, 15_000);

        let followup = orch_timeline
            .stage_executions
            .iter()
            .find(|s| s.node_id == "followup")
            .expect("orchestration-only followup must record a stage visit");
        assert_eq!(followup.pass_kind, SpanPassKind::FirstPass);
        assert_eq!(followup.stage, Some(StageId::from(Stage::Followup)));
        assert_eq!(followup.started_at, dt("2026-12-15T10:20:10Z"));
        assert_eq!(followup.ended_at, dt("2026-12-15T10:20:25Z"));
        assert_eq!(followup.wall_clock_ms, 15_000);
        assert_eq!(followup.active_duration_ms, 15_000);
        assert!((followup.ai_credits - 0.0).abs() < f64::EPSILON);
        assert!(
            orch_timeline
                .transitions
                .iter()
                .any(|t| t.from_node == "merge" && t.to_node == "followup")
        );

        let orch_unit = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-540-orch-only".to_string(),
            issue_number: Some(540),
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: orch_only_events.clone(),
            github_events: Vec::new(),
        });
        assert_eq!(orch_unit.stage_executions, orch_timeline.stage_executions);
        assert_eq!(orch_unit.transitions, orch_timeline.transitions);
        assert_eq!(orch_unit.loop_cycles, orch_timeline.loop_cycles);

        // Case B: Overlapping Stage 7 orchestration (10:20:10..10:20:25) + Copilot (10:20:20..10:21:00).
        let mut overlap_events = orch_only_events;
        overlap_events.push(ev(
            events::COPILOT_COMPLETED,
            &c_followup,
            "2026-12-15T10:21:00Z",
            json!({"duration_ms": 40_000, "ai_credits": 0.5}),
        ));

        let overlap_timeline = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: overlap_events.clone(),
            github_events: Vec::new(),
        });
        assert_timeline_invariants(&overlap_timeline);
        assert_eq!(overlap_timeline.post_merge_agent_execution_ms, 50_000);

        let overlap_followup = overlap_timeline
            .stage_executions
            .iter()
            .find(|s| s.node_id == "followup")
            .expect("overlapping followup visit recorded");
        assert_eq!(overlap_followup.started_at, dt("2026-12-15T10:20:10Z"));
        assert_eq!(overlap_followup.ended_at, dt("2026-12-15T10:21:00Z"));
        assert_eq!(overlap_followup.wall_clock_ms, 50_000);
        assert_eq!(overlap_followup.active_duration_ms, 50_000);
        assert!((overlap_followup.ai_credits - 0.5).abs() < f64::EPSILON);

        let overlap_unit = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-540-overlap".to_string(),
            issue_number: Some(540),
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: overlap_events,
            github_events: Vec::new(),
        });
        assert_eq!(
            overlap_unit.stage_executions,
            overlap_timeline.stage_executions
        );
        assert_eq!(overlap_unit.transitions, overlap_timeline.transitions);
        assert_eq!(overlap_unit.loop_cycles, overlap_timeline.loop_cycles);
    }

    #[test]
    fn open_backward_loop_spanning_merge_credits_terminal_clamped_and_lagged_stage_completed() {
        let author = "octo-agent-alejandro[bot]";
        let c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(540),
            Some(559),
        );
        let c_conflict = base_corr(
            author,
            Some(Stage::ConflictResolution.into()),
            Some(540),
            Some(559),
        );
        let c_merge = base_corr(author, Some(StageId::merge()), Some(540), Some(559));
        let merged = dt("2026-12-15T10:20:00Z");

        let runner_events = vec![
            ev(
                events::WORK_CLAIMED,
                &c_impl,
                "2026-12-15T10:05:00Z",
                json!({"tier": 3}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:08:00Z",
                json!({"duration_ms": 180_000}),
            ),
            // Open `conflict_resolution` backward loop that stays open until merge at 10:20:00Z.
            ev(
                events::STAGE_TRANSITION,
                &c_conflict,
                "2026-12-15T10:15:00Z",
                json!({"from": "merge", "to": "conflict_resolution"}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_conflict,
                "2026-12-15T10:17:10Z",
                json!({"duration_ms": 120_000}),
            ),
            // Lagged event timestamp after merge whose explicit interval ends before merge (10s).
            ev(
                events::STAGE_COMPLETED,
                &c_conflict,
                "2026-12-15T10:20:00.200Z",
                json!({
                    "phase": "push",
                    "started_at": "2026-12-15T10:19:40Z",
                    "completed_at": "2026-12-15T10:19:50Z",
                    "duration_ms": 10_000
                }),
            ),
            // Merge orchestration straddling the 10:20:00Z merge boundary (8s pre-merge + 3s post-merge).
            ev(
                events::STAGE_COMPLETED,
                &c_merge,
                "2026-12-15T10:20:03Z",
                json!({
                    "phase": "merge",
                    "started_at": "2026-12-15T10:19:52Z",
                    "completed_at": "2026-12-15T10:20:03Z",
                    "duration_ms": 11_000
                }),
            ),
        ];

        let timeline = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: runner_events.clone(),
            github_events: Vec::new(),
        });
        assert_timeline_invariants(&timeline);
        // 120s copilot + 10s lagged push + 8s pre-merge merge-orchestration = 138s inside loop.
        assert_eq!(timeline.rework_active_agent_execution_ms, 138_000);
        assert_eq!(timeline.post_merge_agent_execution_ms, 3_000);
        assert_eq!(timeline.loop_cycles.len(), 1);
        assert_eq!(timeline.loop_cycles[0].loop_id, LOOP_CONFLICT_RESOLUTION);
        assert_eq!(timeline.loop_cycles[0].active_duration_ms, 138_000);

        let unit = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-540-merge-loop".to_string(),
            issue_number: Some(540),
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: runner_events.clone(),
            github_events: Vec::new(),
        });
        assert_eq!(unit.stage_executions, timeline.stage_executions);
        assert_eq!(unit.transitions, timeline.transitions);
        assert_eq!(unit.loop_cycles, timeline.loop_cycles);
        assert_eq!(unit.loop_cycles[0].active_duration_ms, 138_000);
        assert!(unit.transitions.iter().all(|t| t.occurred_at <= merged));

        let conflict_visit = unit
            .stage_executions
            .iter()
            .find(|s| s.node_id == "conflict_resolution")
            .expect("conflict_resolution visit recorded");
        assert_eq!(conflict_visit.started_at, dt("2026-12-15T10:15:00Z"));
        assert_eq!(conflict_visit.ended_at, dt("2026-12-15T10:19:52Z"));
        assert_eq!(conflict_visit.active_duration_ms, 130_000);
        assert_eq!(conflict_visit.pass_kind, SpanPassKind::BackwardLoop);
        assert_eq!(
            conflict_visit.loop_id.as_deref(),
            Some(LOOP_CONFLICT_RESOLUTION)
        );

        let merge_visits: Vec<_> = unit
            .stage_executions
            .iter()
            .filter(|s| s.node_id == "merge")
            .collect();
        assert_eq!(merge_visits.len(), 1);
        assert_eq!(merge_visits[0].started_at, dt("2026-12-15T10:19:52Z"));
        assert_eq!(merge_visits[0].ended_at, merged);
        assert_eq!(merge_visits[0].wall_clock_ms, 8_000);
        assert_eq!(merge_visits[0].active_duration_ms, 8_000);

        // Explicit `pr.merged` at the terminal timestamp plus a purely post-terminal non-followup
        // `stage.completed` must preserve the single 8s `merge` visit and emit zero post-terminal
        // visits or transitions.
        let mut with_explicit_merge = runner_events;
        with_explicit_merge.push(ev(
            events::PR_MERGED,
            &c_merge,
            "2026-12-15T10:20:00Z",
            json!({}),
        ));
        with_explicit_merge.push(ev(
            events::STAGE_COMPLETED,
            &c_impl,
            "2026-12-15T10:20:09Z",
            json!({
                "phase": "late_cleanup",
                "started_at": "2026-12-15T10:20:05Z",
                "completed_at": "2026-12-15T10:20:09Z",
                "duration_ms": 4_000
            }),
        ));
        let explicit_timeline = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: with_explicit_merge.clone(),
            github_events: Vec::new(),
        });
        assert_timeline_invariants(&explicit_timeline);
        let explicit_unit = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-540-merge-loop-explicit".to_string(),
            issue_number: Some(540),
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: with_explicit_merge,
            github_events: Vec::new(),
        });
        assert_eq!(
            explicit_unit.stage_executions,
            explicit_timeline.stage_executions
        );
        assert_eq!(explicit_unit.transitions, explicit_timeline.transitions);
        assert_eq!(explicit_unit.loop_cycles, explicit_timeline.loop_cycles);
        assert!(
            explicit_unit
                .stage_executions
                .iter()
                .all(|s| s.ended_at <= merged)
        );
        assert!(
            explicit_unit
                .transitions
                .iter()
                .all(|t| t.occurred_at <= merged)
        );
        let explicit_conflict = explicit_unit
            .stage_executions
            .iter()
            .find(|s| s.node_id == "conflict_resolution")
            .expect("conflict_resolution visit recorded");
        assert_eq!(explicit_conflict.active_duration_ms, 130_000);
        let explicit_merges: Vec<_> = explicit_unit
            .stage_executions
            .iter()
            .filter(|s| s.node_id == "merge")
            .collect();
        assert_eq!(explicit_merges.len(), 1);
        assert_eq!(explicit_merges[0].active_duration_ms, 8_000);
    }

    #[test]
    fn failed_gate_repair_setup_then_escalation_emits_zero_retry_edges_and_cycles() {
        let author = "octo-agent-alejandro[bot]";
        let c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(540),
            Some(561),
        );
        let c_ci_fix = base_corr(author, Some(Stage::CiFix.into()), Some(540), Some(561));
        let as_of = dt("2026-12-15T10:15:00Z");

        let runner_events = vec![
            ev(
                events::WORK_CLAIMED,
                &c_impl,
                "2026-12-15T10:05:00Z",
                json!({"tier": 3}),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:08:00Z",
                json!({"duration_ms": 180_000, "ai_credits": 1.0}),
            ),
            // Pre-push local check gate fails after 60s.
            ev(
                events::COMMAND_COMPLETED,
                &c_impl,
                "2026-12-15T10:09:00Z",
                json!({
                    "source": "runner_gate",
                    "duration_ms": 60_000,
                    "exit_code": 1
                }),
            ),
            // Repair loop begins with setup orchestration, then aborts and escalates before any
            // corrective Copilot execution or subsequent runner gate.
            ev(
                events::RETRY_CHECKED,
                &c_impl,
                "2026-12-15T10:09:01Z",
                json!({"counter": "local_fix_attempts", "current": 1, "limit": 2, "exceeded": false}),
            ),
            ev(
                events::STAGE_TRANSITION,
                &c_ci_fix,
                "2026-12-15T10:09:02Z",
                json!({"from": "implementation", "to": "ci_fix"}),
            ),
            ev(
                events::STAGE_COMPLETED,
                &c_ci_fix,
                "2026-12-15T10:09:12Z",
                json!({
                    "phase": "setup",
                    "started_at": "2026-12-15T10:09:02Z",
                    "completed_at": "2026-12-15T10:09:12Z",
                    "duration_ms": 10_000
                }),
            ),
            ev(
                events::ESCALATION_TRIGGERED,
                &c_impl,
                "2026-12-15T10:09:15Z",
                json!({"reason": "local_fix_setup_aborted"}),
            ),
        ];

        let timeline = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: None,
            closed_at: None,
            as_of: Some(as_of),
            runner_events: runner_events.clone(),
            github_events: Vec::new(),
        });
        assert_timeline_invariants(&timeline);

        let unit = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-540-aborted-repair".to_string(),
            issue_number: Some(540),
            merged_at: None,
            closed_at: None,
            as_of: Some(as_of),
            runner_events,
            github_events: Vec::new(),
        });
        assert_eq!(unit.stage_executions, timeline.stage_executions);
        assert_eq!(unit.transitions, timeline.transitions);
        assert_eq!(unit.loop_cycles, timeline.loop_cycles);

        // Zero retry cycles and zero `local_checks -> local_checks` retry transitions.
        assert!(
            unit.loop_cycles.is_empty(),
            "expected zero loop cycles: {:?}",
            unit.loop_cycles
        );
        assert_eq!(timeline.intra_phase_loop_cycles, 0);
        assert_eq!(timeline.backward_loop_cycles, 0);
        assert!(
            !unit
                .transitions
                .iter()
                .any(|t| t.from_node == "local_checks" && t.to_node == "local_checks"),
            "aborted repair setup must not emit local_checks self-loop: {:?}",
            unit.transitions
        );
        assert!(
            unit.transitions
                .iter()
                .any(|t| t.from_node == "local_checks" && t.to_node == "human_gate"),
            "escalation transition from local_checks to human_gate must be recorded: {:?}",
            unit.transitions
        );

        // Repair setup orchestration (10s) remains attributed to the `local_checks` visit (60s + 10s).
        let local_checks = unit
            .stage_executions
            .iter()
            .find(|s| s.node_id == "local_checks")
            .expect("local_checks visit recorded");
        assert_eq!(local_checks.pass_kind, SpanPassKind::FirstPass);
        assert_eq!(local_checks.active_duration_ms, 70_000);
        assert_eq!(local_checks.started_at, dt("2026-12-15T10:08:00Z"));
        assert_eq!(local_checks.ended_at, dt("2026-12-15T10:09:15Z"));
    }

    #[test]
    fn claim_straddling_stage_completed_preserves_pre_claim_human_wait_parity() {
        let author = "octo-agent-alejandro[bot]";
        let c_impl = base_corr(
            author,
            Some(Stage::Implementation.into()),
            Some(540),
            Some(560),
        );
        let merged = dt("2026-12-15T10:15:00Z");

        let github_events = vec![
            gh_label(
                "nh-straddle-1",
                540,
                "labeled",
                "needs-human",
                "2026-12-15T10:02:00Z",
            ),
            gh_label(
                "nh-straddle-2",
                540,
                "unlabeled",
                "needs-human",
                "2026-12-15T10:05:00Z",
            ),
        ];

        // Setup orchestration straddles first claim (10:05:00Z), overlapping the pre-claim
        // `needs-human` interval by 10 seconds (10:04:50Z..10:05:00Z).
        let runner_events = vec![
            ev(
                events::WORK_CLAIMED,
                &c_impl,
                "2026-12-15T10:05:00Z",
                json!({"tier": 3}),
            ),
            ev(
                events::STAGE_COMPLETED,
                &c_impl,
                "2026-12-15T10:05:10Z",
                json!({
                    "phase": "setup",
                    "started_at": "2026-12-15T10:04:50Z",
                    "completed_at": "2026-12-15T10:05:10Z",
                    "duration_ms": 20_000
                }),
            ),
            ev(
                events::COPILOT_COMPLETED,
                &c_impl,
                "2026-12-15T10:07:10Z",
                json!({"duration_ms": 120_000, "ai_credits": 1.5}),
            ),
            ev(
                events::PR_MERGED,
                &c_impl,
                "2026-12-15T10:15:00Z",
                json!({}),
            ),
        ];

        let timeline = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at: dt("2026-12-15T10:00:00Z"),
            triage_completed_at: None,
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events: runner_events.clone(),
            github_events: github_events.clone(),
        });
        assert_timeline_invariants(&timeline);
        assert_eq!(timeline.pre_claim_human_wait_ms, 180_000);
        assert_eq!(timeline.human_wait_ms, 180_000);
        assert_eq!(timeline.active_agent_execution_ms, 130_000); // 10s post-claim setup + 120s copilot

        let unit = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: WorkflowId::feature_delivery(),
            unit_key: "trace-540-claim-straddle".to_string(),
            issue_number: Some(540),
            merged_at: Some(merged),
            closed_at: Some(merged),
            as_of: None,
            runner_events,
            github_events,
        });
        assert_eq!(unit.stage_executions, timeline.stage_executions);
        assert_eq!(unit.transitions, timeline.transitions);
        assert_eq!(unit.loop_cycles, timeline.loop_cycles);

        let human_gate = unit
            .stage_executions
            .iter()
            .find(|s| s.node_id == "human_gate")
            .expect("pre-claim human_gate visit preserved");
        assert_eq!(human_gate.pass_kind, SpanPassKind::PreClaim);
        assert_eq!(human_gate.wall_clock_ms, 180_000);
        assert_eq!(human_gate.started_at, dt("2026-12-15T10:02:00Z"));
        assert_eq!(human_gate.ended_at, dt("2026-12-15T10:05:00Z"));

        let impl_visit = unit
            .stage_executions
            .iter()
            .find(|s| s.node_id == "implementation")
            .expect("implementation visit recorded");
        assert_eq!(impl_visit.started_at, dt("2026-12-15T10:05:00Z"));
        assert_eq!(impl_visit.active_duration_ms, 130_000);

        // Non-feature-delivery workflows keep the unbounded lower floor for stage.completed.
        let sr_workflow = WorkflowId::new(SECURITY_REVIEW_WORKFLOW).expect("valid workflow");
        let c_scan = CorrelationContext {
            agent: "octo-agent-carlos[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "sec-run-stage-completed".to_string(),
            workflow: Some(sr_workflow.clone()),
            stage: Some(StageId::new("security_scan").expect("stage")),
            ..CorrelationContext::default()
        };
        let sr_unit = attribute_workflow_unit(&WorkflowUnitAttributionInput {
            repo: "octo/demo".to_string(),
            workflow: sr_workflow,
            unit_key: "sec-run-stage-completed".to_string(),
            issue_number: None,
            merged_at: None,
            closed_at: None,
            as_of: Some(dt("2026-12-15T10:05:00Z")),
            runner_events: vec![ev(
                events::STAGE_COMPLETED,
                &c_scan,
                "2026-12-15T10:01:00Z",
                json!({
                    "phase": "setup",
                    "started_at": "2026-12-15T10:00:00Z",
                    "completed_at": "2026-12-15T10:01:00Z",
                    "duration_ms": 60_000
                }),
            )],
            github_events: Vec::new(),
        });
        assert_eq!(sr_unit.stage_executions.len(), 1);
        assert_eq!(sr_unit.stage_executions[0].node_id, "security_scan");
        assert_eq!(sr_unit.stage_executions[0].active_duration_ms, 60_000);
    }
}
