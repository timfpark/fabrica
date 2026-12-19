use super::extract::store_error_response;
use super::ingest::RejectionWindow;
use super::*;
use crate::ingestion::{RejectionCounts, RejectionReason};
use crate::test_support::{InMemoryTelemetryStore, sample_heartbeat_event};
use axum::body::{Body, to_bytes};
use axum::http::{Method, StatusCode, header};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use fabrica_core::secret::SecretString;
use fabrica_core::stage::Stage;
use fabrica_core::telemetry::RunnerState;
use fabrica_core::telemetry_api::{
    AgentActivityResponse, AgentsSummaryResponse, FleetAgentsResponse, HealthResponse,
    IngestEventsRequest, IngestResponse, IssueTimelineResponse, IssuesListResponse,
    KpisSummaryResponse, LocksHealthResponse, TelemetryStoreError, ThroughputBucketUnit,
    ThroughputSeriesResponse,
};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::time::Instant;
use tower::ServiceExt;

fn loopback_addr() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080)
}

fn non_loopback_addr() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8080)
}

#[test]
fn auth_policy_enforces_adr0007_and_adr0008_rules() {
    // 1. Loopback default with no tokens -> allowed, both unauthenticated
    let policy = TelemetryAuthConfig::default()
        .resolve(loopback_addr())
        .expect("loopback default should succeed");
    assert!(!policy.ingest_token_required());
    assert!(!policy.read_token_required());

    // 2. Non-loopback without tokens and without --allow-insecure-no-auth -> refused
    let err = TelemetryAuthConfig::default()
        .resolve(non_loopback_addr())
        .expect_err("non-loopback without tokens must fail");
    assert!(matches!(
        err,
        TelemetryApiError::InsecureNonLoopbackBind { .. }
    ));

    // 3. Non-loopback with read token only (no ingest token) -> refused
    let err = TelemetryAuthConfig {
        ingest_token: None,
        read_token: Some(SecretString::new("read-secret")),
        allow_insecure_no_auth: false,
    }
    .resolve(non_loopback_addr())
    .expect_err("non-loopback without ingest token must fail");
    assert!(matches!(
        err,
        TelemetryApiError::InsecureNonLoopbackBind { .. }
    ));

    // 4. Non-loopback with ingest token only -> read falls back to ingest token
    let policy = TelemetryAuthConfig {
        ingest_token: Some(SecretString::new("ingest-secret")),
        read_token: None,
        allow_insecure_no_auth: false,
    }
    .resolve(non_loopback_addr())
    .expect("non-loopback with ingest token should succeed");
    assert!(policy.verify_ingest_bearer(Some("Bearer ingest-secret")));
    assert!(policy.verify_read_bearer(Some("Bearer ingest-secret")));
    assert!(!policy.verify_read_bearer(None));

    // 5. ADR 0008 amendment: --allow-insecure-no-auth + ingest token + unset read token ->
    //    read is unauthenticated while ingest still requires ingest_token
    let policy = TelemetryAuthConfig {
        ingest_token: Some(SecretString::new("ingest-secret")),
        read_token: None,
        allow_insecure_no_auth: true,
    }
    .resolve(non_loopback_addr())
    .expect("allow-insecure-no-auth should succeed");
    assert!(policy.ingest_token_required());
    assert!(!policy.read_token_required());
    assert!(!policy.verify_ingest_bearer(None));
    assert!(policy.verify_ingest_bearer(Some("Bearer ingest-secret")));
    assert!(policy.verify_read_bearer(None));
}

