use crate::agents::AgentAnalyticsService;
use crate::baselines::{
    BaselineProjectorService, CiBaselineFilter, CommandBaselineFilter, DEFAULT_MAX_RECENT_SAMPLES,
};
use crate::fleet::FleetLivenessService;
use crate::ingestion::{RejectionCounts, RejectionReason, TelemetryIngestionService};
use crate::issues::IssuesQueryService;
use crate::kpis::KpisQueryService;
use crate::kpis::active::{ActiveThroughputQuery, ActiveThroughputSeries};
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

pub(crate) mod github_webhook;
pub use github_webhook::{GitHubWebhookReceiver, WebhookOutcomeCounts};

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
        .route(
            "/kpis/active-throughput",
            get(get_active_throughput_handler),
        )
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

    let mut v1_routes = Router::new()
        .route("/health", get(health_handler))
        .nest("/ingest", ingest_routes)
        .merge(read_routes)
        .fallback(v1_not_found_handler);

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
/// per-stage breakdown and Stage 7 follow-up evidence for a single repository-scoped issue.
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
/// Stage 7 follow-up rates use parent completion times, not merge times.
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

/// Verified autonomous PRs per measured active agent-hour in [from,to).
/// Feature delivery only. No model filter: overlapping commands have no unique model.
#[utoipa::path(
    get,
    path = "/v1/kpis/active-throughput",
    tag = "kpis",
    security(("bearer_auth" = [])),
    params(ActiveThroughputQuery),
    responses(
        (status = 200, description = "Active throughput, coverage and optional contributor page", body = ActiveThroughputSeries),
        (status = 400, description = "Invalid scope, stale cursor, or more than 90 days / 366 buckets", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(crate) async fn get_active_throughput_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<ActiveThroughputQuery>,
) -> Response {
    match state.kpis.active_throughput(&query, Utc::now()).await {
        Ok(res) => Json(res).into_response(),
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
mod tests;
