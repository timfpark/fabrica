use super::ApiStateInner;
use crate::query::{normalized_range, validate_time_range};
use axum::Json;
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry_api::{TelemetryStoreError, TimeRangeQuery};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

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

pub(super) async fn v1_not_found_handler() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(ApiErrorResponse::new(
            "not_found",
            "requested endpoint does not exist",
        )),
    )
}

pub(super) type ApiResult<T> = Result<Json<T>, Response>;

impl ApiStateInner {
    pub(super) fn json<T>(&self, result: Result<T, TelemetryStoreError>) -> ApiResult<T> {
        result
            .map(Json)
            .map_err(|err| store_error_response(&self.redactor, &err))
    }
}

pub(super) fn store_error_response(
    redactor: &SecretRedactor,
    err: &TelemetryStoreError,
) -> Response {
    let (status, code) = match err {
        TelemetryStoreError::Validation(_) => (StatusCode::BAD_REQUEST, "validation_error"),
        TelemetryStoreError::Connection(_)
        | TelemetryStoreError::Migration(_)
        | TelemetryStoreError::Query(_) => (StatusCode::INTERNAL_SERVER_ERROR, "storage_error"),
    };
    let message = redactor.redact(&err.to_string());
    (status, Json(ApiErrorResponse::new(code, message))).into_response()
}

/// Custom query extractor returning JSON [`ApiErrorResponse`] (`invalid_query`) on rejection.
pub(super) struct ApiQuery<T>(pub(super) T);

impl<S, T> FromRequestParts<S> for ApiQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(value)) => Ok(Self(value)),
            Err(err) => Err(invalid_query(err.body_text())),
        }
    }
}

/// Custom path extractor returning JSON [`ApiErrorResponse`] (`invalid_path`) on rejection.
pub(super) struct ApiPath<T>(pub(super) T);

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
pub(super) struct ApiJson<T>(pub(super) T);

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
pub(super) struct ApiText(pub(super) String);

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

pub(super) fn invalid_query(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(ApiErrorResponse::new("invalid_query", message)),
    )
        .into_response()
}

pub(super) fn checked_range(
    repo: Option<&str>,
    agent: Option<&str>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
) -> Result<TimeRangeQuery, Response> {
    validate_time_range(from, to)
        .map_err(|_| invalid_query("`from` timestamp must be less than or equal to `to`"))?;
    Ok(normalized_range(repo, agent, from, to))
}
