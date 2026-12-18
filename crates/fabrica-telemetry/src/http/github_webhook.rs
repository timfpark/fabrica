use super::{ApiErrorResponse, ApiState};
use crate::webhook::{decode_webhook, normalize_delivery};
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use chrono::Utc;
use fabrica_core::pool::validate_repo_slug;
use fabrica_core::secret::SecretString;
use fabrica_core::webhook::{WebhookDelivery, WebhookDeliveryKey, WebhookInsert};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::error::Error;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore};
use uuid::Uuid;

const MAX_IN_FLIGHT: usize = 32;
const MAX_BYTES: usize = 1024 * 1024;
const REQUEST_BUDGET: Duration = Duration::from_secs(9);

/// Process-local diagnostics for the receiver owner, never served over HTTP.
#[derive(Debug, Default, Clone, Copy)]
pub struct WebhookOutcomeCounts {
    pub accepted: u64,
    pub duplicate: u64,
    pub ignored: u64,
    pub rejected: u64,
    pub failed: u64,
}

/// One shared read-only App. The allowlist maps (installation ID, repository ID)
/// to the exact canonical repository name, independently of REST discovery.
pub struct GitHubWebhookReceiver {
    app_id: NonZeroU64,
    pub(super) secret: SecretString,
    repositories: BTreeMap<(NonZeroU64, NonZeroU64), String>,
    drainer: Arc<Notify>,
    capacity: Semaphore,
    counts: Mutex<WebhookOutcomeCounts>,
}

impl GitHubWebhookReceiver {
    pub fn new(
        app_id: NonZeroU64,
        secret: SecretString,
        repositories: BTreeMap<(NonZeroU64, NonZeroU64), String>,
        drainer: Arc<Notify>,
    ) -> Result<Self, &'static str> {
        if secret.expose().trim().is_empty() {
            return Err("missing GitHub webhook secret");
        }
        if repositories.is_empty()
            || repositories
                .values()
                .any(|repo| validate_repo_slug(repo).is_err())
        {
            return Err("missing or invalid GitHub webhook repository allowlist");
        }
        Ok(Self {
            app_id,
            secret,
            repositories,
            drainer,
            capacity: Semaphore::new(MAX_IN_FLIGHT),
            counts: Mutex::default(),
        })
    }

    pub fn outcome_counts(&self) -> WebhookOutcomeCounts {
        *self.counts.lock().unwrap()
    }

    pub(crate) fn repositories(&self) -> impl Iterator<Item = &String> {
        self.repositories.values()
    }

    async fn receive(
        &self,
        state: &ApiState,
        request: Request,
    ) -> Result<Option<WebhookInsert>, Failure> {
        let _permit = self
            .capacity
            .try_acquire()
            .map_err(|_| Failure::Unavailable("overload"))?;
        let (parts, body) = request.into_parts();
        let headers = &parts.headers;
        let media = single(headers, "content-type").and_then(|s| s.parse::<mime::Mime>().ok());
        if headers.contains_key(header::CONTENT_ENCODING)
            || media.is_none_or(|m| m.essence_str() != "application/json")
        {
            return Err(Failure::Media);
        }
        if single(headers, "content-length")
            .and_then(|s| s.parse::<u64>().ok())
            .is_some_and(|size| size > MAX_BYTES as u64)
        {
            return Err(Failure::Oversized);
        }
        let bytes = to_bytes(body, MAX_BYTES).await.map_err(|err| {
            if err
                .source()
                .is_some_and(<dyn Error>::is::<http_body_util::LengthLimitError>)
            {
                Failure::Oversized
            } else {
                Failure::Malformed
            }
        })?;
        self.verify(headers, &bytes)?;
        let delivery_id = single(headers, "x-github-delivery")
            .filter(|s| s.len() == 36)
            .and_then(|s| Uuid::try_parse(s).ok())
            .ok_or(Failure::Malformed)?;
        let event = single(headers, "x-github-event").ok_or(Failure::Malformed)?;
        let Some(source) = decode_webhook(event, &bytes).map_err(|_| Failure::Malformed)? else {
            return Ok(None);
        };
        if self
            .repositories
            .get(&(source.installation_id, source.repository_id))
            != Some(&source.repo)
        {
            return Err(Failure::Forbidden);
        }
        let Some(receipt) = normalize_delivery(source).map_err(|_| Failure::Malformed)? else {
            return Ok(None);
        };
        let hint = receipt.wakeup.clone();
        let delivery = WebhookDelivery {
            key: WebhookDeliveryKey {
                app_id: self.app_id,
                delivery_id,
            },
            received_at: Utc::now(),
            receipt,
        };
        let result = state
            .store
            .insert_webhook(delivery)
            .await
            .map_err(|_| Failure::Unavailable("commit"))?;
        if result == WebhookInsert::Inserted {
            self.drainer.notify_one();
            state.event_hub.publish_wakeup(hint);
        }
        Ok(Some(result))
    }

    fn verify(&self, headers: &HeaderMap, bytes: &[u8]) -> Result<(), Failure> {
        let signature = single(headers, "x-hub-signature-256")
            .and_then(|s| s.strip_prefix("sha256="))
            .ok_or(Failure::Unauthorized)?;
        let mut expected = [0_u8; 32];
        hex::decode_to_slice(signature, &mut expected).map_err(|_| Failure::Unauthorized)?;
        let mut mac = Hmac::<Sha256>::new_from_slice(self.secret.expose().as_bytes())
            .expect("HMAC accepts any key length");
        mac.update(bytes);
        mac.verify_slice(&expected)
            .map_err(|_| Failure::Unauthorized)
    }
}

