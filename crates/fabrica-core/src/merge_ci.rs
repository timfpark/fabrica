//! Default-branch CI evidence for the delivery cohort in ADR 0032.
use crate::telemetry::{DEFAULT_WORKFLOW, LogRecord, events};
use crate::telemetry_api::{IssueLifecycleStatus, IssueLifecycleSummary};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MERGE_CI_BATCH: u32 = 4;
pub const CI_WINDOW: Duration = Duration::hours(24);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    Immature,
    Missing,
    Covered,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MergeKey {
    pub repo: String,
    pub pr_number: u64,
}

impl MergeKey {
    /// Notifications locate a PR; only GitHub establishes its delivery identity.
    pub fn from_record(record: &LogRecord) -> Option<Self> {
        if record.workflow.as_str() != DEFAULT_WORKFLOW
            || !matches!(
                record.event.as_str(),
                events::PR_MERGED | events::PR_MERGED_RECONCILED
            )
        {
            return None;
        }
        Self::candidate(&record.repo, record.pr_number)
    }

    /// A human merge can reach the lifecycle without a Stage 6 handoff event.
    pub fn from_lifecycle(summary: &IssueLifecycleSummary) -> Option<Self> {
        if summary.workflow.as_str() != DEFAULT_WORKFLOW
            || summary.status != IssueLifecycleStatus::Merged
        {
            return None;
        }
        Self::candidate(&summary.repo, summary.pr_number)
    }

