use crate::SUPPORTED_CONFIG_VERSION;
pub use crate::backlog::DependencySource;
use crate::backlog::is_valid_github_login;
use crate::convergence::CiCheckKind;
use crate::marker::TrustedActorPolicy;
use crate::stage::{ReasoningStage, Stage};
use globset::Glob;
use regex::Regex;
use semver::Version;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

mod security_review;
pub use security_review::{
    DisclosureMode, RepositoryVisibility, SecurityReviewConfig, SecurityReviewSchedule,
    SecurityScopeMode, SecuritySeverity,
};

/// Distinguishes an omitted YAML key from an explicit `null` or concrete value.
#[derive(Debug, Default)]
enum Nullable<T> {
    #[default]
    Missing,
    Null,
    Value(T),
}

impl<T> Nullable<T> {
    fn apply_to(self, target: &mut Option<T>) {
        match self {
            Self::Missing => {}
            Self::Null => *target = None,
            Self::Value(v) => *target = Some(v),
        }
    }

    fn apply_with<F>(self, target: &mut Option<T>, map: F)
    where
        F: FnOnce(T) -> Option<T>,
    {
        match self {
            Self::Missing => {}
            Self::Null => *target = None,
            Self::Value(v) => *target = map(v),
        }
    }
}

fn deserialize_nullable<'de, D, T>(deserializer: D) -> Result<Nullable<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(match Option::<T>::deserialize(deserializer)? {
        Some(v) => Nullable::Value(v),
        None => Nullable::Null,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ReasoningEffort {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReasoningEffort {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::Xhigh),
            "max" => Ok(Self::Max),
            other => Err(ConfigError::InvalidValue {
                field: "reasoning_effort".to_string(),
                message: format!(
                    "unsupported reasoning effort '{other}' (expected one of: none, minimal, low, medium, high, xhigh, max)"
                ),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextTier {
    Default,
    LongContext,
}

impl ContextTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::LongContext => "long_context",
        }
    }
}

impl fmt::Display for ContextTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ContextTier {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "default" => Ok(Self::Default),
            "long_context" => Ok(Self::LongContext),
            other => Err(ConfigError::InvalidValue {
                field: "context_tier".to_string(),
                message: format!(
                    "unsupported context tier '{other}' (expected one of: default, long_context)"
                ),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMode {
    #[default]
    Direct,
    AutoMerge,
    MergeQueue,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchUpdatePolicy {
    #[default]
    Local,
    ServerFirst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeStrategy {
    Squash,
    Merge,
    Rebase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Json,
    Pretty,
}

impl FromStr for LogFormat {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "json" => Ok(Self::Json),
            "pretty" => Ok(Self::Pretty),
            other => Err(ConfigError::InvalidValue {
                field: "observability.log_format".to_string(),
                message: format!("unsupported log format '{other}' (expected 'json' or 'pretty')"),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CopilotLogLevel {
    None,
    Error,
    Warning,
    Info,
    Debug,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MetricsSink {
    None,
    Jsonl,
    Otlp,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerConfig {
    pub min_version: Option<Version>,
}

/// Trusted agent policy (ADRs 0016 and 0039).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsConfig {
    /// Automated pool logins for cross-agent markers, review routing and exclusion from
    /// human-only actions. Normalized to lowercase ASCII without leading `@` and deduplicated.
    #[serde(default)]
    pub trusted_logins: Vec<String>,
    /// Repository issues that require publishing an Actions workflow edit.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub workflow_edit_issues: BTreeSet<u64>,
}

pub const DEFAULT_PROJECT_V2_MAX_ITEMS: u32 = 250;
pub const MAX_PROJECT_V2_MAX_ITEMS: u32 = 1000;

/// Configured human-visible backlog backend (`backlog.backend`, ADR 0019 Section 5 & Section 6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BacklogBackend {
    #[default]
    Issue,
    ProjectV2,
}

impl BacklogBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::ProjectV2 => "project_v2",
        }
    }
}

impl fmt::Display for BacklogBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BacklogBackend {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "issue" => Ok(Self::Issue),
            "project_v2" => Ok(Self::ProjectV2),
            other => Err(ConfigError::InvalidValue {
                field: "backlog.backend".to_string(),
                message: format!(
                    "unsupported backlog backend '{other}' (expected one of: issue, project_v2)"
                ),
            }),
        }
    }
}

/// Completion action applied to a GitHub Projects v2 item in Stage 6 (`backlog.project_v2.on_complete`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectV2CompleteAction {
    #[default]
    Archive,
    Remove,
    SetStatus,
}

impl ProjectV2CompleteAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Remove => "remove",
            Self::SetStatus => "set_status",
        }
    }
}

impl fmt::Display for ProjectV2CompleteAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProjectV2CompleteAction {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "archive" => Ok(Self::Archive),
            "remove" => Ok(Self::Remove),
            "set_status" => Ok(Self::SetStatus),
            other => Err(ConfigError::InvalidValue {
                field: "backlog.project_v2.on_complete".to_string(),
                message: format!(
                    "unsupported on_complete action '{other}' (expected one of: archive, remove, set_status)"
                ),
            }),
        }
    }
}

fn default_project_v2_owner_field() -> String {
    "Owner".to_string()
}

fn default_project_v2_outcome_field() -> String {
    "Outcome".to_string()
}

#[allow(clippy::unnecessary_wraps)]
fn default_project_v2_subsystems_field() -> Option<String> {
    Some("Subsystems".to_string())
}

const fn default_project_v2_max_items() -> u32 {
    DEFAULT_PROJECT_V2_MAX_ITEMS
}

const fn default_true() -> bool {
    true
}

/// Optional GitHub Projects v2 backlog configuration (`backlog.project_v2`, ADR 0019 Section 5 & Section 6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectV2BacklogConfig {
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub number: Option<u64>,
    #[serde(default = "default_project_v2_owner_field")]
    pub owner_field: String,
    #[serde(default = "default_project_v2_outcome_field")]
    pub outcome_field: String,
    #[serde(default = "default_project_v2_subsystems_field")]
    pub subsystems_field: Option<String>,
    #[serde(default)]
    pub status_field: Option<String>,
    #[serde(default)]
    pub eligible_statuses: Vec<String>,
    #[serde(default)]
    pub in_progress_status: Option<String>,
    #[serde(default)]
    pub done_status: Option<String>,
    #[serde(default)]
    pub on_complete: ProjectV2CompleteAction,
    #[serde(default = "default_project_v2_max_items")]
    pub max_items: u32,
}

impl Default for ProjectV2BacklogConfig {
    fn default() -> Self {
        Self {
            owner: None,
            number: None,
            owner_field: default_project_v2_owner_field(),
            outcome_field: default_project_v2_outcome_field(),
            subsystems_field: default_project_v2_subsystems_field(),
            status_field: None,
            eligible_statuses: Vec::new(),
            in_progress_status: None,
            done_status: None,
            on_complete: ProjectV2CompleteAction::Archive,
            max_items: DEFAULT_PROJECT_V2_MAX_ITEMS,
        }
    }
}

/// Optional organization GitHub Issue Types write mapping (`backlog.issue_types`, ADR 0019 Section 4 & Section 6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueTypesConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub inherit_on_decompose: bool,
    #[serde(default)]
    pub followup_map: BTreeMap<String, String>,
}

impl Default for IssueTypesConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            inherit_on_decompose: true,
            followup_map: BTreeMap::new(),
        }
    }
}

/// Requested Tier 3 priority policy (ADR 0035).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BacklogConflictPolicy {
    #[default]
    Off,
    Prefer,
}

/// Backend-aware policy shared by selection and the in-lock recheck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveConflictPolicy {
    Off,
    Prefer { max_deferral_age: chrono::TimeDelta },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BacklogConfig {
    #[serde(default)]
    pub backend: BacklogBackend,
    #[serde(default)]
    pub dependency_source: DependencySource,
    #[serde(default)]
    pub conflict_policy: BacklogConflictPolicy,
    pub max_deferral_age_seconds: Option<u64>,
    pub label: String,
    pub issue: Option<u64>,
    #[serde(default)]
    pub project_v2: ProjectV2BacklogConfig,
    #[serde(default)]
    pub issue_types: IssueTypesConfig,
}

impl Default for BacklogConfig {
    fn default() -> Self {
        Self {
            backend: BacklogBackend::Issue,
            dependency_source: DependencySource::Merged,
            conflict_policy: BacklogConflictPolicy::Off,
            max_deferral_age_seconds: None,
            label: "fabrica:backlog".to_string(),
            issue: None,
            project_v2: ProjectV2BacklogConfig::default(),
            issue_types: IssueTypesConfig::default(),
        }
    }
}

