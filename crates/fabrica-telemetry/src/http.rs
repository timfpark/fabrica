use crate::agents::AgentAnalyticsService;
use crate::baselines::BaselineProjectorService;
use crate::fleet::FleetLivenessService;
use crate::ingestion::TelemetryIngestionService;
use crate::issues::IssuesQueryService;
use crate::kpis::KpisQueryService;
use crate::locks::LocksHealthQueryService;
use crate::reconciler::GitHubTimelineReconciler;
use crate::reviews::ReviewEffectivenessService;
use crate::stream::{DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_REPLAY_WINDOW, TelemetryEventHub};
use crate::ui::{UiAssetSource, is_v1_api_path, serve_ui_request, ui_disabled_not_found_response};
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry_api::{GitHubTimelineClient, RepoSyncStatus, TelemetryStore};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

pub(crate) mod agents;
mod auth;
pub(crate) mod baselines;
mod extract;
pub(crate) mod github_webhook;
pub(crate) mod health;
pub(crate) mod ingest;
pub(crate) mod issues;
pub(crate) mod kpis;
pub(crate) mod reviews;
pub(crate) mod stream;

pub use agents::{AgentActivityQuery, AgentsQuery, FleetAgentsQuery};
pub use auth::{ResolvedAuthPolicy, TelemetryApiError, TelemetryAuthConfig};
pub use baselines::{CiBaselinesQuery, CommandBaselinesQuery};
pub use extract::ApiErrorResponse;
pub use github_webhook::{GitHubWebhookReceiver, WebhookOutcomeCounts};
pub use health::LocksHealthQuery;
pub use issues::{IssueTimelineQuery, ListIssuesQuery};
pub use kpis::{KpisSummaryQuery, KpisThroughputQuery};
pub use reviews::ReviewsEffectivenessQuery;
pub use stream::StreamEventsQuery;

/// Maximum HTTP request body size accepted by ingestion endpoints (8 MiB).
pub const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Server configuration passed from the composition root (`fabrica-telemetry-api`) into
/// [`build_telemetry_router`].
#[derive(Clone)]
pub struct TelemetryServerConfig {
    pub auth: ResolvedAuthPolicy,
    /// Whether embedded web UI serving is enabled (`--no-ui` / `FABRICA_TELEMETRY_UI_ENABLED`).
    pub ui_enabled: bool,
    /// Optional embedded UI asset source supplied by `fabrica-telemetry-api` when built with the
    /// `embed-ui` feature. When `None`, non-`/v1/*` routes return `404 Not Found`.
    pub ui_assets: Option<Arc<dyn UiAssetSource>>,
    /// Maximum number of missed events replayed on `Last-Event-ID` reconnect before emitting
    /// `stream.resync_required` (default: 1,000 per ADR 0007 Section 6).
    pub stream_replay_window: usize,
    /// Interval between SSE `stream.heartbeat` keep-alive frames (default: 15 seconds).
    pub stream_heartbeat_interval: Duration,
    /// Optional shared live notification hub (created automatically when `None`).
    pub event_hub: Option<TelemetryEventHub>,
    /// No webhook route is installed unless an App receiver is supplied.
    pub github_webhook: Option<Arc<GitHubWebhookReceiver>>,
    /// Optional graceful-shutdown signal (`true` when shutdown is requested) used to close
    /// active `GET /v1/stream/events` streams so `axum::serve(...).with_graceful_shutdown(...)`
    /// can exit cleanly.
    pub shutdown: Option<watch::Receiver<bool>>,
}

impl std::fmt::Debug for TelemetryServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryServerConfig")
            .field("auth", &self.auth)
            .field("ui_enabled", &self.ui_enabled)
            .field("ui_assets_present", &self.ui_assets.is_some())
            .field("stream_replay_window", &self.stream_replay_window)
            .field("stream_heartbeat_interval", &self.stream_heartbeat_interval)
            .field("event_hub", &self.event_hub)
            .field("github_webhook_enabled", &self.github_webhook.is_some())
            .field("shutdown_present", &self.shutdown.is_some())
            .finish()
    }
}

