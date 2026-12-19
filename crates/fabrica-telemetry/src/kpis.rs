pub mod active;

use crate::merges::{MergedPrKey, MergedPrs};
use chrono::{DateTime, Duration, Utc};
use fabrica_core::diagnostics::is_bot_login;
use fabrica_core::telemetry::{LogRecord, events};
use fabrica_core::telemetry_api::{
    ActiveWorkSummary, AgentFleetStateRecord, AgentRoleFilter, ConwipCapacitySummary,
    DEFAULT_THROUGHPUT_WINDOW_DAYS, DurationDistribution, EventWorkItemFilter,
    ExecutionDiagnostics, FleetAgentStatus, IssueLifecycleStatus, IssueLifecycleSummary,
    IssuesQuery, KpisSummaryResponse, PhaseBreakdownSummary, RepoConwipCapacity, TelemetryStore,
    TelemetryStoreError, ThroughputQuery, ThroughputSeriesResponse, TimeRangeQuery,
    TimelineDecompositionInput, build_throughput_series, compute_duration_distribution,
    compute_fleet_liveness, decompose_issue_timeline, default_throughput_bucket,
    validate_throughput_bucket_count,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const LIFECYCLE_PAGE_SIZE: usize = 500;

const KPI_EVENT_NAMES: &[&str] = &[
    events::ISSUE_COMPLETED,
    events::COPILOT_COMPLETED,
    events::ESCALATION_TRIGGERED,
    events::PR_MERGED,
    events::PR_MERGED_RECONCILED,
    events::BACKLOG_ROW_MALFORMED,
    events::BACKLOG_PREREQUISITE_ANOMALY,
];

/// Read-only analytical query service for `GET /v1/kpis/summary` per ADR 0007 Sections 5–6
/// and ADR 0008 View 3.
#[derive(Clone)]
pub struct KpisQueryService<S: TelemetryStore + ?Sized> {
    store: Arc<S>,
}

impl<S: TelemetryStore + ?Sized> KpisQueryService<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self { store }
    }

    /// Computes engineering system KPIs across one or all repositories and optionally sliced
    /// to a single `agent` over an optional `[from, to]` inclusive time window.
    pub async fn get_kpis_summary(
        &self,
        query: &TimeRangeQuery,
        now: DateTime<Utc>,
    ) -> Result<KpisSummaryResponse, TelemetryStoreError> {
        if let (Some(from), Some(to)) = (query.from, query.to)
            && from > to
        {
            return Err(TelemetryStoreError::Validation(
                "`from` must not be later than `to`".to_string(),
            ));
        }

        let repo = normalize_filter(query.repo.as_deref());
        let agent = normalize_filter(query.agent.as_deref());
        let effective_query = TimeRangeQuery {
            repo: repo.map(ToString::to_string),
            agent: agent.map(ToString::to_string),
            from: query.from,
            to: query.to,
        };

        let raw_events = self
            .store
            .list_events_by_names(KPI_EVENT_NAMES, &effective_query)
            .await?;

        let lifecycle_query = IssuesQuery {
            range: TimeRangeQuery {
                repo: repo.map(ToString::to_string),
                agent: agent.map(ToString::to_string),
                from: None,
                to: None,
            },
            statuses: Vec::new(),
            role: agent.map(|_| AgentRoleFilter::Author),
        };
        let lifecycles = collect_all_issue_lifecycles(&*self.store, &lifecycle_query).await?;

        let followups =
            crate::followups::summary(&*self.store, &effective_query, &raw_events, &lifecycles)
                .await?;

        let mut merged_keys = MergedPrs::default();
        let mut runner_merges = RunnerMergeIndex::default();
        let mut human_merged_keys = BTreeSet::new();
        let mut pending_human_merged_candidates: Vec<(MergedPrKey, &IssueLifecycleSummary)> =
            Vec::new();
        let mut escalations_by_reason: BTreeMap<String, u64> = BTreeMap::new();
        let mut total_ai_credits: f64 = 0.0;
        let mut total_tokens: u64 = 0;
        let mut copilot_event_count: u64 = 0;
        let mut backlog_row_malformed_count: u64 = 0;
        let mut backlog_prerequisite_anomaly_count: u64 = 0;

        for stored in &raw_events {
            let rec = &stored.record;
            match rec.event.as_str() {
                events::COPILOT_COMPLETED => {
                    copilot_event_count = copilot_event_count.saturating_add(1);
                    total_ai_credits += extract_ai_credits(&rec.fields);
                    if let Some(inp) = rec.fields.get("input_tokens").and_then(Value::as_u64) {
                        total_tokens = total_tokens.saturating_add(inp);
                    }
                    if let Some(out) = rec.fields.get("output_tokens").and_then(Value::as_u64) {
                        total_tokens = total_tokens.saturating_add(out);
                    }
                }
                events::ESCALATION_TRIGGERED => {
                    let reason = extract_escalation_reason(&rec.fields);
                    *escalations_by_reason.entry(reason).or_insert(0) += 1;
                }
                events::PR_MERGED => {
                    let key = MergedPrKey::from_event(rec);
                    merged_keys.record(key.clone(), rec.pr_number);
                    runner_merges.record(rec, key);
                }
                events::PR_MERGED_RECONCILED => {
                    let key = MergedPrKey::from_event(rec);
                    merged_keys.record(key.clone(), rec.pr_number);
                    human_merged_keys.insert(key);
                }
                events::BACKLOG_ROW_MALFORMED => {
                    backlog_row_malformed_count = backlog_row_malformed_count.saturating_add(1);
                }
                events::BACKLOG_PREREQUISITE_ANOMALY => {
                    backlog_prerequisite_anomaly_count =
                        backlog_prerequisite_anomaly_count.saturating_add(1);
                }
                _ => {}
            }
        }

        let mut active_conwip: u64 = 0;
        let mut active_work = ActiveWorkSummary::default();
        let mut lead_times: Vec<u64> = Vec::new();
        let mut cycle_times: Vec<u64> = Vec::new();
        let mut triage_waits: Vec<u64> = Vec::new();
        let mut backlog_waits: Vec<u64> = Vec::new();
        let mut active_execs: Vec<u64> = Vec::new();
        let mut ci_waits: Vec<u64> = Vec::new();
        let mut review_waits: Vec<u64> = Vec::new();
        let mut human_waits: Vec<u64> = Vec::new();
        let mut unattributed_gaps: Vec<u64> = Vec::new();
        let mut reworks: Vec<u64> = Vec::new();
        let mut first_pass_active_execs: Vec<u64> = Vec::new();
        let mut first_pass_ci_waits: Vec<u64> = Vec::new();
        let mut first_pass_review_waits: Vec<u64> = Vec::new();
        let mut rework_active_execs: Vec<u64> = Vec::new();
        let mut rework_ci_waits: Vec<u64> = Vec::new();
        let mut rework_review_waits: Vec<u64> = Vec::new();
        let mut tracked_merges = Vec::new();

        let mut lifecycle_credits_fallback: f64 = 0.0;
        let mut lifecycle_tokens_fallback: u64 = 0;

        for lc in &lifecycles {
            if matches!(
                lc.status,
                IssueLifecycleStatus::InProgress
                    | IssueLifecycleStatus::AwaitingReview
                    | IssueLifecycleStatus::AwaitingHumanMerge
                    | IssueLifecycleStatus::Escalated
            ) {
                active_work.issue_count = active_work.issue_count.saturating_add(1);
                match lc.status {
                    IssueLifecycleStatus::InProgress | IssueLifecycleStatus::AwaitingReview => {
                        active_conwip = active_conwip.saturating_add(1);
                        active_work.in_progress_count =
                            active_work.in_progress_count.saturating_add(1);
                    }
                    IssueLifecycleStatus::AwaitingHumanMerge => {
                        active_conwip = active_conwip.saturating_add(1);
                        active_work.awaiting_human_merge_count =
                            active_work.awaiting_human_merge_count.saturating_add(1);
                    }
                    IssueLifecycleStatus::Escalated => {
                        active_work.escalated_count = active_work.escalated_count.saturating_add(1);
                    }
                    _ => {}
                }

                let phases = self.resolve_lifecycle_phases(lc, now).await?;
                active_work.total_active_agent_execution_ms = active_work
                    .total_active_agent_execution_ms
                    .saturating_add(phases.active_agent_execution_ms);
                active_work.total_human_wait_ms = active_work
                    .total_human_wait_ms
                    .saturating_add(phases.human_wait_ms);
                continue;
            }

            if lc.status != IssueLifecycleStatus::Merged {
                continue;
            }

            if !timestamp_in_range(Some(lc.effective_recency_at()), query.from, query.to) {
                continue;
            }

            let key = MergedPrKey::Issue(lc.repo.clone(), lc.issue_number);
            merged_keys.record(key.clone(), lc.pr_number);
            if lc.handoff_at.is_some() {
                human_merged_keys.insert(key);
            } else if !runner_merges.contains_lifecycle(lc, &key)
                && is_human_merger(lc.merged_by.as_deref(), lc.owner_agent.as_deref())
            {
                if agent.is_some() || query.from.is_some() || query.to.is_some() {
                    pending_human_merged_candidates.push((key, lc));
                } else {
                    human_merged_keys.insert(key);
                }
            }

            lifecycle_credits_fallback += lc.total_ai_credits;
            lifecycle_tokens_fallback = lifecycle_tokens_fallback
                .saturating_add(lc.total_input_tokens)
                .saturating_add(lc.total_output_tokens);

            let phases = self.resolve_lifecycle_phases(lc, now).await?;
            if let Some(lt) = phases.lead_time_ms {
                lead_times.push(lt);
            }
            if let Some(ct) = phases.cycle_time_ms {
                cycle_times.push(ct);
            }
            // Exclude merged issues lacking reconciled post-claim phase telemetry (e.g.
            // pre-telemetry GitHub-only merges) from the 7-bucket + rework distributions so
            // they do not inject artificial 0ms samples while preserving the 7-bucket additive
            // invariant across the sampled cohort.
            if has_post_claim_phase_telemetry(&phases) {
                tracked_merges.push(lc);
                triage_waits.push(phases.pre_claim_triage_wait_ms);
                backlog_waits.push(phases.pre_claim_backlog_wait_ms);
                active_execs.push(phases.active_agent_execution_ms);
                ci_waits.push(phases.remote_ci_wait_ms);
                review_waits.push(phases.peer_review_queue_wait_ms);
                human_waits.push(phases.human_wait_ms);
                unattributed_gaps.push(phases.unattributed_gap_ms);
                reworks.push(phases.rework_ms);
                first_pass_active_execs.push(
                    phases
                        .active_agent_execution_ms
                        .saturating_sub(phases.rework_active_agent_execution_ms),
                );
                first_pass_ci_waits.push(
                    phases
                        .remote_ci_wait_ms
                        .saturating_sub(phases.rework_remote_ci_wait_ms),
                );
                first_pass_review_waits.push(
                    phases
                        .peer_review_queue_wait_ms
                        .saturating_sub(phases.rework_peer_review_queue_wait_ms),
                );
                rework_active_execs.push(phases.rework_active_agent_execution_ms);
                rework_ci_waits.push(phases.rework_remote_ci_wait_ms);
                rework_review_waits.push(phases.rework_peer_review_queue_wait_ms);
            }
        }

        let (copilot_llm_ms, local_checks_ms) =
            execution_distributions(&*self.store, &tracked_merges).await?;

        if !pending_human_merged_candidates.is_empty() {
            resolve_pending_human_merges(
                &*self.store,
                &pending_human_merged_candidates,
                &mut runner_merges,
                &mut human_merged_keys,
            )
            .await?;
        }

        // Fetch repository-scoped fleet states once; conwip_capacity is always repository-scoped
        // (respecting ?repo= and ignoring ?agent= per ADR 0018 §3.1).
        let repo_fleet_states = self.store.list_fleet_agents(repo, None).await?;
        let repo_lifecycles = if agent.is_some() {
            let repo_lifecycle_query = IssuesQuery {
                range: TimeRangeQuery {
                    repo: repo.map(ToString::to_string),
                    agent: None,
                    from: None,
                    to: None,
                },
                statuses: Vec::new(),
                role: None,
            };
            Some(collect_all_issue_lifecycles(&*self.store, &repo_lifecycle_query).await?)
        } else {
            None
        };
        let conwip_capacity = compute_conwip_capacity(
            repo_lifecycles.as_deref().unwrap_or(&lifecycles),
            &repo_fleet_states,
            now,
        );

        // Fall back to live fleet snapshot active_issue_count when no active issue_lifecycles
        // have been reconciled yet.
        if active_conwip == 0 {
            for state in &repo_fleet_states {
                if agent.is_none_or(|a| state.agent == a)
                    && compute_fleet_liveness(state, now) != FleetAgentStatus::Offline
                {
                    active_conwip =
                        active_conwip.saturating_add(u64::from(state.active_issue_count));
                }
            }
        }

        if copilot_event_count == 0 {
            total_ai_credits = lifecycle_credits_fallback;
            total_tokens = lifecycle_tokens_fallback;
        }

        let human_merged_prs = merged_keys.count_subset(human_merged_keys);
        let merged_prs = merged_keys.count();
        #[allow(clippy::cast_precision_loss)]
        let (credits_per_merge, tokens_per_merge) = if merged_prs > 0 {
            let denom = merged_prs as f64;
            (
                Some(total_ai_credits / denom),
                Some((total_tokens as f64) / denom),
            )
        } else {
            (None, None)
        };

        Ok(KpisSummaryResponse {
            followups,
            merged_prs,
            human_merged_prs,
            lead_time_ms: compute_duration_distribution(&lead_times),
            cycle_time_ms: compute_duration_distribution(&cycle_times),
            phase_breakdown: PhaseBreakdownSummary {
                pre_claim_triage_wait_ms: compute_duration_distribution(&triage_waits),
                pre_claim_backlog_wait_ms: compute_duration_distribution(&backlog_waits),
                active_agent_execution_ms: compute_duration_distribution(&active_execs),
                remote_ci_wait_ms: compute_duration_distribution(&ci_waits),
                peer_review_queue_wait_ms: compute_duration_distribution(&review_waits),
                human_wait_ms: compute_duration_distribution(&human_waits),
                unattributed_gap_ms: compute_duration_distribution(&unattributed_gaps),
                rework_ms: compute_duration_distribution(&reworks),
                first_pass_active_agent_execution_ms: compute_duration_distribution(
                    &first_pass_active_execs,
                ),
                first_pass_remote_ci_wait_ms: compute_duration_distribution(&first_pass_ci_waits),
                first_pass_peer_review_queue_wait_ms: compute_duration_distribution(
                    &first_pass_review_waits,
                ),
                rework_active_agent_execution_ms: compute_duration_distribution(
                    &rework_active_execs,
                ),
                rework_remote_ci_wait_ms: compute_duration_distribution(&rework_ci_waits),
                rework_peer_review_queue_wait_ms: compute_duration_distribution(
                    &rework_review_waits,
                ),
                copilot_llm_ms,
                local_checks_ms,
            },
            active_work,
            escalations_by_reason,
            total_ai_credits,
            credits_per_merge,
            tokens_per_merge,
            active_conwip,
            conwip_capacity,
            backlog_row_malformed_count,
            backlog_prerequisite_anomaly_count,
        })
    }

    /// Computes server-side UTC time-bucketed merge throughput (`GET /v1/kpis/throughput`)
    /// per ADR 0018 §3.2, with deterministic default bucket selection, contiguous zero-filling,
    /// `is_partial` boundary flags, exact elapsed-window rates, and autonomous vs. human-merge
    /// classification aligned with [`Self::get_kpis_summary`].
    pub async fn get_kpis_throughput(
        &self,
        query: &ThroughputQuery,
        now: DateTime<Utc>,
    ) -> Result<ThroughputSeriesResponse, TelemetryStoreError> {
        let to = query.to.unwrap_or(now);
        let from = match query.from {
            Some(from) => from,
            None => to
                .checked_sub_signed(Duration::days(DEFAULT_THROUGHPUT_WINDOW_DAYS))
                .ok_or_else(|| {
                    TelemetryStoreError::Validation(format!(
                        "`to` timestamp is too close to the minimum representable UTC timestamp \
                         for the default {DEFAULT_THROUGHPUT_WINDOW_DAYS}-day lookback window"
                    ))
                })?,
        };
        if from > to {
            return Err(TelemetryStoreError::Validation(
                "`from` must not be later than `to`".to_string(),
            ));
        }

        let unit = query
            .bucket
            .unwrap_or_else(|| default_throughput_bucket(from, to));
        validate_throughput_bucket_count(from, to, unit)?;

        let repo = normalize_filter(query.repo.as_deref());
        let agent = normalize_filter(query.agent.as_deref());

        let records = self
            .store
            .list_merged_issue_throughput_records(repo, agent, query.workflow.as_ref(), from, to)
            .await?;

        let mut human_flags: Vec<bool> = vec![false; records.len()];
        let mut pending_indices: Vec<usize> = Vec::new();
        let mut work_items: BTreeSet<EventWorkItemFilter> = BTreeSet::new();

        for (idx, rec) in records.iter().enumerate() {
            if rec.handoff_at.is_some() {
                human_flags[idx] = true;
            } else if is_human_merger(rec.merged_by.as_deref(), rec.owner_agent.as_deref()) {
                pending_indices.push(idx);
                work_items.insert(EventWorkItemFilter::Issue {
                    repo: rec.repo.clone(),
                    issue_number: rec.issue_number,
                });
                if let Some(pr_number) = rec.pr_number {
                    work_items.insert(EventWorkItemFilter::Pr {
                        repo: rec.repo.clone(),
                        pr_number,
                    });
                }
                let trace = rec.issue_trace_id.trim();
                if !trace.is_empty() {
                    work_items.insert(EventWorkItemFilter::IssueTrace {
                        repo: rec.repo.clone(),
                        issue_trace_id: trace.to_string(),
                    });
                }
            }
        }

        if !pending_indices.is_empty() {
            let work_items_vec: Vec<EventWorkItemFilter> = work_items.into_iter().collect();
            let runner_merge_events = self
                .store
                .list_events_for_work_items(&[events::PR_MERGED], &work_items_vec, None)
                .await?;
            let mut runner_merges = RunnerMergeIndex::default();
            for stored in &runner_merge_events {
                let rec = &stored.record;
                let key = MergedPrKey::from_event(rec);
                runner_merges.record(rec, key);
            }

            for idx in pending_indices {
                let rec = &records[idx];
                let key = MergedPrKey::Issue(rec.repo.clone(), rec.issue_number);
                if !runner_merges.contains_work_item(
                    &rec.repo,
                    rec.pr_number,
                    &rec.issue_trace_id,
                    &key,
                ) {
                    human_flags[idx] = true;
                }
            }
        }

        let samples: Vec<(DateTime<Utc>, bool)> = records
            .iter()
            .zip(human_flags)
            .map(|(rec, is_human)| (rec.effective_merged_at, is_human))
            .collect();

        build_throughput_series(from, to, Some(unit), &samples)
    }

    async fn resolve_lifecycle_phases(
        &self,
        lc: &IssueLifecycleSummary,
        now: DateTime<Utc>,
    ) -> Result<ResolvedPhases, TelemetryStoreError> {
        let has_materialized_phases = lc.lead_time_ms.is_some()
            || lc.cycle_time_ms.is_some()
            || lc.pre_claim_triage_wait_ms > 0
            || lc.pre_claim_backlog_wait_ms > 0
            || lc.active_agent_execution_ms > 0
            || lc.remote_ci_wait_ms > 0
            || lc.peer_review_queue_wait_ms > 0
            || lc.human_wait_ms > 0
            || lc.unattributed_gap_ms > 0
            || lc.rework_ms > 0;

        // Pre-migration rows materialized before migration 0004 have `rework_ms > 0` with
        // all three `rework_*_ms` columns defaulted to `0`. Fall back to timeline decomposition
        // so historical data renders exact Option A math seamlessly during backfill (ADR 0018 §3.3).
        let needs_rework_subtotals_fallback = lc.rework_ms > 0
            && lc.rework_active_agent_execution_ms == 0
            && lc.rework_remote_ci_wait_ms == 0
            && lc.rework_peer_review_queue_wait_ms == 0;

        let mut materialized = ResolvedPhases {
            lead_time_ms: lc.lead_time_ms,
            cycle_time_ms: lc.cycle_time_ms,
            pre_claim_triage_wait_ms: lc.pre_claim_triage_wait_ms,
            pre_claim_backlog_wait_ms: lc.pre_claim_backlog_wait_ms,
            active_agent_execution_ms: lc.active_agent_execution_ms,
            remote_ci_wait_ms: lc.remote_ci_wait_ms,
            peer_review_queue_wait_ms: lc.peer_review_queue_wait_ms,
            human_wait_ms: lc.human_wait_ms,
            unattributed_gap_ms: lc.unattributed_gap_ms,
            rework_ms: lc.rework_ms,
            rework_active_agent_execution_ms: lc.rework_active_agent_execution_ms,
            rework_remote_ci_wait_ms: lc.rework_remote_ci_wait_ms,
            rework_peer_review_queue_wait_ms: lc.rework_peer_review_queue_wait_ms,
        };

        if has_materialized_phases && !needs_rework_subtotals_fallback {
            return Ok(materialized);
        }

        let Some(issue_created_at) = lc.issue_created_at.or(lc.first_claimed_at) else {
            return Ok(if has_materialized_phases {
                // Rework cannot be attributed without timestamps/raw events; zero `rework_ms` so
                // Option A's 8 buckets never double-count it while keeping all 7 non-rework phases.
                if needs_rework_subtotals_fallback {
                    materialized.rework_ms = 0;
                }
                materialized
            } else {
                ResolvedPhases::default()
            });
        };

        let runner_events = self
            .store
            .get_issue_events(&lc.repo, &lc.issue_trace_id)
            .await?
            .into_iter()
            .map(|ev| ev.record)
            .collect();
        let github_events = self
            .store
            .get_issue_github_timeline(&lc.repo, lc.issue_number)
            .await?;

        let breakdown = decompose_issue_timeline(&TimelineDecompositionInput {
            issue_created_at,
            triage_completed_at: lc.triage_completed_at,
            merged_at: lc.merged_at,
            closed_at: lc.closed_at,
            as_of: Some(now),
            runner_events,
            github_events,
        });

        let recomputed_has_rework_subtotals = breakdown.rework_active_agent_execution_ms > 0
            || breakdown.rework_remote_ci_wait_ms > 0
            || breakdown.rework_peer_review_queue_wait_ms > 0;

        if has_materialized_phases && !recomputed_has_rework_subtotals {
            // Raw events are missing or pruned so pre-migration `rework_ms` cannot be attributed
            // across active/CI/review. Zero `rework_ms` rather than fabricating a proportional
            // split so `first_pass_* == raw_*`, all 7 non-rework legacy raw fields stay verbatim,
            // and Option A's 8 buckets sum to 100% of Lead Time with zero double-counting.
            if needs_rework_subtotals_fallback {
                materialized.rework_ms = 0;
            }
            return Ok(materialized);
        }

        Ok(ResolvedPhases {
            lead_time_ms: breakdown.lead_time_ms,
            cycle_time_ms: breakdown.cycle_time_ms,
            pre_claim_triage_wait_ms: breakdown.pre_claim_triage_wait_ms,
            pre_claim_backlog_wait_ms: breakdown.pre_claim_backlog_wait_ms,
            active_agent_execution_ms: breakdown.active_agent_execution_ms,
            remote_ci_wait_ms: breakdown.remote_ci_wait_ms,
            peer_review_queue_wait_ms: breakdown.peer_review_queue_wait_ms,
            human_wait_ms: breakdown.human_wait_ms,
            unattributed_gap_ms: breakdown.unattributed_gap_ms,
            rework_ms: breakdown.rework_ms,
            rework_active_agent_execution_ms: breakdown.rework_active_agent_execution_ms,
            rework_remote_ci_wait_ms: breakdown.rework_remote_ci_wait_ms,
            rework_peer_review_queue_wait_ms: breakdown.rework_peer_review_queue_wait_ms,
        })
    }
}

