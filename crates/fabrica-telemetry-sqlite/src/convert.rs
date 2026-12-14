use chrono::{DateTime, SecondsFormat, Utc};
use fabrica_core::config::LogLevel;
use fabrica_core::stage::StageId;
use fabrica_core::telemetry::{MetricKind, RunnerState, WorkflowId};
use fabrica_core::telemetry_api::{AgentIssueRole, IssueLifecycleStatus, TelemetryStoreError};
use std::str::FromStr;

/// Formats a UTC timestamp as fixed-width 30-character RFC 3339 (`YYYY-MM-DDTHH:MM:SS.nnnnnnnnnZ`)
/// so SQLite `TEXT` comparisons match chronological order while preserving nanosecond precision.
pub fn format_ts(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

pub fn parse_ts(raw: &str, field: &str) -> Result<DateTime<Utc>, TelemetryStoreError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|err| TelemetryStoreError::Query(format!("invalid timestamp in '{field}': {err}")))
}

pub fn parse_opt_ts(
    raw: Option<String>,
    field: &str,
) -> Result<Option<DateTime<Utc>>, TelemetryStoreError> {
    raw.map(|s| parse_ts(&s, field)).transpose()
}

pub fn u64_to_i64(val: u64, field: &str) -> Result<i64, TelemetryStoreError> {
    i64::try_from(val).map_err(|_| {
        TelemetryStoreError::Validation(format!("integer overflow converting '{field}' ({val})"))
    })
}

pub fn opt_u64_to_i64(val: Option<u64>, field: &str) -> Result<Option<i64>, TelemetryStoreError> {
    val.map(|v| u64_to_i64(v, field)).transpose()
}

pub fn i64_to_u64(val: i64, field: &str) -> Result<u64, TelemetryStoreError> {
    u64::try_from(val).map_err(|_| {
        TelemetryStoreError::Query(format!(
            "negative integer in unsigned field '{field}': {val}"
        ))
    })
}

pub fn opt_i64_to_u64(val: Option<i64>, field: &str) -> Result<Option<u64>, TelemetryStoreError> {
    val.map(|v| i64_to_u64(v, field)).transpose()
}

pub fn i64_to_u32(val: i64, field: &str) -> Result<u32, TelemetryStoreError> {
    u32::try_from(val).map_err(|_| {
        TelemetryStoreError::Query(format!("out-of-range u32 in field '{field}': {val}"))
    })
}

pub fn opt_i64_to_u32(val: Option<i64>, field: &str) -> Result<Option<u32>, TelemetryStoreError> {
    val.map(|v| i64_to_u32(v, field)).transpose()
}

pub const fn log_level_to_str(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Debug => "debug",
        LogLevel::Info => "info",
        LogLevel::Warn => "warn",
        LogLevel::Error => "error",
    }
}

pub fn str_to_log_level(raw: &str) -> Result<LogLevel, TelemetryStoreError> {
    match raw {
        "debug" => Ok(LogLevel::Debug),
        "info" => Ok(LogLevel::Info),
        "warn" => Ok(LogLevel::Warn),
        "error" => Ok(LogLevel::Error),
        other => Err(TelemetryStoreError::Query(format!(
            "unknown log level '{other}'"
        ))),
    }
}

pub fn str_to_stage(raw: &str) -> Result<StageId, TelemetryStoreError> {
    StageId::from_str(raw)
        .map_err(|err| TelemetryStoreError::Query(format!("invalid stage '{raw}': {err}")))
}

pub fn str_to_workflow(raw: &str) -> Result<WorkflowId, TelemetryStoreError> {
    WorkflowId::from_str(raw)
        .map_err(|err| TelemetryStoreError::Query(format!("invalid workflow '{raw}': {err}")))
}

pub fn str_to_runner_state(raw: &str) -> Result<RunnerState, TelemetryStoreError> {
    match raw {
        "idle" => Ok(RunnerState::Idle),
        "active" => Ok(RunnerState::Active),
        "draining" => Ok(RunnerState::Draining),
        other => Err(TelemetryStoreError::Query(format!(
            "unknown runner state '{other}'"
        ))),
    }
}

