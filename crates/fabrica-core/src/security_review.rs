//! ADR 0015 cursor, scheduling and finding identity contracts. All inputs are snapshots.
use crate::agent::{AgentPortError, WorktreeLease};
use crate::check_run::normalized_path;
use crate::config::{ConfigError, FabricaConfig, SecurityReviewConfig};
use crate::copilot::BoxFuture;
use crate::marker::is_valid_snake_slug;
use crate::telemetry::{WorkflowId, sha256_hex};
use crate::topology::SECURITY_REVIEW_WORKFLOW;
use chrono::{DateTime, Utc};
use semver::Version;
use serde::{Deserialize, Deserializer, Serialize};

/// Public cursor data only. An attempt may exist before the first completed review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowWatermark {
    #[serde(deserialize_with = "schema_v1")]
    schema_version: u32,
    pub workflow: WorkflowId,
    pub last_audited_sha: Option<String>,
    pub last_completed_at: Option<DateTime<Utc>>,
    pub last_attempt_at: DateTime<Utc>,
    pub last_audited_tag: Option<String>,
    pub subsystem_cursor: u64,
    pub last_run_id: String,
    pub last_agent: String,
}

fn schema_v1<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    match u32::deserialize(deserializer)? {
        1 => Ok(1),
        _ => Err(serde::de::Error::custom(
            "unsupported workflow watermark version",
        )),
    }
}