fn single<'a>(headers: &'a HeaderMap, name: &'static str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

enum Failure {
    Media,
    Oversized,
    Unauthorized,
    Malformed,
    Forbidden,
    Unavailable(&'static str),
}

/// Receive a signed delivery for the configured shared GitHub App.
///
/// Disabled by default. Sign the exact unencoded JSON bytes (at most 1 MiB).
/// Bearer tokens never authenticate deliveries. Acknowledgement does not wait for projection.
#[utoipa::path(
    post,
    path = "/v1/webhooks/github",
    tag = "webhooks",
    security(("github_webhook_hmac" = [])),
    params(
        ("X-Hub-Signature-256" = String, Header, description = "sha256= followed by the 64 hex digits of the HMAC-SHA256"),
        ("X-GitHub-Delivery" = String, Header, description = "Hyphenated delivery UUID"),
        ("X-GitHub-Event" = String, Header, description = "GitHub event matching the signed body"),
    ),
    request_body(content = Object, content_type = "application/json"),
    responses(
        (status = 202, description = "New receipt committed"),
        (status = 204, description = "Duplicate, ping or ignored action"),
        (status = 400, description = "Invalid delivery, event or body", body = ApiErrorResponse),
        (status = 401, description = "Missing or invalid signature", body = ApiErrorResponse),
        (status = 403, description = "Installation or repository not allowed", body = ApiErrorResponse),
        (status = 404, description = "Receiver disabled or paused", body = ApiErrorResponse),
        (status = 413, description = "Delivery exceeds 1 MiB", body = ApiErrorResponse),
        (status = 415, description = "Unencoded JSON required", body = ApiErrorResponse),
        (status = 503, description = "Overloaded, timed out or commit not confirmed", body = ApiErrorResponse),
    )
)]
pub(crate) async fn github_webhook_handler(
    State(state): State<ApiState>,
    Extension(receiver): Extension<Arc<GitHubWebhookReceiver>>,
    request: Request,
) -> Response {
    let result = tokio::time::timeout(REQUEST_BUDGET, receiver.receive(&state, request))
        .await
        .unwrap_or(Err(Failure::Unavailable("timeout")));
    {
        let mut counts = receiver.counts.lock().unwrap();
        match result {
            Ok(Some(WebhookInsert::Inserted)) => counts.accepted += 1,
            Ok(Some(WebhookInsert::Duplicate)) => counts.duplicate += 1,
            Ok(None) => counts.ignored += 1,
            Err(Failure::Unavailable(_)) => counts.failed += 1,
            Err(_) => counts.rejected += 1,
        }
    }
    let (status, code, message) = match result {
        Ok(Some(WebhookInsert::Inserted)) => return StatusCode::ACCEPTED.into_response(),
        Ok(_) => return StatusCode::NO_CONTENT.into_response(),
        Err(Failure::Media) => (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "invalid_body",
            "expected unencoded application/json",
        ),
        Err(Failure::Oversized) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_body",
            "webhook exceeds 1 MiB",
        ),
        Err(Failure::Unauthorized) => (
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid webhook signature",
        ),
        Err(Failure::Malformed) => (
            StatusCode::BAD_REQUEST,
            "invalid_delivery",
            "invalid webhook delivery",
        ),
        Err(Failure::Forbidden) => (
            StatusCode::FORBIDDEN,
            "forbidden",
            "webhook source not allowed",
        ),
        Err(Failure::Unavailable(reason)) => {
            (state.warning_sink)(serde_json::json!({
                "level": "warn", "event": "telemetry.webhook_failed", "reason": reason,
            }));
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "webhook receipt not confirmed",
            )
        }
    };
    (status, Json(ApiErrorResponse::new(code, message))).into_response()
}

#[cfg(test)]
mod tests;
