use crate::TELEMETRY_SCHEMA_VERSION;
use crate::config::{CommandPatternsConfig, LogLevel};
use crate::convergence::{CheckRunInfo, CiCheckKind, CiCheckStatus, CiChecksSummary};
use crate::decomposition::{CritiqueVerdict, DeliverySurface, ParentDisposition, TriggerSource};
use crate::marker::{MarkerRejectedEvent, MarkerRejectionDedupKey};
use crate::secret::SecretRedactor;
use crate::stage::StageId;
use chrono::{DateTime, SecondsFormat, Utc};
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU64;
use std::str::FromStr;
use std::sync::LazyLock;
use uuid::Uuid;

mod revision;
mod security_review;
pub use revision::{
    RevisionStatus, RevisionTracker, RunnerRevision, UpdateMode, UpdateObservation,
};
pub use security_review::{
    DeduplicationReason, FindingCap, FindingTarget, SecurityReviewEvent, SecurityReviewFailure,
    SecurityReviewPhase, SecurityReviewSink, SecurityReviewSkip, VerificationCounts,
    WatermarkBackend,
};

/// Default workflow identifier applied when a producer omits `workflow`.
pub const DEFAULT_WORKFLOW: &str = "feature_delivery";

/// Validation error returned when constructing a [`WorkflowId`] that does not match
/// `^[a-z][a-z0-9_-]*$`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid workflow identifier '{0}': must match ^[a-z][a-z0-9_-]*$")]
pub struct InvalidWorkflowIdError(pub String);

/// Validated open-ended workflow identifier for telemetry events, fleet state, and API DTOs.
///
/// Accepts lowercase identifiers matching `^[a-z][a-z0-9_-]*$` (for example,
/// `feature_delivery`, `security-review`, or `signal_synthesis`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "openapi", schema(value_type = String, pattern = "^[a-z][a-z0-9_-]*$"))]
#[serde(try_from = "String", into = "String")]
pub struct WorkflowId(String);

impl WorkflowId {
    /// Validates and constructs a [`WorkflowId`] matching `^[a-z][a-z0-9_-]*$`.
    pub fn new(raw: impl Into<String>) -> Result<Self, InvalidWorkflowIdError> {
        let s = raw.into();
        if Self::is_valid(&s) {
            Ok(Self(s))
        } else {
            Err(InvalidWorkflowIdError(s))
        }
    }

    /// Returns the default `feature_delivery` workflow identifier.
    pub fn feature_delivery() -> Self {
        Self(DEFAULT_WORKFLOW.to_string())
    }

    pub fn security_review() -> Self {
        Self(crate::topology::SECURITY_REVIEW_WORKFLOW.into())
    }

    /// Returns `true` if `s` matches `^[a-z][a-z0-9_-]*$`.
    pub fn is_valid(s: &str) -> bool {
        let mut bytes = s.bytes();
        let Some(first) = bytes.next() else {
            return false;
        };
        if !first.is_ascii_lowercase() {
            return false;
        }
        bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl Default for WorkflowId {
    fn default() -> Self {
        Self::feature_delivery()
    }
}

impl From<WorkflowId> for String {
    fn from(id: WorkflowId) -> Self {
        id.0
    }
}

impl TryFrom<String> for WorkflowId {
    type Error = InvalidWorkflowIdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for WorkflowId {
    type Error = InvalidWorkflowIdError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl FromStr for WorkflowId {
    type Err = InvalidWorkflowIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl AsRef<str> for WorkflowId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for WorkflowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialEq<str> for WorkflowId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for WorkflowId {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// Serde helper deserializing an optional/nullable `workflow` field with fallback to
/// [`WorkflowId::feature_delivery`] while still validating non-null strings.
pub fn deserialize_workflow_or_default<'de, D>(deserializer: D) -> Result<WorkflowId, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<WorkflowId>::deserialize(deserializer)?.unwrap_or_default())
}

// ---------- Canonical ADR 0003 metric names ----------

pub const METRIC_ISSUE_LEAD_TIME_MS: &str = "fabrica.issue.lead_time_ms";
pub const METRIC_ISSUE_CYCLE_TIME_MS: &str = "fabrica.issue.cycle_time_ms";
pub const METRIC_REVIEW_QUEUE_WAIT_MS: &str = "fabrica.review.queue_wait_ms";
pub const METRIC_STAGE_DURATION_MS: &str = "fabrica.stage.duration_ms";
pub const METRIC_COMMAND_DURATION_MS: &str = "fabrica.command.duration_ms";
pub const METRIC_CI_CHECK_DURATION_MS: &str = "fabrica.ci.check.duration_ms";
pub const METRIC_CI_WAIT_MS: &str = "fabrica.ci.wait_ms";
pub const METRIC_LOCK_WAIT_MS: &str = "fabrica.lock.wait_ms";
pub const METRIC_LOCK_HOLD_MS: &str = "fabrica.lock.hold_ms";
pub const METRIC_COPILOT_TOKENS: &str = "fabrica.copilot.tokens";
pub const METRIC_COPILOT_CREDITS: &str = "fabrica.copilot.credits";
pub const METRIC_REVIEW_FINDINGS_COUNT: &str = "fabrica.review.findings.count";
pub const METRIC_FEEDBACK_DISPOSITIONS_COUNT: &str = "fabrica.feedback.dispositions.count";
pub const METRIC_ESCALATION_COUNT: &str = "fabrica.escalation.count";
pub const METRIC_PR_MERGED_COUNT: &str = "fabrica.pr.merged.count";

const ZERO_TRACE_ID: &str = "00000000000000000000000000000000";
const FALLBACK_TRACE_ID: &str = "00000000000000000000000000000001";

/// Deterministic 128-bit W3C-compatible `issue_trace_id` per ADR 0003 Section 5:
/// `hex(SHA-256("fabrica:issue-trace:v1:" + lower(owner/repo) + "#" + issue_number)[0..16])`.
pub fn compute_issue_trace_id(repo: &str, issue_number: u64) -> String {
    let canonical = format!(
        "fabrica:issue-trace:v1:{}#{}",
        repo.trim().to_ascii_lowercase(),
        issue_number
    );
    let digest = Sha256::digest(canonical.as_bytes());
    let hex = encode_hex(&digest[..16]);
    if hex == ZERO_TRACE_ID {
        FALLBACK_TRACE_ID.to_string()
    } else {
        hex
    }
}

/// `UUIDv8` scoped to one GitHub delivery and event, independent of the observing run.
pub fn completion_event_id(repo: &str, pr: u64, merge_sha: &str, event: &str) -> String {
    let key = format!(
        "fabrica:delivery:{}:{pr}:{}:{event}",
        repo.to_ascii_lowercase(),
        merge_sha.to_ascii_lowercase()
    );
    let digest = Sha256::digest(key.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_custom_bytes(bytes)
        .into_uuid()
        .to_string()
}

/// Computes lowercase hex SHA-256 of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_hex(&digest)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Generates a 16-lowercase-hex W3C span ID derived from a UUID.
pub fn new_span_id_hex() -> String {
    let bytes = Uuid::new_v4().into_bytes();
    let hex = encode_hex(&bytes[..8]);
    if hex == "0000000000000000" {
        "0000000000000001".to_string()
    } else {
        hex
    }
}

/// Formats a W3C Trace Context `TRACEPARENT` header (`00-<trace_id>-<span_id>-01`).
pub fn build_traceparent(issue_trace_id: &str, span_id_hex: &str) -> String {
    format!("00-{issue_trace_id}-{span_id_hex}-01")
}

/// Correlation attributes propagated into `OTEL_RESOURCE_ATTRIBUTES` when `OTel` is enabled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OtelCorrelationContext {
    pub agent: String,
    pub repo: String,
    pub run_id: String,
    pub workflow: Option<WorkflowId>,
    pub stage: Option<StageId>,
    pub issue_number: Option<u64>,
    pub issue_trace_id: Option<String>,
    pub pr_number: Option<u64>,
}

/// Appends `fabrica.*` resource attributes to an optional existing `OTEL_RESOURCE_ATTRIBUTES` value.
pub fn build_otel_resource_attributes(
    existing: Option<&str>,
    ctx: &OtelCorrelationContext,
) -> String {
    let mut pairs: BTreeMap<String, String> = BTreeMap::new();
    if let Some(raw) = existing {
        for entry in raw.split(',') {
            let trimmed = entry.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && !k.trim().is_empty()
            {
                pairs.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
    }

    if !ctx.agent.is_empty() {
        pairs.insert("fabrica.agent".to_string(), ctx.agent.clone());
    }
    if !ctx.repo.is_empty() {
        pairs.insert("fabrica.repo".to_string(), ctx.repo.clone());
    }
    if !ctx.run_id.is_empty() {
        pairs.insert("fabrica.run_id".to_string(), ctx.run_id.clone());
    }
    if let Some(workflow) = &ctx.workflow {
        pairs.insert(
            "fabrica.workflow".to_string(),
            workflow.as_str().to_string(),
        );
    }
    if let Some(stage) = &ctx.stage {
        pairs.insert("fabrica.stage".to_string(), stage.as_str().to_string());
    }
    if let Some(issue) = ctx.issue_number {
        pairs.insert("fabrica.issue".to_string(), issue.to_string());
    }
    if let Some(trace_id) = &ctx.issue_trace_id {
        pairs.insert("fabrica.issue_trace_id".to_string(), trace_id.clone());
    }
    if let Some(pr) = ctx.pr_number {
        pairs.insert("fabrica.pr".to_string(), pr.to_string());
    }

    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

// ---------- Host profile & command classification ----------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HostProfile {
    pub os: String,
    pub arch: String,
    pub cpu_count: usize,
    pub containerized: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandCategory {
    Build,
    Test,
    Check,
}

impl CommandCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Test => "test",
            Self::Check => "check",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandSource {
    CopilotTool,
    RunnerGate,
    TestValidity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheState {
    Cold,
    Warm,
    Unknown,
}

/// Terminal `ci.run.completed` outcome. A polling timeout is a separate flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiRunOutcome {
    Passed,
    Failed,
    Cancelled,
}

impl CiRunOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

impl From<&CiChecksSummary> for CiRunOutcome {
    fn from(summary: &CiChecksSummary) -> Self {
        match summary.status {
            CiCheckStatus::Passed => Self::Passed,
            CiCheckStatus::Failed
                if !summary.failed_checks.is_empty()
                    && summary.failed_checks.iter().all(|check| {
                        check
                            .conclusion
                            .as_deref()
                            .is_some_and(|conclusion| conclusion.eq_ignore_ascii_case("cancelled"))
                    }) =>
            {
                Self::Cancelled
            }
            CiCheckStatus::Failed
            | CiCheckStatus::Pending
            | CiCheckStatus::Missing
            | CiCheckStatus::NotRequired
            | CiCheckStatus::Unavailable => Self::Failed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiBranchContext {
    Pr,
    Main,
    /// Time spent polling the default branch for PR failure attribution or recovery.
    MainBaseline,
}

impl CiBranchContext {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pr => "pr",
            Self::Main => "main",
            Self::MainBaseline => "main_baseline",
        }
    }
}

static BUILTIN_CHECK_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?:^|[\s;&|])(?:\./)?tools/check(?:\s|$)",
        r"\bcargo\s+(?:clippy|fmt)\b",
        r"\b(?:npm|pnpm|yarn)\s+(?:run\s+)?(?:lint|check|typecheck|fmt|format)\b",
        r"\b(?:eslint|prettier|markdownlint(?:-cli2)?|ruff|flake8|mypy|golangci-lint|shellcheck|tsc\s+--noEmit)\b",
    ]
    .iter()
    .map(|p| Regex::new(p).expect("valid builtin check regex"))
    .collect()
});

static BUILTIN_TEST_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"\bcargo\s+(?:test|nextest)\b",
        r"\b(?:npm|pnpm|yarn)\s+(?:run\s+)?test\b",
        r"\b(?:pytest|vitest|jest|mocha|rspec|phpunit|unittest)\b",
        r"\bgo\s+test\b",
        r"\bdotnet\s+test\b",
        r"\b(?:mvn|gradle|\./gradlew)\s+test\b",
        r"\bmake\s+test\b",
    ]
    .iter()
    .map(|p| Regex::new(p).expect("valid builtin test regex"))
    .collect()
});

static BUILTIN_BUILD_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"\bcargo\s+(?:build|check)\b",
        r"\b(?:npm|pnpm|yarn)\s+(?:run\s+)?build\b",
        r"\bgo\s+build\b",
        r"\bdotnet\s+build\b",
        r"\b(?:mvn|gradle|\./gradlew)\s+(?:compile|package|build|assemble)\b",
        r"\b(?:make|cmake|ninja|bazel\s+build|tsc)\b",
    ]
    .iter()
    .map(|p| Regex::new(p).expect("valid builtin build regex"))
    .collect()
});

