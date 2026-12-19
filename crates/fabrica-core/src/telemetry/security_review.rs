use super::{
    CorrelationContext, LogLevel, LogRecord, SecretRedactor, StageId, WorkflowId, events,
    fields_from_serialize, redact_log_record,
};
use crate::config::{RepositoryVisibility, SecurityReviewConfig, SecuritySeverity};
use crate::security_review::SecurityReviewTrigger;
use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct VerificationCounts {
    pub confirmed_count: u32,
    pub false_positive_count: u32,
    pub downgraded_count: u32,
    pub uncertain_count: u32,
}

impl VerificationCounts {
    pub fn verification_precision(self) -> Option<f64> {
        let confirmed = f64::from(self.confirmed_count);
        let decided =
            confirmed + f64::from(self.false_positive_count) + f64::from(self.downgraded_count);
        (decided > 0.0).then(|| confirmed / decided)
    }

    fn verified_count(self) -> u64 {
        u64::from(self.confirmed_count)
            + u64::from(self.false_positive_count)
            + u64::from(self.downgraded_count)
            + u64::from(self.uncertain_count)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum SecurityReviewSink {
    Console { redact: bool },
    AuthenticatedPrivate,
}

impl SecurityReviewSink {
    pub fn console(visibility: RepositoryVisibility, config: &SecurityReviewConfig) -> Self {
        Self::Console {
            redact: visibility == RepositoryVisibility::Public && config.redact_public_logs,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingTarget {
    AdvisoryDraft,
    Issue,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeduplicationReason {
    ExistingAdvisory,
    ExistingIssue,
    DismissedWontfix,
    IgnoreList,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingCap {
    MaxFindingsPerRun,
    MaxOpenFindings,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WatermarkBackend {
    GitRef,
    LedgerApi,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecurityReviewSkip {
    Disabled,
    NotDue,
    LockBusy,
    AlreadySatisfied,
    OpenFindingsSaturated,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecurityReviewFailure {
    SchemaInvalid,
    Timeout,
    CreditExceeded,
    FilingBlocked,
    LockLost,
    WatermarkError,
}

#[derive(Debug, Clone, Copy)]
pub enum SecurityReviewPhase {
    Preflight,
    SecurityScan,
    SecurityVerify,
    Filing,
    Watermark,
}

impl SecurityReviewPhase {
    fn stage(self) -> StageId {
        StageId::new(match self {
            Self::Preflight => "preflight",
            Self::SecurityScan => "security_scan",
            Self::SecurityVerify => "security_verify",
            Self::Filing => "filing",
            Self::Watermark => "watermark",
        })
        .expect("canonical security review phase")
    }
}

/// ADR 0015 event fields. Use `record` to apply sink policy before emission.
#[derive(Serialize)]
#[serde(untagged)]
pub enum SecurityReviewEvent<'a> {
    Started {
        trigger: SecurityReviewTrigger,
        scope_mode: &'a str,
        base_sha: Option<&'a str>,
        target_sha: &'a str,
        diff_truncated: bool,
        subsystems: &'a [String],
        scan_model: &'a str,
        verify_model: &'a str,
    },
    ScanCompleted {
        candidate_count: u32,
        filtered_invalid_location_count: u32,
        duration_ms: u64,
        ai_credits: Option<f64>,
    },
    VerifyCompleted {
        #[serde(flatten)]
        counts: VerificationCounts,
        duration_ms: u64,
        ai_credits: Option<f64>,
    },
    FindingFiled {
        target_kind: FindingTarget,
        fingerprint: &'a str,
        category: &'a str,
        severity: SecuritySeverity,
        target_ref: &'a str,
    },
    FindingDeduplicated {
        reason_code: DeduplicationReason,
        fingerprint: &'a str,
    },
    FindingRateLimited {
        cap_kind: FindingCap,
        fingerprint: &'a str,
        severity: SecuritySeverity,
    },
    FilingBlocked {
        fingerprint: &'a str,
        severity: SecuritySeverity,
    },
    WatermarkUpdated {
        previous_sha: Option<&'a str>,
        new_sha: &'a str,
        subsystem_cursor: u64,
        backend: WatermarkBackend,
    },
    WatermarkReset {
        previous_sha: &'a str,
        new_sha: &'a str,
        reason: &'a str,
    },
    Skipped {
        reason_code: SecurityReviewSkip,
    },
    Completed {
        trigger: SecurityReviewTrigger,
        diff_truncated: bool,
        candidate_count: u32,
        #[serde(flatten)]
        counts: VerificationCounts,
        filed_count: u32,
        deduplicated_count: u32,
        rate_limited_count: u32,
        watermark_advanced: bool,
        total_duration_ms: u64,
        total_ai_credits: Option<f64>,
    },
    Failed {
        #[serde(skip)]
        stage: SecurityReviewPhase,
        reason_code: SecurityReviewFailure,
        details: &'a str,
    },
}

impl SecurityReviewEvent<'_> {
    #[must_use]
    pub fn record(
        &self,
        corr: &CorrelationContext,
        workflow_run_id: Uuid,
        ts: DateTime<Utc>,
        sink: SecurityReviewSink,
        redactor: &SecretRedactor,
    ) -> LogRecord {
        use LogLevel::{Info, Warn};
        use SecurityReviewPhase::{Filing, SecurityScan, SecurityVerify, Watermark};
        let (event, level, phase) = match self {
            Self::Started { .. } => (events::SECURITY_REVIEW_STARTED, Info, Some(SecurityScan)),
            Self::ScanCompleted { .. } => (
                events::SECURITY_REVIEW_SCAN_COMPLETED,
                Info,
                Some(SecurityScan),
            ),
            Self::VerifyCompleted { .. } => (
                events::SECURITY_REVIEW_VERIFY_COMPLETED,
                Info,
                Some(SecurityVerify),
            ),
            Self::FindingFiled { .. } => {
                (events::SECURITY_REVIEW_FINDING_FILED, Info, Some(Filing))
            }
            Self::FindingDeduplicated { .. } => (
                events::SECURITY_REVIEW_FINDING_DEDUPLICATED,
                Info,
                Some(Filing),
            ),
            Self::FindingRateLimited { .. } => (
                events::SECURITY_REVIEW_FINDING_RATE_LIMITED,
                Warn,
                Some(Filing),
            ),
            Self::FilingBlocked { .. } => {
                (events::SECURITY_REVIEW_FILING_BLOCKED, Warn, Some(Filing))
            }
            Self::WatermarkUpdated { .. } => (
                events::SECURITY_REVIEW_WATERMARK_UPDATED,
                Info,
                Some(Watermark),
            ),
            Self::WatermarkReset { .. } => (
                events::SECURITY_REVIEW_WATERMARK_RESET,
                Warn,
                Some(Watermark),
            ),
            Self::Skipped { .. } => (events::SECURITY_REVIEW_SKIPPED, Info, None),
            Self::Completed { .. } => (events::SECURITY_REVIEW_COMPLETED, Info, None),
            Self::Failed { stage, .. } => (events::SECURITY_REVIEW_FAILED, Warn, Some(*stage)),
        };
        let ctx = CorrelationContext {
            agent: corr.agent.clone(),
            repo: corr.repo.clone(),
            run_id: corr.run_id.clone(),
            workflow: Some(WorkflowId::security_review()),
            stage: phase.map(SecurityReviewPhase::stage),
            ..Default::default()
        };
        let mut fields = fields_from_serialize(self);
        if !matches!(self, Self::Skipped { .. }) {
            fields.insert("workflow_run_id".into(), workflow_run_id.to_string().into());
        }
        if let Self::VerifyCompleted { counts, .. } | Self::Completed { counts, .. } = self {
            fields.insert(
                "verification_precision".into(),
                counts.verification_precision().into(),
            );
            if matches!(self, Self::VerifyCompleted { .. }) {
                fields.insert("verified_count".into(), counts.verified_count().into());
            }
        }
        if matches!(self, Self::FilingBlocked { .. }) {
            fields.insert("reason_code".into(), "advisory_api_unavailable".into());
        }
        if matches!(sink, SecurityReviewSink::Console { redact: true }) {
            for key in ["fingerprint", "category", "severity", "target_ref"] {
                fields.remove(key);
            }
            if let Some(details) = fields.get_mut("details") {
                *details = crate::secret::REDACTED.into();
            }
        }
        redact_log_record(&LogRecord::new(level, event, &ctx, ts, fields), redactor)
    }
}
