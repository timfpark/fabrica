use super::extract::{ApiQuery, ApiResult, checked_range};
use super::{ApiErrorResponse, ApiState};
use crate::kpis::active::{ActiveThroughputQuery, ActiveThroughputSeries};
use crate::kpis::quality::{QualityQuery, QualitySeries};
use axum::extract::State;
use chrono::{DateTime, Utc};
use fabrica_core::telemetry::WorkflowId;
use fabrica_core::telemetry_api::{
    ConwipCapacitySummary, KpisSummaryResponse, ThroughputBucketUnit, ThroughputQuery,
    ThroughputSeriesResponse,
};
use serde::Deserialize;
use utoipa::IntoParams;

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
pub(super) async fn get_kpis_summary_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<KpisSummaryQuery>,
) -> ApiResult<KpisSummaryResponse> {
    let range = checked_range(
        query.repo.as_deref(),
        query.agent.as_deref(),
        query.from,
        query.to,
    )?;
    state.json(state.kpis.get_kpis_summary(&range, Utc::now()).await)
}

/// Query parameters for `GET /v1/kpis/conwip`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct KpisConwipQuery {
    /// Optional `owner/name` repository filter. Omit to aggregate across all repositories.
    #[param(example = "octo/demo", nullable = false)]
    pub repo: Option<String>,
}

/// Returns live CONWIP capacity for one or all repositories.
///
/// The response is the `conwip_capacity` object from `GET /v1/kpis/summary`,
/// independent of agent and time filters.
#[utoipa::path(
    get,
    path = "/v1/kpis/conwip",
    tag = "kpis",
    security(("bearer_auth" = [])),
    params(KpisConwipQuery),
    responses(
        (status = 200, description = "Live repository capacity", body = ConwipCapacitySummary),
        (status = 400, description = "Invalid query parameters", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(super) async fn get_kpis_conwip_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<KpisConwipQuery>,
) -> ApiResult<ConwipCapacitySummary> {
    state.json(
        state
            .kpis
            .get_kpis_conwip(query.repo.as_deref(), Utc::now())
            .await,
    )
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
pub(super) async fn get_kpis_throughput_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<KpisThroughputQuery>,
) -> ApiResult<ThroughputSeriesResponse> {
    let range = checked_range(
        query.repo.as_deref(),
        query.agent.as_deref(),
        query.from,
        query.to,
    )?;
    let throughput_query = ThroughputQuery {
        repo: range.repo,
        agent: range.agent,
        workflow: query.workflow,
        from: range.from,
        to: range.to,
        bucket: query.bucket,
    };
    let result = state
        .kpis
        .get_kpis_throughput(&throughput_query, Utc::now())
        .await;
    state.json(result)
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
pub(super) async fn get_active_throughput_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<ActiveThroughputQuery>,
) -> ApiResult<ActiveThroughputSeries> {
    state.json(state.kpis.active_throughput(&query, Utc::now()).await)
}

/// Independent default-branch CI, confirmed regression and seven-day revert
/// rates per 100 measured original PRs in [from,to). No live GitHub reads.
#[utoipa::path(
    get,
    path = "/v1/kpis/quality",
    tag = "kpis",
    security(("bearer_auth" = [])),
    params(QualityQuery),
    responses(
        (status = 200, description = "Merge-time rates, coverage and paged evidence", body = QualitySeries),
        (status = 400, description = "Invalid scope, stale revision or cursor, or more than 90 days / 366 buckets", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(super) async fn get_quality_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<QualityQuery>,
) -> ApiResult<QualitySeries> {
    state.json(state.kpis.quality(&query, Utc::now()).await)
}