#[derive(Debug, Default)]
struct RepoConwipAccumulator {
    in_flight_count: u64,
    awaiting_human_merge_count: u64,
    escalated_count: u64,
    non_offline_active_issues: u64,
    live_cap_candidates: Vec<CapCandidate>,
}

#[derive(Debug)]
struct CapCandidate {
    last_seen_at: DateTime<Utc>,
    cap: u32,
    agent: String,
}

fn resolve_cap_candidates(
    candidates: &mut [CapCandidate],
    check_conflict: bool,
) -> (Option<u32>, bool) {
    if candidates.is_empty() {
        return (None, false);
    }
    candidates.sort_by(|a, b| {
        b.last_seen_at
            .cmp(&a.last_seen_at)
            .then_with(|| a.cap.cmp(&b.cap))
            .then_with(|| a.agent.cmp(&b.agent))
    });
    let chosen = candidates[0].cap;
    let conflict = check_conflict && candidates.iter().any(|c| c.cap != chosen);
    (Some(chosen), conflict)
}

/// Computes the deterministic liveness-aware per-repository and aggregate CONWIP capacity rollup
/// specified by ADR 0018 §3.1.
fn compute_conwip_capacity(
    lifecycles: &[IssueLifecycleSummary],
    fleet_states: &[AgentFleetStateRecord],
    now: DateTime<Utc>,
) -> ConwipCapacitySummary {
    let mut by_repo: BTreeMap<String, RepoConwipAccumulator> = BTreeMap::new();
    let mut offline_caps: BTreeMap<String, Vec<CapCandidate>> = BTreeMap::new();

    for lc in lifecycles {
        if lc.repo.trim().is_empty() {
            continue;
        }
        match lc.status {
            IssueLifecycleStatus::InProgress | IssueLifecycleStatus::AwaitingReview => {
                let acc = by_repo.entry(lc.repo.clone()).or_default();
                acc.in_flight_count = acc.in_flight_count.saturating_add(1);
            }
            IssueLifecycleStatus::AwaitingHumanMerge => {
                let acc = by_repo.entry(lc.repo.clone()).or_default();
                acc.awaiting_human_merge_count = acc.awaiting_human_merge_count.saturating_add(1);
            }
            IssueLifecycleStatus::Escalated => {
                let acc = by_repo.entry(lc.repo.clone()).or_default();
                acc.escalated_count = acc.escalated_count.saturating_add(1);
            }
            IssueLifecycleStatus::Open
            | IssueLifecycleStatus::Merged
            | IssueLifecycleStatus::Closed => {}
        }
    }

    for state in fleet_states {
        if state.repo.trim().is_empty() {
            continue;
        }
        let status = compute_fleet_liveness(state, now);
        let valid_cap = state.max_active_backlog_items.filter(|&cap| cap > 0);
        if status != FleetAgentStatus::Offline {
            let acc = by_repo.entry(state.repo.clone()).or_default();
            acc.non_offline_active_issues = acc
                .non_offline_active_issues
                .saturating_add(u64::from(state.active_issue_count));
            if let Some(cap) = valid_cap {
                acc.live_cap_candidates.push(CapCandidate {
                    last_seen_at: state.last_seen_at,
                    cap,
                    agent: state.agent.clone(),
                });
            }
        } else if let Some(cap) = valid_cap {
            offline_caps
                .entry(state.repo.clone())
                .or_default()
                .push(CapCandidate {
                    last_seen_at: state.last_seen_at,
                    cap,
                    agent: state.agent.clone(),
                });
        }
    }

    let mut repos = Vec::with_capacity(by_repo.len());
    let mut total_active_conwip: u64 = 0;
    let mut total_in_flight: u64 = 0;
    let mut total_awaiting_human_merge: u64 = 0;
    let mut total_escalated: u64 = 0;
    let mut repos_with_cap: u64 = 0;
    let mut cap_sum: u64 = 0;

    for (repo, mut acc) in by_repo {
        let mut in_flight_count = acc.in_flight_count;
        let awaiting_human_merge_count = acc.awaiting_human_merge_count;
        let escalated_count = acc.escalated_count;
        let mut active_conwip = in_flight_count.saturating_add(awaiting_human_merge_count);

        if active_conwip == 0 && acc.non_offline_active_issues > 0 {
            in_flight_count = acc.non_offline_active_issues;
            active_conwip = in_flight_count;
        }

        let (max_active_backlog_items, cap_conflict) = if !acc.live_cap_candidates.is_empty() {
            resolve_cap_candidates(&mut acc.live_cap_candidates, true)
        } else if let Some(offline) = offline_caps.get_mut(&repo)
            && !offline.is_empty()
        {
            resolve_cap_candidates(offline, false)
        } else {
            (None, false)
        };

        let over_capacity =
            max_active_backlog_items.is_some_and(|cap| active_conwip > u64::from(cap));

        total_active_conwip = total_active_conwip.saturating_add(active_conwip);
        total_in_flight = total_in_flight.saturating_add(in_flight_count);
        total_awaiting_human_merge =
            total_awaiting_human_merge.saturating_add(awaiting_human_merge_count);
        total_escalated = total_escalated.saturating_add(escalated_count);
        if let Some(cap) = max_active_backlog_items {
            repos_with_cap = repos_with_cap.saturating_add(1);
            cap_sum = cap_sum.saturating_add(u64::from(cap));
        }

        repos.push(RepoConwipCapacity {
            repo,
            active_conwip,
            in_flight_count,
            awaiting_human_merge_count,
            escalated_count,
            max_active_backlog_items,
            cap_conflict,
            over_capacity,
        });
    }

    let repos_total = repos.len() as u64;
    let max_active_backlog_items = if repos_total > 0 && repos_with_cap == repos_total {
        Some(cap_sum)
    } else {
        None
    };
    let over_capacity = max_active_backlog_items.is_some_and(|cap| total_active_conwip > cap);

    ConwipCapacitySummary {
        active_conwip: total_active_conwip,
        in_flight_count: total_in_flight,
        awaiting_human_merge_count: total_awaiting_human_merge,
        escalated_count: total_escalated,
        max_active_backlog_items,
        repos_with_cap,
        repos_total,
        over_capacity,
        repos,
    }
}

