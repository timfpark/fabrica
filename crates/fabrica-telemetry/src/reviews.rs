use chrono::{DateTime, Utc};
use fabrica_core::output::ReviewVerdict;
use fabrica_core::stage::{Stage, StageId};
use fabrica_core::telemetry::{LogRecord, event_fields, events};
use fabrica_core::telemetry_api::{
    EventWorkItemFilter, ReviewEffectivenessGroup, ReviewsEffectivenessResponse,
    StoredTelemetryEvent, TelemetryStore, TelemetryStoreError, TimeRangeQuery,
    compute_duration_distribution,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

const UNKNOWN_MODEL: &str = "unknown";

/// Read-only analytical query service for `GET /v1/reviews/effectiveness` per ADR 0007 Sections 5–6.
#[derive(Clone)]
pub struct ReviewEffectivenessService<S: TelemetryStore + ?Sized> {
    store: Arc<S>,
}

impl<S: TelemetryStore + ?Sized> ReviewEffectivenessService<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self { store }
    }

    /// Aggregates peer review effectiveness metrics grouped by `(author_model, reviewer_model)`
    /// across one or all repositories, optionally sliced by `agent` and `[from, to]`.
    pub async fn get_reviews_effectiveness(
        &self,
        range: &TimeRangeQuery,
    ) -> Result<ReviewsEffectivenessResponse, TelemetryStoreError> {
        if let (Some(from), Some(to)) = (range.from, range.to)
            && from > to
        {
            return Err(TelemetryStoreError::Validation(
                "`from` must not be later than `to`".to_string(),
            ));
        }

        let normalized_repo = normalize_opt_string(range.repo.as_deref());
        let normalized_agent = normalize_opt_string(range.agent.as_deref());

        // Step 1: Fetch only in-window `review.submitted` events bounded by `[from, to]` and
        // optional `repo` (leaving `agent` unset so author-filtered slices still discover PRs
        // authored by the requested agent).
        let review_range = TimeRangeQuery {
            repo: normalized_repo,
            agent: None,
            from: range.from,
            to: range.to,
        };
        let in_window_reviews = self
            .store
            .list_events_by_names(&[events::REVIEW_SUBMITTED], &review_range)
            .await?;

        if in_window_reviews.is_empty() {
            return Ok(ReviewsEffectivenessResponse { groups: Vec::new() });
        }

        // Step 2: Load supporting context events up to `to` only for the work items referenced
        // by in-window reviews, avoiding unbounded full-history scans of unrelated work items.
        let initial_targets = collect_work_item_filters(&in_window_reviews);
        let mut combined_events = in_window_reviews;

        if !initial_targets.is_empty() {
            let context_event_names: &[&str] = if range.from.is_some() {
                // Include `review.submitted` to recover pre-window reviews on the same work items
                // for accurate `first_pass_approved` status and feedback attribution.
                &[
                    events::REVIEW_SUBMITTED,
                    events::FEEDBACK_COMPLETED,
                    events::WORK_CLAIMED,
                    events::COPILOT_COMPLETED,
                    events::PR_OPENED,
                ]
            } else {
                // Step 1 already loaded all `review.submitted` events up to `to`.
                &[
                    events::FEEDBACK_COMPLETED,
                    events::WORK_CLAIMED,
                    events::COPILOT_COMPLETED,
                    events::PR_OPENED,
                ]
            };

            let context_events = self
                .store
                .list_events_for_work_items(context_event_names, &initial_targets, range.to)
                .await?;

            // If an in-window review carried `pr_number` without `issue_trace_id` / `issue_number`,
            // PR-linked events (such as `pr.opened`) can reveal the underlying issue/trace keys
            // needed to resolve earlier Stage 3 `copilot.completed` author metadata.
            let linked_targets = collect_linked_author_filters(&initial_targets, &context_events);
            merge_events_dedup(&mut combined_events, context_events);

            if !linked_targets.is_empty() {
                let linked_events = self
                    .store
                    .list_events_for_work_items(
                        &[
                            events::COPILOT_COMPLETED,
                            events::PR_OPENED,
                            events::FEEDBACK_COMPLETED,
                        ],
                        &linked_targets,
                        range.to,
                    )
                    .await?;
                merge_events_dedup(&mut combined_events, linked_events);
            }
        }

        Ok(compute_reviews_effectiveness(
            &combined_events,
            normalized_agent.as_deref(),
            range.from,
            range.to,
        ))
    }
}

fn collect_work_item_filters(events: &[StoredTelemetryEvent]) -> Vec<EventWorkItemFilter> {
    let mut filters = BTreeSet::new();
    for stored in events {
        let rec = &stored.record;
        if let Some(pr_number) = rec.pr_number {
            filters.insert(EventWorkItemFilter::Pr {
                repo: rec.repo.clone(),
                pr_number,
            });
        }
        if let Some(trace) = non_empty_opt(rec.issue_trace_id.as_deref()) {
            filters.insert(EventWorkItemFilter::IssueTrace {
                repo: rec.repo.clone(),
                issue_trace_id: trace.to_string(),
            });
        }
        if let Some(issue_number) = rec.issue_number {
            filters.insert(EventWorkItemFilter::Issue {
                repo: rec.repo.clone(),
                issue_number,
            });
        }
    }
    filters.into_iter().collect()
}

fn collect_linked_author_filters(
    initial_targets: &[EventWorkItemFilter],
    context_events: &[StoredTelemetryEvent],
) -> Vec<EventWorkItemFilter> {
    let initial_set: HashSet<&EventWorkItemFilter> = initial_targets.iter().collect();
    let initial_prs: HashSet<(&str, u64)> = initial_targets
        .iter()
        .filter_map(|filter| match filter {
            EventWorkItemFilter::Pr { repo, pr_number } => Some((repo.as_str(), *pr_number)),
            EventWorkItemFilter::IssueTrace { .. } | EventWorkItemFilter::Issue { .. } => None,
        })
        .collect();

    if initial_prs.is_empty() {
        return Vec::new();
    }

    let mut discovered = BTreeSet::new();
    for stored in context_events {
        let rec = &stored.record;
        let Some(pr_number) = rec.pr_number else {
            continue;
        };
        if !initial_prs.contains(&(rec.repo.as_str(), pr_number)) {
            continue;
        }
        if let Some(trace) = non_empty_opt(rec.issue_trace_id.as_deref()) {
            let candidate = EventWorkItemFilter::IssueTrace {
                repo: rec.repo.clone(),
                issue_trace_id: trace.to_string(),
            };
            if !initial_set.contains(&candidate) {
                discovered.insert(candidate);
            }
        }
        if let Some(issue_number) = rec.issue_number {
            let candidate = EventWorkItemFilter::Issue {
                repo: rec.repo.clone(),
                issue_number,
            };
            if !initial_set.contains(&candidate) {
                discovered.insert(candidate);
            }
        }
    }
    discovered.into_iter().collect()
}

