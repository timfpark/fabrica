use crate::telemetry::WorkflowId;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

pub const BACKLOG_LOCK_REF: &str = "refs/fabrica/locks/backlog";
pub const BACKLOG_LOCK_REF_PATH: &str = "fabrica/locks/backlog";
pub const SECURITY_REVIEW_LOCK_REF: &str = "refs/fabrica/locks/security_review";
pub const LOCK_SCHEMA_VERSION: u32 = 1;
pub const LOCK_SUBJECT_LINE: &str = "fabrica:lock refs/fabrica/locks/backlog";
pub const MIN_EFFECTIVE_TTL_SECONDS: u64 = 10;
pub const MIN_MAX_EFFECTIVE_TTL_SECONDS: u64 = 300;
pub const STALE_DELETE_JITTER_MIN_MS: u64 = 100;
pub const STALE_DELETE_JITTER_MAX_MS: u64 = 500;

/// Purpose recorded in the canonical lock commit (ADRs 0004 and 0015).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LockPurpose {
    Claim,
    Outcome,
    Release,
    Complete,
    Decompose,
    Groom,
    SecurityReview,
}

impl LockPurpose {
    pub fn matches_ref(self, lock_ref: &str) -> bool {
        match lock_ref {
            BACKLOG_LOCK_REF => self != Self::SecurityReview,
            SECURITY_REVIEW_LOCK_REF => self == Self::SecurityReview,
            _ => true,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claim => "claim",
            Self::Outcome => "outcome",
            Self::Release => "release",
            Self::Complete => "complete",
            Self::Decompose => "decompose",
            Self::Groom => "groom",
            Self::SecurityReview => "security_review",
        }
    }
}

