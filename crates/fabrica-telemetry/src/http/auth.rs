use super::{ApiErrorResponse, ApiState};
use axum::Json;
use axum::extract::{Request, State};
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use fabrica_core::secret::SecretString;
use sha2::{Digest, Sha256};
use std::net::SocketAddr;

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
    pub(super) read_token_configured: bool,
}

impl ResolvedAuthPolicy {
    pub fn ingest_token_required(&self) -> bool {
        self.ingest_token.is_some()
    }

    pub fn read_token_required(&self) -> bool {
        self.read_token.is_some()
    }

    pub(super) fn verify_ingest_bearer(&self, header_value: Option<&str>) -> bool {
        verify_optional_bearer(self.ingest_token.as_ref(), header_value)
    }

    pub(super) fn verify_read_bearer(&self, header_value: Option<&str>) -> bool {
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

pub(super) async fn require_ingest_auth(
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

pub(super) async fn require_read_auth(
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

pub(super) fn unauthorized_response() -> Response {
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