    fn candidate(repo: &str, pr_number: Option<u64>) -> Option<Self> {
        if repo.trim().is_empty() {
            return None;
        }
        Some(Self {
            repo: repo.to_owned(),
            pr_number: pr_number.filter(|n| *n > 0)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedMerge {
    pub key: MergeKey,
    pub default_branch: String,
    pub sha: String,
    pub first_parent: String,
    pub merged_by: String,
    pub merged_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiOutcome {
    Failed,
    Passed,
    Cancelled,
    Pending,
    Missing,
    Incomplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiReadFailure {
    Permission,
    RateLimited,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiRun {
    pub workflow_id: u64,
    pub run_id: u64,
    pub attempt: u32,
    pub created_at: DateTime<Utc>,
    pub outcome: CiOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiJob {
    pub id: u64,
    pub attempt: u32,
    /// Full logical name, including matrix dimensions, not the per-attempt job ID.
    pub name: String,
    pub completed_at: Option<DateTime<Utc>>,
    pub outcome: CiOutcome,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeCi {
    pub delivery: Option<VerifiedMerge>,
    pub run: Option<CiRun>,
    pub jobs: Vec<CiJob>,
    /// Conservative GitHub clock bound for a complete read, never ingestion time.
    pub source_through: Option<DateTime<Utc>>,
    /// Retain the last snapshot on failed refresh without claiming current coverage.
    pub read_failure: Option<CiReadFailure>,
}

impl MergeCi {
    fn in_window(&self, job: &CiJob) -> bool {
        self.delivery.as_ref().is_some_and(|m| {
            job.completed_at
                .is_some_and(|at| (m.merged_at..m.merged_at + CI_WINDOW).contains(&at))
        })
    }

    fn latest(&self, include: impl Fn(&CiJob) -> bool) -> BTreeMap<&str, &CiJob> {
        let mut latest: BTreeMap<&str, &CiJob> = BTreeMap::new();
        for job in &self.jobs {
            if self.in_window(job)
                && include(job)
                && latest
                    .get(job.name.as_str())
                    .is_none_or(|prev| prev.attempt < job.attempt)
            {
                latest.insert(job.name.as_str(), job);
            }
        }
        latest
    }

    /// One outcome per PR, regardless of failing matrix legs or successful retries.
    pub fn outcome(&self) -> CiOutcome {
        if self.delivery.is_none() || self.read_failure.is_some() {
            return CiOutcome::Incomplete;
        }
        let Some(run) = &self.run else {
            return CiOutcome::Missing;
        };
        if self.failures().next().is_some() {
            return CiOutcome::Failed;
        }
        self.window_result(run)
    }

    pub(crate) fn failures(&self) -> impl Iterator<Item = &CiJob> {
        self.jobs
            .iter()
            .filter(|j| j.outcome == CiOutcome::Failed && self.in_window(j))
    }

    // GitHub's run status describes only the newest attempt, even on a late refresh.
    fn window_result(&self, run: &CiRun) -> CiOutcome {
        let latest = self.latest(|_| true);
        let attempt = latest.values().map(|j| j.attempt).max().unwrap_or(1);
        if self
            .jobs
            .iter()
            .any(|j| j.attempt <= attempt && j.completed_at.is_some() && !self.in_window(j))
        {
            return CiOutcome::Incomplete;
        }
        if attempt == run.attempt && run.outcome != CiOutcome::Passed {
            return match run.outcome {
                CiOutcome::Cancelled | CiOutcome::Pending => run.outcome,
                _ => CiOutcome::Incomplete,
            };
        }
        if latest.is_empty()
            || self
                .jobs
                .iter()
                .any(|j| j.attempt <= attempt && j.completed_at.is_none())
        {
            return CiOutcome::Incomplete;
        }
        if latest.values().all(|j| j.outcome == CiOutcome::Passed) {
            CiOutcome::Passed
        } else if latest.values().any(|j| j.outcome == CiOutcome::Cancelled) {
            CiOutcome::Cancelled
        } else {
            CiOutcome::Incomplete
        }
    }

    pub fn recovered(&self) -> bool {
        self.outcome() == CiOutcome::Failed
            && self
                .run
                .as_ref()
                .is_some_and(|r| self.window_result(r) == CiOutcome::Passed)
    }

    pub fn measured_at(&self, cutoff: DateTime<Utc>) -> bool {
        let (Some(merge), Some(through)) = (&self.delivery, self.source_through) else {
            return false;
        };
        let end = merge.merged_at + CI_WINDOW;
        cutoff >= end
            && through >= end
            && matches!(self.outcome(), CiOutcome::Passed | CiOutcome::Failed)
    }

    /// Compare only an exact first parent. This identifies repeat red jobs, not defects.
    pub fn has_new_failure(&self, parent: &Self) -> Option<bool> {
        let merge = self.delivery.as_ref()?;
        let previous = parent.delivery.as_ref()?;
        if merge.key.repo != previous.key.repo
            || merge.default_branch != previous.default_branch
            || merge.first_parent != previous.sha
            || self.run.as_ref()?.workflow_id != parent.run.as_ref()?.workflow_id
            || self.outcome() != CiOutcome::Failed
            || parent.read_failure.is_some()
            || previous.merged_at >= merge.merged_at
            || parent.source_through? < previous.merged_at + CI_WINDOW
        {
            return None;
        }
        // The initial push may still be running when the child merges. A retry
        // after that merge cannot establish a green interval before the child.
        let prior = parent
            .latest(|j| j.attempt == 1 || j.completed_at.is_some_and(|at| at < merge.merged_at));
        let mut result = Some(false);
        for job in self.failures() {
            match prior.get(job.name.as_str()).map(|j| j.outcome) {
                Some(CiOutcome::Passed) => return Some(true),
                Some(CiOutcome::Failed) => (),
                _ => result = None,
            }
        }
        result
    }
}

#[derive(Debug, Clone)]
pub struct MergeCiUpdate {
    pub key: MergeKey,
    pub checked_at: DateTime<Utc>,
    pub next_check: Option<DateTime<Utc>>,
    pub evidence: MergeCi,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn red(pr_number: u64, sha: &str, first_parent: &str, at: DateTime<Utc>) -> MergeCi {
        MergeCi {
            delivery: Some(VerifiedMerge {
                key: MergeKey {
                    repo: "sample/widget".into(),
                    pr_number,
                },
                default_branch: "stable".into(),
                sha: sha.into(),
                first_parent: first_parent.into(),
                merged_by: "operator".into(),
                merged_at: at,
            }),
            run: Some(CiRun {
                workflow_id: 1,
                run_id: pr_number,
                attempt: 1,
                created_at: at,
                outcome: CiOutcome::Failed,
            }),
            jobs: vec![CiJob {
                id: pr_number,
                attempt: 1,
                name: "build (linux)".into(),
                completed_at: Some(at + Duration::minutes(1)),
                outcome: CiOutcome::Failed,
            }],
            source_through: Some(at + CI_WINDOW),
            read_failure: None,
        }
    }

    #[test]
    fn only_the_exact_parent_can_establish_inherited_failure_or_recurrence() {
        let at = DateTime::UNIX_EPOCH;
        let mut parent = red(1, "parent", "base", at);
        let child = red(2, "child", "parent", at + Duration::hours(1));
        assert_eq!(child.has_new_failure(&parent), Some(false));
        let mut retry = parent.jobs[0].clone();
        retry.attempt = 2;
        retry.id = 3;
        retry.outcome = CiOutcome::Passed;
        retry.completed_at = Some(at + Duration::minutes(10));
        parent.jobs.push(retry);
        assert_eq!(child.has_new_failure(&parent), Some(true));
        parent.jobs[1].completed_at = Some(at + Duration::hours(2));
        assert_eq!(child.has_new_failure(&parent), Some(false));
        parent.delivery.as_mut().unwrap().key.repo = "sample/other".into();
        assert_eq!(child.has_new_failure(&parent), None);
        assert_eq!(child.has_new_failure(&red(3, "nearby", "base", at)), None);
    }

    #[test]
    fn overlapping_push_runs_compare_the_parents_own_result() {
        let at = DateTime::UNIX_EPOCH;
        let mut parent = red(1, "parent", "base", at);
        let mut child = red(2, "child", "parent", at + Duration::minutes(5));
        parent.jobs[0].completed_at = Some(at + Duration::minutes(12));
        child.jobs[0].completed_at = Some(at + Duration::minutes(17));
        assert_eq!(child.has_new_failure(&parent), Some(false));
        parent.run.as_mut().unwrap().outcome = CiOutcome::Passed;
        parent.jobs[0].outcome = CiOutcome::Passed;
        assert_eq!(child.has_new_failure(&parent), Some(true));
        parent.source_through = Some(at + Duration::minutes(6));
        assert_eq!(child.has_new_failure(&parent), None);
        parent.source_through = Some(at + Duration::days(3));
        parent.jobs[0].completed_at = Some(at + CI_WINDOW);
        let later = red(3, "later", "parent", at + Duration::days(2));
        assert_eq!(later.has_new_failure(&parent), None);
    }

    #[test]
    fn late_reruns_cannot_change_a_measured_pass() {
        let at = DateTime::UNIX_EPOCH;
        let end = at + CI_WINDOW;
        let mut ci = red(1, "current", "parent", at);
        ci.jobs[0].outcome = CiOutcome::Passed;
        ci.run.as_mut().unwrap().outcome = CiOutcome::Passed;
        assert!(ci.measured_at(end));
        ci.run.as_mut().unwrap().attempt = 2;
        for outcome in [
            CiOutcome::Failed,
            CiOutcome::Cancelled,
            CiOutcome::Pending,
            CiOutcome::Passed,
        ] {
            ci.run.as_mut().unwrap().outcome = outcome;
            ci.jobs.push(CiJob {
                id: 2,
                attempt: 2,
                name: "rerun only".into(),
                completed_at: (outcome != CiOutcome::Pending).then_some(end),
                outcome,
            });
            assert_eq!(ci.outcome(), CiOutcome::Passed, "{outcome:?}");
            assert!(ci.measured_at(end));
            ci.jobs.pop();
        }
    }

    #[test]
    fn only_an_in_window_retry_establishes_recovery() {
        let at = DateTime::UNIX_EPOCH;
        let mut ci = red(1, "current", "parent", at);
        ci.run.as_mut().unwrap().attempt = 2;
        ci.run.as_mut().unwrap().outcome = CiOutcome::Passed;
        ci.jobs.push(CiJob {
            id: 2,
            attempt: 2,
            completed_at: Some(at + CI_WINDOW),
            outcome: CiOutcome::Passed,
            ..ci.jobs[0].clone()
        });
        assert_eq!(ci.outcome(), CiOutcome::Failed);
        assert!(!ci.recovered());
        ci.jobs[1].completed_at = Some(at + Duration::hours(2));
        ci.run.as_mut().unwrap().attempt = 3;
        ci.run.as_mut().unwrap().outcome = CiOutcome::Pending;
        assert!(ci.recovered());
        assert_eq!(ci.outcome(), CiOutcome::Failed);
    }

    #[test]
    fn a_partial_attempt_is_not_a_pass_at_the_deadline() {
        let at = DateTime::UNIX_EPOCH;
        let mut ci = red(1, "current", "parent", at);
        ci.jobs[0].outcome = CiOutcome::Passed;
        ci.run.as_mut().unwrap().outcome = CiOutcome::Passed;
        ci.jobs.push(CiJob {
            id: 2,
            name: "build (mac)".into(),
            completed_at: Some(at + CI_WINDOW),
            ..ci.jobs[0].clone()
        });
        assert_eq!(ci.outcome(), CiOutcome::Incomplete);
    }

    #[test]
    fn coverage_needs_both_clocks_and_half_open_completion_window() {
        let at = DateTime::UNIX_EPOCH;
        let end = at + CI_WINDOW;
        let mut ci = red(1, "current", "parent", at);
        assert!(!ci.measured_at(end - Duration::seconds(1)));
        assert!(ci.measured_at(end));
        ci.source_through = Some(end - Duration::seconds(1));
        assert!(!ci.measured_at(end));
        ci.jobs[0].completed_at = Some(end);
        assert_eq!(ci.outcome(), CiOutcome::Incomplete);
    }
}
