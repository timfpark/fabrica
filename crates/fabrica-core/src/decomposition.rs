//! ADR 0011 read-only planning contracts and prerequisite validation.

use crate::backlog::detect_prerequisite_cycles;
use crate::config::DecompositionConfig;
use crate::output::FindingSeverity;
use crate::stage::ReasoningStage;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerSource {
    Stage2TooComplex,
    ManualLabel,
    ProactiveGrooming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliverySurface {
    ParentIssueComment,
    GroomingProposalBundle,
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
