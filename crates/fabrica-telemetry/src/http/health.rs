use super::extract::{ApiQuery, ApiResult, checked_range};
use super::{ApiErrorResponse, ApiState};
use axum::extract::State;
use chrono::{DateTime, Utc};
use fabrica_core::telemetry_api::{HealthResponse, LocksHealthResponse};
use serde::Deserialize;
use utoipa::IntoParams;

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
pub(super) async fn health_handler(State(state): State<ApiState>) -> ApiResult<HealthResponse> {
    state.json(
        state
            .store
            .schema_version()
            .await
            .map(|schema_version| HealthResponse {
                status: "ok".to_string(),
                storage_backend: state.store.backend_name().to_string(),
                schema_version,
                repo_sync: state.repo_sync.repo_sync_statuses(),
            }),
    )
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
pub(super) async fn get_locks_health_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<LocksHealthQuery>,
) -> ApiResult<LocksHealthResponse> {
    let range = checked_range(query.repo.as_deref(), None, query.from, query.to)?;
    state.json(state.locks.get_locks_health(&range).await)
}
