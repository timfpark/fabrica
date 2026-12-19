use super::extract::{ApiQuery, ApiResult, checked_range};
use super::{ApiErrorResponse, ApiState};
use crate::baselines::{CiBaselineFilter, CommandBaselineFilter, DEFAULT_MAX_RECENT_SAMPLES};
use crate::query::normalize_opt_string;
use axum::extract::State;
use chrono::{DateTime, Utc};
use fabrica_core::telemetry_api::{CiBaselinesResponse, CommandBaselinesResponse};
use serde::Deserialize;
use utoipa::IntoParams;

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
pub(super) async fn get_command_baselines_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<CommandBaselinesQuery>,
) -> ApiResult<CommandBaselinesResponse> {
    let range = checked_range(
        query.repo.as_deref(),
        query.agent.as_deref(),
        query.from,
        query.to,
    )?;
    let filter = CommandBaselineFilter {
        command_fingerprint: normalize_opt_string(query.command_fingerprint.as_deref()),
        host_profile_hash: normalize_opt_string(query.host_profile_hash.as_deref()),
        cache_state: normalize_opt_string(query.cache_state.as_deref()),
        branch_context: normalize_opt_string(query.branch_context.as_deref()),
    };
    let max_recent_samples = query
        .max_recent_samples
        .unwrap_or(DEFAULT_MAX_RECENT_SAMPLES);

    let result = state
        .baselines
        .query_command_baselines(&range, &filter, max_recent_samples)
        .await;
    state.json(result)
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
pub(super) async fn get_ci_baselines_handler(
    State(state): State<ApiState>,
    ApiQuery(query): ApiQuery<CiBaselinesQuery>,
) -> ApiResult<CiBaselinesResponse> {
    let range = checked_range(
        query.repo.as_deref(),
        query.agent.as_deref(),
        query.from,
        query.to,
    )?;
    let filter = CiBaselineFilter {
        check_name: normalize_opt_string(query.check_name.as_deref()),
        runner_label: normalize_opt_string(query.runner_label.as_deref()),
        branch_context: normalize_opt_string(query.branch_context.as_deref()),
        source: normalize_opt_string(query.source.as_deref()),
    };
    let max_recent_samples = query
        .max_recent_samples
        .unwrap_or(DEFAULT_MAX_RECENT_SAMPLES);

    let result = state
        .baselines
        .query_ci_baselines(&range, &filter, max_recent_samples)
        .await;
    state.json(result)
}
