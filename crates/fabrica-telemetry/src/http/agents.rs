use super::extract::{ApiPath, ApiQuery, ApiResult, checked_range};
use super::{ApiErrorResponse, ApiState};
use crate::query::{normalize_filter, pagination};
use axum::extract::State;
use chrono::{DateTime, Utc};
use fabrica_core::escalations::FleetEscalationPage;
use fabrica_core::telemetry_api::{
    AgentActivityResponse, AgentsSummaryResponse, FleetAgentsResponse, PaginationQuery,
};
use serde::Deserialize;
use utoipa::IntoParams;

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
pub(super) async fn list_fleet_agents_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<FleetAgentsQuery>,
) -> ApiResult<FleetAgentsResponse> {
    let repo = normalize_filter(query.repo.as_deref());
    let agent = normalize_filter(query.agent.as_deref());
    state.json(state.fleet.list_fleet_agents(repo, agent, Utc::now()).await)
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct FleetEscalationsQuery {
    /// Exact nonblank `owner/name` repository.
    pub repo: String,
    /// Exact nonblank login of the triggering agent.
    pub agent: String,
    /// Positive page size (default 50, capped at 500).
    #[param(nullable = false, minimum = 1, default = 50)]
    pub limit: Option<usize>,
    /// Opaque `next_cursor` from the same repository and agent.
    #[param(nullable = false)]
    pub cursor: Option<String>,
}

/// Lists current outstanding handoffs, newest trigger first, without a time window.
#[utoipa::path(
    get,
    path = "/v1/fleet/escalations",
    tag = "fleet",
    security(("bearer_auth" = [])),
    params(FleetEscalationsQuery),
    responses(
        (status = 200, description = "Outstanding work and full-scope counts", body = FleetEscalationPage),
        (status = 400, description = "Invalid query or cursor", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(super) async fn list_fleet_escalations_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<FleetEscalationsQuery>,
) -> ApiResult<FleetEscalationPage> {
    let pagination = PaginationQuery {
        limit: query.limit,
        cursor: query.cursor,
    };
    state.json(
        state
            .fleet
            .page_fleet_escalations(&query.repo, &query.agent, &pagination)
            .await,
    )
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
pub(super) async fn list_agents_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<AgentsQuery>,
) -> ApiResult<AgentsSummaryResponse> {
    let range = checked_range(query.repo.as_deref(), None, query.from, query.to)?;
    state.json(state.agents.list_agents(&range, Utc::now()).await)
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
pub(super) async fn get_agent_activity_handler(
    State(state): State<ApiState>,
    ApiPath(agent): ApiPath<String>,
    ApiQuery(query): ApiQuery<AgentActivityQuery>,
) -> ApiResult<AgentActivityResponse> {
    let range = checked_range(query.repo.as_deref(), None, query.from, query.to)?;
    let pagination = pagination(query.limit, query.cursor.as_deref());
    let result = state
        .agents
        .get_agent_activity(&agent, &range, &pagination, Utc::now())
        .await;
    state.json(result)
}
