use super::normalize_filter;
use fabrica_core::diagnostics::is_bot_login;
use fabrica_core::telemetry::{LogRecord, events};
use fabrica_core::telemetry_api::{
    EventWorkItemFilter, IssueLifecycleSummary, MergedIssueThroughputRecord, TelemetryStore,
    TelemetryStoreError,
};
use std::collections::BTreeSet;

/// The same attribution inputs are available on both lifecycle projections.
pub(super) struct Merge<'a> {
    repo: &'a str,
    issue: u64,
    pr: Option<u64>,
    trace: &'a str,
    handoff: bool,
    merged_by: Option<&'a str>,
    owner: Option<&'a str>,
}

impl<'a> From<&'a IssueLifecycleSummary> for Merge<'a> {
    fn from(row: &'a IssueLifecycleSummary) -> Self {
        Self {
            repo: &row.repo,
            issue: row.issue_number,
            pr: row.pr_number,
            trace: &row.issue_trace_id,
            handoff: row.handoff_at.is_some(),
            merged_by: row.merged_by.as_deref(),
            owner: row.owner_agent.as_deref(),
        }
    }
}

impl<'a> From<&'a MergedIssueThroughputRecord> for Merge<'a> {
    fn from(row: &'a MergedIssueThroughputRecord) -> Self {
        Self {
            repo: &row.repo,
            issue: row.issue_number,
            pr: row.pr_number,
            trace: &row.issue_trace_id,
            handoff: row.handoff_at.is_some(),
            merged_by: row.merged_by.as_deref(),
            owner: row.owner_agent.as_deref(),
        }
    }
}

fn work_items(
    repo: &str,
    issue: Option<u64>,
    pr: Option<u64>,
    trace: Option<&str>,
) -> impl Iterator<Item = EventWorkItemFilter> + use<> {
    [
        issue.map(|issue_number| EventWorkItemFilter::Issue {
            repo: repo.to_owned(),
            issue_number,
        }),
        pr.map(|pr_number| EventWorkItemFilter::Pr {
            repo: repo.to_owned(),
            pr_number,
        }),
        normalize_filter(trace).map(|trace| EventWorkItemFilter::IssueTrace {
            repo: repo.to_owned(),
            issue_trace_id: trace.to_owned(),
        }),
    ]
    .into_iter()
    .flatten()
}

#[derive(Default)]
pub(super) struct RunnerMerges {
    items: BTreeSet<EventWorkItemFilter>,
}

impl RunnerMerges {
    pub(super) fn record(&mut self, event: &LogRecord) {
        self.items.extend(work_items(
            &event.repo,
            event.issue_number,
            event.pr_number,
            event.issue_trace_id.as_deref(),
        ));
    }

    pub(super) fn is_human(&self, merge: &Merge<'_>) -> bool {
        merge.handoff
            || (is_human_merger(merge.merged_by, merge.owner)
                && !merge.work_items().any(|item| self.items.contains(&item)))
    }

    /// A peer runner may have emitted `pr.merged` outside the author or time slice.
    /// These events are evidence only: they never add merges to either population.
    pub(super) async fn complete<'a, S: TelemetryStore + ?Sized>(
        &mut self,
        store: &S,
        merges: impl Iterator<Item = Merge<'a>>,
    ) -> Result<(), TelemetryStoreError> {
        let missing: BTreeSet<_> = merges
            .filter(|merge| !merge.handoff && self.is_human(merge))
            .flat_map(|merge| merge.work_items())
            .collect();
        if !missing.is_empty() {
            let filters: Vec<_> = missing.into_iter().collect();
            for stored in store
                .list_events_for_work_items(&[events::PR_MERGED], &filters, None)
                .await?
            {
                self.record(&stored.record);
            }
        }
        Ok(())
    }
}

impl Merge<'_> {
    fn work_items(&self) -> impl Iterator<Item = EventWorkItemFilter> + use<> {
        work_items(self.repo, Some(self.issue), self.pr, Some(self.trace))
    }
}

fn is_human_merger(merged_by: Option<&str>, owner_agent: Option<&str>) -> bool {
    let Some(merger) = merged_by.map(str::trim).filter(|login| !login.is_empty()) else {
        return false;
    };
    if is_bot_login(merger) {
        return false;
    }
    if owner_agent
        .map(str::trim)
        .filter(|owner| !owner.is_empty())
        .is_some_and(|owner| merger.eq_ignore_ascii_case(owner))
    {
        return false;
    }
    true
}
