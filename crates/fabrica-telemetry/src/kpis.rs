use chrono::{DateTime, Utc};
use fabrica_core::telemetry::events;
use fabrica_core::telemetry_api::{
    AgentRoleFilter, FleetAgentStatus, IssueLifecycleStatus, IssueLifecycleSummary, IssuesQuery,
    KpisSummaryResponse, PaginationQuery, PhaseBreakdownSummary, TelemetryStore,
    TelemetryStoreError, TimeRangeQuery, TimelineDecompositionInput, compute_duration_distribution,
    compute_fleet_liveness, decompose_issue_timeline,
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

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum MergedPrKey {
    Issue(String, u64),
    Pr(String, u64),
    Event(String),
}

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
            status: None,
            role: agent.map(|_| AgentRoleFilter::Author),
        };
        let lifecycles = collect_all_issue_lifecycles(&*self.store, &lifecycle_query).await?;

        let mut merged_keys: BTreeSet<MergedPrKey> = BTreeSet::new();
        let mut human_merged_keys: BTreeSet<MergedPrKey> = BTreeSet::new();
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
                    merged_keys.insert(merged_pr_key(
                        &rec.repo,
                        rec.issue_number,
                        rec.pr_number,
                        &rec.event_id,
                    ));
                }
                events::PR_MERGED_RECONCILED => {
                    let key =
                        merged_pr_key(&rec.repo, rec.issue_number, rec.pr_number, &rec.event_id);
                    merged_keys.insert(key.clone());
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

        let mut lifecycle_credits_fallback: f64 = 0.0;
        let mut lifecycle_tokens_fallback: u64 = 0;

        for lc in lifecycles {
            if matches!(
                lc.status,
                IssueLifecycleStatus::InProgress
                    | IssueLifecycleStatus::AwaitingReview
                    | IssueLifecycleStatus::AwaitingHumanMerge
            ) {
                active_conwip = active_conwip.saturating_add(1);
                continue;
            }

            if lc.status != IssueLifecycleStatus::Merged {
                continue;
            }

            let effective_merged_ts = lc.merged_at.or(Some(lc.updated_at));
            if !timestamp_in_range(effective_merged_ts, query.from, query.to) {
                continue;
            }

            let key = MergedPrKey::Issue(lc.repo.clone(), lc.issue_number);
            merged_keys.insert(key.clone());
            if lc.handoff_at.is_some() {
                human_merged_keys.insert(key);
            }

            lifecycle_credits_fallback += lc.total_ai_credits;
            lifecycle_tokens_fallback = lifecycle_tokens_fallback
                .saturating_add(lc.total_input_tokens)
                .saturating_add(lc.total_output_tokens);

            let phases = self.resolve_lifecycle_phases(&lc, now).await?;
            if let Some(lt) = phases.lead_time_ms {
                lead_times.push(lt);
            }
            if let Some(ct) = phases.cycle_time_ms {
                cycle_times.push(ct);
            }
            triage_waits.push(phases.pre_claim_triage_wait_ms);
            backlog_waits.push(phases.pre_claim_backlog_wait_ms);
            active_execs.push(phases.active_agent_execution_ms);
            ci_waits.push(phases.remote_ci_wait_ms);
            review_waits.push(phases.peer_review_queue_wait_ms);
            human_waits.push(phases.human_wait_ms);
            unattributed_gaps.push(phases.unattributed_gap_ms);
            reworks.push(phases.rework_ms);
        }

        // Fall back to live fleet snapshot active_issue_count when no active issue_lifecycles
        // have been reconciled yet.
        if active_conwip == 0 {
            let fleet_states = self.store.list_fleet_agents(repo, agent).await?;
            for state in fleet_states {
                if compute_fleet_liveness(&state, now) != FleetAgentStatus::Offline {
                    active_conwip =
                        active_conwip.saturating_add(u64::from(state.active_issue_count));
                }
            }
        }

        if copilot_event_count == 0 {
            total_ai_credits = lifecycle_credits_fallback;
            total_tokens = lifecycle_tokens_fallback;
        }

        let merged_prs = merged_keys.len() as u64;
        let human_merged_prs = human_merged_keys.len() as u64;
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
            },
            escalations_by_reason,
            total_ai_credits,
            credits_per_merge,
            tokens_per_merge,
            active_conwip,
            backlog_row_malformed_count,
            backlog_prerequisite_anomaly_count,
        })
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

        if has_materialized_phases {
            return Ok(ResolvedPhases {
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
            });
        }

        let Some(issue_created_at) = lc.issue_created_at.or(lc.first_claimed_at) else {
            return Ok(ResolvedPhases::default());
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
        })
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
}

async fn collect_all_issue_lifecycles<S: TelemetryStore + ?Sized>(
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

fn normalize_filter(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

fn merged_pr_key(
    repo: &str,
    issue_number: Option<u64>,
    pr_number: Option<u64>,
    event_id: &str,
) -> MergedPrKey {
    if let Some(issue) = issue_number {
        MergedPrKey::Issue(repo.to_string(), issue)
    } else if let Some(pr) = pr_number {
        MergedPrKey::Pr(repo.to_string(), pr)
    } else {
        MergedPrKey::Event(event_id.to_string())
    }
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
}
