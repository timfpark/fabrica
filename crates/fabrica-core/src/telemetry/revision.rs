use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum UpdateMode {
    Auto,
    Pinned,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RevisionStatus {
    #[default]
    Unknown,
    Current,
    Mismatch,
    Pending,
    Stale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UpdateObservation {
    pub default_branch_sha: String,
    pub observed_at: DateTime<Utc>,
    /// Latest earlier mismatch at least one poll apart in this run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_mismatch_at: Option<DateTime<Utc>>,
    pub restart_pending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RunnerRevision {
    /// Embedded binary revision, which may be abbreviated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_sha: Option<String>,
    pub mode: UpdateMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation: Option<UpdateObservation>,
}

fn valid_sha(value: &str) -> bool {
    (7..=40).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

impl RunnerRevision {
    pub fn new(build_sha: &str, mode: UpdateMode) -> Self {
        Self {
            build_sha: valid_sha(build_sha).then(|| build_sha.to_ascii_lowercase()),
            mode,
            observation: None,
        }
    }

    fn matches(&self, remote: &str) -> Option<bool> {
        let build = self.build_sha.as_deref()?;
        if !valid_sha(build) || remote.len() != 40 || !valid_sha(remote) {
            return None;
        }
        Some(remote[..build.len()].eq_ignore_ascii_case(build))
    }

    /// Evaluate at read time, never relative to the last heartbeat.
    pub fn classify(
        &self,
        poll: u64,
        now: DateTime<Utc>,
    ) -> (RevisionStatus, Option<DateTime<Utc>>) {
        let unknown = (RevisionStatus::Unknown, None);
        let Some(obs) = &self.observation else {
            return unknown;
        };
        let Some(ttl) = i64::try_from(poll.saturating_mul(3).max(300))
            .ok()
            .and_then(TimeDelta::try_seconds)
        else {
            return unknown;
        };
        let expires = obs.observed_at.checked_add_signed(ttl);
        if self.mode != UpdateMode::Auto
            || poll == 0
            || obs.observed_at > now
            || expires < Some(now)
        {
            return unknown;
        }
        let Some(matches) = self.matches(&obs.default_branch_sha) else {
            return unknown;
        };
        if obs.restart_pending {
            return (RevisionStatus::Pending, expires);
        }
        if matches {
            return (RevisionStatus::Current, expires);
        }
        if let Some(previous) = obs.previous_mismatch_at
            && separated(previous, obs.observed_at, poll)
            && let Some(until) = previous.checked_add_signed(ttl)
            && until >= now
        {
            return (RevisionStatus::Stale, Some(until));
        }
        (RevisionStatus::Mismatch, expires)
    }
}

fn separated(earlier: DateTime<Utc>, later: DateTime<Utc>, poll: u64) -> bool {
    (later - earlier).num_seconds().max(0).cast_unsigned() >= poll
}

/// Only successful update fetches advance this per-process window. Foreground
/// cycles can finish much faster than a poll, so adjacent checks need not qualify.
pub struct RevisionTracker {
    pub revision: RunnerRevision,
    mismatches: VecDeque<DateTime<Utc>>,
}

impl RevisionTracker {
    pub fn new(revision: RunnerRevision) -> Self {
        Self {
            revision,
            mismatches: VecDeque::new(),
        }
    }

    pub fn observe(&mut self, remote: &str, now: DateTime<Utc>, poll: u64, restart_pending: bool) {
        let mut previous_mismatch_at = None;
        if !restart_pending && self.revision.matches(remote) == Some(false) {
            while self
                .mismatches
                .get(1)
                .is_some_and(|&ts| separated(ts, now, poll))
            {
                self.mismatches.pop_front();
            }
            previous_mismatch_at = self
                .mismatches
                .front()
                .copied()
                .filter(|&ts| separated(ts, now, poll));
            self.mismatches.push_back(now);
        } else {
            self.mismatches.clear();
        }
        self.revision.observation = Some(UpdateObservation {
            default_branch_sha: remote.to_string(),
            observed_at: now,
            previous_mismatch_at,
            restart_pending,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rapid_checks_roll_forward_without_counting_ticks_or_planned_restarts() {
        let mut tracker =
            RevisionTracker::new(RunnerRevision::new("aaaaaaaaaaaa", UpdateMode::Auto));
        let start = DateTime::UNIX_EPOCH;
        let at = |seconds| start + TimeDelta::seconds(seconds);
        let remote = "b".repeat(40);
        for seconds in [0, 20, 40] {
            tracker.observe(&remote, at(seconds), 60, false);
        }
        assert_eq!(
            tracker.revision.classify(60, at(60)).0,
            RevisionStatus::Mismatch
        );
        for seconds in [60, 80, 120, 360] {
            tracker.observe(&remote, at(seconds), 60, false);
            assert_eq!(
                tracker.revision.classify(60, at(seconds)).0,
                RevisionStatus::Stale
            );
        }
        tracker.observe(&"a".repeat(40), at(370), 60, false);
        assert_eq!(
            tracker.revision.classify(60, at(370)).0,
            RevisionStatus::Current
        );
        tracker.observe(&remote, at(450), 60, false);
        assert_eq!(
            tracker.revision.classify(60, at(450)).0,
            RevisionStatus::Mismatch
        );
        tracker.observe(&remote, at(510), 60, true);
        assert_eq!(
            tracker.revision.classify(60, at(510)).0,
            RevisionStatus::Pending
        );
        assert!(
            tracker
                .revision
                .observation
                .unwrap()
                .previous_mismatch_at
                .is_none()
        );
    }
}