static GH_CMD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[\s;&|])(?:[^\s;|&]*/)?gh(?:\s|$)").expect("valid regex"));

static ENV_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[A-Z_][A-Z0-9_]*=\S+\s+)+").expect("valid regex"));

static ABS_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:/tmp|/var/folders|/private/var/folders)/\S+").expect("valid regex")
});

/// Classifies a shell command into `check`, `test`, or `build` using repository regex
/// overrides first, followed by built-in toolchain patterns (ADR 0003 Section 5).
pub struct CommandClassifier {
    custom_check: Vec<Regex>,
    custom_test: Vec<Regex>,
    custom_build: Vec<Regex>,
}

impl CommandClassifier {
    pub fn from_config(patterns: &CommandPatternsConfig) -> Self {
        let compile = |list: &[String]| -> Vec<Regex> {
            list.iter().filter_map(|p| Regex::new(p).ok()).collect()
        };
        Self {
            custom_check: compile(&patterns.check),
            custom_test: compile(&patterns.test),
            custom_build: compile(&patterns.build),
        }
    }

    pub fn classify(&self, command: &str) -> Option<CommandCategory> {
        if self.custom_check.iter().any(|r| r.is_match(command)) {
            return Some(CommandCategory::Check);
        }
        if self.custom_test.iter().any(|r| r.is_match(command)) {
            return Some(CommandCategory::Test);
        }
        if self.custom_build.iter().any(|r| r.is_match(command)) {
            return Some(CommandCategory::Build);
        }

        if BUILTIN_CHECK_PATTERNS.iter().any(|r| r.is_match(command)) {
            return Some(CommandCategory::Check);
        }
        if BUILTIN_TEST_PATTERNS.iter().any(|r| r.is_match(command)) {
            return Some(CommandCategory::Test);
        }
        if BUILTIN_BUILD_PATTERNS.iter().any(|r| r.is_match(command)) {
            return Some(CommandCategory::Build);
        }
        None
    }
}

/// Detects whether a shell command invokes the `gh` CLI (used to emit `github.read` events).
pub fn is_gh_command(command: &str) -> bool {
    GH_CMD_RE.is_match(command)
}

/// Computes a normalized `command_fingerprint` grouping equivalent invocations across commits
/// by stripping leading env assignments, volatile temporary paths, and excess whitespace.
pub fn compute_command_fingerprint(command: &str) -> String {
    let trimmed = command.trim();
    let without_env = ENV_PREFIX_RE.replace(trimmed, "");
    let without_tmp = ABS_PATH_RE.replace_all(&without_env, "<tmp>");
    let normalized = without_tmp.split_whitespace().collect::<Vec<_>>().join(" ");
    let hash = sha256_hex(normalized.as_bytes());
    format!("cmd:{}", &hash[..16])
}

/// Truncates a command string cleanly for bounded log emission (max 256 bytes).
pub fn bound_command_for_log(command: &str, max_bytes: usize) -> String {
    let single_line = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.len() <= max_bytes {
        return single_line;
    }
    let mut end = max_bytes.saturating_sub(3);
    while end > 0 && !single_line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &single_line[..end])
}

// ---------- Copilot CLI `--usage-output-file` parser ----------

pub(crate) const NANO_AIU_PER_CREDIT: f64 = 1_000_000_000.0;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CopilotUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub ai_credits: Option<f64>,
    pub premium_requests: Option<f64>,
}

impl CopilotUsage {
    /// Decode credits from stored event fields, not the broader CLI usage-file format.
    #[must_use]
    pub fn event_credits(fields: &Map<String, Value>) -> Option<f64> {
        fields
            .get("ai_credits")
            .or_else(|| fields.get("credits"))
            .and_then(Value::as_f64)
            .filter(|credits| credits.is_finite() && *credits >= 0.0)
    }

    /// Returns `true` when no usage metric fields were extracted.
    pub const fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_read_tokens.is_none()
            && self.cache_write_tokens.is_none()
            && self.reasoning_tokens.is_none()
            && self.ai_credits.is_none()
            && self.premium_requests.is_none()
    }

    /// Parses JSON written by `copilot --usage-output-file`, supporting Copilot CLI 1.0+
    /// (`modelMetrics`, `totalNanoAiu`, `totalPremiumRequestCost`, `aiCreditsStatus`) as well
    /// as legacy flat and nested (`usage`, `totals`, `tokens`) representations.
    pub fn parse_json_str(raw: &str) -> Result<Self, serde_json::Error> {
        let value: Value = serde_json::from_str(raw)?;
        Ok(Self::from_json_value(&value))
    }

    /// Extracts usage metrics from an already-parsed JSON [`Value`] (such as `--usage-output-file`
    /// payloads or the stdout `result.usage` fallback object).
    pub fn from_json_value(value: &Value) -> Self {
        let root = value
            .get("usage")
            .or_else(|| value.get("totals"))
            .unwrap_or(value);
        let tokens = root.get("tokens").unwrap_or(root);

        let finite_f64 = |val: Option<&Value>| -> Option<f64> {
            val.and_then(Value::as_f64).filter(|v| v.is_finite())
        };
        let credits_complete = |obj: &Value| -> bool {
            obj.get("aiCreditsStatus").is_none_or(|status| {
                status
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("complete"))
            })
        };
        let nano_aiu = |obj: &Value| finite_f64(obj.get("totalNanoAiu")).filter(|v| *v >= 0.0);
        let u64_in = |obj: &Value, keys: &[&str]| -> Option<u64> {
            for &k in keys {
                if let Some(v) = obj.get(k).and_then(Value::as_u64) {
                    return Some(v);
                }
            }
            None
        };
        let u64_of = |keys: &[&str]| -> Option<u64> {
            for container in [tokens, root, value] {
                if let Some(v) = u64_in(container, keys) {
                    return Some(v);
                }
            }
            None
        };
        let f64_of = |keys: &[&str]| -> Option<f64> {
            for container in [root, tokens, value] {
                for &k in keys {
                    if let Some(v) = finite_f64(container.get(k)) {
                        return Some(v);
                    }
                }
            }
            None
        };

        // Sum per-model metrics from `modelMetrics` only (ignoring `agentMetrics` and
        // `providerModelMetrics` to avoid double-counting).
        let mut mm_input: Option<u64> = None;
        let mut mm_output: Option<u64> = None;
        let mut mm_cache_read: Option<u64> = None;
        let mut mm_cache_write: Option<u64> = None;
        let mut mm_reasoning: Option<u64> = None;
        let mut mm_nano_aiu: Option<f64> = None;
        let mut mm_premium_cost: Option<f64> = None;

        let add_token_count = |acc: &mut Option<u64>, val: Option<u64>| {
            if let Some(v) = val {
                *acc = Some(acc.map_or(v, |cur| cur.saturating_add(v)));
            }
        };
        let add_float_metric = |acc: &mut Option<f64>, val: Option<f64>| {
            if let Some(v) = val {
                *acc = Some(acc.map_or(v, |cur| cur + v));
            }
        };

        if let Some(models) = value
            .get("modelMetrics")
            .or_else(|| root.get("modelMetrics"))
            .and_then(Value::as_object)
        {
            // A missing measurement invalidates the entire sum, not the other metrics.
            mm_nano_aiu = (!models.is_empty()).then_some(0.0);
            for model in models.values() {
                if let Some(usage) = model.get("usage") {
                    add_token_count(
                        &mut mm_input,
                        u64_in(usage, &["inputTokens", "input_tokens"]),
                    );
                    add_token_count(
                        &mut mm_output,
                        u64_in(usage, &["outputTokens", "output_tokens"]),
                    );
                    add_token_count(
                        &mut mm_cache_read,
                        u64_in(usage, &["cacheReadTokens", "cache_read_tokens"]),
                    );
                    add_token_count(
                        &mut mm_cache_write,
                        u64_in(usage, &["cacheWriteTokens", "cache_write_tokens"]),
                    );
                    add_token_count(
                        &mut mm_reasoning,
                        u64_in(usage, &["reasoningTokens", "reasoning_tokens"]),
                    );
                }
                mm_nano_aiu = mm_nano_aiu
                    .zip(nano_aiu(model).filter(|_| credits_complete(model)))
                    .map(|(sum, cost)| sum + cost)
                    .filter(|sum| sum.is_finite());
                if let Some(requests) = model.get("requests") {
                    add_float_metric(&mut mm_premium_cost, finite_f64(requests.get("cost")));
                }
            }
        }

        let ai_credits = if credits_complete(value) && credits_complete(root) {
            nano_aiu(value)
                .or_else(|| nano_aiu(root))
                .or(mm_nano_aiu)
                .map(|nano| nano / NANO_AIU_PER_CREDIT)
                .or_else(|| f64_of(&["ai_credits", "aiCredits", "credits"]).filter(|v| *v >= 0.0))
        } else {
            None
        };

        let premium_requests = finite_f64(
            value
                .get("totalPremiumRequestCost")
                .or_else(|| root.get("totalPremiumRequestCost")),
        )
        .or(mm_premium_cost)
        .or_else(|| f64_of(&["premium_requests", "premiumRequests"]));

        Self {
            input_tokens: mm_input
                .or_else(|| u64_of(&["input_tokens", "inputTokens", "prompt_tokens"])),
            output_tokens: mm_output
                .or_else(|| u64_of(&["output_tokens", "outputTokens", "completion_tokens"])),
            cache_read_tokens: mm_cache_read
                .or_else(|| u64_of(&["cache_read_tokens", "cacheReadTokens"])),
            cache_write_tokens: mm_cache_write
                .or_else(|| u64_of(&["cache_write_tokens", "cacheWriteTokens"])),
            reasoning_tokens: mm_reasoning
                .or_else(|| u64_of(&["reasoning_tokens", "reasoningTokens"])),
            ai_credits,
            premium_requests,
        }
    }
}

