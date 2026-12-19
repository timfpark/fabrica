use crate::ephemeral::{DEFAULT_MAX_RETAINED_FAILED_LOGS, EphemeralDirError, EphemeralStageDir};
use crate::settings::{SandboxSettingsSetupError, ensure_copilot_sandbox_settings};
use chrono::{DateTime, Utc};
use fabrica_core::config::{FabricaConfig, LogLevel};
use fabrica_core::copilot::{
    CopilotInvocationSpec, CopilotStreamTracker, DEFAULT_TEARDOWN_GRACE_SECONDS,
    GitCommitExpectation, GitPostConditionVerifier, IssueCreditBudget, LocalTimingTotals,
    ObservedCommandEvent, PlanningCreditError, ReadOnlyCredentialProvider, ReadOnlyTokenLease,
    StageOutcome, StreamObservation, ThrashingAlert, bound_git_violation, build_copilot_args,
    build_copilot_child_env, check_git_post_conditions, classify_nonzero_exit,
    is_otel_enabled_from_env,
};
use fabrica_core::output::{
    CiFixStatus, ConflictResolutionStatus, ExtractionSource, FeedbackStatus, ImplementationStatus,
    OutputValidationContext, ParsedStageOutput, StageOutput, parse_and_validate_stage_output,
};
use fabrica_core::prompt::render_repair_prompt;
use fabrica_core::secret::SecretRedactor;
use fabrica_core::stage::{ReasoningStage, Stage};
use fabrica_core::telemetry::{
    CommandClassifier, CommandSource, CopilotUsage, CorrelationContext, HostProfile, LogRecord,
    METRIC_COMMAND_DURATION_MS, METRIC_COPILOT_CREDITS, METRIC_COPILOT_TOKENS,
    METRIC_STAGE_DURATION_MS, MetricRecord, MetricsSinkPort, OtelCorrelationContext, TelemetrySink,
    compute_issue_trace_id, event_fields, events, new_span_id_hex,
};
#[cfg(unix)]
use process_wrap::tokio::ProcessSession;
use process_wrap::tokio::TokioCommandWrap;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use uuid::Uuid;

#[cfg(unix)]
const POSIX_SIGTERM: i32 = 15;

