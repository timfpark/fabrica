use crate::agents::AgentAnalyticsService;
use crate::baselines::{
    BaselineProjectorService, CiBaselineFilter, CommandBaselineFilter, DEFAULT_MAX_RECENT_SAMPLES,
};
use crate::fleet::FleetLivenessService;
use crate::ingestion::{RejectionCounts, RejectionReason, TelemetryIngestionService};
use crate::issues::IssuesQueryService;
use crate::kpis::KpisQueryService;
use crate::locks::LocksHealthQueryService;
use crate::reconciler::GitHubTimelineReconciler;
use crate::reviews::ReviewEffectivenessService;
use crate::stream::{
    DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_REPLAY_WINDOW, StreamFilter, StreamTopics,
    TelemetryEventHub, parse_last_event_id, spawn_sse_stream,
};
use crate::ui::{UiAssetSource, is_v1_api_path, serve_ui_request, ui_disabled_not_found_response};
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Path, Query, Request, State};
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use fabrica_core::pool::validate_repo_slug;
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_core::telemetry::WorkflowId;
use fabrica_core::telemetry_api::{
    AgentActivityResponse, AgentRoleFilter, AgentsSummaryResponse, CiBaselinesResponse,
    CommandBaselinesResponse, FleetAgentsResponse, GitHubTimelineClient, HealthResponse,
    IngestEventsRequest, IngestMetricsRequest, IngestResponse, IssueEscalationFilter,
    IssueTimelineResponse, IssuesListResponse, IssuesQuery, KpisSummaryResponse,
    LocksHealthResponse, PaginationQuery, RepoSyncStatus, ReviewsEffectivenessResponse,
    TelemetryStore, TelemetryStoreError, ThroughputBucketUnit, ThroughputQuery,
    ThroughputSeriesResponse, TimeRangeQuery, parse_issue_lifecycle_statuses,
};
use serde::de::{self, DeserializeOwned, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use utoipa::{IntoParams, ToSchema};

/// Maximum HTTP request body size accepted by ingestion endpoints (8 MiB).
pub const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Structured JSON error payload returned by `/v1/*` endpoints on 4xx/5xx responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ApiErrorResponse {
    pub error: String,
    pub message: String,
}

impl ApiErrorResponse {
    pub fn new(error: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            message: message.into(),
        }
    }
}

/// Configuration and startup validation errors for the telemetry HTTP API.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TelemetryApiError {
    #[error(
        "refusing to bind non-loopback address {bind_addr} without bearer-token authentication; \
         set FABRICA_TELEMETRY_INGEST_TOKEN (and optionally FABRICA_TELEMETRY_READ_TOKEN) or pass \
         --allow-insecure-no-auth for isolated private networks"
    )]
    InsecureNonLoopbackBind { bind_addr: SocketAddr },
}

/// Raw authentication inputs supplied from CLI flags and environment variables.
#[derive(Debug, Clone, Default)]
pub struct TelemetryAuthConfig {
    pub ingest_token: Option<SecretString>,
    pub read_token: Option<SecretString>,
    pub allow_insecure_no_auth: bool,
}

impl TelemetryAuthConfig {
    /// Validates and resolves effective ingest and read bearer-token requirements per
    /// ADR 0007 and ADR 0008.
    ///
    /// * On non-loopback binds without `allow_insecure_no_auth`, both `/v1/ingest/*` and
    ///   read-only `/v1/*` routes must be authenticated (with `read_token` falling back to
    ///   `ingest_token` when unset).
    /// * When `allow_insecure_no_auth` is enabled and `read_token` is unset, read-only
    ///   `/v1/*` routes allow unauthenticated access while `/v1/ingest/*` still enforces
    ///   `ingest_token` whenever configured (no implicit fallback of `read_token` to
    ///   `ingest_token`).
    pub fn resolve(self, bind_addr: SocketAddr) -> Result<ResolvedAuthPolicy, TelemetryApiError> {
        let ingest_token = normalize_secret(self.ingest_token);
        let explicit_read_token = normalize_secret(self.read_token);
        let read_token_configured = explicit_read_token.is_some();

        let effective_read_token = if read_token_configured {
            explicit_read_token
        } else if self.allow_insecure_no_auth {
            None
        } else {
            ingest_token.clone()
        };

        if !bind_addr.ip().is_loopback()
            && !self.allow_insecure_no_auth
            && (ingest_token.is_none() || effective_read_token.is_none())
        {
            return Err(TelemetryApiError::InsecureNonLoopbackBind { bind_addr });
        }

        Ok(ResolvedAuthPolicy {
            ingest_token,
            read_token: effective_read_token,
            read_token_configured,
        })
    }
}

fn normalize_secret(token: Option<SecretString>) -> Option<SecretString> {
    token.and_then(|s| {
        let trimmed = s.expose().trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(SecretString::new(trimmed.to_string()))
        }
    })
}

/// Effective bearer-token enforcement policy after ADR 0007 / ADR 0008 resolution.
#[derive(Debug, Clone, Default)]
pub struct ResolvedAuthPolicy {
    ingest_token: Option<SecretString>,
    read_token: Option<SecretString>,
    read_token_configured: bool,
}

impl ResolvedAuthPolicy {
    pub fn ingest_token_required(&self) -> bool {
        self.ingest_token.is_some()
    }

    pub fn read_token_required(&self) -> bool {
        self.read_token.is_some()
    }

    pub(crate) fn verify_ingest_bearer(&self, header_value: Option<&str>) -> bool {
        verify_optional_bearer(self.ingest_token.as_ref(), header_value)
    }

    pub(crate) fn verify_read_bearer(&self, header_value: Option<&str>) -> bool {
        verify_optional_bearer(self.read_token.as_ref(), header_value)
    }
}

fn verify_optional_bearer(expected: Option<&SecretString>, header_value: Option<&str>) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    let Some(raw) = header_value else {
        return false;
    };
    let Some(provided) = extract_bearer_token(raw) else {
        return false;
    };
    constant_time_token_eq(expected.expose().as_bytes(), provided.as_bytes())
}

fn extract_bearer_token(header: &str) -> Option<&str> {
    let mut parts = header.trim().splitn(2, char::is_whitespace);
    let scheme = parts.next()?;
    let token = parts.next()?.trim();
    if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
        Some(token)
    } else {
        None
    }
}

/// Constant-time comparison over fixed-length SHA-256 digests so neither token length nor
/// matching prefixes leak through timing side channels.
fn constant_time_token_eq(expected: &[u8], provided: &[u8]) -> bool {
    let expected_digest = Sha256::digest(expected);
    let provided_digest = Sha256::digest(provided);
    let mut diff = 0u8;
    for (a, b) in expected_digest.iter().zip(provided_digest.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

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

pub(crate) struct ApiStateInner {
    store: Arc<dyn TelemetryStore>,
    ingestion: TelemetryIngestionService<dyn TelemetryStore>,
    rejection_windows: Mutex<BTreeMap<IngestEndpoint, RejectionWindow>>,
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

pub(crate) type ApiState = Arc<ApiStateInner>;

/// Query parameters for `GET /v1/fleet/agents`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct FleetAgentsQuery {
    /// Optional `owner/name` repository filter. Omit to aggregate across all repositories.
    #[param(example = "octo/demo", nullable = false)]
    pub repo: Option<String>,
    /// Optional agent login filter (for example `octo-agent-alejandro[bot]`).
    #[param(example = "octo-agent-alejandro[bot]", nullable = false)]
    pub agent: Option<String>,
}

/// Query parameters for `GET /v1/agents`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AgentsQuery {
    /// Optional `owner/name` repository filter. Omit to aggregate across all repositories.
    #[param(example = "octo/demo", nullable = false)]
    pub repo: Option<String>,
    /// Optional inclusive lower bound timestamp (RFC 3339).
    #[param(example = "2026-12-01T00:00:00Z", nullable = false)]
    pub from: Option<DateTime<Utc>>,
    /// Optional inclusive upper bound timestamp (RFC 3339).
    #[param(example = "2026-12-12T23:59:59Z", nullable = false)]
    pub to: Option<DateTime<Utc>>,
}

/// Query parameters for `GET /v1/agents/{agent}/activity`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AgentActivityQuery {
    /// Optional `owner/name` repository filter. Omit to aggregate across all repositories.
    #[param(example = "octo/demo", nullable = false)]
    pub repo: Option<String>,
    /// Optional inclusive lower bound timestamp (RFC 3339).
    #[param(example = "2026-12-01T00:00:00Z", nullable = false)]
    pub from: Option<DateTime<Utc>>,
    /// Optional inclusive upper bound timestamp (RFC 3339).
    #[param(example = "2026-12-12T23:59:59Z", nullable = false)]
    pub to: Option<DateTime<Utc>>,
    /// Maximum number of recent runner events returned per page (default 50).
    #[param(example = 50, nullable = false)]
    pub limit: Option<usize>,
    /// Opaque pagination cursor returned as `next_cursor` by a previous page.
    #[param(nullable = false)]
    pub cursor: Option<String>,
}

/// Query parameters for `GET /v1/issues`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListIssuesQuery {
    /// Optional `owner/name` repository filter. Omit to aggregate across all repositories.
    #[param(example = "octo/demo", nullable = false)]
    pub repo: Option<String>,
    /// Optional issue lifecycle status filter: a single `IssueLifecycleStatus` value (for example
    /// `escalated`) or a comma-separated list of distinct statuses (`open`, `in_progress`,
    /// `awaiting_review`, `awaiting_human_merge`, `merged`, `closed`, `escalated`; for example
    /// `in_progress,awaiting_review`). Empty or unknown status tokens return `400 Bad Request`.
    #[param(example = "in_progress,awaiting_review", nullable = false)]
    pub status: Option<String>,
    /// Restrict to issues with a confirmed outstanding escalation before pagination.
    /// Independent of lifecycle status and agent liveness. Other values return 400.
    #[param(nullable = false)]
    pub escalation: Option<IssueEscalationFilter>,
    /// Optional agent login filter (for example `octo-agent-alejandro[bot]`).
    #[param(example = "octo-agent-alejandro[bot]", nullable = false)]
    pub agent: Option<String>,
    /// Optional agent participation role filter (`any`, `author`, or `reviewer`; defaults to `any` when `agent` is set).
    #[param(nullable = false)]
    pub role: Option<AgentRoleFilter>,
    /// Optional inclusive RFC 3339 lower bound on effective recency (`COALESCE(merged_at, closed_at, updated_at)`).
    #[param(example = "2026-12-01T00:00:00Z", nullable = false)]
    pub from: Option<DateTime<Utc>>,
    /// Optional inclusive RFC 3339 upper bound on effective recency (`COALESCE(merged_at, closed_at, updated_at)`).
    #[param(example = "2026-12-31T23:59:59Z", nullable = false)]
    pub to: Option<DateTime<Utc>>,
    /// Maximum number of issue summaries to return per page (default 50).
    #[param(example = 50, nullable = false)]
    pub limit: Option<usize>,
    /// Opaque pagination cursor returned in `next_cursor` by a previous page.
    #[param(nullable = false)]
    pub cursor: Option<String>,
}

/// Query parameters for `GET /v1/issues/{issue_number}/timeline`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct IssueTimelineQuery {
    /// Required `owner/name` repository slug (issue numbers are repository-scoped).
    #[param(example = "octo/demo", required = true)]
    pub repo: Option<String>,
}

