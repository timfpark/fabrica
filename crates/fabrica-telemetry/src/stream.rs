use axum::response::sse::Event;
use chrono::{DateTime, Utc};
use fabrica_core::telemetry::LogRecord;
use fabrica_core::telemetry_api::{
    FleetAgentView, IssueLifecycleSummary, StoredTelemetryEvent, TelemetryStore,
};
use fabrica_core::webhook::{GitHubWakeup, SSE_EVENT_GITHUB_WAKEUP};
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::MissedTickBehavior;
use utoipa::ToSchema;

/// Default bounded replay window for `Last-Event-ID` reconnection replay per ADR 0007 Section 6.
pub const DEFAULT_REPLAY_WINDOW: usize = 1_000;

/// Default SSE keep-alive heartbeat interval per ADR 0007 Section 6 and ADR 0008 Section 3.
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// Default in-memory broadcast channel capacity for live SSE change notifications.
pub const DEFAULT_STREAM_CHANNEL_CAPACITY: usize = 1_024;

/// Per-subscriber outbound SSE frame buffer capacity.
const SUBSCRIBER_MPSC_CAPACITY: usize = 256;

pub const SSE_EVENT_FLEET_UPDATED: &str = "fleet.updated";
pub const SSE_EVENT_LIFECYCLE_UPDATED: &str = "lifecycle.updated";
pub const SSE_EVENT_TELEMETRY_EVENT: &str = "telemetry.event";
pub const SSE_EVENT_STREAM_HEARTBEAT: &str = "stream.heartbeat";
pub const SSE_EVENT_STREAM_RESYNC_REQUIRED: &str = "stream.resync_required";

pub const RESYNC_REASON_INVALID_LAST_EVENT_ID: &str = "invalid_last_event_id";
pub const RESYNC_REASON_REPLAY_WINDOW_EXCEEDED: &str = "replay_window_exceeded";
pub const RESYNC_REASON_REPLAY_STORE_ERROR: &str = "replay_store_error";
pub const RESYNC_REASON_STREAM_LAGGED: &str = "stream_lagged";
pub const RESYNC_REASON_PROJECTION_TOPIC_RECONNECT: &str = "projection_topic_reconnect";
pub const RESYNC_REASON_FLEET_PUBLISH_FAILED: &str = "fleet_publish_failed";

/// SSE `fleet.updated` payload emitted when an agent's live fleet snapshot changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FleetUpdatedEvent {
    pub agent: FleetAgentView,
}

/// SSE `lifecycle.updated` payload emitted when the GitHub timeline reconciler materializes
/// or updates an issue lifecycle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct LifecycleUpdatedEvent {
    pub lifecycle: IssueLifecycleSummary,
}

/// SSE `telemetry.event` payload carrying a persisted telemetry event and its store sequence
/// number.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TelemetryStreamEvent {
    pub seq: i64,
    pub record: LogRecord,
}

/// SSE `stream.heartbeat` keep-alive frame emitted periodically so reverse proxies do not drop
/// idle connections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StreamHeartbeatEvent {
    pub server_time: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seq: Option<i64>,
}

/// SSE `stream.resync_required` requests a full REST snapshot refresh after a replay or
/// live delivery failure, an invalid `Last-Event-ID`, or a projection topic reconnect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StreamResyncRequiredEvent {
    /// Machine-readable resync trigger (`invalid_last_event_id`, `replay_window_exceeded`,
    /// `replay_store_error`, `stream_lagged`, `projection_topic_reconnect`, or `fleet_publish_failed`).
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_event_id: Option<i64>,
    pub replay_window: usize,
}

/// Dashboard topics or the standalone, live-only `wakeups` subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamTopics {
    pub fleet: bool,
    pub lifecycle: bool,
    pub events: bool,
    pub wakeups: bool,
}

impl Default for StreamTopics {
    fn default() -> Self {
        Self::all()
    }
}

impl StreamTopics {
    /// All dashboard topics. Private wakeups are never implicit.
    pub const fn all() -> Self {
        Self {
            fleet: true,
            lifecycle: true,
            events: true,
            wakeups: false,
        }
    }

