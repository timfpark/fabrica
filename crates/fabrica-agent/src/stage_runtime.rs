//! Foreground reasoning only. The caller holds the worktree lease through all
//! attempts and owns cleanup on every exit, including cancellation.

use chrono::{DateTime, Utc};
use fabrica_core::agent::{
    AgentRuntimePort, StageRunError, StageRunRequest, StageRunResult, StageRunnerPort,
};
use fabrica_core::config::{FabricaConfig, LogLevel};
use fabrica_core::copilot::{IssueCreditBudget, PlanningCreditError, StageOutcome};
use fabrica_core::prompt::{PromptContext, PromptError, PromptOverrides, render_stage_prompt};
use fabrica_core::secret::SecretRedactor;
use fabrica_core::stage::{ReasoningStage, WorkspaceMode};
use fabrica_core::telemetry::{CorrelationContext, LogRecord, TelemetrySink, events};
use serde_json::{Map, json};
use std::ops::ControlFlow::{self, Break, Continue};
use std::sync::RwLock;
use std::time::Duration;

const MAX_TRANSIENT_STAGE_RETRIES: u32 = 3;
const MAX_READONLY_TIMEOUT_RETRIES: u32 = 1;

#[derive(Clone, Copy)]
pub(crate) struct StageRuntime<'a> {
    pub config: &'a FabricaConfig,
    pub runner: &'a dyn StageRunnerPort,
    pub clock: &'a dyn AgentRuntimePort,
    pub telemetry: &'a dyn TelemetrySink,
    pub redactor: &'a RwLock<SecretRedactor>,
    pub transient_retry_base_delay: Duration,
}

pub(crate) enum StageAttemptOutcome {
    Completed(Box<StageRunResult>),
    Cancelled,
    BudgetExceeded { spent: f64, limit: f64 },
    Failed { reason_code: String, detail: String },
}

/// A continuation keeps both retry counters bound to the original request and budget.
pub(crate) struct StageAttempts<'a> {
    runtime: StageRuntime<'a>,
    request: &'a StageRunRequest,
    budget: &'a mut IssueCreditBudget,
    transient: u32,
    timeout: u32,
}

impl<'a> StageRuntime<'a> {
    pub fn attempts(
        self,
        request: &'a StageRunRequest,
        budget: &'a mut IssueCreditBudget,
    ) -> StageAttempts<'a> {
        StageAttempts {
            runtime: self,
            request,
            budget,
            transient: 0,
            timeout: 0,
        }
    }

    pub fn redact(&self, text: &str) -> String {
        self.redactor
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .redact(text)
    }

    pub fn emit_issue_budget_exceeded(&self, corr: &CorrelationContext, spent: f64, limit: f64) {
        let mut fields = Map::new();
        fields.insert("scope".to_string(), json!("issue"));
        fields.insert("credits_used".to_string(), json!(spent));
        fields.insert("credit_limit".to_string(), json!(limit));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::BUDGET_EXCEEDED,
            corr,
            self.clock.now_utc(),
            fields,
        ));
    }

    pub fn render_prompt(
        &self,
        stage: ReasoningStage,
        ctx: &PromptContext,
        corr: &CorrelationContext,
        overrides: &PromptOverrides,
    ) -> Result<String, PromptError> {
        let mut advisory;
        let validity = &self.config.checks.test_validity;
        let ctx = if validity.mode == fabrica_core::config::TestValidityMode::Advisory {
            advisory = ctx.clone();
            advisory.test_suite = validity.suites.first().cloned();
            &advisory
        } else {
            ctx
        };
        let rendered = render_stage_prompt(stage, ctx, overrides, &self.config.prompts.budgets)?;
        let now = self.clock.now_utc();
        for trunc in &rendered.truncations {
            let mut fields = Map::new();
            fields.insert("category".to_string(), json!(trunc.category));
            fields.insert("original_bytes".to_string(), json!(trunc.original_bytes));
            fields.insert("budget_bytes".to_string(), json!(trunc.budget_bytes));
            fields.insert("omitted_bytes".to_string(), json!(trunc.omitted_bytes));
            self.telemetry.emit(LogRecord::new(
                LogLevel::Warn,
                events::PROMPT_TRUNCATED,
                corr,
                now,
                fields,
            ));
        }
        let mut fields = Map::new();
        fields.insert(
            "template_source".to_string(),
            json!(rendered.template_source),
        );
        fields.insert("append_files".to_string(), json!(rendered.append_files));
        fields.insert("rendered_bytes".to_string(), json!(rendered.rendered_bytes));
        fields.insert(
            "truncated".to_string(),
            json!(!rendered.truncations.is_empty()),
        );
        self.telemetry.emit(LogRecord::new(
            LogLevel::Debug,
            events::PROMPT_RENDERED,
            corr,
            now,
            fields,
        ));
        Ok(rendered.content)
    }

    pub fn phase(&self, corr: &CorrelationContext, phase: &'static str) -> StagePhase<'a> {
        StagePhase {
            clock: self.clock,
            telemetry: self.telemetry,
            corr: corr.clone(),
            phase,
            started_at: self.clock.now_utc(),
            emitted: false,
        }
    }
}

