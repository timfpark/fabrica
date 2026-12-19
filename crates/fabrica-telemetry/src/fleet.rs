use crate::stream::TelemetryEventHub;
use chrono::{DateTime, Utc};
use fabrica_core::escalations::{
    FleetEscalationPage, FleetEscalationQuery, FleetEscalationSummary, FleetEscalations,
};
use fabrica_core::telemetry_api::{
    AgentFleetStateRecord, FleetAgentStatus, FleetAgentView, FleetAgentsResponse, PaginationQuery,
    TelemetryStore, TelemetryStoreError, compute_fleet_liveness,
};
pub use fabrica_core::telemetry_api::{
    RUN_TAKEOVER_GRACE_SECONDS, UNKNOWN_RUNNER_VERSION, project_fleet_event, project_fleet_events,
    project_fleet_states, sort_fleet_events, unknown_host_profile,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Debug, Default)]
pub(crate) struct PublishedAgents {
    // A published absence is distinct from an agent the hub has never published.
    views: BTreeMap<String, Option<(FleetEscalationSummary, u64)>>,
    refresh: BTreeSet<String>,
    refresh_all: bool,
}

pub(crate) type PublishedFleet = BTreeMap<String, PublishedAgents>;

fn project_view(
    state: &AgentFleetStateRecord,
    now: DateTime<Utc>,
    escalations: &mut FleetEscalations,
) -> FleetAgentView {
    let mut view = FleetAgentView::from_state(state, now);
    if let Some((summary, count)) = escalations.remove(&(state.repo.clone(), state.agent.clone())) {
        view.escalation = Some(summary);
        view.outstanding_escalation_count = count;
    }
    view
}

/// Compare projections, not event actors: completion can be reported by another
/// runner and a new trigger can transfer work away from the original agent.
#[derive(Default)]
pub(crate) struct FleetChanges {
    repos: BTreeMap<String, RepoChanges>,
}

#[derive(Default)]
struct RepoChanges {
    before: Option<FleetEscalations>,
    seq: Option<i64>,
    heartbeats: BTreeMap<String, Option<i64>>,
}

struct FleetSnapshot {
    escalations: FleetEscalations,
    updates: BTreeMap<String, Option<i64>>,
    states: Vec<AgentFleetStateRecord>,
}

struct SnapshotFailure {
    operation: &'static str,
    agents: Option<BTreeSet<String>>,
}

impl SnapshotFailure {
    fn warn(&self, attempt: u8, action: &str) {
        // Neither store errors nor caller-provided identifiers are safe to log.
        eprintln!(
            "{}",
            serde_json::json!({
                "level": "warn",
                "event": "telemetry.fleet_publish_failed",
                "operation": self.operation,
                "attempt": attempt,
                "action": action,
            })
        );
    }
}

impl RepoChanges {
    async fn snapshot<S: TelemetryStore + ?Sized>(
        &self,
        store: &S,
        repo: &str,
        latest: &PublishedAgents,
    ) -> Result<FleetSnapshot, SnapshotFailure> {
        let agent = if self.heartbeats.len() == 1 && self.before.is_none() {
            self.heartbeats.keys().next().map(String::as_str)
        } else {
            None
        };
        let escalations = store
            .list_fleet_escalations(Some(repo), agent)
            .await
            .map_err(|_| SnapshotFailure {
                operation: "list_fleet_escalations",
                agents: self
                    .before
                    .is_none()
                    .then(|| self.heartbeats.keys().cloned().collect()),
            })?;
        let mut updates = self.heartbeats.clone();
        let refresh_all = self.before.is_some() && latest.refresh_all;
        if let Some(before) = &self.before
            && !refresh_all
        {
            // A concurrent publisher may have shown a different projection even
            // if this write restored `before`. Include removals and transfers.
            for agent in before
                .keys()
                .chain(escalations.keys())
                .map(|(_, agent)| agent)
                .chain(latest.views.keys())
                .chain(&latest.refresh)
            {
                let key = (repo.to_owned(), agent.clone());
                let baseline = latest
                    .views
                    .get(agent)
                    .map_or_else(|| before.get(&key), Option::as_ref);
                if latest.refresh.contains(agent) || baseline != escalations.get(&key) {
                    let seq = updates.entry(agent.clone()).or_default();
                    *seq = (*seq).max(self.seq);
                }
            }
        }
        let states = if updates.is_empty() && !refresh_all {
            Vec::new()
        } else {
            store
                .list_fleet_agents(Some(repo), agent)
                .await
                .map_err(|_| SnapshotFailure {
                    operation: "list_fleet_agents",
                    agents: (!refresh_all).then(|| updates.keys().cloned().collect()),
                })?
        };
        if refresh_all {
            for state in &states {
                let seq = updates.entry(state.agent.clone()).or_default();
                *seq = (*seq).max(self.seq);
            }
        }
        Ok(FleetSnapshot {
            escalations,
            updates,
            states,
        })
    }
}

impl FleetChanges {
    pub(crate) async fn watch<S: TelemetryStore + ?Sized>(
        &mut self,
        store: &S,
        repo: &str,
    ) -> Result<(), TelemetryStoreError> {
        let changes = self.repos.entry(repo.to_owned()).or_default();
        if changes.before.is_none() {
            changes.before = Some(store.list_fleet_escalations(Some(repo), None).await?);
        }
        Ok(())
    }

