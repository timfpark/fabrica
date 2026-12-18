use crate::merges::{MergedPrKey, MergedPrs};
use chrono::{DateTime, Utc};
use fabrica_core::telemetry::{event_fields, events};
use fabrica_core::telemetry_api::{
    AgentActivityResponse, AgentActivityTotals, AgentIssueRole, AgentIssueWorkItem,
    AgentRepoActivitySummary, AgentRoleFilter, AgentRosterSummary, AgentsSummaryResponse,
    FleetAgentStatus, IssueLifecycleStatus, IssueLifecycleSummary, IssuesQuery, PaginationQuery,
    TelemetryStore, TelemetryStoreError, TimeRangeQuery, aggregate_fleet_status,
    compute_fleet_liveness,
};
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const ROSTER_EVENT_NAMES: &[&str] = &[
    events::COPILOT_COMPLETED,
    events::REVIEW_SUBMITTED,
    events::ESCALATION_TRIGGERED,
    events::PR_MERGED,
];

const ACTIVITY_EVENT_NAMES: &[&str] = &[
    events::COPILOT_COMPLETED,
    events::COMMAND_COMPLETED,
    events::REVIEW_SUBMITTED,
    events::ESCALATION_TRIGGERED,
    events::PR_MERGED,
];

#[derive(Default)]
struct RosterAccumulator {
    statuses: Vec<FleetAgentStatus>,
    repos: BTreeSet<String>,
    active_issue_count: u32,
    authored_issues: BTreeSet<(String, u64)>,
    merged_prs: MergedPrs,
    reviews_submitted: u64,
    escalations: u64,
    total_ai_credits: f64,
    last_seen_at: Option<DateTime<Utc>>,
}

impl RosterAccumulator {
    fn observe_seen(&mut self, ts: DateTime<Utc>) {
        self.last_seen_at = Some(match self.last_seen_at {
            Some(existing) if existing >= ts => existing,
            _ => ts,
        });
    }
}

#[derive(Default)]
struct RepoActivityAccumulator {
    authored_issues: BTreeSet<u64>,
    merged_prs: MergedPrs,
    reviews_submitted: u64,
    escalations: u64,
    active_execution_ms: u64,
    total_ai_credits: f64,
    total_input_tokens: u64,
    total_output_tokens: u64,
    last_seen_at: Option<DateTime<Utc>>,
}

impl RepoActivityAccumulator {
    fn observe_seen(&mut self, ts: DateTime<Utc>) {
        self.last_seen_at = Some(match self.last_seen_at {
            Some(existing) if existing >= ts => existing,
            _ => ts,
        });
    }
}

struct ParticipatedIssueAccumulator {
    issue_trace_id: String,
    roles: BTreeSet<AgentIssueRole>,
    last_seen_at: DateTime<Utc>,
}

/// Analytical query service for `GET /v1/agents` and `GET /v1/agents/{agent}/activity`
/// programmed strictly against [`TelemetryStore`] read primitives.
pub struct AgentAnalyticsService<S: TelemetryStore + ?Sized> {
    store: Arc<S>,
}

