use axum::response::sse::Event;
use chrono::{DateTime, Utc};
use fabrica_core::telemetry::LogRecord;
use fabrica_core::telemetry_api::{
    FleetAgentView, IssueLifecycleSummary, StoredTelemetryEvent, TelemetryStore,
};
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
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

/// Selected SSE topics from the `topics` query parameter (`fleet`, `lifecycle`, `events`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamTopics {
    pub fleet: bool,
    pub lifecycle: bool,
    pub events: bool,
}

impl Default for StreamTopics {
    fn default() -> Self {
        Self::all()
    }
}

impl StreamTopics {
    pub const fn all() -> Self {
        Self {
            fleet: true,
            lifecycle: true,
            events: true,
        }
    }

    /// Returns `true` when any live projection topic (`fleet` or `lifecycle`) is subscribed.
    pub const fn has_projection_topics(&self) -> bool {
        self.fleet || self.lifecycle
    }

    /// Parses an optional comma-separated `topics` query value (`fleet,lifecycle,events`).
    /// When omitted or empty, defaults to all three topics.
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        let Some(raw) = raw else {
            return Ok(Self::all());
        };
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
                other => {
                    return Err(format!(
                        "unknown stream topic '{other}'; expected fleet, lifecycle, or events"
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
        view: FleetAgentView,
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
        let (tx, _) = broadcast::channel(capacity.max(1));
        Self {
            tx,
            fleet_publish: Arc::default(),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<StreamNotification> {
        self.tx.subscribe()
    }

    pub fn subscriber_count(&self) -> usize {
        self.tx.receiver_count()
    }

    pub fn publish_telemetry_event(&self, event: StoredTelemetryEvent) {
        let _ = self.tx.send(StreamNotification::TelemetryEvent(event));
    }

    /// Returns false if the last subscriber disconnected before the broadcast.
    pub fn publish_fleet_updated(&self, seq: Option<i64>, view: FleetAgentView) -> bool {
        self.tx
            .send(StreamNotification::FleetUpdated { seq, view })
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

        let period = heartbeat_interval.max(Duration::from_millis(10));
        let mut heartbeat = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);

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
            Some(build_fleet_event(view, frame_id))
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
mod tests {
    use super::*;

    #[test]
    fn parses_topics_with_defaults_and_rejects_unknown() {
        assert_eq!(StreamTopics::parse(None).unwrap(), StreamTopics::all());
        assert_eq!(StreamTopics::parse(Some("")).unwrap(), StreamTopics::all());
        assert_eq!(
            StreamTopics::parse(Some(" , ")).unwrap(),
            StreamTopics::all()
        );
        assert_eq!(
            StreamTopics::parse(Some("fleet,events")).unwrap(),
            StreamTopics {
                fleet: true,
                lifecycle: false,
                events: true,
            }
        );
        assert_eq!(
            StreamTopics::parse(Some(" lifecycle ")).unwrap(),
            StreamTopics {
                fleet: false,
                lifecycle: true,
                events: false,
            }
        );
        assert!(StreamTopics::all().has_projection_topics());
        assert!(
            StreamTopics::parse(Some("fleet"))
                .unwrap()
                .has_projection_topics()
        );
        assert!(
            StreamTopics::parse(Some("lifecycle"))
                .unwrap()
                .has_projection_topics()
        );
        assert!(
            !StreamTopics::parse(Some("events"))
                .unwrap()
                .has_projection_topics()
        );
        let err = StreamTopics::parse(Some("fleet,unknown")).unwrap_err();
        assert!(err.contains("unknown"));
    }

    #[test]
    fn parses_last_event_id_variants() {
        assert_eq!(parse_last_event_id(None), ParsedLastEventId::None);
        assert_eq!(parse_last_event_id(Some("  ")), ParsedLastEventId::None);
        assert_eq!(parse_last_event_id(Some("0")), ParsedLastEventId::Valid(0));
        assert_eq!(
            parse_last_event_id(Some(" 42 ")),
            ParsedLastEventId::Valid(42)
        );
        assert_eq!(parse_last_event_id(Some("-1")), ParsedLastEventId::Invalid);
        assert_eq!(parse_last_event_id(Some("abc")), ParsedLastEventId::Invalid);
    }

    #[test]
    fn advance_seq_is_monotonically_non_decreasing() {
        let mut last = None;
        assert_eq!(advance_seq(&mut last, None), None);
        assert_eq!(advance_seq(&mut last, Some(5)), Some(5));
        assert_eq!(advance_seq(&mut last, Some(3)), Some(5));
        assert_eq!(advance_seq(&mut last, Some(7)), Some(7));
        assert_eq!(advance_seq(&mut last, None), Some(7));
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ParsedSseFrame {
        event: Option<String>,
        id: Option<String>,
        data: String,
    }

    struct SseFrameReader {
        stream: axum::body::BodyDataStream,
        buffer: String,
    }

    impl SseFrameReader {
        fn new(body: axum::body::Body) -> Self {
            Self {
                stream: body.into_data_stream(),
                buffer: String::new(),
            }
        }

        async fn next_frame(&mut self) -> Option<ParsedSseFrame> {
            loop {
                if let Some(idx) = self.buffer.find("\n\n") {
                    let block = self.buffer[..idx].to_string();
                    self.buffer.drain(..idx + 2);
                    if let Some(frame) = parse_sse_block(&block) {
                        return Some(frame);
                    }
                    continue;
                }
                let next_chunk =
                    std::future::poll_fn(|cx| Pin::new(&mut self.stream).poll_next(cx)).await?;
                let bytes = next_chunk.expect("SSE body chunk");
                let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
                self.buffer.push_str(&text);
            }
        }
    }

    fn parse_sse_block(block: &str) -> Option<ParsedSseFrame> {
        let mut event = None;
        let mut id = None;
        let mut data_lines = Vec::new();
        for line in block.lines() {
            if line.starts_with(':') || line.is_empty() {
                continue;
            }
            if let Some(val) = line.strip_prefix("event:") {
                event = Some(val.trim().to_string());
            } else if let Some(val) = line.strip_prefix("id:") {
                id = Some(val.trim().to_string());
            } else if let Some(val) = line.strip_prefix("data:") {
                data_lines.push(val.trim_start().to_string());
            }
        }
        if event.is_none() && id.is_none() && data_lines.is_empty() {
            return None;
        }
        Some(ParsedSseFrame {
            event,
            id,
            data: data_lines.join("\n"),
        })
    }

    fn sample_lifecycle(
        repo: &str,
        issue_number: u64,
        owner: Option<&str>,
    ) -> IssueLifecycleSummary {
        IssueLifecycleSummary {
            repo: repo.to_string(),
            issue_number,
            issue_trace_id: format!("trace-{repo}-{issue_number}"),
            status: fabrica_core::telemetry_api::IssueLifecycleStatus::InProgress,
            owner_agent: owner.map(ToString::to_string),
            pr_number: None,
            issue_created_at: None,
            triage_completed_at: None,
            first_claimed_at: None,
            pr_opened_at: None,
            handoff_at: None,
            merged_at: None,
            closed_at: None,
            merged_by: None,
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
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn repeated_fleet_read_failure_resyncs_only_affected_subscribers() {
        use crate::TelemetryIngestionService;
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::response::{IntoResponse, Sse};
        use fabrica_core::telemetry::RunnerState;
        use fabrica_core::telemetry_api::IngestEventsRequest;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let service = TelemetryIngestionService::new(store.clone()).with_event_hub(hub.clone());
        let subscribe = |topics, repo: Option<&str>, agent: Option<&str>, last| {
            let stream = spawn_sse_stream(
                store.clone(),
                &hub,
                StreamFilter {
                    topics: StreamTopics::parse(Some(topics)).unwrap(),
                    repo: repo.map(str::to_owned),
                    agent: agent.map(str::to_owned),
                },
                last,
                17,
                Duration::from_secs(60),
                None,
            );
            SseFrameReader::new(Sse::new(stream).into_response().into_body())
        };
        let mut fleet = subscribe("fleet", None, None, ParsedLastEventId::Valid(2));
        let reconnect = fleet.next_frame().await.unwrap();
        assert_eq!(
            reconnect.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        let initial = ParsedLastEventId::None;
        let mut affected = subscribe("fleet,events", Some("octo/demo"), Some("a"), initial);
        let mut other_agent = subscribe("fleet", Some("octo/demo"), Some("b"), initial);
        let mut other_repo = subscribe("fleet", Some("octo/other"), None, initial);
        let mut events = subscribe("events,lifecycle", Some("octo/demo"), None, initial);
        let heartbeat = |repo| {
            sample_heartbeat_event(
                repo,
                repo,
                "a",
                "run",
                RunnerState::Idle,
                None,
                None,
                30,
                Utc::now(),
            )
        };
        store.fail_fleet_agent_reads(2);
        let result = service
            .ingest_events(IngestEventsRequest {
                events: vec![heartbeat("octo/demo"), heartbeat("octo/other")],
            })
            .await
            .unwrap();
        assert_eq!(result.accepted, 2);
        drop(service);
        drop(hub);

        for reader in [&mut events, &mut affected] {
            let frame = reader.next_frame().await.unwrap();
            assert_eq!(frame.event.as_deref(), Some(SSE_EVENT_TELEMETRY_EVENT));
        }
        for (reader, previous) in [(&mut affected, 1), (&mut fleet, 2)] {
            let frame = reader.next_frame().await.unwrap();
            assert_eq!(
                frame.event.as_deref(),
                Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
            );
            let resync: StreamResyncRequiredEvent = serde_json::from_str(&frame.data).unwrap();
            assert_eq!(resync.reason, "fleet_publish_failed");
            assert_eq!(resync.replay_window, 17);
            assert_eq!(resync.last_event_id, Some(previous));
            assert_eq!(frame.id, Some(previous.to_string()));
        }
        for reader in [&mut fleet, &mut other_repo] {
            let frame = reader.next_frame().await.unwrap();
            assert_eq!(frame.event.as_deref(), Some(SSE_EVENT_FLEET_UPDATED));
            assert_eq!(frame.id.as_deref(), Some("2"));
        }
        for reader in [
            &mut fleet,
            &mut affected,
            &mut other_agent,
            &mut other_repo,
            &mut events,
        ] {
            assert!(reader.next_frame().await.is_none());
        }
    }

    #[tokio::test]
    async fn ingestion_publishes_live_telemetry_and_fleet_notifications_without_duplicates() {
        use crate::ingestion::TelemetryIngestionService;
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use fabrica_core::telemetry_api::IngestEventsRequest;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let mut rx = hub.subscribe();
        let ingestion = TelemetryIngestionService::new(store).with_event_hub(hub);

        let now = Utc::now();
        let hb = sample_heartbeat_event(
            "hb-live-1",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now),
            30,
            now,
        );

        let res = ingestion
            .ingest_events(IngestEventsRequest {
                events: vec![hb.clone()],
            })
            .await
            .unwrap();
        assert_eq!(res.accepted, 1);

        let first = rx.try_recv().expect("telemetry.event notification");
        match first {
            StreamNotification::TelemetryEvent(stored) => {
                assert_eq!(stored.seq, 1);
                assert_eq!(stored.record.event_id, "hb-live-1");
            }
            other => panic!("expected TelemetryEvent, got {other:?}"),
        }

        let second = rx.try_recv().expect("fleet.updated notification");
        match second {
            StreamNotification::FleetUpdated { seq, view } => {
                assert_eq!(seq, Some(1));
                assert_eq!(view.repo, "octo/demo");
                assert_eq!(view.agent, "agent-a[bot]");
            }
            other => panic!("expected FleetUpdated, got {other:?}"),
        }

        // Duplicate ingest must not publish additional notifications.
        let dup = ingestion
            .ingest_events(IngestEventsRequest { events: vec![hb] })
            .await
            .unwrap();
        assert_eq!(dup.duplicates, 1);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn sse_endpoint_filters_topics_repo_agent_and_emits_heartbeats() {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use fabrica_core::telemetry_api::IngestEventsRequest;
        use tower::ServiceExt;

        let store: Arc<dyn TelemetryStore> = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_heartbeat_interval: Duration::from_millis(60),
                event_hub: Some(hub.clone()),
                ..TelemetryServerConfig::default()
            },
        );

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=fleet,events&repo=octo/demo&agent=agent-a%5Bbot%5D")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            resp.headers()
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("text/event-stream")
        );
        assert_eq!(resp.headers().get("x-accel-buffering").unwrap(), "no");

        let mut reader = SseFrameReader::new(resp.into_body());

        // Publish a lifecycle update (filtered out by topics=fleet,events).
        hub.publish_lifecycle_updated(None, sample_lifecycle("octo/demo", 1, Some("agent-a[bot]")));

        // Ingest non-matching repo, non-matching agent, and matching event.
        let now = Utc::now();
        let events = vec![
            sample_heartbeat_event(
                "hb-other-repo",
                "octo/other",
                "agent-a[bot]",
                "run-1",
                RunnerState::Active,
                Some(Stage::Implementation),
                Some(now),
                30,
                now,
            ),
            sample_heartbeat_event(
                "hb-other-agent",
                "octo/demo",
                "agent-b[bot]",
                "run-2",
                RunnerState::Active,
                Some(Stage::Implementation),
                Some(now),
                30,
                now,
            ),
            sample_heartbeat_event(
                "hb-match",
                "octo/demo",
                "agent-a[bot]",
                "run-3",
                RunnerState::Active,
                Some(Stage::Implementation),
                Some(now),
                30,
                now,
            ),
        ];
        let body = serde_json::to_vec(&IngestEventsRequest { events }).unwrap();
        let ingest_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ingest_resp.status(), StatusCode::OK);

        let f1 = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("telemetry frame timeout")
            .expect("telemetry frame");
        assert_eq!(f1.event.as_deref(), Some(SSE_EVENT_TELEMETRY_EVENT));
        assert_eq!(f1.id.as_deref(), Some("3"));
        let ev: TelemetryStreamEvent = serde_json::from_str(&f1.data).unwrap();
        assert_eq!(ev.seq, 3);
        assert_eq!(ev.record.event_id, "hb-match");

        let f2 = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("fleet frame timeout")
            .expect("fleet frame");
        assert_eq!(f2.event.as_deref(), Some(SSE_EVENT_FLEET_UPDATED));
        assert_eq!(f2.id.as_deref(), Some("3"));
        let fleet_ev: FleetUpdatedEvent = serde_json::from_str(&f2.data).unwrap();
        assert_eq!(fleet_ev.agent.agent, "agent-a[bot]");

        let f3 = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("heartbeat frame timeout")
            .expect("heartbeat frame");
        assert_eq!(f3.event.as_deref(), Some(SSE_EVENT_STREAM_HEARTBEAT));
        assert_eq!(f3.id.as_deref(), Some("3"));
        let hb_ev: StreamHeartbeatEvent = serde_json::from_str(&f3.data).unwrap();
        assert_eq!(hb_ev.last_seq, Some(3));
    }

    #[tokio::test]
    async fn sse_endpoint_replays_last_event_id_and_suppresses_duplicates() {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use fabrica_core::telemetry_api::IngestEventsRequest;
        use tower::ServiceExt;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let app = build_telemetry_router(
            store.clone(),
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_replay_window: 10,
                stream_heartbeat_interval: Duration::from_secs(60),
                event_hub: Some(hub.clone()),
                ..TelemetryServerConfig::default()
            },
        );

        let now = Utc::now();
        let initial: Vec<LogRecord> = (1..=3)
            .map(|i| {
                sample_heartbeat_event(
                    &format!("ev-{i}"),
                    "octo/demo",
                    "agent-a[bot]",
                    "run-1",
                    RunnerState::Active,
                    Some(Stage::Implementation),
                    Some(now),
                    30,
                    now + chrono::Duration::seconds(i),
                )
            })
            .collect();
        store.ingest_events(&initial).await.unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=events")
                    .header("Last-Event-ID", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut reader = SseFrameReader::new(resp.into_body());

        // Simulate a duplicate live broadcast of seq 2 alongside a real new live event (seq 4).
        hub.publish_telemetry_event(StoredTelemetryEvent {
            seq: 2,
            record: initial[1].clone(),
        });
        let live_ev = sample_heartbeat_event(
            "ev-4",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now),
            30,
            now + chrono::Duration::seconds(4),
        );
        let body = serde_json::to_vec(&IngestEventsRequest {
            events: vec![live_ev],
        })
        .unwrap();
        let ingest_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ingest_resp.status(), StatusCode::OK);

        let mut received_seqs = Vec::new();
        for _ in 0..3 {
            let frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
                .await
                .expect("frame timeout")
                .expect("frame");
            assert_eq!(frame.event.as_deref(), Some(SSE_EVENT_TELEMETRY_EVENT));
            let parsed: TelemetryStreamEvent = serde_json::from_str(&frame.data).unwrap();
            assert_eq!(frame.id.as_deref(), Some(parsed.seq.to_string().as_str()));
            received_seqs.push(parsed.seq);
        }
        assert_eq!(received_seqs, vec![2, 3, 4]);
    }

    #[tokio::test]
    async fn sse_endpoint_delivers_fleet_updated_at_or_below_replay_cutoff_after_reconnect() {
        use crate::fleet::project_fleet_event;
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use tower::ServiceExt;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let app = build_telemetry_router(
            store.clone(),
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_replay_window: 10,
                stream_heartbeat_interval: Duration::from_secs(60),
                event_hub: Some(hub.clone()),
                ..TelemetryServerConfig::default()
            },
        );

        let now = Utc::now();
        let initial: Vec<LogRecord> = (1..=3)
            .map(|i| {
                sample_heartbeat_event(
                    &format!("ev-{i}"),
                    "octo/demo",
                    "agent-a[bot]",
                    "run-1",
                    RunnerState::Active,
                    Some(Stage::Implementation),
                    Some(now),
                    30,
                    now + chrono::Duration::seconds(i),
                )
            })
            .collect();
        store.ingest_events(&initial).await.unwrap();

        // Reconnect with Last-Event-ID=1 so replay advances replay_cutoff_seq to 3.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=fleet")
                    .header("Last-Event-ID", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut reader = SseFrameReader::new(resp.into_body());

        // Publish FleetUpdated carrying seq == replay_cutoff_seq (3), simulating the gap
        // between store.ingest_events committing and fleet state projection completing.
        let fleet_state = project_fleet_event(None, &initial[2]).expect("fleet state");
        let view = FleetAgentView::from_state(&fleet_state, now + chrono::Duration::seconds(3));
        hub.publish_fleet_updated(Some(3), view.clone());

        // Also publish a FleetUpdated with seq < cutoff (2) to verify frame id stays monotonic.
        hub.publish_fleet_updated(Some(2), view);

        let resync_frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("resync frame timeout")
            .expect("resync frame");
        assert_eq!(
            resync_frame.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        assert_eq!(resync_frame.id.as_deref(), Some("3"));
        let resync: StreamResyncRequiredEvent = serde_json::from_str(&resync_frame.data).unwrap();
        assert_eq!(resync.reason, RESYNC_REASON_PROJECTION_TOPIC_RECONNECT);
        assert_eq!(resync.last_event_id, Some(1));
        assert_eq!(resync.replay_window, 10);

        let f1 = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("fleet.updated frame at cutoff timeout")
            .expect("fleet.updated frame at cutoff");
        assert_eq!(f1.event.as_deref(), Some(SSE_EVENT_FLEET_UPDATED));
        assert_eq!(f1.id.as_deref(), Some("3"));
        let parsed1: FleetUpdatedEvent = serde_json::from_str(&f1.data).unwrap();
        assert_eq!(parsed1.agent.repo, "octo/demo");
        assert_eq!(parsed1.agent.agent, "agent-a[bot]");

        let f2 = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("fleet.updated frame below cutoff timeout")
            .expect("fleet.updated frame below cutoff");
        assert_eq!(f2.event.as_deref(), Some(SSE_EVENT_FLEET_UPDATED));
        assert_eq!(f2.id.as_deref(), Some("3"));
    }

    #[tokio::test]
    async fn sse_endpoint_emits_resync_required_on_last_event_id_reconnect_for_fleet_topic() {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use fabrica_core::telemetry_api::IngestEventsRequest;
        use tower::ServiceExt;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_replay_window: 10,
                stream_heartbeat_interval: Duration::from_secs(60),
                event_hub: Some(hub),
                ..TelemetryServerConfig::default()
            },
        );

        let now = Utc::now();
        let ingest_one = |app: axum::Router, id: &'static str, stage: Stage, offset_secs: i64| async move {
            let ev = sample_heartbeat_event(
                id,
                "octo/demo",
                "agent-a[bot]",
                "run-1",
                RunnerState::Active,
                Some(stage),
                Some(now),
                30,
                now + chrono::Duration::seconds(offset_secs),
            );
            let body = serde_json::to_vec(&IngestEventsRequest { events: vec![ev] }).unwrap();
            let resp = app
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/v1/ingest/events")
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        };

        // Initial connection receives live fleet.updated (id: 1), then disconnects.
        let initial_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=fleet")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(initial_resp.status(), StatusCode::OK);
        let mut initial_reader = SseFrameReader::new(initial_resp.into_body());

        ingest_one(app.clone(), "hb-1", Stage::Readiness, 1).await;
        let live1 = tokio::time::timeout(Duration::from_secs(2), initial_reader.next_frame())
            .await
            .expect("initial fleet frame timeout")
            .expect("initial fleet frame");
        assert_eq!(live1.event.as_deref(), Some(SSE_EVENT_FLEET_UPDATED));
        assert_eq!(live1.id.as_deref(), Some("1"));
        drop(initial_reader);

        // Fleet update occurs while disconnected (within replay_window).
        ingest_one(app.clone(), "hb-2", Stage::Implementation, 2).await;

        // Reconnect with Last-Event-ID: 1 -> must emit stream.resync_required.
        let reconnect_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=fleet")
                    .header("Last-Event-ID", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reconnect_resp.status(), StatusCode::OK);
        let mut reconnect_reader = SseFrameReader::new(reconnect_resp.into_body());

        let resync_frame =
            tokio::time::timeout(Duration::from_secs(2), reconnect_reader.next_frame())
                .await
                .expect("resync frame timeout")
                .expect("resync frame");
        assert_eq!(
            resync_frame.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        assert_eq!(resync_frame.id.as_deref(), Some("2"));
        let resync: StreamResyncRequiredEvent = serde_json::from_str(&resync_frame.data).unwrap();
        assert_eq!(resync.reason, RESYNC_REASON_PROJECTION_TOPIC_RECONNECT);
        assert_eq!(resync.last_event_id, Some(1));
        assert_eq!(resync.replay_window, 10);

        // Subsequent live fleet updates continue to stream normally after resync.
        ingest_one(app, "hb-3", Stage::Review, 3).await;
        let live3 = tokio::time::timeout(Duration::from_secs(2), reconnect_reader.next_frame())
            .await
            .expect("post-reconnect fleet frame timeout")
            .expect("post-reconnect fleet frame");
        assert_eq!(live3.event.as_deref(), Some(SSE_EVENT_FLEET_UPDATED));
        assert_eq!(live3.id.as_deref(), Some("3"));
        let parsed3: FleetUpdatedEvent = serde_json::from_str(&live3.data).unwrap();
        assert_eq!(
            parsed3
                .agent
                .stage
                .as_ref()
                .map(fabrica_core::stage::StageId::as_str),
            Some("review")
        );
    }

    #[tokio::test]
    async fn sse_endpoint_emits_resync_required_on_last_event_id_reconnect_for_lifecycle_without_new_events()
     {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::InMemoryTelemetryStore;
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use tower::ServiceExt;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_replay_window: 10,
                stream_heartbeat_interval: Duration::from_secs(60),
                event_hub: Some(hub.clone()),
                ..TelemetryServerConfig::default()
            },
        );

        // Simulate a reconciler lifecycle update (seq: None, no new telemetry_events row) while disconnected.
        hub.publish_lifecycle_updated(
            None,
            sample_lifecycle("octo/demo", 42, Some("agent-a[bot]")),
        );

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=lifecycle&repo=octo/demo")
                    .header("Last-Event-ID", "5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut reader = SseFrameReader::new(resp.into_body());

        let resync_frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("lifecycle resync frame timeout")
            .expect("lifecycle resync frame");
        assert_eq!(
            resync_frame.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        assert_eq!(resync_frame.id.as_deref(), Some("5"));
        let resync: StreamResyncRequiredEvent = serde_json::from_str(&resync_frame.data).unwrap();
        assert_eq!(resync.reason, RESYNC_REASON_PROJECTION_TOPIC_RECONNECT);
        assert_eq!(resync.last_event_id, Some(5));
        assert_eq!(resync.replay_window, 10);

        // Subsequent live lifecycle update with seq: None still streams with monotonic id.
        hub.publish_lifecycle_updated(
            None,
            sample_lifecycle("octo/demo", 43, Some("agent-a[bot]")),
        );
        let live_frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("live lifecycle frame timeout")
            .expect("live lifecycle frame");
        assert_eq!(
            live_frame.event.as_deref(),
            Some(SSE_EVENT_LIFECYCLE_UPDATED)
        );
        assert_eq!(live_frame.id.as_deref(), Some("5"));
        let parsed: LifecycleUpdatedEvent = serde_json::from_str(&live_frame.data).unwrap();
        assert_eq!(parsed.lifecycle.issue_number, 43);
    }

    #[tokio::test]
    async fn sse_endpoint_replays_events_and_emits_resync_required_for_combined_topics() {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use fabrica_core::telemetry_api::IngestEventsRequest;
        use tower::ServiceExt;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let app = build_telemetry_router(
            store.clone(),
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_replay_window: 10,
                stream_heartbeat_interval: Duration::from_secs(60),
                event_hub: Some(hub.clone()),
                ..TelemetryServerConfig::default()
            },
        );

        let now = Utc::now();
        let initial: Vec<LogRecord> = (1..=3)
            .map(|i| {
                sample_heartbeat_event(
                    &format!("ev-{i}"),
                    "octo/demo",
                    "agent-a[bot]",
                    "run-1",
                    RunnerState::Active,
                    Some(Stage::Implementation),
                    Some(now),
                    30,
                    now + chrono::Duration::seconds(i),
                )
            })
            .collect();
        store.ingest_events(&initial).await.unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=fleet,lifecycle,events")
                    .header("Last-Event-ID", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut reader = SseFrameReader::new(resp.into_body());

        // Publish a duplicate live telemetry.event for seq 2 into the broadcast buffer before
        // reading replay frames; it must be suppressed by replay_cutoff_seq.
        hub.publish_telemetry_event(StoredTelemetryEvent {
            seq: 2,
            record: initial[1].clone(),
        });

        // 1 & 2: replayed telemetry.event frames (seq 2, seq 3)
        for expected_seq in [2_i64, 3_i64] {
            let frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
                .await
                .expect("replayed telemetry frame timeout")
                .expect("replayed telemetry frame");
            assert_eq!(frame.event.as_deref(), Some(SSE_EVENT_TELEMETRY_EVENT));
            assert_eq!(frame.id.as_deref(), Some(expected_seq.to_string().as_str()));
            let parsed: TelemetryStreamEvent = serde_json::from_str(&frame.data).unwrap();
            assert_eq!(parsed.seq, expected_seq);
        }

        // 3: stream.resync_required for projection topics at max_seq (id: 3)
        let resync_frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("combined resync frame timeout")
            .expect("combined resync frame");
        assert_eq!(
            resync_frame.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        assert_eq!(resync_frame.id.as_deref(), Some("3"));
        let resync: StreamResyncRequiredEvent = serde_json::from_str(&resync_frame.data).unwrap();
        assert_eq!(resync.reason, RESYNC_REASON_PROJECTION_TOPIC_RECONNECT);
        assert_eq!(resync.last_event_id, Some(1));
        assert_eq!(resync.replay_window, 10);

        // Ingest a new live event (seq 4); the earlier duplicate seq 2 must remain suppressed.
        let live_ev = sample_heartbeat_event(
            "ev-4",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Review),
            Some(now),
            30,
            now + chrono::Duration::seconds(4),
        );
        let body = serde_json::to_vec(&IngestEventsRequest {
            events: vec![live_ev],
        })
        .unwrap();
        let ingest_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ingest_resp.status(), StatusCode::OK);

        // 4 & 5: live telemetry.event (seq 4) and fleet.updated (id: 4)
        let live_tel = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("live telemetry frame timeout")
            .expect("live telemetry frame");
        assert_eq!(live_tel.event.as_deref(), Some(SSE_EVENT_TELEMETRY_EVENT));
        assert_eq!(live_tel.id.as_deref(), Some("4"));
        let parsed_tel: TelemetryStreamEvent = serde_json::from_str(&live_tel.data).unwrap();
        assert_eq!(parsed_tel.seq, 4);

        let live_fleet = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("live fleet frame timeout")
            .expect("live fleet frame");
        assert_eq!(live_fleet.event.as_deref(), Some(SSE_EVENT_FLEET_UPDATED));
        assert_eq!(live_fleet.id.as_deref(), Some("4"));
    }

    #[tokio::test]
    async fn sse_endpoint_emits_resync_required_on_replay_window_overflow() {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use tower::ServiceExt;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = Utc::now();
        let initial: Vec<LogRecord> = (1..=4)
            .map(|i| {
                sample_heartbeat_event(
                    &format!("ev-{i}"),
                    "octo/demo",
                    "agent-a[bot]",
                    "run-1",
                    RunnerState::Active,
                    Some(Stage::Implementation),
                    Some(now),
                    30,
                    now + chrono::Duration::seconds(i),
                )
            })
            .collect();
        store.ingest_events(&initial).await.unwrap();

        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_replay_window: 2,
                stream_heartbeat_interval: Duration::from_secs(60),
                ..TelemetryServerConfig::default()
            },
        );

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events")
                    .header("Last-Event-ID", "0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut reader = SseFrameReader::new(resp.into_body());

        let frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("resync frame timeout")
            .expect("resync frame");
        assert_eq!(
            frame.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        assert_eq!(frame.id.as_deref(), Some("4"));
        let resync: StreamResyncRequiredEvent = serde_json::from_str(&frame.data).unwrap();
        assert_eq!(resync.reason, "replay_window_exceeded");
        assert_eq!(resync.last_event_id, Some(0));
        assert_eq!(resync.replay_window, 2);
    }

    #[tokio::test]
    async fn sse_replay_window_exceeded_advances_watermark_to_store_head_for_multi_window_gap() {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use fabrica_core::telemetry_api::IngestEventsRequest;
        use tower::ServiceExt;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let now = Utc::now();
        // Gap of 7 events (> 2 * replay_window where replay_window = 2).
        let initial: Vec<LogRecord> = (1..=7)
            .map(|i| {
                sample_heartbeat_event(
                    &format!("gap-ev-{i}"),
                    "octo/demo",
                    "agent-a[bot]",
                    "run-1",
                    RunnerState::Active,
                    Some(Stage::Implementation),
                    Some(now),
                    30,
                    now + chrono::Duration::seconds(i),
                )
            })
            .collect();
        store.ingest_events(&initial).await.unwrap();

        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_replay_window: 2,
                stream_heartbeat_interval: Duration::from_secs(60),
                event_hub: Some(hub.clone()),
                ..TelemetryServerConfig::default()
            },
        );

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=events")
                    .header("Last-Event-ID", "0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut reader = SseFrameReader::new(resp.into_body());

        let frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("resync frame timeout")
            .expect("resync frame");
        assert_eq!(
            frame.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        assert_eq!(frame.id.as_deref(), Some("7"));
        let resync: StreamResyncRequiredEvent = serde_json::from_str(&frame.data).unwrap();
        assert_eq!(resync.reason, RESYNC_REASON_REPLAY_WINDOW_EXCEEDED);
        assert_eq!(resync.last_event_id, Some(0));
        assert_eq!(resync.replay_window, 2);

        // A stale buffered event at or below the advanced store head (seq 5 <= 7) must be suppressed.
        hub.publish_telemetry_event(StoredTelemetryEvent {
            seq: 5,
            record: initial[4].clone(),
        });

        // Immediately reconnecting with the emitted id ("7") must neither re-trigger
        // replay_window_exceeded nor replay any pre-resync events.
        let reconnect_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=events")
                    .header("Last-Event-ID", frame.id.as_deref().unwrap())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reconnect_resp.status(), StatusCode::OK);
        let mut reconnect_reader = SseFrameReader::new(reconnect_resp.into_body());

        let post_ev = sample_heartbeat_event(
            "gap-ev-8",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Review),
            Some(now),
            30,
            now + chrono::Duration::seconds(8),
        );
        let body = serde_json::to_vec(&IngestEventsRequest {
            events: vec![post_ev],
        })
        .unwrap();
        let ingest_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ingest_resp.status(), StatusCode::OK);

        // Both the original stream and the reconnected stream receive seq 8 directly.
        for stream_reader in [&mut reader, &mut reconnect_reader] {
            let live = tokio::time::timeout(Duration::from_secs(2), stream_reader.next_frame())
                .await
                .expect("post-resync live frame timeout")
                .expect("post-resync live frame");
            assert_eq!(live.event.as_deref(), Some(SSE_EVENT_TELEMETRY_EVENT));
            assert_eq!(live.id.as_deref(), Some("8"));
            let parsed: TelemetryStreamEvent = serde_json::from_str(&live.data).unwrap();
            assert_eq!(parsed.seq, 8);
            assert_eq!(parsed.record.event_id, "gap-ev-8");
        }
    }

    #[tokio::test]
    async fn sse_replay_window_exceeded_falls_back_to_latest_seen_on_store_error() {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use tower::ServiceExt;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = Utc::now();
        let initial: Vec<LogRecord> = (1..=7)
            .map(|i| {
                sample_heartbeat_event(
                    &format!("err-gap-ev-{i}"),
                    "octo/demo",
                    "agent-a[bot]",
                    "run-1",
                    RunnerState::Active,
                    Some(Stage::Implementation),
                    Some(now),
                    30,
                    now + chrono::Duration::seconds(i),
                )
            })
            .collect();
        store.ingest_events(&initial).await.unwrap();
        store.fail_next_latest_event_seq("simulated latest_event_seq error");

        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_replay_window: 2,
                stream_heartbeat_interval: Duration::from_secs(60),
                ..TelemetryServerConfig::default()
            },
        );

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=events")
                    .header("Last-Event-ID", "0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut reader = SseFrameReader::new(resp.into_body());

        let frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("fallback resync frame timeout")
            .expect("fallback resync frame");
        assert_eq!(
            frame.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        // Falls back to latest_seen (3rd row fetched for replay_window=2).
        assert_eq!(frame.id.as_deref(), Some("3"));
        let resync: StreamResyncRequiredEvent = serde_json::from_str(&frame.data).unwrap();
        assert_eq!(resync.reason, RESYNC_REASON_REPLAY_WINDOW_EXCEEDED);
        assert_eq!(resync.last_event_id, Some(0));
        assert_eq!(resync.replay_window, 2);
    }

    #[tokio::test]
    async fn sse_stream_lagged_advances_watermark_to_store_head_and_suppresses_stale_buffered_events()
     {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use fabrica_core::telemetry_api::IngestEventsRequest;
        use tower::ServiceExt;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::with_capacity(2);
        let app = build_telemetry_router(
            store.clone(),
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_replay_window: 2,
                stream_heartbeat_interval: Duration::from_secs(60),
                event_hub: Some(hub.clone()),
                ..TelemetryServerConfig::default()
            },
        );

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut reader = SseFrameReader::new(resp.into_body());

        // Deliver live event seq 1 so last_emitted_seq is 1 before lagging.
        let now = Utc::now();
        let ev1 = sample_heartbeat_event(
            "lag-ev-1",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now),
            30,
            now + chrono::Duration::seconds(1),
        );
        let body = serde_json::to_vec(&IngestEventsRequest { events: vec![ev1] }).unwrap();
        let ingest_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ingest_resp.status(), StatusCode::OK);

        let first = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("first live frame timeout")
            .expect("first live frame");
        assert_eq!(first.event.as_deref(), Some(SSE_EVENT_TELEMETRY_EVENT));
        assert_eq!(first.id.as_deref(), Some("1"));

        // Persist seqs 2..=7 in the store, then synchronously overflow the capacity-2 hub so the
        // subscriber hits RecvError::Lagged with seqs 6 and 7 still sitting in the ring buffer.
        let lag_batch: Vec<LogRecord> = (2..=7)
            .map(|i| {
                sample_heartbeat_event(
                    &format!("lag-ev-{i}"),
                    "octo/demo",
                    "agent-a[bot]",
                    "run-1",
                    RunnerState::Active,
                    Some(Stage::Implementation),
                    Some(now),
                    30,
                    now + chrono::Duration::seconds(i),
                )
            })
            .collect();
        store.ingest_events(&lag_batch).await.unwrap();
        for (seq, record) in (2_i64..).zip(lag_batch) {
            hub.publish_telemetry_event(StoredTelemetryEvent { seq, record });
        }

        let resync_frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("stream_lagged resync frame timeout")
            .expect("stream_lagged resync frame");
        assert_eq!(
            resync_frame.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        assert_eq!(resync_frame.id.as_deref(), Some("7"));
        let resync: StreamResyncRequiredEvent = serde_json::from_str(&resync_frame.data).unwrap();
        assert_eq!(resync.reason, RESYNC_REASON_STREAM_LAGGED);
        assert_eq!(resync.last_event_id, Some(1));
        assert_eq!(resync.replay_window, 2);

        // Reconnecting with the advanced watermark ("7") replays zero pre-resync events, and the
        // existing stream suppresses the stale buffered seqs 6 and 7 before delivering seq 8.
        let reconnect_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=events")
                    .header("Last-Event-ID", resync_frame.id.as_deref().unwrap())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reconnect_resp.status(), StatusCode::OK);
        let mut reconnect_reader = SseFrameReader::new(reconnect_resp.into_body());

        let ev8 = sample_heartbeat_event(
            "lag-ev-8",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Review),
            Some(now),
            30,
            now + chrono::Duration::seconds(8),
        );
        let body = serde_json::to_vec(&IngestEventsRequest { events: vec![ev8] }).unwrap();
        let ingest_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ingest_resp.status(), StatusCode::OK);

        for stream_reader in [&mut reader, &mut reconnect_reader] {
            let live = tokio::time::timeout(Duration::from_secs(2), stream_reader.next_frame())
                .await
                .expect("post-lag live frame timeout")
                .expect("post-lag live frame");
            assert_eq!(live.event.as_deref(), Some(SSE_EVENT_TELEMETRY_EVENT));
            assert_eq!(live.id.as_deref(), Some("8"));
            let parsed: TelemetryStreamEvent = serde_json::from_str(&live.data).unwrap();
            assert_eq!(parsed.seq, 8);
            assert_eq!(parsed.record.event_id, "lag-ev-8");
        }
    }

    #[tokio::test]
    async fn sse_stream_lagged_falls_back_to_pre_lag_watermark_on_store_error_and_stays_monotonic()
    {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use fabrica_core::telemetry_api::IngestEventsRequest;
        use tower::ServiceExt;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::with_capacity(2);
        let app = build_telemetry_router(
            store.clone(),
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_replay_window: 2,
                stream_heartbeat_interval: Duration::from_secs(60),
                event_hub: Some(hub.clone()),
                ..TelemetryServerConfig::default()
            },
        );

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut reader = SseFrameReader::new(resp.into_body());

        let now = Utc::now();
        let ev1 = sample_heartbeat_event(
            "lag-err-1",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now),
            30,
            now + chrono::Duration::seconds(1),
        );
        let body = serde_json::to_vec(&IngestEventsRequest { events: vec![ev1] }).unwrap();
        let ingest_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ingest_resp.status(), StatusCode::OK);

        let first = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("first live frame timeout")
            .expect("first live frame");
        assert_eq!(first.id.as_deref(), Some("1"));

        let lag_batch: Vec<LogRecord> = (2..=6)
            .map(|i| {
                sample_heartbeat_event(
                    &format!("lag-err-{i}"),
                    "octo/demo",
                    "agent-a[bot]",
                    "run-1",
                    RunnerState::Active,
                    Some(Stage::Implementation),
                    Some(now),
                    30,
                    now + chrono::Duration::seconds(i),
                )
            })
            .collect();
        store.ingest_events(&lag_batch).await.unwrap();
        store.fail_next_latest_event_seq("simulated lag latest_event_seq error");
        for (seq, record) in (2_i64..).zip(lag_batch) {
            hub.publish_telemetry_event(StoredTelemetryEvent { seq, record });
        }

        let resync_frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("stream_lagged fallback frame timeout")
            .expect("stream_lagged fallback frame");
        assert_eq!(
            resync_frame.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        assert_eq!(resync_frame.id.as_deref(), Some("1"));
        let resync: StreamResyncRequiredEvent = serde_json::from_str(&resync_frame.data).unwrap();
        assert_eq!(resync.reason, RESYNC_REASON_STREAM_LAGGED);
        assert_eq!(resync.last_event_id, Some(1));
        assert_eq!(resync.replay_window, 2);

        // Now verify monotonicity when the connection's watermark is ahead of latest_event_seq():
        // publish a synthetic seq 20 event (store head is still 6), read it, then lag again.
        let synthetic_high = sample_heartbeat_event(
            "lag-high-20",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now),
            30,
            now + chrono::Duration::seconds(20),
        );
        hub.publish_telemetry_event(StoredTelemetryEvent {
            seq: 20,
            record: synthetic_high.clone(),
        });
        loop {
            let f = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
                .await
                .expect("wait for seq 20 timeout")
                .expect("wait for seq 20");
            if f.id.as_deref() == Some("20") {
                break;
            }
        }
        for offset in 1..=5 {
            hub.publish_telemetry_event(StoredTelemetryEvent {
                seq: 20 + offset,
                record: synthetic_high.clone(),
            });
        }

        let monotonic_resync = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("monotonic resync timeout")
            .expect("monotonic resync");
        assert_eq!(
            monotonic_resync.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        assert_eq!(monotonic_resync.id.as_deref(), Some("20"));
        let parsed: StreamResyncRequiredEvent =
            serde_json::from_str(&monotonic_resync.data).unwrap();
        assert_eq!(parsed.reason, RESYNC_REASON_STREAM_LAGGED);
        assert_eq!(parsed.last_event_id, Some(20));
    }

    #[tokio::test]
    async fn sse_endpoint_enforces_read_auth_and_validates_topics() {
        use crate::http::{
            ApiErrorResponse, NoopRepoSyncStatusProvider, TelemetryAuthConfig,
            TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::InMemoryTelemetryStore;
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode};
        use fabrica_core::secret::{SecretRedactor, SecretString};
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use tower::ServiceExt;

        let store: Arc<dyn TelemetryStore> = Arc::new(InMemoryTelemetryStore::new());
        let auth = TelemetryAuthConfig {
            ingest_token: Some(SecretString::new("ingest-secret")),
            read_token: Some(SecretString::new("read-secret")),
            allow_insecure_no_auth: false,
        }
        .resolve(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8080))
        .unwrap();

        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                auth,
                ..TelemetryServerConfig::default()
            },
        );

        // Missing auth -> 401
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(unauth.headers().get("www-authenticate").unwrap(), "Bearer");

        // Ingest token rejected on read route -> 401
        let wrong_tok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events")
                    .header("Authorization", "Bearer ingest-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_tok.status(), StatusCode::UNAUTHORIZED);

        // Valid read token + invalid topics -> 400
        let bad_topics = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=bogus")
                    .header("Authorization", "Bearer read-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_topics.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(bad_topics.into_body(), usize::MAX).await.unwrap();
        let err: ApiErrorResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.error, "invalid_query");
    }

    #[tokio::test]
    async fn sse_stream_closes_promptly_when_shutdown_signaled() {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::InMemoryTelemetryStore;
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use tower::ServiceExt;

        let store: Arc<dyn TelemetryStore> = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                event_hub: Some(hub.clone()),
                stream_heartbeat_interval: Duration::from_secs(60),
                shutdown: Some(shutdown_rx),
                ..TelemetryServerConfig::default()
            },
        );

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(hub.subscriber_count(), 1);
        let mut reader = SseFrameReader::new(resp.into_body());

        shutdown_tx.send(true).unwrap();

        let next = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("SSE stream should close promptly on shutdown");
        assert!(next.is_none(), "expected clean EOF on shutdown");

        // A new stream opened after shutdown was already signaled should also close immediately.
        let post_shutdown_resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_shutdown_resp.status(), StatusCode::OK);
        let mut post_reader = SseFrameReader::new(post_shutdown_resp.into_body());
        let post_next = tokio::time::timeout(Duration::from_secs(2), post_reader.next_frame())
            .await
            .expect("post-shutdown SSE stream should close immediately");
        assert!(post_next.is_none(), "expected immediate EOF after shutdown");
    }

    #[tokio::test]
    async fn sse_initial_connection_seeds_watermark_for_idle_heartbeats_without_replaying_pre_connect_events()
     {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use fabrica_core::telemetry_api::IngestEventsRequest;
        use tower::ServiceExt;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let app = build_telemetry_router(
            store.clone(),
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_replay_window: 10,
                stream_heartbeat_interval: Duration::from_millis(50),
                event_hub: Some(hub.clone()),
                ..TelemetryServerConfig::default()
            },
        );

        // 1. Empty store: idle heartbeat still emits id: 0 and reconnecting with Last-Event-ID: 0
        // triggers projection_topic_reconnect for fleet/lifecycle topics.
        let empty_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=fleet&repo=octo/demo")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(empty_resp.status(), StatusCode::OK);
        let mut empty_reader = SseFrameReader::new(empty_resp.into_body());
        let empty_hb = tokio::time::timeout(Duration::from_secs(2), empty_reader.next_frame())
            .await
            .expect("empty-store heartbeat timeout")
            .expect("empty-store heartbeat");
        assert_eq!(empty_hb.event.as_deref(), Some(SSE_EVENT_STREAM_HEARTBEAT));
        assert_eq!(empty_hb.id.as_deref(), Some("0"));
        let empty_hb_payload: StreamHeartbeatEvent = serde_json::from_str(&empty_hb.data).unwrap();
        assert_eq!(empty_hb_payload.last_seq, Some(0));
        drop(empty_reader);

        let empty_reconnect = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=fleet&repo=octo/demo")
                    .header("Last-Event-ID", empty_hb.id.as_deref().unwrap())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(empty_reconnect.status(), StatusCode::OK);
        let mut empty_reconnect_reader = SseFrameReader::new(empty_reconnect.into_body());
        let empty_resync =
            tokio::time::timeout(Duration::from_secs(2), empty_reconnect_reader.next_frame())
                .await
                .expect("empty reconnect resync timeout")
                .expect("empty reconnect resync");
        assert_eq!(
            empty_resync.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        assert_eq!(empty_resync.id.as_deref(), Some("0"));
        let parsed_empty_resync: StreamResyncRequiredEvent =
            serde_json::from_str(&empty_resync.data).unwrap();
        assert_eq!(
            parsed_empty_resync.reason,
            RESYNC_REASON_PROJECTION_TOPIC_RECONNECT
        );
        assert_eq!(parsed_empty_resync.last_event_id, Some(0));
        drop(empty_reconnect_reader);

        // 2. Non-empty store: pre-populate 3 events before initial connect.
        let now = Utc::now();
        let pre_connect: Vec<LogRecord> = (1..=3)
            .map(|i| {
                sample_heartbeat_event(
                    &format!("pre-{i}"),
                    "octo/demo",
                    "agent-a[bot]",
                    "run-1",
                    RunnerState::Active,
                    Some(Stage::Implementation),
                    Some(now),
                    30,
                    now + chrono::Duration::seconds(i),
                )
            })
            .collect();
        store.ingest_events(&pre_connect).await.unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=events&repo=octo/demo")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut reader = SseFrameReader::new(resp.into_body());

        let hb = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("idle heartbeat timeout")
            .expect("idle heartbeat");
        assert_eq!(hb.event.as_deref(), Some(SSE_EVENT_STREAM_HEARTBEAT));
        assert_eq!(hb.id.as_deref(), Some("3"));
        let hb_payload: StreamHeartbeatEvent = serde_json::from_str(&hb.data).unwrap();
        assert_eq!(hb_payload.last_seq, Some(3));
        drop(reader);

        // Reconnect using the heartbeat's seeded id: pre-connect events 1..=3 must NOT replay,
        // while a post-connect event (seq 4) IS delivered.
        let reconnect_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=events&repo=octo/demo")
                    .header("Last-Event-ID", hb.id.as_deref().unwrap())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reconnect_resp.status(), StatusCode::OK);
        let mut reconnect_reader = SseFrameReader::new(reconnect_resp.into_body());

        let post_ev = sample_heartbeat_event(
            "post-4",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Review),
            Some(now),
            30,
            now + chrono::Duration::seconds(4),
        );
        let body = serde_json::to_vec(&IngestEventsRequest {
            events: vec![post_ev],
        })
        .unwrap();
        let ingest_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ingest_resp.status(), StatusCode::OK);

        let next_frame = loop {
            let f = tokio::time::timeout(Duration::from_secs(2), reconnect_reader.next_frame())
                .await
                .expect("post-reconnect telemetry frame timeout")
                .expect("post-reconnect telemetry frame");
            if f.event.as_deref() == Some(SSE_EVENT_STREAM_HEARTBEAT) {
                continue;
            }
            break f;
        };
        assert_eq!(next_frame.event.as_deref(), Some(SSE_EVENT_TELEMETRY_EVENT));
        assert_eq!(next_frame.id.as_deref(), Some("4"));
        let parsed: TelemetryStreamEvent = serde_json::from_str(&next_frame.data).unwrap();
        assert_eq!(parsed.seq, 4);
        assert_eq!(parsed.record.event_id, "post-4");
    }

    #[tokio::test]
    async fn sse_initial_connection_seeds_watermark_for_seq_none_lifecycle_frames() {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use tower::ServiceExt;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = Utc::now();
        let pre_connect: Vec<LogRecord> = (1..=2)
            .map(|i| {
                sample_heartbeat_event(
                    &format!("lc-pre-{i}"),
                    "octo/demo",
                    "agent-a[bot]",
                    "run-1",
                    RunnerState::Active,
                    Some(Stage::Implementation),
                    Some(now),
                    30,
                    now + chrono::Duration::seconds(i),
                )
            })
            .collect();
        store.ingest_events(&pre_connect).await.unwrap();

        let hub = TelemetryEventHub::new();
        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_replay_window: 10,
                stream_heartbeat_interval: Duration::from_secs(60),
                event_hub: Some(hub.clone()),
                ..TelemetryServerConfig::default()
            },
        );

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=lifecycle&repo=octo/demo")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut reader = SseFrameReader::new(resp.into_body());

        hub.publish_lifecycle_updated(
            None,
            sample_lifecycle("octo/demo", 77, Some("agent-a[bot]")),
        );

        let lc_frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("lifecycle frame timeout")
            .expect("lifecycle frame");
        assert_eq!(lc_frame.event.as_deref(), Some(SSE_EVENT_LIFECYCLE_UPDATED));
        assert_eq!(lc_frame.id.as_deref(), Some("2"));
        drop(reader);

        // Reconnect with that seeded Last-Event-ID on lifecycle+events: must emit
        // projection_topic_reconnect immediately with zero pre-connect telemetry.event replay.
        let reconnect_resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events?topics=lifecycle,events&repo=octo/demo")
                    .header("Last-Event-ID", lc_frame.id.as_deref().unwrap())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reconnect_resp.status(), StatusCode::OK);
        let mut reconnect_reader = SseFrameReader::new(reconnect_resp.into_body());

        let first = tokio::time::timeout(Duration::from_secs(2), reconnect_reader.next_frame())
            .await
            .expect("reconnect resync timeout")
            .expect("reconnect resync");
        assert_eq!(
            first.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        assert_eq!(first.id.as_deref(), Some("2"));
        let resync: StreamResyncRequiredEvent = serde_json::from_str(&first.data).unwrap();
        assert_eq!(resync.reason, RESYNC_REASON_PROJECTION_TOPIC_RECONNECT);
        assert_eq!(resync.last_event_id, Some(2));
    }

    #[tokio::test]
    async fn sse_invalid_last_event_id_resync_frame_seeds_watermark() {
        use crate::http::{
            NoopRepoSyncStatusProvider, TelemetryServerConfig, build_telemetry_router,
        };
        use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use fabrica_core::secret::SecretRedactor;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;
        use tower::ServiceExt;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = Utc::now();
        store
            .ingest_events(&[sample_heartbeat_event(
                "inv-1",
                "octo/demo",
                "agent-a[bot]",
                "run-1",
                RunnerState::Active,
                Some(Stage::Implementation),
                Some(now),
                30,
                now,
            )])
            .await
            .unwrap();

        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                stream_replay_window: 10,
                stream_heartbeat_interval: Duration::from_secs(60),
                ..TelemetryServerConfig::default()
            },
        );

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/stream/events")
                    .header("Last-Event-ID", "not-a-number")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut reader = SseFrameReader::new(resp.into_body());

        let frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
            .await
            .expect("invalid id resync timeout")
            .expect("invalid id resync");
        assert_eq!(
            frame.event.as_deref(),
            Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
        );
        assert_eq!(frame.id.as_deref(), Some("1"));
        let resync: StreamResyncRequiredEvent = serde_json::from_str(&frame.data).unwrap();
        assert_eq!(resync.reason, RESYNC_REASON_INVALID_LAST_EVENT_ID);
        assert_eq!(resync.last_event_id, None);
    }

    #[test]
    fn handle_notification_preserves_concurrent_telemetry_seq_and_seeds_projection_watermark() {
        use crate::test_support::sample_heartbeat_event;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;

        let filter = StreamFilter::default();
        let now = Utc::now();

        // When concurrent telemetry events 4 and 5 were committed before latest_event_seq()
        // returned 5, delivering event 4 first must set last_emitted_seq to 4 (not 5) so
        // disconnecting between 4 and 5 replays 5.
        let mut last_emitted = None;
        let ev4 = StoredTelemetryEvent {
            seq: 4,
            record: sample_heartbeat_event(
                "conc-4",
                "octo/demo",
                "agent-a[bot]",
                "run-1",
                RunnerState::Active,
                Some(Stage::Implementation),
                Some(now),
                30,
                now,
            ),
        };
        assert!(
            handle_notification(
                &filter,
                StreamNotification::TelemetryEvent(ev4),
                DEFAULT_REPLAY_WINDOW,
                None,
                Some(5),
                &mut last_emitted,
            )
            .is_some()
        );
        assert_eq!(last_emitted, Some(4));

        // On an idle or projection-only stream with no prior emitted seq, a seq: None lifecycle
        // update promotes initial_watermark so the frame carries id: 5.
        let mut proj_last_emitted = None;
        assert!(
            handle_notification(
                &filter,
                StreamNotification::LifecycleUpdated {
                    seq: None,
                    lifecycle: sample_lifecycle("octo/demo", 99, Some("agent-a[bot]")),
                },
                DEFAULT_REPLAY_WINDOW,
                None,
                Some(5),
                &mut proj_last_emitted,
            )
            .is_some()
        );
        assert_eq!(proj_last_emitted, Some(5));
    }
}