#[derive(Debug, Default)]
struct ResolvedPhases {
    lead_time_ms: Option<u64>,
    cycle_time_ms: Option<u64>,
    pre_claim_triage_wait_ms: u64,
    pre_claim_backlog_wait_ms: u64,
    active_agent_execution_ms: u64,
    remote_ci_wait_ms: u64,
    peer_review_queue_wait_ms: u64,
    human_wait_ms: u64,
    unattributed_gap_ms: u64,
    rework_ms: u64,
    rework_active_agent_execution_ms: u64,
    rework_remote_ci_wait_ms: u64,
    rework_peer_review_queue_wait_ms: u64,
}

pub(crate) async fn collect_all_issue_lifecycles<S: TelemetryStore + ?Sized>(
    store: &S,
    query: &IssuesQuery,
) -> Result<Vec<IssueLifecycleSummary>, TelemetryStoreError> {
    let mut all = Vec::new();
    crate::issues::for_each_issue_lifecycle(store, query, LIFECYCLE_PAGE_SIZE, |lc| all.push(lc))
        .await?;
    Ok(all)
}

/// Returns `true` when a merged issue carries post-claim runner telemetry.
///
/// `human_wait_ms` is intentionally excluded because `decompose_issue_timeline` derives it
/// from GitHub `needs-human` / `needs-clarification` labels even on unclaimed GitHub-only
/// issues (`cycle_time_ms == None`), which would otherwise inject `0ms` post-claim samples
/// into `phase_breakdown`.
fn has_post_claim_phase_telemetry(phases: &ResolvedPhases) -> bool {
    phases.cycle_time_ms.is_some()
        || phases.active_agent_execution_ms > 0
        || phases.remote_ci_wait_ms > 0
        || phases.peer_review_queue_wait_ms > 0
        || phases.unattributed_gap_ms > 0
        || phases.rework_ms > 0
}