pub const fn metric_kind_to_str(kind: MetricKind) -> &'static str {
    match kind {
        MetricKind::Counter => "counter",
        MetricKind::Histogram => "histogram",
    }
}

pub const fn lifecycle_status_to_str(status: IssueLifecycleStatus) -> &'static str {
    match status {
        IssueLifecycleStatus::Open => "open",
        IssueLifecycleStatus::InProgress => "in_progress",
        IssueLifecycleStatus::AwaitingReview => "awaiting_review",
        IssueLifecycleStatus::AwaitingHumanMerge => "awaiting_human_merge",
        IssueLifecycleStatus::Merged => "merged",
        IssueLifecycleStatus::Closed => "closed",
        IssueLifecycleStatus::Escalated => "escalated",
    }
}

pub fn str_to_lifecycle_status(raw: &str) -> Result<IssueLifecycleStatus, TelemetryStoreError> {
    match raw {
        "open" => Ok(IssueLifecycleStatus::Open),
        "in_progress" => Ok(IssueLifecycleStatus::InProgress),
        "awaiting_review" => Ok(IssueLifecycleStatus::AwaitingReview),
        "awaiting_human_merge" => Ok(IssueLifecycleStatus::AwaitingHumanMerge),
        "merged" => Ok(IssueLifecycleStatus::Merged),
        "closed" => Ok(IssueLifecycleStatus::Closed),
        "escalated" => Ok(IssueLifecycleStatus::Escalated),
        other => Err(TelemetryStoreError::Query(format!(
            "unknown issue lifecycle status '{other}'"
        ))),
    }
}

pub const fn agent_role_to_str(role: AgentIssueRole) -> &'static str {
    match role {
        AgentIssueRole::Author => "author",
        AgentIssueRole::Reviewer => "reviewer",
    }
}

pub fn str_to_agent_role(raw: &str) -> Result<AgentIssueRole, TelemetryStoreError> {
    match raw {
        "author" => Ok(AgentIssueRole::Author),
        "reviewer" => Ok(AgentIssueRole::Reviewer),
        other => Err(TelemetryStoreError::Query(format!(
            "unknown agent issue role '{other}'"
        ))),
    }
}

/// Encodes a keyset cursor for `list_issue_lifecycles` ordered by
/// `(COALESCE(merged_at, closed_at, updated_at) DESC, repo ASC, issue_number DESC)`.
pub fn encode_lifecycle_cursor(recency_at: DateTime<Utc>, repo: &str, issue_number: u64) -> String {
    format!("{}|{}|{}", format_ts(recency_at), repo, issue_number)
}

/// Decodes a keyset cursor for `list_issue_lifecycles`.
pub fn decode_lifecycle_cursor(cursor: &str) -> Result<(String, String, i64), TelemetryStoreError> {
    let mut parts = cursor.splitn(3, '|');
    let ts_raw = parts
        .next()
        .ok_or_else(|| TelemetryStoreError::Validation("invalid lifecycle cursor".to_string()))?;
    let repo = parts
        .next()
        .ok_or_else(|| TelemetryStoreError::Validation("invalid lifecycle cursor".to_string()))?;
    let issue_raw = parts
        .next()
        .ok_or_else(|| TelemetryStoreError::Validation("invalid lifecycle cursor".to_string()))?;

    // Validate timestamp and issue number.
    let parsed_ts = parse_ts(ts_raw, "cursor.updated_at").map_err(|_| {
        TelemetryStoreError::Validation("invalid lifecycle cursor timestamp".to_string())
    })?;
    let issue_number = issue_raw.parse::<u64>().map_err(|_| {
        TelemetryStoreError::Validation("invalid lifecycle cursor issue_number".to_string())
    })?;
    let issue_i64 = u64_to_i64(issue_number, "cursor.issue_number")?;

    Ok((format_ts(parsed_ts), repo.to_string(), issue_i64))
}