impl BacklogConfig {
    pub fn effective_conflict_policy(&self) -> Result<EffectiveConflictPolicy, ConfigError> {
        if self.conflict_policy == BacklogConflictPolicy::Off {
            return Ok(EffectiveConflictPolicy::Off);
        }
        // Validate the opt-in even if this backend cannot honor it.
        let max_deferral_age = self
            .max_deferral_age_seconds
            .filter(|&seconds| seconds > 0)
            .and_then(|seconds| i64::try_from(seconds).ok())
            .and_then(chrono::TimeDelta::try_seconds)
            .ok_or_else(|| ConfigError::InvalidValue {
                field: "backlog.max_deferral_age_seconds".into(),
                message: format!(
                    "backlog.conflict_policy 'prefer' requires whole seconds between 1 and {}",
                    chrono::TimeDelta::MAX.num_seconds()
                ),
            })?;
        Ok(match self.backend {
            BacklogBackend::Issue => EffectiveConflictPolicy::Prefer { max_deferral_age },
            BacklogBackend::ProjectV2 => EffectiveConflictPolicy::Off,
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecompositionMode {
    #[default]
    Off,
    Manual,
    Auto,
}

impl FromStr for DecompositionMode {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "off" => Ok(Self::Off),
            "manual" => Ok(Self::Manual),
            "auto" => Ok(Self::Auto),
            _ => Err("expected off, manual or auto"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DecompositionConfig {
    pub mode: DecompositionMode,
    pub min_children: usize,
    pub max_children: usize,
    pub max_depth: u32,
    pub require_critique: bool,
    pub max_critique_rounds: u32,
    pub max_proposals_per_issue: u32,
    pub max_credits: Option<f64>,
    pub native_sub_issues: bool,
}

impl Default for DecompositionConfig {
    fn default() -> Self {
        Self {
            mode: DecompositionMode::Off,
            min_children: 2,
            max_children: 5,
            max_depth: 1,
            require_critique: true,
            max_critique_rounds: 1,
            max_proposals_per_issue: 2,
            max_credits: None,
            native_sub_issues: true,
        }
    }
}

impl DecompositionConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        for (field, valid, message) in [
            ("min_children", self.min_children >= 2, "must be at least 2"),
            (
                "max_children",
                (self.min_children..=8).contains(&self.max_children),
                "must be between min_children and 8",
            ),
            (
                "max_depth",
                (1..=2).contains(&self.max_depth),
                "must be 1 or 2",
            ),
            (
                "max_critique_rounds",
                self.max_critique_rounds <= 2,
                "must be at most 2",
            ),
        ] {
            if !valid {
                return Err(ConfigError::InvalidValue {
                    field: format!("decomposition.{field}"),
                    message: message.into(),
                });
            }
        }
        require_positive_u32(
            "decomposition.max_proposals_per_issue",
            self.max_proposals_per_issue,
        )?;
        if let Some(limit) = self.max_credits {
            require_positive_f64("decomposition.max_credits", limit)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelsConfig {
    pub default: String,
    pub readiness: Option<String>,
    pub implementation: Option<String>,
    pub review: Option<String>,
    pub feedback: Option<String>,
    pub ci_fix: Option<String>,
    pub conflict_resolution: Option<String>,
    pub followup: Option<String>,
    pub decomposition: Option<String>,
    pub decomposition_critique: Option<String>,
    pub security_scan: Option<String>,
    pub security_verify: Option<String>,
}

impl Default for ModelsConfig {
    fn default() -> Self {
        Self {
            default: "gpt-6.3-astra".to_string(),
            readiness: None,
            implementation: None,
            review: Some("gemini-4-neon".to_string()),
            feedback: None,
            ci_fix: None,
            conflict_resolution: None,
            followup: None,
            decomposition: None,
            decomposition_critique: None,
            security_scan: None,
            security_verify: None,
        }
    }
}

impl ModelsConfig {
    pub fn security_scan_model(&self) -> &str {
        self.security_scan.as_deref().unwrap_or(&self.default)
    }

    pub fn security_verify_model(&self) -> &str {
        self.security_verify
            .as_deref()
            .unwrap_or_else(|| self.resolve(Stage::Review))
    }

    fn override_all(&mut self, model: &str) {
        model.clone_into(&mut self.default);
        self.security_scan = None;
        self.security_verify = None;
        for stage in ReasoningStage::all() {
            self.set_stage_override(stage, None);
        }
    }

    pub fn stage_override(&self, stage: impl Into<ReasoningStage>) -> Option<&str> {
        match stage.into() {
            ReasoningStage::Decomposition => self.decomposition.as_deref(),
            ReasoningStage::DecompositionCritique => self.decomposition_critique.as_deref(),
            ReasoningStage::Delivery(stage) => match stage {
                Stage::Readiness => self.readiness.as_deref(),
                Stage::Implementation => self.implementation.as_deref(),
                Stage::Review => self.review.as_deref(),
                Stage::Feedback => self.feedback.as_deref(),
                Stage::CiFix => self.ci_fix.as_deref(),
                Stage::ConflictResolution => self.conflict_resolution.as_deref(),
                Stage::Followup => self.followup.as_deref(),
            },
        }
    }

    pub fn set_stage_override(&mut self, stage: impl Into<ReasoningStage>, model: Option<String>) {
        match stage.into() {
            ReasoningStage::Decomposition => self.decomposition = model,
            ReasoningStage::DecompositionCritique => self.decomposition_critique = model,
            ReasoningStage::Delivery(stage) => match stage {
                Stage::Readiness => self.readiness = model,
                Stage::Implementation => self.implementation = model,
                Stage::Review => self.review = model,
                Stage::Feedback => self.feedback = model,
                Stage::CiFix => self.ci_fix = model,
                Stage::ConflictResolution => self.conflict_resolution = model,
                Stage::Followup => self.followup = model,
            },
        }
    }

    pub fn resolve(&self, stage: impl Into<ReasoningStage>) -> &str {
        let stage = stage.into();
        let fallback = if stage == ReasoningStage::DecompositionCritique {
            self.review.as_deref().unwrap_or(&self.default)
        } else {
            &self.default
        };
        self.stage_override(stage).unwrap_or(fallback)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningEffortConfig {
    pub default: Option<ReasoningEffort>,
    pub readiness: Option<ReasoningEffort>,
    pub implementation: Option<ReasoningEffort>,
    pub review: Option<ReasoningEffort>,
    pub feedback: Option<ReasoningEffort>,
    pub ci_fix: Option<ReasoningEffort>,
    pub conflict_resolution: Option<ReasoningEffort>,
    pub followup: Option<ReasoningEffort>,
    pub decomposition: Option<ReasoningEffort>,
    pub decomposition_critique: Option<ReasoningEffort>,
    pub security_scan: Option<ReasoningEffort>,
    pub security_verify: Option<ReasoningEffort>,
}

impl ReasoningEffortConfig {
    pub fn stage_override(&self, stage: impl Into<ReasoningStage>) -> Option<ReasoningEffort> {
        match stage.into() {
            ReasoningStage::Decomposition => self.decomposition,
            ReasoningStage::DecompositionCritique => self.decomposition_critique,
            ReasoningStage::Delivery(stage) => match stage {
                Stage::Readiness => self.readiness,
                Stage::Implementation => self.implementation,
                Stage::Review => self.review,
                Stage::Feedback => self.feedback,
                Stage::CiFix => self.ci_fix,
                Stage::ConflictResolution => self.conflict_resolution,
                Stage::Followup => self.followup,
            },
        }
    }

    pub fn set_stage_override(
        &mut self,
        stage: impl Into<ReasoningStage>,
        effort: Option<ReasoningEffort>,
    ) {
        match stage.into() {
            ReasoningStage::Decomposition => self.decomposition = effort,
            ReasoningStage::DecompositionCritique => self.decomposition_critique = effort,
            ReasoningStage::Delivery(stage) => match stage {
                Stage::Readiness => self.readiness = effort,
                Stage::Implementation => self.implementation = effort,
                Stage::Review => self.review = effort,
                Stage::Feedback => self.feedback = effort,
                Stage::CiFix => self.ci_fix = effort,
                Stage::ConflictResolution => self.conflict_resolution = effort,
                Stage::Followup => self.followup = effort,
            },
        }
    }

    pub fn resolve(&self, stage: impl Into<ReasoningStage>) -> Option<ReasoningEffort> {
        self.stage_override(stage).or(self.default)
    }

    pub fn has_any_configured(&self) -> bool {
        self.security_scan.is_some()
            || self.security_verify.is_some()
            || ReasoningStage::all().any(|stage| self.resolve(stage).is_some())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextTierConfig {
    pub default: Option<ContextTier>,
    pub readiness: Option<ContextTier>,
    pub implementation: Option<ContextTier>,
    pub review: Option<ContextTier>,
    pub feedback: Option<ContextTier>,
    pub ci_fix: Option<ContextTier>,
    pub conflict_resolution: Option<ContextTier>,
    pub followup: Option<ContextTier>,
}

impl ContextTierConfig {
    pub fn stage_override(&self, stage: Stage) -> Option<ContextTier> {
        match stage {
            Stage::Readiness => self.readiness,
            Stage::Implementation => self.implementation,
            Stage::Review => self.review,
            Stage::Feedback => self.feedback,
            Stage::CiFix => self.ci_fix,
            Stage::ConflictResolution => self.conflict_resolution,
            Stage::Followup => self.followup,
        }
    }

    pub fn set_stage_override(&mut self, stage: Stage, tier: Option<ContextTier>) {
        match stage {
            Stage::Readiness => self.readiness = tier,
            Stage::Implementation => self.implementation = tier,
            Stage::Review => self.review = tier,
            Stage::Feedback => self.feedback = tier,
            Stage::CiFix => self.ci_fix = tier,
            Stage::ConflictResolution => self.conflict_resolution = tier,
            Stage::Followup => self.followup = tier,
        }
    }

    pub fn resolve(&self, stage: Stage) -> Option<ContextTier> {
        self.stage_override(stage).or(self.default)
    }

    pub fn has_any_configured(&self) -> bool {
        Stage::ALL
            .iter()
            .any(|&stage| self.resolve(stage).is_some())
    }
}

const fn default_blocking_reviewer_timeout_seconds() -> u64 {
    3600
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollingConfig {
    pub interval_seconds: u64,
    pub ci_poll_interval_seconds: u64,
    pub ci_timeout_seconds: u64,
    pub review_claim_timeout_seconds: u64,
    #[serde(default = "default_blocking_reviewer_timeout_seconds")]
    pub blocking_reviewer_timeout_seconds: u64,
}

impl Default for PollingConfig {
    fn default() -> Self {
        Self {
            interval_seconds: 60,
            ci_poll_interval_seconds: 30,
            ci_timeout_seconds: 1800,
            review_claim_timeout_seconds: 2100,
            blocking_reviewer_timeout_seconds: default_blocking_reviewer_timeout_seconds(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitHubCheckRunsMode {
    Off,
    #[default]
    Auto,
    Enforce,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitHubCheckRunsConfig {
    pub mode: GitHubCheckRunsMode,
    pub annotations: bool,
    pub max_annotations: usize,
}

impl Default for GitHubCheckRunsConfig {
    fn default() -> Self {
        Self {
            mode: GitHubCheckRunsMode::Auto,
            annotations: true,
            max_annotations: 50,
        }
    }
}

impl GitHubCheckRunsConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !(1..=100).contains(&self.max_annotations) {
            return Err(ConfigError::InvalidValue {
                field: "checks.github_check_runs.max_annotations".to_string(),
                message: "must be in 1..=100".to_string(),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TestValidityMode {
    #[default]
    Off,
    Advisory,
    Enforce,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustTestSuite {
    pub id: String,
    pub package: String,
    pub test_path: String,
}

impl RustTestSuite {
    pub fn target(&self) -> &str {
        self.test_path
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .strip_suffix(".rs")
            .unwrap_or_default()
    }

    pub fn binary_id(&self) -> String {
        format!("{}::{}", self.package, self.target())
    }

    fn supported(&self) -> bool {
        let name = |s: &str| {
            !s.is_empty()
                && !s.starts_with('-')
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        };
        self.id == "rust-nextest"
            && name(&self.package)
            && name(self.target())
            && self.test_path.rsplit('/').nth(1) == Some("tests")
            && self.test_path.split('/').rev().skip(2).all(name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TestValidityConfig {
    pub mode: TestValidityMode,
    pub timeout_seconds: u64,
    pub flake_reruns: u8,
    pub suites: Vec<RustTestSuite>,
}

impl Default for TestValidityConfig {
    fn default() -> Self {
        Self {
            mode: TestValidityMode::Off,
            timeout_seconds: 300,
            flake_reruns: 1,
            suites: Vec::new(),
        }
    }
}

impl TestValidityConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |key, message: &str| ConfigError::InvalidValue {
            field: format!("checks.test_validity.{key}"),
            message: message.into(),
        };
        if self.mode == TestValidityMode::Enforce {
            return Err(invalid(
                "mode",
                "enforce is unsupported; use advisory or off",
            ));
        }
        if self.flake_reruns > 5 {
            return Err(invalid("flake_reruns", "must be in 0..=5"));
        }
        require_positive_u64("checks.test_validity.timeout_seconds", self.timeout_seconds)?;
        if !(matches!(&self.suites[..], [suite] if suite.supported())
            || self.mode == TestValidityMode::Off && self.suites.is_empty())
        {
            return Err(invalid(
                "suites",
                "only one rust-nextest suite with package and dedicated tests/<target>.rs path is supported; otherwise use off",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecksConfig {
    pub local_command: Option<String>,
    pub local_timeout_seconds: u64,
    #[serde(default = "default_true")]
    pub include_commit_statuses: bool,
    #[serde(default)]
    pub github_check_runs: GitHubCheckRunsConfig,
    #[serde(default)]
    pub test_validity: TestValidityConfig,
}

impl Default for ChecksConfig {
    fn default() -> Self {
        Self {
            local_command: Some("./tools/check".to_string()),
            local_timeout_seconds: 300,
            include_commit_statuses: true,
            github_check_runs: GitHubCheckRunsConfig::default(),
            test_validity: TestValidityConfig::default(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HumanReviewRequestMode {
    #[default]
    All,
    HandoffOnly,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewConfig {
    pub wait_for_ci: bool,
    pub required_approvals: u8,
    pub draft_pr_lifecycle: bool,
    pub request_human_reviewers: HumanReviewRequestMode,
    pub auto_apply_peer_suggestions: bool,
}

impl Default for ReviewConfig {
    fn default() -> Self {
        Self {
            wait_for_ci: true,
            required_approvals: 1,
            draft_pr_lifecycle: true,
            request_human_reviewers: HumanReviewRequestMode::default(),
            auto_apply_peer_suggestions: true,
        }
    }
}

const fn default_max_local_flake_retries() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LimitsConfig {
    pub max_active_issues_per_agent: u32,
    pub max_active_backlog_items: u32,
    pub max_local_fix_attempts: u32,
    #[serde(default = "default_max_local_flake_retries")]
    pub max_local_flake_retries: u32,
    pub max_review_rounds: u32,
    pub max_ci_fix_attempts: u32,
    pub max_ci_infra_reruns: u32,
    pub max_sync_attempts: u32,
    pub max_review_failures: u32,
    pub max_credits_per_issue: Option<f64>,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_active_issues_per_agent: 1,
            max_active_backlog_items: 3,
            max_local_fix_attempts: 2,
            max_local_flake_retries: default_max_local_flake_retries(),
            max_review_rounds: 3,
            max_ci_fix_attempts: 2,
            max_ci_infra_reruns: 2,
            max_sync_attempts: 3,
            max_review_failures: 3,
            max_credits_per_issue: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocksConfig {
    pub runner_lease_enabled: bool,
    pub runner_lease_ttl_seconds: u64,
    pub runner_lease_renew_interval_seconds: u64,
    pub backlog_ttl_seconds: u64,
    pub max_acquire_attempts: u32,
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub clock_skew_grace_seconds: u64,
    pub min_remaining_ttl_seconds: u64,
    pub verify_delay_ms: u64,
    pub max_verify_retries: u32,
}

impl Default for LocksConfig {
    fn default() -> Self {
        Self {
            runner_lease_enabled: true,
            runner_lease_ttl_seconds: crate::runner_lease::DEFAULT_TTL_SECONDS,
            runner_lease_renew_interval_seconds:
                crate::runner_lease::DEFAULT_RENEW_INTERVAL_SECONDS,
            backlog_ttl_seconds: 60,
            max_acquire_attempts: 5,
            initial_backoff_ms: 500,
            max_backoff_ms: 8000,
            clock_skew_grace_seconds: 5,
            min_remaining_ttl_seconds: 10,
            verify_delay_ms: 250,
            max_verify_retries: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeConfig {
    #[serde(default)]
    pub mode: MergeMode,
    #[serde(default)]
    pub update_branch: BranchUpdatePolicy,
    pub strategy: MergeStrategy,
    pub delete_branch: bool,
    pub require_human_paths: Vec<String>,
}

impl Default for MergeConfig {
    fn default() -> Self {
        Self {
            mode: MergeMode::default(),
            update_branch: BranchUpdatePolicy::default(),
            strategy: MergeStrategy::Squash,
            delete_branch: true,
            require_human_paths: vec![
                ".fabrica/**".to_string(),
                ".github/CODEOWNERS".to_string(),
                ".github/workflows/**".to_string(),
            ],
        }
    }
}

/// Verified facts for the requested operations on the resolved default branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeTargetCapabilities {
    pub allowed_methods: Vec<MergeStrategy>,
    pub protected: bool,
    pub auto_merge_enabled: bool,
    pub required_queue: Option<MergeQueueRequirements>,
    pub api_supported: bool,
    pub actor_permitted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeQueueRequirements {
    pub method: MergeStrategy,
    pub all_green: bool,
    pub group_ci_covered: bool,
}

impl MergeConfig {
    /// Keep dispatch readiness separate from parsing and repository compatibility.
    pub fn check_runner_support(&self) -> Result<(), &'static str> {
        match self.mode {
            MergeMode::Direct => {}
            MergeMode::AutoMerge => {
                return Err("merge.mode: auto_merge is not supported by this runner; use direct");
            }
            MergeMode::MergeQueue => {
                return Err("merge.mode: merge_queue is not supported by this runner; use direct");
            }
        }
        match self.update_branch {
            BranchUpdatePolicy::Local => Ok(()),
            BranchUpdatePolicy::ServerFirst => {
                Err("merge.update_branch: server_first is not supported by this runner; use local")
            }
        }
    }

    /// Check ADR 0023 target compatibility without inferring a mode from GitHub.
    pub fn check_target(&self, target: &MergeTargetCapabilities) -> Result<(), &'static str> {
        if !target.api_supported {
            return Err("GitHub does not support the requested merge or branch update operation");
        }
        if !target.actor_permitted {
            return Err(
                "the agent lacks permission for the requested merge or branch update operation",
            );
        }
        if !target.allowed_methods.contains(&self.strategy) {
            return Err("the target does not allow merge.strategy");
        }
        match (self.mode, target.required_queue) {
            (MergeMode::Direct | MergeMode::AutoMerge, Some(_)) => {
                Err("the target requires merge.mode: merge_queue")
            }
            (MergeMode::AutoMerge, None) if !target.auto_merge_enabled || !target.protected => {
                Err("merge.mode: auto_merge requires repository auto-merge and a protected target")
            }
            (MergeMode::MergeQueue, None) => {
                Err("merge.mode: merge_queue requires a queue on the target")
            }
            (MergeMode::MergeQueue, Some(queue)) if queue.method != self.strategy => {
                Err("the queue merge method must match merge.strategy")
            }
            (MergeMode::MergeQueue, Some(queue)) if !queue.all_green || !queue.group_ci_covered => {
                Err("merge.mode: merge_queue requires ALLGREEN and merge group CI coverage")
            }
            (MergeMode::Direct | MergeMode::AutoMerge, None) | (MergeMode::MergeQueue, Some(_)) => {
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CopilotConfig {
    pub max_ai_credits: Option<f64>,
    pub sandbox: bool,
    pub max_consecutive_identical_tool_failures: u32,
}

impl Default for CopilotConfig {
    fn default() -> Self {
        Self {
            max_ai_credits: None,
            sandbox: true,
            max_consecutive_identical_tool_failures: 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PromptBudgetsConfig {
    pub issue_body_bytes: usize,
    pub comments_bytes: usize,
    pub adrs_bytes: usize,
    pub scoped_guides_bytes: usize,
    pub pr_diff_bytes: usize,
    pub security_diff_bytes: usize,
    pub ci_logs_bytes: usize,
    pub total_prompt_bytes: usize,
}

impl Default for PromptBudgetsConfig {
    fn default() -> Self {
        Self {
            issue_body_bytes: 32_768,
            comments_bytes: 49_152,
            adrs_bytes: 32_768,
            scoped_guides_bytes: 32_768,
            pr_diff_bytes: 65_536,
            security_diff_bytes: 65_536,
            ci_logs_bytes: 49_152,
            total_prompt_bytes: 196_608,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptsConfig {
    pub dir: String,
    pub budgets: PromptBudgetsConfig,
}

impl Default for PromptsConfig {
    fn default() -> Self {
        Self {
            dir: ".fabrica/prompts".to_string(),
            budgets: PromptBudgetsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimeoutsConfig {
    pub readiness_seconds: u64,
    pub implementation_seconds: u64,
    pub review_seconds: u64,
    pub feedback_seconds: u64,
    pub ci_fix_seconds: u64,
    pub conflict_resolution_seconds: u64,
    pub followup_seconds: u64,
    pub decomposition_seconds: u64,
    pub decomposition_critique_seconds: u64,
    pub security_scan_seconds: u64,
    pub security_verify_seconds: u64,
}

impl Default for TimeoutsConfig {
    fn default() -> Self {
        Self {
            readiness_seconds: 300,
            implementation_seconds: 1800,
            review_seconds: 1800,
            feedback_seconds: 1800,
            ci_fix_seconds: 900,
            conflict_resolution_seconds: 600,
            followup_seconds: 300,
            decomposition_seconds: 600,
            decomposition_critique_seconds: 300,
            security_scan_seconds: 900,
            security_verify_seconds: 600,
        }
    }
}

impl TimeoutsConfig {
    pub fn for_stage(&self, stage: impl Into<ReasoningStage>) -> u64 {
        match stage.into() {
            ReasoningStage::Decomposition => self.decomposition_seconds,
            ReasoningStage::DecompositionCritique => self.decomposition_critique_seconds,
            ReasoningStage::Delivery(stage) => match stage {
                Stage::Readiness => self.readiness_seconds,
                Stage::Implementation => self.implementation_seconds,
                Stage::Review => self.review_seconds,
                Stage::Feedback => self.feedback_seconds,
                Stage::CiFix => self.ci_fix_seconds,
                Stage::ConflictResolution => self.conflict_resolution_seconds,
                Stage::Followup => self.followup_seconds,
            },
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandPatternsConfig {
    pub build: Vec<String>,
    pub test: Vec<String>,
    pub check: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservabilityConfig {
    pub log_format: LogFormat,
    pub log_level: LogLevel,
    pub copilot_log_level: CopilotLogLevel,
    pub failed_log_dir: Option<String>,
    pub metrics_sink: MetricsSink,
    pub metrics_file: Option<String>,
    pub extra_secret_env_vars: Vec<String>,
    pub command_patterns: CommandPatternsConfig,
    pub telemetry_api_url: Option<String>,
    pub telemetry_batch_size: usize,
    pub telemetry_flush_interval_ms: u64,
    pub telemetry_buffer_capacity: usize,
    pub heartbeat_interval_seconds: u64,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            log_format: LogFormat::Json,
            log_level: LogLevel::Info,
            copilot_log_level: CopilotLogLevel::Error,
            failed_log_dir: None,
            metrics_sink: MetricsSink::None,
            metrics_file: None,
            extra_secret_env_vars: Vec::new(),
            command_patterns: CommandPatternsConfig::default(),
            telemetry_api_url: None,
            telemetry_batch_size: 50,
            telemetry_flush_interval_ms: 2000,
            telemetry_buffer_capacity: 2000,
            heartbeat_interval_seconds: 30,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CiContext {
    pub kind: CiCheckKind,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewCiPolicy {
    None,
    #[serde(untagged)]
    Expected(Vec<CiContext>),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReconciliationMode {
    #[default]
    Off,
    Observe,
    Enabled,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReconciliationConfig {
    pub mode: ReconciliationMode,
    pub ci: Option<ReviewCiPolicy>,
    // Onboarding records required names without the source kind.
    #[serde(skip)]
    pub required_names: BTreeSet<String>,
}

impl ReconciliationConfig {
    pub(crate) fn satisfied_by(&self, current: &BTreeSet<CiContext>) -> bool {
        if let Some(ReviewCiPolicy::Expected(expected)) = &self.ci {
            return expected.iter().all(|key| {
                current.contains(&CiContext {
                    kind: key.kind,
                    name: key.name.trim().to_ascii_lowercase(),
                })
            });
        }
        self.required_names
            .iter()
            .all(|name| current.iter().any(|key| &key.name == name))
    }

    fn validate(&self, include_statuses: bool) -> Result<(), ConfigError> {
        let invalid = |message: &str| ConfigError::InvalidValue {
            field: "reconciliation.ci".into(),
            message: message.into(),
        };
        let Some(policy) = &self.ci else {
            if self.mode == ReconciliationMode::Enabled {
                return Err(invalid(
                    "enabled promotion requires expected contexts or 'none'",
                ));
            }
            return Ok(());
        };
        let mut keys = BTreeSet::new();
        if let ReviewCiPolicy::Expected(contexts) = policy {
            if contexts.is_empty() {
                return Err(invalid("expected a nonempty context list or 'none'"));
            }
            for context in contexts {
                let name = context.name.trim().to_ascii_lowercase();
                if name.is_empty() || !keys.insert((context.kind, name.clone())) {
                    return Err(invalid(
                        "context names must be nonblank and unique per kind",
                    ));
                }
                if context.kind == CiCheckKind::CheckRun && name.starts_with("fabrica/") {
                    return Err(invalid(
                        "runner-owned Check Runs cannot satisfy external CI",
                    ));
                }
                if context.kind == CiCheckKind::CommitStatus && !include_statuses {
                    return Err(invalid(
                        "commit_status requires checks.include_commit_statuses",
                    ));
                }
            }
        }
        if self
            .required_names
            .iter()
            .any(|required| !keys.iter().any(|(_, name)| name == required))
        {
            return Err(invalid(
                "policy omits a required external CI context recorded by onboard",
            ));
        }
        Ok(())
    }
}

/// Complete resolved Fabrica Issue Agent configuration (`version: 1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FabricaConfig {
    pub version: u32,
    pub repo: Option<String>,
    pub runner: RunnerConfig,
    #[serde(default)]
    pub agents: AgentsConfig,
    pub backlog: BacklogConfig,
    #[serde(default)]
    pub decomposition: DecompositionConfig,
    #[serde(default)]
    pub security_review: SecurityReviewConfig,
    pub models: ModelsConfig,
    pub reasoning_effort: ReasoningEffortConfig,
    pub context_tier: ContextTierConfig,
    pub polling: PollingConfig,
    pub checks: ChecksConfig,
    #[serde(default)]
    pub reconciliation: ReconciliationConfig,
    pub review: ReviewConfig,
    pub limits: LimitsConfig,
    pub locks: LocksConfig,
    pub merge: MergeConfig,
    pub copilot: CopilotConfig,
    pub prompts: PromptsConfig,
    pub timeouts: TimeoutsConfig,
    pub observability: ObservabilityConfig,
}

impl Default for FabricaConfig {
    fn default() -> Self {
        Self {
            version: SUPPORTED_CONFIG_VERSION,
            repo: None,
            runner: RunnerConfig::default(),
            agents: AgentsConfig::default(),
            backlog: BacklogConfig::default(),
            decomposition: DecompositionConfig::default(),
            security_review: SecurityReviewConfig::default(),
            models: ModelsConfig::default(),
            reasoning_effort: ReasoningEffortConfig::default(),
            context_tier: ContextTierConfig::default(),
            polling: PollingConfig::default(),
            checks: ChecksConfig::default(),
            reconciliation: ReconciliationConfig::default(),
            review: ReviewConfig::default(),
            limits: LimitsConfig::default(),
            locks: LocksConfig::default(),
            merge: MergeConfig::default(),
            copilot: CopilotConfig::default(),
            prompts: PromptsConfig::default(),
            timeouts: TimeoutsConfig::default(),
            observability: ObservabilityConfig::default(),
        }
    }
}

/// Partial YAML schema supporting optional fields and explicit `null` overrides.
#[derive(Debug, Default, Deserialize)]
struct RawFabricaConfig {
    version: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    repo: Nullable<String>,
    runner: Option<RawRunnerConfig>,
    agents: Option<RawAgentsConfig>,
    backlog: Option<RawBacklogConfig>,
    decomposition: Option<DecompositionConfig>,
    security_review: Option<SecurityReviewConfig>,
    models: Option<RawModelsConfig>,
    reasoning_effort: Option<RawReasoningEffortConfig>,
    context_tier: Option<RawContextTierConfig>,
    polling: Option<RawPollingConfig>,
    checks: Option<RawChecksConfig>,
    reconciliation: Option<ReconciliationConfig>,
    review: Option<RawReviewConfig>,
    limits: Option<RawLimitsConfig>,
    locks: Option<RawLocksConfig>,
    merge: Option<RawMergeConfig>,
    copilot: Option<RawCopilotConfig>,
    prompts: Option<RawPromptsConfig>,
    timeouts: Option<RawTimeoutsConfig>,
    observability: Option<RawObservabilityConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct RawRunnerConfig {
    #[serde(default, deserialize_with = "deserialize_nullable")]
    min_version: Nullable<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawAgentsConfig {
    trusted_logins: Option<Vec<String>>,
    workflow_edit_issues: Option<BTreeSet<u64>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawBacklogConfig {
    backend: Option<BacklogBackend>,
    dependency_source: Option<DependencySource>,
    #[serde(default)]
    conflict_policy: BacklogConflictPolicy,
    max_deferral_age_seconds: Option<u64>,
    label: Option<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    issue: Nullable<u64>,
    project_v2: Option<RawProjectV2BacklogConfig>,
    issue_types: Option<RawIssueTypesConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct RawProjectV2BacklogConfig {
    #[serde(default, deserialize_with = "deserialize_nullable")]
    owner: Nullable<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    number: Nullable<u64>,
    owner_field: Option<String>,
    outcome_field: Option<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    subsystems_field: Nullable<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    status_field: Nullable<String>,
    eligible_statuses: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    in_progress_status: Nullable<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    done_status: Nullable<String>,
    on_complete: Option<ProjectV2CompleteAction>,
    max_items: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
struct RawIssueTypesConfig {
    enabled: Option<bool>,
    inherit_on_decompose: Option<bool>,
    followup_map: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawModelsConfig {
    default: Option<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    readiness: Nullable<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    implementation: Nullable<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    review: Nullable<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    feedback: Nullable<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    ci_fix: Nullable<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    conflict_resolution: Nullable<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    followup: Nullable<String>,
    decomposition: Option<String>,
    decomposition_critique: Option<String>,
    security_scan: Option<String>,
    security_verify: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawReasoningEffortConfig {
    #[serde(default, deserialize_with = "deserialize_nullable")]
    default: Nullable<ReasoningEffort>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    readiness: Nullable<ReasoningEffort>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    implementation: Nullable<ReasoningEffort>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    review: Nullable<ReasoningEffort>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    feedback: Nullable<ReasoningEffort>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    ci_fix: Nullable<ReasoningEffort>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    conflict_resolution: Nullable<ReasoningEffort>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    followup: Nullable<ReasoningEffort>,
    decomposition: Option<ReasoningEffort>,
    decomposition_critique: Option<ReasoningEffort>,
    security_scan: Option<ReasoningEffort>,
    security_verify: Option<ReasoningEffort>,
}

#[derive(Debug, Default, Deserialize)]
struct RawContextTierConfig {
    #[serde(default, deserialize_with = "deserialize_nullable")]
    default: Nullable<ContextTier>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    readiness: Nullable<ContextTier>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    implementation: Nullable<ContextTier>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    review: Nullable<ContextTier>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    feedback: Nullable<ContextTier>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    ci_fix: Nullable<ContextTier>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    conflict_resolution: Nullable<ContextTier>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    followup: Nullable<ContextTier>,
}

#[derive(Debug, Default, Deserialize)]
struct RawPollingConfig {
    interval_seconds: Option<u64>,
    ci_poll_interval_seconds: Option<u64>,
    ci_timeout_seconds: Option<u64>,
    review_claim_timeout_seconds: Option<u64>,
    blocking_reviewer_timeout_seconds: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct RawChecksConfig {
    #[serde(default, deserialize_with = "deserialize_nullable")]
    local_command: Nullable<String>,
    local_timeout_seconds: Option<u64>,
    include_commit_statuses: Option<bool>,
    github_check_runs: Option<GitHubCheckRunsConfig>,
    test_validity: Option<TestValidityConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct RawReviewConfig {
    wait_for_ci: Option<bool>,
    required_approvals: Option<u8>,
    draft_pr_lifecycle: Option<bool>,
    request_human_reviewers: Option<HumanReviewRequestMode>,
    auto_apply_peer_suggestions: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct RawLimitsConfig {
    max_active_issues_per_agent: Option<u32>,
    max_active_backlog_items: Option<u32>,
    max_local_fix_attempts: Option<u32>,
    max_local_flake_retries: Option<u32>,
    max_review_rounds: Option<u32>,
    max_ci_fix_attempts: Option<u32>,
    max_ci_infra_reruns: Option<u32>,
    max_sync_attempts: Option<u32>,
    max_review_failures: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    max_credits_per_issue: Nullable<f64>,
}

#[derive(Debug, Default, Deserialize)]
struct RawLocksConfig {
    runner_lease_enabled: Option<bool>,
    runner_lease_ttl_seconds: Option<u64>,
    runner_lease_renew_interval_seconds: Option<u64>,
    backlog_ttl_seconds: Option<u64>,
    max_acquire_attempts: Option<u32>,
    initial_backoff_ms: Option<u64>,
    max_backoff_ms: Option<u64>,
    clock_skew_grace_seconds: Option<u64>,
    min_remaining_ttl_seconds: Option<u64>,
    verify_delay_ms: Option<u64>,
    max_verify_retries: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
struct RawMergeConfig {
    #[serde(default)]
    mode: MergeMode,
    #[serde(default)]
    update_branch: BranchUpdatePolicy,
    strategy: Option<MergeStrategy>,
    delete_branch: Option<bool>,
    require_human_paths: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawCopilotConfig {
    #[serde(default, deserialize_with = "deserialize_nullable")]
    max_ai_credits: Nullable<f64>,
    sandbox: Option<bool>,
    max_consecutive_identical_tool_failures: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
struct RawPromptBudgetsConfig {
    issue_body_bytes: Option<usize>,
    comments_bytes: Option<usize>,
    adrs_bytes: Option<usize>,
    scoped_guides_bytes: Option<usize>,
    pr_diff_bytes: Option<usize>,
    security_diff_bytes: Option<usize>,
    ci_logs_bytes: Option<usize>,
    total_prompt_bytes: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
struct RawPromptsConfig {
    dir: Option<String>,
    budgets: Option<RawPromptBudgetsConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct RawTimeoutsConfig {
    readiness_seconds: Option<u64>,
    implementation_seconds: Option<u64>,
    review_seconds: Option<u64>,
    feedback_seconds: Option<u64>,
    ci_fix_seconds: Option<u64>,
    conflict_resolution_seconds: Option<u64>,
    followup_seconds: Option<u64>,
    decomposition_seconds: Option<u64>,
    decomposition_critique_seconds: Option<u64>,
    security_scan_seconds: Option<u64>,
    security_verify_seconds: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
struct RawCommandPatternsConfig {
    build: Option<Vec<String>>,
    test: Option<Vec<String>>,
    check: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawObservabilityConfig {
    log_format: Option<LogFormat>,
    log_level: Option<LogLevel>,
    copilot_log_level: Option<CopilotLogLevel>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    failed_log_dir: Nullable<String>,
    metrics_sink: Option<MetricsSink>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    metrics_file: Nullable<String>,
    extra_secret_env_vars: Option<Vec<String>>,
    command_patterns: Option<RawCommandPatternsConfig>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    telemetry_api_url: Nullable<String>,
    telemetry_batch_size: Option<usize>,
    telemetry_flush_interval_ms: Option<u64>,
    telemetry_buffer_capacity: Option<usize>,
    heartbeat_interval_seconds: Option<u64>,
}

/// Environment overrides defined by ADRs 0002, 0003, 0007, 0016, and Issue #8.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EnvOverrides {
    pub runner_lease_enabled: Option<bool>,
    pub repo: Option<String>,
    pub model: Option<String>,
    pub stage_models: BTreeMap<ReasoningStage, String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub stage_reasoning_efforts: BTreeMap<ReasoningStage, ReasoningEffort>,
    pub decomposition_mode: Option<DecompositionMode>,
    pub decomposition_seconds: Option<u64>,
    pub decomposition_critique_seconds: Option<u64>,
    pub decomposition_max_credits: Option<f64>,
    pub context_tier: Option<ContextTier>,
    pub stage_context_tiers: BTreeMap<Stage, ContextTier>,
    pub max_ai_credits: Option<f64>,
    pub max_credits_per_issue: Option<f64>,
    pub log_format: Option<LogFormat>,
    pub telemetry_api_url: Option<String>,
    pub trusted_agent_logins: Option<Vec<String>>,
}

impl EnvOverrides {
    pub fn from_lookup<F>(mut lookup: F) -> Result<Self, ConfigError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let mut overrides = Self::default();

        if let Some(val) = non_empty(lookup("FABRICA_REPO")) {
            overrides.repo = Some(val);
        }
        if let Some(val) = non_empty(lookup("FABRICA_MODEL")) {
            overrides.model = Some(val);
        }
        for stage in ReasoningStage::all() {
            let key = format!("FABRICA_MODEL_{}", stage.as_str().to_ascii_uppercase());
            if let Some(val) = non_empty(lookup(&key)) {
                overrides.stage_models.insert(stage, val);
            }
        }
        if let Some(val) = non_empty(lookup("FABRICA_REASONING_EFFORT")) {
            overrides.reasoning_effort =
                Some(val.parse().map_err(|_| ConfigError::InvalidValue {
                    field: "FABRICA_REASONING_EFFORT".to_string(),
                    message: format!("invalid reasoning effort '{val}'"),
                })?);
        }
        for stage in ReasoningStage::all() {
            let key = format!(
                "FABRICA_REASONING_EFFORT_{}",
                stage.as_str().to_ascii_uppercase()
            );
            if let Some(val) = non_empty(lookup(&key)) {
                let parsed = val.parse().map_err(|_| ConfigError::InvalidValue {
                    field: key.clone(),
                    message: format!("invalid reasoning effort '{val}'"),
                })?;
                overrides.stage_reasoning_efforts.insert(stage, parsed);
            }
        }
        overrides.runner_lease_enabled = parse_env("FABRICA_RUNNER_LEASE_ENABLED", &mut lookup)?;
        overrides.decomposition_mode = parse_env("FABRICA_DECOMPOSITION_MODE", &mut lookup)?;
        overrides.decomposition_seconds = parse_env("FABRICA_DECOMPOSITION_SECONDS", &mut lookup)?;
        overrides.decomposition_critique_seconds =
            parse_env("FABRICA_DECOMPOSITION_CRITIQUE_SECONDS", &mut lookup)?;
        overrides.decomposition_max_credits =
            parse_env("FABRICA_DECOMPOSITION_MAX_CREDITS", &mut lookup)?;
        if let Some(val) = non_empty(lookup("FABRICA_CONTEXT_TIER")) {
            overrides.context_tier = Some(val.parse().map_err(|_| ConfigError::InvalidValue {
                field: "FABRICA_CONTEXT_TIER".to_string(),
                message: format!("invalid context tier '{val}'"),
            })?);
        }
        for stage in Stage::ALL {
            let key = format!("FABRICA_CONTEXT_TIER_{}", stage.env_suffix());
            if let Some(val) = non_empty(lookup(&key)) {
                let parsed = val.parse().map_err(|_| ConfigError::InvalidValue {
                    field: key.clone(),
                    message: format!("invalid context tier '{val}'"),
                })?;
                overrides.stage_context_tiers.insert(stage, parsed);
            }
        }
        if let Some(val) = non_empty(lookup("FABRICA_MAX_AI_CREDITS")) {
            let parsed = val.parse::<f64>().map_err(|_| ConfigError::InvalidValue {
                field: "FABRICA_MAX_AI_CREDITS".to_string(),
                message: format!("expected positive number, got '{val}'"),
            })?;
            overrides.max_ai_credits = Some(parsed);
        }
        if let Some(val) = non_empty(lookup("FABRICA_MAX_CREDITS_PER_ISSUE")) {
            let parsed = val.parse::<f64>().map_err(|_| ConfigError::InvalidValue {
                field: "FABRICA_MAX_CREDITS_PER_ISSUE".to_string(),
                message: format!("expected positive number, got '{val}'"),
            })?;
            overrides.max_credits_per_issue = Some(parsed);
        }
        if let Some(val) = non_empty(lookup("FABRICA_LOG_FORMAT")) {
            overrides.log_format = Some(val.parse().map_err(|_| ConfigError::InvalidValue {
                field: "FABRICA_LOG_FORMAT".to_string(),
                message: format!("invalid log format '{val}' (expected 'json' or 'pretty')"),
            })?);
        }
        if let Some(val) = non_empty(lookup("FABRICA_TELEMETRY_API_URL")) {
            overrides.telemetry_api_url = Some(val);
        }
        if let Some(val) = non_empty(lookup("FABRICA_TRUSTED_AGENT_LOGINS")) {
            overrides.trusted_agent_logins = Some(parse_trusted_agent_logins_csv(
                "FABRICA_TRUSTED_AGENT_LOGINS",
                &val,
            )?);
        }

        Ok(overrides)
    }
}

fn parse_env<T: FromStr>(
    field: &str,
    lookup: &mut impl FnMut(&str) -> Option<String>,
) -> Result<Option<T>, ConfigError>
where
    T::Err: fmt::Display,
{
    non_empty(lookup(field))
        .map(|v| {
            v.parse::<T>().map_err(|err| ConfigError::InvalidValue {
                field: field.to_string(),
                message: err.to_string(),
            })
        })
        .transpose()
}

/// CLI flag overrides (highest precedence layer).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CliOverrides {
    pub decomposition_mode: Option<DecompositionMode>,
    pub decomposition_seconds: Option<u64>,
    pub decomposition_critique_seconds: Option<u64>,
    pub decomposition_max_credits: Option<f64>,
    pub repo: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub context_tier: Option<ContextTier>,
    pub max_ai_credits: Option<f64>,
    pub max_credits_per_issue: Option<f64>,
    pub log_format: Option<LogFormat>,
    pub trusted_agent_logins: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDiversityWarning {
    pub implementation_model: String,
    pub review_model: String,
    pub family: String,
}

impl fmt::Display for ModelDiversityWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "implementation model '{}' and review model '{}' resolve to the same model family '{}' (ADR 0002 recommends distinct model families for independent peer code review)",
            self.implementation_model, self.review_model, self.family
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to parse .fabrica/config.yml: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),

    #[error("missing required field 'version' in .fabrica/config.yml")]
    MissingVersion,

    #[error(
        "unsupported .fabrica/config.yml version {found}; this runner supports version {SUPPORTED_CONFIG_VERSION}"
    )]
    UnsupportedVersion { found: u32 },

    #[error("invalid configuration value for '{field}': {message}")]
    InvalidValue { field: String, message: String },

    #[error(
        "runner version {current} is older than required runner.min_version {required} declared in .fabrica/config.yml"
    )]
    RunnerVersionTooOld { current: Version, required: Version },
}

/// Controls whether YAML may supply agent policy, security review, reconciliation and backlog preferences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConfigTrustSource {
    /// YAML originates from a trusted source (`origin/<default>` or an explicit operator `--config` file).
    /// `agents.trusted_logins` from YAML is normalized and applied before env/CLI overrides.
    #[default]
    TrustedYaml,
    /// YAML originates from an implicit local worktree fallback (`LocalFile`).
    /// `agents.trusted_logins` in YAML is ignored so an untrusted PR worktree cannot expand the
    /// peer allowlist, while `FABRICA_TRUSTED_AGENT_LOGINS` and `--trusted-agent-login` remain honored.
    UntrustedLocalFallback,
}

impl FabricaConfig {
    /// Parses `.fabrica/config.yml` YAML and merges overrides in strict ADR 0002/0003/0005 precedence:
    /// `CLI flags > environment variables > .fabrica/config.yml > built-in defaults`.
    pub fn load_from_yaml_str(
        yaml: Option<&str>,
        env: &EnvOverrides,
        cli: &CliOverrides,
    ) -> Result<Self, ConfigError> {
        Self::load_from_yaml_str_with_trust_source(yaml, ConfigTrustSource::TrustedYaml, env, cli)
    }

    /// Parses `.fabrica/config.yml` with explicit trust-source isolation, then applies
    /// `env` and `cli` overrides in strict precedence order.
    pub fn load_from_yaml_str_with_trust_source(
        yaml: Option<&str>,
        trust_source: ConfigTrustSource,
        env: &EnvOverrides,
        cli: &CliOverrides,
    ) -> Result<Self, ConfigError> {
        let mut config = Self::default();

        if let Some(raw_yaml) = yaml {
            let mut raw: RawFabricaConfig = serde_yaml_ng::from_str(raw_yaml)?;
            let version = raw.version.ok_or(ConfigError::MissingVersion)?;
            if version != SUPPORTED_CONFIG_VERSION {
                return Err(ConfigError::UnsupportedVersion { found: version });
            }
            config.version = version;
            if trust_source == ConfigTrustSource::TrustedYaml {
                config.security_review = raw.security_review.take().unwrap_or_default();
                config.reconciliation = raw.reconciliation.take().unwrap_or_default();
                config.reconciliation.required_names =
                    crate::init::onboard::required_contexts(raw_yaml)
                        .map_err(|message| ConfigError::InvalidValue {
                            field: "reconciliation.ci".into(),
                            message: message.into(),
                        })?
                        .unwrap_or_default()
                        .into_iter()
                        .map(|name| name.trim().to_ascii_lowercase())
                        .filter(|name| !name.starts_with("fabrica/"))
                        .collect();
            }
            config.apply_raw(raw, trust_source)?;
        }

        config.apply_env(env)?;
        config.apply_cli(cli)?;
        if let Some(mode) = cli.decomposition_mode.or(env.decomposition_mode) {
            config.decomposition.mode = mode;
        }
        if let Some(seconds) = cli.decomposition_seconds.or(env.decomposition_seconds) {
            config.timeouts.decomposition_seconds = seconds;
        }
        if let Some(seconds) = cli
            .decomposition_critique_seconds
            .or(env.decomposition_critique_seconds)
        {
            config.timeouts.decomposition_critique_seconds = seconds;
        }
        if let Some(credits) = cli
            .decomposition_max_credits
            .or(env.decomposition_max_credits)
        {
            config.decomposition.max_credits = Some(credits);
        }
        config.validate()?;
        Ok(config)
    }

    fn apply_raw(
        &mut self,
        raw: RawFabricaConfig,
        trust_source: ConfigTrustSource,
    ) -> Result<(), ConfigError> {
        raw.repo.apply_with(&mut self.repo, |s| non_empty(Some(s)));

        if let Some(runner) = raw.runner {
            match runner.min_version {
                Nullable::Missing => {}
                Nullable::Null => self.runner.min_version = None,
                Nullable::Value(raw_ver) => {
                    self.runner.min_version = match non_empty(Some(raw_ver)) {
                        Some(ver) => {
                            let parsed =
                                Version::parse(&ver).map_err(|e| ConfigError::InvalidValue {
                                    field: "runner.min_version".to_string(),
                                    message: format!("invalid SemVer '{ver}': {e}"),
                                })?;
                            Some(parsed)
                        }
                        None => None,
                    };
                }
            }
        }

        if trust_source == ConfigTrustSource::TrustedYaml
            && let Some(agents) = raw.agents
        {
            if let Some(trusted_logins) = agents.trusted_logins {
                self.agents.trusted_logins =
                    normalize_trusted_logins("agents.trusted_logins", &trusted_logins)?;
            }
            self.agents.workflow_edit_issues = agents.workflow_edit_issues.unwrap_or_default();
        }

        if let Some(backlog) = raw.backlog {
            if trust_source == ConfigTrustSource::TrustedYaml {
                self.backlog.conflict_policy = backlog.conflict_policy;
                self.backlog.max_deferral_age_seconds = backlog.max_deferral_age_seconds;
            }
            if let Some(backend) = backlog.backend {
                self.backlog.backend = backend;
            }
            if let Some(dependency_source) = backlog.dependency_source {
                self.backlog.dependency_source = dependency_source;
            } else if self.backlog.backend == BacklogBackend::ProjectV2 {
                self.backlog.dependency_source = DependencySource::Native;
            }
            if let Some(label) = backlog.label {
                self.backlog.label = label;
            }
            backlog.issue.apply_to(&mut self.backlog.issue);
            if let Some(project_v2) = backlog.project_v2 {
                project_v2
                    .owner
                    .apply_to(&mut self.backlog.project_v2.owner);
                project_v2
                    .number
                    .apply_to(&mut self.backlog.project_v2.number);
                if let Some(v) = project_v2.owner_field {
                    self.backlog.project_v2.owner_field = v;
                }
                if let Some(v) = project_v2.outcome_field {
                    self.backlog.project_v2.outcome_field = v;
                }
                project_v2
                    .subsystems_field
                    .apply_to(&mut self.backlog.project_v2.subsystems_field);
                project_v2
                    .status_field
                    .apply_to(&mut self.backlog.project_v2.status_field);
                if let Some(v) = project_v2.eligible_statuses {
                    self.backlog.project_v2.eligible_statuses = v;
                }
                project_v2
                    .in_progress_status
                    .apply_to(&mut self.backlog.project_v2.in_progress_status);
                project_v2
                    .done_status
                    .apply_to(&mut self.backlog.project_v2.done_status);
                if let Some(v) = project_v2.on_complete {
                    self.backlog.project_v2.on_complete = v;
                }
                if let Some(v) = project_v2.max_items {
                    self.backlog.project_v2.max_items = v;
                }
            }
            if let Some(issue_types) = backlog.issue_types {
                if let Some(v) = issue_types.enabled {
                    self.backlog.issue_types.enabled = v;
                }
                if let Some(v) = issue_types.inherit_on_decompose {
                    self.backlog.issue_types.inherit_on_decompose = v;
                }
                if let Some(v) = issue_types.followup_map {
                    self.backlog.issue_types.followup_map = v;
                }
            }
        }

        if let Some(decomposition) = raw.decomposition {
            self.decomposition = decomposition;
        }

        if let Some(models) = raw.models {
            self.models.decomposition = models.decomposition;
            self.models.decomposition_critique = models.decomposition_critique;
            self.models.security_scan = models.security_scan;
            self.models.security_verify = models.security_verify;
            if let Some(default) = models.default {
                self.models.default = default;
            }
            models.readiness.apply_to(&mut self.models.readiness);
            models
                .implementation
                .apply_to(&mut self.models.implementation);
            models.review.apply_to(&mut self.models.review);
            models.feedback.apply_to(&mut self.models.feedback);
            models.ci_fix.apply_to(&mut self.models.ci_fix);
            models
                .conflict_resolution
                .apply_to(&mut self.models.conflict_resolution);
            models.followup.apply_to(&mut self.models.followup);
        }

        if let Some(re) = raw.reasoning_effort {
            self.reasoning_effort.decomposition = re.decomposition;
            self.reasoning_effort.decomposition_critique = re.decomposition_critique;
            self.reasoning_effort.security_scan = re.security_scan;
            self.reasoning_effort.security_verify = re.security_verify;
            re.default.apply_to(&mut self.reasoning_effort.default);
            re.readiness.apply_to(&mut self.reasoning_effort.readiness);
            re.implementation
                .apply_to(&mut self.reasoning_effort.implementation);
            re.review.apply_to(&mut self.reasoning_effort.review);
            re.feedback.apply_to(&mut self.reasoning_effort.feedback);
            re.ci_fix.apply_to(&mut self.reasoning_effort.ci_fix);
            re.conflict_resolution
                .apply_to(&mut self.reasoning_effort.conflict_resolution);
            re.followup.apply_to(&mut self.reasoning_effort.followup);
        }

        if let Some(ct) = raw.context_tier {
            ct.default.apply_to(&mut self.context_tier.default);
            ct.readiness.apply_to(&mut self.context_tier.readiness);
            ct.implementation
                .apply_to(&mut self.context_tier.implementation);
            ct.review.apply_to(&mut self.context_tier.review);
            ct.feedback.apply_to(&mut self.context_tier.feedback);
            ct.ci_fix.apply_to(&mut self.context_tier.ci_fix);
            ct.conflict_resolution
                .apply_to(&mut self.context_tier.conflict_resolution);
            ct.followup.apply_to(&mut self.context_tier.followup);
        }

        if let Some(polling) = raw.polling {
            if let Some(v) = polling.interval_seconds {
                self.polling.interval_seconds = v;
            }
            if let Some(v) = polling.ci_poll_interval_seconds {
                self.polling.ci_poll_interval_seconds = v;
            }
            if let Some(v) = polling.ci_timeout_seconds {
                self.polling.ci_timeout_seconds = v;
            }
            if let Some(v) = polling.review_claim_timeout_seconds {
                self.polling.review_claim_timeout_seconds = v;
            }
            if let Some(v) = polling.blocking_reviewer_timeout_seconds {
                self.polling.blocking_reviewer_timeout_seconds = v;
            }
        }

        if let Some(checks) = raw.checks {
            checks
                .local_command
                .apply_with(&mut self.checks.local_command, |s| non_empty(Some(s)));
            if let Some(v) = checks.local_timeout_seconds {
                self.checks.local_timeout_seconds = v;
            }
            if let Some(v) = checks.include_commit_statuses {
                self.checks.include_commit_statuses = v;
            }
            if let Some(v) = checks.github_check_runs {
                self.checks.github_check_runs = v;
            }
            if let Some(v) = checks.test_validity {
                self.checks.test_validity = v;
            }
        }

        if let Some(review) = raw.review {
            if let Some(v) = review.wait_for_ci {
                self.review.wait_for_ci = v;
            }
            if let Some(v) = review.required_approvals {
                self.review.required_approvals = v;
            }
            if let Some(v) = review.draft_pr_lifecycle {
                self.review.draft_pr_lifecycle = v;
            }
            if let Some(v) = review.request_human_reviewers {
                self.review.request_human_reviewers = v;
            }
            if let Some(v) = review.auto_apply_peer_suggestions {
                self.review.auto_apply_peer_suggestions = v;
            }
        }

        if let Some(limits) = raw.limits {
            if let Some(v) = limits.max_active_issues_per_agent {
                self.limits.max_active_issues_per_agent = v;
            }
            if let Some(v) = limits.max_active_backlog_items {
                self.limits.max_active_backlog_items = v;
            }
            if let Some(v) = limits.max_local_fix_attempts {
                self.limits.max_local_fix_attempts = v;
            }
            if let Some(v) = limits.max_local_flake_retries {
                self.limits.max_local_flake_retries = v;
            }
            if let Some(v) = limits.max_review_rounds {
                self.limits.max_review_rounds = v;
            }
            if let Some(v) = limits.max_ci_fix_attempts {
                self.limits.max_ci_fix_attempts = v;
            }
            if let Some(v) = limits.max_ci_infra_reruns {
                self.limits.max_ci_infra_reruns = v;
            }
            if let Some(v) = limits.max_sync_attempts {
                self.limits.max_sync_attempts = v;
            }
            if let Some(v) = limits.max_review_failures {
                self.limits.max_review_failures = v;
            }
            limits
                .max_credits_per_issue
                .apply_to(&mut self.limits.max_credits_per_issue);
        }

        if let Some(locks) = raw.locks {
            if let Some(v) = locks.runner_lease_enabled {
                self.locks.runner_lease_enabled = v;
            }
            if let Some(v) = locks.runner_lease_ttl_seconds {
                self.locks.runner_lease_ttl_seconds = crate::runner_lease::effective_ttl_seconds(v);
            }
            if let Some(v) = locks.runner_lease_renew_interval_seconds {
                self.locks.runner_lease_renew_interval_seconds = v;
            }
            if let Some(v) = locks.backlog_ttl_seconds {
                self.locks.backlog_ttl_seconds = v;
            }
            if let Some(v) = locks.max_acquire_attempts {
                self.locks.max_acquire_attempts = v;
            }
            if let Some(v) = locks.initial_backoff_ms {
                self.locks.initial_backoff_ms = v;
            }
            if let Some(v) = locks.max_backoff_ms {
                self.locks.max_backoff_ms = v;
            }
            if let Some(v) = locks.clock_skew_grace_seconds {
                self.locks.clock_skew_grace_seconds = v;
            }
            if let Some(v) = locks.min_remaining_ttl_seconds {
                self.locks.min_remaining_ttl_seconds = v;
            }
            if let Some(v) = locks.verify_delay_ms {
                self.locks.verify_delay_ms = v;
            }
            if let Some(v) = locks.max_verify_retries {
                self.locks.max_verify_retries = v;
            }
        }

        if let Some(merge) = raw.merge {
            self.merge.mode = merge.mode;
            self.merge.update_branch = merge.update_branch;
            if let Some(v) = merge.strategy {
                self.merge.strategy = v;
            }
            if let Some(v) = merge.delete_branch {
                self.merge.delete_branch = v;
            }
            if let Some(v) = merge.require_human_paths {
                self.merge.require_human_paths = v;
            }
        }

        if let Some(copilot) = raw.copilot {
            copilot
                .max_ai_credits
                .apply_to(&mut self.copilot.max_ai_credits);
            if let Some(v) = copilot.sandbox {
                self.copilot.sandbox = v;
            }
            if let Some(v) = copilot.max_consecutive_identical_tool_failures {
                self.copilot.max_consecutive_identical_tool_failures = v;
            }
        }

        if let Some(prompts) = raw.prompts {
            if let Some(dir) = prompts.dir {
                self.prompts.dir = dir;
            }
            if let Some(b) = prompts.budgets {
                if let Some(v) = b.issue_body_bytes {
                    self.prompts.budgets.issue_body_bytes = v;
                }
                if let Some(v) = b.comments_bytes {
                    self.prompts.budgets.comments_bytes = v;
                }
                if let Some(v) = b.adrs_bytes {
                    self.prompts.budgets.adrs_bytes = v;
                }
                if let Some(v) = b.scoped_guides_bytes {
                    self.prompts.budgets.scoped_guides_bytes = v;
                }
                if let Some(v) = b.pr_diff_bytes {
                    self.prompts.budgets.pr_diff_bytes = v;
                }
                if let Some(v) = b.security_diff_bytes {
                    self.prompts.budgets.security_diff_bytes = v;
                }
                if let Some(v) = b.ci_logs_bytes {
                    self.prompts.budgets.ci_logs_bytes = v;
                }
                if let Some(v) = b.total_prompt_bytes {
                    self.prompts.budgets.total_prompt_bytes = v;
                }
            }
        }

        if let Some(timeouts) = raw.timeouts {
            if let Some(v) = timeouts.readiness_seconds {
                self.timeouts.readiness_seconds = v;
            }
            if let Some(v) = timeouts.implementation_seconds {
                self.timeouts.implementation_seconds = v;
            }
            if let Some(v) = timeouts.review_seconds {
                self.timeouts.review_seconds = v;
            }
            if let Some(v) = timeouts.feedback_seconds {
                self.timeouts.feedback_seconds = v;
            }
            if let Some(v) = timeouts.ci_fix_seconds {
                self.timeouts.ci_fix_seconds = v;
            }
            if let Some(v) = timeouts.conflict_resolution_seconds {
                self.timeouts.conflict_resolution_seconds = v;
            }
            if let Some(v) = timeouts.followup_seconds {
                self.timeouts.followup_seconds = v;
            }
            if let Some(v) = timeouts.decomposition_seconds {
                self.timeouts.decomposition_seconds = v;
            }
            if let Some(v) = timeouts.decomposition_critique_seconds {
                self.timeouts.decomposition_critique_seconds = v;
            }
            if let Some(v) = timeouts.security_scan_seconds {
                self.timeouts.security_scan_seconds = v;
            }
            if let Some(v) = timeouts.security_verify_seconds {
                self.timeouts.security_verify_seconds = v;
            }
        }

        if let Some(obs) = raw.observability {
            if let Some(v) = obs.log_format {
                self.observability.log_format = v;
            }
            if let Some(v) = obs.log_level {
                self.observability.log_level = v;
            }
            if let Some(v) = obs.copilot_log_level {
                self.observability.copilot_log_level = v;
            }
            obs.failed_log_dir
                .apply_with(&mut self.observability.failed_log_dir, |s| {
                    non_empty(Some(s))
                });
            if let Some(v) = obs.metrics_sink {
                self.observability.metrics_sink = v;
            }
            obs.metrics_file
                .apply_with(&mut self.observability.metrics_file, |s| non_empty(Some(s)));
            if let Some(v) = obs.extra_secret_env_vars {
                self.observability.extra_secret_env_vars = v;
            }
            if let Some(cp) = obs.command_patterns {
                if let Some(v) = cp.build {
                    self.observability.command_patterns.build = v;
                }
                if let Some(v) = cp.test {
                    self.observability.command_patterns.test = v;
                }
                if let Some(v) = cp.check {
                    self.observability.command_patterns.check = v;
                }
            }
            obs.telemetry_api_url
                .apply_with(&mut self.observability.telemetry_api_url, |s| {
                    non_empty(Some(s))
                });
            if let Some(v) = obs.telemetry_batch_size {
                self.observability.telemetry_batch_size = v;
            }
            if let Some(v) = obs.telemetry_flush_interval_ms {
                self.observability.telemetry_flush_interval_ms = v;
            }
            if let Some(v) = obs.telemetry_buffer_capacity {
                self.observability.telemetry_buffer_capacity = v;
            }
            if let Some(v) = obs.heartbeat_interval_seconds {
                self.observability.heartbeat_interval_seconds = v;
            }
        }

        Ok(())
    }

    fn apply_env(&mut self, env: &EnvOverrides) -> Result<(), ConfigError> {
        if let Some(enabled) = env.runner_lease_enabled {
            self.locks.runner_lease_enabled = enabled;
        }
        if let Some(repo) = &env.repo {
            self.repo = Some(repo.clone());
        }

        // Per ADR 0003: FABRICA_MODEL_<STAGE> > FABRICA_MODEL > models.<stage> > models.default.
        if let Some(global_model) = &env.model {
            self.models.override_all(global_model);
        }
        for (&stage, model) in &env.stage_models {
            self.models.set_stage_override(stage, Some(model.clone()));
        }

        // Per ADR 0003: FABRICA_REASONING_EFFORT_<STAGE> > FABRICA_REASONING_EFFORT >
        // reasoning_effort.<stage> > reasoning_effort.default.
        if let Some(global_effort) = env.reasoning_effort {
            self.reasoning_effort = ReasoningEffortConfig {
                default: Some(global_effort),
                ..Default::default()
            };
        }
        for (&stage, &effort) in &env.stage_reasoning_efforts {
            self.reasoning_effort
                .set_stage_override(stage, Some(effort));
        }

        // Per ADR 0003: FABRICA_CONTEXT_TIER_<STAGE> > FABRICA_CONTEXT_TIER >
        // context_tier.<stage> > context_tier.default.
        if let Some(global_tier) = env.context_tier {
            self.context_tier.default = Some(global_tier);
            for stage in Stage::ALL {
                self.context_tier.set_stage_override(stage, None);
            }
        }
        for (&stage, &tier) in &env.stage_context_tiers {
            self.context_tier.set_stage_override(stage, Some(tier));
        }

        if let Some(v) = env.max_ai_credits {
            self.copilot.max_ai_credits = Some(v);
        }
        if let Some(v) = env.max_credits_per_issue {
            self.limits.max_credits_per_issue = Some(v);
        }
        if let Some(v) = env.log_format {
            self.observability.log_format = v;
        }
        if let Some(url) = &env.telemetry_api_url {
            self.observability.telemetry_api_url = Some(url.clone());
        }
        if let Some(logins) = &env.trusted_agent_logins {
            self.agents.trusted_logins =
                normalize_trusted_logins("FABRICA_TRUSTED_AGENT_LOGINS", logins)?;
        }
        Ok(())
    }

    fn apply_cli(&mut self, cli: &CliOverrides) -> Result<(), ConfigError> {
        if let Some(repo) = &cli.repo {
            self.repo = Some(repo.clone());
        }
        if let Some(model) = &cli.model {
            self.models.override_all(model);
        }
        if let Some(effort) = cli.reasoning_effort {
            self.reasoning_effort = ReasoningEffortConfig {
                default: Some(effort),
                ..Default::default()
            };
        }
        if let Some(tier) = cli.context_tier {
            self.context_tier.default = Some(tier);
            for stage in Stage::ALL {
                self.context_tier.set_stage_override(stage, None);
            }
        }
        if let Some(v) = cli.max_ai_credits {
            self.copilot.max_ai_credits = Some(v);
        }
        if let Some(v) = cli.max_credits_per_issue {
            self.limits.max_credits_per_issue = Some(v);
        }
        if let Some(v) = cli.log_format {
            self.observability.log_format = v;
        }
        if let Some(logins) = &cli.trusted_agent_logins {
            self.agents.trusted_logins = normalize_trusted_logins("--trusted-agent-login", logins)?;
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.version != SUPPORTED_CONFIG_VERSION {
            return Err(ConfigError::UnsupportedVersion {
                found: self.version,
            });
        }

        if let Some(repo) = &self.repo {
            validate_repo_slug(repo)?;
        }

        for login in &self.agents.trusted_logins {
            normalize_trusted_login("agents.trusted_logins", login)?;
        }
        if self.agents.workflow_edit_issues.contains(&0) {
            return Err(ConfigError::InvalidValue {
                field: "agents.workflow_edit_issues".into(),
                message: "issue numbers must be >= 1".into(),
            });
        }

        self.backlog.effective_conflict_policy()?;
        if self.backlog.label.trim().is_empty() {
            return Err(ConfigError::InvalidValue {
                field: "backlog.label".to_string(),
                message: "must not be empty".to_string(),
            });
        }
        if self.backlog.issue == Some(0) {
            return Err(ConfigError::InvalidValue {
                field: "backlog.issue".to_string(),
                message: "issue number must be >= 1".to_string(),
            });
        }
        if !(1..=MAX_PROJECT_V2_MAX_ITEMS).contains(&self.backlog.project_v2.max_items) {
            return Err(ConfigError::InvalidValue {
                field: "backlog.project_v2.max_items".to_string(),
                message: format!("must be between 1 and {MAX_PROJECT_V2_MAX_ITEMS}"),
            });
        }
        if self.backlog.project_v2.number == Some(0) {
            return Err(ConfigError::InvalidValue {
                field: "backlog.project_v2.number".to_string(),
                message: "project number must be >= 1".to_string(),
            });
        }
        if self.backlog.project_v2.owner_field.trim().is_empty() {
            return Err(ConfigError::InvalidValue {
                field: "backlog.project_v2.owner_field".to_string(),
                message: "must not be empty".to_string(),
            });
        }
        if self.backlog.project_v2.outcome_field.trim().is_empty() {
            return Err(ConfigError::InvalidValue {
                field: "backlog.project_v2.outcome_field".to_string(),
                message: "must not be empty".to_string(),
            });
        }
        if let Some(owner) = &self.backlog.project_v2.owner
            && owner.trim().is_empty()
        {
            return Err(ConfigError::InvalidValue {
                field: "backlog.project_v2.owner".to_string(),
                message: "must not be empty when specified".to_string(),
            });
        }
        if let Some(subsystems_field) = &self.backlog.project_v2.subsystems_field
            && subsystems_field.trim().is_empty()
        {
            return Err(ConfigError::InvalidValue {
                field: "backlog.project_v2.subsystems_field".to_string(),
                message: "must not be empty when specified".to_string(),
            });
        }
        if self.backlog.project_v2.on_complete == ProjectV2CompleteAction::SetStatus {
            if self
                .backlog
                .project_v2
                .status_field
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                return Err(ConfigError::InvalidValue {
                    field: "backlog.project_v2.status_field".to_string(),
                    message:
                        "must be non-empty when backlog.project_v2.on_complete is 'set_status'"
                            .to_string(),
                });
            }
            if self
                .backlog
                .project_v2
                .done_status
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                return Err(ConfigError::InvalidValue {
                    field: "backlog.project_v2.done_status".to_string(),
                    message:
                        "must be non-empty when backlog.project_v2.on_complete is 'set_status'"
                            .to_string(),
                });
            }
        }
        if self.backlog.backend == BacklogBackend::ProjectV2 {
            if self.backlog.project_v2.number.is_none_or(|n| n == 0) {
                return Err(ConfigError::InvalidValue {
                    field: "backlog.project_v2.number".to_string(),
                    message: "required and must be >= 1 when backlog.backend is 'project_v2'"
                        .to_string(),
                });
            }
            if self.backlog.dependency_source != DependencySource::Native {
                return Err(ConfigError::InvalidValue {
                    field: "backlog.dependency_source".to_string(),
                    message: format!(
                        "'{}' is not supported with backlog.backend 'project_v2' (must be 'native')",
                        self.backlog.dependency_source
                    ),
                });
            }
        }
        for (kind, issue_type) in &self.backlog.issue_types.followup_map {
            if kind.trim().is_empty() || issue_type.trim().is_empty() {
                return Err(ConfigError::InvalidValue {
                    field: "backlog.issue_types.followup_map".to_string(),
                    message: "follow-up kind keys and Issue Type names must not be empty"
                        .to_string(),
                });
            }
        }

        if self.models.default.trim().is_empty() {
            return Err(ConfigError::InvalidValue {
                field: "models.default".to_string(),
                message: "must not be empty".to_string(),
            });
        }
        self.decomposition.validate()?;
        self.security_review.validate()?;
        for (name, model) in ReasoningStage::all()
            .map(|stage| (stage.as_str(), self.models.stage_override(stage)))
            .chain([
                ("security_scan", self.models.security_scan.as_deref()),
                ("security_verify", self.models.security_verify.as_deref()),
            ])
        {
            if let Some(model) = model
                && model.trim().is_empty()
            {
                return Err(ConfigError::InvalidValue {
                    field: format!("models.{name}"),
                    message: "must not be empty when specified".to_string(),
                });
            }
        }

        require_positive_u64("polling.interval_seconds", self.polling.interval_seconds)?;
        require_positive_u64(
            "polling.ci_poll_interval_seconds",
            self.polling.ci_poll_interval_seconds,
        )?;
        require_positive_u64(
            "polling.ci_timeout_seconds",
            self.polling.ci_timeout_seconds,
        )?;
        require_positive_u64(
            "polling.review_claim_timeout_seconds",
            self.polling.review_claim_timeout_seconds,
        )?;
        require_positive_u64(
            "polling.blocking_reviewer_timeout_seconds",
            self.polling.blocking_reviewer_timeout_seconds,
        )?;

        require_positive_u64(
            "checks.local_timeout_seconds",
            self.checks.local_timeout_seconds,
        )?;
        self.checks.github_check_runs.validate()?;
        self.reconciliation
            .validate(self.checks.include_commit_statuses)?;
        self.checks.test_validity.validate()?;

        if !(1..=2).contains(&self.review.required_approvals) {
            return Err(ConfigError::InvalidValue {
                field: "review.required_approvals".to_string(),
                message: "must be 1 or 2".to_string(),
            });
        }

        require_positive_u32(
            "limits.max_active_issues_per_agent",
            self.limits.max_active_issues_per_agent,
        )?;
        require_positive_u32(
            "limits.max_active_backlog_items",
            self.limits.max_active_backlog_items,
        )?;
        require_positive_u32("limits.max_review_rounds", self.limits.max_review_rounds)?;
        require_positive_u32(
            "limits.max_review_failures",
            self.limits.max_review_failures,
        )?;
        if let Some(credits) = self.limits.max_credits_per_issue {
            require_positive_f64("limits.max_credits_per_issue", credits)?;
        }

        let interval = self.locks.runner_lease_renew_interval_seconds;
        let ttl = crate::runner_lease::effective_ttl_seconds(self.locks.runner_lease_ttl_seconds);
        require_positive_u64("locks.runner_lease_renew_interval_seconds", interval)?;
        if interval.saturating_mul(2) >= ttl {
            return Err(ConfigError::InvalidValue {
                field: "locks.runner_lease_renew_interval_seconds".to_string(),
                message: format!(
                    "must be strictly below half the effective runner lease TTL ({ttl}s)"
                ),
            });
        }
        if interval.saturating_add(self.locks.min_remaining_ttl_seconds) >= ttl {
            return Err(ConfigError::InvalidValue {
                field: "locks.min_remaining_ttl_seconds".to_string(),
                message: "must leave time for runner lease renewal before expiry".to_string(),
            });
        }
        require_positive_u64("locks.backlog_ttl_seconds", self.locks.backlog_ttl_seconds)?;
        require_positive_u32(
            "locks.max_acquire_attempts",
            self.locks.max_acquire_attempts,
        )?;
        require_positive_u64("locks.initial_backoff_ms", self.locks.initial_backoff_ms)?;
        if self.locks.max_backoff_ms < self.locks.initial_backoff_ms {
            return Err(ConfigError::InvalidValue {
                field: "locks.max_backoff_ms".to_string(),
                message: "must be >= locks.initial_backoff_ms".to_string(),
            });
        }
        if self.locks.min_remaining_ttl_seconds >= self.locks.backlog_ttl_seconds {
            return Err(ConfigError::InvalidValue {
                field: "locks.min_remaining_ttl_seconds".to_string(),
                message: "must be < locks.backlog_ttl_seconds".to_string(),
            });
        }

        for pattern in &self.merge.require_human_paths {
            Glob::new(pattern).map_err(|e| ConfigError::InvalidValue {
                field: "merge.require_human_paths".to_string(),
                message: format!("invalid glob pattern '{pattern}': {e}"),
            })?;
        }

        if let Some(credits) = self.copilot.max_ai_credits {
            require_positive_f64("copilot.max_ai_credits", credits)?;
        }
        require_positive_u32(
            "copilot.max_consecutive_identical_tool_failures",
            self.copilot.max_consecutive_identical_tool_failures,
        )?;

        if self.prompts.dir.trim().is_empty() {
            return Err(ConfigError::InvalidValue {
                field: "prompts.dir".to_string(),
                message: "must not be empty".to_string(),
            });
        }
        require_positive_usize(
            "prompts.budgets.issue_body_bytes",
            self.prompts.budgets.issue_body_bytes,
        )?;
        require_positive_usize(
            "prompts.budgets.comments_bytes",
            self.prompts.budgets.comments_bytes,
        )?;
        require_positive_usize(
            "prompts.budgets.adrs_bytes",
            self.prompts.budgets.adrs_bytes,
        )?;
        require_positive_usize(
            "prompts.budgets.scoped_guides_bytes",
            self.prompts.budgets.scoped_guides_bytes,
        )?;
        require_positive_usize(
            "prompts.budgets.pr_diff_bytes",
            self.prompts.budgets.pr_diff_bytes,
        )?;
        require_positive_usize(
            "prompts.budgets.security_diff_bytes",
            self.prompts.budgets.security_diff_bytes,
        )?;
        require_positive_usize(
            "prompts.budgets.ci_logs_bytes",
            self.prompts.budgets.ci_logs_bytes,
        )?;
        require_positive_usize(
            "prompts.budgets.total_prompt_bytes",
            self.prompts.budgets.total_prompt_bytes,
        )?;

        require_positive_u64(
            "timeouts.security_scan_seconds",
            self.timeouts.security_scan_seconds,
        )?;
        require_positive_u64(
            "timeouts.security_verify_seconds",
            self.timeouts.security_verify_seconds,
        )?;
        for stage in ReasoningStage::all() {
            require_positive_u64(
                &format!("timeouts.{}_seconds", stage.as_str()),
                self.timeouts.for_stage(stage),
            )?;
        }

        if self.observability.metrics_sink == MetricsSink::Jsonl
            && self.observability.metrics_file.is_none()
        {
            return Err(ConfigError::InvalidValue {
                field: "observability.metrics_file".to_string(),
                message: "required when observability.metrics_sink is 'jsonl'".to_string(),
            });
        }

        for (category, patterns) in [
            ("build", &self.observability.command_patterns.build),
            ("test", &self.observability.command_patterns.test),
            ("check", &self.observability.command_patterns.check),
        ] {
            for pat in patterns {
                Regex::new(pat).map_err(|e| ConfigError::InvalidValue {
                    field: format!("observability.command_patterns.{category}"),
                    message: format!("invalid regex '{pat}': {e}"),
                })?;
            }
        }

        if self.observability.telemetry_batch_size == 0 {
            return Err(ConfigError::InvalidValue {
                field: "observability.telemetry_batch_size".to_string(),
                message: "must be greater than 0".to_string(),
            });
        }
        require_positive_u64(
            "observability.telemetry_flush_interval_ms",
            self.observability.telemetry_flush_interval_ms,
        )?;
        if self.observability.telemetry_buffer_capacity == 0 {
            return Err(ConfigError::InvalidValue {
                field: "observability.telemetry_buffer_capacity".to_string(),
                message: "must be greater than 0".to_string(),
            });
        }

        if let Some(api_url) = &self.observability.telemetry_api_url {
            let parsed = url::Url::parse(api_url).map_err(|e| ConfigError::InvalidValue {
                field: "observability.telemetry_api_url".to_string(),
                message: format!("invalid URL '{api_url}': {e}"),
            })?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err(ConfigError::InvalidValue {
                    field: "observability.telemetry_api_url".to_string(),
                    message: format!(
                        "must be an absolute http:// or https:// URL, got '{api_url}'"
                    ),
                });
            }
            if self.observability.heartbeat_interval_seconds < 5 {
                return Err(ConfigError::InvalidValue {
                    field: "observability.heartbeat_interval_seconds".to_string(),
                    message: format!(
                        "must be >= 5 seconds when observability.telemetry_api_url is configured (got {})",
                        self.observability.heartbeat_interval_seconds
                    ),
                });
            }
        }

        Ok(())
    }

    /// Checks `runner.min_version` against the running binary's `SemVer`.
    pub fn check_runner_min_version(&self, current: &Version) -> Result<(), ConfigError> {
        if let Some(required) = &self.runner.min_version
            && current < required
        {
            return Err(ConfigError::RunnerVersionTooOld {
                current: current.clone(),
                required: required.clone(),
            });
        }
        Ok(())
    }

    pub fn sandbox_for_stage(&self, stage: ReasoningStage) -> bool {
        self.copilot.sandbox || !matches!(stage, ReasoningStage::Delivery(_))
    }

    pub fn resolved_model(&self, stage: impl Into<ReasoningStage>) -> &str {
        self.models.resolve(stage)
    }

    pub fn resolved_reasoning_effort(
        &self,
        stage: impl Into<ReasoningStage>,
    ) -> Option<ReasoningEffort> {
        self.reasoning_effort.resolve(stage)
    }

    pub fn resolved_context_tier(&self, stage: impl Into<ReasoningStage>) -> Option<ContextTier> {
        match stage.into() {
            ReasoningStage::Delivery(stage) => self.context_tier.resolve(stage),
            ReasoningStage::Decomposition | ReasoningStage::DecompositionCritique => {
                self.context_tier.default
            }
        }
    }

    pub fn decomposition_diversity_warning(&self) -> Option<String> {
        let draft = self.resolved_model(ReasoningStage::Decomposition);
        let critique = self.resolved_model(ReasoningStage::DecompositionCritique);
        (self.decomposition.mode != DecompositionMode::Off &&
            self.decomposition.require_critique && model_family(draft) == model_family(critique))
            .then(|| format!("decomposition model '{draft}' and decomposition_critique model '{critique}' share a model family; ADR 0011 recommends independent families"))
    }

    /// Builds an ADR 0016 [`TrustedActorPolicy`] for `self_login` using the resolved
    /// `agents.trusted_logins` pool allowlist.
    pub fn trusted_actor_policy(&self, self_login: &str) -> TrustedActorPolicy {
        TrustedActorPolicy::new(self_login, &self.agents.trusted_logins)
    }

    /// Checks ADR 0002 Section 2 cross-model family diversity between `implementation` and `review`.
    pub fn check_model_diversity(&self) -> Option<ModelDiversityWarning> {
        let impl_model = self.resolved_model(Stage::Implementation);
        let review_model = self.resolved_model(Stage::Review);
        let impl_family = model_family(impl_model);
        let review_family = model_family(review_model);
        if impl_family == review_family {
            Some(ModelDiversityWarning {
                implementation_model: impl_model.to_string(),
                review_model: review_model.to_string(),
                family: impl_family,
            })
        } else {
            None
        }
    }
}

/// Normalizes a model identifier into its canonical model family name.
pub fn model_family(model: &str) -> String {
    let normalized = model.trim().to_ascii_lowercase();
    let tail = normalized
        .rsplit_once('/')
        .map_or(normalized.as_str(), |(_, rhs)| rhs);

    if tail.starts_with("claude") {
        "claude".to_string()
    } else if tail.starts_with("gemini") {
        "gemini".to_string()
    } else if tail.starts_with("gpt")
        || tail.starts_with("o1")
        || tail.starts_with("o3")
        || tail.starts_with("o4")
        || tail.starts_with("codex")
    {
        "openai".to_string()
    } else if tail.starts_with("grok") {
        "grok".to_string()
    } else if tail.starts_with("mai") {
        "mai".to_string()
    } else if tail.starts_with("llama") {
        "llama".to_string()
    } else if tail.starts_with("mistral") || tail.starts_with("codestral") {
        "mistral".to_string()
    } else if tail.starts_with("deepseek") {
        "deepseek".to_string()
    } else if tail.starts_with("qwen") {
        "qwen".to_string()
    } else {
        tail.split(['-', '_', '.'])
            .next()
            .unwrap_or(tail)
            .to_string()
    }
}

pub fn validate_repo_slug(repo: &str) -> Result<(), ConfigError> {
    let trimmed = repo.trim();
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() != 2
        || parts[0].is_empty()
        || parts[1].is_empty()
        || parts.iter().any(|p| {
            p.chars()
                .any(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        })
    {
        return Err(ConfigError::InvalidValue {
            field: "repo".to_string(),
            message: format!("expected '<owner>/<name>', got '{repo}'"),
        });
    }
    Ok(())
}

/// Normalizes and validates a single GitHub login for `agents.trusted_logins` (ADR 0016).
///
/// Trims whitespace, strips an optional single leading `@`, lowercases ASCII, and enforces
/// GitHub login syntax (`[A-Za-z0-9-]`, max 39 chars, optional `[bot]`, no `--` double hyphens).
pub fn normalize_trusted_login(field: &str, raw: &str) -> Result<String, ConfigError> {
    let trimmed = raw.trim();
    let without_at = trimmed.strip_prefix('@').unwrap_or(trimmed);
    let normalized = without_at.to_ascii_lowercase();
    if normalized.is_empty() || normalized.contains("--") || !is_valid_github_login(&normalized) {
        return Err(ConfigError::InvalidValue {
            field: field.to_string(),
            message: format!(
                "invalid GitHub login '{raw}' (expected '[A-Za-z0-9-]', max 39 chars, no '--', optional '[bot]')"
            ),
        });
    }
    Ok(normalized)
}

fn normalize_trusted_logins(field: &str, logins: &[String]) -> Result<Vec<String>, ConfigError> {
    let mut seen = BTreeSet::new();
    let mut normalized = Vec::with_capacity(logins.len());
    for raw in logins {
        let login = normalize_trusted_login(field, raw)?;
        if seen.insert(login.clone()) {
            normalized.push(login);
        }
    }
    Ok(normalized)
}

pub fn parse_trusted_agent_logins_csv(field: &str, raw: &str) -> Result<Vec<String>, ConfigError> {
    let parts: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    if parts.is_empty() {
        return Err(ConfigError::InvalidValue {
            field: field.to_string(),
            message: "must contain at least one valid GitHub login when set".to_string(),
        });
    }
    normalize_trusted_logins(field, &parts)
}

fn non_empty(val: Option<String>) -> Option<String> {
    val.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn require_positive_u64(field: &str, value: u64) -> Result<(), ConfigError> {
    if value == 0 {
        return Err(ConfigError::InvalidValue {
            field: field.to_string(),
            message: "must be > 0".to_string(),
        });
    }
    Ok(())
}

fn require_positive_u32(field: &str, value: u32) -> Result<(), ConfigError> {
    if value == 0 {
        return Err(ConfigError::InvalidValue {
            field: field.to_string(),
            message: "must be > 0".to_string(),
        });
    }
    Ok(())
}

fn require_positive_usize(field: &str, value: usize) -> Result<(), ConfigError> {
    if value == 0 {
        return Err(ConfigError::InvalidValue {
            field: field.to_string(),
            message: "must be > 0".to_string(),
        });
    }
    Ok(())
}

fn require_positive_f64(field: &str, value: f64) -> Result<(), ConfigError> {
    if !value.is_finite() || value <= 0.0 {
        return Err(ConfigError::InvalidValue {
            field: field.to_string(),
            message: "must be a finite positive number".to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn security_review_is_opt_in_and_inherits_models() {
        let load = |settings: &str| {
            FabricaConfig::load_from_yaml_str(
                Some(&format!("version: 1\n{settings}")),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
        };
        let cfg = load("models: {default: draft, review: peer}").unwrap();
        assert!(!cfg.security_review.enabled);
        assert!(cfg.security_review.redact_public_logs);
        assert_eq!(cfg.models.security_scan_model(), "draft");
        assert_eq!(cfg.models.security_verify_model(), "peer");
        assert_eq!(cfg.prompts.budgets.security_diff_bytes, 65_536);
        let yaml = r"
security_review:
  enabled: true
  schedule: {interval_hours: null, on_release_tag: true}
  max_findings_per_run: 10
models: {security_scan: first, security_verify: second}
reasoning_effort: {security_scan: low, security_verify: high}
timeouts: {security_verify_seconds: 120}
prompts: {budgets: {security_diff_bytes: 4096}}";
        let cfg = load(yaml).unwrap();
        assert!(cfg.security_review.enabled);
        assert_eq!(cfg.security_review.schedule.interval_hours, None);
        assert_eq!(cfg.security_review.schedule.min_interval_hours, 24);
        assert_eq!(cfg.models.security_scan_model(), "first");
        assert_eq!(cfg.models.security_verify_model(), "second");
        assert_eq!(
            cfg.reasoning_effort.security_verify,
            Some(ReasoningEffort::High)
        );
        assert_eq!(cfg.timeouts.security_scan_seconds, 900);
        assert_eq!(cfg.timeouts.security_verify_seconds, 120);
        assert_eq!(cfg.prompts.budgets.security_diff_bytes, 4096);
        let fallback = FabricaConfig::load_from_yaml_str_with_trust_source(
            Some(&format!("version: 1\n{yaml}")),
            ConfigTrustSource::UntrustedLocalFallback,
            &EnvOverrides::default(),
            &CliOverrides {
                model: Some("override".into()),
                reasoning_effort: Some(ReasoningEffort::Medium),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!fallback.security_review.enabled);
        assert_eq!(fallback.models.security_scan_model(), "override");
        assert_eq!(fallback.models.security_verify_model(), "override");
        assert_eq!(fallback.reasoning_effort.security_scan, None);
        assert_eq!(fallback.reasoning_effort.security_verify, None);
        for invalid in [
            "security_review: {max_findings_per_run: 11}",
            "security_review: {schedule: {release_tag_pattern: '['}}",
            "security_review: {schedule: {min_interval_hours: 0}}",
            "security_review: {max_credits_per_run: -1}",
            "timeouts: {security_scan_seconds: 0}",
            "models: {security_verify: ' '}",
            "prompts: {budgets: {security_diff_bytes: 0}}",
        ] {
            assert!(load(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn security_review_checks_disclosure_against_live_visibility() {
        use RepositoryVisibility::{Private, Public};
        let mut cfg = SecurityReviewConfig::default();
        cfg.validate_visibility(Public).unwrap();
        cfg.validate_visibility(Private).unwrap();
        cfg.disclosure_mode = DisclosureMode::IssueOnly;
        assert!(cfg.validate_visibility(Public).is_err());
        cfg.validate_visibility(Private).unwrap();
        cfg.disclosure_mode = DisclosureMode::AdvisoryOnly;
        cfg.validate_visibility(Public).unwrap();
        assert!(cfg.validate_visibility(Private).is_err());
        cfg.disclosure_mode = DisclosureMode::Auto;
        cfg.private_repo_use_issues = false;
        assert!(cfg.validate_visibility(Private).is_err());
    }

    #[test]
    fn decomposition_defaults_and_guardrails() {
        let load = |settings: &str| {
            FabricaConfig::load_from_yaml_str(
                Some(&format!("version: 1\n{settings}")),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
        };
        let cfg = load("").unwrap();
        let d = &cfg.decomposition;
        assert_eq!(d.mode, DecompositionMode::Off);
        assert_eq!((d.min_children, d.max_children, d.max_depth), (2, 5, 1));
        assert!(d.require_critique);
        assert_eq!(
            (
                d.max_critique_rounds,
                d.max_proposals_per_issue,
                d.max_credits
            ),
            (1, 2, None)
        );
        assert_eq!(cfg.timeouts.decomposition_seconds, 600);
        assert_eq!(cfg.timeouts.decomposition_critique_seconds, 300);
        let cfg = load("decomposition: {mode: auto, max_children: 8, max_depth: 2, max_critique_rounds: 2}\nmodels: {review: synthetic-review, decomposition_critique: null}").unwrap();
        assert_eq!(
            cfg.resolved_model(ReasoningStage::DecompositionCritique),
            "synthetic-review"
        );
        assert_eq!(
            cfg.resolved_model(ReasoningStage::Decomposition),
            cfg.models.default
        );
        assert!(cfg.decomposition_diversity_warning().is_none());
        let mut same_family =
            load("decomposition: {mode: manual, native_sub_issues: false}\nmodels: {review: null}")
                .unwrap();
        assert_eq!(same_family.decomposition.mode, DecompositionMode::Manual);
        assert!(!same_family.decomposition.native_sub_issues);
        assert!(same_family.decomposition_diversity_warning().is_some());
        same_family.decomposition.require_critique = false;
        assert!(same_family.decomposition_diversity_warning().is_none());
        for field in [
            "mode: unknown",
            "min_children: 1",
            "min_children: 6",
            "max_children: 9",
            "max_depth: 0",
            "max_depth: 3",
            "max_critique_rounds: 3",
            "max_proposals_per_issue: 0",
            "max_credits: .nan",
            "max_credits: -1",
        ] {
            assert!(
                load(&format!("decomposition: {{{field}}}")).is_err(),
                "{field}"
            );
        }
        assert!(load("timeouts: {decomposition_critique_seconds: 0}").is_err());
    }

    #[test]
    fn native_sub_issues_default_on_and_accept_a_boolean_override() {
        let load = |yaml: &str| {
            FabricaConfig::load_from_yaml_str(
                Some(yaml),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
            .map(|cfg| cfg.decomposition.native_sub_issues)
        };
        assert!(load("version: 1").unwrap());
        assert!(load("version: 1\ndecomposition: {}").unwrap());
        assert!(!load("version: 1\ndecomposition:\n  native_sub_issues: false").unwrap());
        assert!(load("version: 1\ndecomposition:\n  native_sub_issues: invalid").is_err());
    }

    #[test]
    fn stage5c_unsupported_verification_cannot_be_silently_disabled() {
        let load = |mode: &str| {
            FabricaConfig::load_from_yaml_str(
                Some(&format!(
                    "version: 1\nchecks:\n  local_command: null\n  test_validity: {{mode: {mode}}}"
                )),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
        };
        assert!(load("off").is_ok());
        for mode in ["advisory", "enforce", "invalid"] {
            assert!(load(mode).is_err());
        }
        let suite = "suites: [{id: rust-nextest, package: sample, test_path: tests/regression.rs}]";
        assert!(load(&format!("advisory, {suite}")).is_ok());
        for invalid in [
            format!("enforce, {suite}"),
            format!("advisory, {suite}, flake_reruns: 6"),
            format!("advisory, {suite}, timeout_seconds: 0"),
            format!("advisory, {}", suite.replace("rust-nextest", "other")),
            format!("advisory, {}", suite.replace("tests/", "../tests/")),
            format!("advisory, {}", suite.replace("tests/", "src/")),
            format!("advisory, {suite}, run_command: [sh]"),
        ] {
            assert!(load(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn reconciliation_requires_explicit_ci_for_writes_and_defaults_off() {
        let load = |yaml: &str| {
            FabricaConfig::load_from_yaml_str(
                Some(yaml),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
        };
        for yaml in ["version: 1", "version: 1\nreconciliation: {mode: off}"] {
            assert_eq!(
                load(yaml).unwrap().reconciliation.mode,
                ReconciliationMode::Off
            );
        }
        assert_eq!(
            load("version: 1\nreconciliation: {mode: observe}")
                .unwrap()
                .reconciliation
                .mode,
            ReconciliationMode::Observe
        );
        for invalid in ["enabled", "write", "invalid"] {
            assert!(load(&format!("version: 1\nreconciliation: {{mode: {invalid}}}")).is_err());
        }
        for ci in ["none", "[{kind: check_run, name: build}]"] {
            let yaml = format!("version: 1\nreconciliation: {{mode: enabled, ci: {ci}}}");
            assert!(load(&yaml).is_ok());
        }
        let yaml = "version: 1\nreconciliation: {mode: observe, ci: none}";
        let trusted = load(yaml).unwrap().reconciliation;
        assert_eq!(trusted.mode, ReconciliationMode::Observe);
        assert_eq!(trusted.ci, Some(ReviewCiPolicy::None));
        let fallback = FabricaConfig::load_from_yaml_str_with_trust_source(
            Some(yaml),
            ConfigTrustSource::UntrustedLocalFallback,
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(fallback.reconciliation, ReconciliationConfig::default());
    }

    #[test]
    fn review_ci_policy_checks_sources_names_and_onboarding_requirements() {
        let load = |ci: &str, extra: &str| {
            FabricaConfig::load_from_yaml_str(
                Some(&format!("version: 1\nreconciliation:\n  ci: {ci}\n{extra}")),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
        };
        let required = "# Fabrica required CI contexts: [\"Build\", \"fabrica/local-check\"]";
        let build = "{kind: check_run, name: build}";
        let status = "{kind: commit_status, name: Build}";
        assert!(load(&format!("[{build}, {status}]"), required).is_ok());
        assert_eq!(
            load("none", "").unwrap().reconciliation.ci,
            Some(ReviewCiPolicy::None)
        );
        assert!(load("none", required).is_err());
        assert!(
            load(
                &format!("[{status}]"),
                "checks: {include_commit_statuses: false}"
            )
            .is_err()
        );
        for invalid in [
            "[]",
            "off",
            "[{kind: check_run, name: '  '}]",
            "[{kind: check_run, name: fabrica/local-check}]",
            "[{kind: check_run, name: Build}, {kind: check_run, name: ' BUILD '}]",
        ] {
            assert!(load(invalid, "").is_err(), "{invalid}");
        }
    }

    #[test]
    fn github_check_runs_default_and_validate_partial_overrides() {
        let load = |settings: &str| {
            FabricaConfig::load_from_yaml_str(
                Some(&format!(
                    "version: 1\nchecks:\n  github_check_runs: {{{settings}}}\n"
                )),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
        };
        let defaults = load("").unwrap().checks.github_check_runs;
        assert_eq!(defaults.mode, GitHubCheckRunsMode::Auto);
        assert!(defaults.annotations);
        assert_eq!(defaults.max_annotations, 50);
        assert_eq!(
            load("mode: off").unwrap().checks.github_check_runs.mode,
            GitHubCheckRunsMode::Off
        );
        let custom = load("mode: enforce, annotations: false, max_annotations: 100")
            .unwrap()
            .checks
            .github_check_runs;
        assert_eq!(custom.mode, GitHubCheckRunsMode::Enforce);
        assert!(!custom.annotations);
        assert_eq!(custom.max_annotations, 100);
        assert!(load("max_annotations: 1").is_ok());
        for invalid in [
            "mode: enabled",
            "max_annotations: 0",
            "max_annotations: 101",
            "annotations: 1",
        ] {
            assert!(load(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn draft_review_settings_preserve_legacy_yaml_and_accept_explicit_overrides() {
        let load = |review: &str| {
            FabricaConfig::load_from_yaml_str(
                Some(&format!("version: 1\nreview: {{ {review} }}\n")),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
            .map(|cfg| cfg.review)
        };
        let legacy = load("wait_for_ci: false, required_approvals: 2").unwrap();
        assert!(!legacy.wait_for_ci);
        assert_eq!(legacy.required_approvals, 2);
        assert!(legacy.draft_pr_lifecycle);
        assert_eq!(legacy.request_human_reviewers, HumanReviewRequestMode::All);
        assert!(legacy.auto_apply_peer_suggestions);

        for (value, mode) in [
            ("all", HumanReviewRequestMode::All),
            ("handoff_only", HumanReviewRequestMode::HandoffOnly),
            ("off", HumanReviewRequestMode::Off),
        ] {
            let review = load(&format!(
                "draft_pr_lifecycle: false, request_human_reviewers: {value}, auto_apply_peer_suggestions: false"
            ))
            .unwrap();
            assert!(!review.draft_pr_lifecycle);
            assert_eq!(review.request_human_reviewers, mode);
            assert!(!review.auto_apply_peer_suggestions);
        }
        assert!(load("request_human_reviewers: sometimes").is_err());
    }

    #[test]
    fn merge_policies_preserve_legacy_settings_and_round_trip_independently() {
        let load = |yaml: Option<&str>| {
            FabricaConfig::load_from_yaml_str(
                yaml,
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
            .map(|cfg| cfg.merge)
        };
        for yaml in [None, Some("version: 1"), Some("version: 1\nmerge: {}")] {
            let merge = load(yaml).unwrap();
            assert_eq!(merge, MergeConfig::default());
            assert_eq!(merge.mode, MergeMode::Direct);
            assert_eq!(merge.update_branch, BranchUpdatePolicy::Local);
        }

        for (mode, expected_mode) in [
            ("", MergeMode::Direct),
            ("mode: direct,", MergeMode::Direct),
            ("mode: auto_merge,", MergeMode::AutoMerge),
            ("mode: merge_queue,", MergeMode::MergeQueue),
        ] {
            for (update, expected_update) in [
                ("", BranchUpdatePolicy::Local),
                ("update_branch: local,", BranchUpdatePolicy::Local),
                (
                    "update_branch: server_first,",
                    BranchUpdatePolicy::ServerFirst,
                ),
            ] {
                for strategy in [
                    MergeStrategy::Squash,
                    MergeStrategy::Merge,
                    MergeStrategy::Rebase,
                ] {
                    let yaml = format!(
                        "version: 1\nmerge: {{{mode} {update} strategy: {}, delete_branch: false, require_human_paths: ['policy/**']}}",
                        serde_json::json!(strategy)
                    );
                    let merge = load(Some(&yaml)).unwrap();
                    assert_eq!(merge.mode, expected_mode);
                    assert_eq!(merge.update_branch, expected_update);
                    assert_eq!(merge.strategy, strategy);
                    assert!(!merge.delete_branch);
                    assert_eq!(merge.require_human_paths, ["policy/**"]);
                    assert_eq!(
                        merge.check_runner_support().is_ok(),
                        expected_mode == MergeMode::Direct
                            && expected_update == BranchUpdatePolicy::Local
                    );
                    let serialized = format!("version: 1\nmerge: {}", serde_json::json!(merge));
                    assert_eq!(load(Some(&serialized)).unwrap(), merge);
                }
            }
        }
        for setting in [
            "mode: auto-merge",
            "mode: queue",
            "mode: null",
            "update_branch: server-first",
            "update_branch: remote",
            "update_branch: null",
        ] {
            assert!(
                matches!(
                    load(Some(&format!("version: 1\nmerge: {{{setting}}}"))),
                    Err(ConfigError::Yaml(_))
                ),
                "{setting}"
            );
        }
    }

    #[test]
    fn merge_policy_checks_target_without_selecting_a_different_mode() {
        let mut merge = MergeConfig::default();
        let mut target = MergeTargetCapabilities {
            allowed_methods: vec![MergeStrategy::Squash],
            protected: true,
            auto_merge_enabled: false,
            required_queue: None,
            api_supported: true,
            actor_permitted: true,
        };
        assert!(merge.check_target(&target).is_ok());
        assert!(
            merge
                .check_target(&MergeTargetCapabilities {
                    api_supported: false,
                    ..target.clone()
                })
                .is_err()
        );
        assert!(
            merge
                .check_target(&MergeTargetCapabilities {
                    actor_permitted: false,
                    ..target.clone()
                })
                .is_err()
        );
        merge.strategy = MergeStrategy::Merge;
        assert!(merge.check_target(&target).is_err());
        merge.strategy = MergeStrategy::Squash;
        merge.mode = MergeMode::AutoMerge;
        assert!(merge.check_target(&target).is_err());
        target.auto_merge_enabled = true;
        assert!(merge.check_target(&target).is_ok());
        target.protected = false;
        assert!(merge.check_target(&target).is_err());
        target.protected = true;
        merge.mode = MergeMode::MergeQueue;
        assert!(merge.check_target(&target).is_err());
        target.required_queue = Some(MergeQueueRequirements {
            method: MergeStrategy::Squash,
            all_green: true,
            group_ci_covered: true,
        });
        assert!(merge.check_target(&target).is_ok());
        for mode in [MergeMode::Direct, MergeMode::AutoMerge] {
            merge.mode = mode;
            assert!(merge.check_target(&target).is_err());
        }
        merge.mode = MergeMode::MergeQueue;
        for (method, all_green, group_ci_covered) in [
            (MergeStrategy::Rebase, true, true),
            (MergeStrategy::Squash, false, true),
            (MergeStrategy::Squash, true, false),
        ] {
            target.required_queue = Some(MergeQueueRequirements {
                method,
                all_green,
                group_ci_covered,
            });
            assert!(merge.check_target(&target).is_err());
        }
    }

    #[test]
    fn runner_lease_can_be_disabled_in_yaml_or_overridden_by_the_environment() {
        let yaml = "version: 1\nlocks:\n  runner_lease_enabled: false\n";
        let load = |yaml, env| {
            FabricaConfig::load_from_yaml_str(yaml, &env, &CliOverrides::default())
                .unwrap()
                .locks
                .runner_lease_enabled
        };
        assert!(!load(Some(yaml), EnvOverrides::default()));
        for enabled in [true, false] {
            let env = EnvOverrides::from_lookup(|key| {
                (key == "FABRICA_RUNNER_LEASE_ENABLED").then(|| enabled.to_string())
            })
            .unwrap();
            assert_eq!(load(enabled.then_some(yaml), env), enabled);
        }
    }

    #[test]
    fn runner_lease_interval_must_be_positive_and_below_half_the_clamped_ttl() {
        for (ttl, interval, valid) in [
            (180, 0, false),
            (180, 90, false),
            (180, 91, false),
            (181, 90, true),
            (1, 29, true),
            (1, 30, false),
            (1000, 450, false),
            (1000, u64::MAX, false),
        ] {
            let yaml = format!(
                "version: 1\nlocks:\n  runner_lease_ttl_seconds: {ttl}\n  runner_lease_renew_interval_seconds: {interval}\n"
            );
            let result = FabricaConfig::load_from_yaml_str(
                Some(&yaml),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            );
            assert_eq!(result.is_ok(), valid, "ttl={ttl}, interval={interval}");
        }
    }

    #[test]
    fn loads_repo_config_yml_cleanly() {
        let yaml = include_str!("../../../.fabrica/config.yml");
        let cfg = FabricaConfig::load_from_yaml_str(
            Some(yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .expect("repo .fabrica/config.yml should load");

        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.repo, None);
        assert_eq!(cfg.backlog.label, "fabrica:backlog");
        assert_eq!(cfg.backlog.issue, None);
        assert_eq!(cfg.decomposition.mode, DecompositionMode::Auto);
        assert_eq!(cfg.resolved_model(Stage::Implementation), "gpt-6.3-astra");
        assert_eq!(cfg.resolved_model(Stage::Review), "gemini-4-neon");
        assert!(cfg.check_model_diversity().is_none());
        assert_eq!(cfg.checks.local_command.as_deref(), Some("./tools/check"));
        assert_eq!(cfg.checks.local_timeout_seconds, 600);
        assert!(cfg.checks.include_commit_statuses);
        assert!(cfg.review.wait_for_ci);
        assert!(cfg.review.draft_pr_lifecycle);
        assert_eq!(cfg.review.required_approvals, 1);

        let workflow: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(include_str!("../../../.github/workflows/ci.yml")).unwrap();
        let jobs = workflow["jobs"].as_mapping().unwrap();
        let checks: BTreeSet<_> = jobs
            .values()
            .map(|job| CiContext {
                kind: CiCheckKind::CheckRun,
                name: job["name"].as_str().unwrap().to_ascii_lowercase(),
            })
            .collect();
        assert!(
            cfg.reconciliation.satisfied_by(&checks),
            "the CI workflow must provide every configured promotion check"
        );
        for job in &checks {
            let mut partial = checks.clone();
            partial.remove(job);
            assert!(
                !cfg.reconciliation.satisfied_by(&partial),
                "promotion must wait for {}",
                job.name
            );
        }

        assert_eq!(cfg.limits.max_active_issues_per_agent, 2);
        assert_eq!(cfg.limits.max_active_backlog_items, 6);
        assert_eq!(cfg.limits.max_review_failures, 3);
        assert_eq!(cfg.locks.initial_backoff_ms, 500);
        assert_eq!(cfg.locks.max_verify_retries, 1);
        assert_eq!(cfg.merge.strategy, MergeStrategy::Squash);
        assert_eq!(cfg.merge.mode, MergeMode::Direct);
        assert_eq!(cfg.merge.update_branch, BranchUpdatePolicy::Local);
        let gate = crate::completion::evaluate_human_merge_gate(
            &[
                "AGENTS.md".to_string(),
                "docs/AGENTS.md".to_string(),
                "tools/check".to_string(),
                "tools/tests/check-adr.sh".to_string(),
                "tools/tests/nested/helper.sh".to_string(),
                "tools/cli".to_string(),
                "crates/fabrica-core/prompts/review.md".to_string(),
                "deploy/Dockerfile".to_string(),
                ".github/instructions/rust.instructions.md".to_string(),
                "crates/fabrica-agent/src/runner.rs".to_string(),
            ],
            &cfg.merge.require_human_paths,
            &[],
            &[],
        );
        assert!(gate.requires_human_merge);
        assert_eq!(
            gate.matched_paths,
            vec![
                ".github/instructions/rust.instructions.md",
                "AGENTS.md",
                "crates/fabrica-core/prompts/review.md",
                "deploy/Dockerfile",
                "docs/AGENTS.md",
                "tools/check",
                "tools/tests/check-adr.sh",
                "tools/tests/nested/helper.sh",
            ]
        );
        assert!(cfg.copilot.sandbox);
        assert_eq!(cfg.prompts.budgets.scoped_guides_bytes, 32_768);
        assert_eq!(cfg.timeouts.implementation_seconds, 1800);
        assert_eq!(cfg.timeouts.for_stage(Stage::Review), 1800);
        assert_eq!(cfg.polling.review_claim_timeout_seconds, 2100);
        assert_eq!(cfg.timeouts.feedback_seconds, 1800);
        assert_eq!(cfg.timeouts.for_stage(Stage::Feedback), 1800);
        assert_eq!(cfg.observability.log_format, LogFormat::Json);
    }

    #[test]
    fn review_timeouts_default_to_30_and_35_minutes_and_allow_overrides() {
        for yaml in ["version: 1\n", include_str!("../templates/config.yml")] {
            let cfg = FabricaConfig::load_from_yaml_str(
                Some(yaml),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
            .unwrap();
            assert_eq!(cfg.timeouts.for_stage(Stage::Review), 1800);
            assert_eq!(cfg.polling.review_claim_timeout_seconds, 2100);
        }

        let yaml = "
version: 1
timeouts:
  review_seconds: 1200
polling:
  review_claim_timeout_seconds: 1800
";
        let cfg = FabricaConfig::load_from_yaml_str(
            Some(yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.timeouts.for_stage(Stage::Review), 1200);
        assert_eq!(cfg.polling.review_claim_timeout_seconds, 1800);
    }

    #[test]
    fn feedback_timeout_defaults_to_1800_and_matches_template() {
        let default_cfg = FabricaConfig::default();
        assert_eq!(default_cfg.timeouts.feedback_seconds, 1800);
        assert_eq!(default_cfg.timeouts.for_stage(Stage::Feedback), 1800);

        let template_cfg = FabricaConfig::load_from_yaml_str(
            Some(include_str!("../templates/config.yml")),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .expect("starter template config.yml should load");
        assert_eq!(template_cfg.timeouts.feedback_seconds, 1800);
        assert_eq!(template_cfg.timeouts.for_stage(Stage::Feedback), 1800);

        let custom_cfg = FabricaConfig::load_from_yaml_str(
            Some("version: 1\ntimeouts:\n  feedback_seconds: 1200\n"),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .expect("custom feedback_seconds override should load");
        assert_eq!(custom_cfg.timeouts.feedback_seconds, 1200);
        assert_eq!(custom_cfg.timeouts.for_stage(Stage::Feedback), 1200);
    }

    #[test]
    fn enforces_strict_precedence_cli_over_env_over_yaml_over_defaults() {
        let yaml = "
version: 1
repo: yaml-org/yaml-repo
models:
  default: gemini-4-neon
  implementation: gpt-6.3-astra
  review: claude-opus-5.5
  feedback: gpt-5.3-codex
reasoning_effort:
  default: low
  review: high
context_tier:
  default: default
  review: long_context
limits:
  max_credits_per_issue: 12.5
copilot:
  max_ai_credits: 4.0
observability:
  log_format: json
";
        let cfg_yaml = FabricaConfig::load_from_yaml_str(
            Some(yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg_yaml.resolved_model(Stage::Readiness), "gemini-4-neon");
        assert_eq!(
            cfg_yaml.resolved_model(Stage::Implementation),
            "gpt-6.3-astra"
        );
        assert_eq!(cfg_yaml.resolved_model(Stage::Review), "claude-opus-5.5");
        assert_eq!(cfg_yaml.resolved_model(Stage::Feedback), "gpt-5.3-codex");

        let env_map: HashMap<&str, &str> = HashMap::from([
            ("FABRICA_REPO", "env-org/env-repo"),
            ("FABRICA_MODEL", "gpt-5.6-sol"),
            ("FABRICA_MODEL_REVIEW", "claude-sonnet-5.5"),
            ("FABRICA_REASONING_EFFORT", "medium"),
            ("FABRICA_REASONING_EFFORT_REVIEW", "xhigh"),
            ("FABRICA_CONTEXT_TIER", "long_context"),
            ("FABRICA_CONTEXT_TIER_REVIEW", "default"),
            ("FABRICA_MAX_AI_CREDITS", "7.5"),
            ("FABRICA_MAX_CREDITS_PER_ISSUE", "25.0"),
            ("FABRICA_LOG_FORMAT", "pretty"),
        ]);
        let env = EnvOverrides::from_lookup(|k| env_map.get(k).map(|v| (*v).to_string()))
            .expect("env overrides parse");

        // Env > YAML > defaults
        let cfg_env = FabricaConfig::load_from_yaml_str(Some(yaml), &env, &CliOverrides::default())
            .expect("config loads");
        assert_eq!(cfg_env.repo.as_deref(), Some("env-org/env-repo"));
        assert_eq!(cfg_env.resolved_model(Stage::Implementation), "gpt-5.6-sol");
        assert_eq!(cfg_env.resolved_model(Stage::Feedback), "gpt-5.6-sol");
        assert_eq!(cfg_env.resolved_model(Stage::Review), "claude-sonnet-5.5");
        assert_eq!(
            cfg_env.resolved_reasoning_effort(Stage::Implementation),
            Some(ReasoningEffort::Medium)
        );
        assert_eq!(
            cfg_env.resolved_reasoning_effort(Stage::Review),
            Some(ReasoningEffort::Xhigh)
        );
        assert_eq!(
            cfg_env.resolved_context_tier(Stage::Implementation),
            Some(ContextTier::LongContext)
        );
        assert_eq!(
            cfg_env.resolved_context_tier(Stage::Review),
            Some(ContextTier::Default)
        );
        assert_eq!(cfg_env.copilot.max_ai_credits, Some(7.5));
        assert_eq!(cfg_env.limits.max_credits_per_issue, Some(25.0));
        assert_eq!(cfg_env.observability.log_format, LogFormat::Pretty);

        // CLI > Env > YAML > defaults
        let cli = CliOverrides {
            repo: Some("cli-org/cli-repo".to_string()),
            model: Some("gemini-4-argon".to_string()),
            reasoning_effort: Some(ReasoningEffort::Max),
            context_tier: Some(ContextTier::LongContext),
            max_ai_credits: Some(9.0),
            max_credits_per_issue: Some(30.0),
            log_format: Some(LogFormat::Json),
            trusted_agent_logins: Some(vec!["cli-agent[bot]".to_string()]),
            ..Default::default()
        };
        let cfg_cli = FabricaConfig::load_from_yaml_str(Some(yaml), &env, &cli).unwrap();
        assert_eq!(cfg_cli.agents.trusted_logins, vec!["cli-agent[bot]"]);
        assert_eq!(cfg_cli.repo.as_deref(), Some("cli-org/cli-repo"));
        assert_eq!(
            cfg_cli.resolved_model(Stage::Implementation),
            "gemini-4-argon"
        );
        assert_eq!(cfg_cli.resolved_model(Stage::Review), "gemini-4-argon");
        assert_eq!(
            cfg_cli.resolved_reasoning_effort(Stage::Review),
            Some(ReasoningEffort::Max)
        );
        assert_eq!(
            cfg_cli.resolved_context_tier(Stage::Review),
            Some(ContextTier::LongContext)
        );
        assert_eq!(
            cfg_cli.resolved_context_tier(Stage::Readiness),
            Some(ContextTier::LongContext)
        );
        assert_eq!(cfg_cli.copilot.max_ai_credits, Some(9.0));
        assert_eq!(cfg_cli.limits.max_credits_per_issue, Some(30.0));
        assert_eq!(cfg_cli.observability.log_format, LogFormat::Json);
    }

    #[test]
    fn context_tier_yaml_parsing_null_resets_and_invalid_values() {
        // Built-in defaults resolve every stage to None.
        let defaults = FabricaConfig::default();
        assert!(!defaults.context_tier.has_any_configured());
        for stage in Stage::ALL {
            assert_eq!(defaults.resolved_context_tier(stage), None);
        }

        // YAML per-stage override + default inheritance + explicit null reset.
        let yaml = "
version: 1
context_tier:
  default: default
  implementation: long_context
  review: long_context
  ci_fix: long_context
  readiness: null
";
        let cfg = FabricaConfig::load_from_yaml_str(
            Some(yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .expect("valid context_tier yaml");
        assert!(cfg.context_tier.has_any_configured());
        assert_eq!(
            cfg.resolved_context_tier(Stage::Readiness),
            Some(ContextTier::Default)
        );
        assert_eq!(
            cfg.resolved_context_tier(Stage::Implementation),
            Some(ContextTier::LongContext)
        );
        assert_eq!(
            cfg.resolved_context_tier(Stage::Review),
            Some(ContextTier::LongContext)
        );
        assert_eq!(
            cfg.resolved_context_tier(Stage::CiFix),
            Some(ContextTier::LongContext)
        );
        assert_eq!(
            cfg.resolved_context_tier(Stage::Followup),
            Some(ContextTier::Default)
        );

        // Explicit null on default and stage leaves resolved value None.
        let yaml_all_null = "
version: 1
context_tier:
  default: null
  implementation: null
  review: long_context
";
        let cfg_partial = FabricaConfig::load_from_yaml_str(
            Some(yaml_all_null),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .expect("partial context_tier yaml");
        assert!(cfg_partial.context_tier.has_any_configured());
        assert_eq!(
            cfg_partial.resolved_context_tier(Stage::Implementation),
            None
        );
        assert_eq!(
            cfg_partial.resolved_context_tier(Stage::Review),
            Some(ContextTier::LongContext)
        );

        // Global FABRICA_CONTEXT_TIER overrides YAML per-stage overrides.
        let env_global = EnvOverrides::from_lookup(|k| {
            (k == "FABRICA_CONTEXT_TIER").then(|| "default".to_string())
        })
        .expect("global env parses");
        let cfg_env_global =
            FabricaConfig::load_from_yaml_str(Some(yaml), &env_global, &CliOverrides::default())
                .expect("config loads");
        assert_eq!(
            cfg_env_global.resolved_context_tier(Stage::Implementation),
            Some(ContextTier::Default)
        );
        assert_eq!(
            cfg_env_global.resolved_context_tier(Stage::Review),
            Some(ContextTier::Default)
        );

        // Per-stage FABRICA_CONTEXT_TIER_<STAGE> overrides YAML without clearing other stages.
        let env_stage = EnvOverrides::from_lookup(|k| {
            (k == "FABRICA_CONTEXT_TIER_FOLLOWUP").then(|| "long_context".to_string())
        })
        .expect("stage env parses");
        let cfg_env_stage = FabricaConfig::load_from_yaml_str(
            Some(yaml_all_null),
            &env_stage,
            &CliOverrides::default(),
        )
        .expect("config loads");
        assert_eq!(
            cfg_env_stage.resolved_context_tier(Stage::Review),
            Some(ContextTier::LongContext)
        );
        assert_eq!(
            cfg_env_stage.resolved_context_tier(Stage::Followup),
            Some(ContextTier::LongContext)
        );
        assert_eq!(cfg_env_stage.resolved_context_tier(Stage::Readiness), None);

        // Invalid YAML value is rejected.
        let err = FabricaConfig::load_from_yaml_str(
            Some("version: 1\ncontext_tier:\n  default: huge\n"),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::Yaml(_)));

        // Invalid global env var is rejected.
        let err = EnvOverrides::from_lookup(|k| {
            (k == "FABRICA_CONTEXT_TIER").then(|| "extended".to_string())
        })
        .unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidValue { ref field, .. } if field == "FABRICA_CONTEXT_TIER"
        ));

        // Invalid per-stage env var is rejected.
        let err = EnvOverrides::from_lookup(|k| {
            (k == "FABRICA_CONTEXT_TIER_IMPLEMENTATION").then(|| "long-context".to_string())
        })
        .unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidValue { ref field, .. } if field == "FABRICA_CONTEXT_TIER_IMPLEMENTATION"
        ));
    }

    #[test]
    fn explicit_null_in_yaml_overrides_builtin_non_null_defaults() {
        let yaml = "
version: 1
models:
  review: null
checks:
  local_command: null
  include_commit_statuses: false
";
        let cfg = FabricaConfig::load_from_yaml_str(
            Some(yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.resolved_model(Stage::Review), "gpt-6.3-astra");
        assert_eq!(cfg.checks.local_command, None);
        assert!(!cfg.checks.include_commit_statuses);
        let warning = cfg
            .check_model_diversity()
            .expect("identical families must warn");
        assert_eq!(warning.family, "openai");
    }

    #[test]
    fn rejects_unsupported_major_version_and_invalid_fields() {
        let err = FabricaConfig::load_from_yaml_str(
            Some("version: 2\n"),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::UnsupportedVersion { found: 2 }));

        let err = FabricaConfig::load_from_yaml_str(
            Some("version: 1\nobservability:\n  metrics_sink: jsonl\n"),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::InvalidValue { .. }));

        let err = FabricaConfig::load_from_yaml_str(
            Some("version: 1\nreview:\n  required_approvals: 3\n"),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::InvalidValue { .. }));
    }

    #[test]
    fn checks_runner_min_version_and_model_diversity() {
        let yaml = r#"
version: 1
runner:
  min_version: "0.2.0"
models:
  default: claude-sonnet-5.5
  review: claude-opus-5.5
"#;
        let cfg = FabricaConfig::load_from_yaml_str(
            Some(yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();

        assert!(
            cfg.check_runner_min_version(&Version::new(0, 1, 0))
                .is_err()
        );
        assert!(cfg.check_runner_min_version(&Version::new(0, 2, 0)).is_ok());

        let warn = cfg.check_model_diversity().expect("same claude family");
        assert_eq!(warn.family, "claude");
    }

    #[test]
    fn only_review_overrides_the_default_model_across_config_sources() {
        let starter = crate::init::starter_config_yml(Some("example/repo"));
        for (source, yaml) in [
            ("built-in", None),
            ("starter", Some(starter.as_str())),
            (
                "repository",
                Some(include_str!("../../../.fabrica/config.yml")),
            ),
        ] {
            let mut cfg = FabricaConfig::load_from_yaml_str(
                yaml,
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
            .unwrap();
            assert!(cfg.check_model_diversity().is_none(), "{source}");

            let assert_models = |cfg: &FabricaConfig, default: &str| {
                for stage in Stage::ALL {
                    let expected = if stage == Stage::Review {
                        "gemini-4-neon"
                    } else {
                        default
                    };
                    assert_eq!(cfg.resolved_model(stage), expected, "{source}: {stage:?}");
                }
            };
            assert_models(&cfg, "gpt-6.3-astra");
            cfg.models.default = "claude-sonnet-5.5".to_string();
            assert_models(&cfg, "claude-sonnet-5.5");
        }
    }

    #[test]
    fn telemetry_api_config_validates_heartbeat_and_url_and_env_override() {
        // Default config has telemetry_api_url = None and allows heartbeat_interval_seconds = 0
        let disabled_hb_yaml = "
version: 1
observability:
  telemetry_api_url: null
  heartbeat_interval_seconds: 0
";
        let cfg = FabricaConfig::load_from_yaml_str(
            Some(disabled_hb_yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.observability.telemetry_api_url, None);
        assert_eq!(cfg.observability.heartbeat_interval_seconds, 0);

        // Rejects heartbeat_interval_seconds == 0 or < 5 when telemetry_api_url is configured
        for bad_hb in [0u64, 4u64] {
            let yaml = format!(
                "version: 1\nobservability:\n  telemetry_api_url: http://127.0.0.1:8080\n  heartbeat_interval_seconds: {bad_hb}\n"
            );
            let err = FabricaConfig::load_from_yaml_str(
                Some(&yaml),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
            .unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidValue { ref field, .. } if field == "observability.heartbeat_interval_seconds"),
                "expected heartbeat_interval_seconds error for {bad_hb}, got {err:?}"
            );
        }

        // Also rejects heartbeat_interval_seconds == 0 when FABRICA_TELEMETRY_API_URL env sets the URL
        let env = EnvOverrides::from_lookup(|k| match k {
            "FABRICA_TELEMETRY_API_URL" => Some("http://telemetry-api:8080".to_string()),
            _ => None,
        })
        .unwrap();
        let err = FabricaConfig::load_from_yaml_str(
            Some(disabled_hb_yaml),
            &env,
            &CliOverrides::default(),
        )
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidValue { ref field, .. } if field == "observability.heartbeat_interval_seconds")
        );

        // Accepts valid URL with heartbeat_interval_seconds >= 5
        let valid_yaml = "
version: 1
observability:
  telemetry_api_url: https://telemetry.internal.example
  telemetry_batch_size: 25
  telemetry_flush_interval_ms: 1500
  telemetry_buffer_capacity: 500
  heartbeat_interval_seconds: 5
";
        let valid = FabricaConfig::load_from_yaml_str(
            Some(valid_yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(
            valid.observability.telemetry_api_url.as_deref(),
            Some("https://telemetry.internal.example")
        );
        assert_eq!(valid.observability.telemetry_batch_size, 25);
        assert_eq!(valid.observability.telemetry_flush_interval_ms, 1500);
        assert_eq!(valid.observability.telemetry_buffer_capacity, 500);
        assert_eq!(valid.observability.heartbeat_interval_seconds, 5);
    }

    #[test]
    fn backlog_config_preserves_legacy_v1_yaml_and_defaults() {
        let legacy_yaml = "
version: 1
backlog:
  label: custom:backlog
  issue: 42
";
        let cfg = FabricaConfig::load_from_yaml_str(
            Some(legacy_yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.backlog.backend, BacklogBackend::Issue);
        assert_eq!(cfg.backlog.dependency_source, DependencySource::Merged);
        assert_eq!(
            cfg.backlog.effective_conflict_policy().unwrap(),
            EffectiveConflictPolicy::Off
        );
        assert_eq!(cfg.backlog.max_deferral_age_seconds, None);
        assert_eq!(cfg.backlog.label, "custom:backlog");
        assert_eq!(cfg.backlog.issue, Some(42));
        assert_eq!(cfg.backlog.project_v2.number, None);
        assert_eq!(cfg.backlog.project_v2.owner_field, "Owner");
        assert_eq!(cfg.backlog.project_v2.outcome_field, "Outcome");
        assert_eq!(
            cfg.backlog.project_v2.subsystems_field.as_deref(),
            Some("Subsystems")
        );
        assert_eq!(
            cfg.backlog.project_v2.on_complete,
            ProjectV2CompleteAction::Archive
        );
        assert_eq!(
            cfg.backlog.project_v2.max_items,
            DEFAULT_PROJECT_V2_MAX_ITEMS
        );
        assert!(!cfg.backlog.issue_types.enabled);
        assert!(cfg.backlog.issue_types.inherit_on_decompose);
        assert!(cfg.backlog.issue_types.followup_map.is_empty());

        // Direct serde deserialization of legacy BacklogConfig JSON still defaults new fields.
        let legacy_json = r#"{"label":"fabrica:backlog","issue":1}"#;
        let decoded: BacklogConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(decoded.backend, BacklogBackend::Issue);
        assert_eq!(decoded.dependency_source, DependencySource::Merged);
        assert_eq!(decoded.conflict_policy, BacklogConflictPolicy::Off);
        assert_eq!(decoded.issue, Some(1));
    }

    #[test]
    fn backlog_config_preference_requires_trusted_opt_in_and_issue_backend() {
        let load = |settings: &str, source| {
            FabricaConfig::load_from_yaml_str_with_trust_source(
                Some(&format!(
                    "version: 1\nbacklog:\n  {settings}\n  max_deferral_age_seconds: 37\n"
                )),
                source,
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
            .unwrap()
            .backlog
        };
        let trusted = ConfigTrustSource::TrustedYaml;
        let prefer = load("conflict_policy: prefer", trusted);
        assert_eq!(
            prefer.effective_conflict_policy().unwrap(),
            EffectiveConflictPolicy::Prefer {
                max_deferral_age: chrono::TimeDelta::seconds(37)
            }
        );
        let project = load(
            "conflict_policy: prefer\n  backend: project_v2\n  project_v2: {number: 7}",
            trusted,
        );
        assert_eq!(project.conflict_policy, BacklogConflictPolicy::Prefer);
        assert_eq!(project.dependency_source, DependencySource::Native);
        for backlog in [
            project,
            load("conflict_policy: off", trusted),
            load("label: custom:backlog", trusted),
            load(
                "conflict_policy: prefer",
                ConfigTrustSource::UntrustedLocalFallback,
            ),
        ] {
            assert_eq!(
                backlog.effective_conflict_policy().unwrap(),
                EffectiveConflictPolicy::Off
            );
        }
    }

    #[test]
    fn backlog_config_rejects_unknown_policy_and_invalid_preference_limits() {
        let error = |settings: &str| {
            FabricaConfig::load_from_yaml_str(
                Some(&format!("version: 1\nbacklog:\n  {settings}\n")),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
            .unwrap_err()
            .to_string()
        };
        for policy in ["strict", "null", "true"] {
            let message = error(&format!("conflict_policy: {policy}"));
            assert!(message.contains("backlog.conflict_policy"), "{message}");
        }
        for age in [
            "null",
            "0",
            "-1",
            "1.5",
            "9223372036854775807",
            "18446744073709551616",
        ] {
            let message = error(&format!(
                "conflict_policy: prefer\n  max_deferral_age_seconds: {age}"
            ));
            assert!(
                message.contains("backlog.max_deferral_age_seconds"),
                "{message}"
            );
        }
        for settings in [
            "conflict_policy: prefer",
            "conflict_policy: prefer\n  backend: project_v2\n  project_v2: {number: 7}",
        ] {
            let message = error(settings);
            assert!(
                message.contains("backlog.max_deferral_age_seconds") && message.contains("prefer"),
                "{message}"
            );
        }
    }

    #[test]
    fn backlog_config_validates_project_v2_dependency_source_on_complete_and_max_items() {
        // Omitting dependency_source on project_v2 defaults it to native.
        let valid_project_yaml = "
version: 1
backlog:
  backend: project_v2
  project_v2:
    owner: example-org
    number: 7
    status_field: Status
    eligible_statuses: [Ready]
    in_progress_status: In Progress
    done_status: Done
    on_complete: set_status
    max_items: 1000
  issue_types:
    enabled: true
    inherit_on_decompose: false
    followup_map:
      bug: Bug
      enhancement: Feature
";
        let cfg = FabricaConfig::load_from_yaml_str(
            Some(valid_project_yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.backlog.backend, BacklogBackend::ProjectV2);
        assert_eq!(cfg.backlog.dependency_source, DependencySource::Native);
        assert_eq!(cfg.backlog.project_v2.owner.as_deref(), Some("example-org"));
        assert_eq!(cfg.backlog.project_v2.number, Some(7));
        assert_eq!(
            cfg.backlog.project_v2.on_complete,
            ProjectV2CompleteAction::SetStatus
        );
        assert_eq!(cfg.backlog.project_v2.max_items, 1000);
        assert!(cfg.backlog.issue_types.enabled);
        assert!(!cfg.backlog.issue_types.inherit_on_decompose);
        assert_eq!(
            cfg.backlog
                .issue_types
                .followup_map
                .get("bug")
                .map(String::as_str),
            Some("Bug")
        );

        let load_err = |yaml: &str| {
            FabricaConfig::load_from_yaml_str(
                Some(yaml),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
            .unwrap_err()
        };

        // Missing or zero project_v2.number when backend is project_v2.
        assert!(matches!(
            load_err("version: 1\nbacklog:\n  backend: project_v2\n"),
            ConfigError::InvalidValue { ref field, .. } if field == "backlog.project_v2.number"
        ));
        assert!(matches!(
            load_err("version: 1\nbacklog:\n  backend: project_v2\n  project_v2:\n    number: 0\n"),
            ConfigError::InvalidValue { ref field, .. } if field == "backlog.project_v2.number"
        ));

        // Explicit table or merged dependency_source rejected on project_v2.
        for bad_dep in ["table", "merged"] {
            let yaml = format!(
                "version: 1\nbacklog:\n  backend: project_v2\n  dependency_source: {bad_dep}\n  project_v2:\n    number: 3\n"
            );
            assert!(matches!(
                load_err(&yaml),
                ConfigError::InvalidValue { ref field, .. } if field == "backlog.dependency_source"
            ));
        }

        // on_complete: set_status requires non-empty status_field and done_status.
        assert!(matches!(
            load_err("version: 1\nbacklog:\n  project_v2:\n    on_complete: set_status\n    done_status: Done\n"),
            ConfigError::InvalidValue { ref field, .. } if field == "backlog.project_v2.status_field"
        ));
        assert!(matches!(
            load_err("version: 1\nbacklog:\n  project_v2:\n    on_complete: set_status\n    status_field: Status\n    done_status: \"  \"\n"),
            ConfigError::InvalidValue { ref field, .. } if field == "backlog.project_v2.done_status"
        ));

        // max_items outside 1..=1000 rejected.
        assert!(matches!(
            load_err("version: 1\nbacklog:\n  project_v2:\n    max_items: 0\n"),
            ConfigError::InvalidValue { ref field, .. } if field == "backlog.project_v2.max_items"
        ));
        assert!(matches!(
            load_err("version: 1\nbacklog:\n  project_v2:\n    max_items: 1001\n"),
            ConfigError::InvalidValue { ref field, .. } if field == "backlog.project_v2.max_items"
        ));
    }

    #[test]
    fn max_local_flake_retries_defaults_to_one_and_accepts_zero_or_custom_values() {
        assert_eq!(FabricaConfig::default().limits.max_local_flake_retries, 1);

        let template_cfg = FabricaConfig::load_from_yaml_str(
            Some(include_str!("../templates/config.yml")),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(template_cfg.limits.max_local_flake_retries, 1);

        let disabled = FabricaConfig::load_from_yaml_str(
            Some("version: 1\nlimits:\n  max_local_flake_retries: 0\n"),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(disabled.limits.max_local_flake_retries, 0);

        let custom = FabricaConfig::load_from_yaml_str(
            Some("version: 1\nlimits:\n  max_local_flake_retries: 3\n"),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(custom.limits.max_local_flake_retries, 3);

        // Legacy LimitsConfig JSON omitting max_local_flake_retries still defaults to 1.
        let legacy_json = r#"{"max_active_issues_per_agent":1,"max_active_backlog_items":3,"max_local_fix_attempts":2,"max_review_rounds":3,"max_ci_fix_attempts":2,"max_ci_infra_reruns":2,"max_sync_attempts":3,"max_review_failures":3,"max_credits_per_issue":null}"#;
        let decoded: LimitsConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(decoded.max_local_flake_retries, 1);
    }

    #[test]
    fn workflow_edit_issues_require_trusted_yaml_and_positive_numbers() {
        let load = |yaml, source| {
            FabricaConfig::load_from_yaml_str_with_trust_source(
                Some(yaml),
                source,
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
        };
        let yaml = "version: 1\nagents:\n  workflow_edit_issues: [217, 250]\n";
        assert_eq!(
            load(yaml, ConfigTrustSource::TrustedYaml)
                .unwrap()
                .agents
                .workflow_edit_issues,
            BTreeSet::from([217, 250])
        );
        assert!(
            load(yaml, ConfigTrustSource::UntrustedLocalFallback)
                .unwrap()
                .agents
                .workflow_edit_issues
                .is_empty()
        );
        assert!(
            load(
                "version: 1\nagents:\n  workflow_edit_issues: [0]\n",
                ConfigTrustSource::TrustedYaml
            )
            .is_err()
        );
    }

    #[test]
    fn agents_trusted_logins_defaults_normalizes_deduplicates_and_enforces_precedence() {
        // 1. Defaults to empty when omitted or null.
        let default_cfg = FabricaConfig::default();
        assert_eq!(default_cfg.agents.trusted_logins, Vec::<String>::new());

        let omitted_cfg = FabricaConfig::load_from_yaml_str(
            Some("version: 1\n"),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(omitted_cfg.agents.trusted_logins, Vec::<String>::new());

        let null_cfg = FabricaConfig::load_from_yaml_str(
            Some("version: 1\nagents:\n  trusted_logins: null\n"),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(null_cfg.agents.trusted_logins, Vec::<String>::new());

        // 2. YAML deserialization normalizes case, trims whitespace, strips leading '@', deduplicates.
        let yaml = "
version: 1
agents:
  trusted_logins:
    - '  Octo-Agent-Alejandro[BOT]  '
    - '@octo-agent-beatriz[bot]'
    - octo-agent-alejandro[bot]
    - Machine-User-1
";
        let yaml_cfg = FabricaConfig::load_from_yaml_str(
            Some(yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(
            yaml_cfg.agents.trusted_logins,
            vec![
                "octo-agent-alejandro[bot]",
                "octo-agent-beatriz[bot]",
                "machine-user-1",
            ]
        );

        // Policy built from config trusts configured peers and self_login case-insensitively.
        let policy = yaml_cfg.trusted_actor_policy("Octo-Agent-Carlos[bot]");
        assert!(policy.is_in_trusted_pool("octo-agent-carlos[bot]"));
        assert!(policy.is_in_trusted_pool("OCTO-AGENT-ALEJANDRO[BOT]"));
        assert!(policy.is_in_trusted_pool("octo-agent-beatriz[bot]"));
        assert!(!policy.is_in_trusted_pool("untrusted-peer[bot]"));

        // 3. Blank FABRICA_TRUSTED_AGENT_LOGINS is treated as unset and preserves YAML.
        let blank_env = EnvOverrides::from_lookup(|k| {
            (k == "FABRICA_TRUSTED_AGENT_LOGINS").then(|| "   ".to_string())
        })
        .unwrap();
        assert_eq!(blank_env.trusted_agent_logins, None);
        let cfg_blank_env =
            FabricaConfig::load_from_yaml_str(Some(yaml), &blank_env, &CliOverrides::default())
                .unwrap();
        assert_eq!(cfg_blank_env.agents.trusted_logins.len(), 3);

        // 4. Env (FABRICA_TRUSTED_AGENT_LOGINS) overrides YAML with normalization & dedup.
        let env = EnvOverrides::from_lookup(|k| {
            (k == "FABRICA_TRUSTED_AGENT_LOGINS")
                .then(|| " @Env-Agent-A[BOT], env-agent-b[bot] , env-agent-a[bot], ".to_string())
        })
        .unwrap();
        let cfg_env =
            FabricaConfig::load_from_yaml_str(Some(yaml), &env, &CliOverrides::default()).unwrap();
        assert_eq!(
            cfg_env.agents.trusted_logins,
            vec!["env-agent-a[bot]", "env-agent-b[bot]"]
        );

        // 5. CLI (--trusted-agent-login) overrides Env and YAML.
        let cli = CliOverrides {
            trusted_agent_logins: Some(vec![
                "CLI-Agent-X[BOT]".to_string(),
                "@cli-agent-y[bot]".to_string(),
                "cli-agent-x[bot]".to_string(),
            ]),
            ..Default::default()
        };
        let cfg_cli = FabricaConfig::load_from_yaml_str(Some(yaml), &env, &cli).unwrap();
        assert_eq!(
            cfg_cli.agents.trusted_logins,
            vec!["cli-agent-x[bot]", "cli-agent-y[bot]"]
        );
    }

    #[test]
    fn agents_trusted_logins_rejects_invalid_logins_across_yaml_env_and_cli() {
        let too_long = format!("{}[bot]", "a".repeat(40));
        let invalid_cases = [
            "",
            "   ",
            "@",
            "@@double-at",
            "-leading-hyphen",
            "trailing-hyphen-",
            "double--hyphen[bot]",
            "[bot]",
            "alice[bot][bot]",
            "has space",
            "owner/repo",
            "alice@example.com",
            &too_long,
        ];

        for bad in invalid_cases {
            let yaml = format!("version: 1\nagents:\n  trusted_logins:\n    - {bad:?}\n");
            let err = FabricaConfig::load_from_yaml_str(
                Some(&yaml),
                &EnvOverrides::default(),
                &CliOverrides::default(),
            )
            .expect_err(&format!("expected YAML login {bad:?} to fail"));
            assert!(
                matches!(err, ConfigError::InvalidValue { ref field, .. } if field == "agents.trusted_logins"),
                "unexpected error for {bad:?}: {err}"
            );

            let cli = CliOverrides {
                trusted_agent_logins: Some(vec![bad.to_string()]),
                ..Default::default()
            };
            let cli_err = FabricaConfig::load_from_yaml_str(None, &EnvOverrides::default(), &cli)
                .expect_err(&format!("expected CLI login {bad:?} to fail"));
            assert!(
                matches!(cli_err, ConfigError::InvalidValue { ref field, .. } if field == "--trusted-agent-login"),
                "unexpected CLI error for {bad:?}: {cli_err}"
            );
        }

        // Comma-only FABRICA_TRUSTED_AGENT_LOGINS fails closed.
        let comma_only = EnvOverrides::from_lookup(|k| {
            (k == "FABRICA_TRUSTED_AGENT_LOGINS").then(|| " , , ".to_string())
        });
        assert!(matches!(
            comma_only,
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "FABRICA_TRUSTED_AGENT_LOGINS"
        ));

        // Invalid token inside comma-separated env var fails closed.
        let bad_env = EnvOverrides::from_lookup(|k| {
            (k == "FABRICA_TRUSTED_AGENT_LOGINS")
                .then(|| "valid-agent[bot],bad--agent[bot]".to_string())
        });
        assert!(matches!(
            bad_env,
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "FABRICA_TRUSTED_AGENT_LOGINS"
        ));

        // Direct FabricaConfig::validate also rejects invalid entries.
        let mut manual = FabricaConfig::default();
        manual.agents.trusted_logins.push("bad/login".to_string());
        assert!(matches!(
            manual.validate(),
            Err(ConfigError::InvalidValue { ref field, .. }) if field == "agents.trusted_logins"
        ));
    }

    #[test]
    fn agents_trusted_logins_ignores_untrusted_local_fallback_yaml_while_honoring_env_and_cli() {
        let local_yaml = "
version: 1
limits:
  max_review_rounds: 6
agents:
  trusted_logins:
    - attacker-bot[bot]
";
        let fallback_cfg = FabricaConfig::load_from_yaml_str_with_trust_source(
            Some(local_yaml),
            ConfigTrustSource::UntrustedLocalFallback,
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(fallback_cfg.limits.max_review_rounds, 6);
        assert_eq!(fallback_cfg.agents.trusted_logins, Vec::<String>::new());

        let env = EnvOverrides::from_lookup(|k| {
            (k == "FABRICA_TRUSTED_AGENT_LOGINS").then(|| "Env-Peer[BOT]".to_string())
        })
        .unwrap();
        let fallback_env = FabricaConfig::load_from_yaml_str_with_trust_source(
            Some(local_yaml),
            ConfigTrustSource::UntrustedLocalFallback,
            &env,
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(fallback_env.agents.trusted_logins, vec!["env-peer[bot]"]);

        let cli = CliOverrides {
            trusted_agent_logins: Some(vec!["Cli-Peer[BOT]".to_string()]),
            ..Default::default()
        };
        let fallback_cli = FabricaConfig::load_from_yaml_str_with_trust_source(
            Some(local_yaml),
            ConfigTrustSource::UntrustedLocalFallback,
            &env,
            &cli,
        )
        .unwrap();
        assert_eq!(fallback_cli.agents.trusted_logins, vec!["cli-peer[bot]"]);
    }

    #[test]
    fn blocking_reviewer_timeout_seconds_defaults_to_one_hour_and_validates_positive() {
        assert_eq!(
            FabricaConfig::default()
                .polling
                .blocking_reviewer_timeout_seconds,
            3600
        );

        let template_cfg = FabricaConfig::load_from_yaml_str(
            Some(include_str!("../templates/config.yml")),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(template_cfg.polling.blocking_reviewer_timeout_seconds, 3600);

        let custom = FabricaConfig::load_from_yaml_str(
            Some("version: 1\npolling:\n  blocking_reviewer_timeout_seconds: 5400\n"),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(custom.polling.blocking_reviewer_timeout_seconds, 5400);

        let invalid = FabricaConfig::load_from_yaml_str(
            Some("version: 1\npolling:\n  blocking_reviewer_timeout_seconds: 0\n"),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        );
        assert!(matches!(
            invalid,
            Err(ConfigError::InvalidValue { ref field, .. })
                if field == "polling.blocking_reviewer_timeout_seconds"
        ));

        // Legacy PollingConfig JSON omitting blocking_reviewer_timeout_seconds still defaults to 3600.
        let legacy_json = r#"{"interval_seconds":60,"ci_poll_interval_seconds":30,"ci_timeout_seconds":1800,"review_claim_timeout_seconds":900}"#;
        let decoded: PollingConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(decoded.blocking_reviewer_timeout_seconds, 3600);
    }

    #[test]
    fn merge_require_human_paths_defaults_include_codeowners_and_legacy_yaml_parses() {
        assert_eq!(
            MergeConfig::default().require_human_paths,
            vec![".fabrica/**", ".github/CODEOWNERS", ".github/workflows/**"]
        );

        let template_cfg = FabricaConfig::load_from_yaml_str(
            Some(include_str!("../templates/config.yml")),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(
            template_cfg.merge.require_human_paths,
            vec![".fabrica/**", ".github/CODEOWNERS", ".github/workflows/**"]
        );

        // Existing .fabrica/config.yml files that omit .github/CODEOWNERS remain syntactically valid.
        let legacy_yaml = "
version: 1
merge:
  require_human_paths:
    - .fabrica/**
    - .github/workflows/**
";
        let legacy_cfg = FabricaConfig::load_from_yaml_str(
            Some(legacy_yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(
            legacy_cfg.merge.require_human_paths,
            vec![".fabrica/**", ".github/workflows/**"]
        );
    }
}