/// The reporting window and author select merges, not individual executions. Read all
/// participants' completions, including earlier passes, up to each trace's own terminal time.
async fn execution_distributions<S: TelemetryStore + ?Sized>(
    store: &S,
    tracked: &[&IssueLifecycleSummary],
) -> Result<(DurationDistribution, DurationDistribution), TelemetryStoreError> {
    let mut traces = BTreeMap::new();
    for &lc in tracked {
        if !lc.issue_trace_id.trim().is_empty() {
            traces.insert(
                (lc.repo.as_str(), lc.issue_trace_id.as_str()),
                (lc, ExecutionDiagnostics::default()),
            );
        }
    }
    let Some(to) = traces
        .values()
        .map(|(lc, _)| lc.effective_recency_at())
        .max()
    else {
        return Ok(Default::default());
    };
    let filters: Vec<_> = traces
        .keys()
        .map(|&(repo, trace)| EventWorkItemFilter::IssueTrace {
            repo: repo.to_owned(),
            issue_trace_id: trace.to_owned(),
        })
        .collect();
    let completions = store
        .list_events_for_work_items(
            &[events::COPILOT_COMPLETED, events::COMMAND_COMPLETED],
            &filters,
            Some(to),
        )
        .await?;
    for stored in &completions {
        let event = &stored.record;
        if let Some(trace) = event.issue_trace_id.as_deref()
            && let Some((lc, totals)) = traces.get_mut(&(event.repo.as_str(), trace))
            && timestamp_in_range(
                Some(event.ts),
                lc.issue_created_at.or(lc.first_claimed_at),
                Some(lc.effective_recency_at()),
            )
        {
            totals.record_completion(event);
        }
    }
    let mut copilot = Vec::new();
    let mut checks = Vec::new();
    for (_, totals) in traces.into_values() {
        copilot.extend(totals.copilot_llm_ms);
        checks.extend(totals.local_checks_ms);
    }
    Ok((
        compute_duration_distribution(&copilot),
        compute_duration_distribution(&checks),
    ))
}

