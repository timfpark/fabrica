use crate::harness::{CopilotStageHarness, HarnessError, StageExecutionRequest};
use fabrica_core::agent::{StageRunError, StageRunRequest, StageRunResult, StageRunnerPort};
use fabrica_core::config::FabricaConfig;
use fabrica_core::copilot::{BoxFuture, IssueCreditBudget};
use std::sync::Arc;
use tokio::sync::watch;

/// Concrete [`StageRunnerPort`] adapter wrapping [`CopilotStageHarness`] with graceful shutdown support.
pub struct CopilotStageRunner {
    harness: Arc<CopilotStageHarness>,
    shutdown_rx: watch::Receiver<bool>,
}

impl CopilotStageRunner {
    pub fn new(harness: Arc<CopilotStageHarness>, shutdown_rx: watch::Receiver<bool>) -> Self {
        Self {
            harness,
            shutdown_rx,
        }
    }
}

impl StageRunnerPort for CopilotStageRunner {
    fn execute_stage<'a>(
        &'a self,
        config: &'a FabricaConfig,
        request: &'a StageRunRequest,
        issue_budget: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<StageRunResult, StageRunError>> {
        Box::pin(async move {
            let mut rx = self.shutdown_rx.clone();
            let harness_req = StageExecutionRequest {
                stage: request.stage.into(),
                workdir: request.workdir.clone(),
                base_sha: request.base_sha.clone(),
                rendered_prompt: request.rendered_prompt.clone(),
                correlation: request.correlation.clone(),
                validation_ctx: request.validation_ctx.clone(),
                host_profile: request.host_profile.clone(),
                copilot_home: request.copilot_home.clone(),
                timeout_override: request.timeout_override,
            };

            let res = self
                .harness
                .execute_stage_with_shutdown(config, &harness_req, issue_budget, Some(&mut rx))
                .await
                .map_err(|e| match e {
                    HarnessError::IssueBudgetExceeded { spent, limit } => {
                        StageRunError::IssueBudgetExceeded { spent, limit }
                    }
                    HarnessError::Cancelled => StageRunError::Cancelled,
                    other => StageRunError::Harness(other.to_string()),
                })?;

            Ok(StageRunResult {
                session_id: res.session_id,
                outcome: res.outcome,
                exit_code: res.exit_code,
                parsed_output: res.parsed_output,
                repaired: res.repaired,
                duration_ms: res.duration_ms,
                timing_totals: res.timing_totals,
                usage: res.usage,
                thrashing_alert: res.thrashing_alert,
                retained_log_dir: res.retained_log_dir,
                detail: res.detail,
                issue_budget_exceeded: res.issue_budget_exceeded,
                cancelled: res.cancelled,
                observed_commands: res.observed_commands,
            })
        })
    }
}