impl StageAttempts<'_> {
    pub async fn run_once(mut self) -> StageAttemptOutcome {
        self.transient = MAX_TRANSIENT_STAGE_RETRIES;
        self.timeout = MAX_READONLY_TIMEOUT_RETRIES;
        self.run().await
    }

    pub async fn run(mut self) -> StageAttemptOutcome {
        loop {
            match self.attempt().await {
                Break(outcome) => return outcome,
                Continue(next) => self = next,
            }
        }
    }

    /// Return control after backoff so a caller can revalidate before retrying.
    pub async fn attempt(mut self) -> ControlFlow<StageAttemptOutcome, Self> {
        let runtime = self.runtime;
        let stage = self.request.stage;
        if runtime.clock.is_shutdown() {
            return Break(StageAttemptOutcome::Cancelled);
        }
        self.check_allowance()?;

        // The port charges each process (including repair) and reports one invocation.
        // Await teardown even on shutdown; never charge the returned aggregate usage.
        let result = runtime
            .runner
            .execute_stage(runtime.config, self.request, self.budget)
            .await;
        if runtime.clock.is_shutdown() {
            return Break(StageAttemptOutcome::Cancelled);
        }
        let res = match result {
            Ok(res) if res.cancelled => return Break(StageAttemptOutcome::Cancelled),
            Ok(res) => res,
            Err(StageRunError::Cancelled) => return Break(StageAttemptOutcome::Cancelled),
            Err(StageRunError::IssueBudgetExceeded { spent, limit }) => {
                return Break(StageAttemptOutcome::BudgetExceeded { spent, limit });
            }
            Err(StageRunError::Harness(msg)) => {
                return Break(StageAttemptOutcome::Failed {
                    reason_code: "harness_error".into(),
                    detail: runtime.redact(&msg),
                });
            }
        };
        // The port already reports its own budget errors and flagged overages.
        if res.issue_budget_exceeded || self.budget.is_exceeded() {
            return Break(self.budget_exceeded(res.issue_budget_exceeded));
        }
        if let Err(error) = self.planning_credits() {
            if error == PlanningCreditError::Exceeded {
                return Break(Self::planning_failure(error));
            }
            // A repair denied by the harness is reported as a schema failure.
            if let Some(detail) = res
                .detail
                .as_deref()
                .filter(|d| d.starts_with("credit_exceeded:"))
            {
                return Break(StageAttemptOutcome::Failed {
                    reason_code: "credit_exceeded".into(),
                    detail: runtime.redact(detail),
                });
            }
        }
        match res.outcome {
            StageOutcome::Success => Break(StageAttemptOutcome::Completed(Box::new(res))),
            StageOutcome::TransientError if self.transient < MAX_TRANSIENT_STAGE_RETRIES => {
                self.check_allowance()?;
                let backoff = runtime
                    .transient_retry_base_delay
                    .saturating_mul(1 << self.transient);
                self.transient += 1;
                if runtime.clock.sleep_or_shutdown(backoff).await {
                    Break(StageAttemptOutcome::Cancelled)
                } else {
                    Continue(self)
                }
            }
            StageOutcome::Timeout
                if stage.workspace_mode() == WorkspaceMode::ReadOnly
                    && self.timeout < MAX_READONLY_TIMEOUT_RETRIES =>
            {
                self.check_allowance()?;
                self.timeout += 1;
                Continue(self)
            }
            other => Break(StageAttemptOutcome::Failed {
                reason_code: other.as_str().into(),
                detail: res.detail.as_deref().map_or_else(
                    || format!("stage exited with {}", other.as_str()),
                    |detail| runtime.redact(detail),
                ),
            }),
        }
    }

    // Finishing exactly at the cap is valid, starting another process is not.
    fn check_allowance(&self) -> ControlFlow<StageAttemptOutcome> {
        if matches!(self.request.stage, ReasoningStage::Delivery(_))
            && self.budget.is_at_or_over_limit()
        {
            return Break(self.budget_exceeded(false));
        }
        if let Err(error) = self.planning_credits() {
            return Break(Self::planning_failure(error));
        }
        Continue(())
    }

    fn planning_credits(&self) -> Result<Option<f64>, PlanningCreditError> {
        self.budget.planning_credits(
            self.request.stage,
            self.runtime.config.decomposition.max_credits,
        )
    }

    fn planning_failure(error: PlanningCreditError) -> StageAttemptOutcome {
        StageAttemptOutcome::Failed {
            reason_code: "credit_exceeded".into(),
            detail: error.to_string(),
        }
    }

    fn budget_exceeded(&self, reported_by_port: bool) -> StageAttemptOutcome {
        let spent = self.budget.spent();
        let limit = self.budget.limit().unwrap_or(0.0);
        if !reported_by_port {
            self.runtime
                .emit_issue_budget_exceeded(&self.request.correlation, spent, limit);
        }
        StageAttemptOutcome::BudgetExceeded { spent, limit }
    }
}

/// Close the active segment on early returns, but never include polling sleeps.
pub(crate) struct StagePhase<'a> {
    clock: &'a dyn AgentRuntimePort,
    telemetry: &'a dyn TelemetrySink,
    pub corr: CorrelationContext,
    phase: &'static str,
    started_at: DateTime<Utc>,
    emitted: bool,
}

impl StagePhase<'_> {
    pub fn finish(mut self) -> DateTime<Utc> {
        self.emit_now()
    }

    pub async fn sleep_or_shutdown(&mut self, duration: Duration) -> bool {
        self.emit_now();
        if self.clock.sleep_or_shutdown(duration).await {
            return true;
        }
        self.started_at = self.clock.now_utc();
        self.emitted = false;
        false
    }

    fn emit_now(&mut self) -> DateTime<Utc> {
        let completed_at = self.clock.now_utc();
        if !self.emitted {
            self.emitted = true;
            self.telemetry.emit(LogRecord::stage_completed(
                &self.corr,
                self.phase,
                self.started_at,
                completed_at,
            ));
        }
        completed_at
    }
}

impl Drop for StagePhase<'_> {
    fn drop(&mut self) {
        if !self.emitted {
            self.emit_now();
        }
    }
}