impl<S: TelemetryStore + ?Sized> AgentAnalyticsService<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self { store }
    }

    // A human merge can occur long after the author's last event. Bound merges by
    // lifecycle recency, independently of the participation window used for work history.
    async fn merged_issues(
        &self,
        range: TimeRangeQuery,
    ) -> Result<Vec<IssueLifecycleSummary>, TelemetryStoreError> {
        let query = IssuesQuery {
            role: range.agent.as_ref().map(|_| AgentRoleFilter::Author),
            range,
            statuses: vec![IssueLifecycleStatus::Merged],
        };
        crate::kpis::collect_all_issue_lifecycles(&*self.store, &query).await
    }

    /// Returns the cross-repo (when `query.repo` is `None`) or single-repo agent roster
    /// grouped by unique agent identity with rolled-up liveness and activity totals.
    pub async fn list_agents(
        &self,
        query: &TimeRangeQuery,
        now: DateTime<Utc>,
    ) -> Result<AgentsSummaryResponse, TelemetryStoreError> {
        let repo = normalize_filter(query.repo.as_deref());
        let effective_query = TimeRangeQuery {
            repo: repo.map(ToString::to_string),
            agent: None,
            from: query.from,
            to: query.to,
        };

        let fleet_states = self.store.list_fleet_agents(repo, None).await?;
        let participants = self
            .store
            .list_issue_participants(&effective_query, None)
            .await?;
        let events = self
            .store
            .list_events_by_names(ROSTER_EVENT_NAMES, &effective_query)
            .await?;

        let mut agents: BTreeMap<String, RosterAccumulator> = BTreeMap::new();

        for state in fleet_states {
            if state.agent.trim().is_empty() {
                continue;
            }
            let status = compute_fleet_liveness(&state, now);
            let acc = agents.entry(state.agent.clone()).or_default();
            acc.statuses.push(status);
            if !state.repo.trim().is_empty() {
                acc.repos.insert(state.repo.clone());
            }
            if status != FleetAgentStatus::Offline {
                acc.active_issue_count = acc
                    .active_issue_count
                    .saturating_add(state.active_issue_count);
            }
            acc.observe_seen(state.last_seen_at);
        }

        for participant in participants {
            if participant.agent.trim().is_empty() {
                continue;
            }
            let acc = agents.entry(participant.agent.clone()).or_default();
            if !participant.repo.trim().is_empty() {
                acc.repos.insert(participant.repo.clone());
            }
            acc.observe_seen(participant.last_seen_at);
            if participant.role == AgentIssueRole::Author {
                acc.authored_issues
                    .insert((participant.repo, participant.issue_number));
            }
        }

        for stored in events {
            let rec = &stored.record;
            if rec.agent.trim().is_empty() {
                continue;
            }
            let acc = agents.entry(rec.agent.clone()).or_default();
            if !rec.repo.trim().is_empty() {
                acc.repos.insert(rec.repo.clone());
            }
            acc.observe_seen(rec.ts);
            match rec.event.as_str() {
                events::COPILOT_COMPLETED => {
                    acc.total_ai_credits += extract_ai_credits(&rec.fields);
                }
                events::REVIEW_SUBMITTED => {
                    acc.reviews_submitted = acc.reviews_submitted.saturating_add(1);
                }
                events::ESCALATION_TRIGGERED => {
                    acc.escalations = acc.escalations.saturating_add(1);
                }
                events::PR_MERGED => {
                    acc.merged_prs
                        .record(MergedPrKey::from_event(rec), rec.pr_number);
                }
                _ => {}
            }
        }

        let merged = self.merged_issues(effective_query).await?;
        let keys = merged
            .iter()
            .map(|lc| (lc.repo.clone(), lc.issue_number))
            .collect();
        let pr_by_issue: BTreeMap<_, _> = merged
            .iter()
            .filter_map(|lc| Some(((lc.repo.as_str(), lc.issue_number), lc.pr_number?)))
            .collect();
        for author in self.store.list_issue_authors_for_keys(&keys).await? {
            if author.agent.trim().is_empty() {
                continue;
            }
            let acc = agents.entry(author.agent).or_default();
            acc.observe_seen(author.last_seen_at);
            acc.repos.insert(author.repo.clone());
            let pr_number = pr_by_issue
                .get(&(author.repo.as_str(), author.issue_number))
                .copied();
            acc.merged_prs.record(
                MergedPrKey::Issue(author.repo, author.issue_number),
                pr_number,
            );
        }
        for lc in merged {
            let Some(owner) = normalize_filter(lc.owner_agent.as_deref()) else {
                continue;
            };
            let acc = agents.entry(owner.to_string()).or_default();
            // Only use lifecycle evidence for owners without any observed agent activity.
            acc.last_seen_at
                .get_or_insert_with(|| lc.handoff_at.unwrap_or_else(|| lc.effective_recency_at()));
            acc.repos.insert(lc.repo.clone());
            acc.merged_prs
                .record(MergedPrKey::Issue(lc.repo, lc.issue_number), lc.pr_number);
        }

        let summaries = agents
            .into_iter()
            .filter_map(|(agent, acc)| {
                let last_seen_at = acc.last_seen_at?;
                Some(AgentRosterSummary {
                    agent,
                    overall_status: aggregate_fleet_status(&acc.statuses),
                    repos: acc.repos.into_iter().collect(),
                    active_issue_count: acc.active_issue_count,
                    authored_issues: acc.authored_issues.len() as u64,
                    merged_prs: acc.merged_prs.count(),
                    reviews_submitted: acc.reviews_submitted,
                    escalations: acc.escalations,
                    total_ai_credits: acc.total_ai_credits,
                    last_seen_at,
                })
            })
            .collect();

        Ok(AgentsSummaryResponse { agents: summaries })
    }

    /// Returns the cross-repo (or single-repo) activity drill-down for a single `agent`.
    pub async fn get_agent_activity(
        &self,
        agent: &str,
        query: &TimeRangeQuery,
        pagination: &PaginationQuery,
        now: DateTime<Utc>,
    ) -> Result<AgentActivityResponse, TelemetryStoreError> {
        let agent = agent.trim();
        if agent.is_empty() {
            return Err(TelemetryStoreError::Validation(
                "agent identifier must not be empty".to_string(),
            ));
        }

        let repo = normalize_filter(query.repo.as_deref());
        let effective_query = TimeRangeQuery {
            repo: repo.map(ToString::to_string),
            agent: Some(agent.to_string()),
            from: query.from,
            to: query.to,
        };

        let fleet_states = crate::fleet::FleetLivenessService::new(self.store.clone())
            .list_fleet_agents(repo, Some(agent), now)
            .await?
            .agents;
        let statuses: Vec<FleetAgentStatus> = fleet_states.iter().map(|s| s.status).collect();
        let overall_status = aggregate_fleet_status(&statuses);

        let participants = self
            .store
            .list_issue_participants(&effective_query, None)
            .await?;
        let activity_events = self
            .store
            .list_events_by_names(ACTIVITY_EVENT_NAMES, &effective_query)
            .await?;
        let events_page = self
            .store
            .list_agent_events(&effective_query, pagination)
            .await?;

        let mut repo_map: BTreeMap<String, RepoActivityAccumulator> = BTreeMap::new();
        for view in &fleet_states {
            if !view.repo.trim().is_empty() {
                repo_map
                    .entry(view.repo.clone())
                    .or_default()
                    .observe_seen(view.last_seen_at);
            }
        }

        let mut participated_issues: BTreeMap<(String, u64), ParticipatedIssueAccumulator> =
            BTreeMap::new();
        for participant in participants {
            if !participant.repo.trim().is_empty() {
                let repo_acc = repo_map.entry(participant.repo.clone()).or_default();
                repo_acc.observe_seen(participant.last_seen_at);
                if participant.role == AgentIssueRole::Author {
                    repo_acc.authored_issues.insert(participant.issue_number);
                }
            }

            let key = (participant.repo, participant.issue_number);
            participated_issues
                .entry(key)
                .and_modify(|existing| {
                    existing.roles.insert(participant.role);
                    if participant.last_seen_at > existing.last_seen_at {
                        existing.last_seen_at = participant.last_seen_at;
                    }
                    if existing.issue_trace_id.trim().is_empty()
                        && !participant.issue_trace_id.trim().is_empty()
                    {
                        existing
                            .issue_trace_id
                            .clone_from(&participant.issue_trace_id);
                    }
                })
                .or_insert_with(|| {
                    let mut roles = BTreeSet::new();
                    roles.insert(participant.role);
                    ParticipatedIssueAccumulator {
                        issue_trace_id: participant.issue_trace_id,
                        roles,
                        last_seen_at: participant.last_seen_at,
                    }
                });
        }

        let mut direct_merged_issues: BTreeSet<(String, u64)> = BTreeSet::new();
        let mut fallback_pr_numbers: BTreeMap<(String, u64), u64> = BTreeMap::new();

        for stored in activity_events {
            let rec = &stored.record;
            if let (Some(issue_number), Some(pr_number)) = (rec.issue_number, rec.pr_number) {
                fallback_pr_numbers.insert((rec.repo.clone(), issue_number), pr_number);
            }
            if rec.repo.trim().is_empty() {
                continue;
            }
            let repo_acc = repo_map.entry(rec.repo.clone()).or_default();
            repo_acc.observe_seen(rec.ts);
            match rec.event.as_str() {
                events::COPILOT_COMPLETED => {
                    repo_acc.total_ai_credits += extract_ai_credits(&rec.fields);
                    if let Some(inp) = rec.fields.get("input_tokens").and_then(Value::as_u64) {
                        repo_acc.total_input_tokens =
                            repo_acc.total_input_tokens.saturating_add(inp);
                    }
                    if let Some(out) = rec.fields.get("output_tokens").and_then(Value::as_u64) {
                        repo_acc.total_output_tokens =
                            repo_acc.total_output_tokens.saturating_add(out);
                    }
                    if let Some(dur) = rec
                        .fields
                        .get(event_fields::DURATION_MS)
                        .and_then(Value::as_u64)
                    {
                        repo_acc.active_execution_ms =
                            repo_acc.active_execution_ms.saturating_add(dur);
                    }
                }
                events::COMMAND_COMPLETED => {
                    let source = rec
                        .fields
                        .get(event_fields::SOURCE)
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if source == "runner_gate"
                        && let Some(dur) = rec
                            .fields
                            .get(event_fields::DURATION_MS)
                            .and_then(Value::as_u64)
                    {
                        repo_acc.active_execution_ms =
                            repo_acc.active_execution_ms.saturating_add(dur);
                    }
                }
                events::REVIEW_SUBMITTED => {
                    repo_acc.reviews_submitted = repo_acc.reviews_submitted.saturating_add(1);
                }
                events::ESCALATION_TRIGGERED => {
                    repo_acc.escalations = repo_acc.escalations.saturating_add(1);
                }
                events::PR_MERGED => {
                    if let Some(issue_number) = rec.issue_number {
                        direct_merged_issues.insert((rec.repo.clone(), issue_number));
                    }
                    repo_acc
                        .merged_prs
                        .record(MergedPrKey::from_event(rec), rec.pr_number);
                }
                _ => {}
            }
        }

        for lc in self.merged_issues(effective_query).await? {
            repo_map
                .entry(lc.repo.clone())
                .or_default()
                .merged_prs
                .record(MergedPrKey::Issue(lc.repo, lc.issue_number), lc.pr_number);
        }

        let mut lifecycles = if participated_issues.is_empty() {
            BTreeMap::new()
        } else {
            let keys: Vec<(String, u64)> = participated_issues.keys().cloned().collect();
            self.store.get_issue_lifecycles_batch(&keys).await?
        };

        let mut recent_issues = Vec::with_capacity(participated_issues.len());
        for ((issue_repo, issue_number), acc) in participated_issues {
            let lifecycle = lifecycles.remove(&(issue_repo.clone(), issue_number));
            let issue_trace_id = lifecycle
                .as_ref()
                .map(|lc| lc.issue_trace_id.clone())
                .unwrap_or(acc.issue_trace_id);
            let status = lifecycle.as_ref().map_or_else(
                || {
                    if direct_merged_issues.contains(&(issue_repo.clone(), issue_number)) {
                        IssueLifecycleStatus::Merged
                    } else {
                        IssueLifecycleStatus::InProgress
                    }
                },
                |lc| lc.status,
            );
            let pr_number = lifecycle.as_ref().and_then(|lc| lc.pr_number).or_else(|| {
                fallback_pr_numbers
                    .get(&(issue_repo.clone(), issue_number))
                    .copied()
            });
            let updated_at = lifecycle.as_ref().map_or(
                acc.last_seen_at,
                IssueLifecycleSummary::effective_recency_at,
            );

            recent_issues.push(AgentIssueWorkItem {
                repo: issue_repo,
                issue_number,
                issue_trace_id,
                roles: acc.roles.into_iter().collect(),
                status,
                pr_number,
                updated_at,
            });
        }

        recent_issues.sort_by(|a, b| {
            (
                Reverse(a.updated_at),
                a.repo.as_str(),
                Reverse(a.issue_number),
            )
                .cmp(&(
                    Reverse(b.updated_at),
                    b.repo.as_str(),
                    Reverse(b.issue_number),
                ))
        });

        let mut totals = AgentActivityTotals::default();
        let repos: Vec<AgentRepoActivitySummary> = repo_map
            .into_iter()
            .map(|(repo_name, acc)| {
                let summary = AgentRepoActivitySummary {
                    repo: repo_name,
                    authored_issues: acc.authored_issues.len() as u64,
                    merged_prs: acc.merged_prs.count(),
                    reviews_submitted: acc.reviews_submitted,
                    escalations: acc.escalations,
                    active_execution_ms: acc.active_execution_ms,
                    total_ai_credits: acc.total_ai_credits,
                    total_input_tokens: acc.total_input_tokens,
                    total_output_tokens: acc.total_output_tokens,
                    last_seen_at: acc.last_seen_at,
                };
                totals.authored_issues = totals
                    .authored_issues
                    .saturating_add(summary.authored_issues);
                totals.merged_prs = totals.merged_prs.saturating_add(summary.merged_prs);
                totals.reviews_submitted = totals
                    .reviews_submitted
                    .saturating_add(summary.reviews_submitted);
                totals.escalations = totals.escalations.saturating_add(summary.escalations);
                totals.active_execution_ms = totals
                    .active_execution_ms
                    .saturating_add(summary.active_execution_ms);
                totals.total_ai_credits += summary.total_ai_credits;
                totals.total_input_tokens = totals
                    .total_input_tokens
                    .saturating_add(summary.total_input_tokens);
                totals.total_output_tokens = totals
                    .total_output_tokens
                    .saturating_add(summary.total_output_tokens);
                summary
            })
            .collect();

        Ok(AgentActivityResponse {
            agent: agent.to_string(),
            overall_status,
            fleet_states,
            repos,
            totals,
            recent_issues,
            recent_events: events_page.events,
            next_cursor: events_page.next_cursor,
        })
    }
}

fn normalize_filter(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

fn extract_ai_credits(fields: &serde_json::Map<String, Value>) -> f64 {
    fields
        .get("ai_credits")
        .or_else(|| fields.get("credits"))
        .and_then(Value::as_f64)
        .filter(|credits| credits.is_finite() && *credits >= 0.0)
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests;