    pub(crate) fn advance(&mut self, repo: &str, seq: i64) {
        if let Some(changes) = self.repos.get_mut(repo) {
            changes.seq = changes.seq.max(Some(seq));
        }
    }

    pub(crate) fn heartbeat(&mut self, state: &AgentFleetStateRecord, seq: Option<i64>) {
        self.repos
            .entry(state.repo.clone())
            .or_default()
            .heartbeats
            .insert(state.agent.clone(), seq);
    }

    pub(crate) async fn publish<S: TelemetryStore + ?Sized>(
        self,
        store: &S,
        hub: &TelemetryEventHub,
    ) {
        for (repo, changes) in self.repos {
            // Read committed snapshots under the hub lock so concurrent publishers
            // cannot send a previously read, stale view after a newer one.
            let mut published = hub.fleet_publish.lock().await;
            if hub.subscriber_count() == 0 {
                // A later subscriber starts from REST, not the previous audience's views.
                published.clear();
                return;
            }
            let latest = published.entry(repo.clone()).or_default();
            let mut result = changes.snapshot(store, &repo, latest).await;
            if let Err(failure) = result {
                failure.warn(1, "retry");
                result = changes.snapshot(store, &repo, latest).await;
            }
            let mut snapshot = match result {
                Ok(snapshot) => snapshot,
                Err(failure) => {
                    failure.warn(2, "resync");
                    // REST can show a state between an overlapping watch's reads.
                    // Neither the old broadcast nor `before` is then a safe baseline.
                    match &failure.agents {
                        Some(agents) => latest.refresh.extend(agents.iter().cloned()),
                        None => latest.refresh_all = true,
                    }
                    let seq = changes
                        .seq
                        .max(changes.heartbeats.values().copied().flatten().max());
                    hub.publish_fleet_resync(seq, repo, failure.agents);
                    continue;
                }
            };
            let now = Utc::now();
            for state in snapshot.states {
                let Some(&seq) = snapshot.updates.get(&state.agent) else {
                    continue;
                };
                let view = project_view(&state, now, &mut snapshot.escalations);
                let projection = view
                    .escalation
                    .clone()
                    .map(|e| (e, view.outstanding_escalation_count));
                if !hub.publish_fleet_updated(seq, view) {
                    published.clear();
                    return;
                }
                latest.refresh.remove(&state.agent);
                latest.views.insert(state.agent, projection);
            }
            if changes.before.is_some() {
                latest.refresh_all = false;
            }
        }
    }
}

/// Classifies effective fleet liveness deterministically from `agent_fleet_state` and
/// server time `now` per ADR 0007 Section 2.
pub fn classify_fleet_liveness(
    state: &AgentFleetStateRecord,
    now: DateTime<Utc>,
) -> FleetAgentStatus {
    compute_fleet_liveness(state, now)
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

    pub async fn page_fleet_escalations(
        &self,
        repo: &str,
        agent: &str,
        pagination: &PaginationQuery,
    ) -> Result<FleetEscalationPage, TelemetryStoreError> {
        let query = FleetEscalationQuery::new(repo, agent, pagination)?;
        self.store.page_fleet_escalations(query).await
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
        let mut escalations = self.store.list_fleet_escalations(repo, agent).await?;
        states.sort_by(|a, b| (&a.repo, &a.agent).cmp(&(&b.repo, &b.agent)));
        let agents = states
            .iter()
            .map(|state| project_view(state, now, &mut escalations))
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
    use fabrica_core::telemetry::RunnerState;
    use fabrica_core::telemetry_api::IngestEventsRequest;
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn failed_fleet_read_retries_before_acknowledging_without_another_heartbeat() {
        use crate::stream::StreamNotification;
        use crate::test_support::sample_log_record;
        use fabrica_core::telemetry::events;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let ingestion = TelemetryIngestionService::new(store.clone()).with_event_hub(hub.clone());
        let now = dt("2026-12-11T12:00:00Z");
        let trigger = sample_log_record("trigger", events::ESCALATION_TRIGGERED, now);
        let heartbeat = sample_heartbeat_event(
            "initial",
            &trigger.repo,
            &trigger.agent,
            "run",
            RunnerState::Idle,
            None,
            None,
            30,
            now,
        );
        ingestion
            .ingest_events(IngestEventsRequest {
                events: vec![heartbeat],
            })
            .await
            .unwrap();
        // Subscribe after the heartbeat: there is no previous broadcast baseline.
        let mut rx = hub.subscribe();
        let request = IngestEventsRequest {
            events: vec![trigger],
        };
        store.fail_fleet_agent_reads(1);
        assert_eq!(
            ingestion
                .ingest_events(request.clone())
                .await
                .unwrap()
                .accepted,
            1
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(StreamNotification::TelemetryEvent(_))
        ));
        let StreamNotification::FleetUpdated { seq, view } = rx.try_recv().unwrap() else {
            panic!("expected the committed Fleet view");
        };
        assert_eq!(seq, Some(2));
        assert_eq!(view.escalation.unwrap().event_id, "trigger");
        assert_eq!(
            ingestion.ingest_events(request).await.unwrap().duplicates,
            1
        );
        assert!(rx.is_empty());
    }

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