#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    #[error("{0}")]
    EphemeralDir(#[from] EphemeralDirError),

    #[error("{0}")]
    SandboxSettings(#[from] SandboxSettingsSetupError),

    #[error("failed to spawn copilot subprocess: {0}")]
    Spawn(String),

    #[error("failed to acquire read-only GitHub credential: {0}")]
    ReadOnlyCredential(String),

    #[error("cumulative issue credit budget exceeded ({spent:.2} > {limit:.2})")]
    IssueBudgetExceeded { spent: f64, limit: f64 },

    #[error(transparent)]
    PlanningCredits(#[from] PlanningCreditError),

    #[error("stage execution cancelled by shutdown signal")]
    Cancelled,
}

/// Request describing a single Copilot CLI stage execution.
#[derive(Debug, Clone)]
pub struct StageExecutionRequest {
    pub stage: ReasoningStage,
    pub workdir: PathBuf,
    /// Exact base commit SHA recorded when the stage worktree was created.
    pub base_sha: String,
    /// Rendered prompt markdown to write to `<ephemeral_dir>/prompt.md`.
    pub rendered_prompt: String,
    pub correlation: CorrelationContext,
    pub validation_ctx: OutputValidationContext,
    pub host_profile: HostProfile,
    /// Optional explicit `COPILOT_HOME` to verify/configure sandbox auth isolation.
    pub copilot_home: Option<PathBuf>,
    /// Optional timeout override (defaults to `config.timeouts.for_stage(stage)`).
    pub timeout_override: Option<Duration>,
}

/// Deterministic outcome and telemetry summary of a stage invocation.
#[derive(Debug, Clone)]
pub struct StageExecutionResult {
    pub session_id: String,
    pub outcome: StageOutcome,
    pub exit_code: Option<i32>,
    pub parsed_output: Option<ParsedStageOutput>,
    pub repaired: bool,
    pub duration_ms: u64,
    pub timing_totals: LocalTimingTotals,
    pub usage: Option<CopilotUsage>,
    pub thrashing_alert: Option<ThrashingAlert>,
    pub retained_log_dir: Option<PathBuf>,
    pub detail: Option<String>,
    pub issue_budget_exceeded: bool,
    pub cancelled: bool,
    pub observed_commands: Vec<ObservedCommandEvent>,
}

/// Non-interactive Copilot CLI stage invocation harness per ADR 0003.
pub struct CopilotStageHarness {
    copilot_bin: String,
    gh_bin: String,
    teardown_grace: Duration,
    max_retained_failed_logs: usize,
    redactor: Arc<RwLock<SecretRedactor>>,
    telemetry: Arc<dyn TelemetrySink>,
    metrics: Arc<dyn MetricsSinkPort>,
    credentials: Arc<dyn ReadOnlyCredentialProvider>,
    git_verifier: Arc<dyn GitPostConditionVerifier>,
}

impl CopilotStageHarness {
    pub fn new(
        redactor: Arc<RwLock<SecretRedactor>>,
        telemetry: Arc<dyn TelemetrySink>,
        metrics: Arc<dyn MetricsSinkPort>,
        credentials: Arc<dyn ReadOnlyCredentialProvider>,
        git_verifier: Arc<dyn GitPostConditionVerifier>,
    ) -> Self {
        Self {
            copilot_bin: "copilot".to_string(),
            gh_bin: "gh".to_string(),
            teardown_grace: Duration::from_secs(DEFAULT_TEARDOWN_GRACE_SECONDS),
            max_retained_failed_logs: DEFAULT_MAX_RETAINED_FAILED_LOGS,
            redactor,
            telemetry,
            metrics,
            credentials,
            git_verifier,
        }
    }

    #[must_use]
    pub fn with_binaries(
        mut self,
        copilot_bin: impl Into<String>,
        gh_bin: impl Into<String>,
    ) -> Self {
        self.copilot_bin = copilot_bin.into();
        self.gh_bin = gh_bin.into();
        self
    }

    #[must_use]
    pub const fn with_teardown_grace(mut self, grace: Duration) -> Self {
        self.teardown_grace = grace;
        self
    }

    /// Executes a complete Copilot CLI stage with credential isolation, streaming telemetry,
    /// timeout/thrashing teardown, Git post-condition checks, optional single repair pass,
    /// cumulative credit accounting, and redacted failure-log retention.
    pub async fn execute_stage(
        &self,
        config: &FabricaConfig,
        req: &StageExecutionRequest,
        issue_budget: &mut IssueCreditBudget,
    ) -> Result<StageExecutionResult, HarnessError> {
        self.execute_stage_with_shutdown(config, req, issue_budget, None)
            .await
    }

    /// Executes a complete Copilot CLI stage with graceful shutdown cancellation support.
    /// If `shutdown` becomes `true`, any active child `copilot` process group is torn down
    /// cleanly (`SIGTERM` -> grace -> `SIGKILL`), `GH_CONFIG_DIR` is purged, and any minted
    /// read-only App token is revoked before returning [`HarnessError::Cancelled`].
    pub async fn execute_stage_with_shutdown(
        &self,
        config: &FabricaConfig,
        req: &StageExecutionRequest,
        issue_budget: &mut IssueCreditBudget,
        mut shutdown: Option<&mut tokio::sync::watch::Receiver<bool>>,
    ) -> Result<StageExecutionResult, HarnessError> {
        if shutdown.as_deref().is_some_and(|rx| *rx.borrow()) {
            return Err(HarnessError::Cancelled);
        }

        let setup_started_at = Utc::now();
        let session_id = Uuid::new_v4().to_string();
        let mut corr = req.correlation.clone();
        corr.stage = Some(req.stage.into());
        corr.copilot_session_id = Some(session_id.clone());
        if corr.issue_trace_id.is_none()
            && let Some(issue) = corr.issue_number
            && !corr.repo.is_empty()
        {
            corr.issue_trace_id = Some(compute_issue_trace_id(&corr.repo, issue));
        }

        // Pre-stage cumulative per-issue credit check (ADR 0003 Section 2).
        if issue_budget.is_exceeded() {
            let limit = issue_budget.limit().unwrap_or(0.0);
            self.emit_budget_exceeded(&corr, "issue", issue_budget.spent(), limit);
            return Err(HarnessError::IssueBudgetExceeded {
                spent: issue_budget.spent(),
                limit,
            });
        }
        let planning_credits =
            issue_budget.planning_credits(req.stage, config.decomposition.max_credits)?;

        let ephemeral = EphemeralStageDir::create()?;
        ephemeral.write_prompt(&req.rendered_prompt)?;

        let effective_copilot_home = req
            .copilot_home
            .as_deref()
            .unwrap_or_else(|| ephemeral.copilot_home_dir());

        if config.sandbox_for_stage(req.stage) {
            ensure_copilot_sandbox_settings(effective_copilot_home)?;
        }

        // Acquire optional read-only GitHub credential, register it with the redactor,
        // and provision per-invocation GH_CONFIG_DIR.
        let repo_for_cred = if corr.repo.is_empty() {
            config.repo.as_deref().unwrap_or("")
        } else {
            &corr.repo
        };

        let lease: Option<ReadOnlyTokenLease> = if repo_for_cred.is_empty() {
            None
        } else {
            self.credentials
                .acquire_for_repo(repo_for_cred)
                .await
                .map_err(|e| HarnessError::ReadOnlyCredential(self.redact(&e.to_string())))?
        };

        if let Some(ref active_lease) = lease {
            if let Ok(mut guard) = self.redactor.write() {
                guard.register(&active_lease.token);
            }
            let redactor_snap = self.redactor_snapshot();
            if let Err(err) = ephemeral
                .provision_gh_config_dir(&self.gh_bin, &active_lease.token, &redactor_snap)
                .await
            {
                ephemeral.purge_gh_config_dir();
                let _ = self.credentials.revoke(active_lease).await;
                return Err(HarnessError::EphemeralDir(err));
            }
        }

        let timeout = req
            .timeout_override
            .unwrap_or_else(|| Duration::from_secs(config.timeouts.for_stage(req.stage)));

        let mut spec = CopilotInvocationSpec::from_config(
            config,
            req.stage,
            &req.workdir,
            ephemeral.root(),
            session_id.clone(),
            lease.is_some(),
            false,
        );
        cap_planning_credits(&mut spec, planning_credits);

        // The primary process and its optional repair share one invocation.
        let invoked_at = Utc::now();
        if matches!(
            spec.stage,
            ReasoningStage::Delivery(Stage::Readiness | Stage::Implementation)
        ) || (spec.stage == Stage::CiFix && corr.pr_number.is_none())
        {
            self.telemetry.emit(LogRecord::stage_completed(
                &corr,
                "harness_setup",
                setup_started_at,
                invoked_at,
            ));
        }
        self.emit_copilot_invoked(&corr, &spec, timeout, invoked_at);
        let mut invocation = PendingInvocation {
            telemetry: self.telemetry.as_ref(),
            corr: &corr,
            spec: &spec,
            started: Instant::now(),
            emitted: false,
        };
        let run_result = self
            .run_copilot_process(
                config,
                &spec,
                &ephemeral,
                effective_copilot_home,
                &corr,
                &req.host_profile,
                timeout,
                config.copilot.max_consecutive_identical_tool_failures,
                shutdown.as_deref_mut(),
            )
            .await
            .inspect_err(|_| invocation.interrupt("failed"))
            .and_then(|raw| {
                if raw.cancelled {
                    invocation.finish("cancelled", None, raw.duration_ms, &raw.timing_totals, None);
                    Err(HarnessError::Cancelled)
                } else {
                    Ok(raw)
                }
            });

        // Unconditionally purge GH_CONFIG_DIR and revoke minted App token on exit (ADR 0003).
        ephemeral.purge_gh_config_dir();
        if let Some(ref active_lease) = lease {
            let _ = self.credentials.revoke(active_lease).await;
        }

        let raw = run_result?;

        let mut total_usage = self.resolve_usage(ephemeral.usage_file(), &raw, &corr);
        let mut total_duration_ms = raw.duration_ms;
        let mut terminal_exit_code = raw.exit_code;
        let mut repair_failure = None;

        issue_budget.record_invocation(req.stage, total_usage.as_ref().and_then(|u| u.ai_credits));

        // Determine initial outcome & run optional bounded single repair pass on schema_error.
        let mut repaired = false;
        let mut parsed_output: Option<ParsedStageOutput> = None;
        let mut detail: Option<String> = None;
        let mut outcome: StageOutcome;

        if raw.timed_out {
            outcome = StageOutcome::Timeout;
            detail = Some(format!(
                "stage '{}' exceeded wall-clock timeout of {}s",
                req.stage.as_str(),
                timeout.as_secs()
            ));
        } else if let Some(ref alert) = raw.thrashing_alert {
            outcome = StageOutcome::ToolThrashing;
            detail = Some(format!(
                "tool '{}' failed {} consecutive times (threshold {})",
                alert.tool_name, alert.consecutive_failures, alert.threshold
            ));
        } else if raw.exit_code != Some(0) {
            outcome =
                classify_nonzero_exit(raw.exit_code.unwrap_or(-1), &raw.stderr, &raw.stream_errors);
            detail = Some(self.redact(raw.stderr.trim()));
        } else {
            let assistant_msg = raw.final_assistant_message.as_deref().unwrap_or("");
            match parse_and_validate_stage_output(req.stage, assistant_msg, &req.validation_ctx) {
                Ok(parsed) => {
                    if parsed.source == ExtractionSource::TrailingJsonFallback {
                        self.emit_output_fallback(&corr, "missing_sentinels");
                    }
                    parsed_output = Some(parsed);
                    outcome = StageOutcome::Success;
                }
                Err(first_err) => {
                    let validation_errors = first_err.error_messages();
                    let repair_res = self
                        .run_single_repair_pass(
                            config,
                            req,
                            issue_budget,
                            &corr,
                            assistant_msg,
                            &validation_errors,
                            timeout,
                            shutdown,
                        )
                        .await;

                    match repair_res {
                        Ok(repair_out) => {
                            total_duration_ms =
                                total_duration_ms.saturating_add(repair_out.duration_ms);
                            issue_budget.record_invocation(
                                req.stage,
                                repair_out.usage.as_ref().and_then(|u| u.ai_credits),
                            );
                            total_usage = merge_usage(total_usage, repair_out.usage);
                            if repair_out.cancelled {
                                invocation.finish(
                                    "cancelled",
                                    None,
                                    total_duration_ms,
                                    &raw.timing_totals,
                                    total_usage.as_ref(),
                                );
                                return Err(HarnessError::Cancelled);
                            }
                            terminal_exit_code = repair_out.exit_code;
                            repair_failure = repair_out.failure;
                            if let Some(repaired_parsed) = repair_out.parsed {
                                repaired = true;
                                if repaired_parsed.source == ExtractionSource::TrailingJsonFallback
                                {
                                    self.emit_output_fallback(&corr, "missing_sentinels");
                                }
                                self.emit_output_repaired(&corr, &validation_errors, true);
                                parsed_output = Some(repaired_parsed);
                                outcome = StageOutcome::Success;
                            } else {
                                self.emit_output_repaired(&corr, &validation_errors, false);
                                outcome = StageOutcome::SchemaError;
                                detail = Some(self.redact(&validation_errors.join("; ")));
                            }
                        }
                        Err(HarnessError::PlanningCredits(error)) => {
                            outcome = StageOutcome::SchemaError;
                            detail = Some(format!("{error} before repair"));
                        }
                        Err(repair_err) => {
                            terminal_exit_code = None;
                            repair_failure = Some("failed");
                            self.emit_output_repaired(&corr, &validation_errors, false);
                            outcome = StageOutcome::SchemaError;
                            detail = Some(self.redact(&format!(
                                "{}; repair error: {repair_err}",
                                validation_errors.join("; ")
                            )));
                        }
                    }
                }
            }
        }

        // Verify post-exit Git invariants whenever output succeeded (or read-only stage exited 0).
        if outcome == StageOutcome::Success
            && let Some(ref parsed) = parsed_output
        {
            let commit_expectation = output_commit_expectation(&parsed.output);
            let sync_target = match commit_expectation {
                GitCommitExpectation::RequireNewCommits => {
                    req.validation_ctx.expected_sync_target_sha.as_deref()
                }
                _ => None,
            };
            match self.git_verifier.inspect_worktree(
                &req.workdir,
                &req.base_sha,
                sync_target,
                &self.redactor_snapshot(),
            ) {
                Ok(wt_state) => {
                    if let Err(violation) = check_git_post_conditions(
                        req.stage,
                        &req.base_sha,
                        &wt_state,
                        commit_expectation,
                    ) {
                        outcome = StageOutcome::ContractViolation;
                        detail = Some(bound_git_violation(self.redact(&violation)));
                        parsed_output = None;
                    }
                }
                Err(git_err) => {
                    outcome = StageOutcome::ContractViolation;
                    detail = Some(self.redact(&git_err.to_string()));
                    parsed_output = None;
                }
            }
        }

        // Check cumulative per-issue credit budget after stage completion.
        let issue_budget_exceeded = issue_budget.is_exceeded();
        if issue_budget_exceeded {
            self.emit_budget_exceeded(
                &corr,
                "issue",
                issue_budget.spent(),
                issue_budget.limit().unwrap_or(0.0),
            );
        }

        // Retain redacted copilot-logs/ on non-success exits when failed_log_dir is configured.
        let retained_log_dir = if !outcome.is_success()
            && let Some(ref failed_dir) = config.observability.failed_log_dir
        {
            let redactor_snap = self.redactor_snapshot();
            ephemeral
                .retain_redacted_logs(
                    &PathBuf::from(failed_dir),
                    &session_id,
                    &redactor_snap,
                    self.max_retained_failed_logs,
                )
                .ok()
        } else {
            None
        };

        // A failed repair still returns SchemaError to the stage retry policy.
        invocation.finish(
            repair_failure.unwrap_or_else(|| outcome.as_str()),
            terminal_exit_code,
            total_duration_ms,
            &raw.timing_totals,
            total_usage.as_ref(),
        );
        self.record_stage_metrics(
            &corr,
            &spec,
            outcome,
            total_duration_ms,
            total_usage.as_ref(),
        );

        Ok(StageExecutionResult {
            session_id,
            outcome,
            exit_code: raw.exit_code,
            parsed_output,
            repaired,
            duration_ms: total_duration_ms,
            timing_totals: raw.timing_totals,
            usage: total_usage,
            thrashing_alert: raw.thrashing_alert,
            retained_log_dir,
            detail,
            issue_budget_exceeded,
            cancelled: false,
            observed_commands: raw.observed_commands,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_single_repair_pass(
        &self,
        config: &FabricaConfig,
        req: &StageExecutionRequest,
        issue_budget: &IssueCreditBudget,
        corr: &CorrelationContext,
        malformed_response: &str,
        validation_errors: &[String],
        timeout: Duration,
        shutdown: Option<&mut tokio::sync::watch::Receiver<bool>>,
    ) -> Result<RepairPassResult, HarnessError> {
        let planning_credits =
            issue_budget.planning_credits(req.stage, config.decomposition.max_credits)?;
        let repair_ephemeral = EphemeralStageDir::create()?;
        let repair_prompt = render_repair_prompt(req.stage, malformed_response, validation_errors);
        repair_ephemeral.write_prompt(&repair_prompt)?;

        let effective_copilot_home = req
            .copilot_home
            .as_deref()
            .unwrap_or_else(|| repair_ephemeral.copilot_home_dir());
        if config.sandbox_for_stage(req.stage) {
            ensure_copilot_sandbox_settings(effective_copilot_home)?;
        }

        let repair_session_id = Uuid::new_v4().to_string();
        let mut repair_corr = corr.clone();
        repair_corr.copilot_session_id = Some(repair_session_id.clone());

        let mut repair_spec = CopilotInvocationSpec::from_config(
            config,
            req.stage,
            &req.workdir,
            repair_ephemeral.root(),
            repair_session_id,
            false, // Repair pass receives empty GH_CONFIG_DIR and no read credential
            true,
        );
        cap_planning_credits(&mut repair_spec, planning_credits);

        let raw = self
            .run_copilot_process(
                config,
                &repair_spec,
                &repair_ephemeral,
                effective_copilot_home,
                &repair_corr,
                &req.host_profile,
                timeout,
                config.copilot.max_consecutive_identical_tool_failures,
                shutdown,
            )
            .await?;

        repair_ephemeral.purge_gh_config_dir();
        let usage = if raw.cancelled {
            None
        } else {
            self.resolve_usage(repair_ephemeral.usage_file(), &raw, &repair_corr)
        };
        let failure = if raw.timed_out {
            Some(StageOutcome::Timeout.as_str())
        } else if raw.thrashing_alert.is_some() {
            Some(StageOutcome::ToolThrashing.as_str())
        } else if raw.exit_code != Some(0) {
            Some("failed")
        } else {
            None
        };
        let parsed = if failure.is_none() {
            let msg = raw.final_assistant_message.as_deref().unwrap_or("");
            parse_and_validate_stage_output(req.stage, msg, &req.validation_ctx).ok()
        } else {
            None
        };

        Ok(RepairPassResult {
            parsed,
            duration_ms: raw.duration_ms,
            usage,
            cancelled: raw.cancelled,
            failure,
            exit_code: raw.exit_code,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_copilot_process(
        &self,
        config: &FabricaConfig,
        spec: &CopilotInvocationSpec,
        ephemeral: &EphemeralStageDir,
        copilot_home: &std::path::Path,
        corr: &CorrelationContext,
        host_profile: &HostProfile,
        timeout: Duration,
        thrashing_threshold: u32,
        mut shutdown: Option<&mut tokio::sync::watch::Receiver<bool>>,
    ) -> Result<RawProcessRun, HarnessError> {
        let args = build_copilot_args(spec);

        let otel_enabled = is_otel_enabled_from_env(|k| std::env::var(k).ok());
        let existing_otel_attrs = std::env::var("OTEL_RESOURCE_ATTRIBUTES").ok();
        let otel_ctx = OtelCorrelationContext {
            agent: corr.agent.clone(),
            repo: corr.repo.clone(),
            run_id: corr.run_id.clone(),
            workflow: corr.workflow.clone(),
            stage: corr.stage.clone(),
            issue_number: corr.issue_number,
            issue_trace_id: corr.issue_trace_id.clone(),
            pr_number: corr.pr_number,
        };
        let span_id = new_span_id_hex();
        let child_env = build_copilot_child_env(
            ephemeral.gh_config_dir(),
            copilot_home,
            (!corr.repo.is_empty()).then_some(corr.repo.as_str()),
            spec.has_read_only_gh_credential,
            otel_enabled,
            existing_otel_attrs.as_deref(),
            Some(&otel_ctx),
            Some(&span_id),
        );

        let mut wrap = TokioCommandWrap::with_new(&self.copilot_bin, |cmd| {
            cmd.args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            for key in &child_env.removals {
                cmd.env_remove(key);
            }
            for (k, v) in &child_env.overrides {
                cmd.env(k, v);
            }
        });

        #[cfg(unix)]
        wrap.wrap(ProcessSession);

        let started = Instant::now();
        let mut child = wrap
            .spawn()
            .map_err(|e| HarnessError::Spawn(self.redact(&e.to_string())))?;

        let stdout = child
            .stdout()
            .take()
            .ok_or_else(|| HarnessError::Spawn("failed to capture copilot stdout".to_string()))?;
        let stderr = child
            .stderr()
            .take()
            .ok_or_else(|| HarnessError::Spawn("failed to capture copilot stderr".to_string()))?;

        // Drain stderr concurrently to prevent pipe deadlock.
        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut reader = stderr;
            let _ = reader.read_to_end(&mut buf).await;
            String::from_utf8_lossy(&buf).into_owned()
        });

        let classifier = CommandClassifier::from_config(&config.observability.command_patterns);
        let mut tracker = CopilotStreamTracker::new(classifier, thrashing_threshold);
        let mut reader = BufReader::new(stdout).lines();

        let deadline = tokio::time::Instant::now() + timeout;
        let mut timed_out = false;
        let mut cancelled = false;
        let mut thrashing_alert: Option<ThrashingAlert> = None;
        let mut observed_commands: Vec<ObservedCommandEvent> = Vec::new();

        loop {
            let read_fut = reader.next_line();
            let shutdown_fut = wait_for_shutdown(shutdown.as_deref_mut());
            tokio::select! {
                () = shutdown_fut => {
                    cancelled = true;
                    break;
                }
                () = tokio::time::sleep_until(deadline) => {
                    timed_out = true;
                    break;
                }
                line_res = read_fut => {
                    match line_res {
                        Ok(Some(line)) => {
                            let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                            let observations = tracker.process_line(&line, now_ms);
                            for obs in observations {
                                match obs {
                                    StreamObservation::CommandCompleted(ev) => {
                                        self.emit_command_completed(corr, &ev, host_profile);
                                        self.record_command_metric(corr, &ev);
                                        observed_commands.push(ev);
                                    }
                                    StreamObservation::GithubRead(ev) => {
                                        self.emit_github_read(corr, &ev);
                                    }
                                    StreamObservation::ThrashingDetected(alert) => {
                                        self.emit_thrashing_detected(corr, &alert);
                                        thrashing_alert = Some(alert);
                                    }
                                }
                            }
                            if thrashing_alert.is_some() {
                                break;
                            }
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            }
        }

        let exit_code = if cancelled || timed_out || thrashing_alert.is_some() {
            teardown_process_group(child.as_mut(), self.teardown_grace).await;
            None
        } else {
            // Wait for child exit with remaining timeout budget or shutdown signal.
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::select! {
                () = wait_for_shutdown(shutdown) => {
                    cancelled = true;
                    teardown_process_group(child.as_mut(), self.teardown_grace).await;
                    None
                }
                wait_res = tokio::time::timeout(remaining, std::pin::Pin::from(child.wait())) => {
                    if let Ok(status_res) = wait_res {
                        status_res.ok().and_then(|s| s.code())
                    } else {
                        timed_out = true;
                        teardown_process_group(child.as_mut(), self.teardown_grace).await;
                        None
                    }
                }
            }
        };

        let stderr_text = tokio::time::timeout(Duration::from_secs(2), stderr_task)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();

        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        Ok(RawProcessRun {
            exit_code,
            timed_out,
            cancelled,
            thrashing_alert,
            final_assistant_message: tracker.final_assistant_message().map(ToString::to_string),
            stdout_usage: tracker.stdout_usage().cloned(),
            stream_errors: tracker.stream_errors().to_vec(),
            timing_totals: tracker.timing_totals().clone(),
            observed_commands,
            stderr: stderr_text,
            duration_ms,
        })
    }

    fn redactor_snapshot(&self) -> SecretRedactor {
        self.redactor
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn redact(&self, text: &str) -> String {
        let guard = self
            .redactor
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.redact(text)
    }

    fn emit_copilot_invoked(
        &self,
        corr: &CorrelationContext,
        spec: &CopilotInvocationSpec,
        timeout: Duration,
        invoked_at: DateTime<Utc>,
    ) {
        let mut fields = copilot_model_fields(spec);
        fields.insert("timeout_seconds".to_string(), json!(timeout.as_secs()));
        fields.insert(
            "workdir_mode".to_string(),
            json!(match spec.stage.workspace_mode() {
                fabrica_core::stage::WorkspaceMode::ReadOnly => "read_only",
                fabrica_core::stage::WorkspaceMode::ReadWrite => "read_write",
            }),
        );
        self.telemetry.emit(LogRecord::new(
            LogLevel::Info,
            events::COPILOT_INVOKED,
            corr,
            invoked_at,
            fields,
        ));
    }

    fn emit_thrashing_detected(&self, corr: &CorrelationContext, alert: &ThrashingAlert) {
        let mut fields = Map::new();
        fields.insert("tool_name".to_string(), json!(alert.tool_name));
        fields.insert(
            "consecutive_failures".to_string(),
            json!(alert.consecutive_failures),
        );
        fields.insert("threshold".to_string(), json!(alert.threshold));
        fields.insert("signature_hash".to_string(), json!(alert.signature_hash));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::COPILOT_THRASHING_DETECTED,
            corr,
            Utc::now(),
            fields,
        ));
    }

    fn emit_github_read(
        &self,
        corr: &CorrelationContext,
        ev: &fabrica_core::copilot::ObservedGhReadEvent,
    ) {
        let level = if ev.exit_code == 0 {
            LogLevel::Info
        } else {
            LogLevel::Warn
        };
        let mut fields = Map::new();
        fields.insert("command".to_string(), json!(self.redact(&ev.command)));
        fields.insert("exit_code".to_string(), json!(ev.exit_code));
        fields.insert("duration_ms".to_string(), json!(ev.duration_ms));
        self.telemetry.emit(LogRecord::new(
            level,
            events::GITHUB_READ,
            corr,
            Utc::now(),
            fields,
        ));
    }

    fn emit_command_completed(
        &self,
        corr: &CorrelationContext,
        ev: &fabrica_core::copilot::ObservedCommandEvent,
        host_profile: &HostProfile,
    ) {
        let level = if ev.passed {
            LogLevel::Info
        } else {
            LogLevel::Warn
        };
        let mut fields = Map::new();
        fields.insert("source".to_string(), json!(CommandSource::CopilotTool));
        fields.insert("category".to_string(), json!(ev.category));
        fields.insert("command".to_string(), json!(self.redact(&ev.command)));
        fields.insert(
            "command_fingerprint".to_string(),
            json!(ev.command_fingerprint),
        );
        fields.insert("cache_state".to_string(), json!(ev.cache_state));
        fields.insert("host_profile".to_string(), json!(host_profile));
        fields.insert("exit_code".to_string(), json!(ev.exit_code));
        fields.insert("passed".to_string(), json!(ev.passed));
        fields.insert("duration_ms".to_string(), json!(ev.duration_ms));
        self.telemetry.emit(LogRecord::new(
            level,
            events::COMMAND_COMPLETED,
            corr,
            Utc::now(),
            fields,
        ));
    }

    fn emit_output_fallback(&self, corr: &CorrelationContext, reason: &str) {
        let mut fields = Map::new();
        fields.insert("reason".to_string(), json!(reason));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::STAGE_OUTPUT_FALLBACK_USED,
            corr,
            Utc::now(),
            fields,
        ));
    }

    fn emit_output_repaired(
        &self,
        corr: &CorrelationContext,
        validation_errors: &[String],
        succeeded: bool,
    ) {
        let mut fields = Map::new();
        fields.insert("validation_errors".to_string(), json!(validation_errors));
        fields.insert("succeeded".to_string(), json!(succeeded));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::STAGE_OUTPUT_REPAIRED,
            corr,
            Utc::now(),
            fields,
        ));
    }

    fn emit_budget_exceeded(
        &self,
        corr: &CorrelationContext,
        scope: &str,
        credits_used: f64,
        credit_limit: f64,
    ) {
        let mut fields = Map::new();
        fields.insert("scope".to_string(), json!(scope));
        fields.insert("credits_used".to_string(), json!(credits_used));
        fields.insert("credit_limit".to_string(), json!(credit_limit));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::BUDGET_EXCEEDED,
            corr,
            Utc::now(),
            fields,
        ));
    }

    fn resolve_usage(
        &self,
        usage_path: &std::path::Path,
        raw: &RawProcessRun,
        corr: &CorrelationContext,
    ) -> Option<CopilotUsage> {
        match read_usage_file(usage_path) {
            UsageReadOutcome::Available(usage) => Some(usage),
            UsageReadOutcome::Unavailable { reason, detail } => {
                let fallback = raw.stdout_usage.clone().filter(|u| !u.is_empty());
                let used_stdout_fallback = fallback.is_some();
                if raw.exit_code == Some(0)
                    && !raw.timed_out
                    && !raw.cancelled
                    && raw.thrashing_alert.is_none()
                {
                    self.emit_usage_unavailable(
                        corr,
                        reason,
                        used_stdout_fallback,
                        detail.as_deref(),
                    );
                }
                fallback
            }
        }
    }

    fn emit_usage_unavailable(
        &self,
        corr: &CorrelationContext,
        reason: UsageUnavailableReason,
        used_stdout_fallback: bool,
        detail: Option<&str>,
    ) {
        let mut fields = Map::new();
        fields.insert("reason".to_string(), json!(reason.as_str()));
        fields.insert(
            "used_stdout_fallback".to_string(),
            json!(used_stdout_fallback),
        );
        if let Some(d) = detail {
            fields.insert("detail".to_string(), json!(self.redact(d)));
        }
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::COPILOT_USAGE_UNAVAILABLE,
            corr,
            Utc::now(),
            fields,
        ));
    }
}