impl fmt::Display for LockPurpose {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LockPurpose {
    type Err = LockMetadataParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "claim" => Ok(Self::Claim),
            "outcome" => Ok(Self::Outcome),
            "release" => Ok(Self::Release),
            "complete" => Ok(Self::Complete),
            "decompose" => Ok(Self::Decompose),
            "groom" => Ok(Self::Groom),
            "security_review" => Ok(Self::SecurityReview),
            other => Err(LockMetadataParseError::InvalidField {
                field: "purpose",
                value: other.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LockMetadataParseError {
    #[error("lock commit message missing canonical 'fabrica:lock <ref>' subject")]
    InvalidSubject,

    #[error("lock commit message missing blank separator line after subject")]
    MissingSeparatorLine,

    #[error("malformed key-value line in lock commit message: '{0}'")]
    MalformedLine(String),

    #[error("duplicate field '{0}' in lock commit message")]
    DuplicateField(String),

    #[error("missing required field '{0}' in lock commit message")]
    MissingField(&'static str),

    #[error("invalid value for field '{field}': '{value}'")]
    InvalidField { field: &'static str, value: String },
}

/// Canonical `key: value` metadata embedded in acquisition and renewal commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockCommitMetadata {
    pub schema_version: u32,
    pub lock_ref: String,
    pub lock_id: String,
    pub holder: String,
    pub run_id: String,
    pub purpose: LockPurpose,
    pub issue_number: Option<u64>,
    pub acquired_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renewed_at: Option<DateTime<Utc>>,
    pub expires_at: DateTime<Utc>,
    pub ttl_seconds: u64,
}

impl LockCommitMetadata {
    pub fn new(
        lock_id: impl Into<String>,
        holder: impl Into<String>,
        run_id: impl Into<String>,
        purpose: LockPurpose,
        issue_number: Option<u64>,
        acquired_at: DateTime<Utc>,
        ttl_seconds: u64,
    ) -> Self {
        let clamped_acquired = truncate_to_seconds(acquired_at);
        let expires_at = lock_deadline(clamped_acquired, ttl_seconds);
        Self {
            schema_version: LOCK_SCHEMA_VERSION,
            lock_ref: match purpose {
                LockPurpose::SecurityReview => SECURITY_REVIEW_LOCK_REF,
                _ => BACKLOG_LOCK_REF,
            }
            .to_string(),
            lock_id: lock_id.into(),
            holder: holder.into(),
            run_id: run_id.into(),
            purpose,
            issue_number,
            acquired_at: clamped_acquired,
            renewed_at: None,
            expires_at,
            ttl_seconds,
        }
    }

    pub fn stamp_renewal(&mut self, now: DateTime<Utc>) {
        let renewed = truncate_to_seconds(now);
        self.renewed_at = Some(renewed);
        self.expires_at = lock_deadline(renewed, self.ttl_seconds);
    }

    /// Formats the canonical UTF-8 LF commit message per ADR 0004 Section 4.
    pub fn format_message(&self) -> String {
        let mut lines = vec![
            format!("fabrica:lock {}", self.lock_ref),
            String::new(),
            format!("schema_version: {}", self.schema_version),
            format!("lock_ref: {}", self.lock_ref),
            format!("lock_id: {}", self.lock_id),
            format!("holder: {}", self.holder),
            format!("run_id: {}", self.run_id),
            format!("purpose: {}", self.purpose),
        ];
        if let Some(issue) = self.issue_number {
            lines.push(format!("issue_number: {issue}"));
        }
        lines.push(format!(
            "acquired_at: {}",
            self.acquired_at.to_rfc3339_opts(SecondsFormat::Secs, true)
        ));
        if let Some(renewed) = self.renewed_at {
            lines.push(format!(
                "renewed_at: {}",
                renewed.to_rfc3339_opts(SecondsFormat::Secs, true)
            ));
        }
        lines.push(format!(
            "expires_at: {}",
            self.expires_at.to_rfc3339_opts(SecondsFormat::Secs, true)
        ));
        lines.push(format!("ttl_seconds: {}", self.ttl_seconds));
        lines.join("\n")
    }

    /// Bind the metadata to the ref actually read, not just the commit subject.
    pub fn parse_for_ref(raw: &str, expected: &str) -> Result<Self, LockMetadataParseError> {
        let metadata = Self::parse_message(raw)?;
        if metadata.lock_ref != expected {
            return Err(LockMetadataParseError::InvalidField {
                field: "lock_ref",
                value: metadata.lock_ref,
            });
        }
        Ok(metadata)
    }

    /// Parses a canonical `key: value` lock commit message.
    pub fn parse_message(raw: &str) -> Result<Self, LockMetadataParseError> {
        let normalized = raw.replace("\r\n", "\n");
        let mut lines = normalized.lines();

        let subject_ref = lines
            .next()
            .and_then(|line| line.strip_prefix("fabrica:lock "))
            .filter(|name| {
                name.strip_prefix("refs/fabrica/locks/")
                    .is_some_and(|suffix| suffix != "runner" && WorkflowId::is_valid(suffix))
            })
            .ok_or(LockMetadataParseError::InvalidSubject)?;

        let sep = lines
            .next()
            .ok_or(LockMetadataParseError::MissingSeparatorLine)?;
        if !sep.is_empty() {
            return Err(LockMetadataParseError::MissingSeparatorLine);
        }

        let mut map: BTreeMap<String, String> = BTreeMap::new();
        for line in lines {
            if line.trim().is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once(": ") else {
                return Err(LockMetadataParseError::MalformedLine(line.to_string()));
            };
            let key_trimmed = key.trim();
            if key_trimmed.is_empty() {
                return Err(LockMetadataParseError::MalformedLine(line.to_string()));
            }
            if map
                .insert(key_trimmed.to_string(), value.trim().to_string())
                .is_some()
            {
                return Err(LockMetadataParseError::DuplicateField(
                    key_trimmed.to_string(),
                ));
            }
        }

        let require = |field: &'static str| -> Result<&str, LockMetadataParseError> {
            map.get(field)
                .map(String::as_str)
                .filter(|v| !v.is_empty())
                .ok_or(LockMetadataParseError::MissingField(field))
        };

        let schema_version_raw = require("schema_version")?;
        let schema_version = schema_version_raw.parse::<u32>().map_err(|_| {
            LockMetadataParseError::InvalidField {
                field: "schema_version",
                value: schema_version_raw.to_string(),
            }
        })?;
        if schema_version != LOCK_SCHEMA_VERSION {
            return Err(LockMetadataParseError::InvalidField {
                field: "schema_version",
                value: schema_version_raw.to_string(),
            });
        }

        let lock_ref = require("lock_ref")?.to_string();
        if lock_ref != subject_ref {
            return Err(LockMetadataParseError::InvalidField {
                field: "lock_ref",
                value: lock_ref,
            });
        }

        let lock_id = require("lock_id")?.to_string();
        let holder = require("holder")?.to_string();
        let run_id = require("run_id")?.to_string();
        let purpose = require("purpose")?.parse::<LockPurpose>()?;
        if !purpose.matches_ref(&lock_ref) {
            return Err(LockMetadataParseError::InvalidField {
                field: "purpose",
                value: purpose.to_string(),
            });
        }

        let issue_number = match map.get("issue_number") {
            Some(raw_num) if !raw_num.is_empty() => {
                let parsed = raw_num
                    .parse::<u64>()
                    .ok()
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| LockMetadataParseError::InvalidField {
                        field: "issue_number",
                        value: raw_num.clone(),
                    })?;
                Some(parsed)
            }
            _ => None,
        };

        let timestamp = |field| {
            let value = require(field)?;
            DateTime::parse_from_rfc3339(value)
                .map(|dt| dt.with_timezone(&Utc))
                .map_err(|_| LockMetadataParseError::InvalidField {
                    field,
                    value: value.to_string(),
                })
        };
        let acquired_at = timestamp("acquired_at")?;
        let renewed_at = map
            .get("renewed_at")
            .map(|_| timestamp("renewed_at"))
            .transpose()?;
        let expires_at = timestamp("expires_at")?;

        let ttl_raw = require("ttl_seconds")?;
        let ttl_seconds = ttl_raw
            .parse::<u64>()
            .ok()
            .filter(|&n| n >= 1)
            .ok_or_else(|| LockMetadataParseError::InvalidField {
                field: "ttl_seconds",
                value: ttl_raw.to_string(),
            })?;

        Ok(Self {
            schema_version,
            lock_ref,
            lock_id,
            holder,
            run_id,
            purpose,
            issue_number,
            acquired_at,
            renewed_at,
            expires_at,
            ttl_seconds,
        })
    }
}

fn truncate_to_seconds(dt: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(dt.timestamp(), 0).unwrap_or(dt)
}

/// Clamps a parsed `ttl_seconds` into `[10, max(configured_ttl * 2, 300)]`, falling back to
/// `configured_ttl` (also clamped) when the lock commit message is missing or malformed.
/// Returns `(effective_ttl_seconds, used_fallback)`.
pub fn clamp_ttl_seconds(parsed_ttl: Option<u64>, configured_ttl: u64) -> (u64, bool) {
    let max_ttl = configured_ttl
        .saturating_mul(2)
        .max(MIN_MAX_EFFECTIVE_TTL_SECONDS);
    match parsed_ttl {
        Some(raw) => (raw.clamp(MIN_EFFECTIVE_TTL_SECONDS, max_ttl), false),
        None => (
            configured_ttl.clamp(MIN_EFFECTIVE_TTL_SECONDS, max_ttl),
            true,
        ),
    }
}

/// Server-clock expiry evaluation result per ADR 0004 Section 4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockExpiryEvaluation {
    pub expired: bool,
    pub effective_ttl_seconds: u64,
    /// Lease expiry before the grace period for takeover.
    pub expires_at: DateTime<Utc>,
    pub expiry_deadline: DateTime<Utc>,
    /// Positive when expired (`server_now - expiry_deadline`); zero or negative otherwise.
    pub expired_by_seconds: i64,
}

pub(crate) fn lock_deadline(start: DateTime<Utc>, seconds: u64) -> DateTime<Utc> {
    i64::try_from(seconds)
        .ok()
        .and_then(Duration::try_seconds)
        .and_then(|duration| start.checked_add_signed(duration))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// Evaluates whether an existing lock commit is expired strictly using GitHub's server clock:
/// `server_now > committer.date + effective_ttl_seconds + clock_skew_grace_seconds`.
pub fn evaluate_lock_expiry(
    server_now: DateTime<Utc>,
    committer_date: DateTime<Utc>,
    effective_ttl_seconds: u64,
    clock_skew_grace_seconds: u64,
) -> LockExpiryEvaluation {
    let expires_at = lock_deadline(committer_date, effective_ttl_seconds);
    let expiry_deadline = lock_deadline(expires_at, clock_skew_grace_seconds);
    let expired = server_now > expiry_deadline;
    let expired_by_seconds = server_now
        .signed_duration_since(expiry_deadline)
        .num_seconds();

    LockExpiryEvaluation {
        expired,
        effective_ttl_seconds,
        expires_at,
        expiry_deadline,
        expired_by_seconds,
    }
}

/// Outcome of ADR 0004 pre-write ownership and remaining-TTL fencing check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FencingCheckResult {
    Valid {
        remaining_ttl_seconds: i64,
    },
    OwnershipLost {
        observed_sha: Option<String>,
    },
    InsufficientTtl {
        remaining_ttl_seconds: i64,
        required_seconds: u64,
    },
}

/// Enforces pre-write ownership and remaining-TTL fencing immediately before mutating GitHub:
/// `observed_sha == expected_sha` AND `server_now <= committer_date + ttl_seconds - min_remaining_ttl_seconds`.
pub fn evaluate_pre_write_fencing(
    observed_sha: Option<&str>,
    expected_sha: &str,
    server_now: DateTime<Utc>,
    committer_date: DateTime<Utc>,
    ttl_seconds: u64,
    min_remaining_ttl_seconds: u64,
) -> FencingCheckResult {
    if observed_sha != Some(expected_sha) {
        return FencingCheckResult::OwnershipLost {
            observed_sha: observed_sha.map(str::to_string),
        };
    }

    let lease_end = lock_deadline(committer_date, ttl_seconds);
    let remaining_ttl_seconds = lease_end.signed_duration_since(server_now).num_seconds();

    if server_now <= lease_end
        && remaining_ttl_seconds >= i64::try_from(min_remaining_ttl_seconds).unwrap_or(i64::MAX)
    {
        FencingCheckResult::Valid {
            remaining_ttl_seconds,
        }
    } else {
        FencingCheckResult::InsufficientTtl {
            remaining_ttl_seconds,
            required_seconds: min_remaining_ttl_seconds,
        }
    }
}

/// Computes equal-jitter exponential backoff in milliseconds per ADR 0004 Section 4:
/// `cap_ms = min(max_backoff_ms, initial_backoff_ms * 2^(k - 1))`,
/// `backoff_ms = random_int(floor(cap_ms / 2), cap_ms)` where `k` is 1-based attempt number.
/// `jitter_unit` is in `[0.0, 1.0)`.
pub fn compute_equal_jitter_backoff_ms(
    attempt_1_based: u32,
    initial_backoff_ms: u64,
    max_backoff_ms: u64,
    jitter_unit: f64,
) -> u64 {
    let shift = attempt_1_based.saturating_sub(1).min(63);
    let multiplier = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
    let cap_ms = max_backoff_ms.min(initial_backoff_ms.saturating_mul(multiplier));
    let half = cap_ms / 2;
    let span = cap_ms.saturating_sub(half);
    half.saturating_add(sample_inclusive_range(span, jitter_unit))
}

/// Computes the race-mitigating stale-lock deletion jitter in `[100, 500] ms`.
pub fn compute_stale_delete_jitter_ms(jitter_unit: f64) -> u64 {
    let span = STALE_DELETE_JITTER_MAX_MS - STALE_DELETE_JITTER_MIN_MS;
    STALE_DELETE_JITTER_MIN_MS + sample_inclusive_range(span, jitter_unit)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn sample_inclusive_range(span: u64, jitter_unit: f64) -> u64 {
    if span == 0 {
        return 0;
    }
    let clamped = if jitter_unit.is_finite() {
        jitter_unit.clamp(0.0, 0.999_999_999)
    } else {
        0.0
    };
    let offset = (clamped * ((span.saturating_add(1)) as f64)).floor() as u64;
    offset.min(span)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn round_trips_canonical_lock_commit_message_with_and_without_issue_number() {
        let acquired = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();
        let meta = LockCommitMetadata::new(
            "7b4e1c2a-9f30-4d8e-a1b2-3c4d5e6f7a8b",
            "agent-alpha",
            "8f3b2c4e-9d1a-4b7f-a2c1-5e6d7f8a9b0c",
            LockPurpose::Claim,
            Some(42),
            acquired,
            60,
        );

        let rendered = meta.format_message();
        assert_eq!(
            rendered,
            "fabrica:lock refs/fabrica/locks/backlog\n\
\n\
schema_version: 1\n\
lock_ref: refs/fabrica/locks/backlog\n\
lock_id: 7b4e1c2a-9f30-4d8e-a1b2-3c4d5e6f7a8b\n\
holder: agent-alpha\n\
run_id: 8f3b2c4e-9d1a-4b7f-a2c1-5e6d7f8a9b0c\n\
purpose: claim\n\
issue_number: 42\n\
acquired_at: 2026-12-10T18:30:00Z\n\
expires_at: 2026-12-10T18:31:00Z\n\
ttl_seconds: 60"
        );
        assert_eq!(LockCommitMetadata::parse_message(&rendered).unwrap(), meta);
        for purpose in [LockPurpose::Decompose, LockPurpose::Groom] {
            let edit = LockCommitMetadata {
                purpose,
                ..meta.clone()
            };
            assert_eq!(
                LockCommitMetadata::parse_message(&edit.format_message()).unwrap(),
                edit
            );
        }

        let without_issue = LockCommitMetadata::new(
            "11111111-1111-4111-8111-111111111111",
            "agent-beta",
            "22222222-2222-4222-8222-222222222222",
            LockPurpose::Complete,
            None,
            acquired,
            90,
        );
        let msg2 = without_issue.format_message();
        assert!(!msg2.contains("issue_number:"));
        assert_eq!(
            LockCommitMetadata::parse_message(&msg2).unwrap(),
            without_issue
        );
    }

    #[test]
    fn workflow_metadata_binds_subject_to_ref_and_preserves_acquisition_on_renewal() {
        let start = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();
        let mut meta = LockCommitMetadata::new(
            "lock",
            "worker",
            "run",
            LockPurpose::SecurityReview,
            None,
            start,
            900,
        );
        let original = meta.format_message();
        assert!(original.starts_with("fabrica:lock refs/fabrica/locks/security_review\n\n"));
        assert!(original.contains("\npurpose: security_review\n"));
        assert!(!original.contains("renewed_at:"));
        assert!(LockCommitMetadata::parse_for_ref(&original, BACKLOG_LOCK_REF).is_err());
        assert!(
            LockCommitMetadata::parse_message(&original.replacen("security_review", "other", 1))
                .is_err()
        );
        meta.stamp_renewal(start + Duration::seconds(300));
        let renewed = meta.format_message();
        assert_eq!(LockCommitMetadata::parse_message(&renewed).unwrap(), meta);
        assert_eq!(meta.acquired_at, start);
        assert_eq!(meta.expires_at, start + Duration::seconds(1200));
        assert!(renewed.contains("\nrenewed_at: 2026-12-10T18:35:00Z\n"));
        assert!(LockCommitMetadata::parse_message(&renewed.replace("18:35:00Z", "bad")).is_err());
        for name in ["runner", "runner/worker", "../other", ""] {
            assert!(
                LockCommitMetadata::parse_message(
                    &renewed.replace("locks/security_review", &format!("locks/{name}"))
                )
                .is_err()
            );
        }
        assert_eq!(clamp_ttl_seconds(Some(9999), 900), (1800, false));
    }

    #[test]
    fn rejects_malformed_lock_commit_messages() {
        assert!(matches!(
            LockCommitMetadata::parse_message("wrong subject\n\nschema_version: 1"),
            Err(LockMetadataParseError::InvalidSubject)
        ));
        assert!(matches!(
            LockCommitMetadata::parse_message(
                "fabrica:lock refs/fabrica/locks/backlog\nschema_version: 1"
            ),
            Err(LockMetadataParseError::MissingSeparatorLine)
        ));
        assert!(matches!(
            LockCommitMetadata::parse_message(
                "fabrica:lock refs/fabrica/locks/backlog\n\nschema_version: 2\nlock_ref: refs/fabrica/locks/backlog"
            ),
            Err(LockMetadataParseError::InvalidField {
                field: "schema_version",
                ..
            })
        ));
    }

    #[test]
    fn clamps_ttl_and_evaluates_server_clock_expiry_with_grace() {
        assert_eq!(clamp_ttl_seconds(Some(5), 60), (10, false));
        assert_eq!(clamp_ttl_seconds(Some(60), 60), (60, false));
        assert_eq!(clamp_ttl_seconds(Some(9999), 60), (300, false));
        assert_eq!(clamp_ttl_seconds(Some(500), 200), (400, false));
        assert_eq!(clamp_ttl_seconds(None, 60), (60, true));

        let committer_date = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();
        // Exactly at deadline (60 + 5 = 65s): NOT expired (strict >)
        let at_boundary = Utc.with_ymd_and_hms(2026, 12, 10, 18, 31, 5).unwrap();
        let eval_boundary = evaluate_lock_expiry(at_boundary, committer_date, 60, 5);
        assert!(!eval_boundary.expired);
        assert_eq!(eval_boundary.expired_by_seconds, 0);

        // One second past deadline: expired
        let past = Utc.with_ymd_and_hms(2026, 12, 10, 18, 31, 6).unwrap();
        let eval_past = evaluate_lock_expiry(past, committer_date, 60, 5);
        assert!(eval_past.expired);
        assert_eq!(eval_past.expired_by_seconds, 1);
    }

    #[test]
    fn enforces_pre_write_ownership_and_remaining_ttl_fencing() {
        let committer_date = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        // Matching SHA with exactly 10s remaining (boundary inclusive): Valid
        let at_margin = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 50).unwrap();
        assert_eq!(
            evaluate_pre_write_fencing(Some("sha-a"), "sha-a", at_margin, committer_date, 60, 10),
            FencingCheckResult::Valid {
                remaining_ttl_seconds: 10
            }
        );

        // Matching SHA with 9s remaining (< 10s required): InsufficientTtl
        let too_late = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 51).unwrap();
        assert_eq!(
            evaluate_pre_write_fencing(Some("sha-a"), "sha-a", too_late, committer_date, 60, 10),
            FencingCheckResult::InsufficientTtl {
                remaining_ttl_seconds: 9,
                required_seconds: 10
            }
        );

        // Mismatched or missing SHA: OwnershipLost
        assert_eq!(
            evaluate_pre_write_fencing(Some("sha-b"), "sha-a", at_margin, committer_date, 60, 10),
            FencingCheckResult::OwnershipLost {
                observed_sha: Some("sha-b".to_string())
            }
        );
        assert_eq!(
            evaluate_pre_write_fencing(None, "sha-a", at_margin, committer_date, 60, 10),
            FencingCheckResult::OwnershipLost { observed_sha: None }
        );
    }