// ---------- Structured NDJSON log records ----------

/// GitHub conversation containing the diagnostic, independent of the agent's current work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(
    tag = "target_kind",
    content = "target_number",
    rename_all = "snake_case"
)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum DiagnosticTarget {
    Issue(u64),
    Pr(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DiagnosticComment {
    #[serde(flatten)]
    pub target: DiagnosticTarget,
    #[cfg_attr(feature = "openapi", schema(value_type = u64, minimum = 1))]
    pub comment_id: NonZeroU64,
}

/// Only identifiers belong in `escalation.triggered`, not provider URLs, logs or descriptions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct EscalationCheck {
    pub check_kind: CiCheckKind,
    pub check_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_run_id: Option<u64>,
}

impl From<&CheckRunInfo> for EscalationCheck {
    fn from(check: &CheckRunInfo) -> Self {
        Self {
            check_kind: check.kind,
            check_id: check.id,
            workflow_run_id: check.run_id,
        }
    }
}

/// Shared correlation & commit-lineage context attached to log records.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorrelationContext {
    pub agent: String,
    pub repo: String,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<WorkflowId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<StageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_commit_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copilot_session_id: Option<String>,
}

/// Ingestion-ready NDJSON structured log record per ADR 0003 Section 5.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LogRecord {
    pub telemetry_schema_version: u32,
    pub event_id: String,
    pub ts: DateTime<Utc>,
    pub level: LogLevel,
    pub event: String,
    pub agent: String,
    pub repo: String,
    pub run_id: String,
    #[serde(default, deserialize_with = "deserialize_workflow_or_default")]
    pub workflow: WorkflowId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<StageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_commit_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copilot_session_id: Option<String>,
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", schema(value_type = BTreeMap<String, Object>))]
    pub fields: Map<String, Value>,
}

const ALWAYS_RESERVED_LOG_RECORD_KEYS: &[&str] = &[
    "telemetry_schema_version",
    "event_id",
    "ts",
    "level",
    "event",
    "agent",
    "repo",
    "run_id",
    "workflow",
];

impl LogRecord {
    /// One contiguous runner-owned interval, measured at the timeline's millisecond precision.
    pub fn stage_completed(
        ctx: &CorrelationContext,
        phase: &str,
        started_at: DateTime<Utc>,
        completed_at: DateTime<Utc>,
    ) -> Self {
        let started_at = started_at.min(completed_at);
        let duration_ms = completed_at.timestamp_millis() - started_at.timestamp_millis();
        let mut fields = Map::new();
        fields.insert(event_fields::PHASE.into(), phase.into());
        fields.insert(
            event_fields::STARTED_AT.into(),
            serde_json::json!(started_at),
        );
        fields.insert(
            event_fields::COMPLETED_AT.into(),
            serde_json::json!(completed_at),
        );
        fields.insert(event_fields::DURATION_MS.into(), duration_ms.into());
        Self::new(
            LogLevel::Info,
            events::STAGE_COMPLETED,
            ctx,
            completed_at,
            fields,
        )
    }

    pub fn new(
        level: LogLevel,
        event: impl Into<String>,
        ctx: &CorrelationContext,
        ts: DateTime<Utc>,
        fields: Map<String, Value>,
    ) -> Self {
        let issue_trace_id = ctx.issue_trace_id.clone().or_else(|| {
            ctx.issue_number
                .filter(|_| !ctx.repo.is_empty())
                .map(|n| compute_issue_trace_id(&ctx.repo, n))
        });

        let mut record = Self {
            telemetry_schema_version: TELEMETRY_SCHEMA_VERSION,
            event_id: Uuid::new_v4().to_string(),
            ts,
            level,
            event: event.into(),
            agent: ctx.agent.clone(),
            repo: ctx.repo.clone(),
            run_id: ctx.run_id.clone(),
            workflow: ctx.workflow.clone().unwrap_or_default(),
            stage: ctx.stage.clone(),
            issue_number: ctx.issue_number,
            issue_trace_id,
            pr_number: ctx.pr_number,
            base_sha: ctx.base_sha.clone(),
            head_sha: ctx.head_sha.clone(),
            merge_commit_sha: ctx.merge_commit_sha.clone(),
            copilot_session_id: ctx.copilot_session_id.clone(),
            fields,
        };
        record.strip_colliding_fields();
        record
    }

    /// Removes keys from `fields` that would collide with top-level `LogRecord` JSON keys
    /// serialized alongside `#[serde(flatten)]`.
    pub fn strip_colliding_fields(&mut self) {
        for key in ALWAYS_RESERVED_LOG_RECORD_KEYS {
            self.fields.remove(*key);
        }
        if self.stage.is_some() {
            self.fields.remove("stage");
        }
        if self.issue_number.is_some() {
            self.fields.remove("issue_number");
        }
        if self.issue_trace_id.is_some() {
            self.fields.remove("issue_trace_id");
        }
        if self.pr_number.is_some() {
            self.fields.remove("pr_number");
        }
        if self.base_sha.is_some() {
            self.fields.remove("base_sha");
        }
        if self.head_sha.is_some() {
            self.fields.remove("head_sha");
        }
        if self.merge_commit_sha.is_some() {
            self.fields.remove("merge_commit_sha");
        }
        if self.copilot_session_id.is_some() {
            self.fields.remove("copilot_session_id");
        }
    }

    fn has_colliding_fields(&self) -> bool {
        ALWAYS_RESERVED_LOG_RECORD_KEYS
            .iter()
            .any(|key| self.fields.contains_key(*key))
            || (self.stage.is_some() && self.fields.contains_key("stage"))
            || (self.issue_number.is_some() && self.fields.contains_key("issue_number"))
            || (self.issue_trace_id.is_some() && self.fields.contains_key("issue_trace_id"))
            || (self.pr_number.is_some() && self.fields.contains_key("pr_number"))
            || (self.base_sha.is_some() && self.fields.contains_key("base_sha"))
            || (self.head_sha.is_some() && self.fields.contains_key("head_sha"))
            || (self.merge_commit_sha.is_some() && self.fields.contains_key("merge_commit_sha"))
            || (self.copilot_session_id.is_some() && self.fields.contains_key("copilot_session_id"))
    }

    /// Serializes this record as a single redacted NDJSON line.
    pub fn to_redacted_ndjson(&self, redactor: &SecretRedactor) -> String {
        let raw = if self.has_colliding_fields() {
            let mut sanitized = self.clone();
            sanitized.strip_colliding_fields();
            serde_json::to_string(&sanitized)
        } else {
            serde_json::to_string(self)
        }
        .unwrap_or_else(|_| "{}".to_string());
        redactor.redact(&raw)
    }

    /// Formats this record as a single redacted human-readable line for interactive sessions.
    pub fn to_redacted_pretty(&self, redactor: &SecretRedactor) -> String {
        let level_str = match self.level {
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO ",
            LogLevel::Warn => "WARN ",
            LogLevel::Error => "ERROR",
        };
        let ts_str = self.ts.to_rfc3339_opts(SecondsFormat::Millis, true);
        let workflow_part = if self.workflow.as_str() == DEFAULT_WORKFLOW {
            String::new()
        } else {
            format!(" workflow={}", self.workflow.as_str())
        };
        let stage_part = self
            .stage
            .as_ref()
            .map_or_default(|s| format!(" stage={}", s.as_str()));
        let issue_part = self.issue_number.map_or_default(|n| format!(" issue=#{n}"));
        let pr_part = self.pr_number.map_or_default(|n| format!(" pr=#{n}"));
        let fields_summary = if self.fields.is_empty() {
            String::new()
        } else {
            let pairs: Vec<String> = self
                .fields
                .iter()
                .map(|(k, v)| match v {
                    Value::String(s) => format!("{k}={s}"),
                    other => format!("{k}={other}"),
                })
                .collect();
            format!(" {}", pairs.join(" "))
        };

        let raw = format!(
            "{ts_str} [{level_str}] {}{workflow_part}{stage_part}{issue_part}{pr_part}{fields_summary}",
            self.event
        );
        redactor.redact(&raw)
    }
}

