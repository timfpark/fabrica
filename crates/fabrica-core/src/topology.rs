use crate::stage::{Stage, StageId};
use crate::telemetry::{DEFAULT_WORKFLOW, WorkflowId, deserialize_workflow_or_default};
use crate::telemetry_api::{PhaseBucket, TelemetryStoreError};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Current schema revision for [`TopologyDescriptor`] payloads (ADR 0017 §1).
pub const TOPOLOGY_DESCRIPTOR_VERSION: u32 = 1;

/// Canonical [`WorkflowId`] string for the periodic security review workflow (ADR 0015).
pub const SECURITY_REVIEW_WORKFLOW: &str = "security_review";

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
}
