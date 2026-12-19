use super::KpisQueryService;
use chrono::{DateTime, Utc};
use fabrica_core::telemetry::events;
use fabrica_core::telemetry_api::{
    DurationDistribution, EventWorkItemFilter, ExecutionDiagnostics, IssueLifecycleSummary,
    PhaseBreakdownSummary, TelemetryStore, TelemetryStoreError, TimelineDecompositionInput,
    compute_duration_distribution, decompose_issue_timeline,
};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct PhaseSamples<'a> {
    lead: Vec<u64>,
    cycle: Vec<u64>,
    tracked: Vec<(&'a IssueLifecycleSummary, ResolvedPhases)>,
}

impl<'a> PhaseSamples<'a> {
    pub(super) fn record(&mut self, lc: &'a IssueLifecycleSummary, phases: ResolvedPhases) {
        self.lead.extend(phases.lead_time_ms);
        self.cycle.extend(phases.cycle_time_ms);
        if has_post_claim_phase_telemetry(&phases) {
            self.tracked.push((lc, phases));
        }
    }

    pub(super) fn lead_time(&self) -> DurationDistribution {
        compute_duration_distribution(&self.lead)
    }

    pub(super) fn cycle_time(&self) -> DurationDistribution {
        compute_duration_distribution(&self.cycle)
    }

    fn distribution(&self, measure: impl Fn(&ResolvedPhases) -> u64) -> DurationDistribution {
        let samples: Vec<_> = self
            .tracked
            .iter()
            .map(|(_, phases)| measure(phases))
            .collect();
        compute_duration_distribution(&samples)
    }

    pub(super) fn wall_clock(&self) -> PhaseBreakdownSummary {
        PhaseBreakdownSummary {
            pre_claim_triage_wait_ms: self.distribution(|p| p.pre_claim_triage_wait_ms),
            pre_claim_backlog_wait_ms: self.distribution(|p| p.pre_claim_backlog_wait_ms),
            active_agent_execution_ms: self.distribution(|p| p.active_agent_execution_ms),
            remote_ci_wait_ms: self.distribution(|p| p.remote_ci_wait_ms),
            peer_review_queue_wait_ms: self.distribution(|p| p.peer_review_queue_wait_ms),
            human_wait_ms: self.distribution(|p| p.human_wait_ms),
            unattributed_gap_ms: self.distribution(|p| p.unattributed_gap_ms),
            rework_ms: self.distribution(|p| p.rework_ms),
            first_pass_active_agent_execution_ms: self.distribution(|p| {
                p.active_agent_execution_ms
                    .saturating_sub(p.rework_active_agent_execution_ms)
            }),
            first_pass_remote_ci_wait_ms: self.distribution(|p| {
                p.remote_ci_wait_ms
                    .saturating_sub(p.rework_remote_ci_wait_ms)
            }),
            first_pass_peer_review_queue_wait_ms: self.distribution(|p| {
                p.peer_review_queue_wait_ms
                    .saturating_sub(p.rework_peer_review_queue_wait_ms)
            }),
            rework_active_agent_execution_ms: self
                .distribution(|p| p.rework_active_agent_execution_ms),
            rework_remote_ci_wait_ms: self.distribution(|p| p.rework_remote_ci_wait_ms),
            rework_peer_review_queue_wait_ms: self
                .distribution(|p| p.rework_peer_review_queue_wait_ms),
            ..Default::default()
        }
    }

    pub(super) async fn breakdown<S: TelemetryStore + ?Sized>(
        &self,
        store: &S,
    ) -> Result<PhaseBreakdownSummary, TelemetryStoreError> {
        let (copilot_llm_ms, local_checks_ms) =
            execution_distributions(store, self.tracked.iter().map(|(lc, _)| *lc)).await?;
        Ok(PhaseBreakdownSummary {
            copilot_llm_ms,
            local_checks_ms,
            ..self.wall_clock()
        })
    }
}

impl From<&IssueLifecycleSummary> for ResolvedPhases {
    fn from(lc: &IssueLifecycleSummary) -> Self {
        Self {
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
        }
    }
}

impl<S: TelemetryStore + ?Sized> KpisQueryService<S> {
    pub(super) async fn resolve_lifecycle_phases(
        &self,
        lc: &IssueLifecycleSummary,
        now: DateTime<Utc>,
    ) -> Result<ResolvedPhases, TelemetryStoreError> {
        let mut materialized = ResolvedPhases::from(lc);
        let has_materialized_phases = has_post_claim_phase_telemetry(&materialized)
            || lc.lead_time_ms.is_some()
            || lc.pre_claim_triage_wait_ms > 0
            || lc.pre_claim_backlog_wait_ms > 0
            || lc.human_wait_ms > 0;

        // Rows from before migration 0004 can have rework without its three subtotals.
        let needs_rework_subtotals_fallback = lc.rework_ms > 0
            && lc.rework_active_agent_execution_ms == 0
            && lc.rework_remote_ci_wait_ms == 0
            && lc.rework_peer_review_queue_wait_ms == 0;
        if has_materialized_phases && !needs_rework_subtotals_fallback {
            return Ok(materialized);
        }

        // If timestamps or events are missing, keep the seven raw phases without
        // counting unattributable rework a second time (ADR 0018 §3.3).
        materialized.rework_ms = 0;
        let Some(issue_created_at) = lc.issue_created_at.or(lc.first_claimed_at) else {
            return Ok(if has_materialized_phases {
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
pub(super) struct ResolvedPhases {
    lead_time_ms: Option<u64>,
    cycle_time_ms: Option<u64>,
    pre_claim_triage_wait_ms: u64,
    pre_claim_backlog_wait_ms: u64,
    pub(super) active_agent_execution_ms: u64,
    remote_ci_wait_ms: u64,
    peer_review_queue_wait_ms: u64,
    pub(super) human_wait_ms: u64,
    unattributed_gap_ms: u64,
    rework_ms: u64,
    rework_active_agent_execution_ms: u64,
    rework_remote_ci_wait_ms: u64,
    rework_peer_review_queue_wait_ms: u64,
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
async fn execution_distributions<'a, S: TelemetryStore + ?Sized>(
    store: &S,
    tracked: impl Iterator<Item = &'a IssueLifecycleSummary>,
) -> Result<(DurationDistribution, DurationDistribution), TelemetryStoreError> {
    let mut traces = BTreeMap::new();
    for lc in tracked {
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
            && lc
                .issue_created_at
                .or(lc.first_claimed_at)
                .is_none_or(|start| event.ts >= start)
            && event.ts <= lc.effective_recency_at()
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