#[derive(Debug, Default)]
struct RunnerMergeIndex {
    keys: BTreeSet<MergedPrKey>,
    prs: BTreeSet<(String, u64)>,
    traces: BTreeSet<(String, String)>,
}

impl RunnerMergeIndex {
    fn record(&mut self, rec: &LogRecord, key: MergedPrKey) {
        self.keys.insert(key);
        if let Some(pr_number) = rec.pr_number {
            self.prs.insert((rec.repo.clone(), pr_number));
        }
        if let Some(trace) = rec
            .issue_trace_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.traces.insert((rec.repo.clone(), trace.to_string()));
        }
    }

    fn contains_lifecycle(&self, lc: &IssueLifecycleSummary, key: &MergedPrKey) -> bool {
        self.contains_work_item(&lc.repo, lc.pr_number, &lc.issue_trace_id, key)
    }

    fn contains_work_item(
        &self,
        repo: &str,
        pr_number: Option<u64>,
        issue_trace_id: &str,
        key: &MergedPrKey,
    ) -> bool {
        if self.keys.contains(key) {
            return true;
        }
        if pr_number.is_some_and(|pr| self.prs.contains(&(repo.to_string(), pr))) {
            return true;
        }
        let trace = issue_trace_id.trim();
        !trace.is_empty() && self.traces.contains(&(repo.to_string(), trace.to_string()))
    }
}