fn copilot_model_fields(spec: &CopilotInvocationSpec) -> Map<String, Value> {
    let mut fields = Map::new();
    fields.insert("model".to_string(), json!(spec.model));
    fields.insert("reasoning_effort".to_string(), json!(spec.reasoning_effort));
    fields.insert("context_tier".to_string(), json!(spec.context_tier));
    fields
}

struct PendingInvocation<'a> {
    telemetry: &'a dyn TelemetrySink,
    corr: &'a CorrelationContext,
    spec: &'a CopilotInvocationSpec,
    started: Instant,
    emitted: bool,
}

impl Drop for PendingInvocation<'_> {
    fn drop(&mut self) {
        // Dropping the stage future also cancels an in-flight invocation.
        if !self.emitted {
            self.interrupt("cancelled");
        }
    }
}

impl PendingInvocation<'_> {
    fn interrupt(&mut self, outcome: &'static str) {
        let elapsed = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.finish(outcome, None, elapsed, &LocalTimingTotals::default(), None);
    }

    fn finish(
        &mut self,
        outcome: &'static str,
        exit_code: Option<i32>,
        duration_ms: u64,
        totals: &LocalTimingTotals,
        usage: Option<&CopilotUsage>,
    ) {
        self.emitted = true;
        let level = if outcome == StageOutcome::Success.as_str() {
            LogLevel::Info
        } else {
            LogLevel::Warn
        };
        let mut fields = copilot_model_fields(self.spec);
        fields.insert("outcome".to_string(), json!(outcome));
        fields.insert("exit_code".to_string(), json!(exit_code));
        fields.insert(event_fields::DURATION_MS.to_string(), json!(duration_ms));
        fields.insert(
            event_fields::LOCAL_BUILD_MS.to_string(),
            json!(totals.local_build_ms),
        );
        fields.insert(
            event_fields::LOCAL_TEST_MS.to_string(),
            json!(totals.local_test_ms),
        );
        fields.insert(
            event_fields::LOCAL_CHECK_MS.to_string(),
            json!(totals.local_check_ms),
        );
        if let Some(u) = usage {
            if let Some(v) = u.input_tokens {
                fields.insert("input_tokens".to_string(), json!(v));
            }
            if let Some(v) = u.output_tokens {
                fields.insert("output_tokens".to_string(), json!(v));
            }
            if let Some(v) = u.cache_read_tokens {
                fields.insert("cache_read_tokens".to_string(), json!(v));
            }
            if let Some(v) = u.cache_write_tokens {
                fields.insert("cache_write_tokens".to_string(), json!(v));
            }
            if let Some(v) = u.reasoning_tokens {
                fields.insert("reasoning_tokens".to_string(), json!(v));
            }
            if let Some(v) = u.ai_credits {
                fields.insert("ai_credits".to_string(), json!(v));
            }
            if let Some(v) = u.premium_requests {
                fields.insert("premium_requests".to_string(), json!(v));
            }
        }
        self.telemetry.emit(LogRecord::new(
            level,
            events::COPILOT_COMPLETED,
            self.corr,
            Utc::now(),
            fields,
        ));
    }
}

impl CopilotStageHarness {
    fn record_command_metric(
        &self,
        corr: &CorrelationContext,
        ev: &fabrica_core::copilot::ObservedCommandEvent,
    ) {
        let mut labels = BTreeMap::new();
        labels.insert("repo".to_string(), corr.repo.clone());
        labels.insert("agent".to_string(), corr.agent.clone());
        if let Some(stage) = &corr.stage {
            labels.insert("stage".to_string(), stage.as_str().to_string());
        }
        labels.insert("category".to_string(), ev.category.as_str().to_string());
        labels.insert(
            "outcome".to_string(),
            if ev.passed { "passed" } else { "failed" }.to_string(),
        );
        #[allow(clippy::cast_precision_loss)]
        let value = ev.duration_ms as f64;
        self.metrics.record(MetricRecord::histogram(
            METRIC_COMMAND_DURATION_MS,
            value,
            labels,
            Utc::now(),
        ));
    }

    fn record_stage_metrics(
        &self,
        corr: &CorrelationContext,
        spec: &CopilotInvocationSpec,
        outcome: StageOutcome,
        duration_ms: u64,
        usage: Option<&CopilotUsage>,
    ) {
        let now = Utc::now();
        let stage_str = corr
            .stage
            .as_ref()
            .map_or("unknown", fabrica_core::stage::StageId::as_str)
            .to_string();

        let mut dur_labels = BTreeMap::new();
        dur_labels.insert("repo".to_string(), corr.repo.clone());
        dur_labels.insert("agent".to_string(), corr.agent.clone());
        dur_labels.insert("stage".to_string(), stage_str.clone());
        dur_labels.insert("outcome".to_string(), outcome.as_str().to_string());
        #[allow(clippy::cast_precision_loss)]
        let dur_f64 = duration_ms as f64;
        self.metrics.record(MetricRecord::histogram(
            METRIC_STAGE_DURATION_MS,
            dur_f64,
            dur_labels,
            now,
        ));

        if let Some(u) = usage {
            let mut usage_labels = BTreeMap::new();
            usage_labels.insert("repo".to_string(), corr.repo.clone());
            usage_labels.insert("agent".to_string(), corr.agent.clone());
            usage_labels.insert("stage".to_string(), stage_str);
            usage_labels.insert("model".to_string(), spec.model.clone());
            if let Some(tier) = spec.context_tier {
                usage_labels.insert("context_tier".to_string(), tier.to_string());
            }
            let token_pairs = [
                ("input", u.input_tokens),
                ("output", u.output_tokens),
                ("cache_read", u.cache_read_tokens),
                ("cache_write", u.cache_write_tokens),
                ("reasoning", u.reasoning_tokens),
            ];
            for (token_type, val_opt) in token_pairs {
                if let Some(v) = val_opt {
                    let mut labels = usage_labels.clone();
                    labels.insert("token_type".to_string(), token_type.to_string());
                    #[allow(clippy::cast_precision_loss)]
                    let val_f64 = v as f64;
                    self.metrics.record(MetricRecord::counter(
                        METRIC_COPILOT_TOKENS,
                        val_f64,
                        labels,
                        now,
                    ));
                }
            }
            if let Some(credits) = u.ai_credits {
                self.metrics.record(MetricRecord::counter(
                    METRIC_COPILOT_CREDITS,
                    credits,
                    usage_labels,
                    now,
                ));
            }
        }
    }
}

struct RawProcessRun {
    exit_code: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    thrashing_alert: Option<ThrashingAlert>,
    final_assistant_message: Option<String>,
    stdout_usage: Option<CopilotUsage>,
    stream_errors: Vec<String>,
    timing_totals: LocalTimingTotals,
    observed_commands: Vec<ObservedCommandEvent>,
    stderr: String,
    duration_ms: u64,
}

struct RepairPassResult {
    parsed: Option<ParsedStageOutput>,
    duration_ms: u64,
    usage: Option<CopilotUsage>,
    cancelled: bool,
    failure: Option<&'static str>,
    exit_code: Option<i32>,
}

async fn wait_for_shutdown(rx: Option<&mut tokio::sync::watch::Receiver<bool>>) {
    match rx {
        None => std::future::pending::<()>().await,
        Some(watch_rx) => {
            if *watch_rx.borrow() {
                return;
            }
            while watch_rx.changed().await.is_ok() {
                if *watch_rx.borrow() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        }
    }
}

/// Performs POSIX process-group teardown: `SIGTERM` -> wait `grace` (default 15s) -> `SIGKILL`.
async fn teardown_process_group(
    child: &mut dyn process_wrap::tokio::TokioChildWrapper,
    grace: Duration,
) {
    #[cfg(unix)]
    {
        let _ = child.signal(POSIX_SIGTERM);
        if tokio::time::timeout(grace, std::pin::Pin::from(child.wait()))
            .await
            .is_ok()
        {
            return;
        }
    }
    #[cfg(not(unix))]
    let _ = grace;

    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(5), std::pin::Pin::from(child.wait())).await;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UsageUnavailableReason {
    MissingFile,
    ReadError,
    ParseError,
    EmptyUsage,
}

impl UsageUnavailableReason {
    const fn as_str(self) -> &'static str {
        match self {
            Self::MissingFile => "missing_file",
            Self::ReadError => "read_error",
            Self::ParseError => "parse_error",
            Self::EmptyUsage => "empty_usage",
        }
    }
}

#[derive(Debug, PartialEq)]
enum UsageReadOutcome {
    Available(CopilotUsage),
    Unavailable {
        reason: UsageUnavailableReason,
        detail: Option<String>,
    },
}