impl Default for TelemetryServerConfig {
    fn default() -> Self {
        Self {
            auth: ResolvedAuthPolicy::default(),
            ui_enabled: true,
            ui_assets: None,
            stream_replay_window: DEFAULT_REPLAY_WINDOW,
            stream_heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            event_hub: None,
            github_webhook: None,
            shutdown: None,
        }
    }
}

/// Read-only provider exposing per-repository reconciler sync timestamps to `GET /v1/health`.
pub trait RepoSyncStatusProvider: Send + Sync {
    fn repo_sync_statuses(&self) -> Vec<RepoSyncStatus>;
}

/// Default no-op [`RepoSyncStatusProvider`] used when GitHub reconciliation is not configured.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopRepoSyncStatusProvider;

impl RepoSyncStatusProvider for NoopRepoSyncStatusProvider {
    fn repo_sync_statuses(&self) -> Vec<RepoSyncStatus> {
        Vec::new()
    }
}

impl<S, C> RepoSyncStatusProvider for GitHubTimelineReconciler<S, C>
where
    S: TelemetryStore + ?Sized + 'static,
    C: GitHubTimelineClient + ?Sized + 'static,
{
    fn repo_sync_statuses(&self) -> Vec<RepoSyncStatus> {
        GitHubTimelineReconciler::repo_sync_statuses(self)
    }
}

struct ApiStateInner {
    store: Arc<dyn TelemetryStore>,
    ingestion: TelemetryIngestionService<dyn TelemetryStore>,
    rejection_windows: ingest::RejectionWindows,
    warning_sink: Box<dyn Fn(serde_json::Value) + Send + Sync>,
    fleet: FleetLivenessService<dyn TelemetryStore>,
    agents: AgentAnalyticsService<dyn TelemetryStore>,
    issues: IssuesQueryService<dyn TelemetryStore>,
    kpis: KpisQueryService<dyn TelemetryStore>,
    locks: LocksHealthQueryService<dyn TelemetryStore>,
    reviews: ReviewEffectivenessService<dyn TelemetryStore>,
    baselines: BaselineProjectorService<dyn TelemetryStore>,
    repo_sync: Arc<dyn RepoSyncStatusProvider>,
    event_hub: TelemetryEventHub,
    stream_replay_window: usize,
    stream_heartbeat_interval: Duration,
    shutdown: Option<watch::Receiver<bool>>,
    auth: ResolvedAuthPolicy,
    redactor: SecretRedactor,
    ui_enabled: bool,
    ui_assets: Option<Arc<dyn UiAssetSource>>,
}

type ApiState = Arc<ApiStateInner>;

/// Builds the Axum HTTP router for the Fabrica Telemetry API.
pub fn build_telemetry_router(
    store: Arc<dyn TelemetryStore>,
    repo_sync: Arc<dyn RepoSyncStatusProvider>,
    redactor: SecretRedactor,
    config: TelemetryServerConfig,
) -> Router {
    build_router_with_warning_sink(store, repo_sync, redactor, config, |warning| {
        write_rejection_warning(std::io::stderr().lock(), &warning);
    })
}

fn write_rejection_warning(mut writer: impl std::io::Write, warning: &serde_json::Value) {
    // The batch may already be persisted; a diagnostic failure must not trigger a retry.
    let _ = writeln!(writer, "{warning}");
}

