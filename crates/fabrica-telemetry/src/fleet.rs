use chrono::{DateTime, Duration, Utc};
use fabrica_core::telemetry::{
    HostProfile, LogRecord, RunnerHeartbeatFields, RunnerState, events,
    truncate_error_for_heartbeat,
};
use fabrica_core::telemetry_api::{
    AgentFleetStateRecord, FleetAgentStatus, FleetAgentView, FleetAgentsResponse, TelemetryStore,
    TelemetryStoreError, compute_fleet_liveness,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Minimum lead time (in seconds) required before a strictly newer heartbeat from a
/// different `run_id` can replace an existing non-stopped snapshot for the same
/// `(repo, agent)`.
///
/// Prevents a leftover process from an earlier run (for example, during a container restart
/// overlap or minor clock skew) from overwriting the active run's snapshot, while allowing a
/// restarted run to take over promptly after an ungraceful crash.
///
/// # Determinism and flapping limits
///
/// * Heartbeats from different `run_id`s at the exact same timestamp tie-break
///   deterministically by `run_id` (`record.run_id > prev.run_id`), and batch projection
///   ([`project_fleet_states`] and per-batch ingestion) sorts events chronologically before
///   folding so within-batch results are arrival-order independent.
/// * Across separate ingestion batches, because [`AgentFleetStateRecord`] does not track a
///   run start time or monotonic run generation and [`TelemetryStore::upsert_fleet_state`]
///   enforces monotonic `last_seen_at`, two concurrent runs whose timestamps fall within
///   `RUN_TAKEOVER_GRACE_SECONDS` of each other remain arrival-order sensitive.
/// * This window does not prevent steady flapping if a leftover process continues emitting
///   heartbeats offset by more than `RUN_TAKEOVER_GRACE_SECONDS` from the active run's
///   heartbeats; eliminating flapping completely requires run-start/generation metadata in
///   the heartbeat schema or external process fencing.
pub const RUN_TAKEOVER_GRACE_SECONDS: i64 = 5;

/// Classifies effective fleet liveness deterministically from `agent_fleet_state` and
/// server time `now` per ADR 0007 Section 2.
pub fn classify_fleet_liveness(
    state: &AgentFleetStateRecord,
    now: DateTime<Utc>,
) -> FleetAgentStatus {
    compute_fleet_liveness(state, now)
}

/// Projects a single [`LogRecord`] (`runner.heartbeat` or `runner.stopped`) onto an optional
/// existing [`AgentFleetStateRecord`] for the same `(repo, agent)` key.
///
/// Returns `Some(updated)` when the event advances or replaces the agent's live snapshot, or
/// `None` when the event is unrelated, malformed, strictly older than `existing.last_seen_at`,
/// or an overlapping heartbeat from a different `run_id` within [`RUN_TAKEOVER_GRACE_SECONDS`]
/// of a non-stopped snapshot.
pub fn project_fleet_event(
    existing: Option<&AgentFleetStateRecord>,
    record: &LogRecord,
) -> Option<AgentFleetStateRecord> {
    if record.repo.trim().is_empty() || record.agent.trim().is_empty() {
        return None;
    }

    match record.event.as_str() {
        events::RUNNER_HEARTBEAT => project_heartbeat(existing, record),
        events::RUNNER_STOPPED => project_stopped(existing, record),
        _ => None,
    }
}

fn project_heartbeat(
    existing: Option<&AgentFleetStateRecord>,
    record: &LogRecord,
) -> Option<AgentFleetStateRecord> {
    if let Some(prev) = existing {
        if record.ts < prev.last_seen_at {
            return None;
        }
        if let Some(stopped_at) = prev.stopped_at {
            if record.run_id == prev.run_id && record.ts <= stopped_at {
                return None;
            }
        } else if record.run_id != prev.run_id {
            if record.ts == prev.last_seen_at {
                if record.run_id <= prev.run_id {
                    return None;
                }
            } else if record.ts <= prev.last_seen_at + Duration::seconds(RUN_TAKEOVER_GRACE_SECONDS)
            {
                return None;
            }
        }
    }

    let hb: RunnerHeartbeatFields =
        serde_json::from_value(Value::Object(record.fields.clone())).ok()?;

    let stage_started_at = if hb.state == RunnerState::Active {
        hb.stage_started_at
    } else {
        None
    };

    Some(AgentFleetStateRecord {
        repo: record.repo.clone(),
        agent: record.agent.clone(),
        run_id: record.run_id.clone(),
        runner_version: hb.runner_version,
        host_profile: hb.host_profile,
        reported_state: hb.state,
        workflow: record.workflow.clone(),
        stage: record.stage.clone(),
        stage_started_at,
        issue_number: record.issue_number,
        issue_trace_id: record.issue_trace_id.clone(),
        pr_number: record.pr_number,
        model: hb.model,
        active_issue_count: hb.active_issue_count,
        polling_interval_seconds: hb.polling_interval_seconds,
        heartbeat_interval_seconds: hb.heartbeat_interval_seconds,
        last_error: hb.last_error.map(|e| truncate_error_for_heartbeat(&e)),
        last_seen_at: record.ts,
        stopped_at: None,
    })
}

fn project_stopped(
    existing: Option<&AgentFleetStateRecord>,
    record: &LogRecord,
) -> Option<AgentFleetStateRecord> {
    if let Some(prev) = existing {
        if record.ts < prev.last_seen_at {
            return None;
        }
        // Do not let a stale run_id's simultaneous stop overwrite an active restarted run,
        // and tie-break simultaneous stops from different runs deterministically by run_id.
        if prev.run_id != record.run_id
            && record.ts == prev.last_seen_at
            && (prev.stopped_at.is_none() || record.run_id <= prev.run_id)
        {
            return None;
        }
        let mut next = prev.clone();
        next.run_id.clone_from(&record.run_id);
        next.workflow.clone_from(&record.workflow);
        next.reported_state = RunnerState::Idle;
        next.stage = None;
        next.stage_started_at = None;
        next.last_seen_at = record.ts;
        next.stopped_at = Some(record.ts);
        return Some(next);
    }

    Some(AgentFleetStateRecord {
        repo: record.repo.clone(),
        agent: record.agent.clone(),
        run_id: record.run_id.clone(),
        runner_version: String::new(),
        host_profile: HostProfile {
            os: "unknown".to_string(),
            arch: "unknown".to_string(),
            cpu_count: 0,
            containerized: false,
        },
        reported_state: RunnerState::Idle,
        workflow: record.workflow.clone(),
        stage: None,
        stage_started_at: None,
        issue_number: record.issue_number,
        issue_trace_id: record.issue_trace_id.clone(),
        pr_number: record.pr_number,
        model: None,
        active_issue_count: 0,
        polling_interval_seconds: 0,
        heartbeat_interval_seconds: 0,
        last_error: None,
        last_seen_at: record.ts,
        stopped_at: Some(record.ts),
    })
}

/// Sorts fleet lifecycle events into a deterministic chronological fold order so batch
/// projection does not depend on input arrival order.
pub(crate) fn sort_fleet_events(records: &mut [&LogRecord]) {
    records.sort_by(|a, b| fleet_event_sort_key(a).cmp(&fleet_event_sort_key(b)));
}

fn fleet_event_sort_key(record: &LogRecord) -> (DateTime<Utc>, u8, &str, &str) {
    let kind_rank = match record.event.as_str() {
        events::RUNNER_HEARTBEAT => 0,
        events::RUNNER_STOPPED => 1,
        _ => 2,
    };
    (
        record.ts,
        kind_rank,
        record.run_id.as_str(),
        record.event_id.as_str(),
    )
}

/// Projects a stream of [`LogRecord`] events into deterministic sorted `(repo, agent)`
/// [`AgentFleetStateRecord`] snapshots.
pub fn project_fleet_states(records: &[LogRecord]) -> Vec<AgentFleetStateRecord> {
    let mut ordered: Vec<&LogRecord> = records.iter().collect();
    sort_fleet_events(&mut ordered);

    let mut by_key: BTreeMap<(String, String), AgentFleetStateRecord> = BTreeMap::new();

    for record in ordered {
        let key = (record.repo.clone(), record.agent.clone());
        let existing = by_key.get(&key);
        if let Some(updated) = project_fleet_event(existing, record) {
            by_key.insert(key, updated);
        }
    }

    by_key.into_values().collect()
}

/// Query-time fleet liveness service backed by [`TelemetryStore`].
#[derive(Clone)]
pub struct FleetLivenessService<S: TelemetryStore + ?Sized> {
    store: Arc<S>,
}

impl<S: TelemetryStore + ?Sized> FleetLivenessService<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self { store }
    }

    /// Reads persisted `agent_fleet_state` rows filtered by optional `repo` and `agent` and
    /// classifies effective liveness at `now`, returning views sorted deterministically by
    /// `(repo, agent)`.
    pub async fn list_fleet_agents(
        &self,
        repo: Option<&str>,
        agent: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<FleetAgentsResponse, TelemetryStoreError> {
        let mut states = self.store.list_fleet_agents(repo, agent).await?;
        states.sort_by(|a, b| (&a.repo, &a.agent).cmp(&(&b.repo, &b.agent)));
        let agents = states
            .iter()
            .map(|state| FleetAgentView::from_state(state, now))
            .collect();
        Ok(FleetAgentsResponse { agents })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingestion::TelemetryIngestionService;
    use crate::test_support::{
        InMemoryTelemetryStore, dt, sample_heartbeat_event, sample_stopped_event,
    };
    use chrono::Duration as ChronoDuration;
    use fabrica_core::stage::Stage;
    use fabrica_core::telemetry_api::IngestEventsRequest;

    #[tokio::test]
    async fn projects_all_five_fleet_liveness_states_and_transitions() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(store.clone());
        let fleet = FleetLivenessService::new(store);

        let now = dt("2026-12-11T12:10:00Z");

        // 1. Active agent within stale_threshold (30s interval -> 90s stale threshold)
        let active_ev = sample_heartbeat_event(
            "hb-active",
            "octo/demo",
            "agent-active[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now - ChronoDuration::seconds(45)),
            30,
            now - ChronoDuration::seconds(30),
        );

        // 2. Idle/Draining agent within stale_threshold
        let idle_ev = sample_heartbeat_event(
            "hb-idle",
            "octo/demo",
            "agent-idle[bot]",
            "run-2",
            RunnerState::Draining,
            None,
            None,
            30,
            now - ChronoDuration::seconds(20),
        );

        // 3. Stale agent (past 90s stale_threshold, within 300s offline_threshold)
        let stale_ev = sample_heartbeat_event(
            "hb-stale",
            "octo/demo",
            "agent-stale[bot]",
            "run-3",
            RunnerState::Active,
            Some(Stage::Review),
            Some(now - ChronoDuration::seconds(180)),
            30,
            now - ChronoDuration::seconds(120),
        );

        // 4. Offline agent via explicit runner.stopped
        let offline_hb = sample_heartbeat_event(
            "hb-off",
            "octo/demo",
            "agent-offline-stopped[bot]",
            "run-4",
            RunnerState::Idle,
            None,
            None,
            30,
            now - ChronoDuration::seconds(15),
        );
        let offline_stop = sample_stopped_event(
            "stop-off",
            "octo/demo",
            "agent-offline-stopped[bot]",
            "run-4",
            now - ChronoDuration::seconds(5),
        );

        // 5. Offline agent via timeout (> 300s)
        let offline_timeout = sample_heartbeat_event(
            "hb-timeout",
            "octo/demo",
            "agent-offline-timeout[bot]",
            "run-5",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now - ChronoDuration::seconds(500)),
            30,
            now - ChronoDuration::seconds(301),
        );

        // 6. Unmonitored defensive fallback (heartbeat_interval_seconds == 0)
        let unmonitored_ev = sample_heartbeat_event(
            "hb-unmon",
            "octo/demo",
            "agent-unmonitored[bot]",
            "run-6",
            RunnerState::Idle,
            None,
            None,
            0,
            now - ChronoDuration::seconds(3600),
        );

        ingestion
            .ingest_events(IngestEventsRequest {
                events: vec![
                    active_ev,
                    idle_ev,
                    stale_ev,
                    offline_hb,
                    offline_stop,
                    offline_timeout,
                    unmonitored_ev,
                ],
            })
            .await
            .unwrap();

        let resp = fleet
            .list_fleet_agents(Some("octo/demo"), None, now)
            .await
            .unwrap();
        let statuses: BTreeMap<String, FleetAgentStatus> = resp
            .agents
            .iter()
            .map(|a| (a.agent.clone(), a.status))
            .collect();

        assert_eq!(statuses["agent-active[bot]"], FleetAgentStatus::Active);
        assert_eq!(statuses["agent-idle[bot]"], FleetAgentStatus::Idle);
        assert_eq!(statuses["agent-stale[bot]"], FleetAgentStatus::Stale);
        assert_eq!(
            statuses["agent-offline-stopped[bot]"],
            FleetAgentStatus::Offline
        );
        assert_eq!(
            statuses["agent-offline-timeout[bot]"],
            FleetAgentStatus::Offline
        );
        assert_eq!(
            statuses["agent-unmonitored[bot]"],
            FleetAgentStatus::Unmonitored
        );

        let active_view = resp
            .agents
            .iter()
            .find(|a| a.agent == "agent-active[bot]")
            .unwrap();
        assert_eq!(active_view.elapsed_stage_ms, Some(45_000));
    }

    #[test]
    fn restarted_run_clears_stopped_state_and_ignores_out_of_order_events() {
        let t1 = dt("2026-12-11T12:00:00Z");
        let t2 = dt("2026-12-11T12:01:00Z");
        let t3 = dt("2026-12-11T12:02:00Z");

        let hb1 = sample_heartbeat_event(
            "hb-1",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(t1),
            30,
            t1,
        );
        let stop1 = sample_stopped_event("stop-1", "octo/demo", "agent-a[bot]", "run-1", t2);
        let hb2 = sample_heartbeat_event(
            "hb-2",
            "octo/demo",
            "agent-a[bot]",
            "run-2",
            RunnerState::Idle,
            None,
            None,
            30,
            t3,
        );
        // Late out-of-order stop from run-1 must not clobber run-2
        let late_stop = sample_stopped_event("stop-late", "octo/demo", "agent-a[bot]", "run-1", t2);

        let states = project_fleet_states(&[hb1, stop1, hb2, late_stop]);
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].run_id, "run-2");
        assert_eq!(states[0].stopped_at, None);
        assert_eq!(
            classify_fleet_liveness(&states[0], t3 + ChronoDuration::seconds(10)),
            FleetAgentStatus::Idle
        );
    }

    #[test]
    fn same_timestamp_heartbeat_after_stop_for_same_run_does_not_resurrect_agent() {
        let t = dt("2026-12-11T12:01:00Z");

        let stop = sample_stopped_event("stop-1", "octo/demo", "agent-a[bot]", "run-1", t);
        let same_ts_hb = sample_heartbeat_event(
            "hb-same-ts",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(t),
            30,
            t,
        );

        let states = project_fleet_states(&[stop.clone(), same_ts_hb]);
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].stopped_at, Some(t));
        assert_eq!(
            classify_fleet_liveness(&states[0], t + ChronoDuration::seconds(5)),
            FleetAgentStatus::Offline
        );

        // A distinct restarted run_id at the same timestamp still clears stopped_at.
        let restarted_hb = sample_heartbeat_event(
            "hb-restarted",
            "octo/demo",
            "agent-a[bot]",
            "run-2",
            RunnerState::Idle,
            None,
            None,
            30,
            t,
        );
        let restarted = project_fleet_states(&[stop, restarted_hb]);
        assert_eq!(restarted.len(), 1);
        assert_eq!(restarted[0].run_id, "run-2");
        assert_eq!(restarted[0].stopped_at, None);
        assert_eq!(
            classify_fleet_liveness(&restarted[0], t + ChronoDuration::seconds(5)),
            FleetAgentStatus::Idle
        );
    }

    #[test]
    fn overlapping_different_run_heartbeat_ignored_within_grace_window_and_accepted_after() {
        let t0 = dt("2026-12-11T12:00:00Z");

        let active_run2 = sample_heartbeat_event(
            "hb-run2",
            "octo/demo",
            "agent-a[bot]",
            "run-2",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(t0),
            30,
            t0,
        );

        // Leftover run-1 heartbeat at exact same timestamp must be ignored.
        let overlap_same_ts = sample_heartbeat_event(
            "hb-run1-same",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Idle,
            None,
            None,
            30,
            t0,
        );

        // Leftover run-1 heartbeat within RUN_TAKEOVER_GRACE_SECONDS must also be ignored.
        let overlap_in_grace = sample_heartbeat_event(
            "hb-run1-grace",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Idle,
            None,
            None,
            30,
            t0 + ChronoDuration::seconds(RUN_TAKEOVER_GRACE_SECONDS),
        );

        let states =
            project_fleet_states(&[active_run2.clone(), overlap_same_ts, overlap_in_grace]);
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].run_id, "run-2");
        assert_eq!(states[0].reported_state, RunnerState::Active);
        assert_eq!(states[0].last_seen_at, t0);

        // A genuinely newer run strictly past RUN_TAKEOVER_GRACE_SECONDS replaces the snapshot.
        let takeover_after_grace = sample_heartbeat_event(
            "hb-run3-takeover",
            "octo/demo",
            "agent-a[bot]",
            "run-3",
            RunnerState::Idle,
            None,
            None,
            30,
            t0 + ChronoDuration::seconds(RUN_TAKEOVER_GRACE_SECONDS + 1),
        );

        let taken_over = project_fleet_states(&[active_run2, takeover_after_grace]);
        assert_eq!(taken_over.len(), 1);
        assert_eq!(taken_over[0].run_id, "run-3");
        assert_eq!(taken_over[0].reported_state, RunnerState::Idle);
        assert_eq!(
            taken_over[0].last_seen_at,
            t0 + ChronoDuration::seconds(RUN_TAKEOVER_GRACE_SECONDS + 1)
        );
    }

    #[test]
    fn equal_timestamp_different_runs_tie_break_deterministically_by_run_id() {
        let t0 = dt("2026-12-11T12:00:00Z");

        let hb_run1 = sample_heartbeat_event(
            "hb-run1",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Idle,
            None,
            None,
            30,
            t0,
        );
        let hb_run2 = sample_heartbeat_event(
            "hb-run2",
            "octo/demo",
            "agent-a[bot]",
            "run-2",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(t0),
            30,
            t0,
        );

        // Incremental order 1: run-1 then run-2 -> run-2 wins
        let first_hb1 = project_fleet_event(None, &hb_run1).unwrap();
        let hb_order_1_2 = project_fleet_event(Some(&first_hb1), &hb_run2).unwrap_or(first_hb1);

        // Incremental order 2: run-2 then run-1 -> run-2 still wins
        let first_hb2 = project_fleet_event(None, &hb_run2).unwrap();
        let hb_order_2_1 = project_fleet_event(Some(&first_hb2), &hb_run1).unwrap_or(first_hb2);

        assert_eq!(hb_order_1_2, hb_order_2_1);
        assert_eq!(hb_order_1_2.run_id, "run-2");

        // Same-timestamp stops from different runs also tie-break by run_id.
        let stop_run1 = sample_stopped_event("stop-1", "octo/demo", "agent-a[bot]", "run-1", t0);
        let stop_run2 = sample_stopped_event("stop-2", "octo/demo", "agent-a[bot]", "run-2", t0);

        let first_stop1 = project_fleet_event(None, &stop_run1).unwrap();
        let stop_order_1_2 =
            project_fleet_event(Some(&first_stop1), &stop_run2).unwrap_or(first_stop1);

        let first_stop2 = project_fleet_event(None, &stop_run2).unwrap();
        let stop_order_2_1 =
            project_fleet_event(Some(&first_stop2), &stop_run1).unwrap_or(first_stop2);

        assert_eq!(stop_order_1_2, stop_order_2_1);
        assert_eq!(stop_order_1_2.run_id, "run-2");
    }

    #[tokio::test]
    async fn within_batch_grace_window_projection_is_arrival_order_independent() {
        let t0 = dt("2026-12-11T12:00:00Z");

        let hb_run2 = sample_heartbeat_event(
            "hb-run2",
            "octo/demo",
            "agent-a[bot]",
            "run-2",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(t0),
            30,
            t0,
        );
        let hb_run1_later = sample_heartbeat_event(
            "hb-run1-later",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Idle,
            None,
            None,
            30,
            t0 + ChronoDuration::seconds(3),
        );

        let forward = project_fleet_states(&[hb_run2.clone(), hb_run1_later.clone()]);
        let reversed = project_fleet_states(&[hb_run1_later.clone(), hb_run2.clone()]);
        assert_eq!(forward, reversed);
        assert_eq!(forward.len(), 1);
        assert_eq!(forward[0].run_id, "run-2");
        assert_eq!(forward[0].last_seen_at, t0);

        // Verify TelemetryIngestionService produces the same snapshot regardless of batch order.
        let store_a = Arc::new(InMemoryTelemetryStore::new());
        let store_b = Arc::new(InMemoryTelemetryStore::new());
        TelemetryIngestionService::new(store_a.clone())
            .ingest_events(IngestEventsRequest {
                events: vec![hb_run2.clone(), hb_run1_later.clone()],
            })
            .await
            .unwrap();
        TelemetryIngestionService::new(store_b.clone())
            .ingest_events(IngestEventsRequest {
                events: vec![hb_run1_later, hb_run2],
            })
            .await
            .unwrap();

        let fleet_a = store_a
            .list_fleet_agents(Some("octo/demo"), None)
            .await
            .unwrap();
        let fleet_b = store_b
            .list_fleet_agents(Some("octo/demo"), None)
            .await
            .unwrap();
        assert_eq!(fleet_a, fleet_b);
        assert_eq!(fleet_a[0].run_id, "run-2");
    }

    #[tokio::test]
    async fn filters_fleet_agents_by_repo_and_agent() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(store.clone());
        let fleet = FleetLivenessService::new(store);
        let now = dt("2026-12-11T12:10:00Z");

        let events = vec![
            sample_heartbeat_event(
                "hb-a-1",
                "octo/repo-a",
                "agent-alpha[bot]",
                "run-1",
                RunnerState::Active,
                Some(Stage::Implementation),
                Some(now - ChronoDuration::seconds(20)),
                30,
                now - ChronoDuration::seconds(10),
            ),
            sample_heartbeat_event(
                "hb-a-2",
                "octo/repo-a",
                "agent-beta[bot]",
                "run-2",
                RunnerState::Idle,
                None,
                None,
                30,
                now - ChronoDuration::seconds(10),
            ),
            sample_heartbeat_event(
                "hb-b-1",
                "octo/repo-b",
                "agent-alpha[bot]",
                "run-3",
                RunnerState::Active,
                Some(Stage::Review),
                Some(now - ChronoDuration::seconds(15)),
                30,
                now - ChronoDuration::seconds(5),
            ),
        ];

        ingestion
            .ingest_events(IngestEventsRequest { events })
            .await
            .unwrap();

        let all = fleet.list_fleet_agents(None, None, now).await.unwrap();
        assert_eq!(all.agents.len(), 3);

        let by_repo = fleet
            .list_fleet_agents(Some("octo/repo-a"), None, now)
            .await
            .unwrap();
        assert_eq!(by_repo.agents.len(), 2);
        assert!(by_repo.agents.iter().all(|a| a.repo == "octo/repo-a"));

        let by_agent = fleet
            .list_fleet_agents(None, Some("agent-alpha[bot]"), now)
            .await
            .unwrap();
        assert_eq!(by_agent.agents.len(), 2);
        assert!(
            by_agent
                .agents
                .iter()
                .all(|a| a.agent == "agent-alpha[bot]")
        );
        assert_eq!(by_agent.agents[0].repo, "octo/repo-a");
        assert_eq!(by_agent.agents[1].repo, "octo/repo-b");

        let by_both = fleet
            .list_fleet_agents(Some("octo/repo-b"), Some("agent-alpha[bot]"), now)
            .await
            .unwrap();
        assert_eq!(by_both.agents.len(), 1);
        assert_eq!(by_both.agents[0].repo, "octo/repo-b");
        assert_eq!(by_both.agents[0].agent, "agent-alpha[bot]");
        assert_eq!(by_both.agents[0].status, FleetAgentStatus::Active);
    }
}
