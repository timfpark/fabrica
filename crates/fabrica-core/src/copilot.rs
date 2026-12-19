use crate::config::{ContextTier, CopilotLogLevel, FabricaConfig, ReasoningEffort};
use crate::prompt::{PromptOverrides, ScopedGuideSources};
use crate::secret::{SecretRedactor, SecretString};
use crate::stage::{ReasoningStage, Stage, WorkspaceMode};
use crate::telemetry::{
    CacheState, CommandCategory, CommandClassifier, CopilotUsage, NANO_AIU_PER_CREDIT,
    OtelCorrelationContext, bound_command_for_log, build_otel_resource_attributes,
    build_traceparent, compute_command_fingerprint, is_gh_command, sha256_hex,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

/// Default grace window between `SIGTERM` and `SIGKILL` during process-group teardown (ADR 0003).
pub const DEFAULT_TEARDOWN_GRACE_SECONDS: u64 = 15;

/// Standard environment variables always scrubbed from every `copilot` subprocess (ADR 0003).
pub const COPILOT_SCRUBBED_ENV_VARS: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "COPILOT_ALLOW_ALL",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "SSH_AUTH_SOCK",
    "FABRICA_GITHUB_READ_APP_ID",
    "FABRICA_GITHUB_READ_APP_KEY_FILE",
    "FABRICA_GITHUB_READ_TOKEN",
    crate::secret::TELEMETRY_READ_TOKEN_ENV,
];

/// Standard Copilot secret env vars passed via `--secret-env-vars`.
pub const DEFAULT_COPILOT_SECRET_ENV_VARS: &[&str] = &[
    "COPILOT_GITHUB_TOKEN",
    "COPILOT_PROVIDER_API_KEY",
    "COPILOT_PROVIDER_BEARER_TOKEN",
];

/// Seven deterministic stage execution outcomes defined in ADR 0003 Section 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageOutcome {
    Success,
    SchemaError,
    TransientError,
    FatalConfigError,
    Timeout,
    ToolThrashing,
    ContractViolation,
}

impl StageOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::SchemaError => "schema_error",
            Self::TransientError => "transient_error",
            Self::FatalConfigError => "fatal_config_error",
            Self::Timeout => "timeout",
            Self::ToolThrashing => "tool_thrashing",
            Self::ContractViolation => "contract_violation",
        }
    }

    pub const fn is_success(self) -> bool {
        matches!(self, Self::Success)
    }
}

/// Parameters required to construct deterministic `copilot` CLI flags for a stage or repair pass.
#[derive(Debug, Clone)]
pub struct CopilotInvocationSpec {
    pub stage: ReasoningStage,
    pub workdir: String,
    pub ephemeral_dir: String,
    pub session_id: String,
    pub model: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub context_tier: Option<ContextTier>,
    pub max_ai_credits: Option<f64>,
    pub sandbox: bool,
    pub copilot_log_level: CopilotLogLevel,
    pub extra_secret_env_vars: Vec<String>,
    pub has_read_only_gh_credential: bool,
    pub is_repair_pass: bool,
}

impl CopilotInvocationSpec {
    pub fn from_config(
        config: &FabricaConfig,
        stage: impl Into<ReasoningStage>,
        workdir: &Path,
        ephemeral_dir: &Path,
        session_id: String,
        has_read_only_gh_credential: bool,
        is_repair_pass: bool,
    ) -> Self {
        let stage = stage.into();
        let max_ai_credits = match (stage, config.decomposition.max_credits) {
            (ReasoningStage::Delivery(_), _) | (_, None) => config.copilot.max_ai_credits,
            (_, Some(limit)) => Some(
                config
                    .copilot
                    .max_ai_credits
                    .map_or(limit, |cap| cap.min(limit)),
            ),
        };
        Self {
            stage,
            workdir: workdir.display().to_string(),
            ephemeral_dir: ephemeral_dir.display().to_string(),
            session_id,
            model: config.resolved_model(stage).to_string(),
            reasoning_effort: config.resolved_reasoning_effort(stage),
            context_tier: config.resolved_context_tier(stage),
            max_ai_credits,
            sandbox: config.sandbox_for_stage(stage),
            copilot_log_level: config.observability.copilot_log_level,
            extra_secret_env_vars: config.observability.extra_secret_env_vars.clone(),
            has_read_only_gh_credential: if is_repair_pass {
                false
            } else {
                has_read_only_gh_credential
            },
            is_repair_pass,
        }
    }
}

pub const fn copilot_log_level_str(level: CopilotLogLevel) -> &'static str {
    match level {
        CopilotLogLevel::None => "none",
        CopilotLogLevel::Error => "error",
        CopilotLogLevel::Warning => "warning",
        CopilotLogLevel::Info => "info",
        CopilotLogLevel::Debug => "debug",
    }
}

/// Builds the deterministic argument vector for invoking `copilot` non-interactively per ADR 0003.
/// Never passes `--trust-folder`.
pub fn build_copilot_args(spec: &CopilotInvocationSpec) -> Vec<String> {
    let usage_file = format!("{}/usage.json", spec.ephemeral_dir);
    let log_dir = format!("{}/copilot-logs", spec.ephemeral_dir);
    let prompt_file = format!("{}/prompt.md", spec.ephemeral_dir);

    let mut secret_vars: Vec<String> = DEFAULT_COPILOT_SECRET_ENV_VARS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    for extra in &spec.extra_secret_env_vars {
        let trimmed = extra.trim();
        if !trimmed.is_empty() && !secret_vars.iter().any(|v| v == trimmed) {
            secret_vars.push(trimmed.to_string());
        }
    }

    let mut args = vec![
        "-C".to_string(),
        spec.workdir.clone(),
        "--model".to_string(),
        spec.model.clone(),
        "--output-format".to_string(),
        "json".to_string(),
        "--stream".to_string(),
        "off".to_string(),
        "--no-color".to_string(),
        "--no-ask-user".to_string(),
        "--no-auto-update".to_string(),
        "--disable-builtin-mcps".to_string(),
        "--sync-session=off".to_string(),
        "--session-id".to_string(),
        spec.session_id.clone(),
        "--usage-output-file".to_string(),
        usage_file,
        "--log-dir".to_string(),
        log_dir,
        "--log-level".to_string(),
        copilot_log_level_str(spec.copilot_log_level).to_string(),
        "--add-dir".to_string(),
        spec.ephemeral_dir.clone(),
        format!("--deny-tool=write({}/**)", spec.ephemeral_dir),
        format!("--secret-env-vars={}", secret_vars.join(",")),
    ];

    if matches!(
        spec.stage,
        ReasoningStage::Delivery(Stage::Review)
            | ReasoningStage::Decomposition
            | ReasoningStage::DecompositionCritique
    ) {
        args.push("--no-custom-instructions".to_string());
    }

    if spec.is_repair_pass {
        // Non-mutating repair pass: deny write, shell, and gh completely.
        args.push("--deny-tool=write".to_string());
        args.push("--deny-tool=shell".to_string());
        args.push("--deny-tool=shell(gh:*)".to_string());
    } else {
        match spec.stage.workspace_mode() {
            WorkspaceMode::ReadOnly => {
                args.push("--deny-tool=write".to_string());
                args.push("--deny-tool=shell(git push)".to_string());
                args.push("--deny-tool=shell(git commit)".to_string());
            }
            WorkspaceMode::ReadWrite => {
                args.push("--allow-all-tools".to_string());
                args.push("--deny-tool=shell(git push)".to_string());
                args.push("--deny-tool=shell(git remote)".to_string());
            }
        }

        if spec.has_read_only_gh_credential {
            args.push("--allow-tool=shell(gh issue)".to_string());
            args.push("--allow-tool=shell(gh pr)".to_string());
            args.push("--allow-tool=shell(gh search)".to_string());
            args.push("--allow-tool=shell(gh run)".to_string());
            args.push("--allow-tool=shell(gh api)".to_string());
            args.push("--deny-tool=shell(gh auth)".to_string());
        } else {
            args.push("--deny-tool=shell(gh:*)".to_string());
        }
    }

    if let Some(effort) = spec.reasoning_effort {
        args.push("--reasoning-effort".to_string());
        args.push(effort.as_str().to_string());
    }

    if let Some(tier) = spec.context_tier {
        args.push("--context".to_string());
        args.push(tier.as_str().to_string());
    }

    if let Some(credits) = spec.max_ai_credits {
        args.push("--max-ai-credits".to_string());
        args.push(format!("{credits}"));
    }

    if spec.sandbox {
        args.push("--sandbox".to_string());
    }

    args.push("-p".to_string());
    args.push(format!(
        "Read and execute the complete stage instructions in {prompt_file}."
    ));

    args
}

