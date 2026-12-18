//! Read-only single-issue planning. Only delivery knows how to publish a proposal.

use crate::stage_runtime::{StageAttemptOutcome, StageRuntime};
use fabrica_core::agent::{StageRunRequest, WorktreeLease};
use fabrica_core::copilot::IssueCreditBudget;
use fabrica_core::decomposition::{
    CritiqueVerdict, DecompositionCritiqueOutput, DecompositionOutput, DecompositionProposal,
    DecompositionRequest, DecompositionStop as Stop, DecompositionVerdict,
};
use fabrica_core::output::{
    FindingSeverity, OutputValidationContext, StageOutput, StageOutputError,
};
use fabrica_core::prompt::{PromptContext, PromptOverrides};
use fabrica_core::stage::ReasoningStage;
use fabrica_core::telemetry::{
    CorrelationContext, DecompositionEvent as Event, DecompositionFailure as Failure,
    DecompositionSkip as Skip, HostProfile, redact_json_value, sha256_hex,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::Path;

pub(super) struct PlanningSnapshot {
    pub request: DecompositionRequest,
    pub prompt: PromptContext,
    pub issue_hash: String,
    pub adr_hash: String,
    pub depth: u32,
    pub worktree: Box<dyn WorktreeLease>,
}

pub(super) struct SplitPlanner<'a> {
    pub stages: StageRuntime<'a>,
    pub correlation: CorrelationContext,
    pub host_profile: &'a HostProfile,
    pub copilot_home: Option<&'a Path>,
    pub overrides: &'a (dyn Fn(ReasoningStage) -> PromptOverrides + Sync),
}

pub(super) fn fingerprint(text: &str) -> String {
    sha256_hex(text.as_bytes())[..12].to_owned()
}

pub(super) fn emit(
    stages: &StageRuntime<'_>,
    correlation: &CorrelationContext,
    issue: u64,
    event: &Event<'_>,
) {
    let record = event.record(
        correlation,
        issue,
        stages.clock.now_utc(),
        &stages.redactor.read().expect("redactor lock"),
    );
    stages.telemetry.emit(record);
}

fn invalid(error: &StageOutputError) -> Stop {
    let detail = error.to_string();
    let reason = if detail.contains("cycle detected") {
        Failure::CycleDetected
    } else {
        Failure::SchemaInvalid
    };
    Stop::Failure(reason, detail)
}

