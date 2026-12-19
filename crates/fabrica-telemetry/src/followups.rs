use fabrica_core::telemetry::{DEFAULT_WORKFLOW, LogRecord, events};
use fabrica_core::telemetry_api::{
    FollowupDiscoveryOutcome, FollowupFilingOutcome, FollowupSummary, IssueFollowups,
    IssueLifecycleSummary, StoredTelemetryEvent, TelemetryStore, TelemetryStoreError,
    TimeRangeQuery,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

fn evidence(record: &LogRecord) -> IssueFollowups {
    if record.event != events::ISSUE_COMPLETED {
        return IssueFollowups::default();
    }
    let fields = &record.fields;
    let proposed = fields.get("followup_proposals").and_then(Value::as_u64);
    let discovery_outcome = match fields.get("outcome").and_then(Value::as_str) {
        Some("completed_followup_skipped") => FollowupDiscoveryOutcome::SkippedOrFailed,
        Some("completed") if proposed.is_some() => FollowupDiscoveryOutcome::Measured,
        _ => FollowupDiscoveryOutcome::Unknown,
    };
    let issue_numbers = fields
        .get("followup_issue_numbers")
        .and_then(|v| Vec::<u64>::deserialize(v).ok());
    IssueFollowups {
        discovery_outcome,
        proposed: proposed.filter(|_| discovery_outcome == FollowupDiscoveryOutcome::Measured),
        filing_outcome: fields
            .get("followup_filing_outcome")
            .and_then(|v| FollowupFilingOutcome::deserialize(v).ok()),
        filed: fields
            .get("followup_issues_filed")
            .and_then(Value::as_u64)
            .or_else(|| issue_numbers.as_ref().map(|numbers| numbers.len() as u64)),
        issue_numbers,
    }
}

/// Prefer direct, measured evidence to a replay with less information. Never combine
/// counts from different records or let ingestion order break ties.
fn by_parent<'a>(
    records: impl Iterator<Item = &'a StoredTelemetryEvent>,
) -> impl Iterator<Item = IssueFollowups> {
    let mut selected = BTreeMap::new();
    for stored in records {
        let record = &stored.record;
        let Some(number) = record.issue_number else {
            continue;
        };
        if record.workflow.as_str() != DEFAULT_WORKFLOW
            || !matches!(
                record.event.as_str(),
                events::ISSUE_COMPLETED | events::ISSUE_COMPLETED_RECONCILED
            )
        {
            continue;
        }
        let result = evidence(record);
        let rank = (
            record.event == events::ISSUE_COMPLETED,
            result.proposed.is_some(),
            result.discovery_outcome != FollowupDiscoveryOutcome::Unknown,
            result.filed.is_some(),
            result.issue_numbers.is_some(),
            record.ts,
            &record.event_id,
        );
        let key = (record.repo.as_str(), number);
        if selected
            .get(&key)
            .is_none_or(|(current, _)| rank > *current)
        {
            selected.insert(key, (rank, result));
        }
    }
    selected.into_values().map(|(_, result)| result)
}

pub(crate) fn for_issue(
    records: &[StoredTelemetryEvent],
    repo: &str,
    number: u64,
) -> IssueFollowups {
    by_parent(
        records
            .iter()
            .filter(|e| e.record.repo == repo && e.record.issue_number == Some(number)),
    )
    .next()
    .unwrap_or_default()
}

#[allow(clippy::cast_precision_loss)]
fn ratio(total: u64, samples: u64) -> Option<f64> {
    (samples > 0).then(|| total as f64 / samples as f64)
}

pub(crate) async fn summary<S: TelemetryStore + ?Sized>(
    store: &S,
    query: &TimeRangeQuery,
    raw_events: &[StoredTelemetryEvent],
    merged: &[IssueLifecycleSummary],
) -> Result<FollowupSummary, TelemetryStoreError> {
    // Reconciled completions are emitted by the reconciler, not the delivery author.
    let reconciled = store
        .list_events_by_names(
            &[events::ISSUE_COMPLETED_RECONCILED],
            &TimeRangeQuery {
                agent: None,
                ..query.clone()
            },
        )
        .await?;
    let extra;
    let mut owned = BTreeSet::new();
    if let Some(author) = query.agent.as_deref()
        && !reconciled.is_empty()
    {
        // A reconciled completion can land in the window long after its merge.
        let mut missing: BTreeSet<_> = reconciled
            .iter()
            .filter_map(|e| Some((e.record.repo.as_str(), e.record.issue_number?)))
            .collect();
        for lc in merged {
            let key = (lc.repo.as_str(), lc.issue_number);
            if missing.remove(&key) && lc.owner_agent.as_deref() == Some(author) {
                owned.insert(key);
            }
        }
        let keys: Vec<_> = missing
            .into_iter()
            .map(|(repo, n)| (repo.to_owned(), n))
            .collect();
        if !keys.is_empty() {
            extra = store.get_issue_lifecycles_batch(&keys).await?;
            for lc in extra.values() {
                if lc.owner_agent.as_deref() == Some(author) {
                    owned.insert((lc.repo.as_str(), lc.issue_number));
                }
            }
        }
    }
    let synthetic = reconciled.iter().filter(|event| {
        let rec = &event.record;
        query.agent.is_none()
            || rec
                .issue_number
                .is_some_and(|n| owned.contains(&(rec.repo.as_str(), n)))
    });
    let mut summary = FollowupSummary::default();
    for parent in by_parent(raw_events.iter().chain(synthetic)) {
        summary.completions += 1;
        if parent.discovery_outcome == FollowupDiscoveryOutcome::SkippedOrFailed {
            summary.skipped_or_failed += 1;
            continue;
        }
        if let Some(count) = parent.proposed {
            summary.measured_discoveries += 1;
            summary.total_proposed = summary.total_proposed.saturating_add(count);
            summary.zero_proposals += u64::from(count == 0);
        } else {
            summary.unknown_discoveries += 1;
        }
        if let Some(count) = parent.filed {
            summary.measured_filings += 1;
            summary.total_filed = summary.total_filed.saturating_add(count);
        }
    }
    summary.mean_proposed = ratio(summary.total_proposed, summary.measured_discoveries);
    summary.mean_filed = ratio(summary.total_filed, summary.measured_filings);
    summary.zero_proposal_fraction = ratio(summary.zero_proposals, summary.measured_discoveries);
    Ok(summary)
}
