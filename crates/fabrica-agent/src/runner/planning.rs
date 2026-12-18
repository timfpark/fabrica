//! Bind the shared attempt runtime to one read-only checkout for the entire split.

use crate::stage_runtime::{StageAttemptOutcome, StageRuntime};
use fabrica_core::agent::{StageRunRequest, WorktreeLease};
use fabrica_core::copilot::{BoxFuture, IssueCreditBudget};
use fabrica_core::decomposition::{DecompositionStop as Stop, PlanningCall, PlanningExecution};
use fabrica_core::output::{OutputValidationContext, StageOutput};
use fabrica_core::prompt::{PromptContext, PromptOverrides};
use fabrica_core::stage::ReasoningStage;
use fabrica_core::telemetry::{
    CorrelationContext, DecompositionEvent as Event, DecompositionFailure as Failure, HostProfile,
    redact_json_value,
};
use std::path::Path;

pub(super) struct PlanningAttempts<'a> {
    pub stages: StageRuntime<'a>,
    pub worktree: &'a dyn WorktreeLease,
    pub correlation: CorrelationContext,
    pub host_profile: &'a HostProfile,
    pub copilot_home: Option<&'a Path>,
    pub overrides: &'a (dyn Fn(ReasoningStage) -> PromptOverrides + Sync),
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

impl PlanningExecution for PlanningAttempts<'_> {
    fn emit(&mut self, event: &Event<'_>) {
        emit(
            &self.stages,
            &self.correlation,
            self.correlation.issue_number.expect("planning issue"),
            event,
        );
    }

    fn redact(&self, value: &serde_json::Value) -> serde_json::Value {
        redact_json_value(value, &self.stages.redactor.read().expect("redactor lock"))
    }

    fn run<'a>(
        &'a mut self,
        call: PlanningCall<'a>,
        prompt: &'a PromptContext,
        budget: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<(StageOutput, u64), Stop>> {
        Box::pin(async move {
            let stage = call.stage();
            let mut validation_ctx = OutputValidationContext::default();
            match call {
                PlanningCall::Draft(request) => {
                    validation_ctx.decomposition = Some(request.clone());
                }
                PlanningCall::Critique(targets) => {
                    validation_ctx.critique_targets.clone_from(targets);
                }
            }
            let mut correlation = self.correlation.clone();
            correlation.stage = Some(stage.into());
            correlation.base_sha = Some(self.worktree.base_sha().into());
            correlation.head_sha.clone_from(&correlation.base_sha);
            let req = StageRunRequest {
                stage,
                workdir: self.worktree.path().to_owned(),
                base_sha: self.worktree.base_sha().into(),
                rendered_prompt: self
                    .stages
                    .render_prompt(stage, prompt, &correlation, &(self.overrides)(stage))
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
            match self.stages.attempts(&req, budget).run().await {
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
        })
    }
}