    /// Returns `true` when any live projection topic (`fleet` or `lifecycle`) is subscribed.
    pub const fn has_projection_topics(&self) -> bool {
        self.fleet || self.lifecycle
    }

    /// Omitted or empty values default to all three dashboard topics.
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        let Some(raw) = raw else {
            return Ok(Self::all());
        };
        if raw.trim() == "wakeups" {
            return Ok(Self {
                fleet: false,
                lifecycle: false,
                events: false,
                wakeups: true,
            });
        }
        let mut fleet = false;
        let mut lifecycle = false;
        let mut events = false;
        let mut any = false;

        for part in raw.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            any = true;
            match trimmed {
                "fleet" => fleet = true,
                "lifecycle" => lifecycle = true,
                "events" => events = true,
                "wakeups" => return Err("wakeups must be the only stream topic".into()),
                other => {
                    return Err(format!(
                        "unknown stream topic '{other}'; expected fleet, lifecycle, events or standalone wakeups"
                    ));
                }
            }
        }

        if !any {
            return Ok(Self::all());
        }

        Ok(Self {
            fleet,
            lifecycle,
            events,
            wakeups: false,
        })
    }
}

/// Subscription filter applied to replayed and live SSE frames.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamFilter {
    pub topics: StreamTopics,
    pub repo: Option<String>,
    pub agent: Option<String>,
}

impl StreamFilter {
    fn matches_repo(&self, repo: &str) -> bool {
        self.repo.as_deref().is_none_or(|target| target == repo)
    }

    fn matches_agent(&self, agent: &str) -> bool {
        self.agent.as_deref().is_none_or(|target| target == agent)
    }

    fn matches_optional_agent(&self, agent: Option<&str>) -> bool {
        self.agent
            .as_deref()
            .is_none_or(|target| agent == Some(target))
    }
}

/// Live change notification broadcast from ingestion and reconciliation services to SSE
/// subscribers without coupling core services to HTTP transport.
#[derive(Debug, Clone)]
pub enum StreamNotification {
    TelemetryEvent(StoredTelemetryEvent),
    FleetUpdated {
        seq: Option<i64>,
        view: Box<FleetAgentView>,
    },
    FleetResyncRequired {
        seq: Option<i64>,
        repo: String,
        /// None when a failed escalation read prevents identifying the affected agents.
        agents: Option<Arc<BTreeSet<String>>>,
    },
    LifecycleUpdated {
        seq: Option<i64>,
        lifecycle: IssueLifecycleSummary,
    },
}

/// Lightweight in-process broadcast hub connecting telemetry producers
/// ([`crate::TelemetryIngestionService`] and [`crate::GitHubTimelineReconciler`]) to live
/// `GET /v1/stream/events` subscribers.
#[derive(Debug, Clone)]
pub struct TelemetryEventHub {
    tx: broadcast::Sender<StreamNotification>,
    // A burst of hints must not evict dashboard events or cause lag in another repository.
    wakeups: Arc<Mutex<BTreeMap<String, broadcast::Sender<GitHubWakeup>>>>,
    capacity: usize,
    pub(crate) fleet_publish: Arc<tokio::sync::Mutex<crate::fleet::PublishedFleet>>,
}