async fn resolve_pending_human_merges<S: TelemetryStore + ?Sized>(
    store: &S,
    candidates: &[(MergedPrKey, &IssueLifecycleSummary)],
    runner_merges: &mut RunnerMergeIndex,
    human_merged_keys: &mut BTreeSet<MergedPrKey>,
) -> Result<(), TelemetryStoreError> {
    let mut work_items: BTreeSet<EventWorkItemFilter> = BTreeSet::new();
    for (_, lc) in candidates {
        work_items.insert(EventWorkItemFilter::Issue {
            repo: lc.repo.clone(),
            issue_number: lc.issue_number,
        });
        if let Some(pr_number) = lc.pr_number {
            work_items.insert(EventWorkItemFilter::Pr {
                repo: lc.repo.clone(),
                pr_number,
            });
        }
        let trace = lc.issue_trace_id.trim();
        if !trace.is_empty() {
            work_items.insert(EventWorkItemFilter::IssueTrace {
                repo: lc.repo.clone(),
                issue_trace_id: trace.to_string(),
            });
        }
    }

    let work_items_vec: Vec<EventWorkItemFilter> = work_items.into_iter().collect();
    let extra_runner_merges = store
        .list_events_for_work_items(&[events::PR_MERGED], &work_items_vec, None)
        .await?;
    for stored in &extra_runner_merges {
        let rec = &stored.record;
        let key = MergedPrKey::from_event(rec);
        runner_merges.record(rec, key);
    }

    for (key, lc) in candidates {
        if !runner_merges.contains_lifecycle(lc, key) {
            human_merged_keys.insert(key.clone());
        }
    }

    Ok(())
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

fn normalize_filter(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

fn timestamp_in_range(
    ts: Option<DateTime<Utc>>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
) -> bool {
    let Some(ts) = ts else {
        return from.is_none() && to.is_none();
    };
    if let Some(start) = from
        && ts < start
    {
        return false;
    }
    if let Some(end) = to
        && ts > end
    {
        return false;
    }
    true
}

fn extract_ai_credits(fields: &serde_json::Map<String, Value>) -> f64 {
    fields
        .get("ai_credits")
        .or_else(|| fields.get("credits"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0)
}

fn extract_escalation_reason(fields: &serde_json::Map<String, Value>) -> String {
    fields
        .get("reason_code")
        .or_else(|| fields.get("reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

#[cfg(test)]
mod tests;