/// Query parameters for `GET /v1/kpis/summary`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct KpisSummaryQuery {
    /// Optional `owner/name` repository filter. Omit to aggregate across all repositories.
    #[param(example = "octo/demo", nullable = false)]
    pub repo: Option<String>,
    /// Optional agent login filter (for example `octo-agent-alejandro[bot]`).
    #[param(example = "octo-agent-alejandro[bot]", nullable = false)]
    pub agent: Option<String>,
    /// Optional inclusive RFC 3339 lower bound timestamp.
    #[param(example = "2026-12-01T00:00:00Z", nullable = false)]
    pub from: Option<DateTime<Utc>>,
    /// Optional inclusive RFC 3339 upper bound timestamp.
    #[param(example = "2026-12-31T23:59:59Z", nullable = false)]
    pub to: Option<DateTime<Utc>>,
}

/// Query parameters for `GET /v1/kpis/throughput`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct KpisThroughputQuery {
    /// Optional `owner/name` repository filter. Omit to aggregate across all repositories.
    #[param(example = "octo/demo", nullable = false)]
    pub repo: Option<String>,
    /// Optional author agent login filter (for example `octo-agent-alejandro[bot]`).
    #[param(example = "octo-agent-alejandro[bot]", nullable = false)]
    pub agent: Option<String>,
    /// Optional workflow identifier filter (for example `feature_delivery`). Omit to include all workflows.
    #[param(example = "feature_delivery", nullable = false)]
    pub workflow: Option<WorkflowId>,
    /// Optional inclusive RFC 3339 lower bound timestamp (defaults to `to - 30d`).
    #[param(example = "2026-12-01T00:00:00Z", nullable = false)]
    pub from: Option<DateTime<Utc>>,
    /// Optional inclusive RFC 3339 upper bound timestamp (defaults to current UTC time).
    #[param(example = "2026-12-31T23:59:59Z", nullable = false)]
    pub to: Option<DateTime<Utc>>,
    /// Optional UTC time bucket granularity (`hour`, `day`, or `week`). Defaults automatically from `[from, to]` span.
    #[param(nullable = false)]
    pub bucket: Option<ThroughputBucketUnit>,
}

/// Query parameters for `GET /v1/locks/health`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct LocksHealthQuery {
    /// Optional `owner/name` repository filter. Omit to aggregate across all repositories.
    #[param(example = "octo/demo", nullable = false)]
    pub repo: Option<String>,
    /// Optional inclusive RFC 3339 lower bound timestamp.
    #[param(example = "2026-12-01T00:00:00Z", nullable = false)]
    pub from: Option<DateTime<Utc>>,
    /// Optional inclusive RFC 3339 upper bound timestamp.
    #[param(example = "2026-12-31T23:59:59Z", nullable = false)]
    pub to: Option<DateTime<Utc>>,
}

/// Query parameters for `GET /v1/reviews/effectiveness`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ReviewsEffectivenessQuery {
    /// Optional `owner/name` repository filter. Omit to aggregate across all repositories.
    #[param(example = "octo/demo", nullable = false)]
    pub repo: Option<String>,
    /// Optional agent login filter (matches either reviewer or author on the reviewed PR/issue).
    #[param(example = "octo-agent-alejandro[bot]", nullable = false)]
    pub agent: Option<String>,
    /// Optional inclusive RFC 3339 lower bound on review submission timestamp.
    #[param(example = "2026-12-01T00:00:00Z", nullable = false)]
    pub from: Option<DateTime<Utc>>,
    /// Optional inclusive RFC 3339 upper bound on review submission timestamp.
    #[param(example = "2026-12-31T23:59:59Z", nullable = false)]
    pub to: Option<DateTime<Utc>>,
}

/// Query parameters for `GET /v1/baselines/commands`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct CommandBaselinesQuery {
    /// Optional `owner/name` repository filter. Omit to include all repositories.
    #[param(example = "octo/demo", nullable = false)]
    pub repo: Option<String>,
    /// Optional agent login filter (for example `octo-agent-alejandro[bot]`).
    #[param(example = "octo-agent-alejandro[bot]", nullable = false)]
    pub agent: Option<String>,
    /// Optional inclusive RFC 3339 lower bound timestamp.
    #[param(example = "2026-12-01T00:00:00Z", nullable = false)]
    pub from: Option<DateTime<Utc>>,
    /// Optional inclusive RFC 3339 upper bound timestamp.
    #[param(example = "2026-12-31T23:59:59Z", nullable = false)]
    pub to: Option<DateTime<Utc>>,
    /// Optional exact command fingerprint filter.
    #[param(example = "cmd:aaa111", nullable = false)]
    pub command_fingerprint: Option<String>,
    /// Optional exact host profile hash filter (for example `host:0123456789abcdef`).
    #[param(example = "host:0123456789abcdef", nullable = false)]
    pub host_profile_hash: Option<String>,
    /// Optional cache state filter (`cold`, `warm`, `unknown`).
    #[param(example = "warm", nullable = false)]
    pub cache_state: Option<String>,
    /// Optional branch context filter (`pr`, `main`).
    #[param(example = "pr", nullable = false)]
    pub branch_context: Option<String>,
    /// Maximum number of recent samples returned per baseline group (default 20).
    #[param(example = 20, nullable = false)]
    pub max_recent_samples: Option<usize>,
}

/// Query parameters for `GET /v1/baselines/ci`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct CiBaselinesQuery {
    /// Optional `owner/name` repository filter. Omit to include all repositories.
    #[param(example = "octo/demo", nullable = false)]
    pub repo: Option<String>,
    /// Optional agent login filter (for example `octo-agent-alejandro[bot]`).
    #[param(example = "octo-agent-alejandro[bot]", nullable = false)]
    pub agent: Option<String>,
    /// Optional inclusive RFC 3339 lower bound timestamp.
    #[param(example = "2026-12-01T00:00:00Z", nullable = false)]
    pub from: Option<DateTime<Utc>>,
    /// Optional inclusive RFC 3339 upper bound timestamp.
    #[param(example = "2026-12-31T23:59:59Z", nullable = false)]
    pub to: Option<DateTime<Utc>>,
    /// Optional exact CI check name filter.
    #[param(example = "rust-test", nullable = false)]
    pub check_name: Option<String>,
    /// Optional runner label filter (for example `ubuntu-latest`).
    #[param(example = "ubuntu-latest", nullable = false)]
    pub runner_label: Option<String>,
    /// Optional branch context filter (`pr`, `main`).
    #[param(example = "pr", nullable = false)]
    pub branch_context: Option<String>,
    /// Optional baseline source filter (`ci_check` by default, or `ci_run` for aggregate CI wait time).
    #[param(example = "ci_check", nullable = false)]
    pub source: Option<String>,
    /// Maximum number of recent samples returned per baseline group (default 20).
    #[param(example = 20, nullable = false)]
    pub max_recent_samples: Option<usize>,
}

/// Query parameters for `GET /v1/stream/events`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct StreamEventsQuery {
    /// Comma-separated dashboard topics (`fleet`, `lifecycle`, `events`; all three if omitted or empty), or `wakeups` alone.
    #[param(example = "fleet,lifecycle,events", nullable = false)]
    pub topics: Option<String>,
    /// Exactly one `owner/name` is required for `wakeups`. Optional for dashboard topics.
    #[param(example = "octo/demo", nullable = false)]
    pub repo: Option<String>,
    /// Optional dashboard agent login filter. Not allowed for `wakeups`.
    #[param(example = "octo-agent-alejandro[bot]", nullable = false)]
    pub agent: Option<String>,
}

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
    redactor: SecretRedactor,
    config: TelemetryServerConfig,
    warning_sink: impl Fn(serde_json::Value) + Send + Sync + 'static,
) -> Router {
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
        rejection_windows: Mutex::default(),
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
        .route("/events", post(ingest_events_handler))
        .route("/metrics", post(ingest_metrics_handler))
        .route("/ndjson", post(ingest_ndjson_handler))
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_ingest_auth,
        ));

    let read_routes = Router::new()
        .route("/fleet/agents", get(list_fleet_agents_handler))
        .route("/agents", get(list_agents_handler))
        .route("/agents/{agent}/activity", get(get_agent_activity_handler))
        .route("/issues", get(list_issues_handler))
        .route(
            "/issues/{issue_number}/timeline",
            get(get_issue_timeline_handler),
        )
        .route("/kpis/summary", get(get_kpis_summary_handler))
        .route("/kpis/throughput", get(get_kpis_throughput_handler))
        .route("/locks/health", get(get_locks_health_handler))
        .route(
            "/reviews/effectiveness",
            get(get_reviews_effectiveness_handler),
        )
        .route("/baselines/commands", get(get_command_baselines_handler))
        .route("/baselines/ci", get(get_ci_baselines_handler))
        .route("/stream/events", get(stream_events_handler))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_read_auth,
        ));

    let v1_routes = Router::new()
        .route("/health", get(health_handler))
        .nest("/ingest", ingest_routes)
        .merge(read_routes)
        .fallback(v1_not_found_handler);

    Router::new()
        .nest("/v1", v1_routes)
        .fallback(root_fallback_handler)
        .with_state(state)
}

async fn root_fallback_handler(State(state): State<ApiState>, request: Request) -> Response {
    let raw_path = request.uri().path();
    if is_v1_api_path(raw_path) {
        return v1_not_found_handler().await.into_response();
    }

    if !state.ui_enabled {
        return ui_disabled_not_found_response(request.method());
    }

    let Some(assets) = state.ui_assets.as_deref() else {
        return ui_disabled_not_found_response(request.method());
    };

    serve_ui_request(request.method(), raw_path, assets)
}

async fn require_ingest_auth(
    State(state): State<ApiState>,
    request: Request,
    next: Next,
) -> Response {
    let auth_header = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if !state.auth.verify_ingest_bearer(auth_header) {
        return unauthorized_response();
    }
    next.run(request).await
}

async fn require_read_auth(
    State(state): State<ApiState>,
    request: Request,
    next: Next,
) -> Response {
    let auth_header = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if !state.auth.verify_read_bearer(auth_header) {
        return unauthorized_response();
    }
    next.run(request).await
}

fn unauthorized_response() -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(ApiErrorResponse::new(
            "unauthorized",
            "missing or invalid bearer token",
        )),
    )
        .into_response();
    response
        .headers_mut()
        .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

async fn v1_not_found_handler() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(ApiErrorResponse::new(
            "not_found",
            "requested endpoint does not exist",
        )),
    )
}

fn store_error_response(redactor: &SecretRedactor, err: &TelemetryStoreError) -> Response {
    let status = match err {
        TelemetryStoreError::Validation(_) => StatusCode::BAD_REQUEST,
        TelemetryStoreError::Connection(_)
        | TelemetryStoreError::Migration(_)
        | TelemetryStoreError::Query(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let code = match err {
        TelemetryStoreError::Validation(_) => "validation_error",
        TelemetryStoreError::Connection(_)
        | TelemetryStoreError::Migration(_)
        | TelemetryStoreError::Query(_) => "storage_error",
    };
    let message = redactor.redact(&err.to_string());
    (status, Json(ApiErrorResponse::new(code, message))).into_response()
}

fn non_empty_trimmed(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

/// Custom query extractor returning JSON [`ApiErrorResponse`] (`invalid_query`) on rejection.
pub(crate) struct ApiQuery<T>(T);

impl<S, T> FromRequestParts<S> for ApiQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(value)) => Ok(Self(value)),
            Err(err) => Err((
                StatusCode::BAD_REQUEST,
                Json(ApiErrorResponse::new("invalid_query", err.body_text())),
            )
                .into_response()),
        }
    }
}

/// Custom path extractor returning JSON [`ApiErrorResponse`] (`invalid_path`) on rejection.
pub(crate) struct ApiPath<T>(T);