impl Default for TelemetryEventHub {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryEventHub {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_STREAM_CHANNEL_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        let (tx, _) = broadcast::channel(capacity);
        Self {
            tx,
            wakeups: Arc::default(),
            capacity,
            fleet_publish: Arc::default(),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<StreamNotification> {
        self.tx.subscribe()
    }

    /// Dashboard subscribers only; private hints do not require fleet projections.
    pub fn subscriber_count(&self) -> usize {
        self.tx.receiver_count()
    }

    /// Publish only after committing a new receipt. Hints with no listeners are discarded.
    pub fn publish_wakeup(&self, hint: GitHubWakeup) {
        let sender = self.wakeups.lock().unwrap().get(&hint.repo).cloned();
        if let Some(sender) = sender {
            let _ = sender.send(hint);
        }
    }

    pub(crate) fn spawn_wakeup_stream(
        &self,
        repo: String,
        heartbeat_interval: Duration,
        mut shutdown: Option<watch::Receiver<bool>>,
    ) -> MpscSseStream {
        let mut hints = self
            .wakeups
            .lock()
            .unwrap()
            .entry(repo.clone())
            .or_insert_with(|| broadcast::channel(self.capacity).0)
            .subscribe();
        let wakeups = Arc::downgrade(&self.wakeups);
        let (tx, rx) = mpsc::channel(SUBSCRIBER_MPSC_CAPACITY);
        tokio::spawn(async move {
            let mut heartbeat = heartbeat_timer(heartbeat_interval);
            loop {
                let frame = tokio::select! {
                    biased;
                    () = wait_for_shutdown(&mut shutdown) => break,
                    () = tx.closed() => break,
                    _ = heartbeat.tick() => build_heartbeat_event(Utc::now(), None),
                    recv = hints.recv() => match recv {
                        Ok(hint) => Event::default()
                            .event(SSE_EVENT_GITHUB_WAKEUP)
                            .json_data(hint).expect("GitHubWakeup serialization"),
                        Err(broadcast::error::RecvError::Lagged(_)) =>
                            build_resync_event(RESYNC_REASON_STREAM_LAGGED, None, 0, None),
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                };
                if !send_frame_or_shutdown(&tx, frame, &mut shutdown).await {
                    break;
                }
            }
            drop(hints);
            let Some(wakeups) = wakeups.upgrade() else {
                return;
            };
            let mut channels = wakeups.lock().unwrap();
            if channels
                .get(&repo)
                .is_some_and(|sender| sender.receiver_count() == 0)
            {
                channels.remove(&repo);
            }
        });
        MpscSseStream { rx }
    }

    pub fn publish_telemetry_event(&self, event: StoredTelemetryEvent) {
        let _ = self.tx.send(StreamNotification::TelemetryEvent(event));
    }

    /// Returns false if the last subscriber disconnected before the broadcast.
    pub fn publish_fleet_updated(&self, seq: Option<i64>, view: FleetAgentView) -> bool {
        self.tx
            .send(StreamNotification::FleetUpdated {
                seq,
                view: Box::new(view),
            })
            .is_ok()
    }

    pub(crate) fn publish_fleet_resync(
        &self,
        seq: Option<i64>,
        repo: String,
        agents: Option<BTreeSet<String>>,
    ) {
        let _ = self.tx.send(StreamNotification::FleetResyncRequired {
            seq,
            repo,
            agents: agents.map(Arc::new),
        });
    }

    pub fn publish_lifecycle_updated(&self, seq: Option<i64>, lifecycle: IssueLifecycleSummary) {
        let _ = self
            .tx
            .send(StreamNotification::LifecycleUpdated { seq, lifecycle });
    }
}

/// Parsed `Last-Event-ID` header value for SSE reconnection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParsedLastEventId {
    None,
    Valid(i64),
    Invalid,
}

pub(crate) fn parse_last_event_id(raw: Option<&str>) -> ParsedLastEventId {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return ParsedLastEventId::None;
    };
    match raw.parse::<i64>() {
        Ok(seq) if seq >= 0 => ParsedLastEventId::Valid(seq),
        _ => ParsedLastEventId::Invalid,
    }
}

/// Minimal `futures_core::Stream` adapter over a bounded Tokio `mpsc::Receiver` for Axum SSE.
pub(crate) struct MpscSseStream {
    rx: mpsc::Receiver<Result<Event, Infallible>>,
}

impl Stream for MpscSseStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// Spawns the per-connection SSE replay and live-tailing task and returns the stream adapter.
///
/// Subscribes to `hub` synchronously **before** querying `store.list_events_after_seq` so
/// events committed concurrently with replay are buffered in the broadcast receiver and then
/// deduplicated by `replay_cutoff_seq` for a race-free handoff.
pub(crate) fn spawn_sse_stream(
    store: Arc<dyn TelemetryStore>,
    hub: &TelemetryEventHub,
    filter: StreamFilter,
    last_event_id: ParsedLastEventId,
    replay_window: usize,
    heartbeat_interval: Duration,
    mut shutdown: Option<watch::Receiver<bool>>,
) -> MpscSseStream {
    let mut broadcast_rx = hub.subscribe();
    let (tx, rx) = mpsc::channel(SUBSCRIBER_MPSC_CAPACITY);

    tokio::spawn(async move {
        if shutdown.as_ref().is_some_and(|rx| *rx.borrow()) {
            return;
        }

        let mut replay_cutoff_seq: Option<i64> = None;
        let mut initial_watermark: Option<i64> = None;
        let mut last_emitted_seq: Option<i64> = None;

        match last_event_id {
            ParsedLastEventId::None => {
                let latest_seq = tokio::select! {
                    biased;
                    () = wait_for_shutdown(&mut shutdown) => return,
                    res = store.latest_event_seq() => res,
                };
                if let Ok(seq) = latest_seq
                    && seq >= 0
                {
                    initial_watermark = Some(seq);
                }
            }
            ParsedLastEventId::Invalid => {
                let latest_seq = tokio::select! {
                    biased;
                    () = wait_for_shutdown(&mut shutdown) => return,
                    res = store.latest_event_seq() => res,
                };
                if let Ok(seq) = latest_seq
                    && seq >= 0
                {
                    last_emitted_seq = Some(seq);
                }
                let frame = build_resync_event(
                    RESYNC_REASON_INVALID_LAST_EVENT_ID,
                    None,
                    replay_window,
                    last_emitted_seq,
                );
                if !send_frame_or_shutdown(&tx, frame, &mut shutdown).await {
                    return;
                }
            }
            ParsedLastEventId::Valid(after_seq) => {
                let fetch_limit = replay_window.saturating_add(1);
                let replay_result = tokio::select! {
                    biased;
                    () = wait_for_shutdown(&mut shutdown) => return,
                    res = store.list_events_after_seq(
                        filter.repo.as_deref(),
                        filter.agent.as_deref(),
                        after_seq,
                        fetch_limit,
                    ) => res,
                };
                match replay_result {
                    Ok(replayed) if replayed.len() > replay_window => {
                        let latest_seen =
                            replayed.last().map_or(after_seq, |e| e.seq).max(after_seq);
                        let latest_seq = tokio::select! {
                            biased;
                            () = wait_for_shutdown(&mut shutdown) => return,
                            res = store.latest_event_seq() => res,
                        };
                        let resync_watermark = latest_seq
                            .ok()
                            .filter(|&seq| seq >= 0)
                            .map_or(latest_seen, |seq| seq.max(latest_seen));
                        replay_cutoff_seq = Some(resync_watermark);
                        last_emitted_seq = Some(resync_watermark);
                        let frame = build_resync_event(
                            RESYNC_REASON_REPLAY_WINDOW_EXCEEDED,
                            Some(after_seq),
                            replay_window,
                            Some(resync_watermark),
                        );
                        if !send_frame_or_shutdown(&tx, frame, &mut shutdown).await {
                            return;
                        }
                    }
                    Ok(replayed) => {
                        let mut max_seq = after_seq;
                        for stored in replayed {
                            if stored.seq > max_seq {
                                max_seq = stored.seq;
                            }
                            if filter.topics.events {
                                let frame = build_telemetry_event(&stored, max_seq);
                                if !send_frame_or_shutdown(&tx, frame, &mut shutdown).await {
                                    return;
                                }
                            }
                        }
                        replay_cutoff_seq = Some(max_seq);
                        last_emitted_seq = Some(max_seq);
                        if filter.topics.has_projection_topics() {
                            let frame = build_resync_event(
                                RESYNC_REASON_PROJECTION_TOPIC_RECONNECT,
                                Some(after_seq),
                                replay_window,
                                Some(max_seq),
                            );
                            if !send_frame_or_shutdown(&tx, frame, &mut shutdown).await {
                                return;
                            }
                        }
                    }
                    Err(_) => {
                        replay_cutoff_seq = Some(after_seq);
                        last_emitted_seq = Some(after_seq);
                        let frame = build_resync_event(
                            RESYNC_REASON_REPLAY_STORE_ERROR,
                            Some(after_seq),
                            replay_window,
                            Some(after_seq),
                        );
                        if !send_frame_or_shutdown(&tx, frame, &mut shutdown).await {
                            return;
                        }
                    }
                }
            }
        }

        let mut heartbeat = heartbeat_timer(heartbeat_interval);

        loop {
            tokio::select! {
                biased;
                () = wait_for_shutdown(&mut shutdown) => break,
                () = tx.closed() => break,
                _ = heartbeat.tick() => {
                    if last_emitted_seq.is_none() {
                        last_emitted_seq = initial_watermark;
                    }
                    let frame = build_heartbeat_event(Utc::now(), last_emitted_seq);
                    if !send_frame_or_shutdown(&tx, frame, &mut shutdown).await {
                        break;
                    }
                }
                recv = broadcast_rx.recv() => {
                    match recv {
                        Ok(notification) => {
                            if let Some(frame) = handle_notification(
                                &filter,
                                notification,
                                replay_window,
                                replay_cutoff_seq,
                                initial_watermark,
                                &mut last_emitted_seq,
                            )
                                && !send_frame_or_shutdown(&tx, frame, &mut shutdown).await
                            {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let pre_lag_seq = last_emitted_seq.or(initial_watermark);
                            let latest_seq = tokio::select! {
                                biased;
                                () = wait_for_shutdown(&mut shutdown) => break,
                                res = store.latest_event_seq() => res,
                            };
                            let candidate = latest_seq.ok().filter(|&seq| seq >= 0);
                            if last_emitted_seq.is_none() {
                                last_emitted_seq = initial_watermark;
                            }
                            let resync_watermark = advance_seq(&mut last_emitted_seq, candidate);
                            advance_seq(&mut replay_cutoff_seq, resync_watermark);
                            let frame = build_resync_event(
                                RESYNC_REASON_STREAM_LAGGED,
                                pre_lag_seq,
                                replay_window,
                                resync_watermark,
                            );
                            if !send_frame_or_shutdown(&tx, frame, &mut shutdown).await {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    MpscSseStream { rx }
}

fn heartbeat_timer(interval: Duration) -> tokio::time::Interval {
    let period = interval.max(Duration::from_millis(10));
    let mut heartbeat = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    heartbeat
}

async fn wait_for_shutdown(shutdown: &mut Option<watch::Receiver<bool>>) {
    let Some(rx) = shutdown.as_mut() else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

async fn send_frame_or_shutdown(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    frame: Event,
    shutdown: &mut Option<watch::Receiver<bool>>,
) -> bool {
    tokio::select! {
        biased;
        () = wait_for_shutdown(shutdown) => false,
        res = tx.send(Ok(frame)) => res.is_ok(),
    }
}

fn handle_notification(
    filter: &StreamFilter,
    notification: StreamNotification,
    replay_window: usize,
    replay_cutoff_seq: Option<i64>,
    initial_watermark: Option<i64>,
    last_emitted_seq: &mut Option<i64>,
) -> Option<Event> {
    match notification {
        StreamNotification::TelemetryEvent(stored) => {
            if replay_cutoff_seq.is_some_and(|cutoff| stored.seq <= cutoff) {
                return None;
            }
            if !filter.topics.events
                || !filter.matches_repo(&stored.record.repo)
                || !filter.matches_agent(&stored.record.agent)
            {
                return None;
            }
            let frame_id = advance_seq(last_emitted_seq, Some(stored.seq))
                .expect("stored.seq always produces a frame id");
            Some(build_telemetry_event(&stored, frame_id))
        }
        StreamNotification::FleetUpdated { seq, view } => {
            if !filter.topics.fleet
                || !filter.matches_repo(&view.repo)
                || !filter.matches_agent(&view.agent)
            {
                return None;
            }
            if last_emitted_seq.is_none() {
                *last_emitted_seq = initial_watermark;
            }
            let frame_id = advance_seq(last_emitted_seq, seq);
            Some(build_fleet_event(*view, frame_id))
        }
        StreamNotification::FleetResyncRequired { seq, repo, agents } => {
            if !filter.topics.fleet
                || !filter.matches_repo(&repo)
                || filter.agent.as_ref().is_some_and(|agent| {
                    agents
                        .as_ref()
                        .is_some_and(|affected| !affected.contains(agent))
                })
            {
                return None;
            }
            let previous = last_emitted_seq.or(initial_watermark);
            let frame_id = advance_seq(last_emitted_seq, previous.max(seq));
            Some(build_resync_event(
                RESYNC_REASON_FLEET_PUBLISH_FAILED,
                previous,
                replay_window,
                frame_id,
            ))
        }
        StreamNotification::LifecycleUpdated { seq, lifecycle } => {
            if !filter.topics.lifecycle
                || !filter.matches_repo(&lifecycle.repo)
                || !filter.matches_optional_agent(lifecycle.owner_agent.as_deref())
            {
                return None;
            }
            if last_emitted_seq.is_none() {
                *last_emitted_seq = initial_watermark;
            }
            let frame_id = advance_seq(last_emitted_seq, seq);
            Some(build_lifecycle_event(lifecycle, frame_id))
        }
    }
}

fn advance_seq(last_emitted_seq: &mut Option<i64>, candidate: Option<i64>) -> Option<i64> {
    if let Some(seq) = candidate {
        let next = last_emitted_seq.map_or(seq, |prev| prev.max(seq));
        *last_emitted_seq = Some(next);
    }
    *last_emitted_seq
}

fn build_telemetry_event(stored: &StoredTelemetryEvent, frame_id: i64) -> Event {
    let payload = TelemetryStreamEvent {
        seq: stored.seq,
        record: stored.record.clone(),
    };
    let data = serde_json::to_string(&payload).expect("TelemetryStreamEvent serialization");
    Event::default()
        .event(SSE_EVENT_TELEMETRY_EVENT)
        .id(frame_id.to_string())
        .data(data)
}

fn build_fleet_event(agent: FleetAgentView, frame_id: Option<i64>) -> Event {
    let payload = FleetUpdatedEvent { agent };
    let data = serde_json::to_string(&payload).expect("FleetUpdatedEvent serialization");
    let mut ev = Event::default().event(SSE_EVENT_FLEET_UPDATED).data(data);
    if let Some(id) = frame_id {
        ev = ev.id(id.to_string());
    }
    ev
}

fn build_lifecycle_event(lifecycle: IssueLifecycleSummary, frame_id: Option<i64>) -> Event {
    let payload = LifecycleUpdatedEvent { lifecycle };
    let data = serde_json::to_string(&payload).expect("LifecycleUpdatedEvent serialization");
    let mut ev = Event::default()
        .event(SSE_EVENT_LIFECYCLE_UPDATED)
        .data(data);
    if let Some(id) = frame_id {
        ev = ev.id(id.to_string());
    }
    ev
}

fn build_heartbeat_event(server_time: DateTime<Utc>, last_seq: Option<i64>) -> Event {
    let payload = StreamHeartbeatEvent {
        server_time,
        last_seq,
    };
    let data = serde_json::to_string(&payload).expect("StreamHeartbeatEvent serialization");
    let mut ev = Event::default()
        .event(SSE_EVENT_STREAM_HEARTBEAT)
        .data(data);
    if let Some(id) = last_seq {
        ev = ev.id(id.to_string());
    }
    ev
}

fn build_resync_event(
    reason: &str,
    last_event_id: Option<i64>,
    replay_window: usize,
    frame_id: Option<i64>,
) -> Event {
    let payload = StreamResyncRequiredEvent {
        reason: reason.to_string(),
        last_event_id,
        replay_window,
    };
    let data = serde_json::to_string(&payload).expect("StreamResyncRequiredEvent serialization");
    let mut ev = Event::default()
        .event(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        .data(data);
    if let Some(id) = frame_id {
        ev = ev.id(id.to_string());
    }
    ev
}

#[cfg(test)]
mod tests;