#[tokio::test]
async fn router_handles_health_ingest_fleet_auth_and_404() {
    let store: Arc<dyn TelemetryStore> = Arc::new(InMemoryTelemetryStore::new());
    let auth = TelemetryAuthConfig {
        ingest_token: Some(SecretString::new("ingest-tok")),
        read_token: Some(SecretString::new("read-tok")),
        allow_insecure_no_auth: false,
    }
    .resolve(non_loopback_addr())
    .expect("valid auth");

    let app = build_telemetry_router(
        store,
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::new(),
        TelemetryServerConfig {
            auth,
            ui_enabled: true,
            ..TelemetryServerConfig::default()
        },
    );

    // 1. GET /v1/health is unauthenticated
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let health: HealthResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(health.status, "ok");
    assert_eq!(health.storage_backend, "in-memory");

    // 2. Unauthorized ingest returns 401
    let now = Utc::now();
    let hb = sample_heartbeat_event(
        "hb-1",
        "octo/demo",
        "agent-a[bot]",
        "run-1",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(now - ChronoDuration::seconds(10)),
        30,
        now,
    );
    let ingest_body = serde_json::to_vec(&IngestEventsRequest { events: vec![hb] }).unwrap();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/ingest/events")
                .header("content-type", "application/json")
                .body(Body::from(ingest_body.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 3. Authorized ingest succeeds
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/ingest/events")
                .header("content-type", "application/json")
                .header("authorization", "Bearer ingest-tok")
                .body(Body::from(ingest_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let ingest_res: IngestResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(ingest_res.accepted, 1);

    // 4. Read route rejects ingest token when distinct read token is configured
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/fleet/agents")
                .header("authorization", "Bearer ingest-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 5. Read route succeeds with read token
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/fleet/agents?repo=octo/demo")
                .header("authorization", "Bearer read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let fleet: FleetAgentsResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(fleet.agents.len(), 1);
    assert_eq!(fleet.agents[0].agent, "agent-a[bot]");

    // 6. Unknown /v1/* route returns JSON 404
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/does-not-exist")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let err_json: ApiErrorResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(err_json.error, "not_found");

    // 7. GET /v1/agents requires read token and returns roster
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/agents")
                .header("authorization", "Bearer ingest-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/agents")
                .header("authorization", "Bearer read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let roster: AgentsSummaryResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(roster.agents.len(), 1);
    assert_eq!(roster.agents[0].agent, "agent-a[bot]");

    // 8. GET /v1/agents/{agent}/activity decodes RFC 3986 percent-encoded [bot] segment
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/agents/agent-a%5Bbot%5D/activity")
                .header("authorization", "Bearer read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let activity: AgentActivityResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(activity.agent, "agent-a[bot]");
    assert_eq!(activity.fleet_states.len(), 1);

    // 9. Inverted time range returns 400 invalid_query
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/v1/agents?from=2026-12-12T12:00:00Z&to=2026-12-11T12:00:00Z")
                .header("authorization", "Bearer read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let err_json: ApiErrorResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(err_json.error, "invalid_query");
}

#[tokio::test]
async fn read_queries_preserve_filter_and_validation_boundaries() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let heartbeat = sample_heartbeat_event(
        "filter-heartbeat",
        "octo/demo",
        "agent-a",
        "run-1",
        RunnerState::Active,
        Some(Stage::Implementation),
        None,
        30,
        Utc::now(),
    );
    TelemetryIngestionService::new(store.clone())
        .ingest_events(IngestEventsRequest {
            events: vec![heartbeat],
        })
        .await
        .unwrap();
    let app = build_telemetry_router(
        store,
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig::default(),
    );
    for (uri, expected) in [
        ("/v1/fleet/agents?repo=%20&agent=%20", 1),
        (
            "/v1/fleet/agents?repo=%20octo/demo%20&agent=%20agent-a%20",
            1,
        ),
        ("/v1/fleet/agents?repo=octo/other&agent=%20", 0),
        ("/v1/fleet/agents?repo=%20&agent=agent-b", 0),
    ] {
        let response = app
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let fleet: FleetAgentsResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(fleet.agents.len(), expected, "{uri}");
    }

    for (uri, code) in [
        ("/v1/issues?cursor=not-a-cursor", "validation_error"),
        ("/v1/issues?limit=invalid", "invalid_query"),
        (
            "/v1/issues?from=2026-12-12T00:00:00Z&to=2026-12-11T00:00:00Z",
            "validation_error",
        ),
        (
            "/v1/agents/agent-a/activity?from=2026-12-12T00:00:00Z&to=2026-12-11T00:00:00Z",
            "invalid_query",
        ),
        ("/v1/kpis/active-throughput?agent=%20", "validation_error"),
    ] {
        let response = app
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let error: ApiErrorResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(error.error, code, "{uri}");
    }
}

#[tokio::test]
async fn agents_routes_return_json_error_on_malformed_query_and_path_params() {
    let store: Arc<dyn TelemetryStore> = Arc::new(InMemoryTelemetryStore::new());
    let policy = TelemetryAuthConfig {
        ingest_token: Some(SecretString::new("ingest-tok")),
        read_token: Some(SecretString::new("read-tok")),
        allow_insecure_no_auth: false,
    }
    .resolve(loopback_addr())
    .unwrap();

    let app = build_telemetry_router(
        store,
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig {
            auth: policy,
            ..Default::default()
        },
    );

    let cases = [
        ("/v1/agents?from=not-a-timestamp", "invalid_query"),
        ("/v1/agents?to=not-a-timestamp", "invalid_query"),
        ("/v1/agents/agent-a/activity?limit=abc", "invalid_query"),
        (
            "/v1/agents/agent-a/activity?from=not-a-timestamp",
            "invalid_query",
        ),
        (
            "/v1/agents/agent-a/activity?to=not-a-timestamp",
            "invalid_query",
        ),
        ("/v1/agents/%FF/activity", "invalid_path"),
        ("/v1/agents/%FF/activity?limit=abc", "invalid_path"),
    ];

    for (uri, expected_error) in cases {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 Bad Request for {uri}"
        );
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.starts_with("application/json"),
            "expected application/json Content-Type for {uri}, got {content_type:?}"
        );

        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let err: ApiErrorResponse = serde_json::from_slice(&body).unwrap_or_else(|parse_err| {
            panic!("expected JSON ApiErrorResponse for {uri}: {parse_err}")
        });
        assert_eq!(err.error, expected_error, "unexpected error code for {uri}");
        assert!(
            !err.message.trim().is_empty(),
            "expected non-empty error message for {uri}"
        );
    }
}

#[tokio::test]
async fn issues_and_timeline_routes_enforce_auth_validation_and_404() {
    use fabrica_core::telemetry_api::{IssueLifecycleStatus, IssueLifecycleSummary};

    let store = Arc::new(InMemoryTelemetryStore::new());
    let now = Utc::now();
    let make_summary =
        |issue_number: u64, status: IssueLifecycleStatus, updated_at: DateTime<Utc>| {
            IssueLifecycleSummary {
                repo: "octo/demo".to_string(),
                issue_number,
                issue_trace_id: format!("trace-demo-{issue_number}"),
                status,
                owner_agent: Some("agent-a[bot]".to_string()),
                pr_number: Some(issue_number + 10),
                issue_created_at: Some(now - ChronoDuration::minutes(30)),
                triage_completed_at: None,
                first_claimed_at: Some(now - ChronoDuration::minutes(20)),
                pr_opened_at: None,
                handoff_at: None,
                merged_at: None,
                closed_at: None,
                merged_by: None,
                lead_time_ms: None,
                cycle_time_ms: None,
                pre_claim_triage_wait_ms: 0,
                pre_claim_backlog_wait_ms: 600_000,
                active_agent_execution_ms: 0,
                remote_ci_wait_ms: 0,
                peer_review_queue_wait_ms: 0,
                human_wait_ms: 0,
                unattributed_gap_ms: 0,
                rework_ms: 0,
                rework_unavailable: false,
                rework_active_agent_execution_ms: 0,
                rework_remote_ci_wait_ms: 0,
                rework_peer_review_queue_wait_ms: 0,
                workflow: fabrica_core::telemetry::WorkflowId::default(),
                has_runner_telemetry: false,
                pre_claim_human_wait_ms: 0,
                first_pass_ms: 0,
                backward_loop_ms: 0,
                intra_phase_loop_ms: 0,
                backward_loop_cycles: 0,
                intra_phase_loop_cycles: 0,
                loop_breakdown: Vec::new(),
                rework_rounds: 0,
                review_rounds: 0,
                escalation_count: 0,
                total_ai_credits: 0.0,
                total_input_tokens: 0,
                total_output_tokens: 0,
                updated_at,
            }
        };
    for lc in [
        make_summary(
            7,
            IssueLifecycleStatus::InProgress,
            now - ChronoDuration::seconds(20),
        ),
        make_summary(
            8,
            IssueLifecycleStatus::AwaitingReview,
            now - ChronoDuration::seconds(10),
        ),
        make_summary(9, IssueLifecycleStatus::Escalated, now),
    ] {
        store.upsert_issue_lifecycle(&lc).await.unwrap();
    }

    let policy = TelemetryAuthConfig {
        ingest_token: Some(SecretString::new("ingest-tok")),
        read_token: Some(SecretString::new("read-tok")),
        allow_insecure_no_auth: false,
    }
    .resolve(loopback_addr())
    .unwrap();

    let app = build_telemetry_router(
        store,
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig {
            auth: policy,
            ..Default::default()
        },
    );

    // Unauthorized without read token
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/issues")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Valid single-status /v1/issues with read token
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/issues?repo=octo/demo&status=in_progress")
                .header("authorization", "Bearer read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let list: IssuesListResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(list.issues.len(), 1);
    assert_eq!(list.issues[0].issue_number, 7);

    // Multi-status and duplicate-token /v1/issues queries
    for uri in [
        "/v1/issues?repo=octo/demo&status=in_progress,awaiting_review",
        "/v1/issues?repo=octo/demo&status=in_progress,awaiting_review,in_progress",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "expected 200 for {uri}");
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let list: IssuesListResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            list.issues
                .iter()
                .map(|i| i.issue_number)
                .collect::<Vec<_>>(),
            vec![8, 7],
            "unexpected issues for {uri}"
        );
    }

    // Invalid or empty status query tokens return structured 400 JSON
    for uri in [
        "/v1/issues?status=not_a_status",
        "/v1/issues?status=",
        "/v1/issues?status=%20%20",
        "/v1/issues?status=in_progress,",
        "/v1/issues?status=,escalated",
        "/v1/issues?status=in_progress,,awaiting_review",
        "/v1/issues?status=in_progress,not_a_status",
        "/v1/issues?status=in_progress&status=escalated",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for {uri}"
        );
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let err: ApiErrorResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.error, "invalid_query", "unexpected error for {uri}");
    }

    // Timeline missing repo -> 400
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/issues/7/timeline")
                .header("authorization", "Bearer read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Timeline blank repo -> 400
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/issues/7/timeline?repo=%20%20")
                .header("authorization", "Bearer read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Timeline unknown issue -> 404
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/issues/999/timeline?repo=octo/demo")
                .header("authorization", "Bearer read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Timeline found -> 200
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/v1/issues/7/timeline?repo=octo/demo")
                .header("authorization", "Bearer read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let timeline: IssueTimelineResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(timeline.summary.issue_number, 7);
}

#[tokio::test]
async fn kpis_and_locks_routes_enforce_auth_and_validation() {
    let store: Arc<dyn TelemetryStore> = Arc::new(InMemoryTelemetryStore::new());
    let policy = TelemetryAuthConfig {
        ingest_token: Some(SecretString::new("ingest-tok")),
        read_token: Some(SecretString::new("read-tok")),
        allow_insecure_no_auth: false,
    }
    .resolve(loopback_addr())
    .unwrap();

    let app = build_telemetry_router(
        store,
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig {
            auth: policy,
            ..Default::default()
        },
    );

    // Unauthorized without token or with ingest token
    for uri in ["/v1/kpis/summary", "/v1/kpis/conwip", "/v1/locks/health"] {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("authorization", "Bearer ingest-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    // Inverted time range -> 400 invalid_query
    for uri in [
        "/v1/kpis/summary?from=2026-12-13T00:00:00Z&to=2026-12-12T00:00:00Z",
        "/v1/locks/health?from=2026-12-13T00:00:00Z&to=2026-12-12T00:00:00Z",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let err: ApiErrorResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.error, "invalid_query");
    }

    // Valid authorized requests return 200 with zeroed defaults on empty store
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/kpis/summary?repo=octo/demo")
                .header("authorization", "Bearer read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let kpis: KpisSummaryResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(kpis.merged_prs, 0);
    assert_eq!(kpis.credits_per_merge, None);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/kpis/conwip?repo=octo/demo")
                .header("authorization", "Bearer read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        serde_json::json!(kpis.conwip_capacity)
    );

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/v1/locks/health?repo=octo/demo")
                .header("authorization", "Bearer read-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let locks: LocksHealthResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(locks.acquisitions, 0);
    assert_eq!(locks.contention_rate, 0.0);
}

#[tokio::test]
async fn reviews_and_baselines_routes_enforce_auth_and_validation() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let policy = TelemetryAuthConfig {
        ingest_token: Some(SecretString::new("ingest-tok")),
        read_token: Some(SecretString::new("read-tok")),
        allow_insecure_no_auth: false,
    }
    .resolve(loopback_addr())
    .unwrap();

    let app = build_telemetry_router(
        store,
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig {
            auth: policy,
            ..Default::default()
        },
    );

    for uri in [
        "/v1/reviews/effectiveness",
        "/v1/baselines/commands",
        "/v1/baselines/ci",
    ] {
        // Missing token -> 401
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Ingest token rejected on read routes when distinct read token is configured -> 401
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("authorization", "Bearer ingest-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Empty store returns 200 with empty groups
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Inverted time window returns structured 400 JSON
        let inverted = format!("{uri}?from=2026-12-12T12:00:00Z&to=2026-12-11T12:00:00Z");
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&inverted)
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let err: ApiErrorResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.error, "invalid_query");
    }
}

#[tokio::test]
async fn fleet_stream_and_ingest_routes_return_json_error_on_extractor_rejections() {
    let store: Arc<dyn TelemetryStore> = Arc::new(InMemoryTelemetryStore::new());
    let policy = TelemetryAuthConfig {
        ingest_token: Some(SecretString::new("ingest-tok")),
        read_token: Some(SecretString::new("read-tok")),
        allow_insecure_no_auth: false,
    }
    .resolve(loopback_addr())
    .unwrap();

    let app = build_telemetry_router(
        store,
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig {
            auth: policy,
            ..Default::default()
        },
    );

    let query_and_path_cases = [
        ("/v1/fleet/agents?repo=a&repo=b", "invalid_query"),
        (
            "/v1/stream/events?topics=fleet&topics=events",
            "invalid_query",
        ),
        (
            "/v1/issues/not-a-number/timeline?repo=octo/demo",
            "invalid_path",
        ),
        ("/v1/issues/7/timeline?repo=a&repo=b", "invalid_query"),
        ("/v1/kpis/summary?repo=a&repo=b", "invalid_query"),
        ("/v1/kpis/conwip?repo=a&repo=b", "invalid_query"),
    ];

    for (uri, expected_error) in query_and_path_cases {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 Bad Request for {uri}"
        );
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.starts_with("application/json"),
            "expected application/json Content-Type for {uri}, got {content_type:?}"
        );
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let err: ApiErrorResponse = serde_json::from_slice(&body).unwrap_or_else(|parse_err| {
            panic!("expected JSON ApiErrorResponse for {uri}: {parse_err}")
        });
        assert_eq!(err.error, expected_error, "unexpected error code for {uri}");
        assert!(
            !err.message.trim().is_empty(),
            "expected non-empty error message for {uri}"
        );
    }

    let oversized_body = vec![b'a'; MAX_HTTP_BODY_BYTES + 1];
    let ingest_cases: Vec<(&str, &str, Vec<u8>, StatusCode)> = vec![
        (
            "/v1/ingest/events",
            "application/json",
            b"{malformed".to_vec(),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/v1/ingest/events",
            "text/plain",
            b"{}".to_vec(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        (
            "/v1/ingest/events",
            "application/json",
            b"{\"unexpected\":1}".to_vec(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "/v1/ingest/events",
            "application/json",
            oversized_body.clone(),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            "/v1/ingest/metrics",
            "application/json",
            b"{malformed".to_vec(),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/v1/ingest/metrics",
            "text/plain",
            b"{}".to_vec(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        (
            "/v1/ingest/metrics",
            "application/json",
            b"{\"unexpected\":1}".to_vec(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "/v1/ingest/metrics",
            "application/json",
            oversized_body.clone(),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            "/v1/ingest/ndjson",
            "application/x-ndjson",
            vec![0xff, 0xfe],
            StatusCode::BAD_REQUEST,
        ),
        (
            "/v1/ingest/ndjson",
            "application/x-ndjson",
            oversized_body,
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ];

    for (uri, content_type_hdr, payload, expected_status) in ingest_cases {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header("authorization", "Bearer ingest-tok")
                    .header("content-type", content_type_hdr)
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(
            resp.status(),
            expected_status,
            "expected {expected_status} for POST {uri} ({content_type_hdr})"
        );
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.starts_with("application/json"),
            "expected application/json Content-Type for POST {uri} ({content_type_hdr}), got {content_type:?}"
        );
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let err: ApiErrorResponse = serde_json::from_slice(&body).unwrap_or_else(|parse_err| {
            panic!(
                "expected JSON ApiErrorResponse for POST {uri} ({content_type_hdr}): {parse_err}"
            )
        });
        assert_eq!(
            err.error, "invalid_body",
            "unexpected error code for POST {uri} ({content_type_hdr})"
        );
        assert!(
            !err.message.trim().is_empty(),
            "expected non-empty error message for POST {uri} ({content_type_hdr})"
        );
    }
}

#[tokio::test]
async fn store_error_response_redacts_database_url_credentials() {
    let mut redactor = SecretRedactor::new();
    redactor.register_url_credentials(
        "postgres://admin:http500-secret-pw@db.example.internal:5432/telemetry",
    );

    let err = TelemetryStoreError::Connection(
        "failed to connect to postgres://admin:http500-secret-pw@db.example.internal:5432/telemetry (password http500-secret-pw rejected)"
            .to_string(),
    );
    let resp = store_error_response(&redactor, &err);
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let parsed: ApiErrorResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.error, "storage_error");
    assert!(
        !parsed.message.contains("http500-secret-pw"),
        "HTTP 500 store_error_response leaked database password: {}",
        parsed.message
    );
    assert!(
        parsed
            .message
            .contains("postgres://admin:[REDACTED]@db.example.internal:5432/telemetry")
    );
}

#[tokio::test]
async fn active_throughput_requires_read_auth_and_rejects_unsupported_scopes() {
    let auth = TelemetryAuthConfig {
        ingest_token: Some(SecretString::new("ingest-tok")),
        read_token: Some(SecretString::new("read-tok")),
        allow_insecure_no_auth: false,
    }
    .resolve(loopback_addr())
    .unwrap();
    let app = build_telemetry_router(
        Arc::new(InMemoryTelemetryStore::new()),
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig {
            auth,
            ..Default::default()
        },
    );
    for (query, expected) in [
        ("", StatusCode::UNAUTHORIZED),
        ("?bucket=month", StatusCode::OK),
        ("?model=unsupported", StatusCode::BAD_REQUEST),
        ("?workflow=security_review", StatusCode::BAD_REQUEST),
        (
            "?from=2024-01-01T00:00:00Z&to=2024-05-01T00:00:00Z",
            StatusCode::BAD_REQUEST,
        ),
        ("?window=30d&bucket=hour", StatusCode::BAD_REQUEST),
        ("?samples=activity&limit=101", StatusCode::BAD_REQUEST),
    ] {
        let mut req = Request::builder().uri(format!("/v1/kpis/active-throughput{query}"));
        if !query.is_empty() {
            req = req.header("authorization", "Bearer read-tok");
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), expected, "{query}");
    }
}

#[tokio::test]
async fn kpis_throughput_route_enforces_auth_filters_zero_fills_and_rejects_overflow_with_400() {
    use fabrica_core::telemetry_api::{IssueLifecycleStatus, IssueLifecycleSummary};

    let store = Arc::new(InMemoryTelemetryStore::new());
    let make_merged =
        |repo: &str, issue_number: u64, owner: &str, merged_at: &str, handoff: Option<&str>| {
            let ts = DateTime::parse_from_rfc3339(merged_at)
                .unwrap()
                .with_timezone(&Utc);
            IssueLifecycleSummary {
                repo: repo.to_string(),
                issue_number,
                issue_trace_id: format!("trace-{repo}-{issue_number}"),
                status: IssueLifecycleStatus::Merged,
                owner_agent: Some(owner.to_string()),
                pr_number: Some(issue_number + 100),
                issue_created_at: Some(ts - chrono::Duration::hours(2)),
                triage_completed_at: None,
                first_claimed_at: Some(ts - chrono::Duration::hours(1)),
                pr_opened_at: Some(ts - chrono::Duration::minutes(30)),
                handoff_at: handoff
                    .map(|h| DateTime::parse_from_rfc3339(h).unwrap().with_timezone(&Utc)),
                merged_at: Some(ts),
                closed_at: Some(ts),
                merged_by: Some(if handoff.is_some() {
                    "maintainer-tim".to_string()
                } else {
                    owner.to_string()
                }),
                lead_time_ms: Some(7_200_000),
                cycle_time_ms: Some(3_600_000),
                pre_claim_triage_wait_ms: 0,
                pre_claim_backlog_wait_ms: 0,
                active_agent_execution_ms: 1_000,
                remote_ci_wait_ms: 0,
                peer_review_queue_wait_ms: 0,
                human_wait_ms: 0,
                unattributed_gap_ms: 0,
                rework_ms: 0,
                rework_unavailable: false,
                rework_active_agent_execution_ms: 0,
                rework_remote_ci_wait_ms: 0,
                rework_peer_review_queue_wait_ms: 0,
                workflow: fabrica_core::telemetry::WorkflowId::default(),
                has_runner_telemetry: false,
                pre_claim_human_wait_ms: 0,
                first_pass_ms: 0,
                backward_loop_ms: 0,
                intra_phase_loop_ms: 0,
                backward_loop_cycles: 0,
                intra_phase_loop_cycles: 0,
                loop_breakdown: Vec::new(),
                rework_rounds: 0,
                review_rounds: 1,
                escalation_count: 0,
                total_ai_credits: 1.0,
                total_input_tokens: 100,
                total_output_tokens: 50,
                updated_at: ts,
            }
        };

    // Clipped out of [Dec 10 06:00Z, Dec 12 06:00Z] despite sharing Dec 10 day bucket
    store
        .upsert_issue_lifecycle(&make_merged(
            "octo/alpha",
            1,
            "octo-agent-alejandro[bot]",
            "2026-12-10T05:00:00Z",
            None,
        ))
        .await
        .unwrap();
    // Autonomous merge in Dec 10 bucket
    store
        .upsert_issue_lifecycle(&make_merged(
            "octo/alpha",
            2,
            "octo-agent-alejandro[bot]",
            "2026-12-10T10:00:00Z",
            None,
        ))
        .await
        .unwrap();
    // Human-merged PR in Dec 12 bucket in octo/beta (default feature_delivery workflow)
    store
        .upsert_issue_lifecycle(&make_merged(
            "octo/beta",
            3,
            "octo-agent-beatriz[bot]",
            "2026-12-12T04:00:00Z",
            Some("2026-12-12T03:00:00Z"),
        ))
        .await
        .unwrap();
    // Autonomous merge in Dec 10 bucket in octo/alpha under custom `security_review` workflow
    store
        .upsert_issue_lifecycle(&make_merged(
            "octo/alpha",
            4,
            "octo-agent-carlos[bot]",
            "2026-12-10T18:00:00Z",
            None,
        ))
        .await
        .unwrap();
    {
        use fabrica_core::config::LogLevel;
        use fabrica_core::telemetry::{CorrelationContext, LogRecord, WorkflowId, events};

        let corr = CorrelationContext {
            agent: "octo-agent-carlos[bot]".to_string(),
            repo: "octo/alpha".to_string(),
            run_id: "run-carlos-4".to_string(),
            issue_number: Some(4),
            pr_number: Some(104),
            issue_trace_id: Some("trace-octo/alpha-4".to_string()),
            ..Default::default()
        };
        let mut sec_event = LogRecord::new(
            LogLevel::Info,
            events::WORK_CLAIMED,
            &corr,
            DateTime::parse_from_rfc3339("2026-12-10T17:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            serde_json::Map::new(),
        );
        sec_event.event_id = "ev-http-throughput-4-sec".to_string();
        sec_event.workflow = WorkflowId::new("security_review").unwrap();
        store.ingest_events(&[sec_event]).await.unwrap();
    }

    let policy = TelemetryAuthConfig {
        ingest_token: Some(SecretString::new("ingest-tok")),
        read_token: Some(SecretString::new("read-tok")),
        allow_insecure_no_auth: false,
    }
    .resolve(loopback_addr())
    .unwrap();

    let app = build_telemetry_router(
        store,
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig {
            auth: policy,
            ..Default::default()
        },
    );

    // 401 when missing read bearer token
    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/kpis/throughput")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let fetch_series = |uri: &'static str| {
        let app = app.clone();
        async move {
            let resp = app
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer read-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "expected 200 for {uri}");
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice::<ThroughputSeriesResponse>(&body).unwrap()
        }
    };

    // 200 OK unfiltered: zero-filled daily buckets, boundary clipping (#1 excluded), and exact 2.0-day rate
    let series = fetch_series(
        "/v1/kpis/throughput?from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
    )
    .await;
    assert_eq!(series.bucket, ThroughputBucketUnit::Day);
    assert_eq!(series.buckets.len(), 3);
    assert!(series.buckets[0].is_partial);
    assert!(!series.buckets[1].is_partial);
    assert!(series.buckets[2].is_partial);
    assert_eq!(series.total_merged_prs, 3);
    assert_eq!(series.total_autonomous_merged_prs, 2);
    assert_eq!(series.total_human_merged_prs, 1);
    assert_eq!(series.buckets[0].autonomous_merged_prs, 2);
    assert_eq!(series.buckets[1].merged_prs, 0);
    assert_eq!(series.buckets[2].human_merged_prs, 1);
    assert!((series.rate_per_bucket - 1.5).abs() < 1e-9);
    assert!((series.autonomous_rate_per_bucket - 1.0).abs() < 1e-9);
    assert!((series.human_rate_per_bucket - 0.5).abs() < 1e-9);

    // Independent repo filter (matches #2 + #4, differs from unfiltered 3)
    let repo_series = fetch_series(
        "/v1/kpis/throughput?repo=octo/alpha&from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
    )
    .await;
    assert_eq!(repo_series.total_merged_prs, 2);
    assert_eq!(repo_series.total_autonomous_merged_prs, 2);
    assert_eq!(repo_series.total_human_merged_prs, 0);

    // Independent agent filters (differ from unfiltered 3 and from each other)
    let beatriz_series = fetch_series(
        "/v1/kpis/throughput?agent=octo-agent-beatriz%5Bbot%5D&from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
    )
    .await;
    assert_eq!(beatriz_series.total_merged_prs, 1);
    assert_eq!(beatriz_series.total_autonomous_merged_prs, 0);
    assert_eq!(beatriz_series.total_human_merged_prs, 1);
    assert_eq!(beatriz_series.buckets[0].merged_prs, 0);
    assert_eq!(beatriz_series.buckets[2].human_merged_prs, 1);

    let alejandro_series = fetch_series(
        "/v1/kpis/throughput?agent=octo-agent-alejandro%5Bbot%5D&from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
    )
    .await;
    assert_eq!(alejandro_series.total_merged_prs, 1);
    assert_eq!(alejandro_series.total_autonomous_merged_prs, 1);
    assert_eq!(alejandro_series.total_human_merged_prs, 0);
    assert_eq!(alejandro_series.buckets[0].autonomous_merged_prs, 1);

    // Independent workflow filters: custom workflow (#4 only) and default workflow (#2 + #3, excluding #4)
    let sec_series = fetch_series(
        "/v1/kpis/throughput?workflow=security_review&from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
    )
    .await;
    assert_eq!(sec_series.total_merged_prs, 1);
    assert_eq!(sec_series.total_autonomous_merged_prs, 1);
    assert_eq!(sec_series.total_human_merged_prs, 0);
    assert_eq!(sec_series.buckets[0].autonomous_merged_prs, 1);
    assert_eq!(sec_series.buckets[2].merged_prs, 0);

    let default_wf_series = fetch_series(
        "/v1/kpis/throughput?workflow=feature_delivery&from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
    )
    .await;
    assert_eq!(default_wf_series.total_merged_prs, 2);
    assert_eq!(default_wf_series.total_autonomous_merged_prs, 1);
    assert_eq!(default_wf_series.total_human_merged_prs, 1);

    // Combined repo + workflow filter (matches only #2)
    let combined_series = fetch_series(
        "/v1/kpis/throughput?repo=octo/alpha&workflow=feature_delivery&from=2026-12-10T06:00:00Z&to=2026-12-12T06:00:00Z&bucket=day",
    )
    .await;
    assert_eq!(combined_series.total_merged_prs, 1);
    assert_eq!(combined_series.total_autonomous_merged_prs, 1);
    assert_eq!(combined_series.total_human_merged_prs, 0);

    // 400 Bad Request cases: overflow (> 366 buckets), unrepresentable extended-year boundaries,
    // inverted range, invalid bucket, invalid workflow
    for (uri, expected_code) in [
        (
            "/v1/kpis/throughput?from=2026-11-01T00:00:00Z&to=2026-12-01T00:00:00Z&bucket=hour",
            "validation_error",
        ),
        (
            "/v1/kpis/throughput?from=%2B262142-12-31T23:00:00Z&to=%2B262142-12-31T23:59:59Z&bucket=hour",
            "validation_error",
        ),
        (
            "/v1/kpis/throughput?to=-262143-01-01T00:00:00Z",
            "validation_error",
        ),
        (
            "/v1/kpis/throughput?from=2026-12-12T00:00:00Z&to=2026-12-10T00:00:00Z",
            "invalid_query",
        ),
        ("/v1/kpis/throughput?bucket=month", "invalid_query"),
        ("/v1/kpis/throughput?workflow=INVALID!", "invalid_query"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("authorization", "Bearer read-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for {uri}"
        );
        let err_body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let err: ApiErrorResponse = serde_json::from_slice(&err_body).unwrap();
        assert_eq!(err.error, expected_code, "unexpected error code for {uri}");
    }
}

#[test]
fn rejection_window_rolls_suppressed_counts_into_next_rejection_only() {
    let mut window = RejectionWindow::default();
    let start = Instant::now();
    let mut malformed = RejectionCounts::default();
    malformed.add(RejectionReason::Deserialization, 2);
    let mut oversized = RejectionCounts::default();
    oversized.add(RejectionReason::PayloadTooLarge, 1);

    assert_eq!(
        window.record(start, malformed.clone()),
        Some(malformed.clone())
    );
    assert!(window.record(start, malformed.clone()).is_none());
    assert!(
        window
            .record(start + Duration::from_secs(59), oversized.clone())
            .is_none()
    );
    let boundary = start + Duration::from_secs(60);
    assert!(
        window
            .record(boundary, RejectionCounts::default())
            .is_none()
    );
    let summary = window.record(boundary, malformed).unwrap();
    assert_eq!(
        serde_json::to_value(summary).unwrap(),
        serde_json::json!({"deserialization": 4, "payload_too_large": 1})
    );
    assert_eq!(
        window.record(boundary + Duration::from_secs(60), oversized.clone()),
        Some(oversized)
    );
}

#[tokio::test]
async fn ingest_preserves_partial_success_when_warning_write_fails() {
    use crate::test_support::sample_log_record;
    use serde_json::json;
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct BrokenPipe<'a>(&'a AtomicBool);

    impl io::Write for BrokenPipe<'_> {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            self.0.store(true, Ordering::Relaxed);
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let attempted = Arc::new(AtomicBool::new(false));
    let write_attempted = attempted.clone();
    let app = build_router_with_warning_sink(
        Arc::new(InMemoryTelemetryStore::new()),
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig::default(),
        move |warning| write_rejection_warning(BrokenPipe(&write_attempted), &warning),
    );
    let valid = sample_log_record("valid", "runner.test", Utc::now());
    let batch = json!({"events": [valid, valid, null]});
    let response = app
        .oneshot(
            Request::post("/v1/ingest/events")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(batch.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert!(attempted.load(Ordering::Relaxed));
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        json!({"accepted": 1, "duplicates": 1, "rejected": 1})
    );
}

#[tokio::test]
async fn ingest_rejection_warnings_only_include_counts_for_the_outer_endpoint() {
    use crate::ingestion::MAX_EVENT_PAYLOAD_BYTES;
    use crate::test_support::{sample_log_record, sample_metric};
    use serde_json::json;

    let warnings = Arc::new(Mutex::new(Vec::new()));
    let captured = warnings.clone();
    let app = build_router_with_warning_sink(
        Arc::new(InMemoryTelemetryStore::new()),
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig::default(),
        move |warning| captured.lock().unwrap().push(warning),
    );
    let now = Utc::now();
    let valid = sample_log_record("valid", "runner.test", now);
    let mut invalid = sample_log_record("private-id", " ", now);
    invalid.telemetry_schema_version = 99;
    let mut metric = sample_metric("private-metric", 1.0, BTreeMap::new(), now);
    metric.name.clear();
    let mut oversized = valid.clone();
    oversized.fields.insert(
        "private-field".into(),
        json!("x".repeat(MAX_EVENT_PAYLOAD_BYTES)),
    );
    let ndjson = format!(
        "\nsynthetic-secret\n{}\n{}\n{}\n",
        "x".repeat(2 * MAX_EVENT_PAYLOAD_BYTES + 1),
        serde_json::to_string(&oversized).unwrap(),
        serde_json::to_string(&invalid).unwrap(),
    );
    for (endpoint, body, expected) in [
        (
            "events",
            json!({"events": []}).to_string(),
            json!({"accepted": 0, "duplicates": 0, "rejected": 0}),
        ),
        (
            "ndjson",
            ndjson,
            json!({"accepted": 0, "duplicates": 0, "rejected": 4}),
        ),
        (
            "events",
            json!({"events": [valid, valid, invalid, "synthetic-secret"]}).to_string(),
            json!({"accepted": 1, "duplicates": 1, "rejected": 2}),
        ),
        (
            "metrics",
            json!({"metrics": [metric, {"labels": {"token": "synthetic-secret"}}]}).to_string(),
            json!({"accepted": 0, "duplicates": 0, "rejected": 2}),
        ),
        (
            "events",
            json!({"events": [null]}).to_string(),
            json!({"accepted": 0, "duplicates": 0, "rejected": 1}),
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(format!("/v1/ingest/{endpoint}"))
                    .header(
                        header::CONTENT_TYPE,
                        if endpoint == "ndjson" {
                            "application/x-ndjson"
                        } else {
                            "application/json"
                        },
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            expected
        );
    }
    let warnings = warnings.lock().unwrap();
    assert_eq!(warnings.len(), 3);
    for (warning, (endpoint, reasons)) in warnings.iter().zip([
        (
            "ndjson",
            json!({
                "deserialization": 1, "payload_too_large": 2, "unsupported_schema_version": 1
            }),
        ),
        (
            "events",
            json!({"deserialization": 1, "unsupported_schema_version": 1}),
        ),
        (
            "metrics",
            json!({"deserialization": 1, "empty_required_field": 1}),
        ),
    ]) {
        assert_eq!(
            *warning,
            json!({
                "level": "warn",
                "event": "telemetry.ingest_rejected",
                "endpoint": endpoint,
                "reasons": reasons,
            })
        );
    }
}

#[tokio::test]
async fn ingest_events_isolates_per_item_deserialization_failures() {
    let store = Arc::new(InMemoryTelemetryStore::new());
    let dyn_store: Arc<dyn TelemetryStore> = store.clone();
    let app = build_telemetry_router(
        dyn_store,
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig::default(),
    );

    let now = Utc::now();
    let valid_ev = sample_heartbeat_event(
        "ev-valid-1",
        "octo/alpha",
        "agent-a[bot]",
        "run-1",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(now - ChronoDuration::seconds(10)),
        30,
        now,
    );
    let mut wrong_schema_ev = sample_heartbeat_event(
        "ev-wrong-schema",
        "octo/alpha",
        "agent-a[bot]",
        "run-1",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(now - ChronoDuration::seconds(10)),
        30,
        now,
    );
    wrong_schema_ev.telemetry_schema_version = 99;

    let mixed_body = serde_json::json!({
        "events": [
            valid_ev,
            {
                "telemetry_schema_version": 1,
                "event_id": "ev-malformed-1",
                "ts": "not-a-timestamp",
                "level": "info",
                "event": "runner.heartbeat"
            },
            wrong_schema_ev,
            "not-even-an-object"
        ]
    });

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/ingest/events")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&mixed_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let parsed: IngestResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.accepted, 1);
    assert_eq!(parsed.duplicates, 0);
    assert_eq!(parsed.rejected, 3);

    let stored = store
        .list_events_after_seq(None, None, 0, 10)
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].record.event_id, "ev-valid-1");

    // All-malformed batch still returns 200 OK with rejected count matching item count.
    let all_bad_body = serde_json::json!({
        "events": [null, 42, { "missing": "required fields" }]
    });
    let all_bad_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/ingest/events")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&all_bad_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(all_bad_resp.status(), StatusCode::OK);
    let all_bad_parsed: IngestResponse = serde_json::from_slice(
        &to_bytes(all_bad_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(all_bad_parsed.accepted, 0);
    assert_eq!(all_bad_parsed.duplicates, 0);
    assert_eq!(all_bad_parsed.rejected, 3);

    // Mixed batch with raw JSON duplicate known fields (`head_sha`, `event_id`):
    // must be rejected during typed deserialization rather than silently collapsed.
    let valid_ev_2 = sample_heartbeat_event(
        "ev-valid-raw-2",
        "octo/alpha",
        "agent-a[bot]",
        "run-1",
        RunnerState::Active,
        Some(Stage::Implementation),
        Some(now - ChronoDuration::seconds(10)),
        30,
        now,
    );
    let valid_ev_2_json = serde_json::to_string(&valid_ev_2).unwrap();
    let dup_head_sha_json = format!(
        r#"{{"telemetry_schema_version":1,"event_id":"ev-dup-head-sha","ts":"{}","level":"info","event":"runner.heartbeat","agent":"agent-a[bot]","repo":"octo/alpha","run_id":"run-1","head_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#,
        now.to_rfc3339()
    );
    let dup_event_id_json = format!(
        r#"{{"telemetry_schema_version":1,"event_id":"ev-dup-id-a","event_id":"ev-dup-id-b","ts":"{}","level":"info","event":"runner.heartbeat","agent":"agent-a[bot]","repo":"octo/alpha","run_id":"run-1"}}"#,
        now.to_rfc3339()
    );
    let raw_dup_batch =
        format!(r#"{{"events":[{valid_ev_2_json},{dup_head_sha_json},{dup_event_id_json}]}}"#);
    let dup_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/ingest/events")
                .header("content-type", "application/json")
                .body(Body::from(raw_dup_batch))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_resp.status(), StatusCode::OK);
    let dup_parsed: IngestResponse =
        serde_json::from_slice(&to_bytes(dup_resp.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(dup_parsed.accepted, 1);
    assert_eq!(dup_parsed.duplicates, 0);
    assert_eq!(dup_parsed.rejected, 2);

    let stored_after_dup = store
        .list_events_after_seq(None, None, 0, 10)
        .await
        .unwrap();
    let stored_ids: Vec<&str> = stored_after_dup
        .iter()
        .map(|ev| ev.record.event_id.as_str())
        .collect();
    assert_eq!(stored_ids, vec!["ev-valid-1", "ev-valid-raw-2"]);

    // Invalid outer JSON and invalid envelope shapes continue returning 400 / 422.
    for (raw_payload, expected_status) in [
        (b"{not-json".as_slice(), StatusCode::BAD_REQUEST),
        (b"{}".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
        (
            b"{\"events\":\"not-an-array\"}".as_slice(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            b"{\"events\":null}".as_slice(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (b"[]".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
        (b"[[]]".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
        (b"[[null]]".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
        (
            b"{\"events\":[],\"events\":[]}".as_slice(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let err_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/events")
                    .header("content-type", "application/json")
                    .body(Body::from(raw_payload.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(err_resp.status(), expected_status);
        let err: ApiErrorResponse =
            serde_json::from_slice(&to_bytes(err_resp.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(err.error, "invalid_body");
    }
}

#[tokio::test]
async fn ingest_metrics_isolates_per_item_deserialization_failures() {
    use fabrica_core::telemetry::MetricRecord;
    use std::collections::BTreeMap;

    let store = Arc::new(InMemoryTelemetryStore::new());
    let dyn_store: Arc<dyn TelemetryStore> = store.clone();
    let app = build_telemetry_router(
        dyn_store,
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig::default(),
    );

    let now = Utc::now();
    let mut labels = BTreeMap::new();
    labels.insert("repo".to_string(), "octo/alpha".to_string());
    labels.insert("agent".to_string(), "agent-a[bot]".to_string());
    let valid_metric = MetricRecord::counter("fabrica.pr.merged.count", 1.0, labels.clone(), now);
    let mut wrong_schema_metric =
        MetricRecord::counter("fabrica.pr.merged.count", 2.0, labels, now);
    wrong_schema_metric.telemetry_schema_version = 99;

    let mixed_body = serde_json::json!({
        "metrics": [
            valid_metric,
            {
                "telemetry_schema_version": 1,
                "event_id": "m-malformed-1",
                "name": "fabrica.bad.metric",
                "kind": "unknown_kind",
                "value": "not-a-float"
            },
            wrong_schema_metric,
            123
        ]
    });

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/ingest/metrics")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&mixed_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let parsed: IngestResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.accepted, 1);
    assert_eq!(parsed.duplicates, 0);
    assert_eq!(parsed.rejected, 3);

    // Confirm valid metric was persisted by re-ingesting it and observing a duplicate.
    let dup = store.ingest_metrics(&[valid_metric]).await.unwrap();
    assert_eq!(dup.accepted, 0);
    assert_eq!(dup.duplicates, 1);

    // All-malformed batch still returns 200 OK with rejected count matching item count.
    let all_bad_body = serde_json::json!({
        "metrics": [null, { "name": 42 }]
    });
    let all_bad_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/ingest/metrics")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&all_bad_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(all_bad_resp.status(), StatusCode::OK);
    let all_bad_parsed: IngestResponse = serde_json::from_slice(
        &to_bytes(all_bad_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(all_bad_parsed.accepted, 0);
    assert_eq!(all_bad_parsed.duplicates, 0);
    assert_eq!(all_bad_parsed.rejected, 2);

    // Mixed batch with raw JSON duplicate known fields (`event_id`, `name`):
    // must be rejected during typed deserialization rather than silently collapsed.
    let mut labels_2 = BTreeMap::new();
    labels_2.insert("repo".to_string(), "octo/alpha".to_string());
    labels_2.insert("agent".to_string(), "agent-a[bot]".to_string());
    let valid_metric_2 = MetricRecord::counter("fabrica.pr.merged.count", 3.0, labels_2, now);
    let valid_metric_2_json = serde_json::to_string(&valid_metric_2).unwrap();
    let dup_metric_id_json = format!(
        r#"{{"telemetry_schema_version":1,"event_id":"m-dup-a","event_id":"m-dup-b","ts":"{}","name":"fabrica.pr.merged.count","kind":"counter","value":1.0,"labels":{{"repo":"octo/alpha"}}}}"#,
        now.to_rfc3339()
    );
    let dup_metric_name_json = format!(
        r#"{{"telemetry_schema_version":1,"event_id":"m-dup-name","ts":"{}","name":"fabrica.a","name":"fabrica.b","kind":"counter","value":1.0,"labels":{{"repo":"octo/alpha"}}}}"#,
        now.to_rfc3339()
    );
    let raw_dup_metrics = format!(
        r#"{{"metrics":[{valid_metric_2_json},{dup_metric_id_json},{dup_metric_name_json}]}}"#
    );
    let dup_metric_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/ingest/metrics")
                .header("content-type", "application/json")
                .body(Body::from(raw_dup_metrics))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup_metric_resp.status(), StatusCode::OK);
    let dup_metric_parsed: IngestResponse = serde_json::from_slice(
        &to_bytes(dup_metric_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(dup_metric_parsed.accepted, 1);
    assert_eq!(dup_metric_parsed.duplicates, 0);
    assert_eq!(dup_metric_parsed.rejected, 2);

    // Confirm valid_metric_2 was persisted and the duplicate-field metrics were not.
    let dup_2 = store.ingest_metrics(&[valid_metric_2]).await.unwrap();
    assert_eq!(dup_2.accepted, 0);
    assert_eq!(dup_2.duplicates, 1);

    // Invalid outer JSON and invalid envelope shapes continue returning 400 / 422.
    for (raw_payload, expected_status) in [
        (b"{not-json".as_slice(), StatusCode::BAD_REQUEST),
        (b"{}".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
        (
            b"{\"metrics\":\"not-an-array\"}".as_slice(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            b"{\"metrics\":{}}".as_slice(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (b"[]".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
        (b"[[]]".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
        (b"[[null]]".as_slice(), StatusCode::UNPROCESSABLE_ENTITY),
        (
            b"{\"metrics\":[],\"metrics\":[]}".as_slice(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let err_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ingest/metrics")
                    .header("content-type", "application/json")
                    .body(Body::from(raw_payload.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(err_resp.status(), expected_status);
        let err: ApiErrorResponse =
            serde_json::from_slice(&to_bytes(err_resp.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(err.error, "invalid_body");
    }
}
