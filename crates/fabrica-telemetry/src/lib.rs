//! Storage-independent telemetry ingestion, reconciliation and queries.
//!
//! The `fabrica-telemetry-api` binary injects implementations of
//! [`fabrica_core::telemetry_api::TelemetryStore`] and
//! [`fabrica_core::telemetry_api::GitHubTimelineClient`], plus optional
//! [`UiAssetSource`] assets. Prefer crate-root imports where available:
//!
//! * Serve HTTP with [`build_telemetry_router`] and [`TelemetryServerConfig`].
//!   Use [`TelemetryAuthConfig`] for access policy and [`openapi_json`] for the schema.
//! * Share a [`TelemetryEventHub`] between [`TelemetryIngestionService`],
//!   [`GitHubTimelineReconciler`] and the server for live updates and SSE replay.
//! * Query snapshots and history with [`FleetLivenessService`], [`query_escalations`],
//!   [`AgentAnalyticsService`] and [`IssuesQueryService`]. For metrics use
//!   [`KpisQueryService`], [`ReviewEffectivenessService`], [`LocksHealthQueryService`]
//!   and [`BaselineProjectorService`].
//!
//! Public module paths remain supported. Import [`http::KpisThroughputQuery`]
//! and [`kpis::active::ActiveThroughputQuery`] from their modules. For GitHub
//! deliveries use [`GitHubWebhookReceiver`] at the HTTP boundary and
//! [`webhook::normalize_webhook`] only after authentication.
//!
//! The `test-support` feature exposes `fabrica_telemetry::InMemoryTelemetryStore`
//! for external tests; production consumers do not need it.

pub mod agents;
pub mod baselines;
mod copilot_usage;
pub mod escalations;
pub mod fleet;
mod followups;
pub mod http;
pub mod ingestion;
pub mod issues;
pub mod kpis;
mod lifecycle_queries;
pub mod locks;
mod merges;
pub mod openapi;
mod query;
pub mod reconciler;
pub mod reviews;
pub mod stream;
pub mod ui;
pub mod webhook;

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_support;
#[cfg(feature = "test-support")]
pub use test_support::InMemoryTelemetryStore;

pub use agents::AgentAnalyticsService;
pub use baselines::{
    BaselineProjectorService, CiBaselineFilter, CommandBaselineFilter, DEFAULT_MAX_RECENT_SAMPLES,
    compute_host_profile_hash, project_execution_baseline, project_execution_baselines,
};
pub use escalations::query_escalations;
pub use fleet::{
    FleetLivenessService, RUN_TAKEOVER_GRACE_SECONDS, classify_fleet_liveness, project_fleet_event,
    project_fleet_states,
};
pub use http::{
    AgentActivityQuery, AgentsQuery, ApiErrorResponse, CiBaselinesQuery, CommandBaselinesQuery,
    FleetAgentsQuery, GitHubWebhookReceiver, IssueTimelineQuery, KpisSummaryQuery, ListIssuesQuery,
    LocksHealthQuery, MAX_HTTP_BODY_BYTES, NoopRepoSyncStatusProvider, RepoSyncStatusProvider,
    ResolvedAuthPolicy, ReviewsEffectivenessQuery, StreamEventsQuery, TelemetryApiError,
    TelemetryAuthConfig, TelemetryServerConfig, build_telemetry_router,
};
pub use ingestion::{
    MAX_EVENT_PAYLOAD_BYTES, MAX_PENDING_PROJECTION_IDS, TelemetryIngestionService,
};
pub use issues::{IssuesQueryService, build_stage_breakdown, build_timeline_entries};
pub use kpis::KpisQueryService;
pub use locks::LocksHealthQueryService;
pub use openapi::{TelemetryApiDoc, openapi_json, openapi_spec};
pub use reconciler::{
    DEFAULT_ACTIVE_POLL_INTERVAL_SECONDS, DEFAULT_BACKLOG_LABEL, DEFAULT_RECONCILER_AGENT,
    DEFAULT_SWEEP_INTERVAL_SECONDS, DEFAULT_SWEEP_LOOKBACK_SECONDS, GitHubTimelineReconciler,
    ReconcileIssueOutcome, ReconcilePassSummary, ReconcilerConfig, ReconcilerError,
    WebhookProcessingStatus, WebhookProjection,
};
pub use reviews::{ReviewEffectivenessService, compute_reviews_effectiveness};
pub use stream::{
    DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_REPLAY_WINDOW, DEFAULT_STREAM_CHANNEL_CAPACITY,
    FleetUpdatedEvent, LifecycleUpdatedEvent, RESYNC_REASON_FLEET_PUBLISH_FAILED,
    RESYNC_REASON_INVALID_LAST_EVENT_ID, RESYNC_REASON_PROJECTION_TOPIC_RECONNECT,
    RESYNC_REASON_REPLAY_STORE_ERROR, RESYNC_REASON_REPLAY_WINDOW_EXCEEDED,
    RESYNC_REASON_STREAM_LAGGED, SSE_EVENT_FLEET_UPDATED, SSE_EVENT_LIFECYCLE_UPDATED,
    SSE_EVENT_STREAM_HEARTBEAT, SSE_EVENT_STREAM_RESYNC_REQUIRED, SSE_EVENT_TELEMETRY_EVENT,
    StreamFilter, StreamHeartbeatEvent, StreamNotification, StreamResyncRequiredEvent,
    StreamTopics, TelemetryEventHub, TelemetryStreamEvent,
};
pub use ui::{
    UI_CACHE_CONTROL_IMMUTABLE, UI_CACHE_CONTROL_NO_CACHE, UI_CONTENT_SECURITY_POLICY,
    UI_PERMISSIONS_POLICY, UI_REFERRER_POLICY, UI_X_CONTENT_TYPE_OPTIONS, UiAsset, UiAssetSource,
};