    #[test]
    fn computes_equal_jitter_backoff_and_stale_delete_jitter() {
        // Attempt 1: cap=500 -> [250, 500]
        assert_eq!(compute_equal_jitter_backoff_ms(1, 500, 8000, 0.0), 250);
        assert_eq!(
            compute_equal_jitter_backoff_ms(1, 500, 8000, 0.999_999),
            500
        );
        // Attempt 2: cap=1000 -> [500, 1000]
        assert_eq!(compute_equal_jitter_backoff_ms(2, 500, 8000, 0.0), 500);
        assert_eq!(
            compute_equal_jitter_backoff_ms(2, 500, 8000, 0.999_999),
            1000
        );
        // Attempt 5: cap=min(8000, 8000)=8000 -> [4000, 8000]
        assert_eq!(compute_equal_jitter_backoff_ms(5, 500, 8000, 0.0), 4000);
        assert_eq!(
            compute_equal_jitter_backoff_ms(5, 500, 8000, 0.999_999),
            8000
        );
        // Attempt 8: capped at 8000
        assert_eq!(
            compute_equal_jitter_backoff_ms(8, 500, 8000, 0.999_999),
            8000
        );

        // Stale delete jitter: [100, 500]
        assert_eq!(compute_stale_delete_jitter_ms(0.0), 100);
        assert_eq!(compute_stale_delete_jitter_ms(0.999_999), 500);
    }
}
