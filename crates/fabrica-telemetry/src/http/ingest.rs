use super::extract::{ApiJson, ApiResult, ApiText};
use super::{ApiErrorResponse, ApiState, ApiStateInner};
use crate::ingestion::{RejectionCounts, RejectionReason};
use axum::extract::State;
use fabrica_core::telemetry_api::{IngestEventsRequest, IngestMetricsRequest, IngestResponse};
use serde::de::{self, DeserializeOwned, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

fn deserialize_raw_batch_envelope<'de, D>(
    deserializer: D,
    field_name: &'static str,
) -> Result<Vec<Box<RawValue>>, D::Error>
where
    D: Deserializer<'de>,
{
    struct EnvelopeVisitor(&'static str);

    impl<'de> Visitor<'de> for EnvelopeVisitor {
        type Value = Vec<Box<RawValue>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                formatter,
                "a JSON object containing a required `{}` array",
                self.0
            )
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut items: Option<Vec<Box<RawValue>>> = None;
            while let Some(key) = map.next_key::<String>()? {
                if key == self.0 {
                    if items.is_some() {
                        return Err(de::Error::duplicate_field(self.0));
                    }
                    items = Some(map.next_value()?);
                } else {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
            items.ok_or_else(|| de::Error::missing_field(self.0))
        }
    }

    deserializer.deserialize_map(EnvelopeVisitor(field_name))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum IngestEndpoint {
    Events,
    Metrics,
    Ndjson,
}

#[derive(Default)]
pub(super) struct RejectionWindow {
    last_warning: Option<Instant>,
    pending: RejectionCounts,
}

impl RejectionWindow {
    pub(super) fn record(
        &mut self,
        now: Instant,
        counts: RejectionCounts,
    ) -> Option<RejectionCounts> {
        if counts.is_empty() {
            return None;
        }
        self.pending.merge(counts);
        if self
            .last_warning
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(60))
        {
            return None;
        }
        self.last_warning = Some(now);
        Some(std::mem::take(&mut self.pending))
    }
}

pub(super) type RejectionWindows = Mutex<BTreeMap<IngestEndpoint, RejectionWindow>>;

impl ApiStateInner {
    fn record_rejections(&self, endpoint: IngestEndpoint, counts: RejectionCounts) {
        if counts.is_empty() {
            return;
        }
        let summary = self
            .rejection_windows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(endpoint)
            .or_default()
            .record(Instant::now(), counts);
        if let Some(reasons) = summary {
            (self.warning_sink)(serde_json::json!({
                "level": "warn",
                "event": "telemetry.ingest_rejected",
                "endpoint": endpoint,
                "reasons": reasons,
            }));
        }
    }
}

fn deserialize_batch_items<T: DeserializeOwned>(
    items: Vec<Box<RawValue>>,
) -> (Vec<T>, RejectionCounts) {
    let mut parsed = Vec::with_capacity(items.len());
    let mut rejected = RejectionCounts::default();
    for item in items {
        match serde_json::from_str::<T>(item.get()) {
            Ok(record) => parsed.push(record),
            Err(_) => rejected.add(RejectionReason::Deserialization, 1),
        }
    }
    (parsed, rejected)
}

/// Outer JSON envelope for `POST /v1/ingest/events` so per-item deserialization failures
/// are isolated and counted in [`IngestResponse::rejected`] instead of failing the batch.
pub(super) struct RawIngestEventsRequest {
    events: Vec<Box<RawValue>>,
}

impl<'de> Deserialize<'de> for RawIngestEventsRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Self {
            events: deserialize_raw_batch_envelope(deserializer, "events")?,
        })
    }
}

/// Ingests a batch of structured Fabrica runner log events idempotently by `event_id`.
#[utoipa::path(
    post,
    path = "/v1/ingest/events",
    tag = "ingestion",
    security(("bearer_auth" = [])),
    request_body = IngestEventsRequest,
    responses(
        (status = 200, description = "Batch processed", body = IngestResponse),
        (status = 400, description = "Malformed JSON body", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 413, description = "Request body exceeds maximum size", body = ApiErrorResponse),
        (status = 415, description = "Unsupported Content-Type; expected application/json", body = ApiErrorResponse),
        (status = 422, description = "Invalid JSON payload schema", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(super) async fn ingest_events_handler(
    State(state): State<ApiState>,
    ApiJson(payload): ApiJson<RawIngestEventsRequest>,
) -> ApiResult<IngestResponse> {
    let (events, mut rejected) = deserialize_batch_items(payload.events);
    let result = state
        .ingestion
        .ingest_events_counted(IngestEventsRequest { events }, &mut rejected)
        .await;
    state.record_rejections(IngestEndpoint::Events, rejected);
    state.json(result)
}

/// Outer JSON envelope for `POST /v1/ingest/metrics` so per-item deserialization failures
/// are isolated and counted in [`IngestResponse::rejected`] instead of failing the batch.
pub(super) struct RawIngestMetricsRequest {
    metrics: Vec<Box<RawValue>>,
}

impl<'de> Deserialize<'de> for RawIngestMetricsRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Self {
            metrics: deserialize_raw_batch_envelope(deserializer, "metrics")?,
        })
    }
}

/// Ingests a batch of Fabrica metric samples idempotently by `event_id`.
#[utoipa::path(
    post,
    path = "/v1/ingest/metrics",
    tag = "ingestion",
    security(("bearer_auth" = [])),
    request_body = IngestMetricsRequest,
    responses(
        (status = 200, description = "Batch processed", body = IngestResponse),
        (status = 400, description = "Malformed JSON body", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 413, description = "Request body exceeds maximum size", body = ApiErrorResponse),
        (status = 415, description = "Unsupported Content-Type; expected application/json", body = ApiErrorResponse),
        (status = 422, description = "Invalid JSON payload schema", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(super) async fn ingest_metrics_handler(
    State(state): State<ApiState>,
    ApiJson(payload): ApiJson<RawIngestMetricsRequest>,
) -> ApiResult<IngestResponse> {
    let (metrics, mut rejected) = deserialize_batch_items(payload.metrics);
    let result = state
        .ingestion
        .ingest_metrics_counted(IngestMetricsRequest { metrics }, &mut rejected)
        .await;
    state.record_rejections(IngestEndpoint::Metrics, rejected);
    state.json(result)
}

/// Ingests newline-delimited JSON (`stderr` NDJSON) runner events idempotently by `event_id`.
#[utoipa::path(
    post,
    path = "/v1/ingest/ndjson",
    tag = "ingestion",
    security(("bearer_auth" = [])),
    request_body(content = String, content_type = "application/x-ndjson"),
    responses(
        (status = 200, description = "NDJSON stream processed", body = IngestResponse),
        (status = 400, description = "Invalid UTF-8 request body", body = ApiErrorResponse),
        (status = 401, description = "Unauthorized", body = ApiErrorResponse),
        (status = 413, description = "Request body exceeds maximum size", body = ApiErrorResponse),
        (status = 500, description = "Storage error", body = ApiErrorResponse)
    )
)]
pub(super) async fn ingest_ndjson_handler(
    State(state): State<ApiState>,
    ApiText(body): ApiText,
) -> ApiResult<IngestResponse> {
    let mut rejected = RejectionCounts::default();
    let result = state
        .ingestion
        .ingest_ndjson_counted(&body, &mut rejected)
        .await;
    state.record_rejections(IngestEndpoint::Ndjson, rejected);
    state.json(result)
}
