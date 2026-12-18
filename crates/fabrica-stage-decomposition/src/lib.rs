//! Read-only single-issue planning. Only delivery knows how to publish a proposal.

use fabrica_core::copilot::{BoxFuture, IssueCreditBudget};
use fabrica_core::decomposition::{
    CritiqueVerdict, DecompositionCritiqueOutput, DecompositionOutput, DecompositionPlanner,
    DecompositionProposal, DecompositionStop as Stop, DecompositionVerdict, PlanningCall,
    PlanningExecution, PlanningSnapshot,
};
use fabrica_core::output::{FindingSeverity, StageOutput, StageOutputError};
use fabrica_core::prompt::PromptContext;
use fabrica_core::telemetry::{
    DecompositionEvent as Event, DecompositionFailure as Failure, DecompositionSkip as Skip,
};
use serde_json::json;

#[cfg(test)]
mod tests;

pub struct SplitPlanner;

impl DecompositionPlanner for SplitPlanner {
    fn plan<'a>(
        &'a self,
        snapshot: &'a PlanningSnapshot,
        execution: &'a mut dyn PlanningExecution,
        budget: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<DecompositionProposal, Stop>> {
        Box::pin(draft_split(snapshot, execution, budget))
    }
}

async fn draft_split(
    snapshot: &PlanningSnapshot,
    execution: &mut dyn PlanningExecution,
    budget: &mut IssueCreditBudget,
) -> Result<DecompositionProposal, Stop> {
    let request = &snapshot.request;
    request.trigger_source.validate_policy(&request.config)?;
    execution.emit(&Event::Started {
        trigger_source: request.trigger_source,
        delivery_surface: request.delivery_surface,
        depth: snapshot.depth,
        model: &snapshot.draft_model,
    });
    let mut prompt = snapshot.prompt.clone();
    prompt.decomposition.clone_from(&request.config);
    let mut round = 0;
    loop {
        let (output, _) = run(PlanningCall::Draft(request), &prompt, execution, budget).await?;
        let StageOutput::Decomposition(plan) = output else {
            return Err(invalid("Expected a decomposition plan."));
        };
        // Scrub individual fields before validation and hashing, never serialized JSON syntax.
        let plan: DecompositionOutput = serde_json::from_value(execution.redact(&json!(plan)))
            .map_err(|_| invalid("Invalid redacted plan."))?;
        plan.validate_output(Some(request))
            .map_err(|e| validation_error(&e))?;
        match plan.verdict {
            DecompositionVerdict::AlreadyAtomic => {
                return Err(Stop::Skip(Skip::AlreadyAtomic, plan.rationale));
            }
            DecompositionVerdict::NeedsClarification => {
                return Err(Stop::Clarify(plan.clarification_questions.join("; ")));
            }
            DecompositionVerdict::Proposed => {}
        }
        let mut proposal = snapshot.proposal(plan);
        if !request.config.require_critique {
            return Ok(proposal);
        }
        prompt.candidate_proposal = json!(proposal.plan).to_string();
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
        let (output, duration_ms) =
            run(PlanningCall::Critique(&targets), &prompt, execution, budget).await?;
        let StageOutput::DecompositionCritique(critique) = output else {
            return Err(invalid("Expected a decomposition critique."));
        };
        let critique: DecompositionCritiqueOutput =
            serde_json::from_value(execution.redact(&json!(critique)))
                .map_err(|_| invalid("Invalid redacted critique."))?;
        critique
            .validate_output(&targets)
            .map_err(|e| validation_error(&e))?;
        let blocking = critique
            .findings
            .iter()
            .filter(|f| f.severity == FindingSeverity::Blocking)
            .count();
        execution.emit(&Event::CritiqueCompleted {
            proposal_id: &proposal.id,
            round,
            critique_model: &snapshot.critique_model,
            verdict: critique.verdict,
            blocking_findings: blocking,
            non_blocking_findings: critique.findings.len() - blocking,
            duration_ms,
        });
        match critique.verdict {
            CritiqueVerdict::Approve => {
                proposal.critique = Some(critique);
                return Ok(proposal);
            }
            CritiqueVerdict::Revise if round < request.config.max_critique_rounds => {
                prompt.critique_feedback = json!(critique).to_string();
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

async fn run(
    call: PlanningCall<'_>,
    prompt: &PromptContext,
    execution: &mut dyn PlanningExecution,
    budget: &mut IssueCreditBudget,
) -> Result<(StageOutput, u64), Stop> {
    budget
        .planning_credits(call.stage(), prompt.decomposition.max_credits)
        .map_err(|e| Stop::Failure(Failure::CreditExceeded, e.to_string()))?;
    execution.run(call, prompt, budget).await
}

fn invalid(detail: &str) -> Stop {
    Stop::Failure(Failure::SchemaInvalid, detail.into())
}

fn validation_error(error: &StageOutputError) -> Stop {
    let detail = error.to_string();
    let reason = if detail.contains("cycle detected") {
        Failure::CycleDetected
    } else {
        Failure::SchemaInvalid
    };
    Stop::Failure(reason, detail)
}
