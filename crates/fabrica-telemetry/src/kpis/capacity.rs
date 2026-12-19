use super::{KpisQueryService, normalize_filter};
use crate::lifecycle_queries;
use chrono::{DateTime, Utc};
use fabrica_core::telemetry_api::{
    ActiveWorkSummary, AgentFleetStateRecord, ConwipCapacitySummary, FleetAgentStatus,
    IssueLifecycleStatus, IssueLifecycleSummary, RepoConwipCapacity, TelemetryStore,
    TelemetryStoreError, compute_fleet_liveness,
};
use std::collections::BTreeMap;

pub(super) struct LiveCapacity {
    pub(super) active_work: ActiveWorkSummary,
    pub(super) active_conwip: u64,
    pub(super) conwip_capacity: ConwipCapacitySummary,
}

impl<S: TelemetryStore + ?Sized> KpisQueryService<S> {
    /// Returns the summary's repository-wide capacity without reconstructing active work phases.
    pub async fn get_kpis_conwip(
        &self,
        repo: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<ConwipCapacitySummary, TelemetryStoreError> {
        let repo = normalize_filter(repo);
        let live = lifecycle_queries::live(&*self.store, repo, None).await?;
        let fleet = self.store.list_fleet_agents(repo, None).await?;
        Ok(compute_conwip_capacity(&live, &fleet, now))
    }

    pub(super) async fn live_capacity(
        &self,
        repo: Option<&str>,
        agent: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<LiveCapacity, TelemetryStoreError> {
        let live = lifecycle_queries::live(&*self.store, repo, agent).await?;
        let mut active_work = ActiveWorkSummary::default();
        for lc in &live {
            let count = match lc.status {
                IssueLifecycleStatus::InProgress | IssueLifecycleStatus::AwaitingReview => {
                    &mut active_work.in_progress_count
                }
                IssueLifecycleStatus::AwaitingHumanMerge => {
                    &mut active_work.awaiting_human_merge_count
                }
                IssueLifecycleStatus::Escalated => &mut active_work.escalated_count,
                _ => continue,
            };
            *count = count.saturating_add(1);
            active_work.issue_count = active_work.issue_count.saturating_add(1);
            let phases = self.resolve_lifecycle_phases(lc, now).await?;
            active_work.total_active_agent_execution_ms = active_work
                .total_active_agent_execution_ms
                .saturating_add(phases.active_agent_execution_ms);
            active_work.total_human_wait_ms = active_work
                .total_human_wait_ms
                .saturating_add(phases.human_wait_ms);
        }
        let mut active_conwip = active_work
            .in_progress_count
            .saturating_add(active_work.awaiting_human_merge_count);

        // Capacity is repository-wide even when active work is sliced by author (ADR 0018).
        let repo_live = if agent.is_some() {
            lifecycle_queries::live(&*self.store, repo, None).await?
        } else {
            live
        };
        let repo_fleet_states = self.store.list_fleet_agents(repo, None).await?;
        let conwip_capacity = compute_conwip_capacity(&repo_live, &repo_fleet_states, now);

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

        Ok(LiveCapacity {
            active_work,
            active_conwip,
            conwip_capacity,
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