fn merge_events_dedup(
    combined: &mut Vec<StoredTelemetryEvent>,
    additional: Vec<StoredTelemetryEvent>,
) {
    let mut seen_seqs: HashSet<i64> = combined.iter().map(|ev| ev.seq).collect();
    for ev in additional {
        if seen_seqs.insert(ev.seq) {
            combined.push(ev);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum WorkItemKey {
    Pr {
        repo: String,
        pr_number: u64,
    },
    Trace {
        repo: String,
        issue_trace_id: String,
    },
    Issue {
        repo: String,
        issue_number: u64,
    },
    Event {
        repo: String,
        event_id: String,
    },
}

#[derive(Debug, Default)]
struct AuthorContextIndex {
    pr_to_trace: HashMap<(String, u64), String>,
    pr_to_issue: HashMap<(String, u64), u64>,
    // Priority: 3 = implementation copilot.completed, 2 = pr.opened, 1 = other author-stage copilot.completed
    model_by_pr: HashMap<(String, u64), (u8, String)>,
    model_by_trace: HashMap<(String, String), (u8, String)>,
    model_by_issue: HashMap<(String, u64), (u8, String)>,
    agent_by_pr: HashMap<(String, u64), String>,
    agent_by_trace: HashMap<(String, String), String>,
    agent_by_issue: HashMap<(String, u64), String>,
}

impl AuthorContextIndex {
    fn record_links(&mut self, rec: &LogRecord) {
        if let Some(pr) = rec.pr_number {
            if let Some(trace) = non_empty_opt(rec.issue_trace_id.as_deref()) {
                self.pr_to_trace
                    .entry((rec.repo.clone(), pr))
                    .or_insert_with(|| trace.to_string());
            }
            if let Some(issue) = rec.issue_number {
                self.pr_to_issue
                    .entry((rec.repo.clone(), pr))
                    .or_insert(issue);
            }
        }
    }

    fn record_author_model(&mut self, rec: &LogRecord, priority: u8, model: &str) {
        let model = model.trim();
        if model.is_empty() {
            return;
        }
        if let Some(pr) = rec.pr_number {
            insert_higher_priority(
                &mut self.model_by_pr,
                (rec.repo.clone(), pr),
                priority,
                model,
            );
        }
        if let Some(trace) = non_empty_opt(rec.issue_trace_id.as_deref()) {
            insert_higher_priority(
                &mut self.model_by_trace,
                (rec.repo.clone(), trace.to_string()),
                priority,
                model,
            );
        }
        if let Some(issue) = rec.issue_number {
            insert_higher_priority(
                &mut self.model_by_issue,
                (rec.repo.clone(), issue),
                priority,
                model,
            );
        }
    }

    fn record_author_agent(&mut self, rec: &LogRecord) {
        let agent = rec.agent.trim();
        if agent.is_empty() {
            return;
        }
        if let Some(pr) = rec.pr_number {
            self.agent_by_pr
                .entry((rec.repo.clone(), pr))
                .or_insert_with(|| agent.to_string());
        }
        if let Some(trace) = non_empty_opt(rec.issue_trace_id.as_deref()) {
            self.agent_by_trace
                .entry((rec.repo.clone(), trace.to_string()))
                .or_insert_with(|| agent.to_string());
        }
        if let Some(issue) = rec.issue_number {
            self.agent_by_issue
                .entry((rec.repo.clone(), issue))
                .or_insert_with(|| agent.to_string());
        }
    }

    fn resolve_author_model(&self, rec: &LogRecord) -> String {
        fn consider<'a>(best: &mut Option<(u8, &'a str)>, entry: Option<&'a (u8, String)>) {
            if let Some((prio, val)) = entry
                && best.is_none_or(|(cur_prio, _)| *prio >= cur_prio)
            {
                *best = Some((*prio, val.as_str()));
            }
        }

        if let Some(explicit) = field_str(rec, "author_model") {
            return explicit.to_string();
        }
        let mut best: Option<(u8, &str)> = None;

        if let Some(pr) = rec.pr_number {
            consider(&mut best, self.model_by_pr.get(&(rec.repo.clone(), pr)));
            if let Some(trace) = self.pr_to_trace.get(&(rec.repo.clone(), pr)) {
                consider(
                    &mut best,
                    self.model_by_trace.get(&(rec.repo.clone(), trace.clone())),
                );
            }
            if let Some(issue) = self.pr_to_issue.get(&(rec.repo.clone(), pr)) {
                consider(
                    &mut best,
                    self.model_by_issue.get(&(rec.repo.clone(), *issue)),
                );
            }
        }
        if let Some(trace) = non_empty_opt(rec.issue_trace_id.as_deref()) {
            consider(
                &mut best,
                self.model_by_trace
                    .get(&(rec.repo.clone(), trace.to_string())),
            );
        }
        if let Some(issue) = rec.issue_number {
            consider(
                &mut best,
                self.model_by_issue.get(&(rec.repo.clone(), issue)),
            );
        }

        best.map_or_else(|| UNKNOWN_MODEL.to_string(), |(_, m)| m.to_string())
    }

    fn resolve_author_agent(&self, rec: &LogRecord) -> Option<&str> {
        if let Some(pr) = rec.pr_number {
            if let Some(a) = self.agent_by_pr.get(&(rec.repo.clone(), pr)) {
                return Some(a.as_str());
            }
            if let Some(trace) = self.pr_to_trace.get(&(rec.repo.clone(), pr))
                && let Some(a) = self.agent_by_trace.get(&(rec.repo.clone(), trace.clone()))
            {
                return Some(a.as_str());
            }
            if let Some(issue) = self.pr_to_issue.get(&(rec.repo.clone(), pr))
                && let Some(a) = self.agent_by_issue.get(&(rec.repo.clone(), *issue))
            {
                return Some(a.as_str());
            }
        }
        if let Some(trace) = non_empty_opt(rec.issue_trace_id.as_deref())
            && let Some(a) = self
                .agent_by_trace
                .get(&(rec.repo.clone(), trace.to_string()))
        {
            return Some(a.as_str());
        }
        if let Some(issue) = rec.issue_number
            && let Some(a) = self.agent_by_issue.get(&(rec.repo.clone(), issue))
        {
            return Some(a.as_str());
        }
        None
    }
}

fn insert_higher_priority<K: Eq + std::hash::Hash>(
    map: &mut HashMap<K, (u8, String)>,
    key: K,
    priority: u8,
    model: &str,
) {
    match map.get_mut(&key) {
        Some((existing_prio, existing_model)) if priority >= *existing_prio => {
            *existing_prio = priority;
            *existing_model = model.to_string();
        }
        Some(_) => {}
        None => {
            map.insert(key, (priority, model.to_string()));
        }
    }
}

#[derive(Debug, Clone)]
struct MatchedReview {
    work_item: WorkItemKey,
    group_key: (String, String),
    ts: DateTime<Utc>,
    reviewer_agent: String,
    blocking_count: u64,
    non_blocking_count: u64,
    is_approve: bool,
    is_request_changes: bool,
    direct_queue_wait_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct ItemReviewRef {
    ts: DateTime<Utc>,
    seq: i64,
    is_approve: bool,
    matched_idx: Option<usize>,
}

#[derive(Debug, Clone)]
struct ReviewClaim {
    work_item: WorkItemKey,
    agent: String,
    ts: DateTime<Utc>,
    queue_wait_ms: u64,
    consumed: bool,
}

#[derive(Debug, Default)]
struct GroupAccumulator {
    review_count: u64,
    blocking_findings: u64,
    non_blocking_findings: u64,
    fixed_count: u64,
    disputed_count: u64,
    deferred_count: u64,
    work_items: BTreeMap<WorkItemKey, WorkItemReviewStats>,
    review_queue_waits: Vec<u64>,
}

#[derive(Debug, Default)]
struct WorkItemReviewStats {
    first_pass_approved: Option<bool>,
    rework_rounds: u64,
}

/// Pure aggregation computing [`ReviewsEffectivenessResponse`] from chronologically ordered
/// runner telemetry events.
pub fn compute_reviews_effectiveness(
    stored_events: &[StoredTelemetryEvent],
    agent_filter: Option<&str>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
) -> ReviewsEffectivenessResponse {
    let mut ordered: Vec<&StoredTelemetryEvent> = stored_events.iter().collect();
    ordered.sort_by_key(|ev| (ev.record.ts, ev.seq));

    let mut author_ctx = AuthorContextIndex::default();
    let mut review_claims: Vec<ReviewClaim> = Vec::new();

    for stored in &ordered {
        let rec = &stored.record;
        author_ctx.record_links(rec);

        match rec.event.as_str() {
            events::COPILOT_COMPLETED => {
                let known_stage = rec.stage.as_ref().and_then(StageId::as_known_stage);
                if matches!(
                    known_stage,
                    Some(
                        Stage::Implementation
                            | Stage::Feedback
                            | Stage::CiFix
                            | Stage::ConflictResolution
                    )
                ) {
                    author_ctx.record_author_agent(rec);
                    let prio = if known_stage == Some(Stage::Implementation) {
                        3
                    } else {
                        1
                    };
                    if let Some(model) = field_str(rec, "model") {
                        author_ctx.record_author_model(rec, prio, model);
                    }
                }
            }
            events::PR_OPENED => {
                author_ctx.record_author_agent(rec);
                if let Some(model) =
                    field_str(rec, "author_model").or_else(|| field_str(rec, "model"))
                {
                    author_ctx.record_author_model(rec, 2, model);
                }
            }
            events::FEEDBACK_COMPLETED => {
                author_ctx.record_author_agent(rec);
            }
            events::WORK_CLAIMED if is_pr_review_claim(rec) => {
                if let Some(wait_ms) = field_u64(rec, event_fields::QUEUE_WAIT_MS) {
                    review_claims.push(ReviewClaim {
                        work_item: work_item_key(rec),
                        agent: rec.agent.clone(),
                        ts: rec.ts,
                        queue_wait_ms: wait_ms,
                        consumed: false,
                    });
                }
            }
            _ => {}
        }
    }

    let mut matched_reviews: Vec<MatchedReview> = Vec::new();
    let mut all_reviews_by_item: HashMap<WorkItemKey, Vec<ItemReviewRef>> = HashMap::new();

    for stored in &ordered {
        let rec = &stored.record;
        if rec.event != events::REVIEW_SUBMITTED {
            continue;
        }
        if to.is_some_and(|end| rec.ts > end) {
            continue;
        }

        let verdict = field_str(rec, event_fields::VERDICT).unwrap_or("");
        let is_approve = is_approve_verdict(verdict);
        let is_request_changes = is_request_changes_verdict(verdict);
        let item_key = work_item_key(rec);

        let in_window = from.is_none_or(|start| rec.ts >= start);
        let matches_agent = match agent_filter {
            Some(target_agent) => {
                let author_agent = author_ctx.resolve_author_agent(rec);
                rec.agent == target_agent || author_agent == Some(target_agent)
            }
            None => true,
        };

        let matched_idx = if in_window && matches_agent {
            let author_model = author_ctx.resolve_author_model(rec);
            let reviewer_model = field_str(rec, "reviewer_model")
                .or_else(|| field_str(rec, "model"))
                .unwrap_or(UNKNOWN_MODEL)
                .to_string();

            let idx = matched_reviews.len();
            matched_reviews.push(MatchedReview {
                work_item: item_key.clone(),
                group_key: (author_model, reviewer_model),
                ts: rec.ts,
                reviewer_agent: rec.agent.clone(),
                blocking_count: field_u64(rec, "blocking_count").unwrap_or(0),
                non_blocking_count: field_u64(rec, "non_blocking_count").unwrap_or(0),
                is_approve,
                is_request_changes,
                direct_queue_wait_ms: field_u64(rec, "review_queue_wait_ms")
                    .or_else(|| field_u64(rec, event_fields::QUEUE_WAIT_MS)),
            });
            Some(idx)
        } else {
            None
        };

        all_reviews_by_item
            .entry(item_key)
            .or_default()
            .push(ItemReviewRef {
                ts: rec.ts,
                seq: stored.seq,
                is_approve,
                matched_idx,
            });
    }

    let mut groups: BTreeMap<(String, String), GroupAccumulator> = BTreeMap::new();

    for review in &matched_reviews {
        let acc = groups.entry(review.group_key.clone()).or_default();
        acc.review_count = acc.review_count.saturating_add(1);
        acc.blocking_findings = acc.blocking_findings.saturating_add(review.blocking_count);
        acc.non_blocking_findings = acc
            .non_blocking_findings
            .saturating_add(review.non_blocking_count);

        let item_stats = acc.work_items.entry(review.work_item.clone()).or_default();
        if item_stats.first_pass_approved.is_none() {
            let first_review_approved = all_reviews_by_item
                .get(&review.work_item)
                .and_then(|reviews| reviews.first())
                .map_or(review.is_approve, |first| first.is_approve);
            item_stats.first_pass_approved = Some(first_review_approved);
        }
        if review.is_request_changes {
            item_stats.rework_rounds = item_stats.rework_rounds.saturating_add(1);
        }

        // Pair with the most recent unconsumed PR review claim by the same reviewer at or before
        // `review.ts` for this work item; fall back to a direct queue_wait_ms field on the review.
        let paired_wait = review_claims
            .iter_mut()
            .rev()
            .find(|claim| {
                !claim.consumed
                    && claim.work_item == review.work_item
                    && claim.agent == review.reviewer_agent
                    && claim.ts <= review.ts
            })
            .map(|claim| {
                claim.consumed = true;
                claim.queue_wait_ms
            })
            .or(review.direct_queue_wait_ms);

        if let Some(wait_ms) = paired_wait {
            acc.review_queue_waits.push(wait_ms);
        }
    }

    // Attribute feedback dispositions only when the immediately preceding review on the same
    // work item is in the matched set, avoiding attribution to later reviews or across
    // unmatched (pre-window or other-agent) reviews.
    for stored in &ordered {
        let rec = &stored.record;
        if rec.event != events::FEEDBACK_COMPLETED {
            continue;
        }
        if to.is_some_and(|end| rec.ts > end) {
            continue;
        }
        let item_key = work_item_key(rec);
        let Some(item_reviews) = all_reviews_by_item.get(&item_key) else {
            continue;
        };
        let Some(idx) = item_reviews
            .iter()
            .rev()
            .find(|review| (review.ts, review.seq) <= (rec.ts, stored.seq))
            .and_then(|review| review.matched_idx)
        else {
            continue;
        };

        let fixed = field_u64(rec, "implemented_count")
            .or_else(|| field_u64(rec, "fixed_count"))
            .unwrap_or(0);
        let disputed = field_u64(rec, "declined_count")
            .or_else(|| field_u64(rec, "disputed_count"))
            .unwrap_or(0);
        let deferred = field_u64(rec, "deferred_count").unwrap_or(0);

        if let Some(acc) = groups.get_mut(&matched_reviews[idx].group_key) {
            acc.fixed_count = acc.fixed_count.saturating_add(fixed);
            acc.disputed_count = acc.disputed_count.saturating_add(disputed);
            acc.deferred_count = acc.deferred_count.saturating_add(deferred);
        }
    }

    let result_groups = groups
        .into_iter()
        .map(|((author_model, reviewer_model), acc)| {
            let total_items = acc.work_items.len() as u64;
            let first_pass_approvals = acc
                .work_items
                .values()
                .filter(|stats| stats.first_pass_approved == Some(true))
                .count() as u64;
            let total_rework_rounds: u64 = acc
                .work_items
                .values()
                .map(|stats| stats.rework_rounds)
                .sum();

            #[allow(clippy::cast_precision_loss)]
            let (first_pass_approval_rate, mean_rework_rounds) = if total_items > 0 {
                (
                    (first_pass_approvals as f64) / (total_items as f64),
                    (total_rework_rounds as f64) / (total_items as f64),
                )
            } else {
                (0.0, 0.0)
            };

            ReviewEffectivenessGroup {
                author_model,
                reviewer_model,
                review_count: acc.review_count,
                blocking_findings: acc.blocking_findings,
                non_blocking_findings: acc.non_blocking_findings,
                fixed_count: acc.fixed_count,
                disputed_count: acc.disputed_count,
                deferred_count: acc.deferred_count,
                first_pass_approval_rate,
                mean_rework_rounds,
                review_queue_wait_ms: compute_duration_distribution(&acc.review_queue_waits),
            }
        })
        .collect();

    ReviewsEffectivenessResponse {
        groups: result_groups,
    }
}

fn work_item_key(rec: &LogRecord) -> WorkItemKey {
    if let Some(pr_number) = rec.pr_number {
        WorkItemKey::Pr {
            repo: rec.repo.clone(),
            pr_number,
        }
    } else if let Some(trace) = non_empty_opt(rec.issue_trace_id.as_deref()) {
        WorkItemKey::Trace {
            repo: rec.repo.clone(),
            issue_trace_id: trace.to_string(),
        }
    } else if let Some(issue_number) = rec.issue_number {
        WorkItemKey::Issue {
            repo: rec.repo.clone(),
            issue_number,
        }
    } else {
        WorkItemKey::Event {
            repo: rec.repo.clone(),
            event_id: rec.event_id.clone(),
        }
    }
}

fn is_pr_review_claim(rec: &LogRecord) -> bool {
    let target_is_pr = field_str(rec, "target_type").is_some_and(|t| t.eq_ignore_ascii_case("pr"));
    let stage_is_review =
        rec.stage.as_ref().and_then(StageId::as_known_stage) == Some(Stage::Review);
    target_is_pr || stage_is_review
}

fn is_approve_verdict(verdict: &str) -> bool {
    verdict.eq_ignore_ascii_case(ReviewVerdict::Approve.as_str())
        || verdict.eq_ignore_ascii_case("approved")
}

fn is_request_changes_verdict(verdict: &str) -> bool {
    verdict.eq_ignore_ascii_case(ReviewVerdict::RequestChanges.as_str())
        || verdict.eq_ignore_ascii_case("changes_requested")
}

fn field_str<'a>(rec: &'a LogRecord, key: &str) -> Option<&'a str> {
    rec.fields
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn field_u64(rec: &LogRecord, key: &str) -> Option<u64> {
    rec.fields.get(key).and_then(Value::as_u64)
}

fn non_empty_opt(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

fn normalize_opt_string(opt: Option<&str>) -> Option<String> {
    non_empty_opt(opt).map(str::to_string)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
mod tests {
    use super::*;
    use crate::ingestion::TelemetryIngestionService;
    use crate::test_support::{InMemoryTelemetryStore, dt};
    use fabrica_core::config::LogLevel;
    use fabrica_core::telemetry::{CorrelationContext, compute_issue_trace_id};
    use fabrica_core::telemetry_api::IngestEventsRequest;
    use serde_json::{Map, json};

    fn make_record(
        event_id: &str,
        event: &str,
        repo: &str,
        agent: &str,
        stage: Option<Stage>,
        issue_number: Option<u64>,
        pr_number: Option<u64>,
        ts: DateTime<Utc>,
        fields: Map<String, Value>,
    ) -> LogRecord {
        let issue_trace_id = issue_number.map(|n| compute_issue_trace_id(repo, n));
        let corr = CorrelationContext {
            agent: agent.to_string(),
            repo: repo.to_string(),
            run_id: format!("run-{event_id}"),
            stage: stage.map(StageId::from),
            issue_number,
            issue_trace_id,
            pr_number,
            ..Default::default()
        };
        let mut rec = LogRecord::new(LogLevel::Info, event, &corr, ts, fields);
        rec.event_id = event_id.to_string();
        rec
    }

    fn copilot_completed(
        event_id: &str,
        repo: &str,
        agent: &str,
        stage: Stage,
        issue_number: u64,
        pr_number: Option<u64>,
        model: &str,
        ts: DateTime<Utc>,
    ) -> LogRecord {
        let mut fields = Map::new();
        fields.insert("model".to_string(), json!(model));
        fields.insert("duration_ms".to_string(), json!(12_000));
        make_record(
            event_id,
            events::COPILOT_COMPLETED,
            repo,
            agent,
            Some(stage),
            Some(issue_number),
            pr_number,
            ts,
            fields,
        )
    }

    fn pr_opened(
        event_id: &str,
        repo: &str,
        agent: &str,
        issue_number: u64,
        pr_number: u64,
        ts: DateTime<Utc>,
    ) -> LogRecord {
        make_record(
            event_id,
            events::PR_OPENED,
            repo,
            agent,
            Some(Stage::Implementation),
            Some(issue_number),
            Some(pr_number),
            ts,
            Map::new(),
        )
    }

    fn pr_review_claim(
        event_id: &str,
        repo: &str,
        reviewer: &str,
        issue_number: u64,
        pr_number: u64,
        queue_wait_ms: u64,
        ts: DateTime<Utc>,
    ) -> LogRecord {
        let mut fields = Map::new();
        fields.insert("target_type".to_string(), json!("pr"));
        fields.insert("target_number".to_string(), json!(pr_number));
        fields.insert("queue_wait_ms".to_string(), json!(queue_wait_ms));
        make_record(
            event_id,
            events::WORK_CLAIMED,
            repo,
            reviewer,
            Some(Stage::Review),
            Some(issue_number),
            Some(pr_number),
            ts,
            fields,
        )
    }

    fn review_submitted(
        event_id: &str,
        repo: &str,
        reviewer: &str,
        issue_number: u64,
        pr_number: u64,
        verdict: &str,
        blocking: u64,
        non_blocking: u64,
        model: &str,
        ts: DateTime<Utc>,
    ) -> LogRecord {
        let mut fields = Map::new();
        fields.insert(event_fields::VERDICT.to_string(), json!(verdict));
        fields.insert("blocking_count".to_string(), json!(blocking));
        fields.insert("non_blocking_count".to_string(), json!(non_blocking));
        fields.insert("model".to_string(), json!(model));
        make_record(
            event_id,
            events::REVIEW_SUBMITTED,
            repo,
            reviewer,
            Some(Stage::Review),
            Some(issue_number),
            Some(pr_number),
            ts,
            fields,
        )
    }

    fn feedback_completed(
        event_id: &str,
        repo: &str,
        author: &str,
        issue_number: u64,
        pr_number: u64,
        implemented: u64,
        declined: u64,
        deferred: u64,
        ts: DateTime<Utc>,
    ) -> LogRecord {
        let mut fields = Map::new();
        fields.insert("implemented_count".to_string(), json!(implemented));
        fields.insert("declined_count".to_string(), json!(declined));
        fields.insert("deferred_count".to_string(), json!(deferred));
        make_record(
            event_id,
            events::FEEDBACK_COMPLETED,
            repo,
            author,
            Some(Stage::Feedback),
            Some(issue_number),
            Some(pr_number),
            ts,
            fields,
        )
    }

    #[tokio::test]
    async fn aggregates_effectiveness_by_model_pair_across_repos_and_agents() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(store.clone());
        let service = ReviewEffectivenessService::new(store);

        // Issue 10 / PR 100 in octo/alpha: authored by alejandro (claude-sonnet-4),
        // reviewed by beatriz (gpt-5-codex): 1st round request_changes -> feedback -> 2nd round approve.
        // Issue 11 / PR 101 in octo/alpha: authored by alejandro (claude-sonnet-4),
        // reviewed by beatriz (gpt-5-codex): first-pass approve.
        // Issue 20 / PR 200 in octo/beta: authored by carlos (gemini-2.5-pro),
        // reviewed by alejandro (claude-opus-4): first-pass approve.
        let mut issue_claim_fields = Map::new();
        issue_claim_fields.insert("target_type".to_string(), json!("issue"));
        issue_claim_fields.insert("queue_wait_ms".to_string(), json!(999_999));

        let events = vec![
            // Non-PR issue claim should NOT pollute review_queue_wait_ms
            make_record(
                "claim-issue-10",
                events::WORK_CLAIMED,
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                Some(Stage::Implementation),
                Some(10),
                None,
                dt("2026-12-11T09:50:00Z"),
                issue_claim_fields,
            ),
            // PR 100 implementation (before PR opened, so pr_number = None)
            copilot_completed(
                "impl-10",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                Stage::Implementation,
                10,
                None,
                "claude-sonnet-4",
                dt("2026-12-11T09:55:00Z"),
            ),
            pr_opened(
                "pr-100",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                10,
                100,
                dt("2026-12-11T10:00:00Z"),
            ),
            pr_review_claim(
                "rclaim-100-1",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                10,
                100,
                15_000,
                dt("2026-12-11T10:05:00Z"),
            ),
            review_submitted(
                "rev-100-1",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                10,
                100,
                "request_changes",
                2,
                1,
                "gpt-5-codex",
                dt("2026-12-11T10:10:00Z"),
            ),
            feedback_completed(
                "fb-100-1",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                10,
                100,
                2,
                1,
                0,
                dt("2026-12-11T10:20:00Z"),
            ),
            pr_review_claim(
                "rclaim-100-2",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                10,
                100,
                5_000,
                dt("2026-12-11T10:25:00Z"),
            ),
            review_submitted(
                "rev-100-2",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                10,
                100,
                "approve",
                0,
                1,
                "gpt-5-codex",
                dt("2026-12-11T10:30:00Z"),
            ),
            // PR 101 first-pass approval
            copilot_completed(
                "impl-11",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                Stage::Implementation,
                11,
                None,
                "claude-sonnet-4",
                dt("2026-12-11T10:35:00Z"),
            ),
            pr_opened(
                "pr-101",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                11,
                101,
                dt("2026-12-11T10:40:00Z"),
            ),
            pr_review_claim(
                "rclaim-101-1",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                11,
                101,
                25_000,
                dt("2026-12-11T10:45:00Z"),
            ),
            review_submitted(
                "rev-101-1",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                11,
                101,
                "approve",
                0,
                2,
                "gpt-5-codex",
                dt("2026-12-11T10:50:00Z"),
            ),
            // PR 200 in octo/beta with a different model pair
            copilot_completed(
                "impl-20",
                "octo/beta",
                "octo-agent-carlos[bot]",
                Stage::Implementation,
                20,
                None,
                "gemini-2.5-pro",
                dt("2026-12-11T11:00:00Z"),
            ),
            pr_opened(
                "pr-200",
                "octo/beta",
                "octo-agent-carlos[bot]",
                20,
                200,
                dt("2026-12-11T11:05:00Z"),
            ),
            pr_review_claim(
                "rclaim-200-1",
                "octo/beta",
                "octo-agent-alejandro[bot]",
                20,
                200,
                10_000,
                dt("2026-12-11T11:10:00Z"),
            ),
            review_submitted(
                "rev-200-1",
                "octo/beta",
                "octo-agent-alejandro[bot]",
                20,
                200,
                "approve",
                0,
                0,
                "claude-opus-4",
                dt("2026-12-11T11:15:00Z"),
            ),
        ];

        ingestion
            .ingest_events(IngestEventsRequest { events })
            .await
            .unwrap();

        // All-repo aggregation returns both model-pair groups sorted deterministically.
        let all_repos = service
            .get_reviews_effectiveness(&TimeRangeQuery::default())
            .await
            .unwrap();
        assert_eq!(all_repos.groups.len(), 2);

        let g0 = &all_repos.groups[0];
        assert_eq!(g0.author_model, "claude-sonnet-4");
        assert_eq!(g0.reviewer_model, "gpt-5-codex");
        assert_eq!(g0.review_count, 3);
        assert_eq!(g0.blocking_findings, 2);
        assert_eq!(g0.non_blocking_findings, 4);
        assert_eq!(g0.fixed_count, 2);
        assert_eq!(g0.disputed_count, 1);
        assert_eq!(g0.deferred_count, 0);
        assert!((g0.first_pass_approval_rate - 0.5).abs() < 1e-9);
        assert!((g0.mean_rework_rounds - 0.5).abs() < 1e-9);
        assert_eq!(g0.review_queue_wait_ms.count, 3);
        assert_eq!(g0.review_queue_wait_ms.mean_ms, Some(15_000.0));
        assert_eq!(g0.review_queue_wait_ms.p50_ms, Some(15_000.0));
        assert_eq!(g0.review_queue_wait_ms.p90_ms, Some(25_000.0));

        let g1 = &all_repos.groups[1];
        assert_eq!(g1.author_model, "gemini-2.5-pro");
        assert_eq!(g1.reviewer_model, "claude-opus-4");
        assert_eq!(g1.review_count, 1);
        assert!((g1.first_pass_approval_rate - 1.0).abs() < 1e-9);
        assert!((g1.mean_rework_rounds - 0.0).abs() < 1e-9);
        assert_eq!(g1.review_queue_wait_ms.count, 1);
        assert_eq!(g1.review_queue_wait_ms.p50_ms, Some(10_000.0));

        // Single-repo slice
        let beta_only = service
            .get_reviews_effectiveness(&TimeRangeQuery {
                repo: Some("octo/beta".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(beta_only.groups.len(), 1);
        assert_eq!(beta_only.groups[0].author_model, "gemini-2.5-pro");

        // Per-agent slice: beatriz only reviewed octo/alpha PRs
        let beatriz_slice = service
            .get_reviews_effectiveness(&TimeRangeQuery {
                agent: Some("octo-agent-beatriz[bot]".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(beatriz_slice.groups.len(), 1);
        assert_eq!(beatriz_slice.groups[0].reviewer_model, "gpt-5-codex");

        // Per-agent slice: carlos authored PR 200 in octo/beta
        let carlos_slice = service
            .get_reviews_effectiveness(&TimeRangeQuery {
                agent: Some("octo-agent-carlos[bot]".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(carlos_slice.groups.len(), 1);
        assert_eq!(carlos_slice.groups[0].author_model, "gemini-2.5-pro");

        // Empty time window returns empty groups cleanly
        let empty = service
            .get_reviews_effectiveness(&TimeRangeQuery {
                from: Some(dt("2027-01-01T00:00:00Z")),
                to: Some(dt("2027-01-02T00:00:00Z")),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(empty.groups.len(), 0);

        // Invalid time window (`from > to`) returns Validation error
        let err = service
            .get_reviews_effectiveness(&TimeRangeQuery {
                from: Some(dt("2026-12-12T00:00:00Z")),
                to: Some(dt("2026-12-11T00:00:00Z")),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(err, TelemetryStoreError::Validation(_)));
    }

    #[tokio::test]
    async fn window_from_between_rounds_excludes_prior_feedback_and_preserves_first_pass_status() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(store.clone());
        let service = ReviewEffectivenessService::new(store);

        let events = vec![
            copilot_completed(
                "impl-10",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                Stage::Implementation,
                10,
                None,
                "claude-sonnet-4",
                dt("2026-12-11T09:55:00Z"),
            ),
            pr_opened(
                "pr-100",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                10,
                100,
                dt("2026-12-11T10:00:00Z"),
            ),
            review_submitted(
                "rev-100-1",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                10,
                100,
                "request_changes",
                2,
                1,
                "gpt-5-codex",
                dt("2026-12-11T10:10:00Z"),
            ),
            feedback_completed(
                "fb-100-1",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                10,
                100,
                2,
                1,
                0,
                dt("2026-12-11T10:20:00Z"),
            ),
            review_submitted(
                "rev-100-2",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                10,
                100,
                "approve",
                0,
                1,
                "gpt-5-codex",
                dt("2026-12-11T10:30:00Z"),
            ),
        ];

        ingestion
            .ingest_events(IngestEventsRequest { events })
            .await
            .unwrap();

        // Window starts after fb-100-1 and before rev-100-2: neither pre-window feedback nor
        // false first-pass approval should be attributed to rev-100-2.
        let after_feedback = service
            .get_reviews_effectiveness(&TimeRangeQuery {
                from: Some(dt("2026-12-11T10:25:00Z")),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(after_feedback.groups.len(), 1);
        let g = &after_feedback.groups[0];
        assert_eq!(g.review_count, 1);
        assert_eq!(g.blocking_findings, 0);
        assert_eq!(g.non_blocking_findings, 1);
        assert_eq!(g.fixed_count, 0);
        assert_eq!(g.disputed_count, 0);
        assert_eq!(g.deferred_count, 0);
        assert!((g.first_pass_approval_rate - 0.0).abs() < 1e-9);
        assert!((g.mean_rework_rounds - 0.0).abs() < 1e-9);

        // Window starts between rev-100-1 and fb-100-1: fb-100-1 replied to pre-window rev-100-1
        // and must not be credited to the later rev-100-2.
        let before_feedback = service
            .get_reviews_effectiveness(&TimeRangeQuery {
                from: Some(dt("2026-12-11T10:15:00Z")),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(before_feedback.groups.len(), 1);
        let g = &before_feedback.groups[0];
        assert_eq!(g.review_count, 1);
        assert_eq!(g.fixed_count, 0);
        assert_eq!(g.disputed_count, 0);
        assert_eq!(g.deferred_count, 0);
        assert!((g.first_pass_approval_rate - 0.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn agent_filter_attributes_feedback_only_to_immediately_preceding_matched_review() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(store.clone());
        let service = ReviewEffectivenessService::new(store);

        let events = vec![
            copilot_completed(
                "impl-30",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                Stage::Implementation,
                30,
                None,
                "claude-sonnet-4",
                dt("2026-12-11T09:55:00Z"),
            ),
            pr_opened(
                "pr-300",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                30,
                300,
                dt("2026-12-11T10:00:00Z"),
            ),
            // Round 1: carlos requests changes -> fb-300-1 replies to carlos (not beatriz)
            review_submitted(
                "rev-300-1",
                "octo/alpha",
                "octo-agent-carlos[bot]",
                30,
                300,
                "request_changes",
                2,
                0,
                "gemini-2.5-pro",
                dt("2026-12-11T10:10:00Z"),
            ),
            feedback_completed(
                "fb-300-1",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                30,
                300,
                2,
                1,
                0,
                dt("2026-12-11T10:15:00Z"),
            ),
            // Round 2: beatriz requests changes -> fb-300-2 replies to beatriz
            review_submitted(
                "rev-300-2",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                30,
                300,
                "request_changes",
                1,
                0,
                "gpt-5-codex",
                dt("2026-12-11T10:20:00Z"),
            ),
            feedback_completed(
                "fb-300-2",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                30,
                300,
                1,
                0,
                1,
                dt("2026-12-11T10:25:00Z"),
            ),
            // Round 3: carlos requests changes -> fb-300-3 replies to carlos (intervening unmatched review)
            review_submitted(
                "rev-300-3",
                "octo/alpha",
                "octo-agent-carlos[bot]",
                30,
                300,
                "request_changes",
                3,
                0,
                "gemini-2.5-pro",
                dt("2026-12-11T10:30:00Z"),
            ),
            feedback_completed(
                "fb-300-3",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                30,
                300,
                3,
                2,
                0,
                dt("2026-12-11T10:35:00Z"),
            ),
            // Round 4: beatriz approves
            review_submitted(
                "rev-300-4",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                30,
                300,
                "approve",
                0,
                0,
                "gpt-5-codex",
                dt("2026-12-11T10:40:00Z"),
            ),
        ];

        ingestion
            .ingest_events(IngestEventsRequest { events })
            .await
            .unwrap();

        let beatriz_slice = service
            .get_reviews_effectiveness(&TimeRangeQuery {
                agent: Some("octo-agent-beatriz[bot]".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(beatriz_slice.groups.len(), 1);
        let g = &beatriz_slice.groups[0];
        assert_eq!(g.author_model, "claude-sonnet-4");
        assert_eq!(g.reviewer_model, "gpt-5-codex");
        assert_eq!(g.review_count, 2);
        assert_eq!(g.blocking_findings, 1);
        assert_eq!(g.fixed_count, 1);
        assert_eq!(g.disputed_count, 0);
        assert_eq!(g.deferred_count, 1);
        assert!((g.first_pass_approval_rate - 0.0).abs() < 1e-9);
    }

    #[derive(Debug, Clone)]
    struct RecordedNameQuery {
        event_names: Vec<String>,
        query: TimeRangeQuery,
    }

    #[derive(Debug, Clone)]
    struct RecordedWorkItemQuery {
        event_names: Vec<String>,
        work_items: Vec<EventWorkItemFilter>,
        to: Option<DateTime<Utc>>,
    }

    struct SpyTelemetryStore {
        inner: Arc<InMemoryTelemetryStore>,
        name_queries: std::sync::Mutex<Vec<RecordedNameQuery>>,
        work_item_queries: std::sync::Mutex<Vec<RecordedWorkItemQuery>>,
    }

    impl SpyTelemetryStore {
        fn new(inner: Arc<InMemoryTelemetryStore>) -> Self {
            Self {
                inner,
                name_queries: std::sync::Mutex::new(Vec::new()),
                work_item_queries: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn name_queries(&self) -> Vec<RecordedNameQuery> {
            self.name_queries.lock().unwrap().clone()
        }

        fn work_item_queries(&self) -> Vec<RecordedWorkItemQuery> {
            self.work_item_queries.lock().unwrap().clone()
        }
    }

    impl TelemetryStore for SpyTelemetryStore {
        fn backend_name(&self) -> &'static str {
            self.inner.backend_name()
        }

        fn schema_version(
            &self,
        ) -> fabrica_core::telemetry_api::BoxFuture<'_, Result<u32, TelemetryStoreError>> {
            self.inner.schema_version()
        }

        fn ingest_events<'a>(
            &'a self,
            events: &'a [LogRecord],
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::IngestEventsOutcome, TelemetryStoreError>,
        > {
            self.inner.ingest_events(events)
        }

        fn ingest_metrics<'a>(
            &'a self,
            metrics: &'a [fabrica_core::telemetry::MetricRecord],
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::IngestResponse, TelemetryStoreError>,
        > {
            self.inner.ingest_metrics(metrics)
        }

        fn upsert_github_timeline_events<'a>(
            &'a self,
            events: &'a [fabrica_core::telemetry_api::StoredGitHubTimelineEvent],
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<usize, TelemetryStoreError>>
        {
            self.inner.upsert_github_timeline_events(events)
        }

        fn get_fleet_state<'a>(
            &'a self,
            repo: &'a str,
            agent: &'a str,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Option<fabrica_core::telemetry_api::AgentFleetStateRecord>, TelemetryStoreError>,
        > {
            self.inner.get_fleet_state(repo, agent)
        }

        fn upsert_fleet_state<'a>(
            &'a self,
            state: &'a fabrica_core::telemetry_api::AgentFleetStateRecord,
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<(), TelemetryStoreError>> {
            self.inner.upsert_fleet_state(state)
        }

        fn list_fleet_agents<'a>(
            &'a self,
            repo: Option<&'a str>,
            agent: Option<&'a str>,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::AgentFleetStateRecord>, TelemetryStoreError>,
        > {
            self.inner.list_fleet_agents(repo, agent)
        }

        fn latest_event_seq(
            &self,
        ) -> fabrica_core::telemetry_api::BoxFuture<'_, Result<i64, TelemetryStoreError>> {
            self.inner.latest_event_seq()
        }

        fn list_events_after_seq<'a>(
            &'a self,
            repo: Option<&'a str>,
            agent: Option<&'a str>,
            after_seq: i64,
            limit: usize,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>,
        > {
            self.inner
                .list_events_after_seq(repo, agent, after_seq, limit)
        }

        fn list_agent_events<'a>(
            &'a self,
            query: &'a TimeRangeQuery,
            pagination: &'a fabrica_core::telemetry_api::PaginationQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::EventsPageResponse, TelemetryStoreError>,
        > {
            self.inner.list_agent_events(query, pagination)
        }

        fn list_events_by_names<'a>(
            &'a self,
            event_names: &'a [&'a str],
            query: &'a TimeRangeQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>,
        > {
            self.name_queries.lock().unwrap().push(RecordedNameQuery {
                event_names: event_names.iter().map(|s| (*s).to_string()).collect(),
                query: query.clone(),
            });
            self.inner.list_events_by_names(event_names, query)
        }

        fn list_events_for_work_items<'a>(
            &'a self,
            event_names: &'a [&'a str],
            work_items: &'a [EventWorkItemFilter],
            to: Option<DateTime<Utc>>,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>,
        > {
            self.work_item_queries
                .lock()
                .unwrap()
                .push(RecordedWorkItemQuery {
                    event_names: event_names.iter().map(|s| (*s).to_string()).collect(),
                    work_items: work_items.to_vec(),
                    to,
                });
            self.inner
                .list_events_for_work_items(event_names, work_items, to)
        }

        fn get_issue_events<'a>(
            &'a self,
            repo: &'a str,
            issue_trace_id: &'a str,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>,
        > {
            self.inner.get_issue_events(repo, issue_trace_id)
        }

        fn get_issue_github_timeline<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<
                Vec<fabrica_core::telemetry_api::StoredGitHubTimelineEvent>,
                TelemetryStoreError,
            >,
        > {
            self.inner.get_issue_github_timeline(repo, issue_number)
        }

        fn get_issue_lifecycle<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Option<fabrica_core::telemetry_api::IssueLifecycleSummary>, TelemetryStoreError>,
        > {
            self.inner.get_issue_lifecycle(repo, issue_number)
        }

        fn get_issue_lifecycles_batch<'a>(
            &'a self,
            keys: &'a [fabrica_core::telemetry_api::IssueLifecycleKey],
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::IssueLifecycleMap, TelemetryStoreError>,
        > {
            self.inner.get_issue_lifecycles_batch(keys)
        }

        fn list_issue_lifecycles<'a>(
            &'a self,
            query: &'a fabrica_core::telemetry_api::IssuesQuery,
            pagination: &'a fabrica_core::telemetry_api::PaginationQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::IssuesListResponse, TelemetryStoreError>,
        > {
            self.inner.list_issue_lifecycles(query, pagination)
        }

        fn list_merged_issue_throughput_records<'a>(
            &'a self,
            repo: Option<&'a str>,
            agent: Option<&'a str>,
            workflow: Option<&'a fabrica_core::telemetry::WorkflowId>,
            from: chrono::DateTime<chrono::Utc>,
            to: chrono::DateTime<chrono::Utc>,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<
                Vec<fabrica_core::telemetry_api::MergedIssueThroughputRecord>,
                TelemetryStoreError,
            >,
        > {
            self.inner
                .list_merged_issue_throughput_records(repo, agent, workflow, from, to)
        }

        fn list_known_repos(
            &self,
        ) -> fabrica_core::telemetry_api::BoxFuture<'_, Result<Vec<String>, TelemetryStoreError>>
        {
            self.inner.list_known_repos()
        }

        fn upsert_issue_lifecycle<'a>(
            &'a self,
            summary: &'a fabrica_core::telemetry_api::IssueLifecycleSummary,
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<(), TelemetryStoreError>> {
            self.inner.upsert_issue_lifecycle(summary)
        }

        fn delete_issue_lifecycle<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<bool, TelemetryStoreError>> {
            self.inner.delete_issue_lifecycle(repo, issue_number)
        }

        fn upsert_issue_participants<'a>(
            &'a self,
            participants: &'a [fabrica_core::telemetry_api::IssueParticipantRecord],
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<usize, TelemetryStoreError>>
        {
            self.inner.upsert_issue_participants(participants)
        }

        fn list_issue_participants<'a>(
            &'a self,
            query: &'a TimeRangeQuery,
            role: Option<fabrica_core::telemetry_api::AgentIssueRole>,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::IssueParticipantRecord>, TelemetryStoreError>,
        > {
            self.inner.list_issue_participants(query, role)
        }

        fn insert_execution_baselines<'a>(
            &'a self,
            baselines: &'a [fabrica_core::telemetry_api::ExecutionBaselineRecord],
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<usize, TelemetryStoreError>>
        {
            self.inner.insert_execution_baselines(baselines)
        }

        fn query_execution_baselines<'a>(
            &'a self,
            source: Option<fabrica_core::telemetry_api::BaselineSourceFilter<'a>>,
            query: &'a TimeRangeQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::ExecutionBaselineRecord>, TelemetryStoreError>,
        > {
            self.inner.query_execution_baselines(source, query)
        }
    }

    #[tokio::test]
    async fn windowed_query_bounds_review_scan_and_scopes_context_to_reviewed_work_items() {
        let backing = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(backing.clone());

        // Unrelated historical work item (issue 1 / PR 10) completed long before the window.
        // Active work item (issue 2 / PR 20) was authored and claimed before `from`, then
        // reviewed inside `[from, to]`.
        let events = vec![
            copilot_completed(
                "old-impl-1",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                Stage::Implementation,
                1,
                None,
                "claude-sonnet-4",
                dt("2026-11-01T09:00:00Z"),
            ),
            pr_opened(
                "old-pr-10",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                1,
                10,
                dt("2026-11-01T09:05:00Z"),
            ),
            pr_review_claim(
                "old-rclaim-10",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                1,
                10,
                99_000,
                dt("2026-11-01T09:10:00Z"),
            ),
            review_submitted(
                "old-rev-10",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                1,
                10,
                "approve",
                0,
                0,
                "gpt-5-codex",
                dt("2026-11-01T09:15:00Z"),
            ),
            // PR 20 authored & claimed just before `from`, reviewed inside `[from, to]`
            copilot_completed(
                "cur-impl-2",
                "octo/alpha",
                "octo-agent-carlos[bot]",
                Stage::Implementation,
                2,
                None,
                "gemini-2.5-pro",
                dt("2026-12-10T23:40:00Z"),
            ),
            pr_opened(
                "cur-pr-20",
                "octo/alpha",
                "octo-agent-carlos[bot]",
                2,
                20,
                dt("2026-12-10T23:50:00Z"),
            ),
            pr_review_claim(
                "cur-rclaim-20",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                2,
                20,
                14_000,
                dt("2026-12-10T23:58:00Z"),
            ),
            review_submitted(
                "cur-rev-20",
                "octo/alpha",
                "octo-agent-beatriz[bot]",
                2,
                20,
                "approve",
                0,
                1,
                "claude-opus-4",
                dt("2026-12-11T00:05:00Z"),
            ),
        ];
        ingestion
            .ingest_events(IngestEventsRequest { events })
            .await
            .unwrap();

        let spy = Arc::new(SpyTelemetryStore::new(backing.clone()));
        let service = ReviewEffectivenessService::new(spy.clone());

        let from = dt("2026-12-11T00:00:00Z");
        let to = dt("2026-12-12T00:00:00Z");
        let resp = service
            .get_reviews_effectiveness(&TimeRangeQuery {
                repo: Some("octo/alpha".to_string()),
                agent: Some("octo-agent-carlos[bot]".to_string()),
                from: Some(from),
                to: Some(to),
            })
            .await
            .unwrap();

        assert_eq!(resp.groups.len(), 1);
        let g = &resp.groups[0];
        assert_eq!(g.author_model, "gemini-2.5-pro");
        assert_eq!(g.reviewer_model, "claude-opus-4");
        assert_eq!(g.review_count, 1);
        assert_eq!(g.non_blocking_findings, 1);
        assert!((g.first_pass_approval_rate - 1.0).abs() < 1e-9);
        assert_eq!(g.review_queue_wait_ms.p50_ms, Some(14_000.0));

        // Step 1 must query ONLY `review.submitted` bounded by `[from, to]`.
        let name_queries = spy.name_queries();
        assert_eq!(name_queries.len(), 1);
        assert_eq!(name_queries[0].event_names, vec![events::REVIEW_SUBMITTED]);
        assert_eq!(name_queries[0].query.from, Some(from));
        assert_eq!(name_queries[0].query.to, Some(to));
        assert_eq!(name_queries[0].query.repo.as_deref(), Some("octo/alpha"));
        assert_eq!(name_queries[0].query.agent, None);

        // Step 2 must query supporting context ONLY for PR 20 / issue 2 / trace-2 (never PR 10 / issue 1).
        let work_item_queries = spy.work_item_queries();
        assert_eq!(work_item_queries.len(), 1);
        assert_eq!(work_item_queries[0].to, Some(to));
        assert_eq!(
            work_item_queries[0].event_names,
            vec![
                events::REVIEW_SUBMITTED,
                events::FEEDBACK_COMPLETED,
                events::WORK_CLAIMED,
                events::COPILOT_COMPLETED,
                events::PR_OPENED,
            ]
        );
        assert!(
            work_item_queries[0]
                .work_items
                .contains(&EventWorkItemFilter::Pr {
                    repo: "octo/alpha".to_string(),
                    pr_number: 20,
                })
        );
        assert!(
            work_item_queries[0]
                .work_items
                .contains(&EventWorkItemFilter::Issue {
                    repo: "octo/alpha".to_string(),
                    issue_number: 2,
                })
        );
        assert!(
            work_item_queries[0]
                .work_items
                .contains(&EventWorkItemFilter::IssueTrace {
                    repo: "octo/alpha".to_string(),
                    issue_trace_id: compute_issue_trace_id("octo/alpha", 2),
                })
        );
        assert!(!work_item_queries[0].work_items.iter().any(|f| matches!(
            f,
            EventWorkItemFilter::Pr { pr_number: 10, .. }
                | EventWorkItemFilter::Issue {
                    issue_number: 1,
                    ..
                }
        )));

        // Empty window short-circuits without issuing any context query.
        let empty_spy = Arc::new(SpyTelemetryStore::new(backing));
        let empty_service = ReviewEffectivenessService::new(empty_spy.clone());
        let empty_resp = empty_service
            .get_reviews_effectiveness(&TimeRangeQuery {
                from: Some(dt("2026-12-20T00:00:00Z")),
                to: Some(dt("2026-12-21T00:00:00Z")),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(empty_resp.groups.len(), 0);
        assert_eq!(empty_spy.name_queries().len(), 1);
        assert_eq!(empty_spy.work_item_queries().len(), 0);
    }

    #[tokio::test]
    async fn pr_only_review_resolves_cross_window_author_via_pr_opened_link() {
        let backing = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(backing.clone());

        // `review.submitted` carries only `pr_number` (omitting `issue_number` & `issue_trace_id`);
        // `pr.opened` links PR 400 -> issue 40 / trace-40, and Stage 3 `copilot.completed` has
        // `pr_number = None`.
        let mut rev_fields = Map::new();
        rev_fields.insert(event_fields::VERDICT.to_string(), json!("approve"));
        rev_fields.insert("blocking_count".to_string(), json!(0));
        rev_fields.insert("non_blocking_count".to_string(), json!(0));
        rev_fields.insert("model".to_string(), json!("gpt-5-codex"));
        let pr_only_review = make_record(
            "rev-400-1",
            events::REVIEW_SUBMITTED,
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            Some(Stage::Review),
            None,
            Some(400),
            dt("2026-12-11T10:30:00Z"),
            rev_fields,
        );

        let events = vec![
            copilot_completed(
                "impl-40",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                Stage::Implementation,
                40,
                None,
                "claude-sonnet-4",
                dt("2026-12-10T09:00:00Z"),
            ),
            pr_opened(
                "pr-400",
                "octo/alpha",
                "octo-agent-alejandro[bot]",
                40,
                400,
                dt("2026-12-10T09:10:00Z"),
            ),
            pr_only_review,
        ];
        ingestion
            .ingest_events(IngestEventsRequest { events })
            .await
            .unwrap();

        let spy = Arc::new(SpyTelemetryStore::new(backing));
        let service = ReviewEffectivenessService::new(spy.clone());

        let resp = service
            .get_reviews_effectiveness(&TimeRangeQuery {
                agent: Some("octo-agent-alejandro[bot]".to_string()),
                from: Some(dt("2026-12-11T00:00:00Z")),
                to: Some(dt("2026-12-11T23:59:59Z")),
                ..Default::default()
            })
            .await
            .unwrap();

        assert_eq!(resp.groups.len(), 1);
        assert_eq!(resp.groups[0].author_model, "claude-sonnet-4");
        assert_eq!(resp.groups[0].reviewer_model, "gpt-5-codex");
        assert_eq!(resp.groups[0].review_count, 1);

        // Two targeted work-item queries: initial PR-only lookup, then linked trace/issue lookup.
        let work_item_queries = spy.work_item_queries();
        assert_eq!(work_item_queries.len(), 2);
        assert_eq!(
            work_item_queries[0].work_items,
            vec![EventWorkItemFilter::Pr {
                repo: "octo/alpha".to_string(),
                pr_number: 400,
            }]
        );
        assert!(
            work_item_queries[1]
                .work_items
                .contains(&EventWorkItemFilter::Issue {
                    repo: "octo/alpha".to_string(),
                    issue_number: 40,
                })
        );
        assert!(
            work_item_queries[1]
                .work_items
                .contains(&EventWorkItemFilter::IssueTrace {
                    repo: "octo/alpha".to_string(),
                    issue_trace_id: compute_issue_trace_id("octo/alpha", 40),
                })
        );
    }

    #[tokio::test]
    async fn review_without_correlation_keys_aggregates_without_work_item_query() {
        let backing = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(backing.clone());

        let mut rev_fields = Map::new();
        rev_fields.insert(event_fields::VERDICT.to_string(), json!("approve"));
        rev_fields.insert("author_model".to_string(), json!("claude-sonnet-4"));
        rev_fields.insert("model".to_string(), json!("gpt-5-codex"));
        let orphan_review = make_record(
            "rev-orphan-1",
            events::REVIEW_SUBMITTED,
            "octo/alpha",
            "octo-agent-beatriz[bot]",
            Some(Stage::Review),
            None,
            None,
            dt("2026-12-11T10:30:00Z"),
            rev_fields,
        );
        ingestion
            .ingest_events(IngestEventsRequest {
                events: vec![orphan_review],
            })
            .await
            .unwrap();

        let spy = Arc::new(SpyTelemetryStore::new(backing));
        let service = ReviewEffectivenessService::new(spy.clone());
        let resp = service
            .get_reviews_effectiveness(&TimeRangeQuery {
                from: Some(dt("2026-12-11T00:00:00Z")),
                ..Default::default()
            })
            .await
            .unwrap();

        assert_eq!(resp.groups.len(), 1);
        assert_eq!(resp.groups[0].author_model, "claude-sonnet-4");
        assert_eq!(resp.groups[0].reviewer_model, "gpt-5-codex");
        assert_eq!(resp.groups[0].review_count, 1);
        assert_eq!(spy.work_item_queries().len(), 0);
    }
}
