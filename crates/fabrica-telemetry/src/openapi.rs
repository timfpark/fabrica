use crate::http::{
    ApiErrorResponse, agents, baselines, github_webhook, health, ingest, issues, kpis, reviews,
    stream,
};
use crate::kpis::active::{
    ActiveBucketUnit, ActiveContributor, ActiveSamples, ActiveThroughputBucket,
    ActiveThroughputSample, ActiveThroughputSeries,
};
use crate::kpis::quality::{
    QualityBucket, QualityRate, QualitySample, QualitySamples, QualitySeries, QualitySignal,
};
use crate::stream::{
    FleetUpdatedEvent, LifecycleUpdatedEvent, StreamHeartbeatEvent, StreamResyncRequiredEvent,
    TelemetryStreamEvent,
};
use fabrica_core::config::LogLevel;
use fabrica_core::escalations::{
    FleetEscalationPage, FleetEscalationState, FleetEscalationSummary,
};
use fabrica_core::quality::{FailureOrigin, QualityContributor, QualityObservation, QualityState};
use fabrica_core::stage::StageId;
use fabrica_core::telemetry::{
    HostProfile, LogRecord, MetricKind, MetricRecord, RevisionStatus, RunnerRevision, UpdateMode,
    UpdateObservation, WorkflowId,
};
use fabrica_core::telemetry_api::{
    ActiveWorkSummary, AgentActivityResponse, AgentActivityTotals, AgentIssueRole,
    AgentIssueWorkItem, AgentRepoActivitySummary, AgentRoleFilter, AgentRosterSummary,
    AgentsSummaryResponse, CiBaselineGroup, CiBaselineSample, CiBaselinesResponse,
    CommandBaselineGroup, CommandBaselineSample, CommandBaselinesResponse, ConwipCapacitySummary,
    DurationDistribution, FleetAgentStatus, FleetAgentView, FleetAgentsResponse,
    FollowupDiscoveryOutcome, FollowupFilingOutcome, FollowupSummary, HealthResponse,
    IngestEventsRequest, IngestMetricsRequest, IngestResponse, IssueEscalationFilter,
    IssueFollowups, IssueLifecycleStatus, IssueLifecycleSummary, IssueLoopSummary,
    IssueTimelineResponse, IssuesListResponse, KpisSummaryResponse, LocksHealthResponse,
    PhaseBreakdownSummary, PhaseBucket, PhaseSpan, RepoConwipCapacity, RepoSyncStatus,
    ReviewEffectivenessGroup, ReviewsEffectivenessResponse, SpanPassKind, StageBreakdownItem,
    StoredTelemetryEvent, ThroughputBucket, ThroughputBucketUnit, ThroughputSeriesResponse,
    TimelineEntry, TimelineEntrySource, TopologyEdgeKind, TopologyLoopKind, WorkflowLoopCycleItem,
    WorkflowTransitionItem,
};
use fabrica_core::webhook::GitHubWakeup;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{Modify, OpenApi};

struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "github_webhook_hmac",
            SecurityScheme::ApiKey(ApiKey::Header(ApiKeyValue::with_description(
                "X-Hub-Signature-256",
                "Per-delivery sha256=<hex HMAC-SHA256 of the exact request body>. Never send the App secret.",
            ))),
        );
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
        description = "Observability ingestion, optional GitHub App webhooks, health, and read-only fleet/analytics API for Fabrica (ADRs 0007, 0008, 0009, 0024)."
    ),
    paths(
        health::health_handler,
        github_webhook::github_webhook_handler,
        ingest::ingest_events_handler,
        ingest::ingest_metrics_handler,
        ingest::ingest_ndjson_handler,
        agents::list_fleet_agents_handler,
        agents::list_fleet_escalations_handler,
        agents::list_agents_handler,
        agents::get_agent_activity_handler,
        issues::list_issues_handler,
        issues::get_issue_timeline_handler,
        kpis::get_kpis_summary_handler,
        kpis::get_kpis_conwip_handler,
        kpis::get_kpis_throughput_handler,
        kpis::get_active_throughput_handler,
        kpis::get_quality_handler,
        health::get_locks_health_handler,
        reviews::get_reviews_effectiveness_handler,
        baselines::get_command_baselines_handler,
        baselines::get_ci_baselines_handler,
        stream::stream_events_handler,
    ),
    components(
        schemas(
            ActiveBucketUnit,
            QualityBucket,
            QualityRate,
            QualitySample,
            QualitySamples,
            QualitySeries,
            QualitySignal,
            QualityContributor,
            QualityObservation,
            QualityState,
            FailureOrigin,
            ActiveContributor,
            ActiveSamples,
            ActiveThroughputBucket,
            ActiveThroughputSample,
            ActiveThroughputSeries,
            fabrica_core::active_throughput::Merger,
            ActiveWorkSummary,
            AgentActivityResponse,
            AgentActivityTotals,
            AgentIssueRole,
            AgentIssueWorkItem,
            AgentRepoActivitySummary,
            AgentRoleFilter,
            AgentRosterSummary,
            AgentsSummaryResponse,
            ApiErrorResponse,
            CiBaselineGroup,
            CiBaselineSample,
            CiBaselinesResponse,
            CommandBaselineGroup,
            CommandBaselineSample,
            CommandBaselinesResponse,
            ConwipCapacitySummary,
            DurationDistribution,
            FleetAgentStatus,
            FleetAgentView,
            FleetAgentsResponse,
            FleetEscalationPage,
            FleetEscalationState,
            FleetEscalationSummary,
            FleetUpdatedEvent,
            FollowupDiscoveryOutcome,
            FollowupFilingOutcome,
            FollowupSummary,
            RevisionStatus,
            RunnerRevision,
            UpdateMode,
            UpdateObservation,
            GitHubWakeup,
            HealthResponse,
            HostProfile,
            IngestEventsRequest,
            IngestMetricsRequest,
            IngestResponse,
            IssueEscalationFilter,
            IssueFollowups,
            IssueLifecycleStatus,
            IssueLifecycleSummary,
            IssueLoopSummary,
            IssueTimelineResponse,
            IssuesListResponse,
            KpisSummaryResponse,
            LifecycleUpdatedEvent,
            LocksHealthResponse,
            LogLevel,
            LogRecord,
            MetricKind,
            MetricRecord,
            PhaseBreakdownSummary,
            PhaseBucket,
            PhaseSpan,
            RepoConwipCapacity,
            RepoSyncStatus,
            ReviewEffectivenessGroup,
            ReviewsEffectivenessResponse,
            SpanPassKind,
            StageBreakdownItem,
            StageId,
            StoredTelemetryEvent,
            StreamHeartbeatEvent,
            StreamResyncRequiredEvent,
            TelemetryStreamEvent,
            ThroughputBucket,
            ThroughputBucketUnit,
            ThroughputSeriesResponse,
            TimelineEntry,
            TimelineEntrySource,
            TopologyEdgeKind,
            TopologyLoopKind,
            WorkflowId,
            WorkflowLoopCycleItem,
            WorkflowTransitionItem,
        )
    ),
    modifiers(&SecurityAddon),
    tags(
        (name = "health", description = "Service liveness and storage/reconciler status"),
        (name = "webhooks", description = "Opt-in signed GitHub App deliveries"),
        (name = "ingestion", description = "Idempotent telemetry event and metric ingestion"),
        (name = "fleet", description = "Live agent fleet liveness views"),
        (name = "agents", description = "Cross-repo and single-repo agent roster and activity drill-down"),
        (name = "issues", description = "Tracked issue lifecycles and unified runner + GitHub timelines"),
        (name = "kpis", description = "Engineering system KPIs, phase breakdowns, escalations, AI spend, and CONWIP"),
        (name = "locks", description = "Backlog lock acquisition, contention, staleness, and wait/hold distributions"),
        (name = "reviews", description = "Peer review effectiveness grouped by author and reviewer models"),
        (name = "baselines", description = "Rolling pre-merge and post-merge command and CI duration baselines"),
        (name = "stream", description = "Server-Sent Events (SSE) with bounded dashboard replay or live-only GitHub wakeups")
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
        assert!(parsed["paths"]["/v1/agents"]["get"].is_object());
        assert!(parsed["paths"]["/v1/agents/{agent}/activity"]["get"].is_object());
        assert!(parsed["paths"]["/v1/issues"]["get"].is_object());
        let escalation = parsed["paths"]["/v1/issues"]["get"]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .find(|param| param["name"] == "escalation")
            .expect("Issues escalation filter");
        assert_eq!(escalation["required"], false);
        assert_eq!(
            escalation["schema"]["$ref"],
            "#/components/schemas/IssueEscalationFilter"
        );
        assert_eq!(
            parsed["components"]["schemas"]["IssueEscalationFilter"]["enum"],
            serde_json::json!(["outstanding"])
        );
        assert!(parsed["paths"]["/v1/issues/{issue_number}/timeline"]["get"].is_object());
        let schemas = &parsed["components"]["schemas"];
        let timeline = &schemas["IssueTimelineResponse"];
        let requeue = "post_escalation_requeue_ms";
        assert_eq!(timeline["properties"][requeue]["type"], "integer");
        assert!(
            !timeline["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|key| key == requeue)
        );
        assert!(
            schemas["IssueLifecycleSummary"]["properties"]
                .get(requeue)
                .is_none()
        );
        assert!(parsed["paths"]["/v1/kpis/summary"]["get"].is_object());
        let conwip = &parsed["paths"]["/v1/kpis/conwip"]["get"];
        assert_eq!(conwip["parameters"].as_array().unwrap().len(), 1);
        assert_eq!(conwip["parameters"][0]["name"], "repo");
        assert_eq!(conwip["parameters"][0]["required"], false);
        assert_eq!(
            conwip["responses"]["200"]["content"]["application/json"]["schema"],
            schemas["KpisSummaryResponse"]["properties"]["conwip_capacity"]
        );
        assert!(parsed["paths"]["/v1/kpis/throughput"]["get"].is_object());
        assert!(parsed["paths"]["/v1/locks/health"]["get"].is_object());
        assert!(parsed["paths"]["/v1/reviews/effectiveness"]["get"].is_object());
        assert!(parsed["paths"]["/v1/baselines/commands"]["get"].is_object());
        assert!(parsed["paths"]["/v1/baselines/ci"]["get"].is_object());
        assert!(parsed["paths"]["/v1/stream/events"]["get"].is_object());
        assert!(parsed["components"]["schemas"]["AgentsSummaryResponse"].is_object());
        assert!(parsed["components"]["schemas"]["AgentActivityResponse"].is_object());
        assert!(parsed["components"]["schemas"]["DurationDistribution"].is_object());
        assert!(parsed["components"]["schemas"]["ActiveWorkSummary"].is_object());
        assert!(parsed["components"]["schemas"]["ConwipCapacitySummary"].is_object());
        assert!(parsed["components"]["schemas"]["RepoConwipCapacity"].is_object());
        assert!(parsed["components"]["schemas"]["PhaseBreakdownSummary"].is_object());
        let phases = &schemas["PhaseBreakdownSummary"];
        for field in ["copilot_llm_ms", "local_checks_ms"] {
            assert_eq!(
                phases["properties"][field]["$ref"],
                "#/components/schemas/DurationDistribution"
            );
            assert!(
                !phases["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|key| key == field)
            );
        }
        for field in [
            "first_pass_active_agent_execution_ms",
            "first_pass_remote_ci_wait_ms",
            "first_pass_peer_review_queue_wait_ms",
            "rework_active_agent_execution_ms",
            "rework_remote_ci_wait_ms",
            "rework_peer_review_queue_wait_ms",
        ] {
            assert!(
                parsed["components"]["schemas"]["PhaseBreakdownSummary"]["properties"][field]
                    .is_object(),
                "PhaseBreakdownSummary missing Option A property {field}"
            );
        }
        for field in [
            "rework_active_agent_execution_ms",
            "rework_remote_ci_wait_ms",
            "rework_peer_review_queue_wait_ms",
        ] {
            assert!(
                parsed["components"]["schemas"]["IssueLifecycleSummary"]["properties"][field]
                    .is_object(),
                "IssueLifecycleSummary missing Option A property {field}"
            );
        }
        assert!(parsed["components"]["schemas"]["KpisSummaryResponse"].is_object());
        assert!(parsed["components"]["schemas"]["SpanPassKind"].is_object());
        for field in ["pass_kind", "loop_id", "loop_cycle"] {
            assert!(
                parsed["components"]["schemas"]["PhaseSpan"]["properties"][field].is_object(),
                "PhaseSpan missing ADR 0017 property {field}"
            );
        }
        assert!(parsed["components"]["schemas"]["ThroughputBucketUnit"].is_object());
        assert!(parsed["components"]["schemas"]["ThroughputBucket"].is_object());
        assert!(parsed["components"]["schemas"]["ThroughputSeriesResponse"].is_object());
        assert!(parsed["components"]["schemas"]["LocksHealthResponse"].is_object());
        assert!(parsed["components"]["schemas"]["ReviewsEffectivenessResponse"].is_object());
        assert!(parsed["components"]["schemas"]["CommandBaselinesResponse"].is_object());
        assert!(parsed["components"]["schemas"]["CiBaselinesResponse"].is_object());
        assert!(parsed["components"]["schemas"]["FleetUpdatedEvent"].is_object());
        assert!(parsed["components"]["schemas"]["LifecycleUpdatedEvent"].is_object());
        assert!(parsed["components"]["schemas"]["TelemetryStreamEvent"].is_object());
        assert!(parsed["components"]["schemas"]["StreamHeartbeatEvent"].is_object());
        assert!(parsed["components"]["schemas"]["StreamResyncRequiredEvent"].is_object());
        assert!(parsed["components"]["securitySchemes"]["bearer_auth"].is_object());
    }
}