impl<S, T> FromRequestParts<S> for ApiPath<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Path::<T>::from_request_parts(parts, state).await {
            Ok(Path(value)) => Ok(Self(value)),
            Err(err) => Err((
                StatusCode::BAD_REQUEST,
                Json(ApiErrorResponse::new("invalid_path", err.body_text())),
            )
                .into_response()),
        }
    }
}

/// Custom JSON body extractor preserving Axum's 4xx status codes (`400`, `413`, `415`, `422`)
/// while returning JSON [`ApiErrorResponse`] (`invalid_body`).
pub(crate) struct ApiJson<T>(T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(err) => Err((
                err.status(),
                Json(ApiErrorResponse::new("invalid_body", err.body_text())),
            )
                .into_response()),
        }
    }
}

/// Custom UTF-8 text body extractor preserving Axum's 4xx status codes (`400`, `413`)
/// while returning JSON [`ApiErrorResponse`] (`invalid_body`).
pub(crate) struct ApiText(String);

impl<S> FromRequest<S> for ApiText
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match String::from_request(req, state).await {
            Ok(value) => Ok(Self(value)),
            Err(err) => Err((
                err.status(),
                Json(ApiErrorResponse::new("invalid_body", err.body_text())),
            )
                .into_response()),
        }
    }
}

/// Service health, active storage backend, schema version, and per-repo reconciler sync status.
#[utoipa::path(
    get,
    path = "/v1/health",
    tag = "health",
    responses(
        (status = 200, description = "Service is healthy", body = HealthResponse),
        (status = 500, description = "Storage health check failed", body = ApiErrorResponse)
    )
)]
pub(crate) async fn health_handler(State(state): State<ApiState>) -> Response {
    match state.store.schema_version().await {
        Ok(schema_version) => (
            StatusCode::OK,
            Json(HealthResponse {
                status: "ok".to_string(),
                storage_backend: state.store.backend_name().to_string(),
                schema_version,
                repo_sync: state.repo_sync.repo_sync_statuses(),
            }),
        )
            .into_response(),
        Err(err) => store_error_response(&state.redactor, &err),
    }
}

fn deserialize_raw_batch_envelope<'de, D>(
    deserializer: D,
    field_name: &'static str,
) -> Result<Vec<Box<RawValue>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct EnvelopeVisitor(&'static str);

    impl<'de> Visitor<'de> for EnvelopeVisitor {
        type Value = Vec<Box<RawValue>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                formatter,
                "a JSON object containing a required `{}` array",
                self.0
            )
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut items: Option<Vec<Box<RawValue>>> = None;
            while let Some(key) = map.next_key::<String>()? {
                if key == self.0 {
                    if items.is_some() {
                        return Err(de::Error::duplicate_field(self.0));
                    }
                    items = Some(map.next_value()?);
                } else {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
            items.ok_or_else(|| de::Error::missing_field(self.0))
        }
    }

    deserializer.deserialize_map(EnvelopeVisitor(field_name))
}

/// Outer JSON envelope for `POST /v1/ingest/events` so per-item deserialization failures
/// are isolated and counted in [`IngestResponse::rejected`] instead of failing the batch.
#[derive(Debug)]
pub(crate) struct RawIngestEventsRequest {
    events: Vec<Box<RawValue>>,
}

impl<'de> Deserialize<'de> for RawIngestEventsRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Self {
            events: deserialize_raw_batch_envelope(deserializer, "events")?,
        })
    }
}

/// Outer JSON envelope for `POST /v1/ingest/metrics` so per-item deserialization failures
/// are isolated and counted in [`IngestResponse::rejected`] instead of failing the batch.
#[derive(Debug)]
pub(crate) struct RawIngestMetricsRequest {
    metrics: Vec<Box<RawValue>>,
}

impl<'de> Deserialize<'de> for RawIngestMetricsRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Self {
            metrics: deserialize_raw_batch_envelope(deserializer, "metrics")?,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum IngestEndpoint {
    Events,
    Metrics,
    Ndjson,
}

#[derive(Default)]
struct RejectionWindow {
    last_warning: Option<Instant>,
    pending: RejectionCounts,
}

impl RejectionWindow {
    fn record(&mut self, now: Instant, counts: RejectionCounts) -> Option<RejectionCounts> {
        if counts.is_empty() {
            return None;
        }
        self.pending.merge(counts);
        if self
            .last_warning
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(60))
        {
            return None;
        }
        self.last_warning = Some(now);
        Some(std::mem::take(&mut self.pending))
    }
}

impl ApiStateInner {
    fn ingest_response(
        &self,
        endpoint: IngestEndpoint,
        counts: RejectionCounts,
        result: Result<IngestResponse, TelemetryStoreError>,
    ) -> Response {
        if !counts.is_empty() {
            let summary = self
                .rejection_windows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(endpoint)
                .or_default()
                .record(Instant::now(), counts);
            if let Some(reasons) = summary {
                (self.warning_sink)(serde_json::json!({
                    "level": "warn",
                    "event": "telemetry.ingest_rejected",
                    "endpoint": endpoint,
                    "reasons": reasons,
                }));
            }
        }
        match result {
            Ok(res) => (StatusCode::OK, Json(res)).into_response(),
            Err(err) => store_error_response(&self.redactor, &err),
        }
    }
}

fn deserialize_batch_items<T: DeserializeOwned>(
    items: Vec<Box<RawValue>>,
) -> (Vec<T>, RejectionCounts) {
    let mut parsed = Vec::with_capacity(items.len());
    let mut rejected = RejectionCounts::default();
    for item in items {
        match serde_json::from_str::<T>(item.get()) {
            Ok(record) => parsed.push(record),
            Err(_) => rejected.add(RejectionReason::Deserialization, 1),
        }
    }
    (parsed, rejected)
}

/// Ingests a batch of structured Fabrica runner log events idempotently by `event_id`.
#[utoipa::path(
    post,
    path = "/v1/ingest/events",
    tag = "ingestion",
    security(("bearer_auth" = [])),
    request_body = IngestEventsRequest,
    responses(
        (status = 200, description = "Batch processed", body = IngestResponse),
        (status = 400, description = "Malformed JSON body", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 413, description = "Request body exceeds maximum size", body = ApiErrorResponse),
        (status = 415, description = "Unsupported Content-Type; expected application/json", body = ApiErrorResponse),
        (status = 422, description = "Invalid JSON payload schema", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn ingest_events_handler(
    State(state): State<ApiState>,
    ApiJson(payload): ApiJson<RawIngestEventsRequest>,
) -> Response {
    let (events, mut rejected) = deserialize_batch_items(payload.events);
    let result = state
        .ingestion
        .ingest_events_counted(IngestEventsRequest { events }, &mut rejected)
        .await;
    state.ingest_response(IngestEndpoint::Events, rejected, result)
}

/// Ingests a batch of Fabrica metric samples idempotently by `event_id`.
#[utoipa::path(
    post,
    path = "/v1/ingest/metrics",
    tag = "ingestion",
    security(("bearer_auth" = [])),
    request_body = IngestMetricsRequest,
    responses(
        (status = 200, description = "Batch processed", body = IngestResponse),
        (status = 400, description = "Malformed JSON body", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 413, description = "Request body exceeds maximum size", body = ApiErrorResponse),
        (status = 415, description = "Unsupported Content-Type; expected application/json", body = ApiErrorResponse),
        (status = 422, description = "Invalid JSON payload schema", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn ingest_metrics_handler(
    State(state): State<ApiState>,
    ApiJson(payload): ApiJson<RawIngestMetricsRequest>,
) -> Response {
    let (metrics, mut rejected) = deserialize_batch_items(payload.metrics);
    let result = state
        .ingestion
        .ingest_metrics_counted(IngestMetricsRequest { metrics }, &mut rejected)
        .await;
    state.ingest_response(IngestEndpoint::Metrics, rejected, result)
}

/// Ingests newline-delimited JSON (`stderr` NDJSON) runner events idempotently by `event_id`.
#[utoipa::path(
    post,
    path = "/v1/ingest/ndjson",
    tag = "ingestion",
    security(("bearer_auth" = [])),
    request_body(content = String, content_type = "application/x-ndjson"),
    responses(
        (status = 200, description = "NDJSON stream processed", body = IngestResponse),
        (status = 400, description = "Invalid UTF-8 request body", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 413, description = "Request body exceeds maximum size", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn ingest_ndjson_handler(
    State(state): State<ApiState>,
    ApiText(body): ApiText,
) -> Response {
    let mut rejected = RejectionCounts::default();
    let result = state
        .ingestion
        .ingest_ndjson_counted(&body, &mut rejected)
        .await;
    state.ingest_response(IngestEndpoint::Ndjson, rejected, result)
}

/// Lists live agent fleet liveness snapshots across one or all repositories.
#[utoipa::path(
    get,
    path = "/v1/fleet/agents",
    tag = "fleet",
    security(("bearer_auth" = [])),
    params(FleetAgentsQuery),
    responses(
        (status = 200, description = "Live fleet snapshots", body = FleetAgentsResponse),
        (status = 400, description = "Invalid query parameters", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn list_fleet_agents_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<FleetAgentsQuery>,
) -> Response {
    let repo = non_empty_trimmed(query.repo.as_deref());
    let agent = non_empty_trimmed(query.agent.as_deref());
    match state.fleet.list_fleet_agents(repo, agent, Utc::now()).await {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(err) => store_error_response(&state.redactor, &err),
    }
}

fn validate_time_range(
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
) -> Result<(), Response> {
    if let (Some(start), Some(end)) = (from, to)
        && start > end
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ApiErrorResponse::new(
                "invalid_query",
                "`from` timestamp must be less than or equal to `to`",
            )),
        )
            .into_response());
    }
    Ok(())
}

/// Lists the cross-repo or single-repo agent roster grouped by unique agent identity.
#[utoipa::path(
    get,
    path = "/v1/agents",
    tag = "agents",
    security(("bearer_auth" = [])),
    params(AgentsQuery),
    responses(
        (status = 200, description = "Agent roster grouped by unique agent identity", body = AgentsSummaryResponse),
        (status = 400, description = "Invalid query parameters", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn list_agents_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<AgentsQuery>,
) -> Response {
    if let Err(resp) = validate_time_range(query.from, query.to) {
        return resp;
    }
    let range = TimeRangeQuery {
        repo: non_empty_trimmed(query.repo.as_deref()).map(ToString::to_string),
        agent: None,
        from: query.from,
        to: query.to,
    };
    match state.agents.list_agents(&range, Utc::now()).await {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(err) => store_error_response(&state.redactor, &err),
    }
}

/// Returns per-agent cross-repo (or single-repo) fleet liveness, per-repo and aggregate metrics,
/// participated issues, and cursor-paginated recent runner events.
#[utoipa::path(
    get,
    path = "/v1/agents/{agent}/activity",
    tag = "agents",
    security(("bearer_auth" = [])),
    params(
        ("agent" = String, Path, description = "RFC 3986 percent-encoded agent login (for example `octo-agent-alejandro%5Bbot%5D`)", example = "octo-agent-alejandro[bot]"),
        AgentActivityQuery
    ),
    responses(
        (status = 200, description = "Per-agent cross-repo activity drill-down", body = AgentActivityResponse),
        (status = 400, description = "Invalid path or query parameters", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn get_agent_activity_handler(
    State(state): State<ApiState>,
    ApiPath(agent): ApiPath<String>,
    ApiQuery(query): ApiQuery<AgentActivityQuery>,
) -> Response {
    if let Err(resp) = validate_time_range(query.from, query.to) {
        return resp;
    }
    let range = TimeRangeQuery {
        repo: non_empty_trimmed(query.repo.as_deref()).map(ToString::to_string),
        agent: None,
        from: query.from,
        to: query.to,
    };
    let pagination = PaginationQuery {
        limit: query.limit,
        cursor: non_empty_trimmed(query.cursor.as_deref()).map(ToString::to_string),
    };
    match state
        .agents
        .get_agent_activity(&agent, &range, &pagination, Utc::now())
        .await
    {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(err) => store_error_response(&state.redactor, &err),
    }
}

/// Streams dashboard events with bounded replay or private, live-only GitHub wakeups.
///
/// `topics=wakeups` requires an explicitly configured read bearer even on loopback.
/// The repository filter is not access control. `github.wakeup` carries a `GitHubWakeup`
/// without an SSE id; `Last-Event-ID` is ignored for this topic.
#[utoipa::path(
    get,
    path = "/v1/stream/events",
    tag = "stream",
    security(("bearer_auth" = [])),
    params(
        StreamEventsQuery,
        ("Last-Event-ID" = Option<i64>, Header, description = "Last received telemetry sequence for bounded dashboard replay; ignored for wakeups")
    ),
    responses(
        (status = 200, description = "Server-Sent Events: fleet.updated, lifecycle.updated and telemetry.event, or github.wakeup alone. Both streams emit stream.heartbeat and stream.resync_required.", content_type = "text/event-stream", body = String),
        (status = 400, description = "Invalid stream query parameters", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse)
    )
)]
pub(crate) async fn stream_events_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<StreamEventsQuery>,
) -> Response {
    let topics = match StreamTopics::parse(query.topics.as_deref()) {
        Ok(topics) => topics,
        Err(message) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiErrorResponse::new("invalid_query", message)),
            )
                .into_response();
        }
    };

    let stream = if topics.wakeups {
        // The read middleware already checked the bearer; neither anonymous reads nor
        // the dashboard's implicit ingest-token fallback authorize private hints.
        if !state.auth.read_token_configured {
            return unauthorized_response();
        }
        let Some(repo) = query
            .repo
            .filter(|repo| query.agent.is_none() && validate_repo_slug(repo).is_ok())
        else {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiErrorResponse::new(
                    "invalid_query",
                    "wakeups require exactly one owner/name repository and no agent filter",
                )),
            )
                .into_response();
        };
        state.event_hub.spawn_wakeup_stream(
            repo,
            state.stream_heartbeat_interval,
            state.shutdown.clone(),
        )
    } else {
        let filter = StreamFilter {
            topics,
            repo: non_empty_trimmed(query.repo.as_deref()).map(ToString::to_string),
            agent: non_empty_trimmed(query.agent.as_deref()).map(ToString::to_string),
        };
        let last_event_id = parse_last_event_id(
            headers
                .get("last-event-id")
                .and_then(|value| value.to_str().ok()),
        );
        spawn_sse_stream(
            Arc::clone(&state.store),
            &state.event_hub,
            filter,
            last_event_id,
            state.stream_replay_window,
            state.stream_heartbeat_interval,
            state.shutdown.clone(),
        )
    };

    let mut response = Sse::new(stream).into_response();
    response.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    response
}

