use super::auth::unauthorized_response;
use super::extract::{ApiQuery, invalid_query};
use super::{ApiErrorResponse, ApiState};
use crate::query::normalize_opt_string;
use crate::stream::{StreamFilter, StreamTopics, parse_last_event_id, spawn_sse_stream};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::response::{IntoResponse, Response, Sse};
use fabrica_core::pool::validate_repo_slug;
use serde::Deserialize;
use std::sync::Arc;
use utoipa::IntoParams;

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
pub(super) async fn stream_events_handler(
    State(state): State<ApiState>,
    headers: HeaderMap,
    ApiQuery(query): ApiQuery<StreamEventsQuery>,
) -> Response {
    let topics = match StreamTopics::parse(query.topics.as_deref()) {
        Ok(topics) => topics,
        Err(message) => return invalid_query(message),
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
            return invalid_query(
                "wakeups require exactly one owner/name repository and no agent filter",
            );
        };
        state.event_hub.spawn_wakeup_stream(
            repo,
            state.stream_heartbeat_interval,
            state.shutdown.clone(),
        )
    } else {
        let filter = StreamFilter {
            topics,
            repo: normalize_opt_string(query.repo.as_deref()),
            agent: normalize_opt_string(query.agent.as_deref()),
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
