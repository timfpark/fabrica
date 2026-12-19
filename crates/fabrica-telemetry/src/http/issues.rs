use super::extract::{ApiPath, ApiQuery, ApiResult, invalid_query, store_error_response};
use super::{ApiErrorResponse, ApiState};
use crate::query::normalize_filter;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use chrono::{DateTime, Utc};
use fabrica_core::telemetry_api::{
    AgentRoleFilter, IssueEscalationFilter, IssueTimelineResponse, IssuesListResponse, IssuesQuery,
    PaginationQuery, TelemetryStoreError, TimeRangeQuery, parse_issue_lifecycle_statuses,
};
use serde::Deserialize;
use utoipa::IntoParams;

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
pub(super) async fn list_issues_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<ListIssuesQuery>,
) -> ApiResult<IssuesListResponse> {
    let statuses = query
        .status
        .as_deref()
        .map(parse_issue_lifecycle_statuses)
        .transpose()
        .map_err(|err| {
            let message = match err {
                TelemetryStoreError::Validation(msg) => msg,
                other => other.to_string(),
            };
            invalid_query(state.redactor.redact(&message))
        })?
        .unwrap_or_default();
    // The service normalizes these filters and reports inverted recency bounds as validation_error.
    let issues_query = IssuesQuery {
        range: TimeRangeQuery {
            repo: query.repo,
            agent: query.agent,
            from: query.from,
            to: query.to,
        },
        statuses,
        role: query.role,
        ..Default::default()
    };
    let pagination = PaginationQuery {
        limit: query.limit,
        cursor: query.cursor,
    };

    let result = state
        .issues
        .list_issues_with_escalation(&issues_query, &pagination, query.escalation)
        .await;
    state.json(result)
}

/// Query parameters for `GET /v1/issues/{issue_number}/timeline`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct IssueTimelineQuery {
    /// Required `owner/name` repository slug (issue numbers are repository-scoped).
    #[param(example = "octo/demo", required = true)]
    pub repo: Option<String>,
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
pub(super) async fn get_issue_timeline_handler(
    State(state): State<ApiState>,
    ApiPath(issue_number): ApiPath<u64>,
    ApiQuery(query): ApiQuery<IssueTimelineQuery>,
) -> ApiResult<IssueTimelineResponse> {
    let repo = normalize_filter(query.repo.as_deref())
        .ok_or_else(|| invalid_query("`repo` query parameter is required and must not be blank"))?;
    let timeline = state
        .issues
        .get_issue_timeline(repo, issue_number, Utc::now())
        .await
        .map_err(|err| store_error_response(&state.redactor, &err))?;
    timeline.map(Json).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(ApiErrorResponse::new(
                "not_found",
                format!("issue {repo}#{issue_number} not found"),
            )),
        )
            .into_response()
    })
}
