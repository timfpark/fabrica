//! Independent original-merge observations for ADR 0032. No detection-time joins.
use crate::merge_ci::{CI_WINDOW, CiOutcome, Coverage, MergeCi, MergeKey};
use crate::regression::{REGRESSION_WINDOW, RegressionEvidence};
use crate::reversal::{REVERSAL_WINDOW, ReversalEvidence};
use chrono::{DateTime, Utc};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum QualityState {
    Affected,
    CoveredNegative,
    Pending,
    PendingHit,
    Unknown,
    Stale,
    Incomplete,
}

impl QualityState {
    pub fn measured(self) -> bool {
        matches!(self, Self::Affected | Self::CoveredNegative)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum FailureOrigin {
    New,
    Inherited,
    Unknown,
}

#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QualityObservation {
    pub state: QualityState,
    pub source_through: Option<DateTime<Utc>>,
}

fn observation(
    now: DateTime<Utc>,
    deadline: DateTime<Utc>,
    through: Option<DateTime<Utc>>,
    measured: bool,
    hit: bool,
    missing: bool,
) -> QualityObservation {
    use QualityState::{
        Affected, CoveredNegative, Incomplete, Pending, PendingHit, Stale, Unknown,
    };
    let state = if now < deadline {
        if hit { PendingHit } else { Pending }
    } else if measured {
        if hit { Affected } else { CoveredNegative }
    } else if missing {
        Unknown
    } else if through.is_some_and(|t| t < deadline) {
        Stale
    } else {
        Incomplete
    };
    QualityObservation {
        state,
        source_through: through,
    }
}

/// One scoped PR with bounded witnesses, not the raw job lists or maintainer reports.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct QualityContributor {
    pub repo: String,
    pub pr_number: u64,
    pub issue_number: Option<u64>,
    pub author: Option<String>,
    pub model: Option<String>,
    pub untracked: bool,
    pub merged_at: Option<DateTime<Utc>>,
    pub sha: Option<String>,
    /// A batch revision cannot uniquely attribute its CI outcome to this PR.
    pub shared_sha: bool,
    pub first_parent: Option<String>,
    pub ci_failure: QualityObservation,
    pub run_id: Option<u64>,
    pub failed_job_id: Option<u64>,
    pub failed_at: Option<DateTime<Utc>>,
    pub recovered: bool,
    pub origin: Option<FailureOrigin>,
    pub confirmed_regression: QualityObservation,
    pub confirmation_id: Option<u64>,
    pub confirmed_at: Option<DateTime<Utc>>,
    pub seven_day_revert: QualityObservation,
    pub reversal_pr: Option<u64>,
    pub reversal_sha: Option<String>,
    pub reverted_at: Option<DateTime<Utc>>,
}

pub struct QualityEvidence {
    pub key: MergeKey,
    pub issue_number: Option<u64>,
    pub author: Option<String>,
    pub model: Option<String>,
    pub untracked: bool,
    pub merged_at: Option<DateTime<Utc>>,
    pub sha: Option<String>,
    pub shared_sha: bool,
    pub ci: Option<MergeCi>,
    pub parent: Option<MergeCi>,
    pub regression: Option<RegressionEvidence>,
    pub reversal: Option<ReversalEvidence>,
}

impl QualityEvidence {
    pub fn observe(self, now: DateTime<Utc>) -> QualityContributor {
        let delivery = self
            .ci
            .as_ref()
            .and_then(|c| c.delivery.as_ref())
            .filter(|d| {
                d.key == self.key
                    && Some(d.merged_at) == self.merged_at
                    && Some(&d.sha) == self.sha.as_ref()
            });
        let ci = self
            .ci
            .as_ref()
            .filter(|_| delivery.is_some() && !self.shared_sha);
        let regression = self
            .regression
            .as_ref()
            .filter(|r| Some(&r.delivery) == delivery);
        let reversal = self
            .reversal
            .as_ref()
            .filter(|r| Some(&r.delivery) == delivery);
        let failure = ci.and_then(|c| c.failures().min_by_key(|j| (j.completed_at, j.id)));
        let confirmation = regression.and_then(|r| r.confirmed().next());
        let hit = reversal.and_then(ReversalEvidence::hit);
        // Undated candidates are reported separately and never enter a sample.
        let at = self.merged_at.unwrap_or(now);
        let ci_failure = observation(
            now,
            at + CI_WINDOW,
            ci.and_then(|c| c.source_through),
            ci.is_some_and(|c| c.measured_at(now)),
            failure.is_some(),
            ci.is_none_or(|c| c.outcome() == CiOutcome::Missing),
        );
        let confirmed_regression = observation(
            now,
            at + REGRESSION_WINDOW,
            regression.and_then(|r| r.source_through),
            regression.is_some_and(|r| r.coverage_at(now) == Coverage::Covered),
            confirmation.is_some(),
            regression.is_none(),
        );
        let seven_day_revert = observation(
            now,
            at + REVERSAL_WINDOW,
            reversal.and_then(|r| r.history.source_through),
            reversal.is_some_and(|r| r.coverage_at(now) == Coverage::Covered),
            hit.is_some(),
            reversal.is_none(),
        );
        let origin = failure.map(|_| {
            match ci
                .zip(self.parent.as_ref())
                .and_then(|(c, p)| c.has_new_failure(p))
            {
                Some(true) => FailureOrigin::New,
                Some(false) => FailureOrigin::Inherited,
                None => FailureOrigin::Unknown,
            }
        });
        QualityContributor {
            repo: self.key.repo,
            pr_number: self.key.pr_number,
            issue_number: self.issue_number,
            author: self.author,
            model: self.model,
            untracked: self.untracked,
            merged_at: self.merged_at,
            sha: self.sha,
            shared_sha: self.shared_sha,
            first_parent: delivery.map(|d| d.first_parent.clone()),
            ci_failure,
            run_id: ci.and_then(|c| c.run.as_ref()).map(|r| r.run_id),
            failed_job_id: failure.map(|j| j.id),
            failed_at: failure.and_then(|j| j.completed_at),
            recovered: ci.is_some_and(MergeCi::recovered),
            origin,
            confirmed_regression,
            confirmation_id: confirmation.map(|r| r.comment_id),
            confirmed_at: confirmation.map(|r| r.at),
            seven_day_revert,
            reversal_pr: hit.map(|r| r.pr_number),
            reversal_sha: hit.map(|r| r.sha.clone()),
            reverted_at: hit.map(|r| r.landed_at),
        }
    }
}
