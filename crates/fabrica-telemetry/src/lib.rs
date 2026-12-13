pub mod baselines;
pub mod fleet;
pub mod http;
pub mod ingestion;
pub mod openapi;
pub mod reconciler;

#[cfg(test)]
pub(crate) mod test_support;

pub use baselines::{
    BaselineProjectorService, CiBaselineFilter, CommandBaselineFilter, DEFAULT_MAX_RECENT_SAMPLES,
    compute_host_profile_hash, project_execution_baseline, project_execution_baselines,
};
pub use fleet::{
    FleetLivenessService, RUN_TAKEOVER_GRACE_SECONDS, classify_fleet_liveness, project_fleet_event,
    project_fleet_states,
};
pub use http::{
    ApiErrorResponse, FleetAgentsQuery, MAX_HTTP_BODY_BYTES, NoopRepoSyncStatusProvider,
    RepoSyncStatusProvider, ResolvedAuthPolicy, TelemetryApiError, TelemetryAuthConfig,
    TelemetryServerConfig, build_telemetry_router,
};
pub use ingestion::{
    MAX_EVENT_PAYLOAD_BYTES, MAX_PENDING_PROJECTION_IDS, TelemetryIngestionService,
};
pub use openapi::{TelemetryApiDoc, openapi_json, openapi_spec};
pub use reconciler::{
    DEFAULT_ACTIVE_POLL_INTERVAL_SECONDS, DEFAULT_RECONCILER_AGENT, DEFAULT_SWEEP_INTERVAL_SECONDS,
    DEFAULT_SWEEP_LOOKBACK_SECONDS, GitHubTimelineReconciler, ReconcileIssueOutcome,
    ReconcilePassSummary, ReconcilerConfig, ReconcilerError,
};