/// Lists tracked issue lifecycles across one or all repositories with optional status,
/// escalation, agent/role, time-range, and cursor pagination filters.
#[utoipa::path(
    get,
    path = "/v1/issues",
    tag = "issues",
    security(("bearer_auth" = [])),
    params(ListIssuesQuery),
    responses(
        (status = 200, description = "Paginated list of tracked issue lifecycles", body = IssuesListResponse),
        (status = 400, description = "Invalid query parameters or pagination cursor", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn list_issues_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<ListIssuesQuery>,
) -> Response {
    let statuses = match query.status.as_deref() {
        Some(raw) => match parse_issue_lifecycle_statuses(raw) {
            Ok(statuses) => statuses,
            Err(err) => {
                let message = match err {
                    TelemetryStoreError::Validation(msg) => msg,
                    other => other.to_string(),
                };
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ApiErrorResponse::new(
                        "invalid_query",
                        state.redactor.redact(&message),
                    )),
                )
                    .into_response();
            }
        },
        None => Vec::new(),
    };
    let issues_query = IssuesQuery {
        range: TimeRangeQuery {
            repo: non_empty_trimmed(query.repo.as_deref()).map(ToString::to_string),
            agent: non_empty_trimmed(query.agent.as_deref()).map(ToString::to_string),
            from: query.from,
            to: query.to,
        },
        statuses,
        role: query.role,
    };
    let pagination = PaginationQuery {
        limit: query.limit,
        cursor: non_empty_trimmed(query.cursor.as_deref()).map(ToString::to_string),
    };

    match state
        .issues
        .list_issues_with_escalation(&issues_query, &pagination, query.escalation)
        .await
    {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(err) => store_error_response(&state.redactor, &err),
    }
}

/// Returns the unified chronological runner + GitHub timeline, computed wall-clock phase spans,
/// and per-stage breakdown for a single repository-scoped issue.
#[utoipa::path(
    get,
    path = "/v1/issues/{issue_number}/timeline",
    tag = "issues",
    security(("bearer_auth" = [])),
    params(
        ("issue_number" = u64, Path, description = "GitHub issue number within the specified repository"),
        IssueTimelineQuery
    ),
    responses(
        (status = 200, description = "Unified issue timeline", body = IssueTimelineResponse),
        (status = 400, description = "Missing/blank `repo` query parameter or invalid issue number", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 404, description = "Issue not found", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn get_issue_timeline_handler(
    State(state): State<ApiState>,
    ApiPath(issue_number): ApiPath<u64>,
    ApiQuery(query): ApiQuery<IssueTimelineQuery>,
) -> Response {
    let Some(repo) = non_empty_trimmed(query.repo.as_deref()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiErrorResponse::new(
                "invalid_query",
                "`repo` query parameter is required and must not be blank",
            )),
        )
            .into_response();
    };

    match state
        .issues
        .get_issue_timeline(repo, issue_number, Utc::now())
        .await
    {
        Ok(Some(res)) => (StatusCode::OK, Json(res)).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(ApiErrorResponse::new(
                "not_found",
                format!("issue {repo}#{issue_number} not found"),
            )),
        )
            .into_response(),
        Err(err) => store_error_response(&state.redactor, &err),
    }
}