/// Helper for building canonical event field maps cleanly.
pub fn fields_from_serialize<T: Serialize>(payload: &T) -> Map<String, Value> {
    match serde_json::to_value(payload) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// Canonical ADR 0003 & ADR 0007 event catalog names.
pub mod events {
    pub const SECURITY_REVIEW_STARTED: &str = "security_review.started";
    pub const SECURITY_REVIEW_SCAN_COMPLETED: &str = "security_review.scan_completed";
    pub const SECURITY_REVIEW_VERIFY_COMPLETED: &str = "security_review.verify_completed";
    pub const SECURITY_REVIEW_FINDING_FILED: &str = "security_review.finding_filed";
    pub const SECURITY_REVIEW_FINDING_DEDUPLICATED: &str = "security_review.finding_deduplicated";
    pub const SECURITY_REVIEW_FINDING_RATE_LIMITED: &str = "security_review.finding_rate_limited";
    pub const SECURITY_REVIEW_FILING_BLOCKED: &str = "security_review.filing_blocked";
    pub const SECURITY_REVIEW_WATERMARK_UPDATED: &str = "security_review.watermark_updated";
    pub const SECURITY_REVIEW_WATERMARK_RESET: &str = "security_review.watermark_reset";
    pub const SECURITY_REVIEW_SKIPPED: &str = "security_review.skipped";
    pub const SECURITY_REVIEW_COMPLETED: &str = "security_review.completed";
    pub const SECURITY_REVIEW_FAILED: &str = "security_review.failed";
    pub const DECOMPOSITION_STARTED: &str = "decomposition.started";
    pub const DECOMPOSITION_CRITIQUE_COMPLETED: &str = "decomposition.critique_completed";
    pub const DECOMPOSITION_PROPOSED: &str = "decomposition.proposed";
    pub const DECOMPOSITION_APPROVED: &str = "decomposition.approved";
    pub const DECOMPOSITION_DECLINED: &str = "decomposition.declined";
    pub const DECOMPOSITION_MATERIALIZED: &str = "decomposition.materialized";
    pub const DECOMPOSITION_SKIPPED: &str = "decomposition.skipped";
    pub const DECOMPOSITION_FAILED: &str = "decomposition.failed";
    pub const RUNNER_STARTED: &str = "runner.started";
    pub const RUNNER_HEARTBEAT: &str = "runner.heartbeat";
    pub const RUNNER_STOPPED: &str = "runner.stopped";
    pub const TELEMETRY_SHIP_DROPPED: &str = "telemetry.ship_dropped";
    pub const STAGE_TRANSITION: &str = "stage.transition";
    pub const WORKFLOW_PUSH_CHECKED: &str = "workflow_push.checked";
    pub const STAGE_COMPLETED: &str = "stage.completed";
    pub const WORK_CLAIMED: &str = "work.claimed";
    pub const WORK_CLAIM_LOST: &str = "work.claim_lost";
    pub const WORK_CLAIM_SKIPPED: &str = "work.claim_skipped";
    pub const PROMPT_RENDERED: &str = "prompt.rendered";
    pub const PROMPT_ADR_SUBSYSTEMS_UNMATCHED: &str = "prompt.adr_subsystems_unmatched";
    pub const PROMPT_TRUNCATED: &str = "prompt.truncated";
    pub const LOCK_ACQUIRED: &str = "lock.acquired";
    pub const LOCK_CONTENTION: &str = "lock.contention";
    pub const LOCK_RELEASED: &str = "lock.released";
    pub const COPILOT_INVOKED: &str = "copilot.invoked";
    pub const COPILOT_THRASHING_DETECTED: &str = "copilot.thrashing_detected";
    pub const GITHUB_READ: &str = "github.read";
    pub const COMMAND_COMPLETED: &str = "command.completed";
    pub const TEST_VALIDITY_STARTED: &str = "test_validity.started";
    pub const TEST_VALIDITY_COMPLETED: &str = "test_validity.completed";
    pub const TEST_VALIDITY_INTEGRITY_VIOLATION: &str = "test_validity.integrity_violation";
    pub const COPILOT_COMPLETED: &str = "copilot.completed";
    pub const COPILOT_USAGE_UNAVAILABLE: &str = "copilot.usage_unavailable";
    pub const STAGE_OUTPUT_FALLBACK_USED: &str = "stage.output_fallback_used";
    pub const STAGE_OUTPUT_REPAIRED: &str = "stage.output_repaired";
    pub const PR_OPENED: &str = "pr.opened";
    pub const PR_CLOSING_ISSUES_UNAVAILABLE: &str = "pr.closing_issues_unavailable";
    pub const PR_DRAFT_STATE_CHANGED: &str = "pr.draft_state_changed";
    pub const RECONCILIATION_ATTEMPT: &str = "reconciliation.attempt";
    pub const RECONCILIATION_RESULT: &str = "reconciliation.result";
    pub const PR_DRAFT_UNSUPPORTED: &str = "pr.draft_unsupported";
    pub const PR_REVIEW_REQUESTED: &str = "pr.review_requested";
    pub const PR_REVIEW_REQUEST_SKIPPED: &str = "pr.review_request_skipped";
    pub const PR_REVIEW_REQUEST_FAILED: &str = "pr.review_request_failed";
    pub const REVIEW_SUBMITTED: &str = "review.submitted";
    pub const REVIEW_SUGGESTION_REJECTED: &str = "review.suggestion_rejected";
    pub const FEEDBACK_COMPLETED: &str = "feedback.completed";
    pub const FEEDBACK_SUGGESTIONS_AUTO_APPLIED: &str = "feedback.suggestions_auto_applied";
    pub const FEEDBACK_SUGGESTIONS_FAST_PATH_FALLBACK: &str =
        "feedback.suggestions_fast_path_fallback";
    pub const CI_CHECK_COMPLETED: &str = "ci.check.completed";
    pub const CHECK_RUN_PUBLISHED: &str = "check_run.published";
    pub const CHECK_RUN_PUBLISH_FAILED: &str = "check_run.publish_failed";
    pub const CI_FAILURE_CLASSIFIED: &str = "ci.failure.classified";
    pub const CI_RUN_COMPLETED: &str = "ci.run.completed";
    pub const CI_REVIEW_WAIT: &str = "ci.review_wait";
    pub const CI_STATUSES_PERMISSION_MISSING: &str = "ci.statuses_permission_missing";
    pub const RETRY_CHECKED: &str = "retry.checked";
    pub const BUDGET_EXCEEDED: &str = "budget.exceeded";
    pub const ESCALATION_TRIGGERED: &str = "escalation.triggered";
    pub const PR_HANDOFF_HUMAN_MERGE: &str = "pr.handoff_human_merge";
    pub const PR_MERGED: &str = "pr.merged";
    pub const PR_BRANCH_CLEANUP_FAILED: &str = "pr.branch_cleanup_failed";
    pub const PR_MERGED_RECONCILED: &str = "pr.merged_reconciled";
    pub const ISSUE_COMPLETED: &str = "issue.completed";
    pub const ISSUE_COMPLETED_RECONCILED: &str = "issue.completed_reconciled";
    pub const BACKLOG_UPDATED: &str = "backlog.updated";
    pub const BACKLOG_RECONCILED: &str = "backlog.reconciled";
    pub const BACKLOG_SCHEMA_ERROR: &str = "backlog.schema_error";
    pub const BACKLOG_ROW_MALFORMED: &str = "backlog.row_malformed";
    pub const BACKLOG_PREREQUISITE_ANOMALY: &str = "backlog.prerequisite_anomaly";
    pub const BACKLOG_CAPABILITY_UNAVAILABLE: &str = "backlog.capability_unavailable";
    pub const BACKLOG_PROJECT_SCAN_TRUNCATED: &str = "backlog.project_scan_truncated";
    pub const BACKLOG_CONFLICT_RETRYING: &str = "backlog.conflict_retrying";
    pub const BACKLOG_CONFLICT_ABORTED: &str = "backlog.conflict_aborted";
    pub const BACKLOG_NOT_OWNED: &str = "backlog.not_owned";
    pub const BACKLOG_VERIFICATION_FAILED: &str = "backlog.verification_failed";
    pub const LOCK_STALE_DELETED: &str = "lock.stale_deleted";
    pub const LOCK_OWNERSHIP_LOST: &str = "lock.ownership_lost";
    pub const LOCK_ACQUIRE_EXHAUSTED: &str = "lock.acquire_exhausted";
    pub const MARKER_REJECTED: &str = "marker.rejected";
    pub const WORKTREE_REAPED: &str = "worktree.reaped";
}

/// Maximum distinct `marker.rejected` deduplication keys retained in a single poll cycle
/// to bound memory and enforce log-flood resistance on adversarial threads (ADR 0016 Section 4).
pub const MAX_MARKER_REJECTION_DEDUP_KEYS: usize = 4096;

/// Per-poll-cycle deduplicator for ADR 0016 `marker.rejected` NDJSON warning events, keyed by
/// `(entity_type, entity_number, comment_id, marker_kind, reason_code)`.
#[derive(Debug, Clone)]
pub struct MarkerRejectionDeduplicator {
    seen: BTreeSet<MarkerRejectionDedupKey>,
    max_keys: usize,
}

impl Default for MarkerRejectionDeduplicator {
    fn default() -> Self {
        Self::new()
    }
}

impl MarkerRejectionDeduplicator {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            seen: BTreeSet::new(),
            max_keys: MAX_MARKER_REJECTION_DEDUP_KEYS,
        }
    }

    #[must_use]
    pub const fn with_max_keys(max_keys: usize) -> Self {
        Self {
            seen: BTreeSet::new(),
            max_keys,
        }
    }

    /// Returns `true` if this rejection key has not been emitted yet in the current poll cycle
    /// (and the bounded key ceiling has not been reached), recording it so duplicates are
    /// suppressed until [`Self::clear`] is called.
    pub fn record_if_new(&mut self, event: &MarkerRejectedEvent) -> bool {
        let key = event.dedup_key();
        if self.seen.contains(&key) {
            return false;
        }
        if self.seen.len() >= self.max_keys {
            return false;
        }
        self.seen.insert(key)
    }

    /// Resets the deduplication window at the start of a new poll cycle.
    pub fn clear(&mut self) {
        self.seen.clear();
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

/// Builds a redacted ADR 0016 `marker.rejected` warning [`LogRecord`] carrying all required
/// structured fields (`marker_kind`, `trust_tier`, `surface`, `entity_type`, `entity_number`,
/// `comment_id`, `actor`, `reason_code`, `details`).
#[must_use]
pub fn build_marker_rejected_record(
    corr: &CorrelationContext,
    ts: DateTime<Utc>,
    event: &MarkerRejectedEvent,
    redactor: &SecretRedactor,
) -> LogRecord {
    let fields = fields_from_serialize(event);
    let record = LogRecord::new(LogLevel::Warn, events::MARKER_REJECTED, corr, ts, fields);
    redact_log_record(&record, redactor)
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecompositionSkip {
    Disabled,
    MaxDepthExceeded,
    PreviouslyDeclined,
    AlreadyProposed,
    MaxProposalsReached,
    AlreadyAtomic,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecompositionFailure {
    SchemaInvalid,
    CycleDetected,
    CritiqueRejected,
    CritiqueUnconverged,
    CreditExceeded,
    Timeout,
    BacklogError,
    IdempotencyMarkerUntrusted,
}

/// ADR 0011 payloads. The parent issue and trace belong to the shared envelope.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum DecompositionEvent<'a> {
    Started {
        trigger_source: TriggerSource,
        delivery_surface: DeliverySurface,
        depth: u32,
        model: &'a str,
    },
    CritiqueCompleted {
        proposal_id: &'a str,
        round: u32,
        critique_model: &'a str,
        verdict: CritiqueVerdict,
        blocking_findings: usize,
        non_blocking_findings: usize,
        duration_ms: u64,
    },
    Proposed {
        proposal_id: &'a str,
        trigger_source: TriggerSource,
        delivery_surface: DeliverySurface,
        child_count: usize,
        open_decision_count: usize,
        parent_disposition: ParentDisposition,
        duration_ms: u64,
    },
    Approved {
        proposal_id: &'a str,
        approver: &'a str,
        decision_overrides: &'a BTreeMap<String, String>,
    },
    Declined {
        proposal_id: &'a str,
        decliner: &'a str,
        issue_hash: &'a str,
        adr_hash: &'a str,
    },
    Materialized {
        proposal_id: &'a str,
        child_issues: &'a [u64],
        rewritten_downstream_issues: &'a [u64],
        parent_disposition: ParentDisposition,
        duration_ms: u64,
    },
    Skipped {
        trigger_source: TriggerSource,
        reason_code: DecompositionSkip,
    },
    Failed {
        trigger_source: TriggerSource,
        reason_code: DecompositionFailure,
        details: &'a str,
    },
}

impl DecompositionEvent<'_> {
    #[must_use]
    pub fn record(
        &self,
        corr: &CorrelationContext,
        parent: u64,
        ts: DateTime<Utc>,
        redactor: &SecretRedactor,
    ) -> LogRecord {
        let event = match self {
            Self::Started { .. } => events::DECOMPOSITION_STARTED,
            Self::CritiqueCompleted { .. } => events::DECOMPOSITION_CRITIQUE_COMPLETED,
            Self::Proposed { .. } => events::DECOMPOSITION_PROPOSED,
            Self::Approved { .. } => events::DECOMPOSITION_APPROVED,
            Self::Declined { .. } => events::DECOMPOSITION_DECLINED,
            Self::Materialized { .. } => events::DECOMPOSITION_MATERIALIZED,
            Self::Skipped { .. } => events::DECOMPOSITION_SKIPPED,
            Self::Failed { .. } => events::DECOMPOSITION_FAILED,
        };
        let level = if matches!(self, Self::Failed { .. }) {
            LogLevel::Warn
        } else {
            LogLevel::Info
        };
        let ctx = CorrelationContext {
            issue_number: Some(parent),
            issue_trace_id: Some(compute_issue_trace_id(&corr.repo, parent)),
            ..corr.clone()
        };
        redact_log_record(
            &LogRecord::new(level, event, &ctx, ts, fields_from_serialize(self)),
            redactor,
        )
    }
}

/// Canonical field names shared between telemetry event producers (`fabrica-agent`,
/// `fabrica-copilot`) and timeline/analytics consumers (`fabrica-core`).
pub mod event_fields {
    pub const DURATION_MS: &str = "duration_ms";
    pub const LOCAL_BUILD_MS: &str = "local_build_ms";
    pub const LOCAL_TEST_MS: &str = "local_test_ms";
    pub const LOCAL_CHECK_MS: &str = "local_check_ms";
    pub const COPILOT_LLM_MS: &str = "copilot_llm_ms";
    pub const WAIT_MS: &str = "wait_ms";
    pub const QUEUE_WAIT_MS: &str = "queue_wait_ms";
    pub const VERDICT: &str = "verdict";
    pub const SOURCE: &str = "source";
    pub const PHASE: &str = "phase";
    pub const STARTED_AT: &str = "started_at";
    pub const COMPLETED_AT: &str = "completed_at";
    pub const CI_STARTED_AT: &str = "ci_started_at";
    pub const CI_COMPLETED_AT: &str = "ci_completed_at";
    pub const HEAD_SHA: &str = "head_sha";
}

/// Returns `true` if `event` is one of the ADR 0007 milestone events preserved
/// ahead of non-milestone events when the runner telemetry ring buffer overflows.
pub fn is_milestone_event(event: &str) -> bool {
    matches!(
        event,
        events::WORK_CLAIMED
            | events::PR_OPENED
            | events::REVIEW_SUBMITTED
            | events::PR_HANDOFF_HUMAN_MERGE
            | events::PR_MERGED
            | events::PR_MERGED_RECONCILED
            | events::ISSUE_COMPLETED
            | events::ISSUE_COMPLETED_RECONCILED
            | events::ESCALATION_TRIGGERED
    )
}

/// Maximum UTF-8 byte length for `runner.heartbeat` `last_error` summaries per ADR 0007.
pub const MAX_HEARTBEAT_ERROR_BYTES: usize = 256;

/// Truncates a heartbeat error summary cleanly to at most [`MAX_HEARTBEAT_ERROR_BYTES`] bytes.
pub fn truncate_error_for_heartbeat(raw: &str) -> String {
    let single_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.len() <= MAX_HEARTBEAT_ERROR_BYTES {
        return single_line;
    }
    let mut end = MAX_HEARTBEAT_ERROR_BYTES.saturating_sub(3);
    while end > 0 && !single_line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &single_line[..end])
}

