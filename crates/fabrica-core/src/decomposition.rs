//! ADR 0011 planning contracts, prerequisite validation and human split decisions.

use crate::agent::{AgentIssue, AgentPortError};
use crate::backlog::detect_prerequisite_cycles;
use crate::config::{DecompositionConfig, DecompositionMode};
use crate::copilot::{BoxFuture, IssueCreditBudget};
use crate::marker::{
    ByteSpan, proposal_parent, strip_non_executable_markdown, strip_up_to_three_spaces,
};
use crate::output::{FindingSeverity, ReadinessOutput, StageOutput};
use crate::prompt::PromptContext;
use crate::stage::ReasoningStage;
use crate::telemetry::{DecompositionEvent, DecompositionFailure, DecompositionSkip, sha256_hex};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerSource {
    Stage2TooComplex,
    ManualLabel,
    ProactiveGrooming,
}

impl TriggerSource {
    pub fn validate_policy(self, config: &DecompositionConfig) -> Result<(), DecompositionStop> {
        if config.mode == DecompositionMode::Off
            || (self == Self::Stage2TooComplex && config.mode != DecompositionMode::Auto)
        {
            return Err(DecompositionStop::Skip(
                DecompositionSkip::Disabled,
                "Decomposition is disabled for this trigger.".into(),
            ));
        }
        config.validate().map_err(|e| {
            DecompositionStop::Failure(DecompositionFailure::SchemaInvalid, e.to_string())
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliverySurface {
    ParentIssueComment,
    GroomingProposalBundle,
}

/// A caller's pinned issue and trigger. The planner obtains policy and the
/// prerequisite graph from trusted sources, not from the issue or model.
#[derive(Clone, Copy)]
pub struct DecompositionInput<'a> {
    pub issue: &'a AgentIssue,
    pub subsystems: &'a [String],
    pub trigger_source: TriggerSource,
    pub delivery_surface: DeliverySurface,
    pub seed: Option<&'a ReadinessOutput>,
}

/// Trusted evidence for one planning run. The caller retains the checkout lease.
pub struct PlanningSnapshot {
    pub request: DecompositionRequest,
    pub prompt: PromptContext,
    pub issue_hash: String,
    pub adr_hash: String,
    pub depth: u32,
    pub base_sha: String,
    pub draft_model: String,
    pub critique_model: String,
}

/// Only these two read-only stages are available to a planner.
#[derive(Clone, Copy)]
pub enum PlanningCall<'a> {
    Draft(&'a DecompositionRequest),
    Critique(&'a BTreeSet<String>),
}

impl PlanningCall<'_> {
    pub const fn stage(self) -> ReasoningStage {
        match self {
            Self::Draft(_) => ReasoningStage::Decomposition,
            Self::Critique(_) => ReasoningStage::DecompositionCritique,
        }
    }
}

/// Executes bounded attempts against the caller's pinned checkout and policy.
pub trait PlanningExecution: Send {
    fn run<'a>(
        &'a mut self,
        call: PlanningCall<'a>,
        prompt: &'a PromptContext,
        budget: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<(StageOutput, u64), DecompositionStop>>;

    fn redact(&self, value: &serde_json::Value) -> serde_json::Value;
    fn emit(&mut self, event: &DecompositionEvent<'_>);
}

pub trait DecompositionPlanner: Send + Sync {
    fn plan<'a>(
        &'a self,
        snapshot: &'a PlanningSnapshot,
        execution: &'a mut dyn PlanningExecution,
        budget: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<DecompositionProposal, DecompositionStop>>;
}

pub fn fingerprint(text: &str) -> String {
    sha256_hex(text.as_bytes())[..12].to_owned()
}

/// A redacted, validated candidate, not authorization to publish or apply it.
#[derive(Debug)]
pub struct DecompositionProposal {
    pub id: String,
    pub hash: String,
    pub issue_number: u64,
    pub issue_hash: String,
    pub adr_hash: String,
    pub backlog_hash: String,
    pub base_sha: String,
    pub depth: u32,
    pub trigger_source: TriggerSource,
    pub delivery_surface: DeliverySurface,
    /// Canonical JSON covered by the existing ADR 0011 marker hash.
    pub payload: String,
    pub plan: DecompositionOutput,
    pub critique: Option<DecompositionCritiqueOutput>,
}

impl PlanningSnapshot {
    /// Keep ADR 0011 identity independent of trigger, delivery surface and critique.
    pub fn proposal(&self, plan: DecompositionOutput) -> DecompositionProposal {
        let payload = serde_json::json!({
            "issue_hash": self.issue_hash, "adr_hash": self.adr_hash, "plan": plan
        })
        .to_string();
        let hash = fingerprint(&payload);
        DecompositionProposal {
            id: format!("dec-{}-{}", self.request.issue_number, &hash[..8]),
            hash,
            issue_number: self.request.issue_number,
            issue_hash: self.issue_hash.clone(),
            adr_hash: self.adr_hash.clone(),
            backlog_hash: fingerprint(&self.prompt.backlog_snapshot),
            base_sha: self.base_sha.clone(),
            depth: self.depth,
            trigger_source: self.request.trigger_source,
            delivery_surface: self.request.delivery_surface,
            payload,
            plan,
            critique: None,
        }
    }
}

#[derive(Debug)]
pub enum DecompositionStop {
    Cancelled,
    Stale,
    Port(AgentPortError),
    Closed { completed: bool },
    Skip(DecompositionSkip, String),
    Failure(DecompositionFailure, String),
    Clarify(String),
}

impl From<AgentPortError> for DecompositionStop {
    fn from(error: AgentPortError) -> Self {
        Self::Port(error)
    }
}

#[derive(Debug, Clone)]
pub struct DecompositionRequest {
    pub issue_number: u64,
    pub trigger_source: TriggerSource,
    pub delivery_surface: DeliverySurface,
    pub seed_rationale: Option<String>,
    pub seed_subtasks: Vec<String>,
    /// Same-repository issue numbers and their prerequisites, including rows with no edges.
    pub backlog_snapshot: BTreeMap<u64, Vec<u64>>,
    pub config: DecompositionConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecompositionVerdict {
    Proposed,
    AlreadyAtomic,
    NeedsClarification,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParentDisposition {
    ReplaceWithChildren,
    RescopeParent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlignmentStatus {
    Aligned,
    DriftDetected,
    AmendmentNeeded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdrAlignment {
    pub adr: String,
    pub status: AlignmentStatus,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSurface {
    pub files_changed_band: String,
    pub crates_or_dirs: Vec<String>,
    pub risk_level: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildStory {
    pub local_id: String,
    pub title: String,
    pub scope_summary: String,
    pub acceptance_criteria: Vec<String>,
    pub subsystems: Vec<String>,
    pub estimated_review_surface: ReviewSurface,
    pub depends_on_local: Vec<String>,
    pub depends_on_existing: Vec<u64>,
    pub requires_human_merge: bool,
    pub body_markdown: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrerequisiteRewrite {
    pub downstream_issue: u64,
    pub replace_parent_with_local: Vec<String>,
    pub keep_parent: bool,
    pub rationale: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesignOption {
    pub id: String,
    pub label: String,
    pub summary: String,
    pub tradeoffs: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesignDecision {
    pub decision_id: String,
    pub question: String,
    pub options: Vec<DesignOption>,
    pub recommended_option_id: String,
    pub affects_children: Vec<String>,
    pub blocking: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitAction<'a> {
    Approve { overrides: &'a str },
    Decline { reason: Option<&'a str> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitCommand<'a> {
    pub proposal_id: &'a str,
    pub action: SplitAction<'a>,
    pub span: ByteSpan,
}

/// Parse only standalone commands. Keep the complete argument tail for validation
/// against the trusted proposal after the caller has authorized the commenter.
pub fn parse_split_commands(body: &str) -> Vec<SplitCommand<'_>> {
    strip_non_executable_markdown(body)
        .into_iter()
        .filter_map(|line| {
            let text = strip_up_to_three_spaces(line.text)?;
            let rest = text
                .strip_prefix("/fabrica")?
                .strip_prefix(char::is_whitespace)?
                .trim_start();
            let (verb, rest) = rest.split_once(char::is_whitespace)?;
            let rest = rest.trim();
            let (proposal_id, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            proposal_parent(proposal_id)?;
            let args = args.trim_start();
            let action = match verb {
                "approve-split" => SplitAction::Approve { overrides: args },
                "decline-split" => SplitAction::Decline {
                    reason: (!args.is_empty()).then_some(args),
                },
                _ => return None,
            };
            Some(SplitCommand {
                proposal_id,
                action,
                span: line.span,
            })
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DecisionOverrideError {
    #[error("Override {position} must have the form `d<number>=<option>`.")]
    Malformed { position: usize },
    #[error("Override {position} refers to a decision not in this proposal.")]
    UnknownDecision { position: usize },
    #[error("Override {position} is not an available option for `{decision}`.")]
    UnknownOption { position: usize, decision: String },
    #[error("Override {position} repeats `{decision}`. Choose only one option per decision.")]
    Duplicate { position: usize, decision: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecompositionOutput {
    pub schema_version: u32,
    pub stage: ReasoningStage,
    pub summary: String,
    pub verdict: DecompositionVerdict,
    pub parent_disposition: Option<ParentDisposition>,
    /// Additional child prerequisites for a retained parent, in first-seen order.
    #[serde(default, deserialize_with = "deserialize_parent_blockers")]
    pub parent_depends_on_local: Vec<String>,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub adr_alignment: Vec<AdrAlignment>,
    #[serde(default)]
    pub children: Vec<ChildStory>,
    #[serde(default)]
    pub downstream_prerequisite_rewrites: Vec<PrerequisiteRewrite>,
    #[serde(default)]
    pub open_design_decisions: Vec<DesignDecision>,
    #[serde(default)]
    pub clarification_questions: Vec<String>,
}

fn deserialize_parent_blockers<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let mut ids = Vec::<String>::deserialize(deserializer)?;
    let mut seen = BTreeSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    Ok(ids)
}

fn numbered_id(value: &str, prefix: char) -> bool {
    value.strip_prefix(prefix).is_some_and(|digits| {
        !digits.is_empty() && !digits.starts_with('0') && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

fn populated(values: &[String]) -> bool {
    !values.is_empty() && values.iter().all(|v| !v.trim().is_empty())
}

impl DecompositionOutput {
    /// Resolve a complete set of choices, including recommendations for omitted decisions.
    pub fn resolve_decisions(
        &self,
        overrides: &str,
    ) -> Result<BTreeMap<String, String>, DecisionOverrideError> {
        let mut choices = BTreeMap::new();
        for (index, token) in overrides.split_whitespace().enumerate() {
            let position = index + 1;
            let (id, option) = token
                .split_once('=')
                .filter(|(id, option)| {
                    numbered_id(id, 'd') && !option.is_empty() && !option.contains('=')
                })
                .ok_or(DecisionOverrideError::Malformed { position })?;
            let decision = self
                .open_design_decisions
                .iter()
                .find(|d| d.decision_id == id)
                .ok_or(DecisionOverrideError::UnknownDecision { position })?;
            if !decision.options.iter().any(|o| o.id == option) {
                return Err(DecisionOverrideError::UnknownOption {
                    position,
                    decision: id.into(),
                });
            }
            if choices.insert(id.to_owned(), option.to_owned()).is_some() {
                return Err(DecisionOverrideError::Duplicate {
                    position,
                    decision: id.into(),
                });
            }
        }
        for decision in &self.open_design_decisions {
            choices
                .entry(decision.decision_id.clone())
                .or_insert_with(|| decision.recommended_option_id.clone());
        }
        Ok(choices)
    }

    /// Revalidate a persisted proposal against the live graph before creating any issues.
    /// Break ties between eligible children by their order in the approved proposal.
    pub fn ordered_children(
        &self,
        request: &DecompositionRequest,
    ) -> Result<Vec<&ChildStory>, String> {
        if self.schema_version != 1
            || self.stage != ReasoningStage::Decomposition
            || self.verdict != DecompositionVerdict::Proposed
        {
            return Err("expected a version 1 decomposition proposal".into());
        }
        self.validate(Some(request))?;
        let mut ordered = Vec::new();
        let mut ready = BTreeSet::new();
        while ordered.len() < self.children.len() {
            let child = self
                .children
                .iter()
                .find(|child| {
                    !ready.contains(&child.local_id)
                        && child.depends_on_local.iter().all(|id| ready.contains(id))
                })
                .ok_or("cycle detected in child prerequisites")?;
            ready.insert(&child.local_id);
            ordered.push(child);
        }
        Ok(ordered)
    }

    pub(crate) fn validate(&self, request: Option<&DecompositionRequest>) -> Result<(), String> {
        if !self.parent_depends_on_local.is_empty()
            && (self.verdict != DecompositionVerdict::Proposed
                || self.parent_disposition != Some(ParentDisposition::RescopeParent))
        {
            return Err("parent_depends_on_local requires a proposed rescope_parent".into());
        }
        match self.verdict {
            DecompositionVerdict::AlreadyAtomic => {
                if !self.children.is_empty() || self.rationale.trim().is_empty() {
                    return Err("already_atomic requires empty children and a rationale".into());
                }
                return Ok(());
            }
            DecompositionVerdict::NeedsClarification => {
                if !populated(&self.clarification_questions) {
                    return Err(
                        "needs_clarification requires non-empty clarification_questions".into(),
                    );
                }
                return Ok(());
            }
            DecompositionVerdict::Proposed => {}
        }
        let request = request.ok_or("proposed requires a trusted backlog snapshot and limits")?;
        let config = &request.config;
        config.validate().map_err(|err| err.to_string())?;
        if !(config.min_children..=config.max_children).contains(&self.children.len()) {
            return Err(format!(
                "expected {}..={} children",
                config.min_children, config.max_children
            ));
        }
        let disposition = self
            .parent_disposition
            .ok_or("proposed requires parent_disposition")?;
        let mut children = BTreeSet::new();
        for child in &self.children {
            let surface = &child.estimated_review_surface;
            if !numbered_id(&child.local_id, 'c') || !children.insert(child.local_id.as_str()) {
                return Err("local_id must be unique and match ^c[1-9][0-9]*$".into());
            }
            if child.title.trim().is_empty()
                || child.scope_summary.trim().is_empty()
                || !populated(&child.acceptance_criteria)
                || !populated(&child.subsystems)
                || child.body_markdown.trim().is_empty()
                || !populated(&surface.crates_or_dirs)
                || surface.files_changed_band.trim().is_empty()
                || surface.risk_level.trim().is_empty()
            {
                return Err(format!(
                    "{} has empty story or review surface fields",
                    child.local_id
                ));
            }
        }
        let mut decisions = BTreeSet::new();
        for decision in &self.open_design_decisions {
            if !numbered_id(&decision.decision_id, 'd') || !decisions.insert(&decision.decision_id)
            {
                return Err("decision_id must be unique and match ^d[1-9][0-9]*$".into());
            }
            let mut options = BTreeSet::new();
            if decision.question.trim().is_empty()
                || decision.options.len() < 2
                || decision.options.iter().any(|o| {
                    o.id.trim().is_empty()
                        || !options.insert(&o.id)
                        || o.label.trim().is_empty()
                        || o.summary.trim().is_empty()
                        || o.tradeoffs.trim().is_empty()
                })
                || !options.contains(&decision.recommended_option_id)
                || decision
                    .affects_children
                    .iter()
                    .any(|id| !children.contains(id.as_str()))
            {
                return Err(format!(
                    "{} needs a question, distinct options with tradeoffs, valid recommendation and child references",
                    decision.decision_id
                ));
            }
        }
        self.validate_graph(request, disposition)
    }

    fn validate_graph(
        &self,
        request: &DecompositionRequest,
        disposition: ParentDisposition,
    ) -> Result<(), String> {
        let parent = request.issue_number;
        let mut graph = request.backlog_snapshot.clone();
        let existing: BTreeSet<_> = graph
            .keys()
            .chain(graph.values().flatten())
            .copied()
            .collect();
        // Reserve collision-free temporary issue numbers so the existing three-color DFS
        // sees both local cycles and cycles through rewritten downstream consumers.
        let available = (1..=u64::MAX).filter(|n| *n != parent && !existing.contains(n));
        let locals: BTreeMap<_, _> = self
            .children
            .iter()
            .map(|c| &c.local_id)
            .zip(available)
            .collect();
        let resolve = |id: &String| {
            locals
                .get(id)
                .copied()
                .ok_or("unknown local child reference")
        };
        let mut downstream: BTreeSet<_> = graph
            .iter()
            .filter_map(|(&n, deps)| deps.contains(&parent).then_some(n))
            .collect();
        for rewrite in &self.downstream_prerequisite_rewrites {
            if !downstream.remove(&rewrite.downstream_issue) {
                return Err("unexpected or duplicate downstream_issue".into());
            }
            if (rewrite.keep_parent && disposition == ParentDisposition::ReplaceWithChildren)
                || (!rewrite.keep_parent && rewrite.replace_parent_with_local.is_empty())
            {
                return Err("downstream rewrite conflicts with parent_disposition".into());
            }
            let deps = graph
                .get_mut(&rewrite.downstream_issue)
                .expect("verified downstream row");
            if !rewrite.keep_parent {
                deps.retain(|&n| n != parent);
            }
            for id in &rewrite.replace_parent_with_local {
                deps.push(resolve(id)?);
            }
        }
        if !downstream.is_empty() {
            return Err(format!(
                "missing rewrites for downstream issues {downstream:?}"
            ));
        }
        if disposition == ParentDisposition::ReplaceWithChildren {
            graph.remove(&parent);
        } else {
            let deps = graph.entry(parent).or_default();
            for id in &self.parent_depends_on_local {
                deps.push(resolve(id)?);
            }
        }
        for child in &self.children {
            let mut deps = child.depends_on_existing.clone();
            if deps.iter().any(|&n| {
                n == 0
                    || (n == parent && disposition == ParentDisposition::ReplaceWithChildren)
                    || (n != parent && !existing.contains(&n))
            }) {
                return Err(format!(
                    "{} has invalid depends_on_existing",
                    child.local_id
                ));
            }
            for id in &child.depends_on_local {
                deps.push(resolve(id)?);
            }
            graph.insert(locals[&child.local_id], deps);
        }
        if !detect_prerequisite_cycles(&graph, &BTreeMap::new()).is_empty() {
            return Err("cycle detected in proposed prerequisite graph".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CritiqueVerdict {
    Approve,
    Revise,
    Reject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CritiqueCategory {
    LayerOnlyCut,
    ContractBoundary,
    AdrDrift,
    ScopeGap,
    DagError,
    Sizing,
    MissingDecision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CritiqueFinding {
    pub severity: FindingSeverity,
    pub category: CritiqueCategory,
    pub target: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecompositionCritiqueOutput {
    pub schema_version: u32,
    pub stage: ReasoningStage,
    pub summary: String,
    pub verdict: CritiqueVerdict,
    pub findings: Vec<CritiqueFinding>,
    pub missing_decisions: Vec<String>,
}

impl DecompositionCritiqueOutput {
    pub(crate) fn validate(&self, targets: &BTreeSet<String>) -> Result<(), String> {
        for finding in &self.findings {
            if finding.message.trim().is_empty()
                || (finding.target != "global" && !targets.contains(&finding.target))
            {
                return Err("each finding requires a message and a candidate child, decision or global target".into());
            }
        }
        if self.missing_decisions.iter().any(|d| d.trim().is_empty()) {
            return Err("missing_decisions must contain non-empty questions".into());
        }
        if self.verdict == CritiqueVerdict::Approve
            && (!self.missing_decisions.is_empty()
                || self
                    .findings
                    .iter()
                    .any(|f| f.severity == FindingSeverity::Blocking))
        {
            return Err("approve cannot contain blocking findings or missing decisions".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::{OutputValidationContext, StageOutput, parse_and_validate_stage_output};
    use serde_json::{Value, json};

    fn proposal() -> Value {
        let child = |id: &str, deps: &[&str]| {
            json!({
                "local_id": id, "title": "Increment", "scope_summary": "Deliver one operation",
                "acceptance_criteria": ["Operation works"], "subsystems": ["agent"],
                "estimated_review_surface": {"files_changed_band": "small", "crates_or_dirs": ["src"], "risk_level": "low"},
                "depends_on_local": deps, "depends_on_existing": [14], "requires_human_merge": false,
                "body_markdown": "Implement the operation and verify it."
            })
        };
        json!({
            "stage":"decomposition", "schema_version":1, "summary":"Two increments", "verdict":"proposed",
            "rationale":"Independent consumers", "parent_disposition":"replace_with_children", "adr_alignment":[],
            "children":[child("c1", &[]), child("c2", &["c1"])],
            "downstream_prerequisite_rewrites":[{"downstream_issue":55,"keep_parent":false,
                "replace_parent_with_local":["c2"],"rationale":"Needs both operations"}],
            "open_design_decisions":[{"decision_id":"d1","question":"Which format?", "options":[
                {"id":"a","label":"A","summary":"Text","tradeoffs":"Readable but long"},
                {"id":"b","label":"B","summary":"Binary","tradeoffs":"Short but opaque"}],
                "recommended_option_id":"a","affects_children":["c1"],"blocking":true}],
            "clarification_questions":[]
        })
    }

    #[test]
    fn split_commands_only_parse_standalone_executable_lines() {
        let decline = "/fabrica decline-split dec-42-1234abcd";
        let body = format!(
            "```md\n{decline}\n```\n~~~\n{decline}\n~~~\n> {decline}\n    {decline}\n\t{decline}\n\
             <!--\n{decline}\n-->\nExample: {decline}\n/fabrica approve-split dec-42-X\n\
             /fabrica approve-split dec-42-1234abcd d1=b d2=a\r\n  {decline} revisit later\r\n{decline}"
        );
        let commands = parse_split_commands(&body);
        assert_eq!(commands.len(), 3);
        assert_eq!(commands[0].proposal_id, "dec-42-1234abcd");
        assert_eq!(
            commands[0].action,
            SplitAction::Approve {
                overrides: "d1=b d2=a"
            }
        );
        assert_eq!(
            commands[1].action,
            SplitAction::Decline {
                reason: Some("revisit later")
            }
        );
        assert_eq!(commands[2].action, SplitAction::Decline { reason: None });
    }

    #[test]
    fn split_overrides_resolve_defaults_and_reject_invalid_or_repeated_choices() {
        let mut plan: DecompositionOutput = serde_json::from_value(proposal()).unwrap();
        let mut second = plan.open_design_decisions[0].clone();
        second.decision_id = "d2".into();
        second.options[1].id = "other".into();
        plan.open_design_decisions.push(second);
        assert_eq!(plan.resolve_decisions("").unwrap()["d1"], "a");
        let choices = plan.resolve_decisions("d1=b").unwrap();
        assert_eq!(choices["d1"], "b");
        assert_eq!(choices["d2"], "a");
        for invalid in ["d1", "d1=", "d01=a", "d1=a=b", "d1=b trailing"] {
            assert!(matches!(
                plan.resolve_decisions(invalid),
                Err(DecisionOverrideError::Malformed { .. })
            ));
        }
        assert!(matches!(
            plan.resolve_decisions("d3=b"),
            Err(DecisionOverrideError::UnknownDecision { .. })
        ));
        assert!(matches!(
            plan.resolve_decisions("d2=b"),
            Err(DecisionOverrideError::UnknownOption { .. })
        ));
        assert!(matches!(
            plan.resolve_decisions("d1=a d1=b"),
            Err(DecisionOverrideError::Duplicate { .. })
        ));
    }

    fn parse(stage: ReasoningStage, value: &Value) -> Result<StageOutput, String> {
        parse_with_snapshot(
            stage,
            value,
            BTreeMap::from([(42, vec![14]), (14, vec![]), (55, vec![42])]),
        )
    }

    fn parse_with_snapshot(
        stage: ReasoningStage,
        value: &Value,
        backlog_snapshot: BTreeMap<u64, Vec<u64>>,
    ) -> Result<StageOutput, String> {
        let ctx = OutputValidationContext {
            decomposition: Some(DecompositionRequest {
                issue_number: 42,
                trigger_source: TriggerSource::ManualLabel,
                delivery_surface: DeliverySurface::ParentIssueComment,
                seed_rationale: None,
                seed_subtasks: vec![],
                backlog_snapshot,
                config: DecompositionConfig::default(),
            }),
            critique_targets: BTreeSet::from(["c1".into()]),
            ..Default::default()
        };
        let body = format!("<!-- fabrica:output:start -->\n{value}\n<!-- fabrica:output:end -->");
        parse_and_validate_stage_output(stage, &body, &ctx)
            .map(|p| p.output)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn decomposition_orders_ready_children_stably_and_rechecks_new_dependents() {
        let mut plan: DecompositionOutput = serde_json::from_value(proposal()).unwrap();
        let mut independent = plan.children[0].clone();
        independent.local_id = "c3".into();
        plan.children.swap(0, 1);
        plan.children.insert(1, independent);
        let mut request = DecompositionRequest {
            issue_number: 42,
            trigger_source: TriggerSource::ManualLabel,
            delivery_surface: DeliverySurface::ParentIssueComment,
            seed_rationale: None,
            seed_subtasks: vec![],
            backlog_snapshot: BTreeMap::from([(42, vec![14]), (55, vec![42])]),
            config: DecompositionConfig::default(),
        };
        let ordered = plan.ordered_children(&request).unwrap();
        assert_eq!(
            ordered
                .iter()
                .map(|c| c.local_id.as_str())
                .collect::<Vec<_>>(),
            ["c3", "c1", "c2"]
        );
        request.backlog_snapshot.insert(56, vec![42]);
        assert!(plan.ordered_children(&request).unwrap_err().contains("56"));
    }

    #[test]
    fn decomposition_existing_references_include_retained_parent_and_edge_targets() {
        let mut plan = proposal();
        plan["downstream_prerequisite_rewrites"] = json!([]);
        let check = |plan: &Value| {
            parse_with_snapshot(
                ReasoningStage::Decomposition,
                plan,
                BTreeMap::from([(17, vec![14])]),
            )
        };
        // Neither the parent nor the edge target has a backlog row.
        check(&plan).unwrap();
        plan["children"][0]["depends_on_existing"] = json!([99]);
        assert!(check(&plan).unwrap_err().contains("depends_on_existing"));
        plan["children"][0]["depends_on_existing"] = json!([42]);
        assert!(check(&plan).unwrap_err().contains("depends_on_existing"));
        plan["parent_disposition"] = json!("rescope_parent");
        check(&plan).unwrap();
    }

    #[test]
    fn decomposition_parent_blockers_round_trip_in_first_seen_order() {
        let stage = ReasoningStage::Decomposition;
        let mut plan = proposal();
        let legacy = parse(stage, &plan).unwrap();
        plan["parent_depends_on_local"] = json!([]);
        assert_eq!(parse(stage, &plan).unwrap(), legacy);
        plan["parent_disposition"] = json!("rescope_parent");
        parse(stage, &plan).unwrap();
        plan["parent_depends_on_local"] = json!(["c2", "c1", "c2"]);
        let StageOutput::Decomposition(output) = parse(stage, &plan).unwrap() else {
            panic!("expected a decomposition");
        };
        let wire = json!(output);
        assert_eq!(wire["parent_depends_on_local"], json!(["c2", "c1"]));
        assert_eq!(
            parse(stage, &wire).unwrap(),
            StageOutput::Decomposition(output)
        );
    }

    #[test]
    fn decomposition_parent_blockers_require_a_proposed_rescope_and_known_children() {
        let stage = ReasoningStage::Decomposition;
        let mut plan = proposal();
        plan["parent_depends_on_local"] = json!(["c1"]);
        assert!(
            parse(stage, &plan)
                .unwrap_err()
                .contains("parent_depends_on_local")
        );
        plan["parent_disposition"] = json!("rescope_parent");
        plan["parent_depends_on_local"] = json!(["c1", "c9"]);
        assert!(parse(stage, &plan).unwrap_err().contains("unknown local"));
        plan["parent_depends_on_local"] = json!(["c1"]);
        plan["verdict"] = json!("needs_clarification");
        plan["clarification_questions"] = json!(["Which operation?"]);
        assert!(parse(stage, &plan).is_err());
        plan["verdict"] = json!("already_atomic");
        plan["children"] = json!([]);
        assert!(parse(stage, &plan).is_err());
    }

    #[test]
    fn decomposition_checks_parent_edges_in_the_full_rewritten_graph() {
        let stage = ReasoningStage::Decomposition;
        let mut plan = proposal();
        plan["parent_disposition"] = json!("rescope_parent");
        plan["parent_depends_on_local"] = json!(["c1"]);
        plan["children"][1]["depends_on_existing"] = json!([42]);
        // c1 precedes the retained parent, which precedes c2.
        parse(stage, &plan).unwrap();
        plan["parent_depends_on_local"] = json!(["c2"]);
        assert!(parse(stage, &plan).unwrap_err().contains("cycle detected"));
        plan["children"][1]["depends_on_existing"] = json!([]);
        plan["children"][0]["depends_on_existing"] = json!([42]);
        // Parent -> c2 -> c1 -> parent.
        assert!(parse(stage, &plan).unwrap_err().contains("cycle detected"));
        plan["children"][0]["depends_on_existing"] = json!([55]);
        plan["downstream_prerequisite_rewrites"][0]["keep_parent"] = json!(true);
        plan["downstream_prerequisite_rewrites"][0]["replace_parent_with_local"] = json!([]);
        // Parent -> c2 -> c1 -> #55 -> parent.
        assert!(parse(stage, &plan).unwrap_err().contains("cycle detected"));
        plan["parent_depends_on_local"] = json!([]);
        parse(stage, &plan).unwrap();
    }

    #[test]
    fn decomposition_preserves_original_parent_edges_when_adding_blockers() {
        let mut plan = proposal();
        plan["parent_disposition"] = json!("rescope_parent");
        plan["parent_depends_on_local"] = json!(["c1"]);
        plan["children"][0]["depends_on_existing"] = json!([]);
        plan["children"][1]["depends_on_existing"] = json!([42]);
        let check = |plan: &Value| {
            parse_with_snapshot(
                ReasoningStage::Decomposition,
                plan,
                BTreeMap::from([(42, vec![55]), (55, vec![42])]),
            )
        };
        // Rewriting #55 to depend on c2 leaves #42 -> #55 -> c2 -> #42.
        assert!(check(&plan).unwrap_err().contains("cycle detected"));
        plan["children"][1]["depends_on_existing"] = json!([]);
        check(&plan).unwrap();
    }

    #[test]
    fn decomposition_validates_the_rewritten_graph_and_decisions() {
        let stage = ReasoningStage::Decomposition;
        let valid = proposal();
        assert_eq!(parse(stage, &valid).unwrap().stage(), stage);
        for (pointer, replacement) in [
            ("/schema_version", json!(2)),
            ("/stage", json!("decomposition_critique")),
            ("/children", json!([])),
            ("/children/0/local_id", json!("c01")),
            ("/children/1/local_id", json!("c1")),
            ("/children/0/acceptance_criteria", json!([" "])),
            ("/children/0/depends_on_local", json!(["c2"])),
            ("/children/0/depends_on_local", json!(["c3"])),
            ("/children/0/depends_on_existing", json!([99])),
            ("/children/0/depends_on_existing", json!([55])),
            ("/downstream_prerequisite_rewrites", json!([])),
            (
                "/downstream_prerequisite_rewrites/0/replace_parent_with_local",
                json!(["c3"]),
            ),
            (
                "/downstream_prerequisite_rewrites/0/keep_parent",
                json!(true),
            ),
            ("/open_design_decisions/0/decision_id", json!("d0")),
            ("/open_design_decisions/0/affects_children", json!(["c4"])),
            ("/open_design_decisions/0/options/1/id", json!("a")),
            (
                "/open_design_decisions/0/recommended_option_id",
                json!("absent"),
            ),
        ] {
            let mut invalid = valid.clone();
            *invalid.pointer_mut(pointer).unwrap() = replacement;
            assert!(parse(stage, &invalid).is_err(), "{invalid}");
        }
        let mut rescoped = valid;
        rescoped["parent_disposition"] = json!("rescope_parent");
        let rewrite = &mut rescoped["downstream_prerequisite_rewrites"][0];
        rewrite["keep_parent"] = json!(true);
        rewrite["replace_parent_with_local"] = json!([]);
        parse(stage, &rescoped).unwrap();
    }

    #[test]
    fn decomposition_non_split_verdicts_need_evidence() {
        let stage = ReasoningStage::Decomposition;
        let mut value = json!({"schema_version":1,"stage":"decomposition","summary":"Small","verdict":"already_atomic","children":[]});
        assert!(parse(stage, &value).is_err());
        value["rationale"] = json!("Fits in one PR");
        parse(stage, &value).unwrap();
        value["verdict"] = json!("needs_clarification");
        assert!(parse(stage, &value).is_err());
        value["clarification_questions"] = json!(["What is the target format?"]);
        parse(stage, &value).unwrap();
    }

    #[test]
    fn decomposition_critique_checks_targets_and_blockers() {
        let stage = ReasoningStage::DecompositionCritique;
        let mut value = json!({"schema_version":1, "stage":"decomposition_critique", "summary":"Missing test",
            "verdict":"revise", "findings":[{"severity":"blocking","category":"scope_gap",
                "target":"c1","message":"Test the operation."}], "missing_decisions":[]});
        parse(stage, &value).unwrap();
        value["verdict"] = json!("approve");
        assert!(parse(stage, &value).is_err());
        value["findings"][0]["severity"] = json!("non_blocking");
        parse(stage, &value).unwrap();
        value["findings"][0]["target"] = json!("c9");
        assert!(parse(stage, &value).is_err());
    }
}
