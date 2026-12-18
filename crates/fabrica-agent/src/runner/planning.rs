//! Read-only single-issue planning. Only delivery knows how to publish a proposal.

use super::decomposition::{PlanningRuntime, Prepared, fingerprint};
use fabrica_core::copilot::{BoxFuture, IssueCreditBudget};
use fabrica_core::decomposition::{
    CritiqueVerdict, DecompositionInput, DecompositionPlanner, DecompositionProposal,
    DecompositionStop as Stop, DecompositionVerdict,
};
use fabrica_core::output::StageOutputError;
use fabrica_core::telemetry::{DecompositionFailure as Failure, DecompositionSkip as Skip};
use serde_json::json;

impl DecompositionPlanner for PlanningRuntime<'_> {
    fn plan<'a>(
        &'a self,
        input: DecompositionInput<'a>,
        budget: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<DecompositionProposal, Stop>> {
        Box::pin(async move {
            let mut prepared = self.prepare(input, budget).await?;
            budget.start_decomposition();
            let result = self.draft_split(&mut prepared, budget).await;
            let verified = if matches!(result, Err(Stop::Cancelled)) {
                Err(Stop::Cancelled)
            } else {
                self.verify(input, &prepared).await
            };
            let _ = prepared.worktree.cleanup();
            if self.cancelled() {
                return Err(Stop::Cancelled);
            }
            verified?;
            result
        })
    }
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

impl PlanningRuntime<'_> {
    async fn draft_split(
        &self,
        prepared: &mut Prepared,
        budget: &mut IssueCreditBudget,
    ) -> Result<DecompositionProposal, Stop> {
        let request = &prepared.request;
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
}