/// Returns engineering system KPIs across one or all repositories, optionally sliced by agent.
///
/// Includes throughput, lead and cycle times, phase breakdown, escalations, AI spend,
/// active CONWIP and backlog anomalies. For the non-additive Copilot and local check
/// distributions, the window selects tracked merges, not individual execution events.
#[utoipa::path(
    get,
    path = "/v1/kpis/summary",
    tag = "kpis",
    security(("bearer_auth" = [])),
    params(KpisSummaryQuery),
    responses(
        (status = 200, description = "Engineering system KPI summary", body = KpisSummaryResponse),
        (status = 400, description = "Invalid query parameters", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn get_kpis_summary_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<KpisSummaryQuery>,
) -> Response {
    if let Err(resp) = validate_time_range(query.from, query.to) {
        return resp;
    }

    let range = TimeRangeQuery {
        repo: non_empty_trimmed(query.repo.as_deref()).map(ToString::to_string),
        agent: non_empty_trimmed(query.agent.as_deref()).map(ToString::to_string),
        from: query.from,
        to: query.to,
    };
    match state.kpis.get_kpis_summary(&range, Utc::now()).await {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(err) => store_error_response(&state.redactor, &err),
    }
}

/// Returns UTC time-bucketed merge throughput (`hour`, `day`, or `week`) split into
/// autonomous vs. human-merged PRs, with contiguous zero-filling, `is_partial` boundary
/// flags, and exact elapsed-window rates across one or all repositories (ADR 0018 §3.2).
#[utoipa::path(
    get,
    path = "/v1/kpis/throughput",
    tag = "kpis",
    security(("bearer_auth" = [])),
    params(KpisThroughputQuery),
    responses(
        (status = 200, description = "UTC time-bucketed merge throughput series", body = ThroughputSeriesResponse),
        (status = 400, description = "Invalid query parameters, `from > to`, or bucket count exceeds 366", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn get_kpis_throughput_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<KpisThroughputQuery>,
) -> Response {
    if let Err(resp) = validate_time_range(query.from, query.to) {
        return resp;
    }

    let throughput_query = ThroughputQuery {
        repo: non_empty_trimmed(query.repo.as_deref()).map(ToString::to_string),
        agent: non_empty_trimmed(query.agent.as_deref()).map(ToString::to_string),
        workflow: query.workflow,
        from: query.from,
        to: query.to,
        bucket: query.bucket,
    };
    match state
        .kpis
        .get_kpis_throughput(&throughput_query, Utc::now())
        .await
    {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(err) => store_error_response(&state.redactor, &err),
    }
}

/// Returns Backlog lock health metrics (acquisitions, contention rate, stale lock deletions,
/// exhaustion count, conflict retries, and wait/hold duration distributions) across one or
/// all repositories.
#[utoipa::path(
    get,
    path = "/v1/locks/health",
    tag = "locks",
    security(("bearer_auth" = [])),
    params(LocksHealthQuery),
    responses(
        (status = 200, description = "Backlog lock health summary", body = LocksHealthResponse),
        (status = 400, description = "Invalid query parameters", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn get_locks_health_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<LocksHealthQuery>,
) -> Response {
    if let Err(resp) = validate_time_range(query.from, query.to) {
        return resp;
    }

    let range = TimeRangeQuery {
        repo: non_empty_trimmed(query.repo.as_deref()).map(ToString::to_string),
        agent: None,
        from: query.from,
        to: query.to,
    };
    match state.locks.get_locks_health(&range).await {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(err) => store_error_response(&state.redactor, &err),
    }
}

/// Returns peer review effectiveness metrics grouped by `(author_model, reviewer_model)`
/// across one or all repositories, optionally sliced by `agent` and `[from, to]`.
#[utoipa::path(
    get,
    path = "/v1/reviews/effectiveness",
    tag = "reviews",
    security(("bearer_auth" = [])),
    params(ReviewsEffectivenessQuery),
    responses(
        (status = 200, description = "Peer review effectiveness metrics grouped by (author_model, reviewer_model)", body = ReviewsEffectivenessResponse),
        (status = 400, description = "Invalid query parameters", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn get_reviews_effectiveness_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<ReviewsEffectivenessQuery>,
) -> Response {
    if let Err(resp) = validate_time_range(query.from, query.to) {
        return resp;
    }

    let range = TimeRangeQuery {
        repo: non_empty_trimmed(query.repo.as_deref()).map(ToString::to_string),
        agent: non_empty_trimmed(query.agent.as_deref()).map(ToString::to_string),
        from: query.from,
        to: query.to,
    };

    match state.reviews.get_reviews_effectiveness(&range).await {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(err) => store_error_response(&state.redactor, &err),
    }
}

/// Returns rolling pre/post-merge command execution baselines grouped by
/// `(repo, command_fingerprint, cache_state, host_profile_hash, branch_context)`.
#[utoipa::path(
    get,
    path = "/v1/baselines/commands",
    tag = "baselines",
    security(("bearer_auth" = [])),
    params(CommandBaselinesQuery),
    responses(
        (status = 200, description = "Rolling command execution duration baselines", body = CommandBaselinesResponse),
        (status = 400, description = "Invalid query parameters", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn get_command_baselines_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<CommandBaselinesQuery>,
) -> Response {
    if let Err(resp) = validate_time_range(query.from, query.to) {
        return resp;
    }

    let range = TimeRangeQuery {
        repo: non_empty_trimmed(query.repo.as_deref()).map(ToString::to_string),
        agent: non_empty_trimmed(query.agent.as_deref()).map(ToString::to_string),
        from: query.from,
        to: query.to,
    };
    let filter = CommandBaselineFilter {
        command_fingerprint: non_empty_trimmed(query.command_fingerprint.as_deref())
            .map(ToString::to_string),
        host_profile_hash: non_empty_trimmed(query.host_profile_hash.as_deref())
            .map(ToString::to_string),
        cache_state: non_empty_trimmed(query.cache_state.as_deref()).map(ToString::to_string),
        branch_context: non_empty_trimmed(query.branch_context.as_deref()).map(ToString::to_string),
    };
    let max_recent_samples = query
        .max_recent_samples
        .unwrap_or(DEFAULT_MAX_RECENT_SAMPLES);

    match state
        .baselines
        .query_command_baselines(&range, &filter, max_recent_samples)
        .await
    {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(err) => store_error_response(&state.redactor, &err),
    }
}

/// Returns rolling pre/post-merge CI check (or aggregate CI run wait) execution baselines
/// grouped by `(repo, check_name, runner_label, branch_context)`.
#[utoipa::path(
    get,
    path = "/v1/baselines/ci",
    tag = "baselines",
    security(("bearer_auth" = [])),
    params(CiBaselinesQuery),
    responses(
        (status = 200, description = "Rolling CI execution duration baselines", body = CiBaselinesResponse),
        (status = 400, description = "Invalid query parameters", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn get_ci_baselines_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<CiBaselinesQuery>,
) -> Response {
    if let Err(resp) = validate_time_range(query.from, query.to) {
        return resp;
    }

    let range = TimeRangeQuery {
        repo: non_empty_trimmed(query.repo.as_deref()).map(ToString::to_string),
        agent: non_empty_trimmed(query.agent.as_deref()).map(ToString::to_string),
        from: query.from,
        to: query.to,
    };
    let filter = CiBaselineFilter {
        check_name: non_empty_trimmed(query.check_name.as_deref()).map(ToString::to_string),
        runner_label: non_empty_trimmed(query.runner_label.as_deref()).map(ToString::to_string),
        branch_context: non_empty_trimmed(query.branch_context.as_deref()).map(ToString::to_string),
        source: non_empty_trimmed(query.source.as_deref()).map(ToString::to_string),
    };
    let max_recent_samples = query
        .max_recent_samples
        .unwrap_or(DEFAULT_MAX_RECENT_SAMPLES);

    match state
        .baselines
        .query_ci_baselines(&range, &filter, max_recent_samples)
        .await
    {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(err) => store_error_response(&state.redactor, &err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
    use axum::body::{Body, to_bytes};
    use axum::http::{Method, header};
    use chrono::Duration as ChronoDuration;
    use fabrica_core::stage::Stage;
    use fabrica_core::telemetry::RunnerState;
    use std::net::{IpAddr, Ipv4Addr};
    use tower::ServiceExt;

    fn loopback_addr() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080)
    }

    fn non_loopback_addr() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8080)
    }

    #[test]
    fn auth_policy_enforces_adr0007_and_adr0008_rules() {
        // 1. Loopback default with no tokens -> allowed, both unauthenticated
        let policy = TelemetryAuthConfig::default()
            .resolve(loopback_addr())
            .expect("loopback default should succeed");
        assert!(!policy.ingest_token_required());
        assert!(!policy.read_token_required());

        // 2. Non-loopback without tokens and without --allow-insecure-no-auth -> refused
        let err = TelemetryAuthConfig::default()
            .resolve(non_loopback_addr())
            .expect_err("non-loopback without tokens must fail");
        assert!(matches!(
            err,
            TelemetryApiError::InsecureNonLoopbackBind { .. }
        ));

        // 3. Non-loopback with read token only (no ingest token) -> refused
        let err = TelemetryAuthConfig {
            ingest_token: None,
            read_token: Some(SecretString::new("read-secret")),
            allow_insecure_no_auth: false,
        }
        .resolve(non_loopback_addr())
        .expect_err("non-loopback without ingest token must fail");
        assert!(matches!(
            err,
            TelemetryApiError::InsecureNonLoopbackBind { .. }
        ));

        // 4. Non-loopback with ingest token only -> read falls back to ingest token
        let policy = TelemetryAuthConfig {
            ingest_token: Some(SecretString::new("ingest-secret")),
            read_token: None,
            allow_insecure_no_auth: false,
        }
        .resolve(non_loopback_addr())
        .expect("non-loopback with ingest token should succeed");
        assert!(policy.verify_ingest_bearer(Some("Bearer ingest-secret")));
        assert!(policy.verify_read_bearer(Some("Bearer ingest-secret")));
        assert!(!policy.verify_read_bearer(None));

        // 5. ADR 0008 amendment: --allow-insecure-no-auth + ingest token + unset read token ->
        //    read is unauthenticated while ingest still requires ingest_token
        let policy = TelemetryAuthConfig {
            ingest_token: Some(SecretString::new("ingest-secret")),
            read_token: None,
            allow_insecure_no_auth: true,
        }
        .resolve(non_loopback_addr())
        .expect("allow-insecure-no-auth should succeed");
        assert!(policy.ingest_token_required());
        assert!(!policy.read_token_required());
        assert!(!policy.verify_ingest_bearer(None));
        assert!(policy.verify_ingest_bearer(Some("Bearer ingest-secret")));
        assert!(policy.verify_read_bearer(None));
    }

    #[tokio::test]
    async fn router_handles_health_ingest_fleet_auth_and_404() {
        let store: Arc<dyn TelemetryStore> = Arc::new(InMemoryTelemetryStore::new());
        let auth = TelemetryAuthConfig {
            ingest_token: Some(SecretString::new("ingest-tok")),
            read_token: Some(SecretString::new("read-tok")),
            allow_insecure_no_auth: false,
        }
        .resolve(non_loopback_addr())
        .expect("valid auth");

        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                auth,
                ui_enabled: true,
                ..TelemetryServerConfig::default()
            },
        );

        // 1. GET /v1/health is unauthenticated
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let health: HealthResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(health.status, "ok");
        assert_eq!(health.storage_backend, "in-memory");

        // 2. Unauthorized ingest returns 401
        let now = Utc::now();
        let hb = sample_heartbeat_event(
            "hb-1",
            "octo/demo",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now - ChronoDuration::seconds(10)),
            30,
            now,
        );
        let ingest_body = serde_json::to_vec(&IngestEventsRequest { events: vec![hb] }).unwrap();

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .body(Body::from(ingest_body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // 3. Authorized ingest succeeds
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer ingest-tok")
                    .body(Body::from(ingest_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let ingest_res: IngestResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(ingest_res.accepted, 1);

        // 4. Read route rejects ingest token when distinct read token is configured
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/fleet/agents")
                    .header("authorization", "Bearer ingest-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // 5. Read route succeeds with read token
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/fleet/agents?repo=octo/demo")
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let fleet: FleetAgentsResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(fleet.agents.len(), 1);
        assert_eq!(fleet.agents[0].agent, "agent-a[bot]");

        // 6. Unknown /v1/* route returns JSON 404
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/does-not-exist")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let err_json: ApiErrorResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(err_json.error, "not_found");

        // 7. GET /v1/agents requires read token and returns roster
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/agents")
                    .header("authorization", "Bearer ingest-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/agents")
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let roster: AgentsSummaryResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(roster.agents.len(), 1);
        assert_eq!(roster.agents[0].agent, "agent-a[bot]");

        // 8. GET /v1/agents/{agent}/activity decodes RFC 3986 percent-encoded [bot] segment
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/agents/agent-a%5Bbot%5D/activity")
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let activity: AgentActivityResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(activity.agent, "agent-a[bot]");
        assert_eq!(activity.fleet_states.len(), 1);

        // 9. Inverted time range returns 400 invalid_query
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/agents?from=2026-12-12T12:00:00Z&to=2026-12-11T12:00:00Z")
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let err_json: ApiErrorResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(err_json.error, "invalid_query");
    }

    #[tokio::test]
    async fn agents_routes_return_json_error_on_malformed_query_and_path_params() {
        let store: Arc<dyn TelemetryStore> = Arc::new(InMemoryTelemetryStore::new());
        let policy = TelemetryAuthConfig {
            ingest_token: Some(SecretString::new("ingest-tok")),
            read_token: Some(SecretString::new("read-tok")),
            allow_insecure_no_auth: false,
        }
        .resolve(loopback_addr())
        .unwrap();

        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::default(),
            TelemetryServerConfig {
                auth: policy,
                ..Default::default()
            },
        );

        let cases = [
            ("/v1/agents?from=not-a-timestamp", "invalid_query"),
            ("/v1/agents?to=not-a-timestamp", "invalid_query"),
            ("/v1/agents/agent-a/activity?limit=abc", "invalid_query"),
            (
                "/v1/agents/agent-a/activity?from=not-a-timestamp",
                "invalid_query",
            ),
            (
                "/v1/agents/agent-a/activity?to=not-a-timestamp",
                "invalid_query",
            ),
            ("/v1/agents/%FF/activity", "invalid_path"),
            ("/v1/agents/%FF/activity?limit=abc", "invalid_path"),
        ];

        for (uri, expected_error) in cases {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer read-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 Bad Request for {uri}"
            );
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            assert!(
                content_type.starts_with("application/json"),
                "expected application/json Content-Type for {uri}, got {content_type:?}"
            );

            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let err: ApiErrorResponse = serde_json::from_slice(&body).unwrap_or_else(|parse_err| {
                panic!("expected JSON ApiErrorResponse for {uri}: {parse_err}")
            });
            assert_eq!(err.error, expected_error, "unexpected error code for {uri}");
            assert!(
                !err.message.trim().is_empty(),
                "expected non-empty error message for {uri}"
            );
        }
    }

    #[tokio::test]
    async fn issues_and_timeline_routes_enforce_auth_validation_and_404() {
        use fabrica_core::telemetry_api::{IssueLifecycleStatus, IssueLifecycleSummary};

        let store = Arc::new(InMemoryTelemetryStore::new());
        let now = Utc::now();
        let make_summary =
            |issue_number: u64, status: IssueLifecycleStatus, updated_at: DateTime<Utc>| {
                IssueLifecycleSummary {
                    repo: "octo/demo".to_string(),
                    issue_number,
                    issue_trace_id: format!("trace-demo-{issue_number}"),
                    status,
                    owner_agent: Some("agent-a[bot]".to_string()),
                    pr_number: Some(issue_number + 10),
                    issue_created_at: Some(now - ChronoDuration::minutes(30)),
                    triage_completed_at: None,
                    first_claimed_at: Some(now - ChronoDuration::minutes(20)),
                    pr_opened_at: None,
                    handoff_at: None,
                    merged_at: None,
                    closed_at: None,
                    merged_by: None,
                    lead_time_ms: None,
                    cycle_time_ms: None,
                    pre_claim_triage_wait_ms: 0,
                    pre_claim_backlog_wait_ms: 600_000,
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
                    updated_at,
                }
            };
        for lc in [
            make_summary(
                7,
                IssueLifecycleStatus::InProgress,
                now - ChronoDuration::seconds(20),
            ),
            make_summary(
                8,
                IssueLifecycleStatus::AwaitingReview,
                now - ChronoDuration::seconds(10),
            ),
            make_summary(9, IssueLifecycleStatus::Escalated, now),
        ] {
            store.upsert_issue_lifecycle(&lc).await.unwrap();
        }

        let policy = TelemetryAuthConfig {
            ingest_token: Some(SecretString::new("ingest-tok")),
            read_token: Some(SecretString::new("read-tok")),
            allow_insecure_no_auth: false,
        }
        .resolve(loopback_addr())
        .unwrap();

        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::default(),
            TelemetryServerConfig {
                auth: policy,
                ..Default::default()
            },
        );

        // Unauthorized without read token
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/issues")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Valid single-status /v1/issues with read token
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/issues?repo=octo/demo&status=in_progress")
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let list: IssuesListResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(list.issues.len(), 1);
        assert_eq!(list.issues[0].issue_number, 7);

        // Multi-status and duplicate-token /v1/issues queries
        for uri in [
            "/v1/issues?repo=octo/demo&status=in_progress,awaiting_review",
            "/v1/issues?repo=octo/demo&status=in_progress,awaiting_review,in_progress",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer read-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "expected 200 for {uri}");
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let list: IssuesListResponse = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                list.issues
                    .iter()
                    .map(|i| i.issue_number)
                    .collect::<Vec<_>>(),
                vec![8, 7],
                "unexpected issues for {uri}"
            );
        }

        // Invalid or empty status query tokens return structured 400 JSON
        for uri in [
            "/v1/issues?status=not_a_status",
            "/v1/issues?status=",
            "/v1/issues?status=%20%20",
            "/v1/issues?status=in_progress,",
            "/v1/issues?status=,escalated",
            "/v1/issues?status=in_progress,,awaiting_review",
            "/v1/issues?status=in_progress,not_a_status",
            "/v1/issues?status=in_progress&status=escalated",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer read-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for {uri}"
            );
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let err: ApiErrorResponse = serde_json::from_slice(&body).unwrap();
            assert_eq!(err.error, "invalid_query", "unexpected error for {uri}");
        }

        // Timeline missing repo -> 400
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/issues/7/timeline")
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Timeline blank repo -> 400
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/issues/7/timeline?repo=%20%20")
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Timeline unknown issue -> 404
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/issues/999/timeline?repo=octo/demo")
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Timeline found -> 200
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/issues/7/timeline?repo=octo/demo")
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let timeline: IssueTimelineResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(timeline.summary.issue_number, 7);
    }

    #[tokio::test]
    async fn kpis_and_locks_routes_enforce_auth_and_validation() {
        let store: Arc<dyn TelemetryStore> = Arc::new(InMemoryTelemetryStore::new());
        let policy = TelemetryAuthConfig {
            ingest_token: Some(SecretString::new("ingest-tok")),
            read_token: Some(SecretString::new("read-tok")),
            allow_insecure_no_auth: false,
        }
        .resolve(loopback_addr())
        .unwrap();

        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::default(),
            TelemetryServerConfig {
                auth: policy,
                ..Default::default()
            },
        );

        // Unauthorized without token or with ingest token
        for uri in ["/v1/kpis/summary", "/v1/locks/health"] {
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer ingest-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        // Inverted time range -> 400 invalid_query
        for uri in [
            "/v1/kpis/summary?from=2026-12-13T00:00:00Z&to=2026-12-12T00:00:00Z",
            "/v1/locks/health?from=2026-12-13T00:00:00Z&to=2026-12-12T00:00:00Z",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer read-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let err: ApiErrorResponse = serde_json::from_slice(&body).unwrap();
            assert_eq!(err.error, "invalid_query");
        }

        // Valid authorized requests return 200 with zeroed defaults on empty store
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/kpis/summary?repo=octo/demo")
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let kpis: KpisSummaryResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(kpis.merged_prs, 0);
        assert_eq!(kpis.credits_per_merge, None);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/locks/health?repo=octo/demo")
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let locks: LocksHealthResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(locks.acquisitions, 0);
        assert_eq!(locks.contention_rate, 0.0);
    }

    #[tokio::test]
    async fn reviews_and_baselines_routes_enforce_auth_and_validation() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let policy = TelemetryAuthConfig {
            ingest_token: Some(SecretString::new("ingest-tok")),
            read_token: Some(SecretString::new("read-tok")),
            allow_insecure_no_auth: false,
        }
        .resolve(loopback_addr())
        .unwrap();

        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::default(),
            TelemetryServerConfig {
                auth: policy,
                ..Default::default()
            },
        );

        for uri in [
            "/v1/reviews/effectiveness",
            "/v1/baselines/commands",
            "/v1/baselines/ci",
        ] {
            // Missing token -> 401
            let resp = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

            // Ingest token rejected on read routes when distinct read token is configured -> 401
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer ingest-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

            // Empty store returns 200 with empty groups
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer read-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);

            // Inverted time window returns structured 400 JSON
            let inverted = format!("{uri}?from=2026-12-12T12:00:00Z&to=2026-12-11T12:00:00Z");
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(&inverted)
                        .header("authorization", "Bearer read-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let err: ApiErrorResponse = serde_json::from_slice(&body).unwrap();
            assert_eq!(err.error, "invalid_query");
        }
    }

    #[tokio::test]
    async fn fleet_stream_and_ingest_routes_return_json_error_on_extractor_rejections() {
        let store: Arc<dyn TelemetryStore> = Arc::new(InMemoryTelemetryStore::new());
        let policy = TelemetryAuthConfig {
            ingest_token: Some(SecretString::new("ingest-tok")),
            read_token: Some(SecretString::new("read-tok")),
            allow_insecure_no_auth: false,
        }
        .resolve(loopback_addr())
        .unwrap();

        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::default(),
            TelemetryServerConfig {
                auth: policy,
                ..Default::default()
            },
        );

        let query_and_path_cases = [
            ("/v1/fleet/agents?repo=a&repo=b", "invalid_query"),
            (
                "/v1/stream/events?topics=fleet&topics=events",
                "invalid_query",
            ),
            (
                "/v1/issues/not-a-number/timeline?repo=octo/demo",
                "invalid_path",
            ),
            ("/v1/issues/7/timeline?repo=a&repo=b", "invalid_query"),
            ("/v1/kpis/summary?repo=a&repo=b", "invalid_query"),
        ];

        for (uri, expected_error) in query_and_path_cases {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer read-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 Bad Request for {uri}"
            );
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            assert!(
                content_type.starts_with("application/json"),
                "expected application/json Content-Type for {uri}, got {content_type:?}"
            );
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let err: ApiErrorResponse = serde_json::from_slice(&body).unwrap_or_else(|parse_err| {
                panic!("expected JSON ApiErrorResponse for {uri}: {parse_err}")
            });
            assert_eq!(err.error, expected_error, "unexpected error code for {uri}");
            assert!(
                !err.message.trim().is_empty(),
                "expected non-empty error message for {uri}"
            );
        }

        let oversized_body = vec![b'a'; MAX_HTTP_BODY_BYTES + 1];
        let ingest_cases: Vec<(&str, &str, Vec<u8>, StatusCode)> = vec![
            (
                "/v1/ingest/events",
                "application/json",
                b"{malformed".to_vec(),
                StatusCode::BAD_REQUEST,
            ),
            (
                "/v1/ingest/events",
                "text/plain",
                b"{}".to_vec(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
            (
                "/v1/ingest/events",
                "application/json",
                b"{\"unexpected\":1}".to_vec(),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "/v1/ingest/events",
                "application/json",
                oversized_body.clone(),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                "/v1/ingest/metrics",
                "application/json",
                b"{malformed".to_vec(),
                StatusCode::BAD_REQUEST,
            ),
            (
                "/v1/ingest/metrics",
                "text/plain",
                b"{}".to_vec(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
            (
                "/v1/ingest/metrics",
                "application/json",
                b"{\"unexpected\":1}".to_vec(),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "/v1/ingest/metrics",
                "application/json",
                oversized_body.clone(),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                "/v1/ingest/ndjson",
                "application/x-ndjson",
                vec![0xff, 0xfe],
                StatusCode::BAD_REQUEST,
            ),
            (
                "/v1/ingest/ndjson",
                "application/x-ndjson",
                oversized_body,
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
        ];

        for (uri, content_type_hdr, payload, expected_status) in ingest_cases {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(uri)
                        .header("authorization", "Bearer ingest-tok")
                        .header("content-type", content_type_hdr)
                        .body(Body::from(payload))
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(
                resp.status(),
                expected_status,
                "expected {expected_status} for POST {uri} ({content_type_hdr})"
            );
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            assert!(
                content_type.starts_with("application/json"),
                "expected application/json Content-Type for POST {uri} ({content_type_hdr}), got {content_type:?}"
            );
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let err: ApiErrorResponse = serde_json::from_slice(&body).unwrap_or_else(|parse_err| {
                panic!(
                    "expected JSON ApiErrorResponse for POST {uri} ({content_type_hdr}): {parse_err}"
                )
            });
            assert_eq!(
                err.error, "invalid_body",
                "unexpected error code for POST {uri} ({content_type_hdr})"
            );
            assert!(
                !err.message.trim().is_empty(),
                "expected non-empty error message for POST {uri} ({content_type_hdr})"
            );
        }
    }

    #[tokio::test]
    async fn store_error_response_redacts_database_url_credentials() {
        let mut redactor = SecretRedactor::new();
        redactor.register_url_credentials(
            "postgres://admin:http500-secret-pw@db.example.internal:5432/telemetry",
        );

        let err = TelemetryStoreError::Connection(
            "failed to connect to postgres://admin:http500-secret-pw@db.example.internal:5432/telemetry (password http500-secret-pw rejected)"
                .to_string(),
        );
        let resp = store_error_response(&redactor, &err);
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let parsed: ApiErrorResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed.error, "storage_error");
        assert!(
            !parsed.message.contains("http500-secret-pw"),
            "HTTP 500 store_error_response leaked database password: {}",
            parsed.message
        );
        assert!(
            parsed
                .message
                .contains("postgres://admin:[REDACTED]@db.example.internal:5432/telemetry")
        );
    }

    #[tokio::test]
    async fn kpis_throughput_route_enforces_auth_filters_zero_fills_and_rejects_overflow_with_400()
    {
        use fabrica_core::telemetry_api::{IssueLifecycleStatus, IssueLifecycleSummary};

        let store = Arc::new(InMemoryTelemetryStore::new());
        let make_merged =
            |repo: &str, issue_number: u64, owner: &str, merged_at: &str, handoff: Option<&str>| {
                let ts = DateTime::parse_from_rfc3339(merged_at)
                    .unwrap()
                    .with_timezone(&Utc);
                IssueLifecycleSummary {
                    repo: repo.to_string(),
                    issue_number,
                    issue_trace_id: format!("trace-{repo}-{issue_number}"),
                    status: IssueLifecycleStatus::Merged,
                    owner_agent: Some(owner.to_string()),
                    pr_number: Some(issue_number + 100),
                    issue_created_at: Some(ts - chrono::Duration::hours(2)),
                    triage_completed_at: None,
                    first_claimed_at: Some(ts - chrono::Duration::hours(1)),
                    pr_opened_at: Some(ts - chrono::Duration::minutes(30)),
                    handoff_at: handoff
                        .map(|h| DateTime::parse_from_rfc3339(h).unwrap().with_timezone(&Utc)),
                    merged_at: Some(ts),
                    closed_at: Some(ts),
                    merged_by: Some(if handoff.is_some() {
                        "maintainer-tim".to_string()
                    } else {
                        owner.to_string()
                    }),
                    lead_time_ms: Some(7_200_000),
                    cycle_time_ms: Some(3_600_000),
                    pre_claim_triage_wait_ms: 0,
                    pre_claim_backlog_wait_ms: 0,
                    active_agent_execution_ms: 1_000,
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
                    review_rounds: 1,
                    escalation_count: 0,
                    total_ai_credits: 1.0,
                    total_input_tokens: 100,
                    total_output_tokens: 50,
                    updated_at: ts,
                }
            };

        // Clipped out of [Dec 10 06:00Z, Dec 12 06:00Z] despite sharing Dec 10 day bucket
        store
            .upsert_issue_lifecycle(&make_merged(
                "octo/alpha",
                1,
                "octo-agent-alejandro[bot]",
                "2026-12-10T05:00:00Z",
                None,
            ))
            .await
            .unwrap();
        // Autonomous merge in Dec 10 bucket
        store
            .upsert_issue_lifecycle(&make_merged(
                "octo/alpha",
                2,
                "octo-agent-alejandro[bot]",
                "2026-12-10T10:00:00Z",
                None,
            ))
            .await
            .unwrap();
        // Human-merged PR in Dec 12 bucket in octo/beta (default feature_delivery workflow)
        store
            .upsert_issue_lifecycle(&make_merged(
                "octo/beta",
                3,
                "octo-agent-beatriz[bot]",
                "2026-12-12T04:00:00Z",
                Some("2026-12-12T03:00:00Z"),
            ))
            .await
            .unwrap();
        // Autonomous merge in Dec 10 bucket in octo/alpha under custom `security_review` workflow
        store
            .upsert_issue_lifecycle(&make_merged(
                "octo/alpha",
                4,
                "octo-agent-carlos[bot]",
                "2026-12-10T18:00:00Z",
                None,
            ))
            .await
            .unwrap();
        {
            use fabrica_core::config::LogLevel;
            use fabrica_core::telemetry::{CorrelationContext, LogRecord, WorkflowId, events};

            let corr = CorrelationContext {
                agent: "octo-agent-carlos[bot]".to_string(),
                repo: "octo/alpha".to_string(),
                run_id: "run-carlos-4".to_string(),
                issue_number: Some(4),
                pr_number: Some(104),
                issue_trace_id: Some("trace-octo/alpha-4".to_string()),
                ..Default::default()
            };
            let mut sec_event = LogRecord::new(
                LogLevel::Info,
                events::WORK_CLAIMED,
                &corr,
                DateTime::parse_from_rfc3339("2026-12-10T17:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
                serde_json::Map::new(),
            );
            sec_event.event_id = "ev-http-throughput-4-sec".to_string();
            sec_event.workflow = WorkflowId::new("security_review").unwrap();
            store.ingest_events(&[sec_event]).await.unwrap();
        }

        let policy = TelemetryAuthConfig {
            ingest_token: Some(SecretString::new("ingest-tok")),
            read_token: Some(SecretString::new("read-tok")),
            allow_insecure_no_auth: false,
        }
        .resolve(loopback_addr())
        .unwrap();

        let app = build_telemetry_router(
            store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::default(),
            TelemetryServerConfig {
                auth: policy,
                ..Default::default()
            },
        );

        // 401 when missing read bearer token
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/kpis/throughput")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let fetch_series = |uri: &'static str| {
            let app = app.clone();
            async move {
                let resp = app
                    .oneshot(
                        Request::builder()
                            .uri(uri)
                            .header("authorization", "Bearer read-tok")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "expected 200 for {uri}");
                let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                serde_json::from_slice::<ThroughputSeriesResponse>(&body).unwrap()
            }
        };

        // 200 OK unfiltered: zero-filled daily buckets, boundary clipping (#1 excluded), and exact 2.0-day rate
        let series = fetch_series(
            "/v1/kpis/throughput?from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
        )
        .await;
        assert_eq!(series.bucket, ThroughputBucketUnit::Day);
        assert_eq!(series.buckets.len(), 3);
        assert!(series.buckets[0].is_partial);
        assert!(!series.buckets[1].is_partial);
        assert!(series.buckets[2].is_partial);
        assert_eq!(series.total_merged_prs, 3);
        assert_eq!(series.total_autonomous_merged_prs, 2);
        assert_eq!(series.total_human_merged_prs, 1);
        assert_eq!(series.buckets[0].autonomous_merged_prs, 2);
        assert_eq!(series.buckets[1].merged_prs, 0);
        assert_eq!(series.buckets[2].human_merged_prs, 1);
        assert!((series.rate_per_bucket - 1.5).abs() < 1e-9);
        assert!((series.autonomous_rate_per_bucket - 1.0).abs() < 1e-9);
        assert!((series.human_rate_per_bucket - 0.5).abs() < 1e-9);

        // Independent repo filter (matches #2 + #4, differs from unfiltered 3)
        let repo_series = fetch_series(
            "/v1/kpis/throughput?repo=octo/alpha&from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
        )
        .await;
        assert_eq!(repo_series.total_merged_prs, 2);
        assert_eq!(repo_series.total_autonomous_merged_prs, 2);
        assert_eq!(repo_series.total_human_merged_prs, 0);

        // Independent agent filters (differ from unfiltered 3 and from each other)
        let beatriz_series = fetch_series(
            "/v1/kpis/throughput?agent=octo-agent-beatriz%5Bbot%5D&from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
        )
        .await;
        assert_eq!(beatriz_series.total_merged_prs, 1);
        assert_eq!(beatriz_series.total_autonomous_merged_prs, 0);
        assert_eq!(beatriz_series.total_human_merged_prs, 1);
        assert_eq!(beatriz_series.buckets[0].merged_prs, 0);
        assert_eq!(beatriz_series.buckets[2].human_merged_prs, 1);

        let alejandro_series = fetch_series(
            "/v1/kpis/throughput?agent=octo-agent-alejandro%5Bbot%5D&from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
        )
        .await;
        assert_eq!(alejandro_series.total_merged_prs, 1);
        assert_eq!(alejandro_series.total_autonomous_merged_prs, 1);
        assert_eq!(alejandro_series.total_human_merged_prs, 0);
        assert_eq!(alejandro_series.buckets[0].autonomous_merged_prs, 1);

        // Independent workflow filters: custom workflow (#4 only) and default workflow (#2 + #3, excluding #4)
        let sec_series = fetch_series(
            "/v1/kpis/throughput?workflow=security_review&from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
        )
        .await;
        assert_eq!(sec_series.total_merged_prs, 1);
        assert_eq!(sec_series.total_autonomous_merged_prs, 1);
        assert_eq!(sec_series.total_human_merged_prs, 0);
        assert_eq!(sec_series.buckets[0].autonomous_merged_prs, 1);
        assert_eq!(sec_series.buckets[2].merged_prs, 0);

        let default_wf_series = fetch_series(
            "/v1/kpis/throughput?workflow=feature_delivery&from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
        )
        .await;
        assert_eq!(default_wf_series.total_merged_prs, 2);
        assert_eq!(default_wf_series.total_autonomous_merged_prs, 1);
        assert_eq!(default_wf_series.total_human_merged_prs, 1);

        // Combined repo + workflow filter (matches only #2)
        let combined_series = fetch_series(
            "/v1/kpis/throughput?repo=octo/alpha&workflow=feature_delivery&from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
        )
        .await;
        assert_eq!(combined_series.total_merged_prs, 1);
        assert_eq!(combined_series.total_autonomous_merged_prs, 1);
        assert_eq!(combined_series.total_human_merged_prs, 0);

        // 400 Bad Request cases: overflow (> 366 buckets), unrepresentable extended-year boundaries,
        // inverted range, invalid bucket, invalid workflow
        for (uri, expected_code) in [
            (
                "/v1/kpis/throughput?from=2026-11-01T00:00:00Z&to=2026-12-01T00:00:00Z&bucket=hour",
                "validation_error",
            ),
            (
                "/v1/kpis/throughput?from=%2B262142-12-31T23:00:00Z&to=%2B262142-12-31T23:59:59Z&bucket=hour",
                "validation_error",
            ),
            (
                "/v1/kpis/throughput?to=-262143-01-01T00:00:00Z",
                "validation_error",
            ),
            (
                "/v1/kpis/throughput?from=2026-12-12T00:00:00Z&to=2026-12-10T00:00:00Z",
                "invalid_query",
            ),
            ("/v1/kpis/throughput?bucket=month", "invalid_query"),
            ("/v1/kpis/throughput?workflow=INVALID!", "invalid_query"),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer read-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for {uri}"
            );
            let err_body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let err: ApiErrorResponse = serde_json::from_slice(&err_body).unwrap();
            assert_eq!(err.error, expected_code, "unexpected error code for {uri}");
        }
    }

    #[test]
    fn rejection_window_rolls_suppressed_counts_into_next_rejection_only() {
        let mut window = RejectionWindow::default();
        let start = Instant::now();
        let mut malformed = RejectionCounts::default();
        malformed.add(RejectionReason::Deserialization, 2);
        let mut oversized = RejectionCounts::default();
        oversized.add(RejectionReason::PayloadTooLarge, 1);

        assert_eq!(
            window.record(start, malformed.clone()),
            Some(malformed.clone())
        );
        assert!(window.record(start, malformed.clone()).is_none());
        assert!(
            window
                .record(start + Duration::from_secs(59), oversized.clone())
                .is_none()
        );
        let boundary = start + Duration::from_secs(60);
        assert!(
            window
                .record(boundary, RejectionCounts::default())
                .is_none()
        );
        let summary = window.record(boundary, malformed).unwrap();
        assert_eq!(
            serde_json::to_value(summary).unwrap(),
            serde_json::json!({"deserialization": 4, "payload_too_large": 1})
        );
        assert_eq!(
            window.record(boundary + Duration::from_secs(60), oversized.clone()),
            Some(oversized)
        );
    }

    #[tokio::test]
    async fn ingest_preserves_partial_success_when_warning_write_fails() {
        use crate::test_support::sample_log_record;
        use serde_json::json;
        use std::io;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct BrokenPipe<'a>(&'a AtomicBool);

        impl io::Write for BrokenPipe<'_> {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                self.0.store(true, Ordering::Relaxed);
                Err(io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let attempted = Arc::new(AtomicBool::new(false));
        let write_attempted = attempted.clone();
        let app = build_router_with_warning_sink(
            Arc::new(InMemoryTelemetryStore::new()),
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::default(),
            TelemetryServerConfig::default(),
            move |warning| write_rejection_warning(BrokenPipe(&write_attempted), &warning),
        );
        let valid = sample_log_record("valid", "runner.test", Utc::now());
        let batch = json!({"events": [valid, valid, null]});
        let response = app
            .oneshot(
                Request::post("/v1/ingest/events")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(batch.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert!(attempted.load(Ordering::Relaxed));
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            json!({"accepted": 1, "duplicates": 1, "rejected": 1})
        );
    }

    #[tokio::test]
    async fn ingest_rejection_warnings_only_include_counts_for_the_outer_endpoint() {
        use crate::ingestion::MAX_EVENT_PAYLOAD_BYTES;
        use crate::test_support::{sample_log_record, sample_metric};
        use serde_json::json;

        let warnings = Arc::new(Mutex::new(Vec::new()));
        let captured = warnings.clone();
        let app = build_router_with_warning_sink(
            Arc::new(InMemoryTelemetryStore::new()),
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::default(),
            TelemetryServerConfig::default(),
            move |warning| captured.lock().unwrap().push(warning),
        );
        let now = Utc::now();
        let valid = sample_log_record("valid", "runner.test", now);
        let mut invalid = sample_log_record("private-id", " ", now);
        invalid.telemetry_schema_version = 99;
        let mut metric = sample_metric("private-metric", 1.0, BTreeMap::new(), now);
        metric.name.clear();
        let mut oversized = valid.clone();
        oversized.fields.insert(
            "private-field".into(),
            json!("x".repeat(MAX_EVENT_PAYLOAD_BYTES)),
        );
        let ndjson = format!(
            "\nsynthetic-secret\n{}\n{}\n{}\n",
            "x".repeat(2 * MAX_EVENT_PAYLOAD_BYTES + 1),
            serde_json::to_string(&oversized).unwrap(),
            serde_json::to_string(&invalid).unwrap(),
        );
        for (endpoint, body, expected) in [
            (
                "events",
                json!({"events": []}).to_string(),
                json!({"accepted": 0, "duplicates": 0, "rejected": 0}),
            ),
            (
                "ndjson",
                ndjson,
                json!({"accepted": 0, "duplicates": 0, "rejected": 4}),
            ),
            (
                "events",
                json!({"events": [valid, valid, invalid, "synthetic-secret"]}).to_string(),
                json!({"accepted": 1, "duplicates": 1, "rejected": 2}),
            ),
            (
                "metrics",
                json!({"metrics": [metric, {"labels": {"token": "synthetic-secret"}}]}).to_string(),
                json!({"accepted": 0, "duplicates": 0, "rejected": 2}),
            ),
            (
                "events",
                json!({"events": [null]}).to_string(),
                json!({"accepted": 0, "duplicates": 0, "rejected": 1}),
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::post(format!("/v1/ingest/{endpoint}"))
                        .header(
                            header::CONTENT_TYPE,
                            if endpoint == "ndjson" {
                                "application/x-ndjson"
                            } else {
                                "application/json"
                            },
                        )
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                expected
            );
        }
        let warnings = warnings.lock().unwrap();
        assert_eq!(warnings.len(), 3);
        for (warning, (endpoint, reasons)) in warnings.iter().zip([
            (
                "ndjson",
                json!({
                    "deserialization": 1, "payload_too_large": 2, "unsupported_schema_version": 1
                }),
            ),
            (
                "events",
                json!({"deserialization": 1, "unsupported_schema_version": 1}),
            ),
            (
                "metrics",
                json!({"deserialization": 1, "empty_required_field": 1}),
            ),
        ]) {
            assert_eq!(
                *warning,
                json!({
                    "level": "warn",
                    "event": "telemetry.ingest_rejected",
                    "endpoint": endpoint,
                    "reasons": reasons,
                })
            );
        }
    }

    #[tokio::test]
    async fn ingest_events_isolates_per_item_deserialization_failures() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let dyn_store: Arc<dyn TelemetryStore> = store.clone();
        let app = build_telemetry_router(
            dyn_store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::default(),
            TelemetryServerConfig::default(),
        );

        let now = Utc::now();
        let valid_ev = sample_heartbeat_event(
            "ev-valid-1",
            "octo/alpha",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now - ChronoDuration::seconds(10)),
            30,
            now,
        );
        let mut wrong_schema_ev = sample_heartbeat_event(
            "ev-wrong-schema",
            "octo/alpha",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now - ChronoDuration::seconds(10)),
            30,
            now,
        );
        wrong_schema_ev.telemetry_schema_version = 99;

        let mixed_body = serde_json::json!({
            "events": [
                valid_ev,
                {
                    "telemetry_schema_version": 1,
                    "event_id": "ev-malformed-1",
                    "ts": "not-a-timestamp",
                    "level": "info",
                    "event": "runner.heartbeat"
                },
                wrong_schema_ev,
                "not-even-an-object"
            ]
        });

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&mixed_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let parsed: IngestResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed.accepted, 1);
        assert_eq!(parsed.duplicates, 0);
        assert_eq!(parsed.rejected, 3);

        let stored = store
            .list_events_after_seq(None, None, 0, 10)
            .await
            .unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].record.event_id, "ev-valid-1");

        // All-malformed batch still returns 200 OK with rejected count matching item count.
        let all_bad_body = serde_json::json!({
            "events": [null, 42, { "missing": "required fields" }]
        });
        let all_bad_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&all_bad_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(all_bad_resp.status(), StatusCode::OK);
        let all_bad_parsed: IngestResponse = serde_json::from_slice(
            &to_bytes(all_bad_resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(all_bad_parsed.accepted, 0);
        assert_eq!(all_bad_parsed.duplicates, 0);
        assert_eq!(all_bad_parsed.rejected, 3);

        // Mixed batch with raw JSON duplicate known fields (`head_sha`, `event_id`):
        // must be rejected during typed deserialization rather than silently collapsed.
        let valid_ev_2 = sample_heartbeat_event(
            "ev-valid-raw-2",
            "octo/alpha",
            "agent-a[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(now - ChronoDuration::seconds(10)),
            30,
            now,
        );
        let valid_ev_2_json = serde_json::to_string(&valid_ev_2).unwrap();
        let dup_head_sha_json = format!(
            r#"{{"telemetry_schema_version":1,"event_id":"ev-dup-head-sha","ts":"{}","level":"info","event":"runner.heartbeat","agent":"agent-a[bot]","repo":"octo/alpha","run_id":"run-1","head_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#,
            now.to_rfc3339()
        );
        let dup_event_id_json = format!(
            r#"{{"telemetry_schema_version":1,"event_id":"ev-dup-id-a","event_id":"ev-dup-id-b","ts":"{}","level":"info","event":"runner.heartbeat","agent":"agent-a[bot]","repo":"octo/alpha","run_id":"run-1"}}"#,
            now.to_rfc3339()
        );
        let raw_dup_batch =
            format!(r#"{{"events":[{valid_ev_2_json},{dup_head_sha_json},{dup_event_id_json}]}}"#);
        let dup_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .body(Body::from(raw_dup_batch))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup_resp.status(), StatusCode::OK);
        let dup_parsed: IngestResponse =
            serde_json::from_slice(&to_bytes(dup_resp.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(dup_parsed.accepted, 1);
        assert_eq!(dup_parsed.duplicates, 0);
        assert_eq!(dup_parsed.rejected, 2);

        let stored_after_dup = store
            .list_events_after_seq(None, None, 0, 10)
            .await
            .unwrap();
        let stored_ids: Vec<&str> = stored_after_dup
            .iter()
            .map(|ev| ev.record.event_id.as_str())
            .collect();
        assert_eq!(stored_ids, vec!["ev-valid-1", "ev-valid-raw-2"]);

        // Invalid outer JSON and invalid envelope shapes continue returning 400 / 422.
        for (raw_payload, expected_status) in [
            (b"{not-json".as_slice(), StatusCode::BAD_REQUEST),
            (b"{}".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
            (
                b"{\"events\":\"not-an-array\"}".as_slice(),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                b"{\"events\":null}".as_slice(),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (b"[]".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
            (b"[[]]".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
            (b"[[null]]".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
            (
                b"{\"events\":[],\"events\":[]}".as_slice(),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            let err_resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/v1/ingest/events")
                        .header("content-type", "application/json")
                        .body(Body::from(raw_payload.to_vec()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(err_resp.status(), expected_status);
            let err: ApiErrorResponse =
                serde_json::from_slice(&to_bytes(err_resp.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(err.error, "invalid_body");
        }
    }

    #[tokio::test]
    async fn ingest_metrics_isolates_per_item_deserialization_failures() {
        use fabrica_core::telemetry::MetricRecord;
        use std::collections::BTreeMap;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let dyn_store: Arc<dyn TelemetryStore> = store.clone();
        let app = build_telemetry_router(
            dyn_store,
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::default(),
            TelemetryServerConfig::default(),
        );

        let now = Utc::now();
        let mut labels = BTreeMap::new();
        labels.insert("repo".to_string(), "octo/alpha".to_string());
        labels.insert("agent".to_string(), "agent-a[bot]".to_string());
        let valid_metric =
            MetricRecord::counter("fabrica.pr.merged.count", 1.0, labels.clone(), now);
        let mut wrong_schema_metric =
            MetricRecord::counter("fabrica.pr.merged.count", 2.0, labels, now);
        wrong_schema_metric.telemetry_schema_version = 99;

        let mixed_body = serde_json::json!({
            "metrics": [
                valid_metric,
                {
                    "telemetry_schema_version": 1,
                    "event_id": "m-malformed-1",
                    "name": "fabrica.bad.metric",
                    "kind": "unknown_kind",
                    "value": "not-a-float"
                },
                wrong_schema_metric,
                123
            ]
        });

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/metrics")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&mixed_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let parsed: IngestResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed.accepted, 1);
        assert_eq!(parsed.duplicates, 0);
        assert_eq!(parsed.rejected, 3);

        // Confirm valid metric was persisted by re-ingesting it and observing a duplicate.
        let dup = store.ingest_metrics(&[valid_metric]).await.unwrap();
        assert_eq!(dup.accepted, 0);
        assert_eq!(dup.duplicates, 1);

        // All-malformed batch still returns 200 OK with rejected count matching item count.
        let all_bad_body = serde_json::json!({
            "metrics": [null, { "name": 42 }]
        });
        let all_bad_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/metrics")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&all_bad_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(all_bad_resp.status(), StatusCode::OK);
        let all_bad_parsed: IngestResponse = serde_json::from_slice(
            &to_bytes(all_bad_resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(all_bad_parsed.accepted, 0);
        assert_eq!(all_bad_parsed.duplicates, 0);
        assert_eq!(all_bad_parsed.rejected, 2);

        // Mixed batch with raw JSON duplicate known fields (`event_id`, `name`):
        // must be rejected during typed deserialization rather than silently collapsed.
        let mut labels_2 = BTreeMap::new();
        labels_2.insert("repo".to_string(), "octo/alpha".to_string());
        labels_2.insert("agent".to_string(), "agent-a[bot]".to_string());
        let valid_metric_2 = MetricRecord::counter("fabrica.pr.merged.count", 3.0, labels_2, now);
        let valid_metric_2_json = serde_json::to_string(&valid_metric_2).unwrap();
        let dup_metric_id_json = format!(
            r#"{{"telemetry_schema_version":1,"event_id":"m-dup-a","event_id":"m-dup-b","ts":"{}","name":"fabrica.pr.merged.count","kind":"counter","value":1.0,"labels":{{"repo":"octo/alpha"}}}}"#,
            now.to_rfc3339()
        );
        let dup_metric_name_json = format!(
            r#"{{"telemetry_schema_version":1,"event_id":"m-dup-name","ts":"{}","name":"fabrica.a","name":"fabrica.b","kind":"counter","value":1.0,"labels":{{"repo":"octo/alpha"}}}}"#,
            now.to_rfc3339()
        );
        let raw_dup_metrics = format!(
            r#"{{"metrics":[{valid_metric_2_json},{dup_metric_id_json},{dup_metric_name_json}]}}"#
        );
        let dup_metric_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/metrics")
                    .header("content-type", "application/json")
                    .body(Body::from(raw_dup_metrics))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup_metric_resp.status(), StatusCode::OK);
        let dup_metric_parsed: IngestResponse = serde_json::from_slice(
            &to_bytes(dup_metric_resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(dup_metric_parsed.accepted, 1);
        assert_eq!(dup_metric_parsed.duplicates, 0);
        assert_eq!(dup_metric_parsed.rejected, 2);

        // Confirm valid_metric_2 was persisted and the duplicate-field metrics were not.
        let dup_2 = store.ingest_metrics(&[valid_metric_2]).await.unwrap();
        assert_eq!(dup_2.accepted, 0);
        assert_eq!(dup_2.duplicates, 1);

        // Invalid outer JSON and invalid envelope shapes continue returning 400 / 422.
        for (raw_payload, expected_status) in [
            (b"{not-json".as_slice(), StatusCode::BAD_REQUEST),
            (b"{}".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
            (
                b"{\"metrics\":\"not-an-array\"}".as_slice(),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                b"{\"metrics\":{}}".as_slice(),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (b"[]".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
            (b"[[]]".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
            (b"[[null]]".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
            (
                b"{\"metrics\":[],\"metrics\":[]}".as_slice(),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            let err_resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/v1/ingest/metrics")
                        .header("content-type", "application/json")
                        .body(Body::from(raw_payload.to_vec()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(err_resp.status(), expected_status);
            let err: ApiErrorResponse =
                serde_json::from_slice(&to_bytes(err_resp.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(err.error, "invalid_body");
        }
    }
}