fn read_usage_file(path: &std::path::Path) -> UsageReadOutcome {
    let raw = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return UsageReadOutcome::Unavailable {
                reason: UsageUnavailableReason::MissingFile,
                detail: None,
            };
        }
        Err(err) => {
            return UsageReadOutcome::Unavailable {
                reason: UsageUnavailableReason::ReadError,
                detail: Some(err.to_string()),
            };
        }
    };

    match CopilotUsage::parse_json_str(&raw) {
        Ok(usage) if !usage.is_empty() => UsageReadOutcome::Available(usage),
        Ok(_) => UsageReadOutcome::Unavailable {
            reason: UsageUnavailableReason::EmptyUsage,
            detail: None,
        },
        Err(err) => UsageReadOutcome::Unavailable {
            reason: UsageUnavailableReason::ParseError,
            detail: Some(err.to_string()),
        },
    }
}

fn merge_usage(first: Option<CopilotUsage>, second: Option<CopilotUsage>) -> Option<CopilotUsage> {
    // Both processes ran. Only credits require a complete measurement from each.
    match (first, second) {
        (None, other) | (other, None) => other.and_then(|mut usage| {
            usage.ai_credits = None;
            (!usage.is_empty()).then_some(usage)
        }),
        (Some(primary), Some(repair)) => {
            let sum_counts = |lhs: Option<u64>, rhs: Option<u64>| match (lhs, rhs) {
                (Some(left), Some(right)) => Some(left.saturating_add(right)),
                (Some(val), None) | (None, Some(val)) => Some(val),
                (None, None) => None,
            };
            let sum_floats = |lhs: Option<f64>, rhs: Option<f64>| match (lhs, rhs) {
                (Some(left), Some(right)) => Some(left + right),
                (Some(val), None) | (None, Some(val)) => Some(val),
                (None, None) => None,
            };
            Some(CopilotUsage {
                input_tokens: sum_counts(primary.input_tokens, repair.input_tokens),
                output_tokens: sum_counts(primary.output_tokens, repair.output_tokens),
                cache_read_tokens: sum_counts(primary.cache_read_tokens, repair.cache_read_tokens),
                cache_write_tokens: sum_counts(
                    primary.cache_write_tokens,
                    repair.cache_write_tokens,
                ),
                reasoning_tokens: sum_counts(primary.reasoning_tokens, repair.reasoning_tokens),
                ai_credits: primary
                    .ai_credits
                    .zip(repair.ai_credits)
                    .map(|(left, right)| left + right)
                    .filter(|sum| sum.is_finite()),
                premium_requests: sum_floats(primary.premium_requests, repair.premium_requests),
            })
        }
    }
}

fn cap_planning_credits(spec: &mut CopilotInvocationSpec, planning_credits: Option<f64>) {
    if let Some(remaining) = planning_credits {
        spec.max_ai_credits = Some(
            spec.max_ai_credits
                .map_or(remaining, |cap| cap.min(remaining)),
        );
    }
}