/// Live runner state reported in `runner.heartbeat` events (ADR 0007 Section 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerState {
    Idle,
    Active,
    Draining,
}

impl RunnerState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Active => "active",
            Self::Draining => "draining",
        }
    }
}

/// Structured payload for `runner.heartbeat` events (ADR 0007 Section 2, ADR 0018 Section 3.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerHeartbeatFields {
    pub state: RunnerState,
    pub runner_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<RunnerRevision>,
    pub host_profile: HostProfile,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage_started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub active_issue_count: u32,
    pub polling_interval_seconds: u64,
    pub heartbeat_interval_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active_backlog_items: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Reason a runner process exited, recorded in `runner.stopped` events (ADR 0007 Section 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerStopReason {
    Signal,
    CompletedOnce,
    FatalError,
}

/// Structured payload for `runner.stopped` events (ADR 0007 Section 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerStoppedFields {
    pub reason: RunnerStopReason,
    pub exit_code: i32,
    pub uptime_ms: u64,
}

/// Native GitHub work-graph capability reported in `backlog.capability_unavailable` events
/// (ADR 0019 Section 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BacklogCapability {
    SubIssues,
    BlockedBy,
    IssueTypes,
    ProjectV2,
}

impl BacklogCapability {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SubIssues => "sub_issues",
            Self::BlockedBy => "blocked_by",
            Self::IssueTypes => "issue_types",
            Self::ProjectV2 => "project_v2",
        }
    }
}

/// GitHub repository owner type reported in `backlog.capability_unavailable` events
/// (ADR 0019 Section 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RepoOwnerType {
    User,
    Organization,
}

impl RepoOwnerType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "User",
            Self::Organization => "Organization",
        }
    }
}

/// Structured payload for `backlog.capability_unavailable` (`warn`) events (ADR 0019 Section 6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BacklogCapabilityUnavailableFields {
    pub capability: BacklogCapability,
    pub repo_owner_type: RepoOwnerType,
    pub fallback: String,
    pub details: String,
}

impl BacklogCapabilityUnavailableFields {
    pub fn into_fields_map(self) -> Map<String, Value> {
        let mut fields = Map::new();
        fields.insert(
            "capability".to_string(),
            Value::String(self.capability.as_str().to_string()),
        );
        fields.insert(
            "repo_owner_type".to_string(),
            Value::String(self.repo_owner_type.as_str().to_string()),
        );
        fields.insert("fallback".to_string(), Value::String(self.fallback));
        fields.insert("details".to_string(), Value::String(self.details));
        fields
    }
}

/// Structured payload for `backlog.project_scan_truncated` (`warn`) events (ADR 0019 Section 6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BacklogProjectScanTruncatedFields {
    pub project_number: u64,
    pub scanned_items: usize,
    pub max_items: u32,
}

impl BacklogProjectScanTruncatedFields {
    pub fn into_fields_map(self) -> Map<String, Value> {
        let mut fields = Map::new();
        fields.insert(
            "project_number".to_string(),
            Value::from(self.project_number),
        );
        fields.insert("scanned_items".to_string(), Value::from(self.scanned_items));
        fields.insert("max_items".to_string(), Value::from(self.max_items));
        fields
    }
}

/// Optional source attribution on `backlog.prerequisite_anomaly` events (ADR 0019 Section 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrerequisiteAnomalySource {
    Table,
    NativeBlockedBy,
}

impl PrerequisiteAnomalySource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::NativeBlockedBy => "native_blocked_by",
        }
    }
}

/// Structured payload for `backlog.prerequisite_anomaly` (`warn`) events
/// (ADR 0004 & ADR 0019 Section 6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BacklogPrerequisiteAnomalyFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backlog_issue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_number: Option<u64>,
    pub prerequisite_ref: String,
    pub reason_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_path: Option<Vec<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PrerequisiteAnomalySource>,
}

/// Mutable live state snapshot shared between `fabrica-agent` and the heartbeat reporter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerLiveSnapshot {
    pub state: RunnerState,
    pub workflow: Option<WorkflowId>,
    pub stage: Option<StageId>,
    pub stage_started_at: Option<DateTime<Utc>>,
    pub issue_number: Option<u64>,
    pub issue_trace_id: Option<String>,
    pub pr_number: Option<u64>,
    pub model: Option<String>,
    pub active_issue_count: u32,
    pub last_error: Option<String>,
}

impl Default for RunnerLiveSnapshot {
    fn default() -> Self {
        Self {
            state: RunnerState::Idle,
            workflow: None,
            stage: None,
            stage_started_at: None,
            issue_number: None,
            issue_trace_id: None,
            pr_number: None,
            model: None,
            active_issue_count: 0,
            last_error: None,
        }
    }
}

/// Runtime runner configuration fields reported on `runner.heartbeat` events that can
/// change without a process restart when `.fabrica/config.yml` is reloaded from `origin/<default>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartbeatRuntimeConfig {
    pub polling_interval_seconds: u64,
    pub max_active_backlog_items: Option<u32>,
}

/// Outbound port allowing `fabrica-agent` to publish live stage/liveness transitions
/// and refreshed runtime configuration to `fabrica-observability`'s heartbeat reporter
/// without crate coupling.
pub trait HeartbeatStatePort: Send + Sync {
    fn observe_update(&self, _sha: &str, _restart_pending: bool) {}
    fn update(&self, snapshot: RunnerLiveSnapshot);
    fn set_last_error(&self, error: Option<String>);
    fn update_runtime_config(&self, config: HeartbeatRuntimeConfig);
    fn snapshot(&self) -> RunnerLiveSnapshot;
}

/// No-op heartbeat state port for unit tests or unwired callers.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopHeartbeatStatePort;

impl HeartbeatStatePort for NoopHeartbeatStatePort {
    fn update(&self, _snapshot: RunnerLiveSnapshot) {}
    fn set_last_error(&self, _error: Option<String>) {}
    fn update_runtime_config(&self, _config: HeartbeatRuntimeConfig) {}
    fn snapshot(&self) -> RunnerLiveSnapshot {
        RunnerLiveSnapshot::default()
    }
}

