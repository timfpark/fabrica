use super::{
    ConfigError, is_valid_github_login, require_positive_f64, require_positive_u32,
    require_positive_u64, require_positive_usize,
};
use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepositoryVisibility {
    Public,
    Private,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecurityScopeMode {
    Hybrid,
    Diff,
    Subsystem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisclosureMode {
    Auto,
    AdvisoryOnly,
    IssueOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecuritySeverity {
    Low,
    Medium,
    High,
    Critical,
}

impl SecuritySeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityReviewSchedule {
    pub interval_hours: Option<u32>,
    pub min_commits_since_last_audit: u64,
    pub min_interval_hours: u32,
    pub on_release_tag: bool,
    pub release_tag_pattern: String,
}

impl Default for SecurityReviewSchedule {
    fn default() -> Self {
        Self {
            interval_hours: Some(168),
            min_commits_since_last_audit: 25,
            min_interval_hours: 24,
            on_release_tag: false,
            release_tag_pattern: r"^v[0-9]+\.[0-9]+\.[0-9]+$".into(),
        }
    }
}

impl SecurityReviewSchedule {
    pub(crate) fn tag_regex(&self) -> Result<Regex, ConfigError> {
        Regex::new(&self.release_tag_pattern).map_err(|error| ConfigError::InvalidValue {
            field: "security_review.schedule.release_tag_pattern".into(),
            message: error.to_string(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityReviewConfig {
    pub enabled: bool,
    pub scope_mode: SecurityScopeMode,
    pub subsystems: Vec<String>,
    pub disclosure_mode: DisclosureMode,
    pub allow_public_hardening_issues: bool,
    pub private_repo_use_issues: bool,
    pub redact_public_logs: bool,
    pub file_uncertain_as_advisory: bool,
    pub min_severity: SecuritySeverity,
    pub triage_owner: Option<String>,
    pub lock_ttl_seconds: u64,
    pub max_candidate_findings: usize,
    pub max_findings_per_run: usize,
    pub max_open_findings: usize,
    pub reopen_cooldown_days: u32,
    pub max_credits_per_run: Option<f64>,
    pub schedule: SecurityReviewSchedule,
}

impl Default for SecurityReviewConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            scope_mode: SecurityScopeMode::Hybrid,
            subsystems: Vec::new(),
            disclosure_mode: DisclosureMode::Auto,
            allow_public_hardening_issues: false,
            private_repo_use_issues: true,
            redact_public_logs: true,
            file_uncertain_as_advisory: false,
            min_severity: SecuritySeverity::Medium,
            triage_owner: None,
            lock_ttl_seconds: 900,
            max_candidate_findings: 15,
            max_findings_per_run: 5,
            max_open_findings: 15,
            reopen_cooldown_days: 90,
            max_credits_per_run: None,
            schedule: SecurityReviewSchedule::default(),
        }
    }
}

impl SecurityReviewConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !(1..=10).contains(&self.max_findings_per_run) {
            return Err(ConfigError::InvalidValue {
                field: "security_review.max_findings_per_run".into(),
                message: "must be between 1 and 10".into(),
            });
        }
        if self
            .triage_owner
            .as_deref()
            .is_some_and(|login| !is_valid_github_login(login))
        {
            return Err(ConfigError::InvalidValue {
                field: "security_review.triage_owner".into(),
                message: "must be a GitHub login".into(),
            });
        }
        require_positive_u64("security_review.lock_ttl_seconds", self.lock_ttl_seconds)?;
        require_positive_usize(
            "security_review.max_candidate_findings",
            self.max_candidate_findings,
        )?;
        require_positive_usize("security_review.max_open_findings", self.max_open_findings)?;
        if let Some(limit) = self.max_credits_per_run {
            require_positive_f64("security_review.max_credits_per_run", limit)?;
        }
        if let Some(hours) = self.schedule.interval_hours {
            require_positive_u32("security_review.schedule.interval_hours", hours)?;
        }
        require_positive_u32(
            "security_review.schedule.min_interval_hours",
            self.schedule.min_interval_hours,
        )?;
        require_positive_u64(
            "security_review.schedule.min_commits_since_last_audit",
            self.schedule.min_commits_since_last_audit,
        )?;
        self.schedule.tag_regex()?;
        Ok(())
    }

    /// Preflight using live repository visibility, never a YAML assertion.
    pub fn validate_visibility(&self, visibility: RepositoryVisibility) -> Result<(), ConfigError> {
        let (field, message) = match (visibility, self.disclosure_mode) {
            (RepositoryVisibility::Public, DisclosureMode::IssueOnly) => (
                "disclosure_mode",
                "issue_only is not allowed on public repositories",
            ),
            (RepositoryVisibility::Private, DisclosureMode::AdvisoryOnly) => (
                "disclosure_mode",
                "advisory_only is not supported on private repositories",
            ),
            (RepositoryVisibility::Private, _) if !self.private_repo_use_issues => (
                "private_repo_use_issues",
                "must be true on private repositories",
            ),
            _ => return Ok(()),
        };
        Err(ConfigError::InvalidValue {
            field: format!("security_review.{field}"),
            message: message.into(),
        })
    }
}
