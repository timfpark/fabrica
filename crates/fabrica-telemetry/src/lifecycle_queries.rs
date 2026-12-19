use fabrica_core::telemetry_api::{
    AgentRoleFilter, IssueLifecycleStatus, IssueLifecycleSummary, IssuesQuery, PaginationQuery,
    TelemetryStore, TelemetryStoreError, TimeRangeQuery,
};
use std::collections::HashSet;

const ANALYTICS_PAGE_SIZE: usize = 500;

pub(crate) async fn for_each_issue_lifecycle<S: TelemetryStore + ?Sized>(
    store: &S,
    query: &IssuesQuery,
    page_size: usize,
    mut visit: impl FnMut(IssueLifecycleSummary),
) -> Result<(), TelemetryStoreError> {
    let mut pagination = PaginationQuery {
        limit: Some(page_size),
        cursor: None,
    };
    let mut seen = HashSet::new();
    loop {
        let page = store.list_issue_lifecycles(query, &pagination).await?;
        for lifecycle in page.issues {
            visit(lifecycle);
        }
        let Some(next) = page.next_cursor else {
            return Ok(());
        };
        if next.trim().is_empty() || !seen.insert(next.clone()) {
            return Err(TelemetryStoreError::Query(
                "issue lifecycle pagination returned an empty or repeated cursor".into(),
            ));
        }
        pagination.cursor = Some(next);
    }
}

async fn collect<S: TelemetryStore + ?Sized>(
    store: &S,
    range: TimeRangeQuery,
    statuses: Vec<IssueLifecycleStatus>,
) -> Result<Vec<IssueLifecycleSummary>, TelemetryStoreError> {
    let query = IssuesQuery {
        role: range.agent.as_ref().map(|_| AgentRoleFilter::Author),
        range,
        statuses,
        ..Default::default()
    };
    let mut rows = Vec::new();
    for_each_issue_lifecycle(store, &query, ANALYTICS_PAGE_SIZE, |lc| rows.push(lc)).await?;
    Ok(rows)
}

// A human merge can occur long after the author's last participation.
pub(crate) async fn merged<S: TelemetryStore + ?Sized>(
    store: &S,
    range: TimeRangeQuery,
) -> Result<Vec<IssueLifecycleSummary>, TelemetryStoreError> {
    collect(store, range, vec![IssueLifecycleStatus::Merged]).await
}

pub(crate) async fn live<S: TelemetryStore + ?Sized>(
    store: &S,
    repo: Option<&str>,
    agent: Option<&str>,
) -> Result<Vec<IssueLifecycleSummary>, TelemetryStoreError> {
    collect(
        store,
        TimeRangeQuery {
            repo: repo.map(str::to_owned),
            agent: agent.map(str::to_owned),
            ..Default::default()
        },
        vec![
            IssueLifecycleStatus::InProgress,
            IssueLifecycleStatus::AwaitingReview,
            IssueLifecycleStatus::AwaitingHumanMerge,
            IssueLifecycleStatus::Escalated,
        ],
    )
    .await
}