/// Scrub strings in structured diagnostics without rewriting serialized JSON syntax or numbers.
pub fn redact_json_value(value: &Value, redactor: &SecretRedactor) -> Value {
    match value {
        Value::String(s) => Value::String(redactor.redact(s)),
        Value::Array(arr) => {
            Value::Array(arr.iter().map(|v| redact_json_value(v, redactor)).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (redactor.redact(k), redact_json_value(v, redactor)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Returns a cloned [`LogRecord`] with all string fields and nested JSON values scrubbed
/// through [`SecretRedactor`], preserving valid structured JSON for HTTP batch shipping.
pub fn redact_log_record(record: &LogRecord, redactor: &SecretRedactor) -> LogRecord {
    let mut redacted = LogRecord {
        telemetry_schema_version: record.telemetry_schema_version,
        event_id: record.event_id.clone(),
        ts: record.ts,
        level: record.level,
        event: redactor.redact(&record.event),
        agent: redactor.redact(&record.agent),
        repo: redactor.redact(&record.repo),
        run_id: redactor.redact(&record.run_id),
        workflow: record.workflow.clone(),
        stage: record.stage.clone(),
        issue_number: record.issue_number,
        issue_trace_id: record.issue_trace_id.as_deref().map(|s| redactor.redact(s)),
        pr_number: record.pr_number,
        base_sha: record.base_sha.as_deref().map(|s| redactor.redact(s)),
        head_sha: record.head_sha.as_deref().map(|s| redactor.redact(s)),
        merge_commit_sha: record
            .merge_commit_sha
            .as_deref()
            .map(|s| redactor.redact(s)),
        copilot_session_id: record
            .copilot_session_id
            .as_deref()
            .map(|s| redactor.redact(s)),
        fields: record
            .fields
            .iter()
            .map(|(k, v)| (redactor.redact(k), redact_json_value(v, redactor)))
            .collect(),
    };
    redacted.strip_colliding_fields();
    redacted
}

/// Returns a cloned [`MetricRecord`] with all string names and label keys/values scrubbed
/// through [`SecretRedactor`].
pub fn redact_metric_record(metric: &MetricRecord, redactor: &SecretRedactor) -> MetricRecord {
    MetricRecord {
        telemetry_schema_version: metric.telemetry_schema_version,
        event_id: metric.event_id.clone(),
        ts: metric.ts,
        name: redactor.redact(&metric.name),
        kind: metric.kind,
        value: metric.value,
        labels: metric
            .labels
            .iter()
            .map(|(k, v)| (redactor.redact(k), redactor.redact(v)))
            .collect(),
    }
}

// ---------- Metrics records & port traits ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum MetricKind {
    Counter,
    Histogram,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MetricRecord {
    pub telemetry_schema_version: u32,
    pub event_id: String,
    pub ts: DateTime<Utc>,
    pub name: String,
    pub kind: MetricKind,
    pub value: f64,
    pub labels: BTreeMap<String, String>,
}

impl MetricRecord {
    pub fn counter(
        name: impl Into<String>,
        value: f64,
        labels: BTreeMap<String, String>,
        ts: DateTime<Utc>,
    ) -> Self {
        Self {
            telemetry_schema_version: TELEMETRY_SCHEMA_VERSION,
            event_id: Uuid::new_v4().to_string(),
            ts,
            name: name.into(),
            kind: MetricKind::Counter,
            value,
            labels,
        }
    }

    pub fn histogram(
        name: impl Into<String>,
        value: f64,
        labels: BTreeMap<String, String>,
        ts: DateTime<Utc>,
    ) -> Self {
        Self {
            telemetry_schema_version: TELEMETRY_SCHEMA_VERSION,
            event_id: Uuid::new_v4().to_string(),
            ts,
            name: name.into(),
            kind: MetricKind::Histogram,
            value,
            labels,
        }
    }
}

/// Outbound port for emitting structured log records (implemented by `fabrica-observability`).
pub trait TelemetrySink: Send + Sync {
    fn emit(&self, record: LogRecord);
}

/// Outbound port for recording canonical `fabrica.*` metrics (implemented by `fabrica-observability`).
pub trait MetricsSinkPort: Send + Sync {
    fn record(&self, metric: MetricRecord);
}

/// No-op sink for unit tests or disabled telemetry.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopTelemetrySink;

impl TelemetrySink for NoopTelemetrySink {
    fn emit(&self, _record: LogRecord) {}
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoopMetricsSinkPort;

impl MetricsSinkPort for NoopMetricsSinkPort {
    fn record(&self, _metric: MetricRecord) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::SecretString;
    use crate::stage::Stage;

    #[test]
    fn decomposition_events_preserve_parent_trace_and_redact_failure_details() {
        let ctx = CorrelationContext {
            repo: "example/project".into(),
            agent: "planner".into(),
            run_id: "run".into(),
            ..Default::default()
        };
        let mut redactor = SecretRedactor::new();
        redactor.register_str("private-diagnostic");
        let event = DecompositionEvent::Materialized {
            proposal_id: "dec-42-1234abcd",
            child_issues: &[51, 52],
            rewritten_downstream_issues: &[55],
            parent_disposition: ParentDisposition::ReplaceWithChildren,
            duration_ms: 120,
        };
        let record = event.record(&ctx, 42, DateTime::UNIX_EPOCH, &redactor);
        let wire: Value = serde_json::from_str(&record.to_redacted_ndjson(&redactor)).unwrap();
        assert_eq!(wire["event"], "decomposition.materialized");
        assert_eq!(
            wire["issue_trace_id"],
            compute_issue_trace_id(&ctx.repo, 42)
        );
        assert_eq!(wire["issue_number"], 42);
        assert_eq!(wire["child_issues"], serde_json::json!([51, 52]));
        assert_eq!(wire["parent_disposition"], "replace_with_children");
        let failed = DecompositionEvent::Failed {
            trigger_source: TriggerSource::Stage2TooComplex,
            reason_code: DecompositionFailure::SchemaInvalid,
            details: "private-diagnostic",
        }
        .record(&ctx, 42, DateTime::UNIX_EPOCH, &redactor);
        assert_eq!(failed.level, LogLevel::Warn);
        assert_eq!(failed.fields["trigger_source"], "stage2_too_complex");
        assert_eq!(failed.fields["reason_code"], "schema_invalid");
        assert!(
            !failed.fields["details"]
                .to_string()
                .contains("private-diagnostic")
        );
    }
    #[test]
    fn completion_identity_is_scoped_to_repository_pr_revision_and_event() {
        let sha = "a".repeat(40);
        let id = completion_event_id("org/repo", 42, &sha, events::PR_MERGED);
        assert_eq!(
            id,
            completion_event_id("Org/Repo", 42, &sha, events::PR_MERGED)
        );
        assert_ne!(
            id,
            completion_event_id("org/other", 42, &sha, events::PR_MERGED)
        );
        assert_ne!(
            id,
            completion_event_id("org/repo", 43, &sha, events::PR_MERGED)
        );
        assert_ne!(
            id,
            completion_event_id("org/repo", 42, &"b".repeat(40), events::PR_MERGED)
        );
        assert_ne!(
            id,
            completion_event_id("org/repo", 42, &sha, events::ISSUE_COMPLETED)
        );
    }

    #[test]
    fn issue_trace_id_is_deterministic_case_insensitive_and_32_hex() {
        let a = compute_issue_trace_id("TimFPark/Fabrica", 10);
        let b = compute_issue_trace_id("timfpark/fabrica", 10);
        let c = compute_issue_trace_id("timfpark/fabrica", 11);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_ne!(a, ZERO_TRACE_ID);
    }

    #[test]
    fn otel_resource_attributes_and_traceparent_merge_cleanly() {
        let ctx = OtelCorrelationContext {
            agent: "agent-a".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-1".to_string(),
            workflow: Some(WorkflowId::new("security-review").unwrap()),
            stage: Some(StageId::from(Stage::Review)),
            issue_number: Some(10),
            issue_trace_id: Some("4d8f2a1c9b7e3051a6c4e2d8f0193b7a".to_string()),
            pr_number: Some(25),
        };
        let merged = build_otel_resource_attributes(Some("service.name=fabrica,env=dev"), &ctx);
        assert!(merged.contains("service.name=fabrica"));
        assert!(merged.contains("fabrica.agent=agent-a"));
        assert!(merged.contains("fabrica.workflow=security-review"));
        assert!(merged.contains("fabrica.stage=review"));
        assert!(merged.contains("fabrica.issue=10"));
        assert!(merged.contains("fabrica.pr=25"));

        let tp = build_traceparent("4d8f2a1c9b7e3051a6c4e2d8f0193b7a", "0123456789abcdef");
        assert_eq!(
            tp,
            "00-4d8f2a1c9b7e3051a6c4e2d8f0193b7a-0123456789abcdef-01"
        );
    }

    #[test]
    fn workflow_id_validates_format_and_defaults_to_feature_delivery() {
        assert_eq!(WorkflowId::default().as_str(), DEFAULT_WORKFLOW);
        for valid in [
            "feature_delivery",
            "security-review",
            "signal_synthesis",
            "soak-v2",
            "a",
        ] {
            let wf = WorkflowId::new(valid).expect("valid workflow id");
            assert_eq!(wf.as_str(), valid);
            let json = serde_json::to_string(&wf).unwrap();
            let parsed: WorkflowId = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, wf);
        }
        for invalid in [
            "",
            "FeatureDelivery",
            "1workflow",
            "_leading",
            "-leading",
            "with space",
            "dot.name",
        ] {
            assert!(
                WorkflowId::new(invalid).is_err(),
                "expected '{invalid}' to be rejected"
            );
            let json = serde_json::to_string(invalid).unwrap();
            assert!(serde_json::from_str::<WorkflowId>(&json).is_err());
        }
    }

    #[test]
    fn log_record_deserializes_legacy_payload_without_workflow_and_custom_stages() {
        let legacy_json = r#"{
            "telemetry_schema_version": 1,
            "event_id": "evt-legacy-1",
            "ts": "2026-12-12T12:00:00Z",
            "level": "info",
            "event": "copilot.completed",
            "agent": "octo-agent-alejandro[bot]",
            "repo": "octo/demo",
            "run_id": "run-1",
            "stage": "implementation"
        }"#;
        let legacy: LogRecord = serde_json::from_str(legacy_json).expect("legacy log record");
        assert_eq!(legacy.workflow, WorkflowId::feature_delivery());
        assert_eq!(legacy.stage, Some(StageId::from(Stage::Implementation)));

        let custom_json = r#"{
            "telemetry_schema_version": 1,
            "event_id": "evt-custom-1",
            "ts": "2026-12-12T12:05:00Z",
            "level": "info",
            "event": "copilot.completed",
            "agent": "octo-agent-alejandro[bot]",
            "repo": "octo/demo",
            "run_id": "run-2",
            "workflow": "security-review",
            "stage": "security_scan"
        }"#;
        let custom: LogRecord = serde_json::from_str(custom_json).expect("custom log record");
        assert_eq!(custom.workflow.as_str(), "security-review");
        assert_eq!(
            custom.stage.as_ref().map(StageId::as_str),
            Some("security_scan")
        );

        let null_workflow_json = r#"{
            "telemetry_schema_version": 1,
            "event_id": "evt-null-wf",
            "ts": "2026-12-12T12:06:00Z",
            "level": "info",
            "event": "runner.started",
            "agent": "octo-agent-alejandro[bot]",
            "repo": "octo/demo",
            "run_id": "run-3",
            "workflow": null
        }"#;
        let null_wf: LogRecord = serde_json::from_str(null_workflow_json).expect("null workflow");
        assert_eq!(null_wf.workflow, WorkflowId::feature_delivery());
    }

    #[test]
    fn command_classifier_supports_builtins_and_custom_patterns() {
        let cfg = CommandPatternsConfig {
            build: vec![r"\bmy-custom-build\b".to_string()],
            test: vec![],
            check: vec![],
        };
        let classifier = CommandClassifier::from_config(&cfg);
        assert_eq!(
            classifier.classify("./tools/check"),
            Some(CommandCategory::Check)
        );
        assert_eq!(
            classifier.classify("cargo clippy --workspace"),
            Some(CommandCategory::Check)
        );
        assert_eq!(
            classifier.classify("cargo test -p fabrica-core"),
            Some(CommandCategory::Test)
        );
        assert_eq!(
            classifier.classify("cargo build --release"),
            Some(CommandCategory::Build)
        );
        assert_eq!(
            classifier.classify("my-custom-build --fast"),
            Some(CommandCategory::Build)
        );
        assert_eq!(classifier.classify("echo hello"), None);
        assert!(is_gh_command("gh pr view 42 --json title"));
        assert!(!is_gh_command("echo gh_not_a_cmd"));
    }

    #[test]
    fn command_fingerprint_normalizes_env_and_temp_paths() {
        let a = compute_command_fingerprint(
            "RUST_LOG=debug cargo test --manifest-path /tmp/abc123/Cargo.toml",
        );
        let b = compute_command_fingerprint("cargo   test --manifest-path /tmp/xyz999/Cargo.toml");
        assert_eq!(a, b);
    }

    #[test]
    fn log_record_redacts_secrets_and_includes_mandatory_base_fields() {
        let mut redactor = SecretRedactor::new();
        redactor.register(&SecretString::new("super-secret-token-123"));
        let ctx = CorrelationContext {
            agent: "adam".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-123".to_string(),
            stage: Some(StageId::from(Stage::Readiness)),
            issue_number: Some(10),
            ..Default::default()
        };
        let mut fields = Map::new();
        fields.insert(
            "detail".to_string(),
            Value::String("leaked super-secret-token-123 and ghp_abcdefghijklmnop".to_string()),
        );
        let ts = DateTime::parse_from_rfc3339("2026-12-10T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let record = LogRecord::new(LogLevel::Info, events::COPILOT_INVOKED, &ctx, ts, fields);
        let ndjson = record.to_redacted_ndjson(&redactor);
        assert!(!ndjson.contains("super-secret-token-123"));
        assert!(!ndjson.contains("ghp_"));
        assert!(ndjson.contains("\"telemetry_schema_version\":1"));
        assert!(ndjson.contains("\"issue_trace_id\":"));
    }

    #[test]
    fn parses_copilot_usage_flat_and_nested_json() {
        let flat = r#"{"input_tokens":100,"output_tokens":50,"cache_read_tokens":20,"ai_credits":1.5,"premium_requests":1}"#;
        let parsed = CopilotUsage::parse_json_str(flat).unwrap();
        assert_eq!(parsed.input_tokens, Some(100));
        assert_eq!(parsed.output_tokens, Some(50));
        assert_eq!(parsed.cache_read_tokens, Some(20));
        assert_eq!(parsed.ai_credits, Some(1.5));
        assert_eq!(parsed.premium_requests, Some(1.0));
        assert!(!parsed.is_empty());

        let nested = r#"{"usage":{"tokens":{"inputTokens":200,"outputTokens":80},"aiCredits":2.25,"premiumRequests":0.5}}"#;
        let parsed2 = CopilotUsage::parse_json_str(nested).unwrap();
        assert_eq!(parsed2.input_tokens, Some(200));
        assert_eq!(parsed2.output_tokens, Some(80));
        assert_eq!(parsed2.ai_credits, Some(2.25));
        assert_eq!(parsed2.premium_requests, Some(0.5));
    }

    #[test]
    fn parses_copilot_cli_1_0_usage_json_without_double_counting() {
        let fixture = r#"{
            "totalPremiumRequestCost": 1,
            "totalUserRequests": 1,
            "totalNanoAiu": 4677850000,
            "aiCreditsStatus": "complete",
            "tokenDetails": {
                "input": { "tokenCount": 3 },
                "cache_read": { "tokenCount": 0 },
                "cache_write": { "tokenCount": 18689 },
                "output": { "tokenCount": 5 }
            },
            "totalApiDurationMs": 1675,
            "sessionStartTime": "2026-12-13T22:41:39.084Z",
            "codeChanges": {
                "linesAdded": 0,
                "linesRemoved": 0,
                "filesModifiedCount": 0,
                "filesModified": []
            },
            "modelMetrics": {
                "gpt-6.1-sol": {
                    "requests": { "count": 1, "cost": 1 },
                    "usage": {
                        "inputTokens": 18692,
                        "outputTokens": 5,
                        "cacheReadTokens": 0,
                        "cacheWriteTokens": 18689,
                        "reasoningTokens": 0
                    },
                    "cacheExpiresAt": "2026-12-13T23:11:42.003Z",
                    "totalNanoAiu": 4677850000,
                    "aiCreditsStatus": "complete"
                }
            },
            "agentMetrics": {
                "main": {
                    "totalApiDurationMs": 1675,
                    "totalNanoAiu": 4677850000,
                    "modelMetrics": {
                        "gpt-6.1-sol": {
                            "requests": { "count": 1, "cost": 1 },
                            "usage": {
                                "inputTokens": 18692,
                                "outputTokens": 5,
                                "cacheReadTokens": 0,
                                "cacheWriteTokens": 18689,
                                "reasoningTokens": 0
                            },
                            "totalNanoAiu": 4677850000
                        }
                    }
                }
            },
            "providerModelMetrics": [
                {
                    "provider": { "id": "copilot", "label": "GitHub Copilot", "kind": "copilot" },
                    "modelId": "gpt-6.1-sol",
                    "metrics": {
                        "requests": { "count": 1, "cost": 1 },
                        "usage": {
                            "inputTokens": 18692,
                            "outputTokens": 5,
                            "cacheReadTokens": 0,
                            "cacheWriteTokens": 18689,
                            "reasoningTokens": 0
                        },
                        "totalNanoAiu": 4677850000,
                        "aiCreditsStatus": "complete"
                    }
                }
            ],
            "currentModel": "gpt-6.1-sol",
            "lastCallInputTokens": 18692,
            "lastCallOutputTokens": 5
        }"#;

        let parsed = CopilotUsage::parse_json_str(fixture).unwrap();
        assert_eq!(parsed.input_tokens, Some(18_692));
        assert_eq!(parsed.output_tokens, Some(5));
        assert_eq!(parsed.cache_read_tokens, Some(0));
        assert_eq!(parsed.cache_write_tokens, Some(18_689));
        assert_eq!(parsed.reasoning_tokens, Some(0));
        assert!((parsed.ai_credits.unwrap() - 4.677_85).abs() < 1e-9);
        assert_eq!(parsed.premium_requests, Some(1.0));
        assert!(!parsed.is_empty());
    }

    #[test]
    fn parses_multi_model_fallback_fractional_costs_unavailable_credits_and_empty_json() {
        // Sums across multiple models in modelMetrics when top-level totals are omitted.
        let multi_model = r#"{
            "modelMetrics": {
                "gpt-6.1-sol": {
                    "requests": { "count": 1, "cost": 1.0 },
                    "usage": {
                        "inputTokens": 10000,
                        "outputTokens": 500,
                        "cacheReadTokens": 4000,
                        "cacheWriteTokens": 6000,
                        "reasoningTokens": 120
                    },
                    "totalNanoAiu": 3000000000,
                    "aiCreditsStatus": "complete"
                },
                "claude-haiku-4.5": {
                    "requests": { "count": 1, "cost": 0.33 },
                    "usage": {
                        "inputTokens": 2000,
                        "outputTokens": 150,
                        "cacheReadTokens": 500,
                        "cacheWriteTokens": 1500,
                        "reasoningTokens": 30
                    },
                    "totalNanoAiu": 500000000,
                    "aiCreditsStatus": "complete"
                }
            }
        }"#;
        let parsed = CopilotUsage::parse_json_str(multi_model).unwrap();
        assert_eq!(parsed.input_tokens, Some(12_000));
        assert_eq!(parsed.output_tokens, Some(650));
        assert_eq!(parsed.cache_read_tokens, Some(4_500));
        assert_eq!(parsed.cache_write_tokens, Some(7_500));
        assert_eq!(parsed.reasoning_tokens, Some(150));
        assert!((parsed.ai_credits.unwrap() - 3.5).abs() < 1e-9);
        assert!((parsed.premium_requests.unwrap() - 1.33).abs() < 1e-9);

        // aiCreditsStatus == "unavailable" omits ai_credits while preserving other fields.
        let unavailable = r#"{
            "totalPremiumRequestCost": 0,
            "totalNanoAiu": 0,
            "aiCreditsStatus": "unavailable",
            "modelMetrics": {
                "gpt-6.1-sol": {
                    "requests": { "count": 1, "cost": 0 },
                    "usage": { "inputTokens": 500, "outputTokens": 25 },
                    "totalNanoAiu": 0,
                    "aiCreditsStatus": "unavailable"
                }
            }
        }"#;
        let parsed_unavail = CopilotUsage::parse_json_str(unavailable).unwrap();
        assert_eq!(parsed_unavail.ai_credits, None);
        assert_eq!(parsed_unavail.premium_requests, Some(0.0));
        assert_eq!(parsed_unavail.input_tokens, Some(500));
        assert_eq!(parsed_unavail.output_tokens, Some(25));
        assert!(!parsed_unavail.is_empty());

        // Unknown / empty JSON yields an empty CopilotUsage.
        let empty = CopilotUsage::parse_json_str(r#"{"unexpected":true}"#).unwrap();
        assert!(empty.is_empty());
        assert!(CopilotUsage::parse_json_str("not-json").is_err());
    }

    #[test]
    fn incomplete_model_credits_do_not_hide_other_usage() {
        use serde_json::json;

        for mut model in [
            json!({"totalNanoAiu": 0, "aiCreditsStatus": "unavailable"}),
            json!({"totalNanoAiu": 1, "aiCreditsStatus": "partial"}),
            json!({}),
            json!({"totalNanoAiu": "invalid"}),
            json!({"totalNanoAiu": -1}),
        ] {
            model["usage"] = json!({"inputTokens": 7});
            model["requests"] = json!({"cost": 0.5});
            let mut payload = json!({"modelMetrics": {
                "first": {"totalNanoAiu": 4_000_000_000_u64, "usage": {"inputTokens": 3}},
                "second": model
            }});
            let parsed = CopilotUsage::from_json_value(&payload);
            assert_eq!(parsed.ai_credits, None, "{payload}");
            assert_eq!(parsed.input_tokens, Some(10));
            assert_eq!(parsed.premium_requests, Some(0.5));

            payload["aiCreditsStatus"] = json!("complete");
            payload["totalNanoAiu"] = json!(5_000_000_000_u64);
            assert_eq!(
                CopilotUsage::from_json_value(&payload).ai_credits,
                Some(5.0)
            );
        }
    }

    #[test]
    fn model_credits_distinguish_measured_zero_from_unknown() {
        use serde_json::json;

        let mut payload = json!({"usage": {"modelMetrics": {}}});
        assert_eq!(CopilotUsage::from_json_value(&payload).ai_credits, None);
        payload["usage"]["modelMetrics"]["second"] = json!({"totalNanoAiu": 0});
        assert_eq!(
            CopilotUsage::from_json_value(&payload).ai_credits,
            Some(0.0)
        );
        payload["usage"]["modelMetrics"]["first"] = json!({});
        assert_eq!(CopilotUsage::from_json_value(&payload).ai_credits, None);
        payload["usage"]["aiCredits"] = json!(0);
        assert_eq!(
            CopilotUsage::from_json_value(&payload).ai_credits,
            Some(0.0)
        );
    }

    fn log_record_timestamp() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-12T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn log_record_new_strips_colliding_reserved_keys_and_round_trips() {
        use crate::telemetry_api::IngestEventsRequest;
        use serde_json::json;

        let ctx = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-dup-1".to_string(),
            workflow: Some(WorkflowId::feature_delivery()),
            stage: Some(StageId::from(Stage::Review)),
            issue_number: Some(233),
            issue_trace_id: None,
            pr_number: Some(42),
            base_sha: Some("1111111111111111111111111111111111111111".to_string()),
            head_sha: Some("2222222222222222222222222222222222222222".to_string()),
            merge_commit_sha: Some("3333333333333333333333333333333333333333".to_string()),
            copilot_session_id: Some("sess-123".to_string()),
        };

        let mut fields = Map::new();
        // Always-serialized reserved keys
        fields.insert("telemetry_schema_version".to_string(), json!(999));
        fields.insert("event_id".to_string(), json!("fake-id"));
        fields.insert("ts".to_string(), json!("2020-01-01T00:00:00Z"));
        fields.insert("level".to_string(), json!("error"));
        fields.insert("event".to_string(), json!("other.event"));
        fields.insert("agent".to_string(), json!("wrong-agent"));
        fields.insert("repo".to_string(), json!("wrong/repo"));
        fields.insert("run_id".to_string(), json!("wrong-run"));
        fields.insert("workflow".to_string(), json!("other-workflow"));
        // Optional reserved keys (all Some on ctx)
        fields.insert("stage".to_string(), json!("implementation"));
        fields.insert("issue_number".to_string(), json!(999));
        fields.insert("issue_trace_id".to_string(), json!("deadbeef"));
        fields.insert("pr_number".to_string(), json!(999));
        fields.insert("base_sha".to_string(), json!("dup-base"));
        fields.insert("head_sha".to_string(), json!("dup-head"));
        fields.insert("merge_commit_sha".to_string(), json!("dup-merge"));
        fields.insert("copilot_session_id".to_string(), json!("dup-sess"));
        // Non-colliding payload key must be preserved
        fields.insert("verdict".to_string(), json!("approve"));

        let record = LogRecord::new(
            LogLevel::Info,
            events::REVIEW_SUBMITTED,
            &ctx,
            log_record_timestamp(),
            fields,
        );
        assert_eq!(record.fields.len(), 1);
        assert_eq!(record.fields.get("verdict"), Some(&json!("approve")));

        let raw = serde_json::to_string(&record).expect("serialize LogRecord");
        let parsed: LogRecord =
            serde_json::from_str(&raw).expect("LogRecord must round-trip without duplicate keys");
        assert_eq!(parsed.ts, log_record_timestamp());
        assert_eq!(parsed, record);

        let batch = IngestEventsRequest {
            events: vec![record],
        };
        let batch_json = serde_json::to_string(&batch).expect("serialize IngestEventsRequest");
        let parsed_batch: IngestEventsRequest =
            serde_json::from_str(&batch_json).expect("IngestEventsRequest must deserialize");
        assert_eq!(parsed_batch.events.len(), 1);
    }

    #[test]
    fn log_record_preserves_optional_field_in_map_when_top_level_is_none() {
        use serde_json::json;

        let ctx = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-none-1".to_string(),
            ..Default::default()
        };
        let mut fields = Map::new();
        fields.insert("issue_number".to_string(), json!(77));
        fields.insert("agent".to_string(), json!("should-be-stripped"));

        let record = LogRecord::new(
            LogLevel::Info,
            events::BACKLOG_UPDATED,
            &ctx,
            log_record_timestamp(),
            fields,
        );
        assert!(!record.fields.contains_key("agent"));
        assert_eq!(record.fields.get("issue_number"), Some(&json!(77)));

        let raw = serde_json::to_string(&record).expect("serialize");
        let parsed: LogRecord =
            serde_json::from_str(&raw).expect("round-trip without duplicate keys");
        assert_eq!(parsed.issue_number, Some(77));
    }

    #[test]
    fn redact_log_record_and_ndjson_enforce_duplicate_free_invariant() {
        use crate::telemetry_api::IngestEventsRequest;
        use serde_json::json;

        let mut raw_fields = Map::new();
        raw_fields.insert("head_sha".to_string(), json!("dup-head"));
        raw_fields.insert("event".to_string(), json!("dup-event"));
        raw_fields.insert("detail".to_string(), json!("ok"));

        // Direct struct literal bypassing LogRecord::new
        let dirty = LogRecord {
            telemetry_schema_version: TELEMETRY_SCHEMA_VERSION,
            event_id: Uuid::new_v4().to_string(),
            ts: log_record_timestamp(),
            level: LogLevel::Info,
            event: events::REVIEW_SUBMITTED.to_string(),
            agent: "octo-agent-beatriz[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-dirty".to_string(),
            workflow: WorkflowId::feature_delivery(),
            stage: Some(StageId::from(Stage::Review)),
            issue_number: Some(233),
            issue_trace_id: None,
            pr_number: Some(50),
            base_sha: None,
            head_sha: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            merge_commit_sha: None,
            copilot_session_id: None,
            fields: raw_fields,
        };

        let redactor = SecretRedactor::new();
        let cleaned = redact_log_record(&dirty, &redactor);
        assert!(!cleaned.fields.contains_key("head_sha"));
        assert!(!cleaned.fields.contains_key("event"));
        assert_eq!(cleaned.fields.get("detail"), Some(&json!("ok")));

        let batch = IngestEventsRequest {
            events: vec![cleaned],
        };
        let batch_json = serde_json::to_string(&batch).unwrap();
        let _: IngestEventsRequest = serde_json::from_str(&batch_json).unwrap();

        let ndjson = dirty.to_redacted_ndjson(&redactor);
        let parsed: LogRecord = serde_json::from_str(&ndjson).unwrap();
        assert_eq!(parsed.ts, dirty.ts);
    }

    #[test]
    fn runner_heartbeat_fields_round_trips_and_defaults_optional_conwip_cap() {
        let with_cap = RunnerHeartbeatFields {
            state: RunnerState::Active,
            runner_version: "0.3.0".to_string(),
            revision: None,
            host_profile: HostProfile {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                cpu_count: 4,
                containerized: true,
            },
            stage_started_at: None,
            model: None,
            active_issue_count: 1,
            polling_interval_seconds: 60,
            heartbeat_interval_seconds: 30,
            max_active_backlog_items: Some(5),
            last_error: None,
        };
        let encoded = serde_json::to_value(&with_cap).expect("serialize with cap");
        assert_eq!(encoded["max_active_backlog_items"], 5);
        let decoded: RunnerHeartbeatFields =
            serde_json::from_value(encoded).expect("deserialize with cap");
        assert_eq!(decoded, with_cap);

        let without_cap = RunnerHeartbeatFields {
            max_active_backlog_items: None,
            ..with_cap
        };
        let encoded_none = serde_json::to_value(&without_cap).expect("serialize without cap");
        assert!(encoded_none.get("max_active_backlog_items").is_none());
        let decoded_legacy: RunnerHeartbeatFields =
            serde_json::from_value(encoded_none).expect("deserialize legacy heartbeat without cap");
        assert_eq!(decoded_legacy.max_active_backlog_items, None);
    }

    #[test]
    fn adr_0019_backlog_telemetry_fields_round_trip() {
        assert_eq!(
            events::BACKLOG_CAPABILITY_UNAVAILABLE,
            "backlog.capability_unavailable"
        );
        assert_eq!(
            events::BACKLOG_PROJECT_SCAN_TRUNCATED,
            "backlog.project_scan_truncated"
        );

        let cap = BacklogCapabilityUnavailableFields {
            capability: BacklogCapability::IssueTypes,
            repo_owner_type: RepoOwnerType::User,
            fallback: "labels".to_string(),
            details: "GitHub Issue Types require an organization repository".to_string(),
        };
        let cap_val = serde_json::to_value(&cap).unwrap();
        assert_eq!(cap_val["capability"], "issue_types");
        assert_eq!(cap_val["repo_owner_type"], "User");
        assert_eq!(
            serde_json::from_value::<BacklogCapabilityUnavailableFields>(cap_val).unwrap(),
            cap
        );
        let cap_map = cap.clone().into_fields_map();
        assert_eq!(
            serde_json::from_value::<BacklogCapabilityUnavailableFields>(Value::Object(cap_map))
                .unwrap(),
            cap
        );

        let trunc = BacklogProjectScanTruncatedFields {
            project_number: 9,
            scanned_items: 250,
            max_items: 250,
        };
        let trunc_map = trunc.clone().into_fields_map();
        assert_eq!(
            serde_json::from_value::<BacklogProjectScanTruncatedFields>(Value::Object(trunc_map))
                .unwrap(),
            trunc
        );

        let anomaly_native = BacklogPrerequisiteAnomalyFields {
            backlog_issue: Some(1),
            project_number: None,
            prerequisite_ref: "#42".to_string(),
            reason_code: "closed_not_planned".to_string(),
            cycle_path: None,
            source: Some(PrerequisiteAnomalySource::NativeBlockedBy),
        };
        let anomaly_val = serde_json::to_value(&anomaly_native).unwrap();
        assert!(anomaly_val.get("project_number").is_none());
        assert_eq!(anomaly_val[event_fields::SOURCE], "native_blocked_by");
        assert_eq!(
            serde_json::from_value::<BacklogPrerequisiteAnomalyFields>(anomaly_val).unwrap(),
            anomaly_native
        );

        // Legacy prerequisite_anomaly payload without `source` still deserializes cleanly.
        let legacy_val = serde_json::json!({
            "backlog_issue": 1,
            "prerequisite_ref": "#7",
            "reason_code": "missing_issue"
        });
        let legacy: BacklogPrerequisiteAnomalyFields = serde_json::from_value(legacy_val).unwrap();
        assert_eq!(legacy.source, None);
    }

    #[test]
    fn prerequisite_anomaly_preserves_project_and_legacy_payloads() {
        for payload in [
            serde_json::json!({
                "project_number": 9, "prerequisite_ref": "#42",
                "reason_code": "closed_duplicate", "source": "native_blocked_by"
            }),
            serde_json::json!({"prerequisite_ref": "#7", "reason_code": "missing_issue"}),
        ] {
            let anomaly: BacklogPrerequisiteAnomalyFields =
                serde_json::from_value(payload.clone()).unwrap();
            assert_eq!(serde_json::to_value(anomaly).unwrap(), payload);
        }
    }

    #[test]
    fn marker_rejection_deduplicator_and_redacted_record_enforce_adr0016_contract() {
        use crate::marker::{
            MarkerEntityType, MarkerRejectedEvent, MarkerRejectionReason, MarkerSurface, TrustTier,
        };

        let secret = "ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD";
        let mut redactor = SecretRedactor::new();
        redactor.register(&crate::secret::SecretString::new(secret));

        let ev = MarkerRejectedEvent {
            marker_kind: "review-claim".to_string(),
            trust_tier: TrustTier::RunnerState,
            surface: MarkerSurface::PrComment,
            entity_type: MarkerEntityType::Pr,
            entity_number: Some(42),
            comment_id: Some("999".to_string()),
            actor: "outsider-bot[bot]".to_string(),
            reason_code: MarkerRejectionReason::UntrustedAuthor,
            details: format!("rejected marker with leaked token {secret}"),
        };

        let mut dedup = MarkerRejectionDeduplicator::with_max_keys(2);
        assert!(dedup.record_if_new(&ev));
        assert!(
            !dedup.record_if_new(&ev),
            "same key must deduplicate within poll cycle"
        );

        let mut ev_diff_reason = ev.clone();
        ev_diff_reason.reason_code = MarkerRejectionReason::DuplicateKey;
        assert!(dedup.record_if_new(&ev_diff_reason));

        // Bounded ceiling suppresses additional distinct keys within the same poll cycle.
        let mut ev_over_cap = ev.clone();
        ev_over_cap.comment_id = Some("1000".to_string());
        assert!(!dedup.record_if_new(&ev_over_cap));
        assert_eq!(dedup.len(), 2);

        // Resetting for the next poll cycle allows emission again.
        dedup.clear();
        assert!(dedup.is_empty());
        assert!(dedup.record_if_new(&ev));

        let corr = CorrelationContext {
            agent: "octo-agent-carlos[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-429".to_string(),
            pr_number: Some(42),
            ..Default::default()
        };
        let ts = DateTime::parse_from_rfc3339("2026-12-15T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let record = build_marker_rejected_record(&corr, ts, &ev, &redactor);
        assert_eq!(record.level, LogLevel::Warn);
        assert_eq!(record.event, events::MARKER_REJECTED);
        assert_eq!(record.fields["marker_kind"], "review-claim");
        assert_eq!(record.fields["trust_tier"], "runner_state");
        assert_eq!(record.fields["surface"], "pr_comment");
        assert_eq!(record.fields["entity_type"], "pr");
        assert_eq!(record.fields["entity_number"], 42);
        assert_eq!(record.fields["comment_id"], "999");
        assert_eq!(record.fields["actor"], "outsider-bot[bot]");
        assert_eq!(record.fields["reason_code"], "untrusted_author");
        let details = record.fields["details"].as_str().unwrap();
        assert!(!details.contains(secret));
        assert!(details.contains("[REDACTED]"));
    }
}
