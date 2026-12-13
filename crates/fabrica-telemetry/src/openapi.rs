use crate::http::{
    __path_health_handler, __path_ingest_events_handler, __path_ingest_metrics_handler,
    __path_ingest_ndjson_handler, __path_list_fleet_agents_handler, ApiErrorResponse,
};
use fabrica_core::config::LogLevel;
use fabrica_core::stage::StageId;
use fabrica_core::telemetry::{HostProfile, LogRecord, MetricKind, MetricRecord, WorkflowId};
use fabrica_core::telemetry_api::{
    FleetAgentStatus, FleetAgentView, FleetAgentsResponse, HealthResponse, IngestEventsRequest,
    IngestMetricsRequest, IngestResponse, RepoSyncStatus,
};
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{Modify, OpenApi};

struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearer_auth",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .description(Some(
                        "Bearer token authentication (FABRICA_TELEMETRY_INGEST_TOKEN for /v1/ingest/*, \
                         FABRICA_TELEMETRY_READ_TOKEN for read-only /v1/* routes)",
                    ))
                    .build(),
            ),
        );
    }
}

/// Deterministic `OpenAPI` 3.1.0 specification for the Fabrica Telemetry API (ADR 0009 Section 2).
#[derive(OpenApi)]
#[openapi(
    info(
        title = "Fabrica Telemetry API",
        version = "1.0.0",
        description = "Observability ingestion, health, and read-only fleet/analytics API for Fabrica (ADRs 0007, 0008, 0009)."
    ),
    paths(
        health_handler,
        ingest_events_handler,
        ingest_metrics_handler,
        ingest_ndjson_handler,
        list_fleet_agents_handler,
    ),
    components(
        schemas(
            ApiErrorResponse,
            FleetAgentStatus,
            FleetAgentView,
            FleetAgentsResponse,
            HealthResponse,
            HostProfile,
            IngestEventsRequest,
            IngestMetricsRequest,
            IngestResponse,
            LogLevel,
            LogRecord,
            MetricKind,
            MetricRecord,
            RepoSyncStatus,
            StageId,
            WorkflowId,
        )
    ),
    modifiers(&SecurityAddon),
    tags(
        (name = "health", description = "Service liveness and storage/reconciler status"),
        (name = "ingestion", description = "Idempotent telemetry event and metric ingestion"),
        (name = "fleet", description = "Live agent fleet liveness views")
    )
)]
pub struct TelemetryApiDoc;

/// Builds the live `OpenAPI` 3.1.0 specification object.
pub fn openapi_spec() -> utoipa::openapi::OpenApi {
    TelemetryApiDoc::openapi()
}

/// Renders the deterministic pretty-printed `OpenAPI` 3.1.0 JSON specification with a trailing newline.
pub fn openapi_json() -> String {
    let mut json = serde_json::to_string_pretty(&openapi_spec())
        .expect("TelemetryApiDoc serialization must be infallible");
    json.push('\n');
    json
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openapi_spec_is_version_3_1_0_and_deterministic() {
        let first = openapi_json();
        let second = openapi_json();
        assert_eq!(first, second);

        let parsed: serde_json::Value = serde_json::from_str(&first).expect("valid JSON");
        assert_eq!(parsed["openapi"], "3.1.0");
        assert!(parsed["paths"]["/v1/health"]["get"].is_object());
        assert!(parsed["paths"]["/v1/ingest/events"]["post"].is_object());
        assert!(parsed["paths"]["/v1/ingest/metrics"]["post"].is_object());
        assert!(parsed["paths"]["/v1/ingest/ndjson"]["post"].is_object());
        assert!(parsed["paths"]["/v1/fleet/agents"]["get"].is_object());
        assert!(parsed["components"]["securitySchemes"]["bearer_auth"].is_object());
    }
}