const fn output_commit_expectation(output: &StageOutput) -> GitCommitExpectation {
    match output {
        StageOutput::Implementation(o) => match o.status {
            ImplementationStatus::Completed => GitCommitExpectation::RequireNewCommits,
            ImplementationStatus::Blocked => GitCommitExpectation::DiscardWorktree,
        },
        StageOutput::Feedback(o) => match o.status {
            FeedbackStatus::Addressed if o.commits_created => {
                GitCommitExpectation::RequireNewCommits
            }
            FeedbackStatus::Addressed => GitCommitExpectation::AllowAny,
            FeedbackStatus::Blocked => GitCommitExpectation::DiscardWorktree,
        },
        StageOutput::CiFix(o) => match o.status {
            CiFixStatus::Fixed => GitCommitExpectation::RequireNewCommits,
            CiFixStatus::TransientFlake => GitCommitExpectation::ForbidNewCommits,
            CiFixStatus::Unfixable => GitCommitExpectation::DiscardWorktree,
        },
        StageOutput::ConflictResolution(o) => match o.status {
            ConflictResolutionStatus::Resolved => GitCommitExpectation::RequireNewCommits,
            ConflictResolutionStatus::Unresolvable => GitCommitExpectation::DiscardWorktree,
        },
        StageOutput::Readiness(_)
        | StageOutput::Review(_)
        | StageOutput::Followup(_)
        | StageOutput::Decomposition(_)
        | StageOutput::DecompositionCritique(_) => GitCommitExpectation::AllowAny,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabrica_core::copilot::{
        BoxFuture, CredentialLeaseError, GitVerifyError, GitWorktreeState,
    };
    use fabrica_core::secret::SecretString;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct CapturingTelemetry(std::sync::Mutex<Vec<LogRecord>>);

    impl TelemetrySink for CapturingTelemetry {
        fn emit(&self, record: LogRecord) {
            self.0.lock().unwrap().push(record);
        }
    }

    #[derive(Default)]
    struct CapturingMetrics(std::sync::Mutex<Vec<MetricRecord>>);

    impl MetricsSinkPort for CapturingMetrics {
        fn record(&self, metric: MetricRecord) {
            self.0.lock().unwrap().push(metric);
        }
    }

    struct MockCredentialProvider {
        token: SecretString,
        revoked: Arc<AtomicBool>,
        acquired_at: std::sync::Mutex<Option<DateTime<Utc>>>,
    }

    impl ReadOnlyCredentialProvider for MockCredentialProvider {
        fn acquire_for_repo<'a>(
            &'a self,
            _repo: &'a str,
        ) -> BoxFuture<'a, Result<Option<ReadOnlyTokenLease>, CredentialLeaseError>> {
            let tok = self.token.clone();
            Box::pin(async move {
                *self.acquired_at.lock().unwrap() = Some(Utc::now());
                Ok(Some(ReadOnlyTokenLease {
                    token: tok,
                    revocable: true,
                }))
            })
        }

        fn revoke<'a>(
            &'a self,
            _lease: &'a ReadOnlyTokenLease,
        ) -> BoxFuture<'a, Result<(), CredentialLeaseError>> {
            let revoked = self.revoked.clone();
            Box::pin(async move {
                revoked.store(true, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    struct StaticGitVerifier(GitWorktreeState);

    impl GitPostConditionVerifier for StaticGitVerifier {
        fn inspect_worktree(
            &self,
            _workdir: &Path,
            _base_sha: &str,
            _sync_target_sha: Option<&str>,
            _redactor: &SecretRedactor,
        ) -> Result<GitWorktreeState, GitVerifyError> {
            Ok(self.0.clone())
        }
    }

    #[cfg(unix)]
    fn write_exec_script(dir: &Path, name: &str, script: &str) -> PathBuf {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        // Only the child opens the script for writing. A concurrent test's fork can
        // otherwise inherit the writer until exec and cause ETXTBSY on Linux.
        let mut writer = std::process::Command::new("tee")
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        writer
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        assert!(writer.wait().unwrap().success(), "failed to write {path:?}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn base_request(workdir: PathBuf, copilot_home: PathBuf) -> StageExecutionRequest {
        StageExecutionRequest {
            stage: Stage::Readiness.into(),
            workdir,
            base_sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
            rendered_prompt: "Test stage prompt".to_string(),
            correlation: CorrelationContext {
                agent: "agent-a".to_string(),
                repo: "octo/demo".to_string(),
                run_id: "run-1".to_string(),
                issue_number: Some(10),
                ..Default::default()
            },
            validation_ctx: OutputValidationContext::default(),
            host_profile: HostProfile {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                cpu_count: 4,
                containerized: false,
            },
            copilot_home: Some(copilot_home),
            timeout_override: Some(Duration::from_secs(10)),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn harness_executes_stage_scrubs_env_provisions_and_revokes_gh_and_records_telemetry() {
        let tmp = tempfile::tempdir().unwrap();
        let copilot_home = tmp.path().join("copilot-home");
        let env_dump = tmp.path().join("env.txt");

        let fake_gh = write_exec_script(
            tmp.path(),
            "fake-gh",
            "#!/bin/sh\ncat >/dev/null\nsleep 1\nmkdir -p \"$GH_CONFIG_DIR\"\necho 'authenticated' > \"$GH_CONFIG_DIR/hosts.yml\"\nexit 0\n",
        );

        let fake_copilot = write_exec_script(
            tmp.path(),
            "fake-copilot",
            &format!(
                r#"#!/bin/sh
usage_file=""
log_dir=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--usage-output-file" ]; then usage_file="$arg"; fi
  if [ "$prev" = "--log-dir" ]; then log_dir="$arg"; fi
  prev="$arg"
done
printf 'GH_TOKEN=%s\nGH_CONFIG_DIR=%s\nGH_REPO=%s\nGIT_CONFIG_KEY_0=%s\n' "${{GH_TOKEN:-}}" "${{GH_CONFIG_DIR:-}}" "${{GH_REPO:-}}" "${{GIT_CONFIG_KEY_0:-}}" > "{}"
echo '{{"input_tokens":100,"output_tokens":40,"ai_credits":1.5}}' > "$usage_file"
echo '{{"type":"tool.execution_start","data":{{"toolCallId":"t1","toolName":"bash","arguments":{{"command":"gh issue view 10 --json title"}}}}}}'
echo '{{"type":"tool.execution_complete","data":{{"toolCallId":"t1","success":true,"exitCode":0,"durationMs":42}}}}'
echo '{{"type":"tool.execution_start","data":{{"toolCallId":"t2","toolName":"bash","arguments":{{"command":"cargo test"}}}}}}'
echo '{{"type":"tool.execution_complete","data":{{"toolCallId":"t2","success":true,"exitCode":0,"durationMs":120}}}}'
printf '{{"type":"assistant.message","data":{{"content":"<!-- fabrica:output:start -->\\n```json\\n{{\\"schema_version\\":1,\\"stage\\":\\"readiness\\",\\"summary\\":\\"Ready\\",\\"verdict\\":\\"ready\\"}}\\n```\\n<!-- fabrica:output:end -->"}}}}\n'
exit 0
"#,
                env_dump.display()
            ),
        );

        let revoked = Arc::new(AtomicBool::new(false));
        let telemetry = Arc::new(CapturingTelemetry::default());
        let metrics = Arc::new(CapturingMetrics::default());
        let redactor = Arc::new(RwLock::new(SecretRedactor::new()));
        let verifier = Arc::new(StaticGitVerifier(GitWorktreeState {
            clean: true,
            status_summary: String::new(),
            head_sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
            commits_ahead_of_base: 0,
            has_unmerged_paths: false,
            has_merge_head: false,
            sync_target_is_ancestor: None,
        }));

        let credentials = Arc::new(MockCredentialProvider {
            token: SecretString::new("ghs_minted_readonly_token_999"),
            revoked: revoked.clone(),
            acquired_at: std::sync::Mutex::new(None),
        });
        let harness = CopilotStageHarness::new(
            redactor.clone(),
            telemetry.clone(),
            metrics.clone(),
            credentials.clone(),
            verifier,
        )
        .with_binaries(
            fake_copilot.display().to_string(),
            fake_gh.display().to_string(),
        );

        let cfg = FabricaConfig::default();
        let req = base_request(tmp.path().to_path_buf(), copilot_home.clone());
        let mut budget = IssueCreditBudget::new(Some(10.0), 0.0);

        let result = harness
            .execute_stage(&cfg, &req, &mut budget)
            .await
            .unwrap();
        assert_eq!(result.outcome, StageOutcome::Success);
        assert!(!result.repaired);
        assert!(result.parsed_output.is_some());
        assert_eq!(result.timing_totals.local_test_ms, 120);
        assert!((budget.spent() - 1.5).abs() < 1e-6);
        assert!(
            revoked.load(Ordering::SeqCst),
            "minted token must be revoked"
        );

        // Verify env isolation
        let dumped = std::fs::read_to_string(&env_dump).unwrap();
        assert!(dumped.contains("GH_TOKEN=\n"));
        assert!(dumped.contains("GH_REPO=octo/demo\n"));
        assert!(dumped.contains("GIT_CONFIG_KEY_0=credential.helper\n"));

        // Verify sandbox settings were configured
        let settings = std::fs::read_to_string(copilot_home.join("settings.json")).unwrap();
        assert!(
            fabrica_core::diagnostics::parse_copilot_sandbox_settings(&settings)
                .unwrap()
                .is_compliant()
        );

        // Verify telemetry events and metrics emitted
        {
            let records = telemetry.0.lock().unwrap();
            let emitted: Vec<String> = records.iter().map(|r| r.event.clone()).collect();
            assert!(emitted.contains(&events::COPILOT_INVOKED.to_string()));
            assert!(emitted.contains(&events::GITHUB_READ.to_string()));
            assert!(emitted.contains(&events::COMMAND_COMPLETED.to_string()));
            assert!(emitted.contains(&events::COPILOT_COMPLETED.to_string()));
            let invoked = records
                .iter()
                .find(|r| r.event == events::COPILOT_INVOKED)
                .expect("copilot.invoked event");
            assert_eq!(invoked.fields.get("context_tier"), Some(&Value::Null));
            let setup = records
                .iter()
                .find(|r| r.event == events::STAGE_COMPLETED)
                .expect("pre-invocation harness setup");
            let completed = records
                .iter()
                .find(|r| r.event == events::COPILOT_COMPLETED)
                .unwrap();
            assert_eq!(completed.fields.get("context_tier"), Some(&Value::Null));
            assert_eq!(completed.fields.get("reasoning_effort"), Some(&Value::Null));
            let start: DateTime<Utc> = setup.fields["started_at"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            let acquired = credentials.acquired_at.lock().unwrap().unwrap();
            assert_eq!(setup.stage, Some(Stage::Readiness.into()));
            assert_eq!(setup.copilot_session_id, invoked.copilot_session_id);
            assert_eq!(setup.fields["phase"], "harness_setup");
            assert!(start <= acquired);
            assert!(
                (setup.ts - acquired).num_milliseconds() >= 1_000,
                "gh provisioning must be covered even above the timeline sliver threshold"
            );
            assert_eq!(setup.ts, invoked.ts);
            assert_eq!(setup.fields["completed_at"], json!(invoked.ts));
            assert_eq!(
                setup.fields["duration_ms"],
                invoked.ts.timestamp_millis() - start.timestamp_millis()
            );
            assert!(
                setup.ts.timestamp_millis()
                    <= completed.ts.timestamp_millis()
                        - completed.fields["duration_ms"].as_i64().unwrap()
            );
        }
        assert!(!metrics.0.lock().unwrap().is_empty());

        let mut long_ctx_cfg = FabricaConfig::default();
        long_ctx_cfg.context_tier.readiness = Some(fabrica_core::config::ContextTier::LongContext);
        long_ctx_cfg.reasoning_effort.default = Some(fabrica_core::config::ReasoningEffort::High);
        let req2 = base_request(tmp.path().to_path_buf(), copilot_home);
        let mut budget2 = IssueCreditBudget::new(Some(10.0), 0.0);
        let result2 = harness
            .execute_stage(&long_ctx_cfg, &req2, &mut budget2)
            .await
            .unwrap();
        assert_eq!(result2.outcome, StageOutcome::Success);
        let records = telemetry.0.lock().unwrap();
        let last_invoked = records
            .iter()
            .rev()
            .find(|r| r.event == events::COPILOT_INVOKED)
            .expect("second copilot.invoked event");
        assert_eq!(
            last_invoked.fields.get("context_tier"),
            Some(&json!("long_context"))
        );
        assert_eq!(last_invoked.fields["reasoning_effort"], "high");
        let completed = records
            .iter()
            .rev()
            .find(|r| r.event == events::COPILOT_COMPLETED)
            .unwrap();
        for key in ["model", "reasoning_effort", "context_tier"] {
            assert_eq!(completed.fields[key], last_invoked.fields[key]);
        }

        let metrics = metrics.0.lock().unwrap();
        for name in [METRIC_COPILOT_TOKENS, METRIC_COPILOT_CREDITS] {
            let mut counters = metrics.iter().filter(|m| m.name == name);
            assert!(!counters.next().unwrap().labels.contains_key("context_tier"));
            let configured = counters.next_back().unwrap();
            assert_eq!(configured.labels["context_tier"], "long_context");
            assert!(!configured.labels.contains_key("reasoning_effort"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn decomposition_critique_repairs_a_blocked_approval_once_in_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        let counter = tmp.path().join("calls");
        let req = StageExecutionRequest {
            stage: ReasoningStage::DecompositionCritique,
            ..base_request(tmp.path().into(), tmp.path().join("home"))
        };
        let message = |verdict: &str| {
            let payload = json!({
                "schema_version":1, "stage":"decomposition_critique", "summary":"Resolve format",
                "verdict":verdict, "missing_decisions":["Which format?"], "findings":[]
            });
            json!({"type":"assistant.message", "data":{"content":format!("<!-- fabrica:output:start -->\n{payload}\n<!-- fabrica:output:end -->")}})
        };
        let script = format!(
            r#"#!/bin/sh
echo call >> "{}"
for flag in --deny-tool=write --no-custom-instructions --sandbox; do
  case " $* " in *" $flag "*) ;; *) exit 2 ;; esac
done
prev=""
for arg in "$@"; do
  if [ "$prev" = "--usage-output-file" ]; then echo '{{"ai_credits":0.25}}' > "$arg"; fi
  prev="$arg"
done
case " $* " in
  *" --deny-tool=shell "*) expected=0.75; message='{}' ;;
  *) expected=1; message='{}' ;;
esac
case " $* " in
  *" --max-ai-credits $expected "*) printf '%s\n' "$message" ;;
  *) exit 3 ;;
esac
"#,
            counter.display(),
            message("revise"),
            message("approve")
        );
        let fake = write_exec_script(tmp.path(), "fake-critique", &script);
        let harness = CopilotStageHarness::new(
            Arc::new(RwLock::new(SecretRedactor::new())),
            Arc::new(CapturingTelemetry::default()),
            Arc::new(CapturingMetrics::default()),
            Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
            Arc::new(StaticGitVerifier(GitWorktreeState {
                clean: true,
                status_summary: String::new(),
                head_sha: req.base_sha.clone(),
                commits_ahead_of_base: 0,
                has_unmerged_paths: false,
                has_merge_head: false,
                sync_target_is_ancestor: None,
            })),
        )
        .with_binaries(fake.display().to_string(), "gh");
        let mut cfg = FabricaConfig::default();
        cfg.copilot.sandbox = false;
        cfg.decomposition.max_credits = Some(2.0);
        let result = harness
            .execute_stage(&cfg, &req, &mut IssueCreditBudget::new(Some(3.0), 2.0))
            .await
            .unwrap();
        assert_eq!(result.outcome, StageOutcome::Success);
        assert!(result.repaired);
        assert_eq!(std::fs::read_to_string(counter).unwrap(), "call\ncall\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn decomposition_repair_shares_credits_with_the_next_critique() {
        for (limit, global, primary, repair, expected) in [
            (Some(5.0), None, Some(4.25), Some(0.25), "5\n0.75\n0.5\n"),
            (Some(5.0), Some(1.0), Some(0.5), Some(0.25), "1\n1\n1\n"),
            (Some(5.0), None, Some(0.0), Some(0.25), "5\n5\n4.75\n"),
            (Some(5.0), None, Some(1.0), None, "5\n4\n"),
            (None, Some(3.0), None, None, "3\n3\n3\n"),
            (None, None, None, None, "unset\nunset\nunset\n"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let calls = tmp.path().join("calls");
            let message = |stage: &str, verdict: &str| {
                let payload = json!({
                    "schema_version":1, "stage":stage, "summary":"Plan", "verdict":verdict,
                    "rationale":"One operation", "findings":[], "missing_decisions":[]
                });
                json!({"type":"assistant.message", "data":{"content":format!("<!-- fabrica:output:start -->\n{payload}\n<!-- fabrica:output:end -->")}})
            };
            let fake = write_exec_script(
                tmp.path(),
                "fake-planning",
                &format!(
                    r#"#!/bin/sh
cap=unset
prev=""
for arg in "$@"; do
  if [ "$prev" = "--usage-output-file" ]; then usage="$arg"; fi
  if [ "$prev" = "--max-ai-credits" ]; then cap="$arg"; fi
  prev="$arg"
done
if [ ! -f "{0}" ]; then
  echo '{1}' > "$usage"
else
  case " $* " in
    *" --deny-tool=shell "*) echo '{2}' > "$usage"; printf '%s\n' '{3}' ;;
    *) printf '%s\n' '{4}' ;;
  esac
fi
echo "$cap" >> "{0}"
"#,
                    calls.display(),
                    json!({"ai_credits":primary}),
                    json!({"ai_credits":repair}),
                    message("decomposition", "already_atomic"),
                    message("decomposition_critique", "approve"),
                ),
            );
            let harness = interruption_harness(&fake, Arc::default());
            let mut cfg = FabricaConfig::default();
            cfg.decomposition.max_credits = limit;
            cfg.copilot.max_ai_credits = global;
            let mut budget = IssueCreditBudget::new(None, 7.0);
            let mut req = base_request(tmp.path().into(), tmp.path().join("home"));
            req.stage = ReasoningStage::Decomposition;
            let draft = harness
                .execute_stage(&cfg, &req, &mut budget)
                .await
                .unwrap();
            assert!(draft.repaired, "{draft:?}");
            req.stage = ReasoningStage::DecompositionCritique;
            let critique = harness.execute_stage(&cfg, &req, &mut budget).await;
            if limit.is_some() && repair.is_none() {
                assert!(critique.unwrap_err().to_string().contains("unavailable"));
            } else {
                assert_eq!(critique.unwrap().outcome, StageOutcome::Success);
            }
            assert_eq!(std::fs::read_to_string(calls).unwrap(), expected);
            assert!(
                (budget.spent() - 7.0 - primary.unwrap_or_default() - repair.unwrap_or_default())
                    .abs()
                    < 1e-9
            );
        }
    }

    #[cfg(unix)]
    const INCOMPLETE_MODEL_USAGE: &str = r#"{"modelMetrics":{"first":{"totalNanoAiu":4000000000},"second":{"aiCreditsStatus":"unavailable","usage":{"inputTokens":7}}}}"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn decomposition_accepts_valid_output_but_blocks_critique_on_incomplete_model_credits() {
        let tmp = tempfile::tempdir().unwrap();
        let calls = tmp.path().join("calls");
        let payload = json!({
            "schema_version": 1, "stage": "decomposition", "summary": "Plan",
            "verdict": "already_atomic", "rationale": "One operation"
        });
        let message = json!({"type":"assistant.message", "data":{"content":format!("<!-- fabrica:output:start -->\n{payload}\n<!-- fabrica:output:end -->")}});
        let fake = write_exec_script(
            tmp.path(),
            "fake-planning",
            &format!(
                r#"#!/bin/sh
echo call >> "{}"
printf '%s\n' '{message}'
printf '%s\n' '{{"type":"result","usage":{INCOMPLETE_MODEL_USAGE}}}'
"#,
                calls.display()
            ),
        );
        let harness = interruption_harness(&fake, Arc::default());
        let mut cfg = FabricaConfig::default();
        cfg.decomposition.max_credits = Some(5.0);
        let mut req = base_request(tmp.path().into(), tmp.path().join("home"));
        req.stage = ReasoningStage::Decomposition;
        let mut budget = IssueCreditBudget::new(None, 0.0);
        let result = harness
            .execute_stage(&cfg, &req, &mut budget)
            .await
            .unwrap();
        assert_eq!(result.outcome, StageOutcome::Success);
        assert_eq!(result.usage.unwrap().input_tokens, Some(7));

        req.stage = ReasoningStage::DecompositionCritique;
        assert!(matches!(
            harness.execute_stage(&cfg, &req, &mut budget).await,
            Err(HarnessError::PlanningCredits(
                PlanningCreditError::Unavailable
            ))
        ));
        assert_eq!(std::fs::read_to_string(calls).unwrap(), "call\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn decomposition_skips_repair_on_exhausted_or_unknown_credits() {
        for (usage, reason) in [
            (r#"{"ai_credits":5}"#, "exhausted"),
            (r#"{"ai_credits":-1}"#, "unavailable"),
            (r#"{"input_tokens":4}"#, "unavailable"),
            (INCOMPLETE_MODEL_USAGE, "unavailable"),
            ("", "unavailable"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let calls = tmp.path().join("calls");
            let fake = write_exec_script(
                tmp.path(),
                "fake-planning",
                &format!(
                    r#"#!/bin/sh
echo call >> "{}"
prev=""
for arg in "$@"; do
  if [ "$prev" = "--usage-output-file" ] && [ -n '{usage}' ]; then echo '{usage}' > "$arg"; fi
  prev="$arg"
done
"#,
                    calls.display()
                ),
            );
            let harness = interruption_harness(&fake, Arc::default());
            let mut cfg = FabricaConfig::default();
            cfg.decomposition.max_credits = Some(5.0);
            let mut req = base_request(tmp.path().into(), tmp.path().join("home"));
            req.stage = ReasoningStage::DecompositionCritique;
            let mut budget = IssueCreditBudget::new(None, 0.0);
            let result = harness
                .execute_stage(&cfg, &req, &mut budget)
                .await
                .unwrap();
            assert_eq!(std::fs::read_to_string(calls).unwrap(), "call\n");
            assert!(!result.issue_budget_exceeded);
            let detail = result.detail.unwrap();
            assert!(
                detail.contains("credit_exceeded") && detail.contains(reason),
                "{detail}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn harness_performs_single_non_mutating_repair_pass_on_malformed_output() {
        let tmp = tempfile::tempdir().unwrap();
        let copilot_home = tmp.path().join("copilot-home");
        let counter_file = tmp.path().join("call-count");

        let fake_copilot = write_exec_script(
            tmp.path(),
            "fake-copilot-repair",
            &format!(
                r#"#!/bin/sh
cnt=0
if [ -f "{0}" ]; then cnt=$(cat "{0}"); fi
cnt=$((cnt + 1))
echo "$cnt" > "{0}"
if [ "$cnt" -eq 1 ]; then
  printf '{{"type":"assistant.message","data":{{"content":"Oops no sentinel JSON"}}}}\n'
else
  # Verify repair pass denies shell & write
  case "$*" in
    *"--deny-tool=shell"*) ;;
    *) echo "missing --deny-tool=shell" >&2; exit 2 ;;
  esac
  printf '{{"type":"assistant.message","data":{{"content":"<!-- fabrica:output:start -->\\n```json\\n{{\\"schema_version\\":1,\\"stage\\":\\"readiness\\",\\"summary\\":\\"Repaired\\",\\"verdict\\":\\"ready\\"}}\\n```\\n<!-- fabrica:output:end -->"}}}}\n'
fi
exit 0
"#,
                counter_file.display()
            ),
        );

        let telemetry = Arc::new(CapturingTelemetry::default());
        let harness = CopilotStageHarness::new(
            Arc::new(RwLock::new(SecretRedactor::new())),
            telemetry.clone(),
            Arc::new(CapturingMetrics::default()),
            Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
            Arc::new(StaticGitVerifier(GitWorktreeState {
                clean: true,
                status_summary: String::new(),
                head_sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
                commits_ahead_of_base: 0,
                has_unmerged_paths: false,
                has_merge_head: false,
                sync_target_is_ancestor: None,
            })),
        )
        .with_binaries(fake_copilot.display().to_string(), "gh");

        let mut cfg = FabricaConfig::default();
        cfg.decomposition.max_credits = Some(5.0);
        let req = base_request(tmp.path().to_path_buf(), copilot_home);
        let mut budget = IssueCreditBudget::new(None, 0.0);

        let res = harness
            .execute_stage(&cfg, &req, &mut budget)
            .await
            .unwrap();
        assert_eq!(res.outcome, StageOutcome::Success);
        assert!(res.repaired);
        assert_eq!(std::fs::read_to_string(&counter_file).unwrap().trim(), "2");
        let records = telemetry.0.lock().unwrap();
        assert!(
            records
                .iter()
                .any(|r| r.event == events::STAGE_OUTPUT_REPAIRED)
        );
        assert_eq!(
            records
                .iter()
                .filter(|r| r.event == events::STAGE_COMPLETED)
                .count(),
            1,
            "repair must not add setup inside the aggregate Copilot interval"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn harness_terminates_early_on_tool_thrashing_and_retains_redacted_logs() {
        let tmp = tempfile::tempdir().unwrap();
        let copilot_home = tmp.path().join("copilot-home");
        let failed_logs = tmp.path().join("failed-logs");

        let fake_copilot = write_exec_script(
            tmp.path(),
            "fake-copilot-thrash",
            r#"#!/bin/sh
log_dir=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--log-dir" ]; then log_dir="$arg"; fi
  prev="$arg"
done
echo "leaked ghp_abcdefghijklmnop12345" > "$log_dir/debug.log"
for i in 1 2 3; do
  echo "{\"type\":\"tool.execution_start\",\"data\":{\"toolCallId\":\"c$i\",\"toolName\":\"bash\",\"arguments\":{\"command\":\"false\"}}}"
  echo "{\"type\":\"tool.execution_complete\",\"data\":{\"toolCallId\":\"c$i\",\"success\":false,\"exitCode\":1}}"
done
sleep 30
"#,
        );

        let telemetry = Arc::new(CapturingTelemetry::default());
        let harness = CopilotStageHarness::new(
            Arc::new(RwLock::new(SecretRedactor::new())),
            telemetry.clone(),
            Arc::new(CapturingMetrics::default()),
            Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
            Arc::new(StaticGitVerifier(GitWorktreeState {
                clean: true,
                status_summary: String::new(),
                head_sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
                commits_ahead_of_base: 0,
                has_unmerged_paths: false,
                has_merge_head: false,
                sync_target_is_ancestor: None,
            })),
        )
        .with_binaries(fake_copilot.display().to_string(), "gh")
        .with_teardown_grace(Duration::from_millis(200));

        let mut cfg = FabricaConfig::default();
        cfg.copilot.max_consecutive_identical_tool_failures = 3;
        cfg.observability.failed_log_dir = Some(failed_logs.display().to_string());

        let req = base_request(tmp.path().to_path_buf(), copilot_home);
        let mut budget = IssueCreditBudget::new(None, 0.0);

        let res = harness
            .execute_stage(&cfg, &req, &mut budget)
            .await
            .unwrap();
        assert_eq!(res.outcome, StageOutcome::ToolThrashing);
        assert!(res.thrashing_alert.is_some());
        let retained = res
            .retained_log_dir
            .expect("failed logs should be retained");
        let content = std::fs::read_to_string(retained.join("debug.log")).unwrap();
        assert!(!content.contains("ghp_"));
        assert!(content.contains("[REDACTED]"));
        assert!(
            telemetry
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.event == events::COPILOT_THRASHING_DETECTED)
        );
        assert!(
            !telemetry
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.event == events::COPILOT_USAGE_UNAVAILABLE),
            "thrashing exit must suppress copilot.usage_unavailable"
        );
    }

    fn interruption_harness(
        binary: &Path,
        telemetry: Arc<CapturingTelemetry>,
    ) -> CopilotStageHarness {
        CopilotStageHarness::new(
            Arc::new(RwLock::new(SecretRedactor::new())),
            telemetry,
            Arc::new(CapturingMetrics::default()),
            Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
            Arc::new(StaticGitVerifier(GitWorktreeState {
                clean: true,
                status_summary: String::new(),
                head_sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
                commits_ahead_of_base: 0,
                has_unmerged_paths: false,
                has_merge_head: false,
                sync_target_is_ancestor: None,
            })),
        )
        .with_binaries(binary.display().to_string(), "gh")
        .with_teardown_grace(Duration::from_millis(150))
    }

    fn assert_interrupted(telemetry: &CapturingTelemetry, outcome: &str) -> u64 {
        let records = telemetry.0.lock().unwrap();
        let mut lifecycle = records.iter().filter(|r| {
            matches!(
                r.event.as_str(),
                events::COPILOT_INVOKED | events::COPILOT_COMPLETED
            )
        });
        let invoked = lifecycle.next().unwrap();
        let completed = lifecycle.next().expect("missing terminal telemetry");
        assert!(lifecycle.next().is_none());
        assert_eq!(invoked.event, events::COPILOT_INVOKED);
        assert_eq!(completed.event, events::COPILOT_COMPLETED);
        assert_eq!(completed.copilot_session_id, invoked.copilot_session_id);
        for key in ["reasoning_effort", "context_tier"] {
            assert_eq!(completed.fields[key], invoked.fields[key]);
        }
        assert_eq!(completed.fields["outcome"], outcome);
        assert_eq!(completed.fields["exit_code"], Value::Null);
        completed.fields[event_fields::DURATION_MS]
            .as_u64()
            .unwrap()
    }

    #[tokio::test]
    async fn harness_completes_invocation_on_spawn_error() {
        let tmp = tempfile::tempdir().unwrap();
        let telemetry = Arc::new(CapturingTelemetry::default());
        let harness = interruption_harness(&tmp.path().join("missing"), telemetry.clone());
        let req = base_request(tmp.path().to_path_buf(), tmp.path().join("home"));
        let mut budget = IssueCreditBudget::new(None, 0.0);
        let result = harness
            .execute_stage(&FabricaConfig::default(), &req, &mut budget)
            .await;
        assert!(matches!(result, Err(HarnessError::Spawn(_))));
        assert_interrupted(&telemetry, "failed");
    }

    #[cfg(unix)]
    fn stalling_copilot(dir: &Path, during_repair: bool) -> PathBuf {
        write_exec_script(
            dir,
            "fake-copilot",
            &format!(
                r#"#!/bin/sh
if {during_repair} && [ ! -f "$0.primary" ]; then
    : > "$0.primary"
    printf '%s\n' '{{"type":"result","usage":{{"ai_credits":1,"input_tokens":3}}}}'
    exit 0
fi
: > "$0.ready"
exec sleep 30
"#
            ),
        )
    }

    #[cfg(unix)]
    async fn wait_for_stalling_copilot(script: &Path) {
        let ready = script.with_extension("ready");
        while !ready.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn harness_completes_primary_invocation_on_shutdown_during_execution_or_repair() {
        for during_repair in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let script = stalling_copilot(tmp.path(), during_repair);
            let telemetry = Arc::new(CapturingTelemetry::default());
            let harness = interruption_harness(&script, telemetry.clone());
            let req = base_request(tmp.path().to_path_buf(), tmp.path().join("home"));
            let mut budget = IssueCreditBudget::new(None, 0.0);
            let cfg = FabricaConfig::default();
            let (tx, mut rx) = tokio::sync::watch::channel(false);
            let shutdown = async {
                wait_for_stalling_copilot(&script).await;
                tx.send(true).unwrap();
            };
            let (result, sent) = tokio::join!(
                harness.execute_stage_with_shutdown(&cfg, &req, &mut budget, Some(&mut rx)),
                tokio::time::timeout(Duration::from_secs(5), shutdown)
            );
            sent.unwrap();
            assert!(matches!(result, Err(HarnessError::Cancelled)));
            assert!(assert_interrupted(&telemetry, "cancelled") > 0);
            if during_repair {
                let records = telemetry.0.lock().unwrap();
                let completed = records
                    .iter()
                    .find(|r| r.event == events::COPILOT_COMPLETED)
                    .unwrap();
                assert_eq!(completed.fields["input_tokens"], 3);
                assert!(!completed.fields.contains_key("ai_credits"));
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn harness_reports_repair_timeout_without_changing_stage_retry_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let script = stalling_copilot(tmp.path(), true);
        let telemetry = Arc::new(CapturingTelemetry::default());
        let harness = interruption_harness(&script, telemetry.clone());
        let req = base_request(tmp.path().to_path_buf(), tmp.path().join("home"));
        let cfg = FabricaConfig::default();
        let mut budget = IssueCreditBudget::new(None, 0.0);
        let mut stage = std::pin::pin!(harness.execute_stage(&cfg, &req, &mut budget));
        tokio::select! {
            _ = &mut stage => panic!("stage finished before repair started"),
            () = wait_for_stalling_copilot(&script) => {}
        }

        // Keep real time for subprocess startup and teardown; expire only the repair deadline.
        tokio::time::pause();
        tokio::time::advance(req.timeout_override.unwrap()).await;
        tokio::time::resume();
        let result = stage.await.unwrap();
        assert_eq!(result.outcome, StageOutcome::SchemaError);
        assert_eq!(
            assert_interrupted(&telemetry, "timeout"),
            result.duration_ms
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn harness_enforces_timeout_with_process_group_sigterm_then_sigkill() {
        let tmp = tempfile::tempdir().unwrap();
        let copilot_home = tmp.path().join("copilot-home");

        // Traps SIGTERM so teardown must escalate to SIGKILL after grace window!
        let fake_copilot = write_exec_script(
            tmp.path(),
            "fake-copilot-hang",
            "#!/bin/sh\ntrap '' TERM\nsleep 60\n",
        );
        let telemetry = Arc::new(CapturingTelemetry::default());
        let harness = interruption_harness(&fake_copilot, telemetry.clone());

        let cfg = FabricaConfig::default();
        let mut req = base_request(tmp.path().to_path_buf(), copilot_home);
        req.timeout_override = Some(Duration::from_millis(200));
        let mut budget = IssueCreditBudget::new(None, 0.0);

        let res = harness
            .execute_stage(&cfg, &req, &mut budget)
            .await
            .unwrap();
        assert_eq!(res.outcome, StageOutcome::Timeout);
        assert_eq!(assert_interrupted(&telemetry, "timeout"), res.duration_ms);
        assert!(
            res.duration_ms < 5_000,
            "SIGKILL must reap trapped process promptly"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn harness_uses_ephemeral_copilot_home_when_unset_and_configures_sandbox_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let home_dump = tmp.path().join("copilot-home-path.txt");
        let settings_dump = tmp.path().join("copilot-home-settings.json");

        let fake_copilot = write_exec_script(
            tmp.path(),
            "fake-copilot-ephemeral-home",
            &format!(
                r#"#!/bin/sh
printf '%s' "${{COPILOT_HOME:-}}" > "{}"
cp "${{COPILOT_HOME}}/settings.json" "{}"
printf '{{"type":"assistant.message","data":{{"content":"<!-- fabrica:output:start -->\\n```json\\n{{\\"schema_version\\":1,\\"stage\\":\\"readiness\\",\\"summary\\":\\"Ready\\",\\"verdict\\":\\"ready\\"}}\\n```\\n<!-- fabrica:output:end -->"}}}}\n'
exit 0
"#,
                home_dump.display(),
                settings_dump.display()
            ),
        );

        let harness = CopilotStageHarness::new(
            Arc::new(RwLock::new(SecretRedactor::new())),
            Arc::new(CapturingTelemetry::default()),
            Arc::new(CapturingMetrics::default()),
            Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
            Arc::new(StaticGitVerifier(GitWorktreeState {
                clean: true,
                status_summary: String::new(),
                head_sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
                commits_ahead_of_base: 0,
                has_unmerged_paths: false,
                has_merge_head: false,
                sync_target_is_ancestor: None,
            })),
        )
        .with_binaries(fake_copilot.display().to_string(), "gh");

        let cfg = FabricaConfig::default();
        let mut req = base_request(tmp.path().to_path_buf(), tmp.path().join("unused"));
        req.copilot_home = None;
        let mut budget = IssueCreditBudget::new(None, 0.0);

        let res = harness
            .execute_stage(&cfg, &req, &mut budget)
            .await
            .unwrap();
        assert_eq!(res.outcome, StageOutcome::Success);

        let seen_home = std::fs::read_to_string(&home_dump).unwrap();
        assert!(
            seen_home.ends_with("copilot-home"),
            "expected ephemeral copilot-home dir, got: {seen_home}"
        );
        assert!(
            !Path::new(&seen_home).exists(),
            "ephemeral copilot-home must be removed after stage exit"
        );

        let settings = std::fs::read_to_string(&settings_dump).unwrap();
        assert!(
            fabrica_core::diagnostics::parse_copilot_sandbox_settings(&settings)
                .unwrap()
                .is_compliant()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn harness_parses_copilot_cli_1_0_usage_json_and_records_telemetry_and_metrics() {
        let tmp = tempfile::tempdir().unwrap();
        let copilot_home = tmp.path().join("copilot-home");

        let usage_fixture = r#"{"totalPremiumRequestCost":1,"totalUserRequests":1,"totalNanoAiu":4677850000,"aiCreditsStatus":"complete","modelMetrics":{"gpt-6.1-sol":{"requests":{"count":1,"cost":1},"usage":{"inputTokens":18692,"outputTokens":5,"cacheReadTokens":0,"cacheWriteTokens":18689,"reasoningTokens":0},"totalNanoAiu":4677850000,"aiCreditsStatus":"complete"}},"agentMetrics":{"main":{"totalNanoAiu":4677850000,"modelMetrics":{"gpt-6.1-sol":{"requests":{"count":1,"cost":1},"usage":{"inputTokens":18692,"outputTokens":5,"cacheReadTokens":0,"cacheWriteTokens":18689,"reasoningTokens":0},"totalNanoAiu":4677850000}}}}}"#;

        let fake_copilot = write_exec_script(
            tmp.path(),
            "fake-copilot-usage-v1",
            &format!(
                r#"#!/bin/sh
usage_file=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--usage-output-file" ]; then usage_file="$arg"; fi
  prev="$arg"
done
printf '%s\n' '{usage_fixture}' > "$usage_file"
printf '{{"type":"assistant.message","data":{{"content":"<!-- fabrica:output:start -->\\n```json\\n{{\\"schema_version\\":1,\\"stage\\":\\"readiness\\",\\"summary\\":\\"Ready\\",\\"verdict\\":\\"ready\\"}}\\n```\\n<!-- fabrica:output:end -->"}}}}\n'
printf '{{"type":"result","exitCode":0,"usage":{{"premiumRequests":1}}}}\n'
exit 0
"#
            ),
        );

        let telemetry = Arc::new(CapturingTelemetry::default());
        let metrics = Arc::new(CapturingMetrics::default());
        let harness = CopilotStageHarness::new(
            Arc::new(RwLock::new(SecretRedactor::new())),
            telemetry.clone(),
            metrics.clone(),
            Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
            Arc::new(StaticGitVerifier(GitWorktreeState {
                clean: true,
                status_summary: String::new(),
                head_sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
                commits_ahead_of_base: 0,
                has_unmerged_paths: false,
                has_merge_head: false,
                sync_target_is_ancestor: None,
            })),
        )
        .with_binaries(fake_copilot.display().to_string(), "gh");

        let cfg = FabricaConfig::default();
        let req = base_request(tmp.path().to_path_buf(), copilot_home);
        let mut budget = IssueCreditBudget::new(Some(20.0), 0.0);

        let res = harness
            .execute_stage(&cfg, &req, &mut budget)
            .await
            .unwrap();
        assert_eq!(res.outcome, StageOutcome::Success);
        let usage = res.usage.expect("usage should be extracted");
        assert_eq!(usage.input_tokens, Some(18_692));
        assert_eq!(usage.output_tokens, Some(5));
        assert_eq!(usage.cache_read_tokens, Some(0));
        assert_eq!(usage.cache_write_tokens, Some(18_689));
        assert_eq!(usage.reasoning_tokens, Some(0));
        assert!((usage.ai_credits.unwrap() - 4.677_85).abs() < 1e-9);
        assert_eq!(usage.premium_requests, Some(1.0));
        assert!((budget.spent() - 4.677_85).abs() < 1e-9);

        let records = telemetry.0.lock().unwrap();
        assert!(
            !records
                .iter()
                .any(|r| r.event == events::COPILOT_USAGE_UNAVAILABLE),
            "should not emit copilot.usage_unavailable when usage.json is valid"
        );
        let completed = records
            .iter()
            .find(|r| r.event == events::COPILOT_COMPLETED)
            .expect("copilot.completed event");
        assert_eq!(completed.fields.get("input_tokens"), Some(&json!(18_692)));
        assert_eq!(completed.fields.get("output_tokens"), Some(&json!(5)));
        assert_eq!(completed.fields.get("cache_read_tokens"), Some(&json!(0)));
        assert_eq!(
            completed.fields.get("cache_write_tokens"),
            Some(&json!(18_689))
        );
        assert_eq!(completed.fields.get("reasoning_tokens"), Some(&json!(0)));
        assert!(
            (completed
                .fields
                .get("ai_credits")
                .and_then(Value::as_f64)
                .unwrap()
                - 4.677_85)
                .abs()
                < 1e-9
        );
        assert_eq!(
            completed
                .fields
                .get("premium_requests")
                .and_then(Value::as_f64),
            Some(1.0)
        );

        let recorded_metrics = metrics.0.lock().unwrap();
        assert!(
            recorded_metrics
                .iter()
                .any(|m| m.name == METRIC_COPILOT_CREDITS && (m.value - 4.677_85).abs() < 1e-9)
        );
        assert!(recorded_metrics.iter().any(|m| {
            m.name == METRIC_COPILOT_TOKENS
                && m.labels.get("token_type").map(String::as_str) == Some("input")
                && (m.value - 18_692.0).abs() < 1e-6
        }));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn harness_falls_back_to_stdout_result_usage_and_emits_usage_unavailable_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let copilot_home = tmp.path().join("copilot-home");

        let fake_copilot = write_exec_script(
            tmp.path(),
            "fake-copilot-missing-usage",
            r#"#!/bin/sh
printf '%s\n' '{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"readiness\",\"summary\":\"Ready\",\"verdict\":\"ready\"}\n```\n<!-- fabrica:output:end -->"}}'
printf '%s\n' '{"type":"result","exitCode":0,"usage":{"premiumRequests":1.5,"totalApiDurationMs":100}}'
exit 0
"#,
        );

        let telemetry = Arc::new(CapturingTelemetry::default());
        let harness = CopilotStageHarness::new(
            Arc::new(RwLock::new(SecretRedactor::new())),
            telemetry.clone(),
            Arc::new(CapturingMetrics::default()),
            Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
            Arc::new(StaticGitVerifier(GitWorktreeState {
                clean: true,
                status_summary: String::new(),
                head_sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
                commits_ahead_of_base: 0,
                has_unmerged_paths: false,
                has_merge_head: false,
                sync_target_is_ancestor: None,
            })),
        )
        .with_binaries(fake_copilot.display().to_string(), "gh");

        let cfg = FabricaConfig::default();
        let req = base_request(tmp.path().to_path_buf(), copilot_home);
        let mut budget = IssueCreditBudget::new(None, 0.0);

        let res = harness
            .execute_stage(&cfg, &req, &mut budget)
            .await
            .unwrap();
        assert_eq!(res.outcome, StageOutcome::Success);
        let usage = res.usage.expect("stdout fallback usage should be recorded");
        assert_eq!(usage.premium_requests, Some(1.5));
        assert_eq!(usage.ai_credits, None);

        let records = telemetry.0.lock().unwrap();
        let warn = records
            .iter()
            .find(|r| r.event == events::COPILOT_USAGE_UNAVAILABLE)
            .expect("copilot.usage_unavailable warning should be emitted");
        assert_eq!(warn.level, LogLevel::Warn);
        assert_eq!(warn.fields.get("reason"), Some(&json!("missing_file")));
        assert_eq!(warn.fields.get("used_stdout_fallback"), Some(&json!(true)));
        assert!(!warn.fields.contains_key("detail"));

        let completed = records
            .iter()
            .find(|r| r.event == events::COPILOT_COMPLETED)
            .expect("copilot.completed event");
        assert_eq!(
            completed
                .fields
                .get("premium_requests")
                .and_then(Value::as_f64),
            Some(1.5)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn harness_emits_usage_unavailable_for_parse_empty_and_read_errors_and_suppresses_on_nonzero()
     {
        let tmp = tempfile::tempdir().unwrap();
        let copilot_home = tmp.path().join("copilot-home");
        let verifier = || {
            Arc::new(StaticGitVerifier(GitWorktreeState {
                clean: true,
                status_summary: String::new(),
                head_sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
                commits_ahead_of_base: 0,
                has_unmerged_paths: false,
                has_merge_head: false,
                sync_target_is_ancestor: None,
            }))
        };
        let cfg = FabricaConfig::default();

        // 1. parse_error
        let parse_err_script = write_exec_script(
            tmp.path(),
            "fake-copilot-parse-err",
            r#"#!/bin/sh
usage_file=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--usage-output-file" ]; then usage_file="$arg"; fi
  prev="$arg"
done
printf '{broken-json' > "$usage_file"
printf '%s\n' '{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"readiness\",\"summary\":\"Ready\",\"verdict\":\"ready\"}\n```\n<!-- fabrica:output:end -->"}}'
exit 0
"#,
        );
        let tel1 = Arc::new(CapturingTelemetry::default());
        let h1 = CopilotStageHarness::new(
            Arc::new(RwLock::new(SecretRedactor::new())),
            tel1.clone(),
            Arc::new(CapturingMetrics::default()),
            Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
            verifier(),
        )
        .with_binaries(parse_err_script.display().to_string(), "gh");
        let mut b1 = IssueCreditBudget::new(None, 0.0);
        let res1 = h1
            .execute_stage(
                &cfg,
                &base_request(tmp.path().to_path_buf(), copilot_home.clone()),
                &mut b1,
            )
            .await
            .unwrap();
        assert_eq!(res1.outcome, StageOutcome::Success);
        {
            let records = tel1.0.lock().unwrap();
            let warn = records
                .iter()
                .find(|r| r.event == events::COPILOT_USAGE_UNAVAILABLE)
                .expect("parse_error warning");
            assert_eq!(warn.level, LogLevel::Warn);
            assert_eq!(warn.fields.get("reason"), Some(&json!("parse_error")));
            assert_eq!(warn.fields.get("used_stdout_fallback"), Some(&json!(false)));
            assert!(
                warn.fields
                    .get("detail")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
            );
        }

        // 2. empty_usage
        let empty_script = write_exec_script(
            tmp.path(),
            "fake-copilot-empty-usage",
            r#"#!/bin/sh
usage_file=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--usage-output-file" ]; then usage_file="$arg"; fi
  prev="$arg"
done
printf '{"unknownKey":123}' > "$usage_file"
printf '%s\n' '{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"readiness\",\"summary\":\"Ready\",\"verdict\":\"ready\"}\n```\n<!-- fabrica:output:end -->"}}'
exit 0
"#,
        );
        let tel2 = Arc::new(CapturingTelemetry::default());
        let h2 = CopilotStageHarness::new(
            Arc::new(RwLock::new(SecretRedactor::new())),
            tel2.clone(),
            Arc::new(CapturingMetrics::default()),
            Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
            verifier(),
        )
        .with_binaries(empty_script.display().to_string(), "gh");
        let mut b2 = IssueCreditBudget::new(None, 0.0);
        let res2 = h2
            .execute_stage(
                &cfg,
                &base_request(tmp.path().to_path_buf(), copilot_home.clone()),
                &mut b2,
            )
            .await
            .unwrap();
        assert_eq!(res2.outcome, StageOutcome::Success);
        {
            let records = tel2.0.lock().unwrap();
            let warn = records
                .iter()
                .find(|r| r.event == events::COPILOT_USAGE_UNAVAILABLE)
                .expect("empty_usage warning");
            assert_eq!(warn.fields.get("reason"), Some(&json!("empty_usage")));
            assert_eq!(warn.fields.get("used_stdout_fallback"), Some(&json!(false)));
        }

        // 3. read_error (directory at usage_file path)
        let read_err_script = write_exec_script(
            tmp.path(),
            "fake-copilot-read-err",
            r#"#!/bin/sh
usage_file=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--usage-output-file" ]; then usage_file="$arg"; fi
  prev="$arg"
done
mkdir -p "$usage_file"
printf '%s\n' '{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n```json\n{\"schema_version\":1,\"stage\":\"readiness\",\"summary\":\"Ready\",\"verdict\":\"ready\"}\n```\n<!-- fabrica:output:end -->"}}'
exit 0
"#,
        );
        let tel3 = Arc::new(CapturingTelemetry::default());
        let h3 = CopilotStageHarness::new(
            Arc::new(RwLock::new(SecretRedactor::new())),
            tel3.clone(),
            Arc::new(CapturingMetrics::default()),
            Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
            verifier(),
        )
        .with_binaries(read_err_script.display().to_string(), "gh");
        let mut b3 = IssueCreditBudget::new(None, 0.0);
        let res3 = h3
            .execute_stage(
                &cfg,
                &base_request(tmp.path().to_path_buf(), copilot_home.clone()),
                &mut b3,
            )
            .await
            .unwrap();
        assert_eq!(res3.outcome, StageOutcome::Success);
        {
            let records = tel3.0.lock().unwrap();
            let warn = records
                .iter()
                .find(|r| r.event == events::COPILOT_USAGE_UNAVAILABLE)
                .expect("read_error warning");
            assert_eq!(warn.fields.get("reason"), Some(&json!("read_error")));
            assert_eq!(warn.fields.get("used_stdout_fallback"), Some(&json!(false)));
            assert!(
                warn.fields
                    .get("detail")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
            );
        }

        // 4. Non-zero exit suppresses copilot.usage_unavailable
        let nonzero_script = write_exec_script(
            tmp.path(),
            "fake-copilot-nonzero",
            "#!/bin/sh\necho 'HTTP 503 Service Unavailable' >&2\nexit 1\n",
        );
        let tel4 = Arc::new(CapturingTelemetry::default());
        let h4 = CopilotStageHarness::new(
            Arc::new(RwLock::new(SecretRedactor::new())),
            tel4.clone(),
            Arc::new(CapturingMetrics::default()),
            Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
            verifier(),
        )
        .with_binaries(nonzero_script.display().to_string(), "gh");
        let mut b4 = IssueCreditBudget::new(None, 0.0);
        let res4 = h4
            .execute_stage(
                &cfg,
                &base_request(tmp.path().to_path_buf(), copilot_home),
                &mut b4,
            )
            .await
            .unwrap();
        assert_eq!(res4.outcome, StageOutcome::TransientError);
        assert!(
            !tel4
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.event == events::COPILOT_USAGE_UNAVAILABLE),
            "non-zero exits must suppress copilot.usage_unavailable"
        );
    }

    #[test]
    fn merged_credit_overflow_does_not_discard_tokens() {
        let usage = CopilotUsage {
            ai_credits: Some(f64::MAX),
            input_tokens: Some(1),
            ..Default::default()
        };
        let merged = merge_usage(Some(usage.clone()), Some(usage)).unwrap();
        assert_eq!(merged.ai_credits, None);
        assert_eq!(merged.input_tokens, Some(2));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn harness_reports_repaired_credits_only_for_complete_measurements() {
        let measured = r#"{"ai_credits":1,"input_tokens":3,"premium_requests":0.5}"#;
        let zero = r#"{"ai_credits":0,"input_tokens":2,"premium_requests":0.25}"#;
        for (primary, repair, credits, tokens, premium, spent) in [
            (measured, "", None, 3, 0.5, 1.0),
            ("", measured, None, 3, 0.5, 1.0),
            (measured, INCOMPLETE_MODEL_USAGE, None, 10, 0.5, 1.0),
            (measured, measured, Some(2.0), 6, 1.0, 2.0),
            (zero, zero, Some(0.0), 4, 0.5, 0.0),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let payload = json!({
                "schema_version": 1, "stage": "readiness", "summary": "Repaired", "verdict": "ready"
            });
            let message = json!({
                "type": "assistant.message",
                "data": {"content": format!("<!-- fabrica:output:start -->\n{payload}\n<!-- fabrica:output:end -->")}
            });
            let fake = write_exec_script(
                tmp.path(),
                "fake-copilot",
                &format!(
                    r#"#!/bin/sh
if [ ! -f "$0.primary" ]; then
    : > "$0.primary"
    usage='{primary}'
else
    printf '%s\n' '{message}'
    usage='{repair}'
fi
if [ -n "$usage" ]; then printf '{{"type":"result","usage":%s}}\n' "$usage"; fi
"#
                ),
            );
            let telemetry = Arc::new(CapturingTelemetry::default());
            let harness = interruption_harness(&fake, telemetry.clone());
            let req = base_request(tmp.path().into(), tmp.path().join("home"));
            let mut budget = IssueCreditBudget::new(None, 0.0);
            let result = harness
                .execute_stage(&FabricaConfig::default(), &req, &mut budget)
                .await
                .unwrap();
            assert!(result.repaired, "{result:?}");
            let usage = result.usage.unwrap();
            assert_eq!(usage.ai_credits, credits, "{primary} + {repair}");
            assert_eq!(usage.input_tokens, Some(tokens));
            assert_eq!(usage.premium_requests, Some(premium));
            assert!((budget.spent() - spent).abs() < 1e-9);

            let records = telemetry.0.lock().unwrap();
            let completed = records
                .iter()
                .find(|r| r.event == events::COPILOT_COMPLETED)
                .unwrap();
            assert_eq!(
                completed.fields.get("ai_credits"),
                credits.map(|c| json!(c)).as_ref()
            );
            assert_eq!(completed.fields["input_tokens"], tokens);
            assert_eq!(completed.fields["premium_requests"], premium);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn harness_merges_fractional_usage_and_emits_usage_unavailable_on_repair_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let copilot_home = tmp.path().join("copilot-home");
        let counter_file = tmp.path().join("repair-usage-count");

        // Primary writes valid usage.json (with fractional cost); repair pass exits 0 without usage.json
        // but emits stdout result.usage.premiumRequests: 0.33.
        let fake_copilot = write_exec_script(
            tmp.path(),
            "fake-copilot-repair-usage",
            &format!(
                r#"#!/bin/sh
usage_file=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--usage-output-file" ]; then usage_file="$arg"; fi
  prev="$arg"
done
cnt=0
if [ -f "{0}" ]; then cnt=$(cat "{0}"); fi
cnt=$((cnt + 1))
echo "$cnt" > "{0}"
if [ "$cnt" -eq 1 ]; then
  printf '{{"totalPremiumRequestCost":1.0,"totalNanoAiu":2000000000,"aiCreditsStatus":"complete","modelMetrics":{{"gpt-6.1-sol":{{"requests":{{"count":1,"cost":1.0}},"usage":{{"inputTokens":1000,"outputTokens":50,"cacheReadTokens":100,"cacheWriteTokens":200,"reasoningTokens":10}}}}}}}}\n' > "$usage_file"
  printf '{{"type":"assistant.message","data":{{"content":"Oops malformed"}}}}\n'
else
  printf '{{"type":"assistant.message","data":{{"content":"<!-- fabrica:output:start -->\\n```json\\n{{\\"schema_version\\":1,\\"stage\\":\\"readiness\\",\\"summary\\":\\"Repaired\\",\\"verdict\\":\\"ready\\"}}\\n```\\n<!-- fabrica:output:end -->"}}}}\n'
  printf '{{"type":"result","exitCode":0,"usage":{{"premiumRequests":0.33}}}}\n'
fi
exit 0
"#,
                counter_file.display()
            ),
        );

        let telemetry = Arc::new(CapturingTelemetry::default());
        let harness = CopilotStageHarness::new(
            Arc::new(RwLock::new(SecretRedactor::new())),
            telemetry.clone(),
            Arc::new(CapturingMetrics::default()),
            Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
            Arc::new(StaticGitVerifier(GitWorktreeState {
                clean: true,
                status_summary: String::new(),
                head_sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
                commits_ahead_of_base: 0,
                has_unmerged_paths: false,
                has_merge_head: false,
                sync_target_is_ancestor: None,
            })),
        )
        .with_binaries(fake_copilot.display().to_string(), "gh");

        let cfg = FabricaConfig::default();
        let req = base_request(tmp.path().to_path_buf(), copilot_home);
        let mut budget = IssueCreditBudget::new(None, 0.0);

        let res = harness
            .execute_stage(&cfg, &req, &mut budget)
            .await
            .unwrap();
        assert_eq!(res.outcome, StageOutcome::Success);
        assert!(res.repaired);
        let usage = res.usage.expect("merged usage");
        assert_eq!(usage.input_tokens, Some(1_000));
        assert_eq!(usage.ai_credits, None);
        assert!((budget.spent() - 2.0).abs() < 1e-9);
        assert!((usage.premium_requests.unwrap() - 1.33).abs() < 1e-9);

        let records = telemetry.0.lock().unwrap();
        let warnings: Vec<_> = records
            .iter()
            .filter(|r| r.event == events::COPILOT_USAGE_UNAVAILABLE)
            .collect();
        assert_eq!(warnings.len(), 1, "only repair pass should emit warning");
        assert_eq!(
            warnings[0].fields.get("reason"),
            Some(&json!("missing_file"))
        );
        assert_eq!(
            warnings[0].fields.get("used_stdout_fallback"),
            Some(&json!(true))
        );
    }

    #[cfg(unix)]
    async fn run_with_dirty_worktree(stage: Stage, mut output: Value) -> StageExecutionResult {
        let tmp = tempfile::tempdir().unwrap();
        let mut req = base_request(tmp.path().to_path_buf(), tmp.path().join("copilot-home"));
        req.stage = stage.into();
        output["schema_version"] = json!(1);
        output["stage"] = json!(stage);
        output["summary"] = json!("Stage result");
        let message = json!({
            "type": "assistant.message",
            "data": {"content": format!("<!-- fabrica:output:start -->\n{output}\n<!-- fabrica:output:end -->")}
        });
        let fake_copilot = write_exec_script(
            tmp.path(),
            "fake-copilot",
            &format!("#!/bin/sh\nprintf '%s\\n' '{message}'\n"),
        );
        let mut redactor = SecretRedactor::new();
        redactor.register_str("synthetic-private-name");
        redactor.register_str("tiny");
        let harness = CopilotStageHarness::new(
            Arc::new(RwLock::new(redactor)),
            Arc::new(CapturingTelemetry::default()),
            Arc::new(CapturingMetrics::default()),
            Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
            Arc::new(StaticGitVerifier(GitWorktreeState {
                clean: false,
                status_summary: format!(
                    "?? synthetic-private-name.txt;  M tracked.rs; ?? {}; ... (2 of 5 omitted)",
                    "tiny-".repeat(210)
                ),
                head_sha: req.base_sha.clone(),
                commits_ahead_of_base: 0,
                has_unmerged_paths: stage == Stage::ConflictResolution,
                has_merge_head: stage == Stage::ConflictResolution,
                sync_target_is_ancestor: None,
            })),
        )
        .with_binaries(fake_copilot.display().to_string(), "gh");
        harness
            .execute_stage(
                &FabricaConfig::default(),
                &req,
                &mut IssueCreditBudget::new(None, 0.0),
            )
            .await
            .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_fake_copilots_reach_dirty_worktree_checks() {
        let mut runs = tokio::task::JoinSet::new();
        for _ in 0..16 {
            runs.spawn(run_with_dirty_worktree(
                Stage::Implementation,
                json!({"status": "completed"}),
            ));
        }
        while let Some(run) = runs.join_next().await {
            let result = run.unwrap();
            assert_eq!(result.outcome, StageOutcome::ContractViolation);
            assert!(result.detail.unwrap().contains("uncommitted or untracked"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dirty_worktree_redacts_verifier_detail_before_returning_it() {
        let result =
            run_with_dirty_worktree(Stage::Implementation, json!({"status": "completed"})).await;
        let detail = result.detail.unwrap();
        assert!(detail.contains("?? [REDACTED].txt;  M tracked.rs"));
        assert!(!detail.contains("synthetic-private-name"));
        assert!(!detail.contains("tiny"));
        assert!(detail.len() <= 2048);
        assert!(detail.ends_with("(2 of 5 omitted)"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dirty_worktree_preserves_terminal_escalation_reasons() {
        for (stage, status) in [
            (Stage::Implementation, "blocked"),
            (Stage::Feedback, "blocked"),
            (Stage::CiFix, "unfixable"),
            (Stage::ConflictResolution, "unresolvable"),
        ] {
            let result = run_with_dirty_worktree(
                stage,
                json!({"status": status, "blocking_reason": "Dependency unavailable"}),
            )
            .await;
            assert_eq!(
                result.outcome,
                StageOutcome::Success,
                "{stage:?}: {:?}",
                result.detail
            );
            let output = serde_json::to_value(result.parsed_output.unwrap().output).unwrap();
            assert_eq!(output["status"], status);
            assert_eq!(output["blocking_reason"], "Dependency unavailable");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dirty_worktree_rejects_read_only_and_continuing_stages() {
        for (stage, output) in [
            (Stage::Readiness, json!({"verdict": "ready"})),
            (Stage::Implementation, json!({"status": "completed"})),
            (
                Stage::Feedback,
                json!({"status": "addressed", "commits_created": false}),
            ),
            (
                Stage::Feedback,
                json!({"status": "addressed", "commits_created": true}),
            ),
            (Stage::CiFix, json!({"status": "fixed"})),
            (Stage::ConflictResolution, json!({"status": "resolved"})),
        ] {
            let result = run_with_dirty_worktree(stage, output).await;
            assert_eq!(result.outcome, StageOutcome::ContractViolation, "{stage:?}");
            assert!(result.detail.unwrap().contains("uncommitted or untracked"));
            assert!(result.parsed_output.is_none());
        }
    }

    #[tokio::test]
    async fn harness_enforces_git_post_conditions_for_ci_fix_transient_flake() {
        let tmp = tempfile::tempdir().unwrap();
        let copilot_home = tmp.path().join("copilot-home");
        std::fs::create_dir_all(&copilot_home).unwrap();
        let base_sha = "0123456789abcdef0123456789abcdef01234567".to_string();

        let fake_copilot = write_exec_script(
            tmp.path(),
            "fake-copilot-flake.sh",
            r#"#!/bin/sh
printf '%s\n' '{"type":"assistant.message","data":{"content":"<!-- fabrica:output:start -->\n{\"schema_version\":1,\"stage\":\"ci_fix\",\"summary\":\"Transient SIGBUS crash did not reproduce\",\"status\":\"transient_flake\",\"root_cause\":\"Vitest worker fork SIGBUS did not reproduce on clean rerun.\"}\n<!-- fabrica:output:end -->"}}'
exit 0
"#,
        );

        let make_req = || {
            let mut req = base_request(tmp.path().to_path_buf(), copilot_home.clone());
            req.stage = Stage::CiFix.into();
            req.base_sha = base_sha.clone();
            req
        };
        let cfg = FabricaConfig::default();

        // 1. Clean tree with commits_ahead_of_base == 0 and unchanged HEAD -> Success
        {
            let harness = CopilotStageHarness::new(
                Arc::new(RwLock::new(SecretRedactor::new())),
                Arc::new(CapturingTelemetry::default()),
                Arc::new(CapturingMetrics::default()),
                Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
                Arc::new(StaticGitVerifier(GitWorktreeState {
                    clean: true,
                    status_summary: String::new(),
                    head_sha: base_sha.clone(),
                    commits_ahead_of_base: 0,
                    has_unmerged_paths: false,
                    has_merge_head: false,
                    sync_target_is_ancestor: None,
                })),
            )
            .with_binaries(fake_copilot.display().to_string(), "gh");

            let mut budget = IssueCreditBudget::new(None, 0.0);
            let res = harness
                .execute_stage(&cfg, &make_req(), &mut budget)
                .await
                .unwrap();
            assert_eq!(res.outcome, StageOutcome::Success);
            let parsed = res.parsed_output.expect("parsed ci_fix output");
            assert!(matches!(
                parsed.output,
                StageOutput::CiFix(ref o) if o.status == CiFixStatus::TransientFlake
            ));
        }

        // 2. commits_ahead_of_base > 0 with status == transient_flake -> ContractViolation
        {
            let harness = CopilotStageHarness::new(
                Arc::new(RwLock::new(SecretRedactor::new())),
                Arc::new(CapturingTelemetry::default()),
                Arc::new(CapturingMetrics::default()),
                Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
                Arc::new(StaticGitVerifier(GitWorktreeState {
                    clean: true,
                    status_summary: String::new(),
                    head_sha: "fedcba9876543210fedcba9876543210fedcba98".to_string(),
                    commits_ahead_of_base: 1,
                    has_unmerged_paths: false,
                    has_merge_head: false,
                    sync_target_is_ancestor: None,
                })),
            )
            .with_binaries(fake_copilot.display().to_string(), "gh");

            let mut budget = IssueCreditBudget::new(None, 0.0);
            let res = harness
                .execute_stage(&cfg, &make_req(), &mut budget)
                .await
                .unwrap();
            assert_eq!(res.outcome, StageOutcome::ContractViolation);
            assert!(res.parsed_output.is_none());
        }

        // 3. Dirty worktree with status == transient_flake -> ContractViolation
        {
            let harness = CopilotStageHarness::new(
                Arc::new(RwLock::new(SecretRedactor::new())),
                Arc::new(CapturingTelemetry::default()),
                Arc::new(CapturingMetrics::default()),
                Arc::new(fabrica_core::copilot::NoReadOnlyCredentialProvider),
                Arc::new(StaticGitVerifier(GitWorktreeState {
                    clean: false,
                    status_summary: " M tracked.rs".to_string(),
                    head_sha: base_sha.clone(),
                    commits_ahead_of_base: 0,
                    has_unmerged_paths: false,
                    has_merge_head: false,
                    sync_target_is_ancestor: None,
                })),
            )
            .with_binaries(fake_copilot.display().to_string(), "gh");

            let mut budget = IssueCreditBudget::new(None, 0.0);
            let res = harness
                .execute_stage(&cfg, &make_req(), &mut budget)
                .await
                .unwrap();
            assert_eq!(res.outcome, StageOutcome::ContractViolation);
            assert!(res.parsed_output.is_none());
        }
    }
}
