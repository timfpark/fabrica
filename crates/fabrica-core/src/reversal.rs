//! Default-branch inverse changes attributed to the original delivery (ADR 0032).
pub use crate::merge_ci::Coverage;
use crate::merge_ci::VerifiedMerge;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

pub const REVERSAL_WINDOW: Duration = Duration::days(7);
pub const REVERSAL_BATCH: u32 = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reversal {
    pub sha: String,
    pub first_parent: String,
    pub pr_number: u64,
    pub landed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unresolved {
    Partial(String),
    AmbiguousLanding(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    pub head: String,
    pub source_through: Option<DateTime<Utc>>,
    pub first: Option<Reversal>,
    pub later: Option<Reversal>,
    pub unresolved: Option<Unresolved>,
}

impl History {
    /// Keep bounded witnesses, never a count of commits or a net tree state.
    pub fn observe(&mut self, merge: &VerifiedMerge, reversal: Reversal) {
        if reversal.landed_at < merge.merged_at
            || self
                .source_through
                .is_some_and(|at| reversal.landed_at > at)
        {
            self.unresolved = Some(Unresolved::AmbiguousLanding(reversal.sha));
            return;
        }
        let slot = if reversal.landed_at < merge.merged_at + REVERSAL_WINDOW {
            &mut self.first
        } else {
            &mut self.later
        };
        if slot
            .as_ref()
            .is_none_or(|old| (old.landed_at, &old.sha) > (reversal.landed_at, &reversal.sha))
        {
            *slot = Some(reversal);
        }
    }
}

/// A pinned walk is not evidence until its first-parent chain reaches the delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scan {
    pub cursor: String,
    pub history: History,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReversalEvidence {
    pub delivery: VerifiedMerge,
    pub history: History,
    pub pending: Option<Scan>,
    pub read_failed: bool,
}

impl ReversalEvidence {
    pub fn hit(&self) -> Option<&Reversal> {
        self.history.first.as_ref()
    }

    pub fn coverage_at(&self, cutoff: DateTime<Utc>) -> Coverage {
        let deadline = self.delivery.merged_at + REVERSAL_WINDOW;
        if cutoff < deadline {
            Coverage::Immature
        } else if !self.read_failed
            && self.pending.is_none()
            && self
                .history
                .source_through
                .is_some_and(|through| through >= deadline)
            && (self.hit().is_some() || self.history.unresolved.is_none())
        {
            Coverage::Covered
        } else {
            Coverage::Missing
        }
    }

    pub fn covered_negative_at(&self, cutoff: DateTime<Utc>) -> bool {
        self.coverage_at(cutoff) == Coverage::Covered && self.hit().is_none()
    }
}

#[derive(Debug, Clone)]
pub struct ReversalUpdate {
    pub checked_at: DateTime<Utc>,
    pub next_check: DateTime<Utc>,
    pub evidence: ReversalEvidence,
}
