use super::extract::{ApiQuery, ApiResult, checked_range};
use super::{ApiErrorResponse, ApiState};
use axum::extract::State;
use chrono::{DateTime, Utc};
use fabrica_core::telemetry_api::ReviewsEffectivenessResponse;
use serde::Deserialize;
use utoipa::IntoParams;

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
pub(super) async fn get_reviews_effectiveness_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<ReviewsEffectivenessQuery>,
) -> ApiResult<ReviewsEffectivenessResponse> {
    let range = checked_range(
        query.repo.as_deref(),
        query.agent.as_deref(),
        query.from,
        query.to,
    )?;
    state.json(state.reviews.get_reviews_effectiveness(&range).await)
}