/// Child-process environment policy returned by [`build_copilot_child_env`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotChildEnv {
    pub removals: Vec<String>,
    pub overrides: BTreeMap<String, String>,
}

/// Computes scrubbed environment removals and explicit overrides for a `copilot` subprocess.
#[allow(clippy::too_many_arguments)]
pub fn build_copilot_child_env(
    gh_config_dir: &Path,
    copilot_home: &Path,
    repo: Option<&str>,
    has_read_only_gh_credential: bool,
    otel_enabled: bool,
    existing_otel_resource_attrs: Option<&str>,
    otel_ctx: Option<&OtelCorrelationContext>,
    stage_span_id_hex: Option<&str>,
) -> CopilotChildEnv {
    let removals: Vec<String> = COPILOT_SCRUBBED_ENV_VARS
        .iter()
        .map(|k| (*k).to_string())
        .collect();

    let mut overrides = BTreeMap::new();
    overrides.insert(
        "GH_CONFIG_DIR".to_string(),
        gh_config_dir.display().to_string(),
    );
    overrides.insert(
        "COPILOT_HOME".to_string(),
        copilot_home.display().to_string(),
    );
    overrides.insert("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string());
    overrides.insert("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string());
    overrides.insert("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    overrides.insert("GIT_CONFIG_COUNT".to_string(), "1".to_string());
    overrides.insert(
        "GIT_CONFIG_KEY_0".to_string(),
        "credential.helper".to_string(),
    );
    overrides.insert("GIT_CONFIG_VALUE_0".to_string(), String::new());

    // Because global/system Git config is disabled to isolate credential helpers,
    // supply deterministic commit author/committer identity from the agent actor.
    if let Some(agent) = otel_ctx
        .map(|ctx| ctx.agent.trim())
        .filter(|a| !a.is_empty())
    {
        let email = format!("{agent}@users.noreply.github.com");
        overrides.insert("GIT_AUTHOR_NAME".to_string(), agent.to_string());
        overrides.insert("GIT_AUTHOR_EMAIL".to_string(), email.clone());
        overrides.insert("GIT_COMMITTER_NAME".to_string(), agent.to_string());
        overrides.insert("GIT_COMMITTER_EMAIL".to_string(), email);
    }

    if has_read_only_gh_credential {
        if let Some(repo_name) = repo
            && !repo_name.is_empty()
        {
            overrides.insert("GH_REPO".to_string(), repo_name.to_string());
        }
        overrides.insert("GH_PROMPT_DISABLED".to_string(), "1".to_string());
        overrides.insert("GH_NO_UPDATE_NOTIFIER".to_string(), "1".to_string());
    }

    if otel_enabled && let Some(ctx) = otel_ctx {
        let merged_attrs = build_otel_resource_attributes(existing_otel_resource_attrs, ctx);
        if !merged_attrs.is_empty() {
            overrides.insert("OTEL_RESOURCE_ATTRIBUTES".to_string(), merged_attrs);
        }
        if let (Some(trace_id), Some(span_id)) = (&ctx.issue_trace_id, stage_span_id_hex) {
            overrides.insert(
                "TRACEPARENT".to_string(),
                build_traceparent(trace_id, span_id),
            );
        }
    }

    CopilotChildEnv {
        removals,
        overrides,
    }
}

/// Checks whether Copilot OpenTelemetry propagation is enabled via standard environment variables.
pub fn is_otel_enabled_from_env<F>(mut lookup: F) -> bool
where
    F: FnMut(&str) -> Option<String>,
{
    let copilot_otel = lookup("COPILOT_OTEL_ENABLED")
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"));
    let otlp_endpoint = lookup("OTEL_EXPORTER_OTLP_ENDPOINT").is_some_and(|v| !v.trim().is_empty());
    let file_exporter =
        lookup("COPILOT_OTEL_FILE_EXPORTER_PATH").is_some_and(|v| !v.trim().is_empty());
    copilot_otel || otlp_endpoint || file_exporter
}

// ---------- JSONL stream parser & tool-thrashing tracker ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThrashingAlert {
    pub tool_name: String,
    pub consecutive_failures: u32,
    pub threshold: u32,
    pub signature_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedCommandEvent {
    pub category: CommandCategory,
    pub command: String,
    pub command_fingerprint: String,
    pub cache_state: CacheState,
    pub exit_code: i32,
    pub passed: bool,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedGhReadEvent {
    pub command: String,
    pub exit_code: i32,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamObservation {
    CommandCompleted(ObservedCommandEvent),
    GithubRead(ObservedGhReadEvent),
    ThrashingDetected(ThrashingAlert),
}

#[derive(Debug, Clone)]
struct ActiveToolCall {
    tool_name: String,
    signature_hash: String,
    shell_command: Option<String>,
    started_at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalTimingTotals {
    pub local_build_ms: u64,
    pub local_test_ms: u64,
    pub local_check_ms: u64,
}

/// Stateful, I/O-free parser for Copilot CLI `--output-format json` JSONL stdout lines.
/// Tracks shell tool durations, `command.completed` / `github.read` observations,
/// consecutive identical tool failures (thrashing), final assistant message, and stream errors.
pub struct CopilotStreamTracker {
    classifier: CommandClassifier,
    thrashing_threshold: u32,
    in_flight: HashMap<String, ActiveToolCall>,
    seen_fingerprints: BTreeSet<String>,
    last_failure_signature: Option<String>,
    consecutive_failures: u32,
    final_assistant_message: Option<String>,
    stdout_usage: Option<CopilotUsage>,
    stream_errors: Vec<String>,
    totals: LocalTimingTotals,
}

impl CopilotStreamTracker {
    pub fn new(classifier: CommandClassifier, thrashing_threshold: u32) -> Self {
        Self {
            classifier,
            thrashing_threshold,
            in_flight: HashMap::new(),
            seen_fingerprints: BTreeSet::new(),
            last_failure_signature: None,
            consecutive_failures: 0,
            final_assistant_message: None,
            stdout_usage: None,
            stream_errors: Vec::new(),
            totals: LocalTimingTotals::default(),
        }
    }

    pub fn final_assistant_message(&self) -> Option<&str> {
        self.final_assistant_message.as_deref()
    }

    pub const fn stdout_usage(&self) -> Option<&CopilotUsage> {
        self.stdout_usage.as_ref()
    }

    pub fn stream_errors(&self) -> &[String] {
        &self.stream_errors
    }

    pub const fn timing_totals(&self) -> &LocalTimingTotals {
        &self.totals
    }

    /// Feeds one line of `--output-format json` stdout at monotonic timestamp `now_ms`.
    pub fn process_line(&mut self, line: &str, now_ms: u64) -> Vec<StreamObservation> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            return Vec::new();
        };
        let Some(event_type) = value.get("type").and_then(Value::as_str) else {
            return Vec::new();
        };
        let data = value.get("data").unwrap_or(&value);

        match event_type {
            "assistant.message" => {
                if let Some(content) = extract_str(data, &["content", "message", "text"])
                    .or_else(|| extract_str(&value, &["content", "message", "text"]))
                    && !content.trim().is_empty()
                {
                    self.final_assistant_message = Some(content.to_string());
                }
                Vec::new()
            }
            "result" => {
                if let Some(content) =
                    extract_str(data, &["final_message", "output", "content", "message"])
                    && !content.trim().is_empty()
                {
                    self.final_assistant_message = Some(content.to_string());
                }
                if let Some(usage_val) = data.get("usage").or_else(|| value.get("usage")) {
                    let parsed = CopilotUsage::from_json_value(usage_val);
                    if !parsed.is_empty() {
                        self.stdout_usage = Some(parsed);
                    }
                }
                Vec::new()
            }
            "session.error" | "error" => {
                if let Some(msg) = extract_str(data, &["message", "error", "detail"])
                    .or_else(|| extract_str(&value, &["message", "error"]))
                {
                    self.stream_errors.push(msg.to_string());
                }
                Vec::new()
            }
            "tool.execution_start" => {
                let call_id = extract_str(data, &["toolCallId", "tool_call_id", "id"])
                    .unwrap_or("default")
                    .to_string();
                let tool_name = extract_str(data, &["toolName", "tool_name", "name"])
                    .unwrap_or("unknown")
                    .to_string();
                let args = data
                    .get("arguments")
                    .or_else(|| data.get("input"))
                    .or_else(|| value.get("arguments"));
                let shell_command = extract_shell_command(&tool_name, args);
                let signature_hash = compute_tool_signature(&tool_name, args);

                self.in_flight.insert(
                    call_id,
                    ActiveToolCall {
                        tool_name,
                        signature_hash,
                        shell_command,
                        started_at_ms: now_ms,
                    },
                );
                Vec::new()
            }
            "tool.execution_complete" => self.handle_tool_complete(&value, data, now_ms),
            _ => Vec::new(),
        }
    }

    fn handle_tool_complete(
        &mut self,
        root: &Value,
        data: &Value,
        now_ms: u64,
    ) -> Vec<StreamObservation> {
        let mut observations = Vec::new();
        let call_id = extract_str(data, &["toolCallId", "tool_call_id", "id"])
            .unwrap_or("default")
            .to_string();

        let active = self.in_flight.remove(&call_id);
        let tool_name = active
            .as_ref()
            .map(|a| a.tool_name.clone())
            .or_else(|| {
                extract_str(data, &["toolName", "tool_name", "name"]).map(ToString::to_string)
            })
            .unwrap_or_else(|| "unknown".to_string());

        let duration_ms = data
            .get("durationMs")
            .or_else(|| data.get("duration_ms"))
            .and_then(Value::as_u64)
            .unwrap_or_else(|| {
                active
                    .as_ref()
                    .map_or(0, |a| now_ms.saturating_sub(a.started_at_ms))
            });

        let exit_code_opt = data
            .get("exitCode")
            .or_else(|| data.get("exit_code"))
            .or_else(|| data.pointer("/result/exitCode"))
            .or_else(|| data.pointer("/result/exit_code"))
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok());

        let success = data
            .get("success")
            .or_else(|| root.get("success"))
            .and_then(Value::as_bool)
            .unwrap_or_else(|| exit_code_opt.is_none_or(|c| c == 0));

        let exit_code = exit_code_opt.unwrap_or_else(|| i32::from(!success));

        if let Some(cmd) = active.as_ref().and_then(|a| a.shell_command.as_deref()) {
            let bounded = bound_command_for_log(cmd, 256);
            if is_gh_command(cmd) {
                observations.push(StreamObservation::GithubRead(ObservedGhReadEvent {
                    command: bounded.clone(),
                    exit_code,
                    duration_ms,
                }));
            }
            if let Some(category) = self.classifier.classify(cmd) {
                let fingerprint = compute_command_fingerprint(cmd);
                let cache_state = if self.seen_fingerprints.insert(fingerprint.clone()) {
                    CacheState::Cold
                } else {
                    CacheState::Warm
                };
                match category {
                    CommandCategory::Build => {
                        self.totals.local_build_ms =
                            self.totals.local_build_ms.saturating_add(duration_ms);
                    }
                    CommandCategory::Test => {
                        self.totals.local_test_ms =
                            self.totals.local_test_ms.saturating_add(duration_ms);
                    }
                    CommandCategory::Check => {
                        self.totals.local_check_ms =
                            self.totals.local_check_ms.saturating_add(duration_ms);
                    }
                }
                observations.push(StreamObservation::CommandCompleted(ObservedCommandEvent {
                    category,
                    command: bounded,
                    command_fingerprint: fingerprint,
                    cache_state,
                    exit_code,
                    passed: success,
                    duration_ms,
                }));
            }
        }

        // Tool-thrashing tracking
        let signature_hash = active.as_ref().map_or_else(
            || compute_tool_signature(&tool_name, data.get("arguments")),
            |a| a.signature_hash.clone(),
        );

        if success {
            self.last_failure_signature = None;
            self.consecutive_failures = 0;
        } else {
            if self.last_failure_signature.as_deref() == Some(signature_hash.as_str()) {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            } else {
                self.last_failure_signature = Some(signature_hash.clone());
                self.consecutive_failures = 1;
            }

            if self.thrashing_threshold > 0 && self.consecutive_failures >= self.thrashing_threshold
            {
                observations.push(StreamObservation::ThrashingDetected(ThrashingAlert {
                    tool_name,
                    consecutive_failures: self.consecutive_failures,
                    threshold: self.thrashing_threshold,
                    signature_hash,
                }));
            }
        }

        observations
    }
}

fn extract_str<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for &k in keys {
        if let Some(s) = obj.get(k).and_then(Value::as_str) {
            return Some(s);
        }
    }
    None
}

fn extract_shell_command(tool_name: &str, args: Option<&Value>) -> Option<String> {
    let lower = tool_name.to_ascii_lowercase();
    let is_shell = matches!(
        lower.as_str(),
        "bash" | "shell" | "sh" | "powershell" | "run_shell_command" | "execute_command"
    ) || lower.contains("shell")
        || lower.contains("bash");
    if !is_shell {
        return None;
    }
    let val = args?;
    if let Some(s) = val.as_str() {
        return Some(s.to_string());
    }
    extract_str(val, &["command", "cmd", "script"]).map(ToString::to_string)
}

fn compute_tool_signature(tool_name: &str, args: Option<&Value>) -> String {
    let normalized_name = tool_name.trim().to_ascii_lowercase();
    let normalized_args = match args {
        Some(v) => canonical_json_string(v),
        None => "null".to_string(),
    };
    let hash = sha256_hex(format!("{normalized_name}:{normalized_args}").as_bytes());
    hash[..16].to_string()
}

fn canonical_json_string(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut sorted: BTreeMap<&str, String> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.as_str(), canonical_json_string(v));
            }
            let inner = sorted
                .into_iter()
                .map(|(k, v)| format!("{}:{v}", serde_json::to_string(k).unwrap_or_default()))
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{inner}}}")
        }
        Value::Array(items) => {
            let inner = items
                .iter()
                .map(canonical_json_string)
                .collect::<Vec<_>>()
                .join(",");
            format!("[{inner}]")
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Classifies a non-zero `copilot` subprocess exit into `FatalConfigError` or `TransientError`.
pub fn classify_nonzero_exit(
    _exit_code: i32,
    stderr: &str,
    stream_errors: &[String],
) -> StageOutcome {
    const FATAL_MARKERS: &[&str] = &[
        "unauthorized",
        "authentication failed",
        "not logged in",
        "invalid token",
        "bad credentials",
        "401",
        "403 forbidden",
        "unknown model",
        "model not found",
        "unsupported model",
        "unknown option",
        "unexpected argument",
        "unrecognized flag",
        "invalid flag",
        "policy block",
        "blocked by organization policy",
        "copilot is not enabled",
    ];
    const TRANSIENT_MARKERS: &[&str] = &[
        "429",
        "rate limit",
        "too many requests",
        "500",
        "502",
        "503",
        "504",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
        "econnreset",
        "etimedout",
        "eai_again",
        "connection reset",
        "connection refused",
        "temporarily unavailable",
        "network error",
        "overloaded",
    ];

    let combined = format!("{}\n{}", stderr, stream_errors.join("\n")).to_ascii_lowercase();

    if FATAL_MARKERS.iter().any(|m| combined.contains(m)) {
        return StageOutcome::FatalConfigError;
    }

    if TRANSIENT_MARKERS.iter().any(|m| combined.contains(m)) {
        return StageOutcome::TransientError;
    }

    // Default unknown non-zero exits conservatively to transient_error so bounded retries apply
    // unless a concrete fatal config signature was observed.
    StageOutcome::TransientError
}

// ---------- Cumulative per-issue credit accounting ----------

#[derive(Debug, Clone, PartialEq)]
pub struct IssueCreditBudget {
    limit: Option<f64>,
    spent: f64,
    issue_usage_complete: bool,
    // A missing measurement makes the run total unknown, not zero.
    decomposition_spent: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PlanningCreditError {
    #[error("credit_exceeded: credit usage unavailable; cannot determine remaining allowance")]
    Unavailable,
    #[error("credit_exceeded: credit budget exhausted")]
    Exhausted,
    #[error("credit_exceeded: credit budget exceeded")]
    Exceeded,
}

// Round the balance, not each charge, to Copilot's smallest measured unit.
fn remaining_credits(limit: f64, spent: f64) -> f64 {
    let balance = limit - spent;
    let nano_aiu = balance * NANO_AIU_PER_CREDIT;
    if nano_aiu.is_finite() {
        nano_aiu.round() / NANO_AIU_PER_CREDIT
    } else {
        balance
    }
}

impl IssueCreditBudget {
    pub fn new(limit: Option<f64>, prior_spent: f64) -> Self {
        Self {
            limit,
            spent: prior_spent.max(0.0),
            issue_usage_complete: prior_spent.is_finite() && prior_spent >= 0.0,
            decomposition_spent: Some(0.0),
        }
    }

    pub const fn set_limit(&mut self, limit: Option<f64>) {
        self.limit = limit;
    }

    pub const fn limit(&self) -> Option<f64> {
        self.limit
    }

    pub const fn spent(&self) -> f64 {
        self.spent
    }

    pub fn record_spend(&mut self, credits: f64) {
        if credits.is_finite() && credits > 0.0 {
            self.spent += credits;
        }
    }

    pub fn start_decomposition(&mut self) {
        self.decomposition_spent = Some(0.0);
    }

    /// Charge each process separately, before merging primary and repair telemetry.
    pub fn record_invocation(&mut self, stage: ReasoningStage, credits: Option<f64>) {
        let measured = credits.filter(|c| c.is_finite() && *c >= 0.0);
        if let Some(cost) = measured {
            self.record_spend(cost);
        } else {
            self.issue_usage_complete = false;
        }
        if !matches!(stage, ReasoningStage::Delivery(_)) {
            self.decomposition_spent = self
                .decomposition_spent
                .zip(measured)
                .map(|(sum, cost)| sum + cost);
        }
    }

    /// Readiness shares the issue allowance but is outside the decomposition run.
    pub fn planning_credits(
        &self,
        stage: ReasoningStage,
        run_limit: Option<f64>,
    ) -> Result<Option<f64>, PlanningCreditError> {
        if self.limit.is_some() && !self.issue_usage_complete {
            return Err(PlanningCreditError::Unavailable);
        }
        let run_limit = match stage {
            ReasoningStage::Delivery(Stage::Readiness) => None,
            ReasoningStage::Delivery(_) => return Ok(None),
            ReasoningStage::Decomposition | ReasoningStage::DecompositionCritique => run_limit,
        };
        let mut remaining = self.issue_credits_remaining();
        if let Some(limit) = run_limit {
            let spent = self
                .decomposition_spent
                .ok_or(PlanningCreditError::Unavailable)?;
            let run = remaining_credits(limit, spent);
            remaining = Some(remaining.map_or(run, |issue| issue.min(run)));
        }
        match remaining {
            Some(credits) if credits < 0.0 => Err(PlanningCreditError::Exceeded),
            Some(0.0) => Err(PlanningCreditError::Exhausted),
            _ => Ok(remaining),
        }
    }

    fn issue_credits_remaining(&self) -> Option<f64> {
        self.limit.map(|limit| remaining_credits(limit, self.spent))
    }

    pub fn is_at_or_over_limit(&self) -> bool {
        self.issue_credits_remaining()
            .is_some_and(|left| left <= 0.0)
    }

    pub fn is_exceeded(&self) -> bool {
        self.issue_credits_remaining()
            .is_some_and(|left| left < 0.0)
    }
}

// ---------- Outbound contract port traits ----------

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Lease for a short-lived read-only GitHub token provisioned into a stage's `GH_CONFIG_DIR`.
#[derive(Debug, Clone)]
pub struct ReadOnlyTokenLease {
    pub token: SecretString,
    pub revocable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CredentialLeaseError {
    #[error("failed to acquire read-only GitHub credential: {0}")]
    Acquire(String),

    #[error("failed to revoke read-only GitHub App token: {0}")]
    Revoke(String),
}

/// Outbound port for acquiring and revoking read-only GitHub credentials (implemented by `fabrica-github`).
pub trait ReadOnlyCredentialProvider: Send + Sync {
    fn acquire_for_repo<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<ReadOnlyTokenLease>, CredentialLeaseError>>;

    fn revoke<'a>(
        &'a self,
        lease: &'a ReadOnlyTokenLease,
    ) -> BoxFuture<'a, Result<(), CredentialLeaseError>>;
}

/// No-op provider used when no read-only GitHub credential is configured.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoReadOnlyCredentialProvider;

impl ReadOnlyCredentialProvider for NoReadOnlyCredentialProvider {
    fn acquire_for_repo<'a>(
        &'a self,
        _repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<ReadOnlyTokenLease>, CredentialLeaseError>> {
        Box::pin(async { Ok(None) })
    }

    fn revoke<'a>(
        &'a self,
        _lease: &'a ReadOnlyTokenLease,
    ) -> BoxFuture<'a, Result<(), CredentialLeaseError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Snapshot of post-exit Git state for a stage worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktreeState {
    pub clean: bool,
    pub status_summary: String,
    pub head_sha: String,
    pub commits_ahead_of_base: u64,
    pub has_unmerged_paths: bool,
    pub has_merge_head: bool,
    /// `None` when the stage did not supply a pinned sync target.
    pub sync_target_is_ancestor: Option<bool>,
}

const MAX_GIT_DIAGNOSTIC_BYTES: usize = 2 * 1024;

fn bound_git_text(mut text: String, limit: usize) -> String {
    if text.len() > limit {
        // Retain the end of the path and any omitted-entry count.
        const TAIL_BYTES: usize = 64;
        let reserve = format!("... ({} bytes omitted) ...", text.len()).len();
        let start = text.floor_char_boundary(limit - TAIL_BYTES - reserve);
        let end = text.ceil_char_boundary(text.len() - TAIL_BYTES);
        text.replace_range(
            start..end,
            &format!("... ({} bytes omitted) ...", end - start),
        );
    }
    text
}

/// Enforce the final budget after redaction, which can expand short secrets.
pub fn bound_git_violation(redacted: String) -> String {
    bound_git_text(redacted, MAX_GIT_DIAGNOSTIC_BYTES)
}

/// Keep the porcelain XY columns intact and redact whole paths before any byte cutoff.
pub fn summarize_git_status(porcelain: &str, redactor: &SecretRedactor) -> String {
    const MAX_ENTRIES: usize = 20;
    // Leave room for the stage-specific violation prefix within the 2 KiB diagnostic.
    const MAX_BYTES: usize = MAX_GIT_DIAGNOSTIC_BYTES - 96;

    let total = porcelain.lines().count();
    let mut summary = String::new();
    let mut suffix = String::new();
    for (index, line) in porcelain.lines().take(MAX_ENTRIES).enumerate() {
        let mut entry = String::new();
        for ch in redactor.redact(line).chars() {
            if ch.is_control() {
                entry.extend(ch.escape_debug());
            } else {
                entry.push(ch);
            }
        }
        let remaining = total - index - 1;
        let next_suffix = if remaining == 0 {
            String::new()
        } else {
            format!("; ... ({remaining} of {total} omitted)")
        };
        let separator = if index == 0 { "" } else { "; " };
        if index > 0
            && summary.len() + separator.len() + entry.len() + next_suffix.len() > MAX_BYTES
        {
            break;
        }
        summary.push_str(separator);
        summary.push_str(&entry);
        suffix = next_suffix;
    }
    summary.push_str(&suffix);
    bound_git_text(summary, MAX_BYTES)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GitVerifyError {
    #[error("git verification failed: {0}")]
    Command(String),
}

/// Outbound port for inspecting post-exit Git worktree invariants (implemented by `fabrica-git`).
pub trait GitPostConditionVerifier: Send + Sync {
    fn inspect_worktree(
        &self,
        workdir: &Path,
        base_sha: &str,
        sync_target_sha: Option<&str>,
        redactor: &SecretRedactor,
    ) -> Result<GitWorktreeState, GitVerifyError>;
}

/// Post-exit Git commit expectation for a `WorkspaceMode::ReadWrite` stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitCommitExpectation {
    /// At least one new commit must exist ahead of `expected_base_sha`.
    RequireNewCommits,
    /// No new commits may be created and HEAD must remain at `expected_base_sha`
    /// (for example, `ci_fix` reporting `status: "transient_flake"`).
    ForbidNewCommits,
    /// Any number of commits is acceptable, but the worktree must be clean.
    AllowAny,
    /// A terminal escalation discards the writable worktree without pushing.
    DiscardWorktree,
}

pub(crate) fn dirty_worktree_prefix(stage: ReasoningStage) -> String {
    format!(
        "stage '{}' left uncommitted or untracked changes in worktree",
        stage.as_str()
    )
}

/// Verifies ADR 0003 post-exit Git invariants against an inspected [`GitWorktreeState`].
pub fn check_git_post_conditions(
    stage: impl Into<ReasoningStage>,
    expected_base_sha: &str,
    worktree: &GitWorktreeState,
    commit_expectation: GitCommitExpectation,
) -> Result<(), String> {
    let stage = stage.into();
    let discard = stage.workspace_mode() == WorkspaceMode::ReadWrite
        && commit_expectation == GitCommitExpectation::DiscardWorktree;
    if !worktree.clean && !discard {
        let mut detail = dirty_worktree_prefix(stage);
        if !worktree.status_summary.is_empty() {
            detail.push_str(": ");
            detail.push_str(&worktree.status_summary);
        }
        return Err(detail);
    }

    match stage.workspace_mode() {
        WorkspaceMode::ReadOnly => {
            if worktree.head_sha != expected_base_sha {
                return Err(format!(
                    "read-only stage '{}' moved HEAD from '{}' to '{}'",
                    stage.as_str(),
                    expected_base_sha,
                    worktree.head_sha
                ));
            }
        }
        WorkspaceMode::ReadWrite => {
            match commit_expectation {
                GitCommitExpectation::RequireNewCommits => {
                    if worktree.commits_ahead_of_base == 0 {
                        return Err(format!(
                            "stage '{}' reported completion/fix without creating any commit ahead of '{}'",
                            stage.as_str(),
                            expected_base_sha
                        ));
                    }
                }
                GitCommitExpectation::ForbidNewCommits => {
                    if worktree.commits_ahead_of_base > 0 {
                        return Err(format!(
                            "stage '{}' reported no-commit status but created {} commit(s) ahead of '{}'",
                            stage.as_str(),
                            worktree.commits_ahead_of_base,
                            expected_base_sha
                        ));
                    }
                    if worktree.head_sha != expected_base_sha {
                        return Err(format!(
                            "stage '{}' reported no-commit status but moved HEAD from '{}' to '{}'",
                            stage.as_str(),
                            expected_base_sha,
                            worktree.head_sha
                        ));
                    }
                }
                GitCommitExpectation::AllowAny | GitCommitExpectation::DiscardWorktree => {}
            }
            if stage == Stage::ConflictResolution
                && commit_expectation == GitCommitExpectation::RequireNewCommits
            {
                if worktree.has_unmerged_paths {
                    return Err("conflict_resolution left unmerged paths in worktree".to_string());
                }
                if worktree.has_merge_head {
                    return Err("conflict_resolution left .git/MERGE_HEAD present".to_string());
                }
                if worktree.sync_target_is_ancestor != Some(true) {
                    return Err(
                        "conflict_resolution could not verify the pinned sync target as an ancestor of HEAD"
                            .to_string(),
                    );
                }
            }
        }
    }

    Ok(())
}

/// Outbound port for loading `.fabrica/prompts/` overrides and Stage 4 `scoped_guides`
/// exclusively from `origin/main` (implemented by `fabrica-git`).
pub trait OriginMainReader: Send + Sync {
    fn load_prompt_overrides(
        &self,
        prompts_dir: &str,
        stage: ReasoningStage,
    ) -> Result<PromptOverrides, String>;

    fn load_scoped_guides(&self, changed_files: &[String]) -> Result<ScopedGuideSources, String>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CommandPatternsConfig;
    use std::path::PathBuf;

    #[test]
    fn builds_deterministic_flags_for_readonly_mutating_review_and_repair() {
        let cfg = FabricaConfig::default();

        // Stage 4 review with read credential and sandbox=true
        let spec = CopilotInvocationSpec::from_config(
            &cfg,
            Stage::Review,
            Path::new("/tmp/wt"),
            Path::new("/tmp/eph"),
            "11111111-1111-4111-8111-111111111111".to_string(),
            true,
            false,
        );
        let args = build_copilot_args(&spec);
        assert!(args.contains(&"--no-custom-instructions".to_string()));
        assert!(args.contains(&"--sandbox".to_string()));
        assert!(args.contains(&"--deny-tool=write".to_string()));
        assert!(args.contains(&"--allow-tool=shell(gh pr)".to_string()));
        assert!(args.contains(&"--deny-tool=shell(gh auth)".to_string()));
        assert!(!args.contains(&"--allow-all-tools".to_string()));
        assert!(!args.contains(&"--trust-folder".to_string()));

        // Stage 3 implementation without read credential
        let impl_spec = CopilotInvocationSpec::from_config(
            &cfg,
            Stage::Implementation,
            Path::new("/tmp/wt"),
            Path::new("/tmp/eph"),
            "22222222-2222-4222-8222-222222222222".to_string(),
            false,
            false,
        );
        let impl_args = build_copilot_args(&impl_spec);
        assert!(impl_args.contains(&"--allow-all-tools".to_string()));
        assert!(impl_args.contains(&"--deny-tool=shell(gh:*)".to_string()));
        assert!(!impl_args.contains(&"--no-custom-instructions".to_string()));

        // Repair pass denies write and shell and never grants gh access
        let repair_spec = CopilotInvocationSpec::from_config(
            &cfg,
            Stage::Implementation,
            Path::new("/tmp/wt"),
            Path::new("/tmp/eph"),
            "33333333-3333-4333-8333-333333333333".to_string(),
            true,
            true,
        );
        let repair_args = build_copilot_args(&repair_spec);
        assert!(repair_args.contains(&"--deny-tool=write".to_string()));
        assert!(repair_args.contains(&"--deny-tool=shell".to_string()));
        assert!(repair_args.contains(&"--deny-tool=shell(gh:*)".to_string()));
        assert!(!repair_args.contains(&"--allow-all-tools".to_string()));
        assert!(!repair_args.contains(&"--context".to_string()));
    }

    #[test]
    fn passes_context_flag_only_when_context_tier_is_configured() {
        let mut cfg = FabricaConfig::default();
        cfg.context_tier.implementation = Some(ContextTier::LongContext);
        cfg.context_tier.review = Some(ContextTier::Default);

        let impl_spec = CopilotInvocationSpec::from_config(
            &cfg,
            Stage::Implementation,
            Path::new("/tmp/wt"),
            Path::new("/tmp/eph"),
            "11111111-1111-4111-8111-111111111111".to_string(),
            false,
            false,
        );
        let impl_args = build_copilot_args(&impl_spec);
        let ctx_pos = impl_args
            .iter()
            .position(|a| a == "--context")
            .expect("expected --context flag for implementation");
        assert_eq!(
            impl_args.get(ctx_pos + 1).map(String::as_str),
            Some("long_context")
        );

        let review_spec = CopilotInvocationSpec::from_config(
            &cfg,
            Stage::Review,
            Path::new("/tmp/wt"),
            Path::new("/tmp/eph"),
            "22222222-2222-4222-8222-222222222222".to_string(),
            false,
            false,
        );
        let review_args = build_copilot_args(&review_spec);
        let review_ctx_pos = review_args
            .iter()
            .position(|a| a == "--context")
            .expect("expected --context flag for review");
        assert_eq!(
            review_args.get(review_ctx_pos + 1).map(String::as_str),
            Some("default")
        );

        let readiness_spec = CopilotInvocationSpec::from_config(
            &cfg,
            Stage::Readiness,
            Path::new("/tmp/wt"),
            Path::new("/tmp/eph"),
            "33333333-3333-4333-8333-333333333333".to_string(),
            false,
            false,
        );
        let readiness_args = build_copilot_args(&readiness_spec);
        assert!(!readiness_args.contains(&"--context".to_string()));
    }

    #[test]
    fn child_env_scrubs_secrets_disables_git_helpers_and_propagates_otel() {
        let otel_ctx = OtelCorrelationContext {
            agent: "adam".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-1".to_string(),
            workflow: None,
            stage: Some(Stage::Review.into()),
            issue_number: Some(10),
            issue_trace_id: Some("4d8f2a1c9b7e3051a6c4e2d8f0193b7a".to_string()),
            pr_number: Some(42),
        };
        let env = build_copilot_child_env(
            &PathBuf::from("/tmp/eph/gh-config"),
            &PathBuf::from("/tmp/eph/copilot-home"),
            Some("octo/demo"),
            true,
            true,
            Some("service.name=fabrica"),
            Some(&otel_ctx),
            Some("0123456789abcdef"),
        );

        assert_eq!(
            env.overrides.get("COPILOT_HOME").map(String::as_str),
            Some("/tmp/eph/copilot-home")
        );

        assert_eq!(
            env.overrides.get("GIT_AUTHOR_NAME").map(String::as_str),
            Some("adam")
        );
        assert_eq!(
            env.overrides.get("GIT_AUTHOR_EMAIL").map(String::as_str),
            Some("adam@users.noreply.github.com")
        );
        assert_eq!(
            env.overrides.get("GIT_COMMITTER_NAME").map(String::as_str),
            Some("adam")
        );
        assert_eq!(
            env.overrides.get("GIT_COMMITTER_EMAIL").map(String::as_str),
            Some("adam@users.noreply.github.com")
        );

        for scrubbed in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "COPILOT_ALLOW_ALL",
            "GIT_ASKPASS",
            "SSH_ASKPASS",
            "SSH_AUTH_SOCK",
        ] {
            assert!(env.removals.contains(&scrubbed.to_string()));
        }
        assert_eq!(
            env.overrides.get("GH_CONFIG_DIR").map(String::as_str),
            Some("/tmp/eph/gh-config")
        );
        assert_eq!(
            env.overrides.get("GIT_CONFIG_KEY_0").map(String::as_str),
            Some("credential.helper")
        );
        assert_eq!(
            env.overrides.get("GIT_CONFIG_VALUE_0").map(String::as_str),
            Some("")
        );
        assert_eq!(
            env.overrides.get("GH_REPO").map(String::as_str),
            Some("octo/demo")
        );
        assert_eq!(
            env.overrides.get("TRACEPARENT").map(String::as_str),
            Some("00-4d8f2a1c9b7e3051a6c4e2d8f0193b7a-0123456789abcdef-01")
        );
    }

    #[test]
    fn stream_tracker_detects_commands_gh_reads_cache_state_and_tool_thrashing() {
        let classifier = CommandClassifier::from_config(&CommandPatternsConfig::default());
        let mut tracker = CopilotStreamTracker::new(classifier, 3);

        // First cargo test (cold)
        tracker.process_line(
            r#"{"type":"tool.execution_start","data":{"toolCallId":"1","toolName":"bash","arguments":{"command":"cargo test -p fabrica-core"}}}"#,
            1000,
        );
        let obs1 = tracker.process_line(
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"1","success":true,"exitCode":0}}"#,
            1250,
        );
        assert_eq!(obs1.len(), 1);
        assert!(matches!(
            &obs1[0],
            StreamObservation::CommandCompleted(ev)
                if ev.category == CommandCategory::Test
                && ev.cache_state == CacheState::Cold
                && ev.duration_ms == 250
        ));

        // Second cargo test (warm)
        tracker.process_line(
            r#"{"type":"tool.execution_start","data":{"toolCallId":"2","toolName":"bash","arguments":{"command":"cargo test -p fabrica-core"}}}"#,
            2000,
        );
        let obs2 = tracker.process_line(
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"2","success":true,"exitCode":0}}"#,
            2100,
        );
        assert!(matches!(
            &obs2[0],
            StreamObservation::CommandCompleted(ev) if ev.cache_state == CacheState::Warm
        ));
        assert_eq!(tracker.timing_totals().local_test_ms, 350);

        // Read-only gh invocation emits GithubRead
        tracker.process_line(
            r#"{"type":"tool.execution_start","data":{"toolCallId":"3","toolName":"bash","arguments":{"command":"gh issue view 10 --json title"}}}"#,
            3000,
        );
        let obs3 = tracker.process_line(
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"3","success":true,"exitCode":0}}"#,
            3050,
        );
        assert!(matches!(&obs3[0], StreamObservation::GithubRead(_)));

        // Three consecutive identical failing tool calls trigger thrashing
        for i in 1..=3 {
            let id = format!("fail-{i}");
            tracker.process_line(
                &format!(
                    r#"{{"type":"tool.execution_start","data":{{"toolCallId":"{id}","toolName":"bash","arguments":{{"command":"false"}}}}}}"#
                ),
                4000 + i * 10,
            );
            let obs = tracker.process_line(
                &format!(
                    r#"{{"type":"tool.execution_complete","data":{{"toolCallId":"{id}","success":false,"exitCode":1}}}}"#
                ),
                4005 + i * 10,
            );
            if i < 3 {
                assert_eq!(obs, Vec::new());
            } else {
                assert!(matches!(
                    &obs[0],
                    StreamObservation::ThrashingDetected(alert)
                        if alert.consecutive_failures == 3 && alert.threshold == 3
                ));
            }
        }
    }

    #[test]
    fn exit_classification_and_credit_budget_work() {
        assert_eq!(
            classify_nonzero_exit(1, "Error: HTTP 429 Too Many Requests", &[]),
            StageOutcome::TransientError
        );
        assert_eq!(
            classify_nonzero_exit(1, "Error: unknown model 'foo-99'", &[]),
            StageOutcome::FatalConfigError
        );

        let mut budget = IssueCreditBudget::new(Some(10.0), 6.0);
        assert!(!budget.is_exceeded());
        budget.record_spend(4.5);
        assert!(budget.is_exceeded());
    }

    #[test]
    fn planning_credits_distinguish_exhaustion_from_one_nano_aiu_on_either_side() {
        let stage = ReasoningStage::Decomposition;
        for (first, second, limit) in [(0.7, 0.1, 0.8), (0.1, 0.2, 0.3)] {
            let mut run = IssueCreditBudget::new(None, 0.0);
            run.record_invocation(stage, Some(first));
            run.record_invocation(stage, Some(second));
            assert_eq!(
                run.planning_credits(stage, Some(limit)),
                Err(PlanningCreditError::Exhausted)
            );
            assert_eq!(
                run.planning_credits(stage, Some(limit + 1e-9)),
                Ok(Some(1e-9))
            );
            assert_eq!(
                run.planning_credits(stage, Some(limit - 1e-9)),
                Err(PlanningCreditError::Exceeded)
            );
        }
    }

    #[test]
    fn readiness_and_repairs_use_the_remaining_issue_allowance_only() {
        let readiness = ReasoningStage::Delivery(Stage::Readiness);
        let mut budget = IssueCreditBudget::new(Some(2.0), 1.0);
        budget.record_invocation(ReasoningStage::Decomposition, Some(0.25));
        assert_eq!(
            budget.planning_credits(readiness, Some(0.25)),
            Ok(Some(0.75))
        );
        budget.record_invocation(readiness, Some(0.75));
        assert_eq!(
            budget.planning_credits(readiness, None),
            Err(PlanningCreditError::Exhausted)
        );
    }

    #[test]
    fn missing_issue_usage_blocks_readiness_and_planning_across_runs() {
        let readiness = ReasoningStage::Delivery(Stage::Readiness);
        let draft = ReasoningStage::Decomposition;
        for stage in [readiness, draft, ReasoningStage::DecompositionCritique] {
            let mut budget = IssueCreditBudget::new(Some(3.0), 1.0);
            budget.record_invocation(stage, None);
            budget.record_invocation(stage, Some(0.5));
            budget.start_decomposition();
            for next in [readiness, draft] {
                assert_eq!(
                    budget.planning_credits(next, None),
                    Err(PlanningCreditError::Unavailable)
                );
            }
        }
    }

    #[test]
    fn planning_credits_respect_prior_issue_spend_at_nano_aiu_precision() {
        let stage = ReasoningStage::Decomposition;
        let mut budget = IssueCreditBudget::new(Some(0.3), 0.1);
        budget.record_invocation(stage, Some(0.199_999_999));
        assert_eq!(budget.planning_credits(stage, Some(1.0)), Ok(Some(1e-9)));
        budget.record_invocation(stage, Some(1e-9));
        assert!(!budget.is_exceeded());
        assert_eq!(
            budget.planning_credits(stage, Some(1.0)),
            Err(PlanningCreditError::Exhausted)
        );
        budget.record_invocation(stage, Some(1e-9));
        assert!(budget.is_exceeded());
        assert_eq!(
            budget.planning_credits(stage, Some(1.0)),
            Err(PlanningCreditError::Exceeded)
        );
    }

    #[test]
    fn stream_tracker_extracts_stdout_result_usage_fallback() {
        let classifier = CommandClassifier::from_config(&CommandPatternsConfig::default());
        let mut tracker = CopilotStreamTracker::new(classifier, 3);
        assert_eq!(tracker.stdout_usage(), None);

        // Redacted Copilot CLI 1.0.125 result JSONL event
        tracker.process_line(
            r#"{"type":"result","timestamp":"2026-12-13T22:41:43.692Z","sessionId":"00000000-0000-0000-0000-000000000006","exitCode":0,"usage":{"premiumRequests":1,"totalApiDurationMs":1675,"sessionDurationMs":4608,"codeChanges":{"linesAdded":0,"linesRemoved":0,"filesModified":[]}}}"#,
            1000,
        );
        let usage = tracker
            .stdout_usage()
            .expect("stdout result usage should be extracted");
        assert_eq!(usage.premium_requests, Some(1.0));
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.ai_credits, None);

        // Fractional premiumRequests value is preserved
        tracker.process_line(
            r#"{"type":"result","exitCode":0,"usage":{"premiumRequests":0.33}}"#,
            2000,
        );
        assert_eq!(
            tracker.stdout_usage().and_then(|u| u.premium_requests),
            Some(0.33)
        );
    }

    #[test]
    fn dirty_worktree_bounds_escaped_status_and_counts_byte_omissions() {
        let redactor = SecretRedactor::new();
        let status = format!(" M a\tb\u{1b}\n?? {}\n?? last\n", "\u{754c}".repeat(800));
        let summary = summarize_git_status(&status, &redactor);
        assert_eq!(summary, r" M a\tb\u{1b}; ... (2 of 3 omitted)");

        let oversized = format!("?? {}\n?? extra\n", "\u{754c}".repeat(800));
        let summary = summarize_git_status(&oversized, &redactor);
        assert!(summary.starts_with("?? \u{754c}"));
        assert!(summary.contains(" bytes omitted)"));
        assert!(summary.ends_with("(1 of 2 omitted)"));
        let dirty = GitWorktreeState {
            clean: false,
            status_summary: summary,
            head_sha: "a".repeat(40),
            commits_ahead_of_base: 0,
            has_unmerged_paths: false,
            has_merge_head: false,
            sync_target_is_ancestor: None,
        };
        let detail = check_git_post_conditions(
            Stage::ConflictResolution,
            &dirty.head_sha,
            &dirty,
            GitCommitExpectation::AllowAny,
        )
        .unwrap_err();
        assert!(detail.len() <= 2048);
    }

    #[test]
    fn dirty_worktree_redacts_complete_entries_before_applying_byte_limit() {
        let mut redactor = SecretRedactor::new();
        let synthetic = "synthetic-value".repeat(150);
        redactor.register_str(&synthetic);
        let status = format!("?? {synthetic}.txt\n M file.rs\n");
        assert_eq!(
            summarize_git_status(&status, &redactor),
            "?? [REDACTED].txt;  M file.rs"
        );
    }

    #[test]
    fn dirty_worktree_is_allowed_only_for_discarded_writable_stages() {
        let dirty = GitWorktreeState {
            clean: false,
            status_summary: "?? scratch.txt".to_string(),
            head_sha: "a".repeat(40),
            commits_ahead_of_base: 0,
            has_unmerged_paths: false,
            has_merge_head: false,
            sync_target_is_ancestor: None,
        };
        for stage in Stage::ALL {
            let check = |expectation| {
                check_git_post_conditions(stage, &dirty.head_sha, &dirty, expectation)
            };
            assert!(check(GitCommitExpectation::AllowAny).is_err(), "{stage:?}");
            assert_eq!(
                check(GitCommitExpectation::DiscardWorktree).is_ok(),
                stage.workspace_mode() == WorkspaceMode::ReadWrite,
                "{stage:?}",
            );
        }
    }

    #[test]
    fn check_git_post_conditions_enforces_forbid_new_commits_invariant() {
        let base_sha = "a".repeat(40);
        let moved_sha = "b".repeat(40);

        let unchanged_clean = GitWorktreeState {
            clean: true,
            status_summary: String::new(),
            head_sha: base_sha.clone(),
            commits_ahead_of_base: 0,
            has_unmerged_paths: false,
            has_merge_head: false,
            sync_target_is_ancestor: None,
        };
        assert!(
            check_git_post_conditions(
                Stage::CiFix,
                &base_sha,
                &unchanged_clean,
                GitCommitExpectation::ForbidNewCommits,
            )
            .is_ok()
        );

        let with_commit = GitWorktreeState {
            commits_ahead_of_base: 1,
            head_sha: moved_sha.clone(),
            ..unchanged_clean.clone()
        };
        assert!(
            check_git_post_conditions(
                Stage::CiFix,
                &base_sha,
                &with_commit,
                GitCommitExpectation::ForbidNewCommits,
            )
            .is_err()
        );

        let moved_without_ahead = GitWorktreeState {
            head_sha: moved_sha,
            commits_ahead_of_base: 0,
            ..unchanged_clean.clone()
        };
        assert!(
            check_git_post_conditions(
                Stage::CiFix,
                &base_sha,
                &moved_without_ahead,
                GitCommitExpectation::ForbidNewCommits,
            )
            .is_err()
        );

        let dirty = GitWorktreeState {
            clean: false,
            ..unchanged_clean
        };
        assert!(
            check_git_post_conditions(
                Stage::CiFix,
                &base_sha,
                &dirty,
                GitCommitExpectation::ForbidNewCommits,
            )
            .is_err()
        );
    }
}