impl WorkflowWatermark {
    pub fn first_attempt(
        workflow: WorkflowId,
        now: DateTime<Utc>,
        run_id: String,
        agent: String,
    ) -> Self {
        Self {
            schema_version: 1,
            workflow,
            last_audited_sha: None,
            last_completed_at: None,
            last_attempt_at: now,
            last_audited_tag: None,
            subsystem_cursor: 0,
            last_run_id: run_id,
            last_agent: agent,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionedWatermark {
    pub version: String,
    pub watermark: WorkflowWatermark,
}

#[derive(Debug, thiserror::Error)]
pub enum WatermarkError {
    #[error("workflow watermark version conflict")]
    Conflict,
    #[error("invalid workflow watermark")]
    Invalid,
    #[error("workflow lease lost before watermark write")]
    LeaseLost,
    #[error("workflow watermark store unavailable: {0}")]
    Unavailable(String),
}

/// Versions are opaque to the caller and never part of the persisted payload.
pub trait WorkflowWatermarkStore: Send + Sync {
    fn read<'a>(
        &'a self,
        repo: &'a str,
        workflow: &'a WorkflowId,
    ) -> BoxFuture<'a, Result<Option<VersionedWatermark>, WatermarkError>>;

    /// `None` means create only. Reject mismatched workflows and stale versions.
    fn write<'a>(
        &'a self,
        repo: &'a str,
        workflow: &'a WorkflowId,
        expected_version: Option<&'a str>,
        watermark: &'a WorkflowWatermark,
    ) -> BoxFuture<'a, Result<String, WatermarkError>>;
}

/// `Scheduled` also covers an on-demand run without scope or base overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityReviewRequest<'a> {
    Scheduled,
    Diff { since: Option<&'a str> },
    Subsystem,
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityReviewAdvance {
    pub last_audited_sha: String,
    pub subsystem_cursor: u64,
}

pub struct SecurityReviewPlan {
    pub base_sha: Option<String>,
    /// The exact checkout target, including when the chunk stops before the tip.
    pub chunk_target_sha: String,
    pub unified_diff: String,
    pub diff_truncated: bool,
    /// One bounded pass per entry for a full sweep.
    pub subsystems: Vec<String>,
    pub watermark_reset: bool,
    /// Never present for explicit requests. Apply only after all required work succeeds.
    pub advance_on_success: Option<SecurityReviewAdvance>,
}

pub trait SecurityReviewWorkspace: Send + Sync {
    fn plan_security_review(
        &self,
        config: &FabricaConfig,
        watermark: Option<&WorkflowWatermark>,
        request: SecurityReviewRequest<'_>,
    ) -> Result<SecurityReviewPlan, AgentPortError>;

    fn create_security_review_worktree(
        &self,
        plan: &SecurityReviewPlan,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecurityReviewTrigger {
    Interval,
    CommitDelta,
    ReleaseTag,
    OnDemand,
}

/// Returns the first due automatic trigger. The caller supplies GitHub server time,
/// the delta from the audited SHA and a tag on the default branch, not wall-clock time.
pub fn should_run_security_review(
    config: &SecurityReviewConfig,
    watermark: Option<&WorkflowWatermark>,
    now: DateTime<Utc>,
    commits_since_audit: u64,
    release_tag: Option<&str>,
) -> Result<Option<SecurityReviewTrigger>, ConfigError> {
    let schedule = &config.schedule;
    let elapsed =
        |since, hours: u32| now.signed_duration_since(since).num_hours() >= i64::from(hours);
    if !config.enabled
        || watermark.is_some_and(|mark| {
            mark.workflow.as_str() != SECURITY_REVIEW_WORKFLOW
                || !elapsed(mark.last_attempt_at, schedule.min_interval_hours)
        })
    {
        return Ok(None);
    }
    let completed = watermark.and_then(|mark| mark.last_completed_at);
    if schedule
        .interval_hours
        .is_some_and(|hours| completed.is_none_or(|at| elapsed(at, hours)))
    {
        return Ok(Some(SecurityReviewTrigger::Interval));
    }
    if watermark.is_some_and(|mark| mark.last_audited_sha.is_some())
        && commits_since_audit >= schedule.min_commits_since_last_audit
        && completed.is_none_or(|at| elapsed(at, schedule.min_interval_hours))
    {
        return Ok(Some(SecurityReviewTrigger::CommitDelta));
    }
    if schedule.on_release_tag
        && let Some(tag) = release_tag
        && Some(tag) != watermark.and_then(|mark| mark.last_audited_tag.as_deref())
        && schedule.tag_regex()?.is_match(tag)
        && Version::parse(tag.trim_start_matches(|c: char| !c.is_ascii_digit())).is_ok()
    {
        return Ok(Some(SecurityReviewTrigger::ReleaseTag));
    }
    Ok(None)
}

/// `source` is the file read at the pinned revision. The runner supplies the
/// one-based enclosing declaration line from that file, never model-provided text.
#[derive(Clone, Copy)]
pub struct FindingLocation<'a> {
    pub path: &'a str,
    pub source: &'a str,
    pub start_line: usize,
    pub end_line: usize,
    pub declaration_line: usize,
    pub symbol: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum FindingIdentityError {
    #[error("invalid repository-relative path")]
    Path,
    #[error("invalid finding line range")]
    Range,
    #[error("missing enclosing declaration")]
    Declaration,
    #[error("invalid finding category")]
    Category,
}

impl FindingLocation<'_> {
    pub fn canonical_symbol(&self) -> Result<String, FindingIdentityError> {
        if self.start_line == 0 || self.end_line < self.start_line {
            return Err(FindingIdentityError::Range);
        }
        let symbol = self
            .symbol
            .and_then(|s| s.rsplit([':', '/', '\\', '.', '#']).next())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mut span = self.source.lines().skip(self.start_line - 1);
        let mut found = None;
        for _ in self.start_line..=self.end_line {
            let line = span.next().ok_or(FindingIdentityError::Range)?;
            if let Some(name) = symbol
                && line
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|token| token == name)
            {
                found = Some(name);
            }
        }
        if let Some(name) = found {
            return Ok(name.into());
        }
        if !(1..=self.start_line).contains(&self.declaration_line) {
            return Err(FindingIdentityError::Declaration);
        }
        self.source
            .lines()
            .nth(self.declaration_line - 1)
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .ok_or(FindingIdentityError::Declaration)
    }

    /// `category` is the lowercase wire name of the validated category.
    pub fn fingerprint(&self, category: &str) -> Result<String, FindingIdentityError> {
        if !is_valid_snake_slug(category) {
            return Err(FindingIdentityError::Category);
        }
        let path = normalized_path(self.path).ok_or(FindingIdentityError::Path)?;
        let symbol = self.canonical_symbol()?;
        let digest = sha256_hex(format!("v1:{category}:{path}:{symbol}").as_bytes());
        Ok(digest[..16].into())
    }
}

#[cfg(test)]
mod tests;
