//! Default-branch CI evidence for the delivery cohort in ADR 0032.
use crate::telemetry::{DEFAULT_WORKFLOW, LogRecord, events};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MERGE_CI_BATCH: u32 = 4;
pub const CI_WINDOW: Duration = Duration::hours(24);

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
            || record.repo.trim().is_empty()
        {
            return None;
        }
        Some(Self {
            repo: record.repo.clone(),
            pr_number: record.pr_number.filter(|n| *n > 0)?,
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
    fn latest(&self, before: DateTime<Utc>) -> BTreeMap<&str, &CiJob> {
        let mut latest: BTreeMap<&str, &CiJob> = BTreeMap::new();
        for job in &self.jobs {
            if job.completed_at.is_some_and(|at| at < before)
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
        match run.outcome {
            CiOutcome::Passed if self.all_passed() => CiOutcome::Passed,
            CiOutcome::Cancelled | CiOutcome::Pending => run.outcome,
            _ => CiOutcome::Incomplete,
        }
    }

    fn failures(&self) -> impl Iterator<Item = &CiJob> {
        self.jobs.iter().filter(|job| {
            job.outcome == CiOutcome::Failed
                && self.delivery.as_ref().is_some_and(|m| {
                    job.completed_at
                        .is_some_and(|at| (m.merged_at..m.merged_at + CI_WINDOW).contains(&at))
                })
        })
    }

    fn all_passed(&self) -> bool {
        let Some(merge) = &self.delivery else {
            return false;
        };
        let latest = self.latest(merge.merged_at + CI_WINDOW);
        !latest.is_empty()
            && self.jobs.iter().all(|j| {
                latest
                    .get(j.name.as_str())
                    .is_some_and(|v| v.outcome == CiOutcome::Passed)
            })
    }

    pub fn recovered(&self) -> bool {
        self.outcome() == CiOutcome::Failed
            && self
                .run
                .as_ref()
                .is_some_and(|r| r.outcome == CiOutcome::Passed)
            && self.all_passed()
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
            || parent.source_through? < merge.merged_at
        {
            return None;
        }
        let prior = parent.latest(merge.merged_at);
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