impl SplitPlanner<'_> {
    pub(super) async fn draft_split(
        &self,
        prepared: &mut PlanningSnapshot,
        budget: &mut IssueCreditBudget,
    ) -> Result<DecompositionProposal, Stop> {
        let request = &prepared.request;
        emit(
            &self.stages,
            &self.correlation,
            request.issue_number,
            &Event::Started {
                trigger_source: request.trigger_source,
                delivery_surface: request.delivery_surface,
                depth: prepared.depth,
                model: self
                    .stages
                    .config
                    .resolved_model(ReasoningStage::Decomposition),
            },
        );
        let mut round = 0;
        loop {
            let plan = self.draft(prepared, budget).await?;
            plan.validate_output(Some(request))
                .map_err(|e| invalid(&e))?;
            match plan.verdict {
                DecompositionVerdict::AlreadyAtomic => {
                    return Err(Stop::Skip(Skip::AlreadyAtomic, plan.rationale));
                }
                DecompositionVerdict::NeedsClarification => {
                    return Err(Stop::Clarify(plan.clarification_questions.join("; ")));
                }
                DecompositionVerdict::Proposed => {}
            }
            let payload = json!({
                "issue_hash": prepared.issue_hash, "adr_hash": prepared.adr_hash, "plan": plan
            })
            .to_string();
            let hash = fingerprint(&payload);
            let mut proposal = DecompositionProposal {
                id: format!("dec-{}-{}", request.issue_number, &hash[..8]),
                hash,
                issue_number: request.issue_number,
                issue_hash: prepared.issue_hash.clone(),
                adr_hash: prepared.adr_hash.clone(),
                backlog_hash: fingerprint(&prepared.prompt.backlog_snapshot),
                base_sha: prepared.worktree.base_sha().into(),
                depth: prepared.depth,
                trigger_source: request.trigger_source,
                delivery_surface: request.delivery_surface,
                payload,
                plan,
                critique: None,
            };
            if !request.config.require_critique {
                return Ok(proposal);
            }
            prepared.prompt.candidate_proposal = json!(proposal.plan).to_string();
            let targets = proposal
                .plan
                .children
                .iter()
                .map(|c| c.local_id.clone())
                .chain(
                    proposal
                        .plan
                        .open_design_decisions
                        .iter()
                        .map(|d| d.decision_id.clone()),
                )
                .collect();
            let (critique, duration_ms) = self.critique(prepared, &targets, budget).await?;
            critique
                .validate_output(&targets)
                .map_err(|e| invalid(&e))?;
            self.record_critique(&proposal, &critique, round, duration_ms);
            match critique.verdict {
                CritiqueVerdict::Approve => {
                    proposal.critique = Some(critique);
                    return Ok(proposal);
                }
                CritiqueVerdict::Revise if round < request.config.max_critique_rounds => {
                    prepared.prompt.critique_feedback = json!(critique).to_string();
                    round += 1;
                }
                verdict => {
                    let reason = if verdict == CritiqueVerdict::Reject {
                        Failure::CritiqueRejected
                    } else {
                        Failure::CritiqueUnconverged
                    };
                    let findings = critique
                        .findings
                        .iter()
                        .map(|f| &f.message)
                        .chain(&critique.missing_decisions)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Err(Stop::Failure(
                        reason,
                        format!(
                            "{} Critique: {} {findings}",
                            proposal.plan.rationale, critique.summary
                        ),
                    ));
                }
            }
        }
    }

    async fn draft(
        &self,
        prepared: &PlanningSnapshot,
        budget: &mut IssueCreditBudget,
    ) -> Result<DecompositionOutput, Stop> {
        let validation = OutputValidationContext {
            decomposition: Some(prepared.request.clone()),
            ..Default::default()
        };
        let (output, _) = self
            .run(ReasoningStage::Decomposition, prepared, validation, budget)
            .await?;
        let StageOutput::Decomposition(plan) = output else {
            return Err(Stop::Failure(
                Failure::SchemaInvalid,
                "Expected a decomposition plan.".into(),
            ));
        };
        serde_json::from_value(self.redact_output(&json!(plan)))
            .map_err(|_| Stop::Failure(Failure::SchemaInvalid, "Invalid redacted plan.".into()))
    }

    async fn critique(
        &self,
        prepared: &PlanningSnapshot,
        targets: &BTreeSet<String>,
        budget: &mut IssueCreditBudget,
    ) -> Result<(DecompositionCritiqueOutput, u64), Stop> {
        let validation = OutputValidationContext {
            critique_targets: targets.clone(),
            ..Default::default()
        };
        let (output, duration) = self
            .run(
                ReasoningStage::DecompositionCritique,
                prepared,
                validation,
                budget,
            )
            .await?;
        let StageOutput::DecompositionCritique(critique) = output else {
            return Err(Stop::Failure(
                Failure::SchemaInvalid,
                "Expected a decomposition critique.".into(),
            ));
        };
        let critique =
            serde_json::from_value(self.redact_output(&json!(critique))).map_err(|_| {
                Stop::Failure(Failure::SchemaInvalid, "Invalid redacted critique.".into())
            })?;
        Ok((critique, duration))
    }

    // Scrub individual fields before validation and hashing, never serialized JSON syntax.
    fn redact_output(&self, value: &serde_json::Value) -> serde_json::Value {
        redact_json_value(value, &self.stages.redactor.read().expect("redactor lock"))
    }

    async fn run(
        &self,
        stage: ReasoningStage,
        prepared: &PlanningSnapshot,
        validation_ctx: OutputValidationContext,
        budget: &mut IssueCreditBudget,
    ) -> Result<(StageOutput, u64), Stop> {
        let worktree = &prepared.worktree;
        let mut correlation = self.correlation.clone();
        correlation.stage = Some(stage.into());
        correlation.base_sha = Some(worktree.base_sha().into());
        correlation.head_sha.clone_from(&correlation.base_sha);
        let req = StageRunRequest {
            stage,
            workdir: worktree.path().to_owned(),
            base_sha: worktree.base_sha().into(),
            rendered_prompt: self
                .stages
                .render_prompt(
                    stage,
                    &prepared.prompt,
                    &correlation,
                    &(self.overrides)(stage),
                )
                .map_err(|e| {
                    Stop::Failure(
                        Failure::SchemaInvalid,
                        self.stages.redact(&format!("prompt rendering failed: {e}")),
                    )
                })?,
            correlation,
            validation_ctx,
            host_profile: self.host_profile.clone(),
            copilot_home: self.copilot_home.map(Path::to_owned),
            timeout_override: None,
        };
        let attempt = self.stages.attempts(&req, budget).run().await;
        match attempt {
            StageAttemptOutcome::Cancelled => Err(Stop::Cancelled),
            StageAttemptOutcome::BudgetExceeded { .. } => Err(Stop::Failure(
                Failure::CreditExceeded,
                "Issue credit budget exceeded.".into(),
            )),
            StageAttemptOutcome::Failed {
                reason_code,
                detail,
            } => {
                let failure = if reason_code == "credit_exceeded" {
                    Failure::CreditExceeded
                } else if reason_code == "timeout" {
                    Failure::Timeout
                } else if detail.contains("cycle detected") {
                    Failure::CycleDetected
                } else {
                    Failure::SchemaInvalid
                };
                Err(Stop::Failure(failure, detail))
            }
            StageAttemptOutcome::Completed(result) => result
                .parsed_output
                .map(|parsed| (parsed.output, result.duration_ms))
                .ok_or_else(|| {
                    Stop::Failure(Failure::SchemaInvalid, format!("Missing {stage} output"))
                }),
        }
    }

    fn record_critique(
        &self,
        proposal: &DecompositionProposal,
        critique: &DecompositionCritiqueOutput,
        round: u32,
        duration_ms: u64,
    ) {
        let blocking = critique
            .findings
            .iter()
            .filter(|f| f.severity == FindingSeverity::Blocking)
            .count();
        emit(
            &self.stages,
            &self.correlation,
            proposal.issue_number,
            &Event::CritiqueCompleted {
                proposal_id: &proposal.id,
                round,
                critique_model: self
                    .stages
                    .config
                    .resolved_model(ReasoningStage::DecompositionCritique),
                verdict: critique.verdict,
                blocking_findings: blocking,
                non_blocking_findings: critique.findings.len() - blocking,
                duration_ms,
            },
        );
    }
}