fn build_router_with_warning_sink(
    store: Arc<dyn TelemetryStore>,
    repo_sync: Arc<dyn RepoSyncStatusProvider>,
    mut redactor: SecretRedactor,
    config: TelemetryServerConfig,
    warning_sink: impl Fn(serde_json::Value) + Send + Sync + 'static,
) -> Router {
    if let Some(receiver) = &config.github_webhook {
        redactor.register(&receiver.secret);
    }
    let event_hub = config.event_hub.unwrap_or_default();
    let ingestion = TelemetryIngestionService::new(Arc::clone(&store))
        .with_redactor(redactor.clone())
        .with_event_hub(event_hub.clone());
    let fleet = FleetLivenessService::new(Arc::clone(&store));
    let agents = AgentAnalyticsService::new(Arc::clone(&store));
    let issues = IssuesQueryService::new(Arc::clone(&store));
    let kpis = KpisQueryService::new(Arc::clone(&store));
    let locks = LocksHealthQueryService::new(Arc::clone(&store));
    let reviews = ReviewEffectivenessService::new(Arc::clone(&store));
    let baselines = BaselineProjectorService::new(Arc::clone(&store));

    let state = Arc::new(ApiStateInner {
        store,
        ingestion,
        rejection_windows: ingest::RejectionWindows::default(),
        warning_sink: Box::new(warning_sink),
        fleet,
        agents,
        issues,
        kpis,
        locks,
        reviews,
        baselines,
        repo_sync,
        event_hub,
        stream_replay_window: config.stream_replay_window,
        stream_heartbeat_interval: config.stream_heartbeat_interval,
        shutdown: config.shutdown,
        auth: config.auth,
        redactor,
        ui_enabled: config.ui_enabled,
        ui_assets: config.ui_assets,
    });

    let ingest_routes = Router::new()
        .route("/events", post(ingest::ingest_events_handler))
        .route("/metrics", post(ingest::ingest_metrics_handler))
        .route("/ndjson", post(ingest::ingest_ndjson_handler))
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_ingest_auth,
        ));

    let read_routes = Router::new()
        .route("/fleet/agents", get(agents::list_fleet_agents_handler))
        .route(
            "/fleet/escalations",
            get(agents::list_fleet_escalations_handler),
        )
        .route("/agents", get(agents::list_agents_handler))
        .route(
            "/agents/{agent}/activity",
            get(agents::get_agent_activity_handler),
        )
        .route("/issues", get(issues::list_issues_handler))
        .route(
            "/issues/{issue_number}/timeline",
            get(issues::get_issue_timeline_handler),
        )
        .route("/kpis/summary", get(kpis::get_kpis_summary_handler))
        .route("/kpis/conwip", get(kpis::get_kpis_conwip_handler))
        .route("/kpis/throughput", get(kpis::get_kpis_throughput_handler))
        .route(
            "/kpis/active-throughput",
            get(kpis::get_active_throughput_handler),
        )
        .route("/kpis/quality", get(kpis::get_quality_handler))
        .route("/locks/health", get(health::get_locks_health_handler))
        .route(
            "/reviews/effectiveness",
            get(reviews::get_reviews_effectiveness_handler),
        )
        .route(
            "/baselines/commands",
            get(baselines::get_command_baselines_handler),
        )
        .route("/baselines/ci", get(baselines::get_ci_baselines_handler))
        .route("/stream/events", get(stream::stream_events_handler))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_read_auth,
        ));

    let mut v1_routes = Router::new()
        .route("/health", get(health::health_handler))
        .nest("/ingest", ingest_routes)
        .merge(read_routes)
        .fallback(extract::v1_not_found_handler);

    if let Some(receiver) = config.github_webhook {
        v1_routes = v1_routes.route(
            "/webhooks/github",
            post(github_webhook::github_webhook_handler).layer(axum::Extension(receiver)),
        );
    }

    Router::new()
        .nest("/v1", v1_routes)
        .fallback(root_fallback_handler)
        .with_state(state)
}

async fn root_fallback_handler(State(state): State<ApiState>, request: Request) -> Response {
    let raw_path = request.uri().path();
    if is_v1_api_path(raw_path) {
        return extract::v1_not_found_handler().await.into_response();
    }

    if !state.ui_enabled {
        return ui_disabled_not_found_response(request.method());
    }

    let Some(assets) = state.ui_assets.as_deref() else {
        return ui_disabled_not_found_response(request.method());
    };

    serve_ui_request(request.method(), raw_path, assets)
}

#[cfg(test)]
mod tests;
