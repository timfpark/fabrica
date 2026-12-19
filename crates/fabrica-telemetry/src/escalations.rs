use fabrica_core::escalations::{EscalationSnapshot, derive_escalations};
use fabrica_core::telemetry::events;
use fabrica_core::telemetry_api::{
    EventWorkItemFilter, StoredTelemetryEvent, TelemetryStore, TelemetryStoreError, TimeRangeQuery,
};
use std::collections::BTreeSet;

pub(crate) async fn list_triggers<S: TelemetryStore + ?Sized>(
    store: &S,
    repo: Option<&str>,
) -> Result<Vec<StoredTelemetryEvent>, TelemetryStoreError> {
    store
        .list_events_by_names(
            &[events::ESCALATION_TRIGGERED],
            &TimeRangeQuery {
                repo: repo.map(str::to_owned),
                ..Default::default()
            },
        )
        .await
}

/// Reconstruct one repository without a time cutoff or a dependency on the live fleet.
pub async fn query_escalations<S: TelemetryStore + ?Sized>(
    store: &S,
    repo: &str,
    agent: Option<&str>,
) -> Result<EscalationSnapshot, TelemetryStoreError> {
    let repo = repo.trim();
    if repo.is_empty() {
        return Err(TelemetryStoreError::Validation(
            "`repo` must not be blank".into(),
        ));
    }
    let triggers = list_triggers(store, Some(repo)).await?;
    let mut issues = BTreeSet::new();
    let mut prs = BTreeSet::new();
    for event in &triggers {
        issues.extend(event.record.issue_number.filter(|n| *n > 0));
        prs.extend(event.record.pr_number.filter(|n| *n > 0));
    }
    let numbers: Vec<_> = issues.union(&prs).copied().collect();
    let keys: Vec<_> = issues.iter().map(|&n| (repo.to_owned(), n)).collect();
    let work: Vec<_> = issues
        .into_iter()
        .map(|issue_number| EventWorkItemFilter::Issue {
            repo: repo.to_owned(),
            issue_number,
        })
        .chain(prs.into_iter().map(|pr_number| EventWorkItemFilter::Pr {
            repo: repo.to_owned(),
            pr_number,
        }))
        .collect();
    let completions = store
        .list_events_for_work_items(
            &[
                events::ISSUE_COMPLETED,
                events::ISSUE_COMPLETED_RECONCILED,
                events::PR_MERGED,
                events::PR_MERGED_RECONCILED,
            ],
            &work,
            None,
        )
        .await?;
    let mut github = store.list_github_work_events(repo, &numbers).await?;
    // An issue-only trigger can acquire a merge snapshot without ever naming the PR.
    let linked_prs: BTreeSet<_> = github
        .iter()
        .filter(|e| e.entity_type == "issue" && e.event_type == "merged")
        .filter_map(|e| e.pr_number)
        .filter(|n| numbers.binary_search(n).is_err())
        .collect();
    if !linked_prs.is_empty() {
        let linked_prs: Vec<_> = linked_prs.into_iter().collect();
        github.extend(
            store
                .list_github_work_events(repo, &linked_prs)
                .await?
                .into_iter()
                .filter(|e| e.entity_type == "pr" && e.event_type == "merged"),
        );
    }
    let lifecycles = store.get_issue_lifecycles_batch(&keys).await?;
    let mut snapshot = derive_escalations(repo, &triggers, &completions, &github, &lifecycles);
    // Filtering earlier could resurrect a previous agent's superseded escalation.
    if let Some(agent) = agent {
        snapshot.items.retain(|_, item| item.latest.agent == agent);
    }
    Ok(snapshot)
}
