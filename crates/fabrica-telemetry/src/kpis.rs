use crate::merges::{MergedPrKey, MergedPrs};
use chrono::{DateTime, Duration, Utc};
use fabrica_core::diagnostics::is_bot_login;
use fabrica_core::telemetry::{LogRecord, events};
use fabrica_core::telemetry_api::{
    ActiveWorkSummary, AgentFleetStateRecord, AgentRoleFilter, ConwipCapacitySummary,
    DEFAULT_THROUGHPUT_WINDOW_DAYS, DurationDistribution, EventWorkItemFilter,
    ExecutionDiagnostics, FleetAgentStatus, IssueLifecycleStatus, IssueLifecycleSummary,
    IssuesQuery, KpisSummaryResponse, PaginationQuery, PhaseBreakdownSummary, RepoConwipCapacity,
    TelemetryStore, TelemetryStoreError, ThroughputQuery, ThroughputSeriesResponse, TimeRangeQuery,
    TimelineDecompositionInput, build_throughput_series, compute_duration_distribution,
    compute_fleet_liveness, decompose_issue_timeline, default_throughput_bucket,
    validate_throughput_bucket_count,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const LIFECYCLE_PAGE_SIZE: usize = 500;

const KPI_EVENT_NAMES: &[&str] = &[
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
    let mut cursor: Option<String> = None;

    loop {
        let page = store
            .list_issue_lifecycles(
                query,
                &PaginationQuery {
                    limit: Some(LIFECYCLE_PAGE_SIZE),
                    cursor: cursor.clone(),
                },
            )
            .await?;
        all.extend(page.issues);
        match page.next_cursor {
            Some(next) if Some(&next) != cursor.as_ref() => cursor = Some(next),
            _ => break,
        }
    }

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
mod tests {
    use super::*;
    use crate::test_support::{InMemoryTelemetryStore, dt};
    use fabrica_core::config::LogLevel;
    use fabrica_core::stage::{Stage, StageId};
    use fabrica_core::telemetry::{
        CorrelationContext, HostProfile, LogRecord, RunnerState, compute_issue_trace_id,
        event_fields,
    };
    use fabrica_core::telemetry_api::{
        AgentFleetStateRecord, AgentIssueRole, IssueParticipantRecord,
    };
    use serde_json::{Map, json};

    #[allow(clippy::too_many_arguments)]
    fn make_event(
        event_id: &str,
        repo: &str,
        agent: &str,
        event: &str,
        issue_number: Option<u64>,
        pr_number: Option<u64>,
        ts: DateTime<Utc>,
        fields: Map<String, Value>,
    ) -> LogRecord {
        let corr = CorrelationContext {
            agent: agent.to_string(),
            repo: repo.to_string(),
            run_id: format!("run-{agent}"),
            issue_number,
            pr_number,
            ..Default::default()
        };
        let mut rec = LogRecord::new(LogLevel::Info, event, &corr, ts, fields);
        rec.event_id = event_id.to_string();
        rec
    }

    #[allow(clippy::too_many_arguments)]
    fn make_merged_lifecycle(
        repo: &str,
        issue_number: u64,
        owner_agent: &str,
        merged_at: DateTime<Utc>,
        handoff_at: Option<DateTime<Utc>>,
        lead_time_ms: u64,
        cycle_time_ms: u64,
        rework_ms: u64,
    ) -> IssueLifecycleSummary {
        let triage = lead_time_ms / 10;
        let backlog = lead_time_ms - cycle_time_ms - triage;
        let active = cycle_time_ms / 2;
        let ci = cycle_time_ms / 5;
        let review = cycle_time_ms / 10;
        let human = if handoff_at.is_some() {
            cycle_time_ms / 10
        } else {
            0
        };
        let unattributed = cycle_time_ms - active - ci - review - human;

        IssueLifecycleSummary {
            repo: repo.to_string(),
            issue_number,
            issue_trace_id: compute_issue_trace_id(repo, issue_number),
            status: IssueLifecycleStatus::Merged,
            owner_agent: Some(owner_agent.to_string()),
            pr_number: Some(issue_number + 100),
            issue_created_at: Some(
                merged_at - chrono::Duration::milliseconds(lead_time_ms.cast_signed()),
            ),
            triage_completed_at: None,
            first_claimed_at: Some(
                merged_at - chrono::Duration::milliseconds(cycle_time_ms.cast_signed()),
            ),
            pr_opened_at: None,
            handoff_at,
            merged_at: Some(merged_at),
            closed_at: Some(merged_at),
            merged_by: Some(if handoff_at.is_some() {
                "maintainer-alice".to_string()
            } else {
                owner_agent.to_string()
            }),
            lead_time_ms: Some(lead_time_ms),
            cycle_time_ms: Some(cycle_time_ms),
            pre_claim_triage_wait_ms: triage,
            pre_claim_backlog_wait_ms: backlog,
            active_agent_execution_ms: active,
            remote_ci_wait_ms: ci,
            peer_review_queue_wait_ms: review,
            human_wait_ms: human,
            unattributed_gap_ms: unattributed,
            rework_ms,
            rework_active_agent_execution_ms: rework_ms.min(active),
            rework_remote_ci_wait_ms: rework_ms.saturating_sub(active).min(ci),
            rework_peer_review_queue_wait_ms: rework_ms
                .saturating_sub(active.saturating_add(ci))
                .min(review),
            workflow: fabrica_core::telemetry::WorkflowId::default(),
            has_runner_telemetry: false,
            pre_claim_human_wait_ms: 0,
            first_pass_ms: 0,
            backward_loop_ms: 0,
            intra_phase_loop_ms: 0,
            backward_loop_cycles: 0,
            intra_phase_loop_cycles: 0,
            loop_breakdown: Vec::new(),
            rework_rounds: u32::from(rework_ms > 0),
            review_rounds: 1,
            escalation_count: 0,
            total_ai_credits: 0.0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            updated_at: merged_at,
        }
    }

    #[tokio::test]
    async fn empty_window_returns_zeroed_kpis_and_none_per_merge_ratios() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = KpisQueryService::new(store);

        let summary = service
            .get_kpis_summary(&TimeRangeQuery::default(), dt("2026-12-12T12:00:00Z"))
            .await
            .unwrap();

        assert_eq!(summary.merged_prs, 0);
        assert_eq!(summary.human_merged_prs, 0);
        assert_eq!(summary.lead_time_ms.count, 0);
        assert!(summary.lead_time_ms.p50_ms.is_none());
        assert_eq!(summary.cycle_time_ms.count, 0);
        assert_eq!(summary.phase_breakdown.rework_ms.count, 0);
        assert!(summary.escalations_by_reason.is_empty());
        assert!((summary.total_ai_credits - 0.0).abs() < f64::EPSILON);
        assert!(summary.credits_per_merge.is_none());
        assert!(summary.tokens_per_merge.is_none());
        assert_eq!(summary.active_conwip, 0);
        assert_eq!(summary.backlog_row_malformed_count, 0);
        assert_eq!(summary.backlog_prerequisite_anomaly_count, 0);
    }

    #[tokio::test]
    async fn rejects_inverted_time_range() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = KpisQueryService::new(store);

        let err = service
            .get_kpis_summary(
                &TimeRangeQuery {
                    from: Some(dt("2026-12-12T12:00:00Z")),
                    to: Some(dt("2026-12-11T12:00:00Z")),
                    ..Default::default()
                },
                dt("2026-12-12T12:00:00Z"),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, TelemetryStoreError::Validation(_)));
    }

    #[tokio::test]
    async fn aggregates_single_repo_all_repo_and_per_agent_kpis_with_orthogonal_rework() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-12T12:00:00Z");

        // Repo A, Issue #10: autonomous merge by alejandro, no rework
        let lc1 = make_merged_lifecycle(
            "octo/alpha",
            10,
            "octo-agent-alejandro[bot]",
            dt("2026-12-12T10:00:00Z"),
            None,
            100_000,
            60_000,
            0,
        );
        // Repo B, Issue #20: human-merged handoff by beatriz, with orthogonal rework
        let lc2 = make_merged_lifecycle(
            "octo/beta",
            20,
            "octo-agent-beatriz[bot]",
            dt("2026-12-12T11:00:00Z"),
            Some(dt("2026-12-12T10:50:00Z")),
            200_000,
            120_000,
            35_000,
        );
        // Repo A, Issue #11: currently active (counts toward CONWIP)
        let mut lc_active = make_merged_lifecycle(
            "octo/alpha",
            11,
            "octo-agent-alejandro[bot]",
            dt("2026-12-12T11:30:00Z"),
            None,
            0,
            0,
            0,
        );
        lc_active.status = IssueLifecycleStatus::AwaitingReview;
        lc_active.merged_at = None;
        lc_active.closed_at = None;

        store.upsert_issue_lifecycle(&lc1).await.unwrap();
        store.upsert_issue_lifecycle(&lc2).await.unwrap();
        store.upsert_issue_lifecycle(&lc_active).await.unwrap();

        // Beatriz reviewed Issue #10 in octo/alpha — must NOT inflate beatriz's merged_prs.
        store
            .upsert_issue_participants(&[IssueParticipantRecord {
                repo: "octo/alpha".to_string(),
                issue_number: 10,
                issue_trace_id: lc1.issue_trace_id.clone(),
                agent: "octo-agent-beatriz[bot]".to_string(),
                role: AgentIssueRole::Reviewer,
                first_seen_at: dt("2026-12-12T09:50:00Z"),
                last_seen_at: dt("2026-12-12T09:55:00Z"),
            }])
            .await
            .unwrap();

        let mut c1 = Map::new();
        c1.insert("ai_credits".to_string(), json!(4.0));
        c1.insert("input_tokens".to_string(), json!(8_000));
        c1.insert("output_tokens".to_string(), json!(2_000));

        let mut c2 = Map::new();
        c2.insert("ai_credits".to_string(), json!(6.0));
        c2.insert("input_tokens".to_string(), json!(15_000));
        c2.insert("output_tokens".to_string(), json!(5_000));

        let mut esc1 = Map::new();
        esc1.insert("reason_code".to_string(), json!("ci_retry_exhausted"));

        let mut esc2 = Map::new();
        esc2.insert("reason_code".to_string(), json!("ci_retry_exhausted"));

        let mut esc3 = Map::new();
        esc3.insert("reason".to_string(), json!("too_complex"));

        store
            .ingest_events(&[
                make_event(
                    "ev-c1",
                    "octo/alpha",
                    "octo-agent-alejandro[bot]",
                    events::COPILOT_COMPLETED,
                    Some(10),
                    Some(110),
                    dt("2026-12-12T09:40:00Z"),
                    c1,
                ),
                make_event(
                    "ev-c2",
                    "octo/beta",
                    "octo-agent-beatriz[bot]",
                    events::COPILOT_COMPLETED,
                    Some(20),
                    Some(120),
                    dt("2026-12-12T10:40:00Z"),
                    c2,
                ),
                make_event(
                    "ev-m1",
                    "octo/alpha",
                    "octo-agent-alejandro[bot]",
                    events::PR_MERGED,
                    Some(10),
                    Some(110),
                    dt("2026-12-12T10:00:00Z"),
                    Map::new(),
                ),
                make_event(
                    "ev-m2-rec",
                    "octo/beta",
                    "fabrica-reconciler",
                    events::PR_MERGED_RECONCILED,
                    Some(20),
                    Some(120),
                    dt("2026-12-12T11:00:00Z"),
                    Map::new(),
                ),
                make_event(
                    "ev-e1",
                    "octo/alpha",
                    "octo-agent-alejandro[bot]",
                    events::ESCALATION_TRIGGERED,
                    Some(11),
                    None,
                    dt("2026-12-12T11:10:00Z"),
                    esc1,
                ),
                make_event(
                    "ev-e2",
                    "octo/beta",
                    "octo-agent-beatriz[bot]",
                    events::ESCALATION_TRIGGERED,
                    Some(21),
                    None,
                    dt("2026-12-12T11:15:00Z"),
                    esc2,
                ),
                make_event(
                    "ev-e3",
                    "octo/beta",
                    "octo-agent-beatriz[bot]",
                    events::ESCALATION_TRIGGERED,
                    Some(22),
                    None,
                    dt("2026-12-12T11:20:00Z"),
                    esc3,
                ),
                make_event(
                    "ev-mal",
                    "octo/alpha",
                    "octo-agent-alejandro[bot]",
                    events::BACKLOG_ROW_MALFORMED,
                    None,
                    None,
                    dt("2026-12-12T11:25:00Z"),
                    Map::new(),
                ),
                make_event(
                    "ev-anom",
                    "octo/beta",
                    "octo-agent-beatriz[bot]",
                    events::BACKLOG_PREREQUISITE_ANOMALY,
                    Some(23),
                    None,
                    dt("2026-12-12T11:26:00Z"),
                    Map::new(),
                ),
            ])
            .await
            .unwrap();

        let service = KpisQueryService::new(store);

        // 1. All-repo aggregation
        let all = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();
        assert_eq!(all.merged_prs, 2);
        assert_eq!(all.human_merged_prs, 1);
        assert_eq!(all.lead_time_ms.count, 2);
        assert_eq!(all.lead_time_ms.mean_ms, Some(150_000.0));
        assert_eq!(all.cycle_time_ms.count, 2);
        assert_eq!(all.cycle_time_ms.mean_ms, Some(90_000.0));
        // Orthogonal rework_ms: [0, 35_000] -> mean 17_500; 7 buckets still sum cleanly to lead_time_ms
        assert_eq!(all.phase_breakdown.rework_ms.count, 2);
        assert_eq!(all.phase_breakdown.rework_ms.mean_ms, Some(17_500.0));
        let seven_bucket_mean_sum = all
            .phase_breakdown
            .pre_claim_triage_wait_ms
            .mean_ms
            .unwrap()
            + all
                .phase_breakdown
                .pre_claim_backlog_wait_ms
                .mean_ms
                .unwrap()
            + all
                .phase_breakdown
                .active_agent_execution_ms
                .mean_ms
                .unwrap()
            + all.phase_breakdown.remote_ci_wait_ms.mean_ms.unwrap()
            + all
                .phase_breakdown
                .peer_review_queue_wait_ms
                .mean_ms
                .unwrap()
            + all.phase_breakdown.human_wait_ms.mean_ms.unwrap()
            + all.phase_breakdown.unattributed_gap_ms.mean_ms.unwrap();
        assert!((seven_bucket_mean_sum - all.lead_time_ms.mean_ms.unwrap()).abs() < 1e-6);

        assert_eq!(
            all.escalations_by_reason.get("ci_retry_exhausted"),
            Some(&2)
        );
        assert_eq!(all.escalations_by_reason.get("too_complex"), Some(&1));
        assert!((all.total_ai_credits - 10.0).abs() < 1e-9);
        assert!((all.credits_per_merge.unwrap() - 5.0).abs() < 1e-9);
        assert!((all.tokens_per_merge.unwrap() - 15_000.0).abs() < 1e-9);
        assert_eq!(all.active_conwip, 1);
        assert_eq!(all.backlog_row_malformed_count, 1);
        assert_eq!(all.backlog_prerequisite_anomaly_count, 1);

        // 2. Single-repo slice (octo/alpha)
        let alpha = service
            .get_kpis_summary(
                &TimeRangeQuery {
                    repo: Some("octo/alpha".to_string()),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(alpha.merged_prs, 1);
        assert_eq!(alpha.human_merged_prs, 0);
        assert_eq!(alpha.lead_time_ms.p50_ms, Some(100_000.0));
        assert_eq!(alpha.active_conwip, 1);
        assert_eq!(alpha.backlog_row_malformed_count, 1);
        assert_eq!(alpha.backlog_prerequisite_anomaly_count, 0);
        assert!((alpha.credits_per_merge.unwrap() - 4.0).abs() < 1e-9);

        // 3. Per-agent slice (beatriz) — only authored issue #20, not reviewed issue #10
        let beatriz = service
            .get_kpis_summary(
                &TimeRangeQuery {
                    agent: Some("octo-agent-beatriz[bot]".to_string()),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(beatriz.merged_prs, 1);
        assert_eq!(beatriz.human_merged_prs, 1);
        assert_eq!(beatriz.lead_time_ms.p50_ms, Some(200_000.0));
        assert_eq!(beatriz.phase_breakdown.rework_ms.p50_ms, Some(35_000.0));
        assert_eq!(beatriz.active_conwip, 0);
        assert!((beatriz.total_ai_credits - 6.0).abs() < 1e-9);
        assert!((beatriz.credits_per_merge.unwrap() - 6.0).abs() < 1e-9);
        assert!((beatriz.tokens_per_merge.unwrap() - 20_000.0).abs() < 1e-9);
        assert_eq!(
            beatriz.escalations_by_reason.get("ci_retry_exhausted"),
            Some(&1)
        );
        assert_eq!(beatriz.escalations_by_reason.get("too_complex"), Some(&1));
    }

    #[tokio::test]
    async fn decomposes_unmaterialized_lifecycle_and_falls_back_to_fleet_conwip() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-12T12:00:00Z");

        let trace_id = compute_issue_trace_id("octo/demo", 77);
        // Lifecycle has timestamps but no pre-computed lead_time_ms / phase buckets yet.
        store
            .upsert_issue_lifecycle(&IssueLifecycleSummary {
                repo: "octo/demo".to_string(),
                issue_number: 77,
                issue_trace_id: trace_id.clone(),
                status: IssueLifecycleStatus::Merged,
                owner_agent: Some("octo-agent-alejandro[bot]".to_string()),
                pr_number: Some(177),
                issue_created_at: Some(dt("2026-12-12T10:00:00Z")),
                triage_completed_at: None,
                first_claimed_at: Some(dt("2026-12-12T10:10:00Z")),
                pr_opened_at: None,
                handoff_at: None,
                merged_at: Some(dt("2026-12-12T10:30:00Z")),
                closed_at: Some(dt("2026-12-12T10:30:00Z")),
                merged_by: Some("octo-agent-alejandro[bot]".to_string()),
                lead_time_ms: None,
                cycle_time_ms: None,
                pre_claim_triage_wait_ms: 0,
                pre_claim_backlog_wait_ms: 0,
                active_agent_execution_ms: 0,
                remote_ci_wait_ms: 0,
                peer_review_queue_wait_ms: 0,
                human_wait_ms: 0,
                unattributed_gap_ms: 0,
                rework_ms: 0,
                rework_active_agent_execution_ms: 0,
                rework_remote_ci_wait_ms: 0,
                rework_peer_review_queue_wait_ms: 0,
                workflow: fabrica_core::telemetry::WorkflowId::default(),
                has_runner_telemetry: false,
                pre_claim_human_wait_ms: 0,
                first_pass_ms: 0,
                backward_loop_ms: 0,
                intra_phase_loop_ms: 0,
                backward_loop_cycles: 0,
                intra_phase_loop_cycles: 0,
                loop_breakdown: Vec::new(),
                rework_rounds: 0,
                review_rounds: 0,
                escalation_count: 0,
                total_ai_credits: 0.0,
                total_input_tokens: 0,
                total_output_tokens: 0,
                updated_at: dt("2026-12-12T10:30:00Z"),
            })
            .await
            .unwrap();

        let mut copilot_fields = Map::new();
        copilot_fields.insert(event_fields::DURATION_MS.to_string(), json!(300_000));
        let mut ev_claim = make_event(
            "ev-77-claim",
            "octo/demo",
            "octo-agent-alejandro[bot]",
            events::WORK_CLAIMED,
            Some(77),
            None,
            dt("2026-12-12T10:10:00Z"),
            Map::new(),
        );
        ev_claim.stage = Some(StageId::from(Stage::Implementation));
        let mut ev_exec = make_event(
            "ev-77-exec",
            "octo/demo",
            "octo-agent-alejandro[bot]",
            events::COPILOT_COMPLETED,
            Some(77),
            Some(177),
            dt("2026-12-12T10:20:00Z"),
            copilot_fields,
        );
        ev_exec.stage = Some(StageId::from(Stage::Implementation));
        store.ingest_events(&[ev_claim, ev_exec]).await.unwrap();

        // Active fleet state with 2 active issues (no active issue_lifecycles rows)
        store
            .upsert_fleet_state(&AgentFleetStateRecord {
                repo: "octo/demo".to_string(),
                agent: "octo-agent-alejandro[bot]".to_string(),
                run_id: "run-live".to_string(),
                runner_version: "0.1.0".to_string(),
                host_profile: HostProfile {
                    os: "linux".to_string(),
                    arch: "x86_64".to_string(),
                    cpu_count: 4,
                    containerized: true,
                },
                reported_state: RunnerState::Active,
                workflow: fabrica_core::telemetry::WorkflowId::default(),
                stage: Some(StageId::from(Stage::Implementation)),
                stage_started_at: Some(dt("2026-12-12T11:59:00Z")),
                issue_number: Some(78),
                issue_trace_id: None,
                pr_number: None,
                model: None,
                active_issue_count: 2,
                polling_interval_seconds: 30,
                heartbeat_interval_seconds: 30,
                max_active_backlog_items: Some(3),
                last_error: None,
                last_seen_at: dt("2026-12-12T11:59:50Z"),
                stopped_at: None,
            })
            .await
            .unwrap();

        let service = KpisQueryService::new(store);
        let summary = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();

        assert_eq!(summary.merged_prs, 1);
        assert_eq!(summary.lead_time_ms.p50_ms, Some(1_800_000.0));
        assert_eq!(summary.cycle_time_ms.p50_ms, Some(1_200_000.0));
        assert_eq!(
            summary.phase_breakdown.pre_claim_backlog_wait_ms.p50_ms,
            Some(600_000.0)
        );
        assert_eq!(
            summary.phase_breakdown.active_agent_execution_ms.p50_ms,
            Some(300_000.0)
        );
        assert_eq!(summary.active_conwip, 2);
    }

    fn make_untracked_merged_lifecycle(
        repo: &str,
        issue_number: u64,
        merged_at: DateTime<Utc>,
        lead_time_ms: u64,
        merged_by: Option<&str>,
    ) -> IssueLifecycleSummary {
        IssueLifecycleSummary {
            repo: repo.to_string(),
            issue_number,
            issue_trace_id: compute_issue_trace_id(repo, issue_number),
            status: IssueLifecycleStatus::Merged,
            owner_agent: None,
            pr_number: Some(issue_number + 100),
            issue_created_at: Some(
                merged_at - chrono::Duration::milliseconds(lead_time_ms.cast_signed()),
            ),
            triage_completed_at: None,
            first_claimed_at: None,
            pr_opened_at: None,
            handoff_at: None,
            merged_at: Some(merged_at),
            closed_at: Some(merged_at),
            merged_by: merged_by.map(ToString::to_string),
            lead_time_ms: Some(lead_time_ms),
            cycle_time_ms: None,
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: lead_time_ms,
            active_agent_execution_ms: 0,
            remote_ci_wait_ms: 0,
            peer_review_queue_wait_ms: 0,
            human_wait_ms: 0,
            unattributed_gap_ms: 0,
            rework_ms: 0,
            rework_active_agent_execution_ms: 0,
            rework_remote_ci_wait_ms: 0,
            rework_peer_review_queue_wait_ms: 0,
            workflow: fabrica_core::telemetry::WorkflowId::default(),
            has_runner_telemetry: false,
            pre_claim_human_wait_ms: 0,
            first_pass_ms: 0,
            backward_loop_ms: 0,
            intra_phase_loop_ms: 0,
            backward_loop_cycles: 0,
            intra_phase_loop_cycles: 0,
            loop_breakdown: Vec::new(),
            rework_rounds: 0,
            review_rounds: 0,
            escalation_count: 0,
            total_ai_credits: 0.0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            updated_at: merged_at,
        }
    }

    #[tokio::test]
    async fn excludes_untracked_pre_telemetry_merges_from_phase_breakdown_without_zero_dilution() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-12T12:00:00Z");

        // 4 pre-telemetry merged issues (no runner claim, cycle_time_ms = None, 0 post-claim phases)
        for issue_num in 1..=4 {
            let untracked = make_untracked_merged_lifecycle(
                "octo/alpha",
                issue_num,
                dt("2026-12-12T09:00:00Z"),
                10_000_000,
                Some("maintainer-tim"),
            );
            store.upsert_issue_lifecycle(&untracked).await.unwrap();
        }

        // 3 tracked merged issues with real post-claim execution and human wait
        let tracked_specs = [
            (10, 600_000_u64, 300_000_u64, 60_000_u64),
            (11, 900_000_u64, 600_000_u64, 0_u64),
            (12, 1_200_000_u64, 900_000_u64, 120_000_u64),
        ];
        for (issue_num, lead_ms, cycle_ms, rework_ms) in tracked_specs {
            let tracked = make_merged_lifecycle(
                "octo/alpha",
                issue_num,
                "octo-agent-alejandro[bot]",
                dt("2026-12-12T10:00:00Z"),
                Some(dt("2026-12-12T09:50:00Z")),
                lead_ms,
                cycle_ms,
                rework_ms,
            );
            store.upsert_issue_lifecycle(&tracked).await.unwrap();
        }

        let service = KpisQueryService::new(store);
        let summary = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();

        // Throughput and lead time still reflect all 7 merged issues.
        assert_eq!(summary.merged_prs, 7);
        assert_eq!(summary.lead_time_ms.count, 7);
        assert_eq!(summary.cycle_time_ms.count, 3);

        // Phase breakdown samples ONLY the 3 tracked issues — zero-dilution eliminated.
        let pb = &summary.phase_breakdown;
        assert_eq!(pb.pre_claim_triage_wait_ms.count, 3);
        assert_eq!(pb.pre_claim_backlog_wait_ms.count, 3);
        assert_eq!(pb.active_agent_execution_ms.count, 3);
        assert_eq!(pb.remote_ci_wait_ms.count, 3);
        assert_eq!(pb.peer_review_queue_wait_ms.count, 3);
        assert_eq!(pb.human_wait_ms.count, 3);
        assert_eq!(pb.unattributed_gap_ms.count, 3);
        assert_eq!(pb.rework_ms.count, 3);

        // Active execution for the 3 tracked issues is [150_000, 300_000, 450_000]
        assert_eq!(pb.active_agent_execution_ms.mean_ms, Some(300_000.0));
        assert_eq!(pb.active_agent_execution_ms.p50_ms, Some(300_000.0));
        // Human wait for the 3 tracked issues is [30_000, 60_000, 90_000]
        assert_eq!(pb.human_wait_ms.mean_ms, Some(60_000.0));
        assert_eq!(pb.human_wait_ms.p50_ms, Some(60_000.0));
        // Rework for the 3 tracked issues is [0, 60_000, 120_000]
        assert_eq!(pb.rework_ms.mean_ms, Some(60_000.0));
        assert_eq!(pb.rework_ms.p50_ms, Some(60_000.0));

        // 7-bucket additive invariant holds over the sampled 3-issue cohort
        // (tracked lead times: [600_000, 900_000, 1_200_000] -> cohort mean = 900_000).
        let seven_bucket_mean_sum = pb.pre_claim_triage_wait_ms.mean_ms.unwrap()
            + pb.pre_claim_backlog_wait_ms.mean_ms.unwrap()
            + pb.active_agent_execution_ms.mean_ms.unwrap()
            + pb.remote_ci_wait_ms.mean_ms.unwrap()
            + pb.peer_review_queue_wait_ms.mean_ms.unwrap()
            + pb.human_wait_ms.mean_ms.unwrap()
            + pb.unattributed_gap_ms.mean_ms.unwrap();
        assert!((seven_bucket_mean_sum - 900_000.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn returns_empty_phase_breakdown_when_all_merges_lack_post_claim_telemetry() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-12T12:00:00Z");

        for issue_num in 1..=2 {
            store
                .upsert_issue_lifecycle(&make_untracked_merged_lifecycle(
                    "octo/alpha",
                    issue_num,
                    dt("2026-12-12T09:00:00Z"),
                    3_600_000,
                    Some("maintainer-tim"),
                ))
                .await
                .unwrap();
        }

        let service = KpisQueryService::new(store);
        let summary = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();

        assert_eq!(summary.merged_prs, 2);
        assert_eq!(summary.lead_time_ms.count, 2);
        assert_eq!(summary.cycle_time_ms.count, 0);
        assert_eq!(summary.phase_breakdown.pre_claim_backlog_wait_ms.count, 0);
        assert_eq!(summary.phase_breakdown.active_agent_execution_ms.count, 0);
        assert!(
            summary
                .phase_breakdown
                .active_agent_execution_ms
                .mean_ms
                .is_none()
        );
        assert!(
            summary
                .phase_breakdown
                .active_agent_execution_ms
                .p50_ms
                .is_none()
        );
        assert_eq!(summary.phase_breakdown.rework_ms.count, 0);
    }

    #[tokio::test]
    async fn excludes_unclaimed_github_only_merges_with_human_wait_labels_from_phase_breakdown() {
        use fabrica_core::telemetry_api::StoredGitHubTimelineEvent;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-12T12:00:00Z");

        // #1: Materialized unclaimed GitHub-only merge carrying `needs-human` human_wait_ms > 0
        // (cycle_time_ms = None, active/ci/review/gap/rework = 0).
        let mut lc_unclaimed_materialized = make_untracked_merged_lifecycle(
            "octo/alpha",
            1,
            dt("2026-12-12T09:00:00Z"),
            10_000_000,
            Some("maintainer-tim"),
        );
        lc_unclaimed_materialized.pre_claim_backlog_wait_ms = 6_400_000;
        lc_unclaimed_materialized.human_wait_ms = 3_600_000;
        store
            .upsert_issue_lifecycle(&lc_unclaimed_materialized)
            .await
            .unwrap();

        // #2: Unmaterialized unclaimed GitHub-only merge whose raw GitHub timeline carries
        // `needs-clarification` label intervals resolved via `decompose_issue_timeline`.
        let lc_unclaimed_raw = IssueLifecycleSummary {
            repo: "octo/alpha".to_string(),
            issue_number: 2,
            issue_trace_id: compute_issue_trace_id("octo/alpha", 2),
            status: IssueLifecycleStatus::Merged,
            owner_agent: None,
            pr_number: Some(102),
            issue_created_at: Some(dt("2026-12-12T07:00:00Z")),
            triage_completed_at: None,
            first_claimed_at: None,
            pr_opened_at: None,
            handoff_at: None,
            merged_at: Some(dt("2026-12-12T09:00:00Z")),
            closed_at: Some(dt("2026-12-12T09:00:00Z")),
            merged_by: Some("maintainer-tim".to_string()),
            lead_time_ms: None,
            cycle_time_ms: None,
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: 0,
            active_agent_execution_ms: 0,
            remote_ci_wait_ms: 0,
            peer_review_queue_wait_ms: 0,
            human_wait_ms: 0,
            unattributed_gap_ms: 0,
            rework_ms: 0,
            rework_active_agent_execution_ms: 0,
            rework_remote_ci_wait_ms: 0,
            rework_peer_review_queue_wait_ms: 0,
            workflow: fabrica_core::telemetry::WorkflowId::default(),
            has_runner_telemetry: false,
            pre_claim_human_wait_ms: 0,
            first_pass_ms: 0,
            backward_loop_ms: 0,
            intra_phase_loop_ms: 0,
            backward_loop_cycles: 0,
            intra_phase_loop_cycles: 0,
            loop_breakdown: Vec::new(),
            rework_rounds: 0,
            review_rounds: 0,
            escalation_count: 0,
            total_ai_credits: 0.0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            updated_at: dt("2026-12-12T09:00:00Z"),
        };
        store
            .upsert_issue_lifecycle(&lc_unclaimed_raw)
            .await
            .unwrap();
        store
            .upsert_github_timeline_events(&[
                StoredGitHubTimelineEvent {
                    repo: "octo/alpha".to_string(),
                    entity_type: "issue".to_string(),
                    entity_number: 2,
                    github_event_id: "gh-2-labeled".to_string(),
                    event_type: "labeled".to_string(),
                    actor: Some("maintainer-tim".to_string()),
                    label_name: Some("needs-clarification".to_string()),
                    pr_number: None,
                    merge_commit_sha: None,
                    state_reason: None,
                    occurred_at: dt("2026-12-12T07:30:00Z"),
                },
                StoredGitHubTimelineEvent {
                    repo: "octo/alpha".to_string(),
                    entity_type: "issue".to_string(),
                    entity_number: 2,
                    github_event_id: "gh-2-unlabeled".to_string(),
                    event_type: "unlabeled".to_string(),
                    actor: Some("maintainer-tim".to_string()),
                    label_name: Some("needs-clarification".to_string()),
                    pr_number: None,
                    merge_commit_sha: None,
                    state_reason: None,
                    occurred_at: dt("2026-12-12T08:30:00Z"),
                },
            ])
            .await
            .unwrap();

        // #10 & #11: Tracked agent-claimed merged issues with post-claim telemetry.
        let tracked_10 = make_merged_lifecycle(
            "octo/alpha",
            10,
            "octo-agent-alejandro[bot]",
            dt("2026-12-12T10:00:00Z"),
            Some(dt("2026-12-12T09:50:00Z")),
            600_000,
            300_000,
            60_000,
        );
        let tracked_11 = make_merged_lifecycle(
            "octo/alpha",
            11,
            "octo-agent-beatriz[bot]",
            dt("2026-12-12T10:30:00Z"),
            Some(dt("2026-12-12T10:20:00Z")),
            1_200_000,
            900_000,
            120_000,
        );
        store.upsert_issue_lifecycle(&tracked_10).await.unwrap();
        store.upsert_issue_lifecycle(&tracked_11).await.unwrap();

        let service = KpisQueryService::new(store);
        let summary = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();

        // Throughput and lead time still include all 4 merged issues; cycle time has only the 2 claimed issues.
        assert_eq!(summary.merged_prs, 4);
        assert_eq!(summary.lead_time_ms.count, 4);
        assert_eq!(summary.cycle_time_ms.count, 2);

        // Phase breakdown must sample ONLY the 2 claimed issues across all 14 distributions.
        let pb = &summary.phase_breakdown;
        for dist in [
            &pb.pre_claim_triage_wait_ms,
            &pb.pre_claim_backlog_wait_ms,
            &pb.active_agent_execution_ms,
            &pb.remote_ci_wait_ms,
            &pb.peer_review_queue_wait_ms,
            &pb.human_wait_ms,
            &pb.unattributed_gap_ms,
            &pb.rework_ms,
            &pb.first_pass_active_agent_execution_ms,
            &pb.first_pass_remote_ci_wait_ms,
            &pb.first_pass_peer_review_queue_wait_ms,
            &pb.rework_active_agent_execution_ms,
            &pb.rework_remote_ci_wait_ms,
            &pb.rework_peer_review_queue_wait_ms,
        ] {
            assert_eq!(dist.count, 2);
        }

        // Active execution for #10/#11 is [150_000, 450_000] -> mean 300_000 (not diluted by 0ms).
        assert_eq!(pb.active_agent_execution_ms.mean_ms, Some(300_000.0));
        // Human wait for #10/#11 is [30_000, 90_000] -> mean 60_000 (not skewed by unclaimed labels).
        assert_eq!(pb.human_wait_ms.mean_ms, Some(60_000.0));
        // 7-bucket additive invariant holds over the sampled 2-issue cohort
        // (tracked lead times: [600_000, 1_200_000] -> cohort mean = 900_000).
        let seven_bucket_mean_sum = pb.pre_claim_triage_wait_ms.mean_ms.unwrap()
            + pb.pre_claim_backlog_wait_ms.mean_ms.unwrap()
            + pb.active_agent_execution_ms.mean_ms.unwrap()
            + pb.remote_ci_wait_ms.mean_ms.unwrap()
            + pb.peer_review_queue_wait_ms.mean_ms.unwrap()
            + pb.human_wait_ms.mean_ms.unwrap()
            + pb.unattributed_gap_ms.mean_ms.unwrap();
        assert!((seven_bucket_mean_sum - 900_000.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn pr_only_reconciled_merges_preserve_distinct_issue_and_event_keys() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-12T12:00:00Z");
        let reconciled = |id, issue, pr| {
            make_event(
                id,
                "octo/alpha",
                "reconciler",
                events::PR_MERGED_RECONCILED,
                issue,
                pr,
                now,
                Map::new(),
            )
        };
        store
            .ingest_events(&[
                reconciled("pr-only", None, Some(101)),
                reconciled("issue-1", Some(1), Some(101)),
                reconciled("issue-2", Some(2), Some(101)),
                reconciled("unmatched", None, Some(102)),
                reconciled("event-only", None, None),
                // Only the runner event connects these two human merge records.
                reconciled("pr-103", None, Some(103)),
                reconciled("issue-3", Some(3), None),
                make_event(
                    "runner-3",
                    "octo/alpha",
                    "author[bot]",
                    events::PR_MERGED,
                    Some(3),
                    Some(103),
                    now,
                    Map::new(),
                ),
            ])
            .await
            .unwrap();
        let summary = KpisQueryService::new(store)
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();
        assert_eq!(summary.merged_prs, 5);
        assert_eq!(summary.human_merged_prs, 5);
    }

    #[tokio::test]
    async fn counts_human_merged_prs_from_non_bot_merged_by_and_deduplicates() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-12T12:00:00Z");

        // #22: no handoff_at, no PR_MERGED_RECONCILED, but authoritative merged_by is human
        let mut lc_human_no_handoff = make_merged_lifecycle(
            "octo/alpha",
            22,
            "octo-agent-alejandro[bot]",
            dt("2026-12-12T10:00:00Z"),
            None,
            100_000,
            60_000,
            0,
        );
        lc_human_no_handoff.merged_by = Some("maintainer-tim".to_string());

        // #23: both handoff_at + human merged_by + PR_MERGED_RECONCILED -> deduplicated to 1
        let lc_human_with_handoff = make_merged_lifecycle(
            "octo/alpha",
            23,
            "octo-agent-beatriz[bot]",
            dt("2026-12-12T10:10:00Z"),
            Some(dt("2026-12-12T10:05:00Z")),
            100_000,
            60_000,
            0,
        );

        // #24: autonomous bot merge (lowercase [bot]) -> NOT human-merged
        let lc_bot_lower = make_merged_lifecycle(
            "octo/alpha",
            24,
            "octo-agent-alejandro[bot]",
            dt("2026-12-12T10:20:00Z"),
            None,
            100_000,
            60_000,
            0,
        );

        // #25: autonomous bot merge (uppercase [BOT]) -> NOT human-merged
        let mut lc_bot_upper = make_merged_lifecycle(
            "octo/alpha",
            25,
            "octo-agent-beatriz[bot]",
            dt("2026-12-12T10:30:00Z"),
            None,
            100_000,
            60_000,
            0,
        );
        lc_bot_upper.merged_by = Some("Octo-Agent-Beatriz[BOT]".to_string());

        // #26: blank merged_by and no handoff_at -> NOT human-merged
        let mut lc_blank_merger = make_merged_lifecycle(
            "octo/alpha",
            26,
            "octo-agent-alejandro[bot]",
            dt("2026-12-12T10:40:00Z"),
            None,
            100_000,
            60_000,
            0,
        );
        lc_blank_merger.merged_by = Some("   ".to_string());

        for lc in [
            lc_human_no_handoff,
            lc_human_with_handoff,
            lc_bot_lower,
            lc_bot_upper,
            lc_blank_merger,
        ] {
            store.upsert_issue_lifecycle(&lc).await.unwrap();
        }

        store
            .ingest_events(&[make_event(
                "ev-23-rec",
                "octo/alpha",
                "fabrica-reconciler",
                events::PR_MERGED_RECONCILED,
                Some(23),
                Some(123),
                dt("2026-12-12T10:10:00Z"),
                Map::new(),
            )])
            .await
            .unwrap();

        let service = KpisQueryService::new(store);
        let all = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();
        assert_eq!(all.merged_prs, 5);
        assert_eq!(all.human_merged_prs, 2);

        // Per-agent slice for alejandro includes #22 (human-merged via merged_by), #24, #26
        let alejandro = service
            .get_kpis_summary(
                &TimeRangeQuery {
                    agent: Some("octo-agent-alejandro[bot]".to_string()),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(alejandro.merged_prs, 3);
        assert_eq!(alejandro.human_merged_prs, 1);
    }

    #[tokio::test]
    async fn does_not_misclassify_machine_user_autonomous_merges_as_human_merged() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-12T12:00:00Z");

        // #30: autonomous merge by non-[bot] GH_TOKEN machine-user agent with pr.merged event
        // and merged_by == owner_agent -> NOT human-merged.
        let lc_machine_with_event = make_merged_lifecycle(
            "octo/alpha",
            30,
            "fabrica-agent-1",
            dt("2026-12-12T10:00:00Z"),
            None,
            100_000,
            60_000,
            0,
        );

        // #31: autonomous merge by non-[bot] machine-user agent without pr.merged event,
        // matched via case-insensitive merged_by == owner_agent -> NOT human-merged.
        let mut lc_machine_case_match = make_merged_lifecycle(
            "octo/alpha",
            31,
            "fabrica-agent-1",
            dt("2026-12-12T10:10:00Z"),
            None,
            100_000,
            60_000,
            0,
        );
        lc_machine_case_match.merged_by = Some("  Fabrica-Agent-1 ".to_string());

        // #32: autonomous merge where another non-[bot] runner agent emitted pr.merged
        // (merged_by != owner_agent, handoff_at = None) -> NOT human-merged in all-agents
        // or per-agent views.
        let mut lc_machine_peer_runner_merge = make_merged_lifecycle(
            "octo/alpha",
            32,
            "fabrica-agent-1",
            dt("2026-12-12T10:20:00Z"),
            None,
            100_000,
            60_000,
            0,
        );
        lc_machine_peer_runner_merge.merged_by = Some("fabrica-agent-2".to_string());

        // #33: manual human merge of a machine-user agent's PR without handoff_at or pr.merged
        // -> IS human-merged.
        let mut lc_human_no_handoff = make_merged_lifecycle(
            "octo/alpha",
            33,
            "fabrica-agent-1",
            dt("2026-12-12T10:30:00Z"),
            None,
            100_000,
            60_000,
            0,
        );
        lc_human_no_handoff.merged_by = Some("maintainer-tim".to_string());

        // #34: pre-telemetry human merge (owner_agent = None, handoff_at = None, no pr.merged)
        // -> IS human-merged.
        let lc_pre_telemetry_human = make_untracked_merged_lifecycle(
            "octo/alpha",
            34,
            dt("2026-12-12T10:40:00Z"),
            100_000,
            Some("maintainer-alice"),
        );

        // #35: handed-off PR (handoff_at = Some) merged by machine-user agent after human approval
        // with pr.merged event -> IS human-merged because handoff_at is present.
        let mut lc_handoff_agent_merged = make_merged_lifecycle(
            "octo/alpha",
            35,
            "fabrica-agent-1",
            dt("2026-12-12T10:50:00Z"),
            Some(dt("2026-12-12T10:45:00Z")),
            100_000,
            60_000,
            0,
        );
        lc_handoff_agent_merged.merged_by = Some("fabrica-agent-1".to_string());

        // #36: autonomous merge where pr.merged timestamp lands just after query `to` boundary
        // and owner_agent is None -> NOT human-merged when queried up to merged_at.
        let lc_boundary_autonomous = make_untracked_merged_lifecycle(
            "octo/alpha",
            36,
            dt("2026-12-12T11:00:00Z"),
            100_000,
            Some("fabrica-agent-2"),
        );

        for lc in [
            lc_machine_with_event,
            lc_machine_case_match,
            lc_machine_peer_runner_merge,
            lc_human_no_handoff,
            lc_pre_telemetry_human,
            lc_handoff_agent_merged,
            lc_boundary_autonomous,
        ] {
            store.upsert_issue_lifecycle(&lc).await.unwrap();
        }

        store
            .ingest_events(&[
                make_event(
                    "ev-30-merged",
                    "octo/alpha",
                    "fabrica-agent-1",
                    events::PR_MERGED,
                    Some(30),
                    Some(130),
                    dt("2026-12-12T10:00:00Z"),
                    Map::new(),
                ),
                make_event(
                    "ev-32-merged",
                    "octo/alpha",
                    "fabrica-agent-2",
                    events::PR_MERGED,
                    Some(32),
                    Some(132),
                    dt("2026-12-12T10:20:00Z"),
                    Map::new(),
                ),
                make_event(
                    "ev-35-merged",
                    "octo/alpha",
                    "fabrica-agent-1",
                    events::PR_MERGED,
                    Some(35),
                    Some(135),
                    dt("2026-12-12T10:50:00Z"),
                    Map::new(),
                ),
                make_event(
                    "ev-36-merged",
                    "octo/alpha",
                    "fabrica-agent-2",
                    events::PR_MERGED,
                    Some(36),
                    Some(136),
                    dt("2026-12-12T11:00:02Z"),
                    Map::new(),
                ),
            ])
            .await
            .unwrap();

        let service = KpisQueryService::new(store);

        // All-agents summary: 7 merged PRs; only #33, #34, #35 are human-merged.
        let all = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();
        assert_eq!(all.merged_prs, 7);
        assert_eq!(all.human_merged_prs, 3);

        // Per-agent slice for fabrica-agent-1: #30, #31, #32, #33, #35 (5 merged PRs);
        // only #33 (manual human merge) and #35 (handoff_at) are human-merged.
        let agent1 = service
            .get_kpis_summary(
                &TimeRangeQuery {
                    agent: Some("fabrica-agent-1".to_string()),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(agent1.merged_prs, 5);
        assert_eq!(agent1.human_merged_prs, 2);

        // Time-bounded slice ending right at #36's merged_at (before ev-36-merged ts):
        // #36 must still be classified as autonomous via its persisted pr.merged event.
        let bounded = service
            .get_kpis_summary(
                &TimeRangeQuery {
                    from: Some(dt("2026-12-12T10:55:00Z")),
                    to: Some(dt("2026-12-12T11:00:00Z")),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(bounded.merged_prs, 1);
        assert_eq!(bounded.human_merged_prs, 0);
    }

    #[tokio::test]
    async fn surfaces_active_awaiting_human_and_escalated_work_time_separately() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-12T12:00:00Z");

        // #128: Escalated (23m active agent execution, 9.5h human wait)
        let mut lc_escalated = make_merged_lifecycle(
            "octo/alpha",
            128,
            "octo-agent-alejandro[bot]",
            now,
            None,
            0,
            0,
            0,
        );
        lc_escalated.status = IssueLifecycleStatus::Escalated;
        lc_escalated.merged_at = None;
        lc_escalated.closed_at = None;
        lc_escalated.merged_by = None;
        lc_escalated.lead_time_ms = None;
        lc_escalated.cycle_time_ms = None;
        lc_escalated.active_agent_execution_ms = 1_380_000;
        lc_escalated.human_wait_ms = 34_200_000;

        // #21: AwaitingHumanMerge (7m active agent execution, 1.5h human wait)
        let mut lc_handoff = make_merged_lifecycle(
            "octo/beta",
            21,
            "octo-agent-beatriz[bot]",
            now,
            Some(dt("2026-12-12T10:30:00Z")),
            0,
            0,
            0,
        );
        lc_handoff.status = IssueLifecycleStatus::AwaitingHumanMerge;
        lc_handoff.merged_at = None;
        lc_handoff.closed_at = None;
        lc_handoff.merged_by = None;
        lc_handoff.lead_time_ms = None;
        lc_handoff.cycle_time_ms = None;
        lc_handoff.active_agent_execution_ms = 420_000;
        lc_handoff.human_wait_ms = 5_400_000;

        // #30: InProgress (3m active agent execution, 0 human wait)
        let mut lc_in_progress = make_merged_lifecycle(
            "octo/alpha",
            30,
            "octo-agent-alejandro[bot]",
            now,
            None,
            0,
            0,
            0,
        );
        lc_in_progress.status = IssueLifecycleStatus::InProgress;
        lc_in_progress.merged_at = None;
        lc_in_progress.closed_at = None;
        lc_in_progress.merged_by = None;
        lc_in_progress.lead_time_ms = None;
        lc_in_progress.cycle_time_ms = None;
        lc_in_progress.active_agent_execution_ms = 180_000;
        lc_in_progress.human_wait_ms = 0;

        // #31: Open unclaimed (must not appear in active_work or active_conwip)
        let mut lc_open = make_untracked_merged_lifecycle("octo/alpha", 31, now, 0, None);
        lc_open.status = IssueLifecycleStatus::Open;
        lc_open.merged_at = None;
        lc_open.closed_at = None;
        lc_open.lead_time_ms = None;

        // #32: Closed without merge (must not appear in active_work or merged_prs)
        let mut lc_closed = make_untracked_merged_lifecycle("octo/alpha", 32, now, 100_000, None);
        lc_closed.status = IssueLifecycleStatus::Closed;
        lc_closed.merged_at = None;

        for lc in [lc_escalated, lc_handoff, lc_in_progress, lc_open, lc_closed] {
            store.upsert_issue_lifecycle(&lc).await.unwrap();
        }

        let service = KpisQueryService::new(store);
        let all = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();

        assert_eq!(all.merged_prs, 0);
        // active_conwip counts InProgress + AwaitingReview + AwaitingHumanMerge (excludes Escalated)
        assert_eq!(all.active_conwip, 2);
        // Merged phase breakdown stays uncontaminated by in-flight / escalated lifecycles
        assert_eq!(all.phase_breakdown.active_agent_execution_ms.count, 0);
        assert_eq!(all.phase_breakdown.human_wait_ms.count, 0);

        assert_eq!(all.active_work.issue_count, 3);
        assert_eq!(all.active_work.in_progress_count, 1);
        assert_eq!(all.active_work.awaiting_human_merge_count, 1);
        assert_eq!(all.active_work.escalated_count, 1);
        assert_eq!(all.active_work.total_active_agent_execution_ms, 1_980_000);
        assert_eq!(all.active_work.total_human_wait_ms, 39_600_000);

        // Single-repo slice (octo/alpha) sees only #128 (Escalated) and #30 (InProgress)
        let alpha = service
            .get_kpis_summary(
                &TimeRangeQuery {
                    repo: Some("octo/alpha".to_string()),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(alpha.active_conwip, 1);
        assert_eq!(alpha.active_work.issue_count, 2);
        assert_eq!(alpha.active_work.in_progress_count, 1);
        assert_eq!(alpha.active_work.awaiting_human_merge_count, 0);
        assert_eq!(alpha.active_work.escalated_count, 1);
        assert_eq!(alpha.active_work.total_active_agent_execution_ms, 1_560_000);
        assert_eq!(alpha.active_work.total_human_wait_ms, 34_200_000);
    }

    #[allow(clippy::too_many_arguments)]
    fn make_fleet_row(
        repo: &str,
        agent: &str,
        reported_state: RunnerState,
        active_issue_count: u32,
        max_active_backlog_items: Option<u32>,
        last_seen_at: DateTime<Utc>,
        stopped_at: Option<DateTime<Utc>>,
    ) -> AgentFleetStateRecord {
        AgentFleetStateRecord {
            repo: repo.to_string(),
            agent: agent.to_string(),
            run_id: format!("run-{agent}"),
            runner_version: "0.3.0".to_string(),
            host_profile: HostProfile {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                cpu_count: 4,
                containerized: true,
            },
            reported_state,
            workflow: fabrica_core::telemetry::WorkflowId::default(),
            stage: None,
            stage_started_at: None,
            issue_number: None,
            issue_trace_id: None,
            pr_number: None,
            model: None,
            active_issue_count,
            polling_interval_seconds: 60,
            heartbeat_interval_seconds: 30,
            max_active_backlog_items,
            last_error: None,
            last_seen_at,
            stopped_at,
        }
    }

    fn make_active_lifecycle(
        repo: &str,
        issue_number: u64,
        owner_agent: &str,
        status: IssueLifecycleStatus,
        now: DateTime<Utc>,
    ) -> IssueLifecycleSummary {
        let mut lc = make_merged_lifecycle(repo, issue_number, owner_agent, now, None, 0, 0, 0);
        lc.status = status;
        lc.merged_at = None;
        lc.closed_at = None;
        lc.merged_by = None;
        lc.lead_time_ms = None;
        lc.cycle_time_ms = None;
        lc
    }

    #[tokio::test]
    async fn conwip_capacity_reconciles_single_and_multi_repo_caps_conflicts_fallbacks_and_scoping()
    {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-14T12:00:00Z");

        // octo/alpha: 1 InProgress, 1 AwaitingReview, 1 AwaitingHumanMerge, 1 Escalated
        // => in_flight=2, awaiting_human_merge=1, active_conwip=3, escalated=1.
        // Live runners report conflicting caps:
        //   agent-a: cap=2 at 11:59:50 (most recent -> wins), agent-b: cap=4 at 11:59:40,
        //   agent-old: cap=None (ignored), agent-zero: cap=Some(0) (ignored).
        // => cap=Some(2), cap_conflict=true, over_capacity=true (3 > 2).
        for (num, owner, status) in [
            (1, "agent-a[bot]", IssueLifecycleStatus::InProgress),
            (2, "agent-b[bot]", IssueLifecycleStatus::AwaitingReview),
            (3, "agent-a[bot]", IssueLifecycleStatus::AwaitingHumanMerge),
            (4, "agent-b[bot]", IssueLifecycleStatus::Escalated),
        ] {
            store
                .upsert_issue_lifecycle(&make_active_lifecycle(
                    "octo/alpha",
                    num,
                    owner,
                    status,
                    now,
                ))
                .await
                .unwrap();
        }
        for row in [
            make_fleet_row(
                "octo/alpha",
                "agent-a[bot]",
                RunnerState::Active,
                1,
                Some(2),
                dt("2026-12-14T11:59:50Z"),
                None,
            ),
            make_fleet_row(
                "octo/alpha",
                "agent-b[bot]",
                RunnerState::Active,
                1,
                Some(4),
                dt("2026-12-14T11:59:40Z"),
                None,
            ),
            make_fleet_row(
                "octo/alpha",
                "agent-old[bot]",
                RunnerState::Idle,
                0,
                None,
                dt("2026-12-14T11:59:55Z"),
                None,
            ),
            make_fleet_row(
                "octo/alpha",
                "agent-zero[bot]",
                RunnerState::Idle,
                0,
                Some(0),
                dt("2026-12-14T11:59:58Z"),
                None,
            ),
        ] {
            store.upsert_fleet_state(&row).await.unwrap();
        }

        // octo/beta: active lifecycle (awaiting_human_merge) with ONLY offline runners reporting
        // different historical caps at equal last_seen_at => tie-break picks conservative min(3, 5) = 3,
        // and cap_conflict MUST be false on offline-only fallback.
        store
            .upsert_issue_lifecycle(&make_active_lifecycle(
                "octo/beta",
                10,
                "agent-c[bot]",
                IssueLifecycleStatus::AwaitingHumanMerge,
                now,
            ))
            .await
            .unwrap();
        for row in [
            make_fleet_row(
                "octo/beta",
                "agent-c[bot]",
                RunnerState::Idle,
                0,
                Some(5),
                dt("2026-12-14T11:00:00Z"),
                Some(dt("2026-12-14T11:00:00Z")),
            ),
            make_fleet_row(
                "octo/beta",
                "agent-d[bot]",
                RunnerState::Idle,
                0,
                Some(3),
                dt("2026-12-14T11:00:00Z"),
                Some(dt("2026-12-14T11:00:00Z")),
            ),
        ] {
            store.upsert_fleet_state(&row).await.unwrap();
        }

        // octo/gamma: no active lifecycles, non-offline older runner with active_issue_count=2
        // and cap=None => triggers per-repo fleet fallback (in_flight=2, active_conwip=2, cap=None)
        // and makes aggregate partial-cap -> aggregate max_active_backlog_items = None.
        store
            .upsert_fleet_state(&make_fleet_row(
                "octo/gamma",
                "agent-e[bot]",
                RunnerState::Active,
                2,
                None,
                dt("2026-12-14T11:59:50Z"),
                None,
            ))
            .await
            .unwrap();

        // octo/retired: ONLY offline fleet row and NO active lifecycles => MUST NOT appear in repos.
        store
            .upsert_fleet_state(&make_fleet_row(
                "octo/retired",
                "agent-z[bot]",
                RunnerState::Idle,
                0,
                Some(9),
                dt("2026-12-14T08:00:00Z"),
                Some(dt("2026-12-14T08:00:00Z")),
            ))
            .await
            .unwrap();

        let service = KpisQueryService::new(store.clone());

        // 1. All repos (partial cap: alpha=Some(2), beta=Some(3), gamma=None -> aggregate cap=None)
        let all = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();
        let cc = &all.conwip_capacity;
        assert_eq!(cc.repos_total, 3);
        assert_eq!(cc.repos_with_cap, 2);
        assert_eq!(cc.max_active_backlog_items, None);
        assert!(!cc.over_capacity);
        assert_eq!(cc.active_conwip, 6); // alpha(3) + beta(1) + gamma(2 via fleet fallback)
        assert_eq!(cc.in_flight_count, 4); // alpha(2) + beta(0) + gamma(2)
        assert_eq!(cc.awaiting_human_merge_count, 2); // alpha(1) + beta(1)
        assert_eq!(cc.escalated_count, 1); // alpha(1)
        assert_eq!(
            cc.repos.iter().map(|r| r.repo.as_str()).collect::<Vec<_>>(),
            vec!["octo/alpha", "octo/beta", "octo/gamma"]
        );

        assert_eq!(
            cc.repos[0],
            RepoConwipCapacity {
                repo: "octo/alpha".to_string(),
                active_conwip: 3,
                in_flight_count: 2,
                awaiting_human_merge_count: 1,
                escalated_count: 1,
                max_active_backlog_items: Some(2),
                cap_conflict: true,
                over_capacity: true,
            }
        );
        assert_eq!(
            cc.repos[1],
            RepoConwipCapacity {
                repo: "octo/beta".to_string(),
                active_conwip: 1,
                in_flight_count: 0,
                awaiting_human_merge_count: 1,
                escalated_count: 0,
                max_active_backlog_items: Some(3),
                cap_conflict: false,
                over_capacity: false,
            }
        );
        assert_eq!(
            cc.repos[2],
            RepoConwipCapacity {
                repo: "octo/gamma".to_string(),
                active_conwip: 2,
                in_flight_count: 2,
                awaiting_human_merge_count: 0,
                escalated_count: 0,
                max_active_backlog_items: None,
                cap_conflict: false,
                over_capacity: false,
            }
        );

        // 2. Single-repo + ?agent= filter: conwip_capacity ignores ?agent= while top-level
        //    active_conwip and active_work remain agent-scoped.
        let alpha_for_a = service
            .get_kpis_summary(
                &TimeRangeQuery {
                    repo: Some("octo/alpha".to_string()),
                    agent: Some("agent-a[bot]".to_string()),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(alpha_for_a.active_conwip, 2); // agent-a owns #1 (InProgress) and #3 (Handoff)
        assert_eq!(alpha_for_a.active_work.issue_count, 2);
        assert_eq!(alpha_for_a.conwip_capacity.repos_total, 1);
        assert_eq!(alpha_for_a.conwip_capacity.repos_with_cap, 1);
        assert_eq!(alpha_for_a.conwip_capacity.active_conwip, 3); // full repo octo/alpha
        assert_eq!(alpha_for_a.conwip_capacity.escalated_count, 1);
        assert_eq!(
            alpha_for_a.conwip_capacity.max_active_backlog_items,
            Some(2)
        );
        assert!(alpha_for_a.conwip_capacity.over_capacity);

        // 3. Once octo/gamma reports a cap, aggregate max_active_backlog_items becomes Some(sum).
        store
            .upsert_fleet_state(&make_fleet_row(
                "octo/gamma",
                "agent-e[bot]",
                RunnerState::Active,
                2,
                Some(1),
                dt("2026-12-14T11:59:59Z"),
                None,
            ))
            .await
            .unwrap();
        let all_capped = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();
        assert_eq!(all_capped.conwip_capacity.repos_total, 3);
        assert_eq!(all_capped.conwip_capacity.repos_with_cap, 3);
        // 2 (alpha) + 3 (beta) + 1 (gamma) = 6; active_conwip = 6 => not over capacity (6 <= 6)
        assert_eq!(all_capped.conwip_capacity.max_active_backlog_items, Some(6));
        assert!(!all_capped.conwip_capacity.over_capacity);
        assert!(all_capped.conwip_capacity.repos[2].over_capacity); // gamma: 2 > 1
    }

    #[tokio::test]
    async fn conwip_capacity_tie_breaks_equal_timestamp_by_min_cap_and_ignores_offline_when_live_exists()
     {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-14T12:00:00Z");
        let ts = dt("2026-12-14T11:59:50Z");

        // Equal last_seen_at live candidates: cap=6 vs cap=4 -> conservative min=4, cap_conflict=true.
        for row in [
            make_fleet_row(
                "octo/tie",
                "agent-a[bot]",
                RunnerState::Idle,
                0,
                Some(6),
                ts,
                None,
            ),
            make_fleet_row(
                "octo/tie",
                "agent-b[bot]",
                RunnerState::Idle,
                0,
                Some(4),
                ts,
                None,
            ),
            // Offline candidate with newer timestamp (stopped at 11:59:55) must NOT override live candidates.
            make_fleet_row(
                "octo/tie",
                "agent-c[bot]",
                RunnerState::Idle,
                0,
                Some(9),
                dt("2026-12-14T11:59:55Z"),
                Some(dt("2026-12-14T11:59:55Z")),
            ),
        ] {
            store.upsert_fleet_state(&row).await.unwrap();
        }

        // Mixed-version live runner (None) + offline runner (Some(5)) => falls back to offline Some(5),
        // cap_conflict = false.
        for row in [
            make_fleet_row(
                "octo/mixed",
                "agent-old[bot]",
                RunnerState::Idle,
                0,
                None,
                ts,
                None,
            ),
            make_fleet_row(
                "octo/mixed",
                "agent-new[bot]",
                RunnerState::Idle,
                0,
                Some(5),
                dt("2026-12-14T11:30:00Z"),
                Some(dt("2026-12-14T11:30:00Z")),
            ),
        ] {
            store.upsert_fleet_state(&row).await.unwrap();
        }

        let service = KpisQueryService::new(store);
        let summary = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();

        let repos = &summary.conwip_capacity.repos;
        assert_eq!(repos.len(), 2);
        assert_eq!(repos[0].repo, "octo/mixed");
        assert_eq!(repos[0].max_active_backlog_items, Some(5));
        assert!(!repos[0].cap_conflict);

        assert_eq!(repos[1].repo, "octo/tie");
        assert_eq!(repos[1].max_active_backlog_items, Some(4));
        assert!(repos[1].cap_conflict);
    }

    #[tokio::test]
    async fn execution_diagnostics_follow_tracked_merges_not_the_spend_window() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let merge = dt("2026-12-14T10:00:00Z");
        let later = merge + Duration::minutes(1);
        let repo = "octo/alpha";
        let mut first = make_merged_lifecycle(repo, 1, "a", merge, None, 120_000, 90_000, 0);
        first.has_runner_telemetry = true;
        let mut second =
            make_merged_lifecycle("octo/beta", 1, "b", later, None, 120_000, 90_000, 0);
        second.has_runner_telemetry = true;
        second.issue_trace_id.clone_from(&first.issue_trace_id);
        let untracked = make_untracked_merged_lifecycle(repo, 2, merge, 120_000, None);
        let outside = make_merged_lifecycle(
            repo,
            3,
            "a",
            later + Duration::seconds(1),
            None,
            120_000,
            90_000,
            0,
        );
        for lc in [&first, &second, &untracked, &outside] {
            store.upsert_issue_lifecycle(lc).await.unwrap();
        }

        let completion = |id: &str, lc: &IssueLifecycleSummary, event: &str, ts, fields: Value| {
            let mut rec = make_event(
                id,
                &lc.repo,
                "peer",
                event,
                Some(lc.issue_number),
                None,
                ts,
                fields.as_object().unwrap().clone(),
            );
            rec.issue_trace_id = Some(lc.issue_trace_id.clone());
            rec
        };
        let copilot = events::COPILOT_COMPLETED;
        let command = events::COMMAND_COMPLETED;
        let mut unrelated = completion(
            "other-trace",
            &first,
            copilot,
            merge,
            json!({"duration_ms": 999}),
        );
        unrelated.issue_trace_id = Some("other".into());
        let early = merge - Duration::seconds(30);
        let before_creation = merge - Duration::minutes(3);
        let fallback = json!({
            "duration_ms": 100, "local_build_ms": 10, "local_test_ms": 20,
            "local_check_ms": 5, "ai_credits": 7
        });
        let explicit = json!({"duration_ms": 100, "copilot_llm_ms": 15});
        let zero = json!({"duration_ms": 10, "local_test_ms": 20});
        let excluded = json!({"duration_ms": 999});
        store
            .ingest_events(&[
                completion("before-window", &first, copilot, early, fallback),
                completion("explicit", &first, copilot, merge, explicit),
                completion(
                    "early-check",
                    &first,
                    command,
                    early,
                    json!({"duration_ms": 10}),
                ),
                completion("check", &first, command, merge, json!({"duration_ms": 30})),
                completion("zero", &second, copilot, later, zero),
                completion(
                    "invalid",
                    &second,
                    command,
                    later,
                    json!({"duration_ms": -1}),
                ),
                completion("missing", &second, command, later, json!({})),
                completion("post-merge", &first, command, later, excluded.clone()),
                completion(
                    "pre-issue",
                    &first,
                    copilot,
                    before_creation,
                    excluded.clone(),
                ),
                completion("untracked", &untracked, command, merge, excluded.clone()),
                completion("outside", &outside, command, later, excluded),
                unrelated,
            ])
            .await
            .unwrap();

        let summary = KpisQueryService::new(store)
            .get_kpis_summary(
                &TimeRangeQuery {
                    from: Some(merge),
                    to: Some(later),
                    ..Default::default()
                },
                later,
            )
            .await
            .unwrap();
        assert_eq!(summary.merged_prs, 3);
        assert_eq!(summary.human_merged_prs, 0);
        assert!(summary.total_ai_credits.abs() < f64::EPSILON);
        let pb = summary.phase_breakdown;
        assert_eq!(pb.active_agent_execution_ms.count, 2);
        assert_eq!(pb.copilot_llm_ms, compute_duration_distribution(&[80, 0]));
        assert_eq!(pb.local_checks_ms, compute_duration_distribution(&[40]));
    }

    #[tokio::test]
    async fn option_a_phase_breakdown_persisted_and_premigration_fallback_preserve_identities() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-14T12:00:00Z");

        // Issue #1: Persisted post-migration row with exact Option A rework sub-totals across all 3 buckets.
        // lead = 1_200_000 (triage 100k, backlog 100k, active 500k [rework 200k], ci 200k [rework 80k],
        // review 150k [rework 50k], human 50k, unattributed 100k; rework_ms = 330k).
        let lc1 = IssueLifecycleSummary {
            repo: "octo/alpha".to_string(),
            issue_number: 1,
            issue_trace_id: compute_issue_trace_id("octo/alpha", 1),
            status: IssueLifecycleStatus::Merged,
            owner_agent: Some("agent-a[bot]".to_string()),
            pr_number: Some(101),
            issue_created_at: Some(dt("2026-12-14T10:00:00Z")),
            triage_completed_at: None,
            first_claimed_at: Some(dt("2026-12-14T10:03:20Z")),
            pr_opened_at: None,
            handoff_at: None,
            merged_at: Some(dt("2026-12-14T10:20:00Z")),
            closed_at: Some(dt("2026-12-14T10:20:00Z")),
            merged_by: Some("agent-a[bot]".to_string()),
            lead_time_ms: Some(1_200_000),
            cycle_time_ms: Some(1_000_000),
            pre_claim_triage_wait_ms: 100_000,
            pre_claim_backlog_wait_ms: 100_000,
            active_agent_execution_ms: 500_000,
            remote_ci_wait_ms: 200_000,
            peer_review_queue_wait_ms: 150_000,
            human_wait_ms: 50_000,
            unattributed_gap_ms: 100_000,
            rework_ms: 330_000,
            rework_active_agent_execution_ms: 200_000,
            rework_remote_ci_wait_ms: 80_000,
            rework_peer_review_queue_wait_ms: 50_000,
            workflow: fabrica_core::telemetry::WorkflowId::default(),
            has_runner_telemetry: false,
            pre_claim_human_wait_ms: 0,
            first_pass_ms: 0,
            backward_loop_ms: 0,
            intra_phase_loop_ms: 0,
            backward_loop_cycles: 0,
            intra_phase_loop_cycles: 0,
            loop_breakdown: Vec::new(),
            rework_rounds: 1,
            review_rounds: 2,
            escalation_count: 0,
            total_ai_credits: 2.0,
            total_input_tokens: 4_000,
            total_output_tokens: 1_000,
            updated_at: dt("2026-12-14T10:20:00Z"),
        };
        store.upsert_issue_lifecycle(&lc1).await.unwrap();

        // Issue #2: Pre-migration row (`rework_ms > 0` with all three persisted `rework_*_ms == 0`)
        // backed by raw runner events so `resolve_lifecycle_phases` recomputes exact Option A math.
        // Timeline: created 10:00, claimed 10:05 (backlog 300k), merged 10:35 (lead 2_100_000, cycle 1_800_000).
        // First-pass: impl 10:05..10:11 (360k), ci 10:11..10:14 (180k), review_q 10:14..10:16 (120k).
        // Rework starts at 10:18 (request_changes): feedback 10:19..10:23 (240k), ci 10:23..10:25 (120k),
        // review_q 10:25..10:26 (60k), handoff human_wait 10:28..10:35 (420k).
        // Raw totals: active=600k, ci=300k, review=180k, human=420k, unattributed=300k, rework=420k.
        let trace2 = compute_issue_trace_id("octo/alpha", 2);
        let lc2_premigration = IssueLifecycleSummary {
            repo: "octo/alpha".to_string(),
            issue_number: 2,
            issue_trace_id: trace2.clone(),
            status: IssueLifecycleStatus::Merged,
            owner_agent: Some("agent-a[bot]".to_string()),
            pr_number: Some(102),
            issue_created_at: Some(dt("2026-12-14T10:00:00Z")),
            triage_completed_at: None,
            first_claimed_at: Some(dt("2026-12-14T10:05:00Z")),
            pr_opened_at: None,
            handoff_at: Some(dt("2026-12-14T10:28:00Z")),
            merged_at: Some(dt("2026-12-14T10:35:00Z")),
            closed_at: Some(dt("2026-12-14T10:35:00Z")),
            merged_by: Some("human-reviewer".to_string()),
            lead_time_ms: Some(2_100_000),
            cycle_time_ms: Some(1_800_000),
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: 300_000,
            active_agent_execution_ms: 600_000,
            remote_ci_wait_ms: 300_000,
            peer_review_queue_wait_ms: 180_000,
            human_wait_ms: 420_000,
            unattributed_gap_ms: 300_000,
            rework_ms: 420_000,
            rework_active_agent_execution_ms: 0,
            rework_remote_ci_wait_ms: 0,
            rework_peer_review_queue_wait_ms: 0,
            workflow: fabrica_core::telemetry::WorkflowId::default(),
            has_runner_telemetry: false,
            pre_claim_human_wait_ms: 0,
            first_pass_ms: 0,
            backward_loop_ms: 0,
            intra_phase_loop_ms: 0,
            backward_loop_cycles: 0,
            intra_phase_loop_cycles: 0,
            loop_breakdown: Vec::new(),
            rework_rounds: 1,
            review_rounds: 2,
            escalation_count: 0,
            total_ai_credits: 3.0,
            total_input_tokens: 6_000,
            total_output_tokens: 1_500,
            updated_at: dt("2026-12-14T10:35:00Z"),
        };
        store
            .upsert_issue_lifecycle(&lc2_premigration)
            .await
            .unwrap();

        let make_ev = |id: &str,
                       agent: &str,
                       stage: Stage,
                       event_name: &str,
                       ts: DateTime<Utc>,
                       fields: Map<String, Value>| {
            let corr = CorrelationContext {
                agent: agent.to_string(),
                repo: "octo/alpha".to_string(),
                run_id: "run-2".to_string(),
                stage: Some(stage.into()),
                issue_number: Some(2),
                issue_trace_id: Some(trace2.clone()),
                pr_number: Some(102),
                ..Default::default()
            };
            let mut rec = LogRecord::new(LogLevel::Info, event_name, &corr, ts, fields);
            rec.event_id = id.to_string();
            rec
        };

        let mut impl_fields = Map::new();
        impl_fields.insert("duration_ms".to_string(), json!(360_000u64));
        let mut ci1_fields = Map::new();
        ci1_fields.insert("wait_ms".to_string(), json!(180_000u64));
        let mut rq1_fields = Map::new();
        rq1_fields.insert("tier".to_string(), json!(2));
        rq1_fields.insert("target_type".to_string(), json!("pr"));
        rq1_fields.insert("queue_wait_ms".to_string(), json!(120_000u64));
        let mut req_changes = Map::new();
        req_changes.insert("verdict".to_string(), json!("request_changes"));
        let mut fb_fields = Map::new();
        fb_fields.insert("duration_ms".to_string(), json!(240_000u64));
        let mut ci2_fields = Map::new();
        ci2_fields.insert("wait_ms".to_string(), json!(120_000u64));
        let mut rq2_fields = Map::new();
        rq2_fields.insert("tier".to_string(), json!(2));
        rq2_fields.insert("target_type".to_string(), json!("pr"));
        rq2_fields.insert("queue_wait_ms".to_string(), json!(60_000u64));

        store
            .ingest_events(&[
                make_ev(
                    "ev-2-claim",
                    "agent-a[bot]",
                    Stage::Implementation,
                    events::WORK_CLAIMED,
                    dt("2026-12-14T10:05:00Z"),
                    Map::new(),
                ),
                make_ev(
                    "ev-2-impl",
                    "agent-a[bot]",
                    Stage::Implementation,
                    events::COPILOT_COMPLETED,
                    dt("2026-12-14T10:11:00Z"),
                    impl_fields,
                ),
                make_ev(
                    "ev-2-ci1",
                    "agent-a[bot]",
                    Stage::Implementation,
                    events::CI_RUN_COMPLETED,
                    dt("2026-12-14T10:14:00Z"),
                    ci1_fields,
                ),
                make_ev(
                    "ev-2-rq1",
                    "agent-b[bot]",
                    Stage::Review,
                    events::WORK_CLAIMED,
                    dt("2026-12-14T10:16:00Z"),
                    rq1_fields,
                ),
                make_ev(
                    "ev-2-rev",
                    "agent-b[bot]",
                    Stage::Review,
                    events::REVIEW_SUBMITTED,
                    dt("2026-12-14T10:18:00Z"),
                    req_changes,
                ),
                make_ev(
                    "ev-2-fb",
                    "agent-a[bot]",
                    Stage::Feedback,
                    events::COPILOT_COMPLETED,
                    dt("2026-12-14T10:23:00Z"),
                    fb_fields,
                ),
                make_ev(
                    "ev-2-ci2",
                    "agent-a[bot]",
                    Stage::Feedback,
                    events::CI_RUN_COMPLETED,
                    dt("2026-12-14T10:25:00Z"),
                    ci2_fields,
                ),
                make_ev(
                    "ev-2-rq2",
                    "agent-b[bot]",
                    Stage::Review,
                    events::WORK_CLAIMED,
                    dt("2026-12-14T10:26:00Z"),
                    rq2_fields,
                ),
                make_ev(
                    "ev-2-handoff",
                    "agent-a[bot]",
                    Stage::Feedback,
                    events::PR_HANDOFF_HUMAN_MERGE,
                    dt("2026-12-14T10:28:00Z"),
                    Map::new(),
                ),
            ])
            .await
            .unwrap();

        // Issue #3: Zero-rework merged lifecycle (first_pass_* == raw_*, rework_* == 0).
        // lead = 600_000, cycle = 450_000 -> triage=60k, backlog=90k, active=225k, ci=90k, review=45k, unattributed=90k.
        let lc3 = make_merged_lifecycle(
            "octo/alpha",
            3,
            "agent-a[bot]",
            dt("2026-12-14T10:45:00Z"),
            None,
            600_000,
            450_000,
            0,
        );
        store.upsert_issue_lifecycle(&lc3).await.unwrap();

        // Issue #4: Untracked pre-telemetry GitHub-only merge (must be excluded from all 14 phase distributions per #241).
        let lc4_untracked = make_untracked_merged_lifecycle(
            "octo/alpha",
            4,
            dt("2026-12-14T10:50:00Z"),
            9_000_000,
            Some("human-maintainer"),
        );
        store.upsert_issue_lifecycle(&lc4_untracked).await.unwrap();

        let service = KpisQueryService::new(store);
        let summary = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();

        let pb = &summary.phase_breakdown;

        // Both implementation and feedback contribute to one sample, not two work items.
        assert_eq!(pb.copilot_llm_ms, compute_duration_distribution(&[600_000]));
        assert_eq!(pb.local_checks_ms, DurationDistribution::default());

        // Cohort count = 3 (excludes untracked #4) across all 8 raw + 6 additive Option A fields.
        for dist in [
            &pb.pre_claim_triage_wait_ms,
            &pb.pre_claim_backlog_wait_ms,
            &pb.active_agent_execution_ms,
            &pb.remote_ci_wait_ms,
            &pb.peer_review_queue_wait_ms,
            &pb.human_wait_ms,
            &pb.unattributed_gap_ms,
            &pb.rework_ms,
            &pb.first_pass_active_agent_execution_ms,
            &pb.first_pass_remote_ci_wait_ms,
            &pb.first_pass_peer_review_queue_wait_ms,
            &pb.rework_active_agent_execution_ms,
            &pb.rework_remote_ci_wait_ms,
            &pb.rework_peer_review_queue_wait_ms,
        ] {
            assert_eq!(dist.count, 3);
        }

        // Verify raw 8 fields remain completely unchanged.
        // active: [500k, 600k, 225k] -> mean 1_325_000 / 3
        assert!((pb.active_agent_execution_ms.mean_ms.unwrap() - (1_325_000.0 / 3.0)).abs() < 1e-6);
        // ci: [200k, 300k, 90k] -> mean 590_000 / 3
        assert!((pb.remote_ci_wait_ms.mean_ms.unwrap() - (590_000.0 / 3.0)).abs() < 1e-6);
        // review: [150k, 180k, 45k] -> mean 375_000 / 3 = 125_000
        assert!((pb.peer_review_queue_wait_ms.mean_ms.unwrap() - 125_000.0).abs() < 1e-6);
        // rework: [330k, 420k, 0] -> mean 250_000
        assert!((pb.rework_ms.mean_ms.unwrap() - 250_000.0).abs() < 1e-6);

        // Verify Option A rework sub-totals:
        // rework_active: [200k, 240k, 0] -> mean 440_000 / 3
        assert!(
            (pb.rework_active_agent_execution_ms.mean_ms.unwrap() - (440_000.0 / 3.0)).abs() < 1e-6
        );
        // rework_ci: [80k, 120k, 0] -> mean 200_000 / 3
        assert!((pb.rework_remote_ci_wait_ms.mean_ms.unwrap() - (200_000.0 / 3.0)).abs() < 1e-6);
        // rework_review: [50k, 60k, 0] -> mean 110_000 / 3
        assert!(
            (pb.rework_peer_review_queue_wait_ms.mean_ms.unwrap() - (110_000.0 / 3.0)).abs() < 1e-6
        );

        // Verify Option A first-pass sub-totals:
        // first_pass_active: [300k, 360k, 225k] -> mean 885_000 / 3 = 295_000
        assert!(
            (pb.first_pass_active_agent_execution_ms.mean_ms.unwrap() - 295_000.0).abs() < 1e-6
        );
        // first_pass_ci: [120k, 180k, 90k] -> mean 390_000 / 3 = 130_000
        assert!((pb.first_pass_remote_ci_wait_ms.mean_ms.unwrap() - 130_000.0).abs() < 1e-6);
        // first_pass_review: [100k, 120k, 45k] -> mean 265_000 / 3
        assert!(
            (pb.first_pass_peer_review_queue_wait_ms.mean_ms.unwrap() - (265_000.0 / 3.0)).abs()
                < 1e-6
        );

        // Exact additive identities across the sampled 3-issue cohort:
        // 1. rework_active + rework_ci + rework_review == rework_ms
        let rework_sub_sum = pb.rework_active_agent_execution_ms.mean_ms.unwrap()
            + pb.rework_remote_ci_wait_ms.mean_ms.unwrap()
            + pb.rework_peer_review_queue_wait_ms.mean_ms.unwrap();
        assert!((rework_sub_sum - pb.rework_ms.mean_ms.unwrap()).abs() < 1e-6);

        // 2. 8-bucket mean sum == sampled cohort mean Lead Time ((1_200_000 + 2_100_000 + 600_000) / 3 = 1_300_000)
        let sampled_mean_lead_time = (1_200_000.0 + 2_100_000.0 + 600_000.0) / 3.0;
        let eight_bucket_mean_sum = pb.pre_claim_triage_wait_ms.mean_ms.unwrap()
            + pb.pre_claim_backlog_wait_ms.mean_ms.unwrap()
            + pb.first_pass_active_agent_execution_ms.mean_ms.unwrap()
            + pb.first_pass_remote_ci_wait_ms.mean_ms.unwrap()
            + pb.first_pass_peer_review_queue_wait_ms.mean_ms.unwrap()
            + pb.rework_ms.mean_ms.unwrap()
            + pb.human_wait_ms.mean_ms.unwrap()
            + pb.unattributed_gap_ms.mean_ms.unwrap();
        assert!((eight_bucket_mean_sum - sampled_mean_lead_time).abs() < 1e-6);
    }

    #[tokio::test]
    async fn premigration_row_without_raw_events_preserves_materialized_phases() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-14T12:00:00Z");

        // Pre-migration row (`rework_ms > 0`, all three `rework_*_ms == 0`) with no raw runner events
        // in storage (e.g. events pruned): all 7 non-rework materialized phases must be preserved
        // verbatim while unattributable `rework_ms` is zeroed so Option A's 8 buckets never
        // double-count rework or fabricate proportional splits.
        let mut lc = make_merged_lifecycle(
            "octo/alpha",
            99,
            "agent-a[bot]",
            dt("2026-12-14T11:00:00Z"),
            None,
            1_000_000,
            800_000,
            150_000,
        );
        lc.rework_active_agent_execution_ms = 0;
        lc.rework_remote_ci_wait_ms = 0;
        lc.rework_peer_review_queue_wait_ms = 0;
        store.upsert_issue_lifecycle(&lc).await.unwrap();

        let service = KpisQueryService::new(store);
        let summary = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();
        let pb = &summary.phase_breakdown;

        // Identical cohort counts across all 14 distributions.
        for dist in [
            &pb.pre_claim_triage_wait_ms,
            &pb.pre_claim_backlog_wait_ms,
            &pb.active_agent_execution_ms,
            &pb.remote_ci_wait_ms,
            &pb.peer_review_queue_wait_ms,
            &pb.human_wait_ms,
            &pb.unattributed_gap_ms,
            &pb.rework_ms,
            &pb.first_pass_active_agent_execution_ms,
            &pb.first_pass_remote_ci_wait_ms,
            &pb.first_pass_peer_review_queue_wait_ms,
            &pb.rework_active_agent_execution_ms,
            &pb.rework_remote_ci_wait_ms,
            &pb.rework_peer_review_queue_wait_ms,
        ] {
            assert_eq!(dist.count, 1);
        }

        // All 7 non-rework legacy raw fields preserved verbatim.
        assert_eq!(pb.pre_claim_triage_wait_ms.mean_ms, Some(100_000.0));
        assert_eq!(pb.pre_claim_backlog_wait_ms.mean_ms, Some(100_000.0));
        assert_eq!(pb.active_agent_execution_ms.mean_ms, Some(400_000.0));
        assert_eq!(pb.remote_ci_wait_ms.mean_ms, Some(160_000.0));
        assert_eq!(pb.peer_review_queue_wait_ms.mean_ms, Some(80_000.0));
        assert_eq!(pb.human_wait_ms.mean_ms, Some(0.0));
        assert_eq!(pb.unattributed_gap_ms.mean_ms, Some(160_000.0));

        // Unattributable rework is zeroed (no fabricated proportional split); first_pass_* == raw_*.
        assert_eq!(pb.rework_ms.mean_ms, Some(0.0));
        assert_eq!(pb.rework_active_agent_execution_ms.mean_ms, Some(0.0));
        assert_eq!(pb.rework_remote_ci_wait_ms.mean_ms, Some(0.0));
        assert_eq!(pb.rework_peer_review_queue_wait_ms.mean_ms, Some(0.0));
        assert_eq!(
            pb.first_pass_active_agent_execution_ms.mean_ms,
            Some(400_000.0)
        );
        assert_eq!(pb.first_pass_remote_ci_wait_ms.mean_ms, Some(160_000.0));
        assert_eq!(
            pb.first_pass_peer_review_queue_wait_ms.mean_ms,
            Some(80_000.0)
        );

        // Exact ADR 0018 §3.3 Option A additive identities.
        let rework_sub_sum = pb.rework_active_agent_execution_ms.mean_ms.unwrap()
            + pb.rework_remote_ci_wait_ms.mean_ms.unwrap()
            + pb.rework_peer_review_queue_wait_ms.mean_ms.unwrap();
        assert!((rework_sub_sum - pb.rework_ms.mean_ms.unwrap()).abs() < 1e-6);

        let eight_bucket_mean_sum = pb.pre_claim_triage_wait_ms.mean_ms.unwrap()
            + pb.pre_claim_backlog_wait_ms.mean_ms.unwrap()
            + pb.first_pass_active_agent_execution_ms.mean_ms.unwrap()
            + pb.first_pass_remote_ci_wait_ms.mean_ms.unwrap()
            + pb.first_pass_peer_review_queue_wait_ms.mean_ms.unwrap()
            + pb.rework_ms.mean_ms.unwrap()
            + pb.human_wait_ms.mean_ms.unwrap()
            + pb.unattributed_gap_ms.mean_ms.unwrap();
        assert!((eight_bucket_mean_sum - summary.lead_time_ms.mean_ms.unwrap()).abs() < 1e-6);
    }

    #[tokio::test]
    async fn premigration_mixed_cohort_with_missing_timestamps_and_pruned_events_preserves_option_a_identities()
     {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-14T12:00:00Z");

        // Issue #101: Pre-migration row with missing timestamps (`issue_created_at == None`,
        // `first_claimed_at == None`) and unattributable `rework_ms > 0` with `rework_*_ms == 0`.
        let mut lc_no_timestamps = make_merged_lifecycle(
            "octo/alpha",
            101,
            "agent-a[bot]",
            dt("2026-12-14T10:30:00Z"),
            Some(dt("2026-12-14T10:20:00Z")),
            1_000_000,
            600_000,
            180_000,
        );
        lc_no_timestamps.issue_created_at = None;
        lc_no_timestamps.first_claimed_at = None;
        lc_no_timestamps.rework_active_agent_execution_ms = 0;
        lc_no_timestamps.rework_remote_ci_wait_ms = 0;
        lc_no_timestamps.rework_peer_review_queue_wait_ms = 0;
        store
            .upsert_issue_lifecycle(&lc_no_timestamps)
            .await
            .unwrap();

        // Issue #102: Pre-migration row with intact raw events so timeline fallback recovers exact
        // rework sub-totals (active 180k, ci 120k, review 60k -> rework 360k; lead 1_800_000).
        let trace102 = compute_issue_trace_id("octo/alpha", 102);
        let lc_intact = IssueLifecycleSummary {
            repo: "octo/alpha".to_string(),
            issue_number: 102,
            issue_trace_id: trace102.clone(),
            status: IssueLifecycleStatus::Merged,
            owner_agent: Some("agent-a[bot]".to_string()),
            pr_number: Some(202),
            issue_created_at: Some(dt("2026-12-14T11:00:00Z")),
            triage_completed_at: None,
            first_claimed_at: Some(dt("2026-12-14T11:05:00Z")),
            pr_opened_at: Some(dt("2026-12-14T11:10:00Z")),
            handoff_at: None,
            merged_at: Some(dt("2026-12-14T11:30:00Z")),
            closed_at: Some(dt("2026-12-14T11:30:00Z")),
            merged_by: Some("agent-a[bot]".to_string()),
            lead_time_ms: Some(1_800_000),
            cycle_time_ms: Some(1_500_000),
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: 300_000,
            active_agent_execution_ms: 480_000,
            remote_ci_wait_ms: 300_000,
            peer_review_queue_wait_ms: 180_000,
            human_wait_ms: 0,
            unattributed_gap_ms: 540_000,
            rework_ms: 360_000,
            rework_active_agent_execution_ms: 0,
            rework_remote_ci_wait_ms: 0,
            rework_peer_review_queue_wait_ms: 0,
            workflow: fabrica_core::telemetry::WorkflowId::default(),
            has_runner_telemetry: false,
            pre_claim_human_wait_ms: 0,
            first_pass_ms: 0,
            backward_loop_ms: 0,
            intra_phase_loop_ms: 0,
            backward_loop_cycles: 0,
            intra_phase_loop_cycles: 0,
            loop_breakdown: Vec::new(),
            rework_rounds: 1,
            review_rounds: 2,
            escalation_count: 0,
            total_ai_credits: 2.0,
            total_input_tokens: 4_000,
            total_output_tokens: 1_000,
            updated_at: dt("2026-12-14T11:30:00Z"),
        };
        store.upsert_issue_lifecycle(&lc_intact).await.unwrap();

        let make_ev = |id: &str,
                       agent: &str,
                       stage: Stage,
                       event_name: &str,
                       ts: DateTime<Utc>,
                       fields: Map<String, Value>| {
            let corr = CorrelationContext {
                agent: agent.to_string(),
                repo: "octo/alpha".to_string(),
                run_id: "run-102".to_string(),
                stage: Some(stage.into()),
                issue_number: Some(102),
                issue_trace_id: Some(trace102.clone()),
                pr_number: Some(202),
                ..Default::default()
            };
            let mut rec = LogRecord::new(LogLevel::Info, event_name, &corr, ts, fields);
            rec.event_id = id.to_string();
            rec
        };

        let mut impl_fields = Map::new();
        impl_fields.insert("duration_ms".to_string(), json!(300_000u64));
        let mut ci1_fields = Map::new();
        ci1_fields.insert("wait_ms".to_string(), json!(180_000u64));
        let mut rq1_fields = Map::new();
        rq1_fields.insert("tier".to_string(), json!(2));
        rq1_fields.insert("target_type".to_string(), json!("pr"));
        rq1_fields.insert("queue_wait_ms".to_string(), json!(120_000u64));
        let mut req_changes = Map::new();
        req_changes.insert("verdict".to_string(), json!("request_changes"));
        let mut fb_fields = Map::new();
        fb_fields.insert("duration_ms".to_string(), json!(180_000u64));
        let mut ci2_fields = Map::new();
        ci2_fields.insert("wait_ms".to_string(), json!(120_000u64));
        let mut rq2_fields = Map::new();
        rq2_fields.insert("tier".to_string(), json!(2));
        rq2_fields.insert("target_type".to_string(), json!("pr"));
        rq2_fields.insert("queue_wait_ms".to_string(), json!(60_000u64));

        store
            .ingest_events(&[
                make_ev(
                    "ev-102-claim",
                    "agent-a[bot]",
                    Stage::Implementation,
                    events::WORK_CLAIMED,
                    dt("2026-12-14T11:05:00Z"),
                    Map::new(),
                ),
                make_ev(
                    "ev-102-impl",
                    "agent-a[bot]",
                    Stage::Implementation,
                    events::COPILOT_COMPLETED,
                    dt("2026-12-14T11:10:00Z"),
                    impl_fields,
                ),
                make_ev(
                    "ev-102-ci1",
                    "agent-a[bot]",
                    Stage::Implementation,
                    events::CI_RUN_COMPLETED,
                    dt("2026-12-14T11:13:00Z"),
                    ci1_fields,
                ),
                make_ev(
                    "ev-102-rq1",
                    "agent-b[bot]",
                    Stage::Review,
                    events::WORK_CLAIMED,
                    dt("2026-12-14T11:15:00Z"),
                    rq1_fields,
                ),
                make_ev(
                    "ev-102-rev1",
                    "agent-b[bot]",
                    Stage::Review,
                    events::REVIEW_SUBMITTED,
                    dt("2026-12-14T11:16:00Z"),
                    req_changes,
                ),
                make_ev(
                    "ev-102-fb",
                    "agent-a[bot]",
                    Stage::Feedback,
                    events::COPILOT_COMPLETED,
                    dt("2026-12-14T11:20:00Z"),
                    fb_fields,
                ),
                make_ev(
                    "ev-102-ci2",
                    "agent-a[bot]",
                    Stage::Feedback,
                    events::CI_RUN_COMPLETED,
                    dt("2026-12-14T11:22:00Z"),
                    ci2_fields,
                ),
                make_ev(
                    "ev-102-rq2",
                    "agent-b[bot]",
                    Stage::Review,
                    events::WORK_CLAIMED,
                    dt("2026-12-14T11:23:00Z"),
                    rq2_fields,
                ),
            ])
            .await
            .unwrap();

        let service = KpisQueryService::new(store);
        let summary = service
            .get_kpis_summary(&TimeRangeQuery::default(), now)
            .await
            .unwrap();
        let pb = &summary.phase_breakdown;

        // Cohort count = 2 across all 14 distributions.
        for dist in [
            &pb.pre_claim_triage_wait_ms,
            &pb.pre_claim_backlog_wait_ms,
            &pb.active_agent_execution_ms,
            &pb.remote_ci_wait_ms,
            &pb.peer_review_queue_wait_ms,
            &pb.human_wait_ms,
            &pb.unattributed_gap_ms,
            &pb.rework_ms,
            &pb.first_pass_active_agent_execution_ms,
            &pb.first_pass_remote_ci_wait_ms,
            &pb.first_pass_peer_review_queue_wait_ms,
            &pb.rework_active_agent_execution_ms,
            &pb.rework_remote_ci_wait_ms,
            &pb.rework_peer_review_queue_wait_ms,
        ] {
            assert_eq!(dist.count, 2);
        }

        // #101 has unattributable rework zeroed (0), #102 recovers 360k -> mean 180k.
        assert!((pb.rework_ms.mean_ms.unwrap() - 180_000.0).abs() < 1e-6);
        assert!((pb.rework_active_agent_execution_ms.mean_ms.unwrap() - 90_000.0).abs() < 1e-6);
        assert!((pb.rework_remote_ci_wait_ms.mean_ms.unwrap() - 60_000.0).abs() < 1e-6);
        assert!((pb.rework_peer_review_queue_wait_ms.mean_ms.unwrap() - 30_000.0).abs() < 1e-6);

        // #101 non-rework phases preserved (active=300k, ci=120k, review=60k, human=60k);
        // #102 active=480k (fp 300k), ci=300k (fp 180k), review=180k (fp 120k), human=0.
        assert!((pb.active_agent_execution_ms.mean_ms.unwrap() - 390_000.0).abs() < 1e-6);
        assert!(
            (pb.first_pass_active_agent_execution_ms.mean_ms.unwrap() - 300_000.0).abs() < 1e-6
        );
        assert!((pb.first_pass_remote_ci_wait_ms.mean_ms.unwrap() - 150_000.0).abs() < 1e-6);
        assert!((pb.first_pass_peer_review_queue_wait_ms.mean_ms.unwrap() - 90_000.0).abs() < 1e-6);
        assert!((pb.human_wait_ms.mean_ms.unwrap() - 30_000.0).abs() < 1e-6);

        // Exact additive identities across the mixed cohort.
        let rework_sub_sum = pb.rework_active_agent_execution_ms.mean_ms.unwrap()
            + pb.rework_remote_ci_wait_ms.mean_ms.unwrap()
            + pb.rework_peer_review_queue_wait_ms.mean_ms.unwrap();
        assert!((rework_sub_sum - pb.rework_ms.mean_ms.unwrap()).abs() < 1e-6);

        let sampled_mean_lead_time = f64::midpoint(1_000_000.0, 1_800_000.0);
        let eight_bucket_mean_sum = pb.pre_claim_triage_wait_ms.mean_ms.unwrap()
            + pb.pre_claim_backlog_wait_ms.mean_ms.unwrap()
            + pb.first_pass_active_agent_execution_ms.mean_ms.unwrap()
            + pb.first_pass_remote_ci_wait_ms.mean_ms.unwrap()
            + pb.first_pass_peer_review_queue_wait_ms.mean_ms.unwrap()
            + pb.rework_ms.mean_ms.unwrap()
            + pb.human_wait_ms.mean_ms.unwrap()
            + pb.unattributed_gap_ms.mean_ms.unwrap();
        assert!((eight_bucket_mean_sum - sampled_mean_lead_time).abs() < 1e-6);
    }

    #[tokio::test]
    async fn summary_and_throughput_use_close_time_not_update_time_when_merge_time_is_missing() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let closed_at = dt("2026-12-13T12:00:00Z");
        let updated_at = closed_at + Duration::days(1);
        let mut lc = make_merged_lifecycle(
            "octo/alpha",
            1,
            "octo-agent-beatriz[bot]",
            closed_at,
            Some(closed_at - Duration::seconds(10)),
            100_000,
            60_000,
            0,
        );
        lc.merged_at = None;
        lc.updated_at = updated_at;
        store.upsert_issue_lifecycle(&lc).await.unwrap();
        let service = KpisQueryService::new(store);

        for (to, expected) in [(closed_at, 1), (updated_at, 0)] {
            let range = TimeRangeQuery {
                from: Some(to - Duration::hours(1)),
                to: Some(to),
                ..Default::default()
            };
            let summary = service.get_kpis_summary(&range, updated_at).await.unwrap();
            let series = service
                .get_kpis_throughput(
                    &ThroughputQuery {
                        from: range.from,
                        to: range.to,
                        ..Default::default()
                    },
                    updated_at,
                )
                .await
                .unwrap();
            assert_eq!(series.total_merged_prs, expected);
            assert_eq!(series.total_human_merged_prs, expected);
            assert_eq!(summary.merged_prs, series.total_merged_prs);
            assert_eq!(summary.human_merged_prs, series.total_human_merged_prs);
            assert_eq!(
                summary.phase_breakdown.active_agent_execution_ms.count,
                expected
            );
        }
    }

    #[tokio::test]
    async fn throughput_buckets_zero_fills_clips_boundaries_and_matches_human_merge_classification()
    {
        use fabrica_core::telemetry::WorkflowId;
        use fabrica_core::telemetry_api::{
            AgentIssueRole, IssueParticipantRecord, ThroughputBucketUnit,
        };

        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = dt("2026-12-14T12:30:00Z");

        // #1: outside [from, to] in same leading UTC hour bucket (12:15 < 12:30) -> clipped out
        let lc_before = make_merged_lifecycle(
            "octo/alpha",
            1,
            "octo-agent-alejandro[bot]",
            dt("2026-12-13T12:15:00Z"),
            None,
            100_000,
            60_000,
            0,
        );
        // #2: autonomous bot merge in leading partial hour (12:30)
        let lc_auto_bot = make_merged_lifecycle(
            "octo/alpha",
            2,
            "octo-agent-alejandro[bot]",
            dt("2026-12-13T12:30:00Z"),
            None,
            100_000,
            60_000,
            0,
        );
        // #3: human merge via handoff_at even though machine-user agent merged & emitted pr.merged
        let mut lc_handoff = make_merged_lifecycle(
            "octo/alpha",
            3,
            "fabrica-agent-1",
            dt("2026-12-13T15:10:00Z"),
            Some(dt("2026-12-13T15:00:00Z")),
            100_000,
            60_000,
            0,
        );
        lc_handoff.merged_by = Some("fabrica-agent-1".to_string());
        // #4: autonomous GH_TOKEN machine-user merge (merged_by == owner_agent case-insensitive)
        let mut lc_machine_owner = make_merged_lifecycle(
            "octo/alpha",
            4,
            "fabrica-agent-1",
            dt("2026-12-13T15:40:00Z"),
            None,
            100_000,
            60_000,
            0,
        );
        lc_machine_owner.merged_by = Some("  Fabrica-Agent-1 ".to_string());
        // #5: autonomous peer machine-user merge whose pr.merged timestamp lands just past `to`
        let mut lc_machine_peer = make_merged_lifecycle(
            "octo/beta",
            5,
            "fabrica-agent-1",
            dt("2026-12-14T12:30:00Z"),
            None,
            100_000,
            60_000,
            0,
        );
        lc_machine_peer.merged_by = Some("fabrica-agent-2".to_string());
        // #6: manual human merge (no handoff_at, no pr.merged) in custom workflow `security_review`
        let mut lc_human_custom_wf = make_merged_lifecycle(
            "octo/beta",
            6,
            "octo-agent-beatriz[bot]",
            dt("2026-12-14T08:00:00Z"),
            None,
            100_000,
            60_000,
            0,
        );
        lc_human_custom_wf.merged_by = Some("maintainer-tim".to_string());
        // #7: closed without merge -> strictly excluded
        let mut lc_closed = make_untracked_merged_lifecycle(
            "octo/alpha",
            7,
            dt("2026-12-14T09:00:00Z"),
            100_000,
            None,
        );
        lc_closed.status = IssueLifecycleStatus::Closed;
        lc_closed.merged_at = None;
        // #8: outside [from, to] in trailing partial hour (12:45 > 12:30) -> clipped out
        let lc_after = make_merged_lifecycle(
            "octo/alpha",
            8,
            "octo-agent-alejandro[bot]",
            dt("2026-12-14T12:45:00Z"),
            None,
            100_000,
            60_000,
            0,
        );

        for lc in [
            &lc_before,
            &lc_auto_bot,
            &lc_handoff,
            &lc_machine_owner,
            &lc_machine_peer,
            &lc_human_custom_wf,
            &lc_closed,
            &lc_after,
        ] {
            store.upsert_issue_lifecycle(lc).await.unwrap();
        }

        // Participant records: beatriz is reviewer on #2 (must NOT match author filter),
        // and co-author on #4 (MUST match author filter).
        store
            .upsert_issue_participants(&[
                IssueParticipantRecord {
                    repo: "octo/alpha".to_string(),
                    issue_number: 2,
                    issue_trace_id: lc_auto_bot.issue_trace_id.clone(),
                    agent: "octo-agent-beatriz[bot]".to_string(),
                    role: AgentIssueRole::Reviewer,
                    first_seen_at: dt("2026-12-13T12:00:00Z"),
                    last_seen_at: dt("2026-12-13T12:20:00Z"),
                },
                IssueParticipantRecord {
                    repo: "octo/alpha".to_string(),
                    issue_number: 4,
                    issue_trace_id: lc_machine_owner.issue_trace_id.clone(),
                    agent: "octo-agent-beatriz[bot]".to_string(),
                    role: AgentIssueRole::Author,
                    first_seen_at: dt("2026-12-13T15:00:00Z"),
                    last_seen_at: dt("2026-12-13T15:30:00Z"),
                },
            ])
            .await
            .unwrap();

        let mut custom_wf_event = make_event(
            "ev-6-sec",
            "octo/beta",
            "octo-agent-beatriz[bot]",
            events::WORK_CLAIMED,
            Some(6),
            Some(106),
            dt("2026-12-14T07:00:00Z"),
            Map::new(),
        );
        custom_wf_event.workflow = WorkflowId::new("security_review").unwrap();

        store
            .ingest_events(&[
                make_event(
                    "ev-3-merged",
                    "octo/alpha",
                    "fabrica-agent-1",
                    events::PR_MERGED,
                    Some(3),
                    Some(103),
                    dt("2026-12-13T15:10:00Z"),
                    Map::new(),
                ),
                make_event(
                    "ev-5-merged",
                    "octo/beta",
                    "fabrica-agent-2",
                    events::PR_MERGED,
                    Some(5),
                    Some(105),
                    dt("2026-12-14T12:30:02Z"),
                    Map::new(),
                ),
                custom_wf_event,
            ])
            .await
            .unwrap();

        let service = KpisQueryService::new(store);
        let from = dt("2026-12-13T12:30:00Z");
        let to = now;

        // 1. All repos/agents/workflows over rolling 24h -> defaults to Hour (25 buckets, 24.0h rate)
        let all = service
            .get_kpis_throughput(
                &ThroughputQuery {
                    from: Some(from),
                    to: Some(to),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(all.bucket, ThroughputBucketUnit::Hour);
        assert_eq!(all.buckets.len(), 25);
        assert!(all.buckets[0].is_partial);
        assert!(!all.buckets[1].is_partial);
        assert!(all.buckets[24].is_partial);
        // In-range merged PRs: #2(auto), #3(human), #4(auto), #5(auto), #6(human) => 5 total (3 auto, 2 human)
        assert_eq!(all.total_merged_prs, 5);
        assert_eq!(all.total_autonomous_merged_prs, 3);
        assert_eq!(all.total_human_merged_prs, 2);
        let summary = service
            .get_kpis_summary(
                &TimeRangeQuery {
                    from: Some(from),
                    to: Some(to),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(all.total_merged_prs, summary.merged_prs);
        assert_eq!(all.total_human_merged_prs, summary.human_merged_prs);
        assert_eq!(
            all.total_autonomous_merged_prs,
            summary.merged_prs - summary.human_merged_prs
        );
        assert!((all.rate_per_bucket - (5.0 / 24.0)).abs() < 1e-9);
        assert!((all.autonomous_rate_per_bucket - (3.0 / 24.0)).abs() < 1e-9);
        assert!((all.human_rate_per_bucket - (2.0 / 24.0)).abs() < 1e-9);
        // Bucket 15:00Z has #3(human) + #4(auto)
        assert_eq!(all.buckets[3].merged_prs, 2);
        assert_eq!(all.buckets[3].autonomous_merged_prs, 1);
        assert_eq!(all.buckets[3].human_merged_prs, 1);
        // Empty interior bucket is zero-filled
        assert_eq!(all.buckets[1].merged_prs, 0);

        // 2. Agent filter (beatriz): matches #6 (owner) + #4 (author participant), excludes #2 (reviewer)
        let beatriz = service
            .get_kpis_throughput(
                &ThroughputQuery {
                    agent: Some("octo-agent-beatriz[bot]".to_string()),
                    from: Some(from),
                    to: Some(to),
                    bucket: Some(ThroughputBucketUnit::Day),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(beatriz.total_merged_prs, 2);
        assert_eq!(beatriz.total_autonomous_merged_prs, 1);
        assert_eq!(beatriz.total_human_merged_prs, 1);
        assert!((beatriz.rate_per_bucket - 2.0).abs() < 1e-9);

        // 3. Workflow filter: feature_delivery includes legacy rows with no events (#2, #4) + default-wf events (#3, #5)
        //    and excludes security_review-only #6.
        let fd = service
            .get_kpis_throughput(
                &ThroughputQuery {
                    workflow: Some(WorkflowId::feature_delivery()),
                    from: Some(from),
                    to: Some(to),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(fd.total_merged_prs, 4);
        assert_eq!(fd.total_autonomous_merged_prs, 3);
        assert_eq!(fd.total_human_merged_prs, 1);

        let sec = service
            .get_kpis_throughput(
                &ThroughputQuery {
                    workflow: Some(WorkflowId::new("security_review").unwrap()),
                    from: Some(from),
                    to: Some(to),
                    ..Default::default()
                },
                now,
            )
            .await
            .unwrap();
        assert_eq!(sec.total_merged_prs, 1);
        assert_eq!(sec.total_human_merged_prs, 1);

        // 4. Default window when from/to omitted -> [now - 30d, now] with Day bucket
        let default_win = service
            .get_kpis_throughput(&ThroughputQuery::default(), now)
            .await
            .unwrap();
        assert_eq!(default_win.bucket, ThroughputBucketUnit::Day);
        assert_eq!(default_win.from, now - Duration::days(30));
        assert_eq!(default_win.to, now);
        assert_eq!(default_win.buckets.len(), 31);

        // 5. Overflow (> 366 buckets) and inverted range return Validation error
        assert!(matches!(
            service
                .get_kpis_throughput(
                    &ThroughputQuery {
                        from: Some(now - Duration::days(30)),
                        to: Some(now),
                        bucket: Some(ThroughputBucketUnit::Hour),
                        ..Default::default()
                    },
                    now,
                )
                .await
                .unwrap_err(),
            TelemetryStoreError::Validation(_)
        ));
        assert!(matches!(
            service
                .get_kpis_throughput(
                    &ThroughputQuery {
                        from: Some(now),
                        to: Some(from),
                        ..Default::default()
                    },
                    now,
                )
                .await
                .unwrap_err(),
            TelemetryStoreError::Validation(_)
        ));
    }

    #[tokio::test]
    async fn throughput_rejects_unrepresentable_boundary_timestamps_without_panicking() {
        use fabrica_core::telemetry_api::{DEFAULT_THROUGHPUT_WINDOW_DAYS, ThroughputBucketUnit};

        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = KpisQueryService::new(store);
        let now = dt("2026-12-14T12:30:00Z");

        // Lower-bound default lookback subtraction underflow: `to` within 30d of MIN_UTC
        for to_ts in [
            DateTime::<Utc>::MIN_UTC,
            DateTime::<Utc>::MIN_UTC + Duration::days(DEFAULT_THROUGHPUT_WINDOW_DAYS - 1),
        ] {
            let err = service
                .get_kpis_throughput(
                    &ThroughputQuery {
                        from: None,
                        to: Some(to_ts),
                        ..Default::default()
                    },
                    now,
                )
                .await
                .expect_err("default lookback underflow near MIN_UTC must return Validation");
            assert!(
                matches!(err, TelemetryStoreError::Validation(_)),
                "expected Validation for to={to_ts}, got {err:?}"
            );
        }

        // Upper-bound exclusive bucket_end overflow near MAX_UTC (both explicit and default window)
        let max_utc = DateTime::<Utc>::MAX_UTC;
        for (from, bucket) in [
            (Some(max_utc), Some(ThroughputBucketUnit::Hour)),
            (Some(max_utc), Some(ThroughputBucketUnit::Day)),
            (Some(max_utc), Some(ThroughputBucketUnit::Week)),
            (None, None),
        ] {
            let err = service
                .get_kpis_throughput(
                    &ThroughputQuery {
                        from,
                        to: Some(max_utc),
                        bucket,
                        ..Default::default()
                    },
                    now,
                )
                .await
                .expect_err("MAX_UTC bucket end overflow must return Validation");
            assert!(
                matches!(err, TelemetryStoreError::Validation(_)),
                "expected Validation for from={from:?}, bucket={bucket:?}, got {err:?}"
            );
        }
    }
}
