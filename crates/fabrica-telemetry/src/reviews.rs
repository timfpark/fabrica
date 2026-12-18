use chrono::{DateTime, Utc};
use fabrica_core::output::ReviewVerdict;
use fabrica_core::stage::{Stage, StageId};
use fabrica_core::telemetry::{LogRecord, event_fields, events};
use fabrica_core::telemetry_api::{
    EventWorkItemFilter, ReviewEffectivenessGroup, ReviewsEffectivenessResponse,
    StoredTelemetryEvent, TelemetryStore, TelemetryStoreError, TimeRangeQuery,
    compute_duration_distribution, peer_review_claim_wait_ms,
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
                // for claim matching, first-pass status and feedback attribution.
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
    blocking_count: u64,
    non_blocking_count: u64,
    is_approve: bool,
    is_request_changes: bool,
    queue_wait_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct ItemReviewRef {
    ts: DateTime<Utc>,
    seq: i64,
    is_approve: bool,
    matched_idx: Option<usize>,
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
            _ => {}
        }
    }

    let mut matched_reviews: Vec<MatchedReview> = Vec::new();
    let mut all_reviews_by_item: HashMap<WorkItemKey, Vec<ItemReviewRef>> = HashMap::new();
    let mut pending_waits: HashMap<(WorkItemKey, &str), u64> = HashMap::new();

    for stored in &ordered {
        let rec = &stored.record;
        if to.is_some_and(|end| rec.ts > end) {
            break;
        }
        if rec.event == events::WORK_CLAIMED
            && is_pr_review_claim(rec)
            && let Some(wait_ms) = peer_review_claim_wait_ms(rec)
        {
            // A retry supersedes the wait from an attempt abandoned before submission.
            pending_waits.insert((work_item_key(rec), rec.agent.as_str()), wait_ms);
        }
        if rec.event != events::REVIEW_SUBMITTED {
            continue;
        }

        let verdict = field_str(rec, event_fields::VERDICT).unwrap_or("");
        let is_approve = is_approve_verdict(verdict);
        let is_request_changes = is_request_changes_verdict(verdict);
        let item_key = work_item_key(rec);

        // In (timestamp, seq) order, every submission consumes the newest eligible claim
        // for this work item and reviewer, even when the report excludes the submission.
        let claimed_wait = pending_waits.remove(&(item_key.clone(), rec.agent.as_str()));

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
                blocking_count: field_u64(rec, "blocking_count").unwrap_or(0),
                non_blocking_count: field_u64(rec, "non_blocking_count").unwrap_or(0),
                is_approve,
                is_request_changes,
                queue_wait_ms: claimed_wait
                    .or_else(|| field_u64(rec, "review_queue_wait_ms"))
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

        if let Some(wait_ms) = review.queue_wait_ms {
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
mod tests;
