use chrono::{DateTime, Duration as ChronoDuration, Utc};
use fabrica_core::config::LogLevel;
use fabrica_core::stage::{Stage, StageId};
use fabrica_core::telemetry::{
    CorrelationContext, HostProfile, LogRecord, MetricRecord, RevisionStatus,
    RunnerHeartbeatFields, RunnerState, compute_issue_trace_id, event_fields, events,
    fields_from_serialize,
};
use fabrica_core::telemetry_api::{
    AgentActivityResponse, AgentIssueRole, AgentsSummaryResponse, BoxFuture, ConditionalResponse,
    FleetAgentStatus, FleetAgentsResponse, GitHubIssueSnapshot, GitHubPrSnapshot,
    GitHubTimelineBatch, GitHubTimelineClient, GitHubTimelineClientError, GitHubTimelineTarget,
    HealthResponse, IngestEventsRequest, IngestMetricsRequest, IngestResponse,
    IssueLifecycleStatus, IssueLifecycleSummary, StoredGitHubTimelineEvent, TelemetryStore,
};
use fabrica_telemetry::{
    ApiErrorResponse, FleetUpdatedEvent, GitHubTimelineReconciler, LifecycleUpdatedEvent,
    NoopRepoSyncStatusProvider, RESYNC_REASON_PROJECTION_TOPIC_RECONNECT, ReconcilerConfig,
    SSE_EVENT_FLEET_UPDATED, SSE_EVENT_LIFECYCLE_UPDATED, SSE_EVENT_STREAM_HEARTBEAT,
    SSE_EVENT_STREAM_RESYNC_REQUIRED, SSE_EVENT_TELEMETRY_EVENT, StreamHeartbeatEvent,
    StreamResyncRequiredEvent, TelemetryEventHub, TelemetryIngestionService, TelemetryServerConfig,
    TelemetryStreamEvent, build_telemetry_router, openapi_json,
};
use fabrica_telemetry_sqlite::SqliteTelemetryStore;
use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_fabrica-telemetry-api")
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn wait_until_healthy(base_url: &str) {
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let url = format!("{base_url}/v1/health");
    while Instant::now() < deadline {
        if let Ok(resp) = client.get(&url).send().await
            && resp.status() == reqwest::StatusCode::OK
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("server at {base_url} did not become healthy within 10s");
}

fn spawn_api_server(
    bind: &str,
    db_path: &Path,
    extra_args: &[&str],
    extra_envs: &[(&str, &str)],
) -> ChildGuard {
    let mut cmd = Command::new(bin_path());
    cmd.args([
        "--bind",
        bind,
        "--database-url",
        &db_path.display().to_string(),
    ])
    .args(extra_args)
    // Ensure host GitHub/telemetry env vars do not leak into isolated tests.
    .env_remove("FABRICA_TELEMETRY_BIND")
    .env_remove("FABRICA_TELEMETRY_DATABASE_URL")
    .env_remove("FABRICA_TELEMETRY_INGEST_TOKEN")
    .env_remove("FABRICA_TELEMETRY_READ_TOKEN")
    .env_remove("FABRICA_TELEMETRY_UI_ENABLED")
    .env_remove("FABRICA_TELEMETRY_REPOS")
    .env_remove("FABRICA_TELEMETRY_WEBHOOK_APP_ID")
    .env_remove("FABRICA_TELEMETRY_WEBHOOK_SECRET_FILE")
    .env_remove("FABRICA_TELEMETRY_WEBHOOK_REPOS")
    .env_remove("FABRICA_TELEMETRY_WEBHOOK_PAUSED")
    .env_remove("FABRICA_GITHUB_READ_APP_ID")
    .env_remove("FABRICA_GITHUB_READ_APP_KEY_FILE")
    .env_remove("FABRICA_GITHUB_READ_TOKEN")
    .env_remove("GH_TOKEN")
    .stdout(Stdio::null())
    .stderr(Stdio::piped());

    for &(k, v) in extra_envs {
        cmd.env(k, v);
    }

    let child = cmd.spawn().expect("spawn fabrica-telemetry-api");
    ChildGuard(child)
}

fn sample_heartbeat(
    event_id: &str,
    repo: &str,
    agent: &str,
    run_id: &str,
    now: DateTime<Utc>,
) -> LogRecord {
    let corr = CorrelationContext {
        agent: agent.to_string(),
        repo: repo.to_string(),
        run_id: run_id.to_string(),
        stage: Some(StageId::from(Stage::Implementation)),
        issue_number: Some(46),
        ..Default::default()
    };
    let fields = fields_from_serialize(&RunnerHeartbeatFields {
        state: RunnerState::Active,
        runner_version: "0.1.0".to_string(),
        revision: None,
        host_profile: HostProfile {
            os: "linux".to_string(),
            arch: "aarch64".to_string(),
            cpu_count: 8,
            containerized: true,
        },
        stage_started_at: Some(now - ChronoDuration::seconds(15)),
        model: Some("claude-sonnet-4".to_string()),
        active_issue_count: 1,
        polling_interval_seconds: 30,
        heartbeat_interval_seconds: 30,
        max_active_backlog_items: Some(3),
        last_error: None,
    });
    let mut rec = LogRecord::new(LogLevel::Info, events::RUNNER_HEARTBEAT, &corr, now, fields);
    rec.event_id = event_id.to_string();
    rec
}

#[test]
fn openapi_json_is_fresh_byte_for_byte() {
    let committed_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("openapi.json");
    let committed = std::fs::read_to_string(&committed_path)
        .expect("committed crates/fabrica-telemetry-api/openapi.json must exist");

    let live_from_lib = openapi_json();
    assert_eq!(
        committed, live_from_lib,
        "crates/fabrica-telemetry-api/openapi.json is stale; regenerate with \
         `cargo run -p fabrica-telemetry-api -- openapi --output crates/fabrica-telemetry-api/openapi.json`"
    );

    let output = Command::new(bin_path())
        .arg("openapi")
        .output()
        .expect("run fabrica-telemetry-api openapi");
    assert!(
        output.status.success(),
        "openapi subcommand failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let live_from_cli = String::from_utf8(output.stdout).expect("valid UTF-8 OpenAPI JSON");
    assert_eq!(committed, live_from_cli);

    let parsed: serde_json::Value = serde_json::from_str(&committed).expect("valid JSON");
    assert_eq!(parsed["openapi"], "3.1.0");
    assert_eq!(
        parsed["paths"]["/v1/webhooks/github"]["post"]["security"],
        serde_json::json!([{"github_webhook_hmac": []}])
    );
    assert_eq!(
        parsed["components"]["securitySchemes"]["github_webhook_hmac"]["name"],
        "X-Hub-Signature-256"
    );
    let schemas = &parsed["components"]["schemas"];
    assert_eq!(
        schemas["FleetUpdatedEvent"]["properties"]["agent"]["$ref"],
        "#/components/schemas/FleetAgentView"
    );
    assert_eq!(
        schemas["FleetAgentsResponse"]["properties"]["agents"]["items"]["$ref"],
        "#/components/schemas/FleetAgentView"
    );
    assert!(
        schemas["FleetAgentView"]["properties"]["escalation"]
            .to_string()
            .contains("#/components/schemas/FleetEscalationSummary")
    );
    assert_eq!(
        schemas["FleetEscalationSummary"]["properties"]["checks"]["items"]["$ref"],
        "#/components/schemas/EscalationCheck"
    );
}

#[test]
fn incomplete_webhook_configuration_fails_before_listening() {
    let tmp = tempfile::tempdir().unwrap();
    let secret = tempfile::NamedTempFile::new_in(tmp.path()).unwrap();
    let path = secret.path().to_str().unwrap();
    let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
    let check = |args: &[&str], env: &[(&str, &str)], expected: &str| {
        let output = Command::new(bin_path())
            .env_clear()
            .envs(env.iter().copied())
            .env("FABRICA_TELEMETRY_DATABASE_URL", tmp.path().join("test.db"))
            .arg("--bind")
            .arg(occupied.local_addr().unwrap().to_string())
            .args(["--webhook-app-id", "7"])
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success());
        assert!(!stderr.contains("listening") && !stderr.contains("synthetic-private"));
        assert!(stderr.contains(expected), "missing {expected}");
    };
    let args = [
        "--webhook-secret-file",
        path,
        "--webhook-repo",
        "11:22:demo/widget",
    ];
    let token = [("FABRICA_GITHUB_READ_TOKEN", "ghs_synthetic-private")];
    check(&[], &token, "--webhook-secret-file");
    check(&args[..2], &token, "--webhook-repo");
    check(&args, &token, "secret");
    std::fs::write(path, "synthetic-private-hook").unwrap();
    check(&args, &[], "read-only");
    check(&args, &[("GH_TOKEN", "ghs_synthetic-private")], "read-only");
    check(
        &args,
        &[
            token[0],
            ("FABRICA_TELEMETRY_READ_TOKEN", "synthetic-private-hook"),
        ],
        "bearer",
    );
    check(
        &args,
        &[
            ("FABRICA_GITHUB_READ_APP_ID", "7"),
            ("FABRICA_GITHUB_READ_APP_KEY_FILE", path),
        ],
        "key",
    );
    check(
        &args,
        &[
            ("FABRICA_GITHUB_READ_APP_ID", "8"),
            ("FABRICA_GITHUB_READ_APP_KEY_FILE", path),
        ],
        "App ID",
    );
    for extra in [
        ["--webhook-repo", "0:22:demo/widget"],
        ["--webhook-repo", "11:22:demo/other"],
        ["--webhook-repo", "12:23:demo/widget"],
        ["--webhook-repo", "12:22:demo/other"],
        ["--webhook-repo", "11:23:other/repo"],
        ["--webhook-repo", "12:23:demo/other"],
        ["--webhook-repo", "11:23:demo/.."],
        ["--repos", "demo/other"],
        ["--database-url", ":memory:"],
    ] {
        check(&[args.as_slice(), &extra].concat(), &token, "webhook");
    }
    std::fs::remove_file(path).unwrap();
    check(&args, &token, "secret");
}

#[test]
fn non_loopback_bind_refuses_to_start_without_tokens_or_insecure_flag() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("refused.db");

    let output = Command::new(bin_path())
        .args([
            "--bind",
            "0.0.0.0:18089",
            "--database-url",
            &db_path.display().to_string(),
        ])
        .env_remove("FABRICA_TELEMETRY_INGEST_TOKEN")
        .env_remove("FABRICA_TELEMETRY_READ_TOKEN")
        .output()
        .expect("run fabrica-telemetry-api");

    assert!(
        !output.status.success(),
        "non-loopback bind without auth should refuse to start"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("refusing to bind non-loopback address"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn migrate_only_and_no_migrate_flags_work_with_sqlite() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("migrate.db");

    let output = Command::new(bin_path())
        .args([
            "--migrate-only",
            "--database-url",
            &db_path.display().to_string(),
        ])
        .output()
        .expect("run --migrate-only");
    assert!(
        output.status.success(),
        "--migrate-only failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(db_path.exists(), "SQLite file should be created");

    let store = SqliteTelemetryStore::open(&db_path).expect("open migrated db");
    assert_eq!(store.backend_name(), "sqlite");
}

#[tokio::test]
async fn end_to_end_loopback_ingest_fleet_healthcheck_and_404() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("e2e.db");
    let port = free_loopback_port();
    let bind = format!("127.0.0.1:{port}");
    let base_url = format!("http://{bind}");

    let _server = spawn_api_server(&bind, &db_path, &["--no-ui"], &[]);
    wait_until_healthy(&base_url).await;

    let client = reqwest::Client::new();

    // 1. GET /v1/health
    let health: HealthResponse = client
        .get(format!("{base_url}/v1/health"))
        .send()
        .await
        .expect("health request")
        .json()
        .await
        .expect("health json");
    assert_eq!(health.status, "ok");
    assert_eq!(health.storage_backend, "sqlite");
    assert!(health.schema_version >= 1);

    // 2. healthcheck subcommand exits 0 on live server and non-zero on unused port
    let hc_ok = Command::new(bin_path())
        .args(["healthcheck", "--port", &port.to_string()])
        .output()
        .expect("run healthcheck");
    assert!(
        hc_ok.status.success(),
        "healthcheck should pass: {}",
        String::from_utf8_lossy(&hc_ok.stderr)
    );

    let unused_port = free_loopback_port();
    let hc_fail = Command::new(bin_path())
        .args([
            "healthcheck",
            "--port",
            &unused_port.to_string(),
            "--timeout-secs",
            "1",
        ])
        .output()
        .expect("run failing healthcheck");
    assert!(
        !hc_fail.status.success(),
        "healthcheck against closed port should fail"
    );

    // 3. POST /v1/ingest/events across two repos -> GET /v1/fleet/agents (single-repo & all-repo)
    let now = Utc::now();
    let mut ev_a = sample_heartbeat("e2e-hb-a", "octo/alpha", "agent-a[bot]", "run-a", now);
    ev_a.fields.insert(
        "revision".into(),
        serde_json::json!({
            "mode": "auto", "build_sha": "aaaaaaaaaaaa",
            "observation": {
                "default_branch_sha": "b".repeat(40), "observed_at": now,
                "previous_mismatch_at": now - ChronoDuration::seconds(30), "restart_pending": false
            }
        }),
    );
    let ev_b = sample_heartbeat("e2e-hb-b", "octo/beta", "agent-b[bot]", "run-b", now);

    let ingest_res: IngestResponse = client
        .post(format!("{base_url}/v1/ingest/events"))
        .json(&IngestEventsRequest {
            events: vec![ev_a, ev_b],
        })
        .send()
        .await
        .expect("ingest events")
        .json()
        .await
        .expect("ingest json");
    assert_eq!(ingest_res.accepted, 2);
    assert_eq!(ingest_res.duplicates, 0);
    assert_eq!(ingest_res.rejected, 0);

    let all_fleet: FleetAgentsResponse = client
        .get(format!("{base_url}/v1/fleet/agents"))
        .send()
        .await
        .expect("fleet all")
        .json()
        .await
        .expect("fleet json");
    assert_eq!(all_fleet.agents.len(), 2);
    let beta = all_fleet
        .agents
        .iter()
        .find(|a| a.repo == "octo/beta")
        .unwrap();
    assert_eq!(beta.revision_status, RevisionStatus::Unknown);
    assert!(beta.revision.is_none());

    let alpha_fleet: FleetAgentsResponse = client
        .get(format!("{base_url}/v1/fleet/agents?repo=octo/alpha"))
        .send()
        .await
        .expect("fleet single repo")
        .json()
        .await
        .expect("fleet json");
    assert_eq!(alpha_fleet.agents.len(), 1);
    assert_eq!(alpha_fleet.agents[0].repo, "octo/alpha");
    assert_eq!(alpha_fleet.agents[0].agent, "agent-a[bot]");
    assert_eq!(alpha_fleet.agents[0].revision_status, RevisionStatus::Stale);
    assert_eq!(alpha_fleet.agents[0].status, FleetAgentStatus::Active);

    // 4. POST /v1/ingest/metrics
    let mut labels = BTreeMap::new();
    labels.insert("repo".to_string(), "octo/alpha".to_string());
    labels.insert("agent".to_string(), "agent-a[bot]".to_string());
    let metric = MetricRecord::counter("fabrica.pr.merged.count", 1.0, labels, now);

    let metric_res: IngestResponse = client
        .post(format!("{base_url}/v1/ingest/metrics"))
        .json(&IngestMetricsRequest {
            metrics: vec![metric],
        })
        .send()
        .await
        .expect("ingest metrics")
        .json()
        .await
        .expect("metrics json");
    assert_eq!(metric_res.accepted, 1);

    // 5. POST /v1/ingest/ndjson
    let ev_c = sample_heartbeat("e2e-hb-c", "octo/gamma", "agent-c[bot]", "run-c", now);
    let ndjson_line = serde_json::to_string(&ev_c).expect("serialize ndjson");
    let ndjson_res: IngestResponse = client
        .post(format!("{base_url}/v1/ingest/ndjson"))
        .header("content-type", "application/x-ndjson")
        .body(format!("{ndjson_line}\n"))
        .send()
        .await
        .expect("ingest ndjson")
        .json()
        .await
        .expect("ndjson json");
    assert_eq!(ndjson_res.accepted, 1);

    // 6. Unknown /v1/* returns JSON 404
    let not_found = client
        .get(format!("{base_url}/v1/unknown-route"))
        .send()
        .await
        .expect("404 request");
    assert_eq!(not_found.status(), reqwest::StatusCode::NOT_FOUND);
    let err_body: ApiErrorResponse = not_found.json().await.expect("404 json");
    assert_eq!(err_body.error, "not_found");
}

#[tokio::test]
async fn bearer_auth_and_allow_insecure_no_auth_ingest_enforcement() {
    let tmp = tempfile::tempdir().expect("tempdir");

    // Mode A: Distinct ingest and read bearer tokens
    let db_a = tmp.path().join("auth_a.db");
    let port_a = free_loopback_port();
    let bind_a = format!("127.0.0.1:{port_a}");
    let url_a = format!("http://{bind_a}");
    let _server_a = spawn_api_server(
        &bind_a,
        &db_a,
        &[],
        &[
            ("FABRICA_TELEMETRY_INGEST_TOKEN", "secret-ingest-1"),
            ("FABRICA_TELEMETRY_READ_TOKEN", "secret-read-1"),
        ],
    );
    wait_until_healthy(&url_a).await;

    let client = reqwest::Client::new();

    // Health stays unauthenticated
    let health = client
        .get(format!("{url_a}/v1/health"))
        .send()
        .await
        .expect("health");
    assert_eq!(health.status(), reqwest::StatusCode::OK);

    let webhook = client
        .post(format!("{url_a}/v1/webhooks/github"))
        .bearer_auth("secret-ingest-1")
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("disabled webhook");
    assert_eq!(webhook.status(), reqwest::StatusCode::NOT_FOUND);

    // Ingest without token -> 401
    let resp = client
        .post(format!("{url_a}/v1/ingest/events"))
        .json(&IngestEventsRequest { events: vec![] })
        .send()
        .await
        .expect("unauth ingest");
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Ingest with ingest token -> 200
    let resp = client
        .post(format!("{url_a}/v1/ingest/events"))
        .bearer_auth("secret-ingest-1")
        .json(&IngestEventsRequest { events: vec![] })
        .send()
        .await
        .expect("auth ingest");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    // Fleet without token -> 401; with ingest token -> 401; with read token -> 200
    assert_eq!(
        client
            .get(format!("{url_a}/v1/fleet/agents"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .get(format!("{url_a}/v1/fleet/agents"))
            .bearer_auth("secret-ingest-1")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .get(format!("{url_a}/v1/fleet/agents"))
            .bearer_auth("secret-read-1")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );

    // Mode B (ADR 0008 amendment): --allow-insecure-no-auth + FABRICA_TELEMETRY_INGEST_TOKEN set +
    // FABRICA_TELEMETRY_READ_TOKEN unset -> read routes unauthenticated, ingest STILL enforced!
    let db_b = tmp.path().join("auth_b.db");
    let port_b = free_loopback_port();
    let bind_b = format!("127.0.0.1:{port_b}");
    let url_b = format!("http://{bind_b}");
    let _server_b = spawn_api_server(
        &bind_b,
        &db_b,
        &["--allow-insecure-no-auth"],
        &[
            ("FABRICA_TELEMETRY_INGEST_TOKEN", "secret-ingest-2"),
            ("FABRICA_TELEMETRY_UI_ENABLED", "false"),
        ],
    );
    wait_until_healthy(&url_b).await;

    // Read route works WITHOUT auth
    assert_eq!(
        client
            .get(format!("{url_b}/v1/fleet/agents"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );

    // Ingest route STILL requires FABRICA_TELEMETRY_INGEST_TOKEN
    assert_eq!(
        client
            .post(format!("{url_b}/v1/ingest/events"))
            .json(&IngestEventsRequest { events: vec![] })
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .post(format!("{url_b}/v1/ingest/events"))
            .bearer_auth("secret-ingest-2")
            .json(&IngestEventsRequest { events: vec![] })
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
}

#[derive(Default)]
struct RecordingTimelineClient {
    swept_repos: Mutex<Vec<String>>,
}

impl GitHubTimelineClient for RecordingTimelineClient {
    fn fetch_timeline<'a>(
        &'a self,
        _repo: &'a str,
        _target: GitHubTimelineTarget,
        _etag: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubTimelineBatch>, GitHubTimelineClientError>>
    {
        Box::pin(async { Ok(ConditionalResponse::NotModified) })
    }

    fn fetch_issue_snapshot<'a>(
        &'a self,
        _repo: &'a str,
        _issue_number: u64,
        _etag: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubIssueSnapshot>, GitHubTimelineClientError>>
    {
        Box::pin(async { Ok(ConditionalResponse::NotModified) })
    }

    fn fetch_pr_snapshot<'a>(
        &'a self,
        _repo: &'a str,
        _pr_number: u64,
        _etag: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubPrSnapshot>, GitHubTimelineClientError>>
    {
        Box::pin(async { Ok(ConditionalResponse::NotModified) })
    }

    fn list_recently_updated_issues<'a>(
        &'a self,
        repo: &'a str,
        _since: DateTime<Utc>,
        _etag: Option<&'a str>,
    ) -> BoxFuture<
        'a,
        Result<ConditionalResponse<Vec<GitHubIssueSnapshot>>, GitHubTimelineClientError>,
    > {
        self.swept_repos.lock().unwrap().push(repo.to_string());
        Box::pin(async { Ok(ConditionalResponse::NotModified) })
    }
}

#[tokio::test]
async fn reconciler_respects_explicit_allowlist_vs_dynamic_sqlite_discovery() {
    let store: Arc<dyn TelemetryStore> =
        Arc::new(SqliteTelemetryStore::open_in_memory().expect("in-memory sqlite"));
    let ingestion = TelemetryIngestionService::new(Arc::clone(&store));

    let now = Utc::now();
    ingestion
        .ingest_events(IngestEventsRequest {
            events: vec![
                sample_heartbeat("rec-hb-1", "octo/one", "agent-1[bot]", "run-1", now),
                sample_heartbeat("rec-hb-2", "octo/two", "agent-2[bot]", "run-2", now),
            ],
        })
        .await
        .expect("ingest events into sqlite");

    // 1. Dynamic discovery (empty allowlist) discovers both observed repos
    let client_dyn = Arc::new(RecordingTimelineClient::default());
    let reconciler_dyn = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client_dyn),
        ReconcilerConfig::default(),
    );
    let discovered = reconciler_dyn
        .discover_target_repos()
        .await
        .expect("discover repos");
    assert_eq!(discovered, vec!["octo/one", "octo/two"]);

    // 2. Explicit allowlist restricts strictly to configured repos
    let client_allow = Arc::new(RecordingTimelineClient::default());
    let reconciler_allow = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::clone(&client_allow),
        ReconcilerConfig::for_repos(["octo/two"]),
    );
    let allowed = reconciler_allow
        .discover_target_repos()
        .await
        .expect("allowlist repos");
    assert_eq!(allowed, vec!["octo/two"]);
}

#[tokio::test]
async fn fleet_escalation_pages_require_read_auth_and_exact_scope() {
    use reqwest::StatusCode;
    use serde_json::{Value, json};

    async fn page(request: reqwest::RequestBuilder) -> Value {
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.json().await.unwrap()
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fleet.db");
    let store = SqliteTelemetryStore::open(&path).unwrap();
    let now = Utc::now() - ChronoDuration::days(90);
    let mut triggers = Vec::new();
    let mut labels = Vec::new();
    for n in 1..=501 {
        let mut trigger = LogRecord::new(
            LogLevel::Info,
            events::ESCALATION_TRIGGERED,
            &CorrelationContext {
                repo: "octo/demo".into(),
                agent: "a[bot]".into(),
                pr_number: Some(n),
                ..Default::default()
            },
            now,
            serde_json::Map::new(),
        );
        trigger.event_id = format!("trigger-{n:03}");
        trigger.fields.insert("url".into(), json!("private"));
        triggers.push(trigger);
        labels.push(StoredGitHubTimelineEvent {
            repo: "octo/demo".into(),
            entity_type: "pr".into(),
            entity_number: n,
            github_event_id: format!("hold-{n}"),
            event_type: "labeled".into(),
            label_name: Some("needs-human".into()),
            actor: None,
            pr_number: None,
            merge_commit_sha: None,
            state_reason: None,
            occurred_at: now,
        });
    }
    store.ingest_events(&triggers).await.unwrap();
    store.upsert_github_timeline_events(&labels).await.unwrap();
    let bind = format!("127.0.0.1:{}", free_loopback_port());
    let _server = spawn_api_server(
        &bind,
        &path,
        &[],
        &[
            ("FABRICA_TELEMETRY_INGEST_TOKEN", "ingest-secret"),
            ("FABRICA_TELEMETRY_READ_TOKEN", "read-secret"),
        ],
    );
    wait_until_healthy(&format!("http://{bind}")).await;
    let client = reqwest::Client::new();
    let endpoint = format!("http://{bind}/v1/fleet/escalations");
    let scope = "repo=octo/demo&agent=a%5Bbot%5D";
    let read = |query: &str| {
        client
            .get(format!("{endpoint}?{query}"))
            .bearer_auth("read-secret")
    };
    let request = client.get(format!("{endpoint}?{scope}"));
    assert_eq!(
        request.try_clone().unwrap().send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request
            .bearer_auth("ingest-secret")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let empty = page(read("repo=octo/demo&agent=other")).await;
    assert_eq!(empty, json!({"items": [], "total": 0, "issue_count": 0}));
    let first = page(read("repo=%20octo/demo&agent=a%5Bbot%5D%20")).await;
    assert_eq!(first["items"].as_array().unwrap().len(), 50);
    assert_eq!(first["total"], 501);
    assert_eq!(first["issue_count"], 0);
    assert!(!first.to_string().contains("private"));
    let large = page(read(&format!("{scope}&limit=999"))).await;
    assert_eq!(large["items"].as_array().unwrap().len(), 500);
    let cursor = large["next_cursor"].as_str().unwrap();
    let last = page(read(scope).query(&[("cursor", cursor)])).await;
    assert_eq!(last["total"], 501);
    assert_eq!(last["items"].as_array().unwrap().len(), 1);
    assert_eq!(last["items"][0]["pr_number"], 1);
    assert!(last.get("next_cursor").is_none());
    for query in [
        "agent=a",
        "repo=octo/demo",
        "repo=%20&agent=a",
        "repo=octo/demo&agent=%20",
        "repo=a&repo=b&agent=a",
        "repo=a&agent=a&agent=b",
        "repo=a&agent=a&limit=abc",
        "repo=a&agent=a&limit=0",
        "repo=a&agent=a&cursor=",
        "repo=a&agent=a&cursor=invalid",
        &format!("repo=octo/demo&agent=b&cursor={cursor}"),
        &format!("repo=octo/other&agent=a%5Bbot%5D&cursor={cursor}"),
    ] {
        assert_eq!(
            read(query).send().await.unwrap().status(),
            StatusCode::BAD_REQUEST,
            "{query}"
        );
    }
}

#[tokio::test]
async fn reconciles_original_escalation_threads_through_github_and_sqlite() {
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::IntoResponse;
    use axum::{Json, Router, extract::Path, routing::get};
    use fabrica_core::escalations::EscalationStatus::{Outstanding, Resolved, Unknown};
    use fabrica_core::secret::{SecretRedactor, SecretString};
    use fabrica_core::telemetry::DiagnosticTarget::{Issue, Pr};
    use fabrica_github::timeline::HttpGitHubTimelineClient;
    use fabrica_telemetry::query_escalations;
    use serde_json::json;

    let repo = "octo/demo";
    let at = |minute: i64| DateTime::from_timestamp(1_800_000_000 + minute * 60, 0).unwrap();
    let trigger = |issue_number: Option<u64>, pr_number| {
        let mut record = LogRecord::new(
            LogLevel::Info,
            events::ESCALATION_TRIGGERED,
            &CorrelationContext {
                agent: "original".into(),
                repo: repo.into(),
                issue_number,
                issue_trace_id: issue_number.map(|n| compute_issue_trace_id(repo, n)),
                pr_number: Some(pr_number),
                ..Default::default()
            },
            at(2),
            serde_json::Map::new(),
        );
        record.event_id = format!("trigger-{pr_number}");
        record.fields.insert("label".into(), json!("needs-human"));
        record
    };
    let timelines = Arc::new(Mutex::new(BTreeMap::<u64, Vec<serde_json::Value>>::new()));
    let append = |number, event: &str, minute| {
        let mut row = json!({"id": minute, "event": event, "created_at": at(minute)});
        if matches!(event, "labeled" | "unlabeled") {
            row["label"] = json!({"name": "needs-human"});
        }
        timelines
            .lock()
            .unwrap()
            .entry(number)
            .or_default()
            .push(row);
    };
    let data = Arc::clone(&timelines);
    let snapshot = move |number| {
        json!({
            "number": number, "state": "open", "created_at": at(0), "updated_at": at(1)
        })
    };
    let app = Router::new()
        .route(
            "/repos/octo/demo/issues/{number}/timeline",
            get(
                move |Path(number): Path<u64>, headers: HeaderMap| async move {
                    let events = data
                        .lock()
                        .unwrap()
                        .get(&number)
                        .cloned()
                        .unwrap_or_default();
                    let etag = format!("\"{number}-{}\"", events.len());
                    if headers
                        .get(header::IF_NONE_MATCH)
                        .is_some_and(|tag| tag == &etag)
                    {
                        return StatusCode::NOT_MODIFIED.into_response();
                    }
                    ([(header::ETAG, etag)], Json(events)).into_response()
                },
            ),
        )
        .route(
            "/repos/octo/demo/issues/7",
            get(move |headers: HeaderMap| async move {
                if headers.contains_key(header::IF_NONE_MATCH) {
                    return StatusCode::NOT_MODIFIED.into_response();
                }
                ([(header::ETAG, "\"open\"")], Json(snapshot(7))).into_response()
            }),
        )
        .route(
            "/repos/octo/demo/pulls/17",
            get(move || async move { Json(snapshot(17)) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = HttpGitHubTimelineClient::from_read_only_token(
        SecretString::new("github_pat_readonly_test_123"),
        SecretRedactor::new(),
    )
    .unwrap()
    .with_api_base_url(format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let store = Arc::new(SqliteTelemetryStore::open_in_memory().unwrap());
    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::new(client),
        ReconcilerConfig::default(),
    );
    let poll = || reconciler.reconcile_active_issues(repo, at(10));
    let query = || query_escalations(store.as_ref(), repo, None);

    // No heartbeat, participant or issue lifecycle exists for PR-only work.
    store.ingest_events(&[trigger(None, 11)]).await.unwrap();
    assert_eq!(reconciler.discover_target_repos().await.unwrap(), [repo]);
    poll().await.unwrap();
    assert_eq!(query().await.unwrap().items[&Pr(11)].latest.status, Unknown);
    append(11, "labeled", 1);
    assert_eq!(poll().await.unwrap().issues_reconciled, 0);
    assert_eq!(
        query().await.unwrap().items[&Pr(11)].latest.status,
        Outstanding
    );
    assert_eq!(poll().await.unwrap().inserted_github_events, 0);
    append(11, "closed", 3);
    poll().await.unwrap();
    assert_eq!(
        query().await.unwrap().items[&Pr(11)].latest.status,
        Resolved { at: at(3) }
    );
    append(11, "reopened", 4);
    poll().await.unwrap();
    assert_eq!(query().await.unwrap().items[&Pr(11)].latest.status, Unknown);
    append(11, "merged", 5);
    poll().await.unwrap();
    assert_eq!(
        query().await.unwrap().items[&Pr(11)].latest.status,
        Resolved { at: at(5) }
    );
    let rows = store.list_github_work_events(repo, &[11]).await.unwrap();
    assert_eq!(rows.len(), 4);
    assert!(
        rows.iter()
            .all(|row| row.entity_type == "pr" && row.entity_number == 11)
    );

    store.ingest_events(&[trigger(Some(7), 17)]).await.unwrap();
    append(7, "labeled", 2);
    append(17, "labeled", 1);
    append(17, "closed", 3);
    let mut review = json!({
        "id": 99, "state": "changes_requested", "user": {"login":"peer"},
        "submitted_at": at(2), "body":"Related to #11"
    });
    let delivery = json!({
        "action":"submitted", "repository":{"id":31, "full_name":repo},
        "installation":{"id":21}, "pull_request":{"number":17}, "review":review
    });
    let receipt = fabrica_telemetry::webhook::normalize_webhook(
        "pull_request_review",
        &serde_json::to_vec(&delivery).unwrap(),
    )
    .unwrap()
    .unwrap();
    review["event"] = json!("reviewed");
    review["state"] = json!("CHANGES_REQUESTED");
    timelines.lock().unwrap().get_mut(&17).unwrap().push(review);
    assert_eq!(poll().await.unwrap().failed_issues, 0);
    // Only the PR was blocked during the first minute of the wait.
    let first = store.get_issue_lifecycle(repo, 7).await.unwrap().unwrap();
    assert_eq!(first.human_wait_ms, 9 * 60_000);
    append(7, "unlabeled", 4);
    poll().await.unwrap();
    assert_eq!(
        query().await.unwrap().items[&Issue(7)].latest.status,
        Outstanding
    );
    append(17, "unlabeled", 6);
    poll().await.unwrap();
    server.abort();
    let linked = store.get_issue_github_timeline(repo, 7).await.unwrap();
    let reviews: Vec<_> = linked
        .iter()
        .filter(|e| e.event_type == "reviewed")
        .collect();
    assert_eq!(reviews.len(), 1);
    let row = reviews[0];
    let fact = &receipt.facts[0];
    let fabrica_core::webhook::TimelineChange::Reviewed { state, .. } = fact.change else {
        panic!("expected submitted review")
    };
    assert_eq!(row.repo, receipt.wakeup.repo);
    assert_eq!(row.entity_type, "pr");
    assert_eq!(row.entity_number, receipt.wakeup.pr.unwrap().get());
    assert_eq!(row.github_event_id, fact.change.stable_id().unwrap());
    assert_eq!(row.occurred_at, fact.occurred_at);
    assert_eq!(row.actor, fact.actor);
    assert_eq!(json!(row.state_reason), json!(state));
    assert_eq!(store.get_issue_github_timeline(repo, 17).await.unwrap(), []);
    let snapshot = query().await.unwrap();
    assert_eq!(snapshot.items.len(), 2);
    assert_eq!(
        snapshot.items[&Issue(7)].latest.status,
        Resolved { at: at(6) }
    );
    let key = (repo.to_owned(), 7);
    let issues = store
        .get_issue_lifecycles_batch(std::slice::from_ref(&key))
        .await
        .unwrap();
    assert_eq!(issues[&key].closed_at, None);
    assert_eq!(issues[&key].human_wait_ms, 5 * 60_000);
}

#[derive(Debug, Clone)]
struct SseFrame {
    event: Option<String>,
    id: Option<String>,
    data: String,
}

struct ReqwestSseReader {
    response: reqwest::Response,
    buffer: String,
}

impl ReqwestSseReader {
    fn new(response: reqwest::Response) -> Self {
        Self {
            response,
            buffer: String::new(),
        }
    }

    async fn next_frame(&mut self) -> Option<SseFrame> {
        loop {
            if let Some(frame) = parse_sse_frame(&self.next_block().await?) {
                return Some(frame);
            }
        }
    }

    async fn next_block(&mut self) -> Option<String> {
        loop {
            if let Some(idx) = self.buffer.find("\n\n") {
                let block = self.buffer[..idx].to_string();
                self.buffer.drain(..idx + 2);
                return Some(block);
            }
            let chunk = self.response.chunk().await.expect("SSE chunk")?;
            let text = String::from_utf8_lossy(&chunk).replace("\r\n", "\n");
            self.buffer.push_str(&text);
        }
    }
}

fn parse_sse_frame(block: &str) -> Option<SseFrame> {
    let mut event = None;
    let mut id = None;
    let mut data = Vec::new();
    for line in block.lines() {
        if line.starts_with(':') || line.is_empty() {
            continue;
        }
        if let Some(val) = line.strip_prefix("event:") {
            event = Some(val.trim().to_string());
        } else if let Some(val) = line.strip_prefix("id:") {
            id = Some(val.trim().to_string());
        } else if let Some(val) = line.strip_prefix("data:") {
            data.push(val.trim_start().to_string());
        }
    }
    if event.is_none() && id.is_none() && data.is_empty() {
        return None;
    }
    Some(SseFrame {
        event,
        id,
        data: data.join("\n"),
    })
}

#[tokio::test]
async fn sse_stream_e2e_live_delivery_filtering_replay_resync_heartbeat_and_auth() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("sse_e2e.db");
    let port = free_loopback_port();
    let bind = format!("127.0.0.1:{port}");
    let base_url = format!("http://{bind}");

    let _server = spawn_api_server(
        &bind,
        &db_path,
        &[
            "--stream-replay-window",
            "2",
            "--stream-heartbeat-interval-ms",
            "100",
        ],
        &[
            ("FABRICA_TELEMETRY_INGEST_TOKEN", "sse-ingest-tok"),
            ("FABRICA_TELEMETRY_READ_TOKEN", "sse-read-tok"),
        ],
    );
    wait_until_healthy(&base_url).await;

    let client = reqwest::Client::new();

    // 1. Read-route auth enforcement on GET /v1/stream/events
    assert_eq!(
        client
            .get(format!("{base_url}/v1/stream/events"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .get(format!("{base_url}/v1/stream/events"))
            .bearer_auth("sse-ingest-tok")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    // 2. Open filtered live stream (topics=fleet,events, repo=octo/demo, agent=agent-a[bot])
    let sse_resp = client
        .get(format!(
            "{base_url}/v1/stream/events?topics=fleet,events&repo=octo/demo&agent=agent-a%5Bbot%5D"
        ))
        .bearer_auth("sse-read-tok")
        .send()
        .await
        .expect("open SSE stream");
    assert_eq!(sse_resp.status(), reqwest::StatusCode::OK);
    assert!(
        sse_resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let mut reader = ReqwestSseReader::new(sse_resp);

    // Ingest events for another repo, another agent, and matching target
    let now = Utc::now();
    let mut target = sample_heartbeat("e2e-3", "octo/demo", "agent-a[bot]", "run-3", now);
    target.fields.insert(
        "revision".into(),
        serde_json::json!({
            "mode": "auto", "build_sha": "aaaaaaaaaaaa",
            "observation": {
                "default_branch_sha": "b".repeat(40), "observed_at": now, "restart_pending": true
            }
        }),
    );
    let ingest_resp = client
        .post(format!("{base_url}/v1/ingest/events"))
        .bearer_auth("sse-ingest-tok")
        .json(&IngestEventsRequest {
            events: vec![
                sample_heartbeat("e2e-1", "octo/other", "agent-a[bot]", "run-1", now),
                sample_heartbeat("e2e-2", "octo/demo", "agent-b[bot]", "run-2", now),
                target,
            ],
        })
        .send()
        .await
        .expect("ingest batch");
    assert_eq!(ingest_resp.status(), reqwest::StatusCode::OK);

    // Expect matching telemetry.event (seq 3), fleet.updated (id 3), and stream.heartbeat
    let mut got_telemetry = false;
    let mut got_fleet = false;
    let mut got_heartbeat = false;
    let mut last_seq: i64 = 0;

    for _ in 0..8 {
        let frame = tokio::time::timeout(Duration::from_secs(3), reader.next_frame())
            .await
            .expect("SSE frame timeout")
            .expect("SSE frame");
        if let Some(id_str) = frame.id.as_deref() {
            let id_num: i64 = id_str.parse().expect("numeric SSE id");
            assert!(id_num >= last_seq, "SSE id must be monotonic");
            last_seq = id_num;
        }
        match frame.event.as_deref() {
            Some(SSE_EVENT_TELEMETRY_EVENT) => {
                let parsed: TelemetryStreamEvent = serde_json::from_str(&frame.data).unwrap();
                assert_eq!(parsed.record.event_id, "e2e-3");
                assert_eq!(parsed.seq, 3);
                got_telemetry = true;
            }
            Some(SSE_EVENT_FLEET_UPDATED) => {
                let parsed: FleetUpdatedEvent = serde_json::from_str(&frame.data).unwrap();
                assert_eq!(parsed.agent.repo, "octo/demo");
                assert_eq!(parsed.agent.agent, "agent-a[bot]");
                assert_eq!(parsed.agent.revision_status, RevisionStatus::Pending);
                assert_eq!(
                    parsed
                        .agent
                        .revision
                        .unwrap()
                        .observation
                        .unwrap()
                        .observed_at,
                    now
                );
                got_fleet = true;
            }
            Some(SSE_EVENT_STREAM_HEARTBEAT) => {
                let parsed: StreamHeartbeatEvent = serde_json::from_str(&frame.data).unwrap();
                if got_telemetry {
                    assert_eq!(parsed.last_seq, Some(3));
                    got_heartbeat = true;
                }
            }
            other => panic!("unexpected SSE event: {other:?}"),
        }
        if got_telemetry && got_fleet && got_heartbeat {
            break;
        }
    }
    assert!(got_telemetry && got_fleet && got_heartbeat);
    drop(reader);

    // 3. Last-Event-ID replay within bounded window (window=2): replay seq 2 and 3
    let replay_resp = client
        .get(format!("{base_url}/v1/stream/events?topics=events"))
        .bearer_auth("sse-read-tok")
        .header("Last-Event-ID", "1")
        .send()
        .await
        .expect("replay SSE stream");
    assert_eq!(replay_resp.status(), reqwest::StatusCode::OK);
    let mut replay_reader = ReqwestSseReader::new(replay_resp);

    let mut replayed_seqs = Vec::new();
    while replayed_seqs.len() < 2 {
        let frame = tokio::time::timeout(Duration::from_secs(3), replay_reader.next_frame())
            .await
            .expect("replay frame timeout")
            .expect("replay frame");
        if frame.event.as_deref() == Some(SSE_EVENT_TELEMETRY_EVENT) {
            let parsed: TelemetryStreamEvent = serde_json::from_str(&frame.data).unwrap();
            replayed_seqs.push(parsed.seq);
        }
    }
    assert_eq!(replayed_seqs, vec![2, 3]);
    drop(replay_reader);

    // 4. Last-Event-ID replay overflow (3 missed events > replay_window=2) -> stream.resync_required
    let overflow_resp = client
        .get(format!("{base_url}/v1/stream/events"))
        .bearer_auth("sse-read-tok")
        .header("Last-Event-ID", "0")
        .send()
        .await
        .expect("overflow SSE stream");
    assert_eq!(overflow_resp.status(), reqwest::StatusCode::OK);
    let mut overflow_reader = ReqwestSseReader::new(overflow_resp);

    let resync_frame = tokio::time::timeout(Duration::from_secs(3), overflow_reader.next_frame())
        .await
        .expect("resync frame timeout")
        .expect("resync frame");
    assert_eq!(
        resync_frame.event.as_deref(),
        Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
    );
    let resync: StreamResyncRequiredEvent = serde_json::from_str(&resync_frame.data).unwrap();
    assert_eq!(resync.reason, "replay_window_exceeded");
    assert_eq!(resync.last_event_id, Some(0));
    assert_eq!(resync.replay_window, 2);
}

#[tokio::test]
async fn wakeups_are_live_only_and_isolated_from_other_repositories_and_dashboard_replay() {
    use fabrica_core::secret::{SecretRedactor, SecretString};
    use fabrica_core::webhook::{GitHubWakeup, WakeupKind};
    use fabrica_telemetry::TelemetryAuthConfig;
    use std::num::NonZeroU64;

    let store = Arc::new(SqliteTelemetryStore::open_in_memory().unwrap());
    let hub = TelemetryEventHub::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let auth = TelemetryAuthConfig {
        read_token: Some(SecretString::new("read")),
        ..Default::default()
    }
    .resolve(addr)
    .unwrap();
    let router = build_telemetry_router(
        store.clone(),
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::new(),
        TelemetryServerConfig {
            auth,
            event_hub: Some(hub.clone()),
            ..Default::default()
        },
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let subscribe = async |query: &str, last_id: Option<&str>| {
        let mut req = client
            .get(format!("http://{addr}/v1/stream/events{query}"))
            .bearer_auth("read");
        if let Some(id) = last_id {
            req = req.header("last-event-id", id);
        }
        let response = req.send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        ReqwestSseReader::new(response)
    };
    let demo = "?topics=wakeups&repo=acme%2Fdemo";
    let mut first = subscribe(demo, None).await;
    let mut second = subscribe("?topics=wakeups&repo=acme%2Fother", None).await;
    let mut dashboard = subscribe("", None).await;
    let mut empty = subscribe("?topics=", None).await;
    let discovery = |number| {
        GitHubWakeup::new(
            "acme/demo".into(),
            WakeupKind::Discovery,
            NonZeroU64::new(number),
            None,
            None,
        )
        .unwrap()
    };
    let ci = GitHubWakeup::new(
        "acme/other".into(),
        WakeupKind::Ci,
        None,
        NonZeroU64::new(42),
        Some("0123456789abcdef0123456789abcdef01234567".into()),
    )
    .unwrap();
    hub.publish_wakeup(discovery(7));
    hub.publish_wakeup(ci);
    let event = sample_heartbeat("ev-1", "acme/demo", "alice", "run", Utc::now());
    TelemetryIngestionService::new(store.clone())
        .with_event_hub(hub.clone())
        .ingest_events(IngestEventsRequest {
            events: vec![event],
        })
        .await
        .unwrap();
    hub.publish_wakeup(discovery(8));
    for (reader, expected) in [
        (
            &mut first,
            r#"{"v":1,"repo":"acme/demo","kind":"discovery","issue":7}"#,
        ),
        (
            &mut second,
            r#"{"v":1,"repo":"acme/other","kind":"ci","pr":42,"head_sha":"0123456789abcdef0123456789abcdef01234567"}"#,
        ),
    ] {
        assert_eq!(
            reader.next_block().await.unwrap(),
            format!("event: github.wakeup\ndata: {expected}")
        );
    }
    assert_eq!(
        first.next_frame().await.unwrap().data,
        r#"{"v":1,"repo":"acme/demo","kind":"discovery","issue":8}"#
    );
    drop(first);
    hub.publish_wakeup(discovery(9));
    let mut reconnected = subscribe(demo, Some("0")).await;
    hub.publish_wakeup(discovery(10));
    let frame = reconnected.next_frame().await.unwrap();
    assert_eq!(frame.id, None);
    assert_eq!(
        frame.data,
        r#"{"v":1,"repo":"acme/demo","kind":"discovery","issue":10}"#
    );

    let mut replay = subscribe("?topics=events", Some("0")).await;
    for reader in [&mut dashboard, &mut empty, &mut replay] {
        let frame = reader.next_frame().await.unwrap();
        assert_eq!(frame.event.as_deref(), Some(SSE_EVENT_TELEMETRY_EVENT));
        assert_eq!(frame.id.as_deref(), Some("1"));
    }
    assert_eq!(store.latest_event_seq().await.unwrap(), 1);
    server.abort();
}

#[tokio::test]
async fn sse_stream_delivers_reconciler_lifecycle_updated_over_sqlite() {
    struct SingleIssueClient;

    impl GitHubTimelineClient for SingleIssueClient {
        fn fetch_timeline<'a>(
            &'a self,
            _repo: &'a str,
            _target: GitHubTimelineTarget,
            _etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<GitHubTimelineBatch>, GitHubTimelineClientError>,
        > {
            Box::pin(async {
                Ok(ConditionalResponse::Modified {
                    value: GitHubTimelineBatch::default(),
                    etag: Some("\"tl-1\"".to_string()),
                })
            })
        }

        fn fetch_issue_snapshot<'a>(
            &'a self,
            _repo: &'a str,
            issue_number: u64,
            _etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<GitHubIssueSnapshot>, GitHubTimelineClientError>,
        > {
            Box::pin(async move {
                let now = Utc::now();
                Ok(ConditionalResponse::Modified {
                    value: GitHubIssueSnapshot {
                        number: issue_number,
                        state: "open".to_string(),
                        state_reason: None,
                        labels: vec![],
                        created_at: now - ChronoDuration::minutes(5),
                        closed_at: None,
                        updated_at: now,
                    },
                    etag: Some("\"iss-1\"".to_string()),
                })
            })
        }

        fn fetch_pr_snapshot<'a>(
            &'a self,
            _repo: &'a str,
            _pr_number: u64,
            _etag: Option<&'a str>,
        ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubPrSnapshot>, GitHubTimelineClientError>>
        {
            Box::pin(async { Ok(ConditionalResponse::NotModified) })
        }

        fn list_recently_updated_issues<'a>(
            &'a self,
            _repo: &'a str,
            _since: DateTime<Utc>,
            _etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<Vec<GitHubIssueSnapshot>>, GitHubTimelineClientError>,
        > {
            Box::pin(async { Ok(ConditionalResponse::NotModified) })
        }
    }

    let store: Arc<dyn TelemetryStore> =
        Arc::new(SqliteTelemetryStore::open_in_memory().expect("sqlite"));
    let hub = TelemetryEventHub::new();
    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::new(SingleIssueClient),
        ReconcilerConfig::for_repos(["octo/demo"]),
    )
    .with_event_hub(hub.clone());

    let router = build_telemetry_router(
        Arc::clone(&store),
        Arc::new(NoopRepoSyncStatusProvider),
        fabrica_core::secret::SecretRedactor::new(),
        TelemetryServerConfig {
            event_hub: Some(hub),
            stream_heartbeat_interval: Duration::from_secs(60),
            ..TelemetryServerConfig::default()
        },
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::new();
    let resp = client
        .get(format!(
            "http://{addr}/v1/stream/events?topics=lifecycle&repo=octo/demo"
        ))
        .send()
        .await
        .expect("connect SSE");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let mut reader = ReqwestSseReader::new(resp);

    reconciler
        .reconcile_issue("octo/demo", 118, None, Utc::now())
        .await
        .expect("reconcile issue");

    let frame = tokio::time::timeout(Duration::from_secs(3), reader.next_frame())
        .await
        .expect("lifecycle frame timeout")
        .expect("lifecycle frame");
    assert_eq!(frame.event.as_deref(), Some(SSE_EVENT_LIFECYCLE_UPDATED));
    assert_eq!(frame.id.as_deref(), Some("0"));
    let parsed: LifecycleUpdatedEvent = serde_json::from_str(&frame.data).unwrap();
    assert_eq!(parsed.lifecycle.repo, "octo/demo");
    assert_eq!(parsed.lifecycle.issue_number, 118);

    // Pre-ingest events into SQLite, open a new initial connection, and verify that both
    // seq: None reconciler lifecycle frames and idle heartbeats carry the persisted watermark
    // without replaying pre-connect events on reconnect.
    let now = Utc::now();
    let ingested = store
        .ingest_events(&[
            sample_heartbeat("sql-wm-1", "octo/demo", "agent-a[bot]", "run-wm", now),
            sample_heartbeat(
                "sql-wm-2",
                "octo/demo",
                "agent-a[bot]",
                "run-wm",
                now + ChronoDuration::seconds(1),
            ),
        ])
        .await
        .expect("ingest pre-connect events");
    let latest_seq = ingested.accepted_event_seqs.last().unwrap().1;
    assert_eq!(store.latest_event_seq().await.unwrap(), latest_seq);

    let seeded_resp = client
        .get(format!(
            "http://{addr}/v1/stream/events?topics=lifecycle&repo=octo/demo"
        ))
        .send()
        .await
        .expect("connect seeded SSE");
    assert_eq!(seeded_resp.status(), reqwest::StatusCode::OK);
    let mut seeded_reader = ReqwestSseReader::new(seeded_resp);

    reconciler
        .reconcile_issue("octo/demo", 119, None, Utc::now())
        .await
        .expect("reconcile second issue");

    let seeded_frame = tokio::time::timeout(Duration::from_secs(3), seeded_reader.next_frame())
        .await
        .expect("seeded lifecycle frame timeout")
        .expect("seeded lifecycle frame");
    assert_eq!(
        seeded_frame.event.as_deref(),
        Some(SSE_EVENT_LIFECYCLE_UPDATED)
    );
    assert_eq!(
        seeded_frame.id.as_deref(),
        Some(latest_seq.to_string().as_str())
    );
    drop(seeded_reader);

    // Reconnect with that seeded watermark on combined lifecycle+events: server must emit
    // projection_topic_reconnect immediately without replaying pre-connect events 1..=2.
    let reconnect_resp = client
        .get(format!(
            "http://{addr}/v1/stream/events?topics=lifecycle,events&repo=octo/demo"
        ))
        .header("Last-Event-ID", seeded_frame.id.as_deref().unwrap())
        .send()
        .await
        .expect("reconnect SSE with seeded id");
    assert_eq!(reconnect_resp.status(), reqwest::StatusCode::OK);
    let mut reconnect_reader = ReqwestSseReader::new(reconnect_resp);

    let resync_frame = tokio::time::timeout(Duration::from_secs(3), reconnect_reader.next_frame())
        .await
        .expect("seeded reconnect resync timeout")
        .expect("seeded reconnect resync");
    assert_eq!(
        resync_frame.event.as_deref(),
        Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
    );
    assert_eq!(
        resync_frame.id.as_deref(),
        Some(latest_seq.to_string().as_str())
    );
    let resync: StreamResyncRequiredEvent = serde_json::from_str(&resync_frame.data).unwrap();
    assert_eq!(resync.reason, RESYNC_REASON_PROJECTION_TOPIC_RECONNECT);
    assert_eq!(resync.last_event_id, Some(latest_seq));

    server_handle.abort();
}

#[tokio::test]
async fn sse_stream_reconnect_with_last_event_id_emits_resync_required_for_projection_topics_over_sqlite()
 {
    struct StaticIssueClient;

    impl GitHubTimelineClient for StaticIssueClient {
        fn fetch_timeline<'a>(
            &'a self,
            _repo: &'a str,
            _target: GitHubTimelineTarget,
            _etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<GitHubTimelineBatch>, GitHubTimelineClientError>,
        > {
            Box::pin(async {
                Ok(ConditionalResponse::Modified {
                    value: GitHubTimelineBatch::default(),
                    etag: Some("\"tl-reconnect\"".to_string()),
                })
            })
        }

        fn fetch_issue_snapshot<'a>(
            &'a self,
            _repo: &'a str,
            issue_number: u64,
            _etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<GitHubIssueSnapshot>, GitHubTimelineClientError>,
        > {
            Box::pin(async move {
                let now = Utc::now();
                Ok(ConditionalResponse::Modified {
                    value: GitHubIssueSnapshot {
                        number: issue_number,
                        state: "open".to_string(),
                        state_reason: None,
                        labels: vec![],
                        created_at: now - ChronoDuration::minutes(5),
                        closed_at: None,
                        updated_at: now,
                    },
                    etag: Some(format!("\"iss-{issue_number}\"")),
                })
            })
        }

        fn fetch_pr_snapshot<'a>(
            &'a self,
            _repo: &'a str,
            _pr_number: u64,
            _etag: Option<&'a str>,
        ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubPrSnapshot>, GitHubTimelineClientError>>
        {
            Box::pin(async { Ok(ConditionalResponse::NotModified) })
        }

        fn list_recently_updated_issues<'a>(
            &'a self,
            _repo: &'a str,
            _since: DateTime<Utc>,
            _etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<Vec<GitHubIssueSnapshot>>, GitHubTimelineClientError>,
        > {
            Box::pin(async { Ok(ConditionalResponse::NotModified) })
        }
    }

    let store: Arc<dyn TelemetryStore> =
        Arc::new(SqliteTelemetryStore::open_in_memory().expect("sqlite"));
    let hub = TelemetryEventHub::new();
    let reconciler = GitHubTimelineReconciler::new(
        Arc::clone(&store),
        Arc::new(StaticIssueClient),
        ReconcilerConfig::for_repos(["octo/demo"]),
    )
    .with_event_hub(hub.clone());

    let router = build_telemetry_router(
        Arc::clone(&store),
        Arc::new(NoopRepoSyncStatusProvider),
        fabrica_core::secret::SecretRedactor::new(),
        TelemetryServerConfig {
            event_hub: Some(hub),
            stream_replay_window: 10,
            stream_heartbeat_interval: Duration::from_secs(60),
            ..TelemetryServerConfig::default()
        },
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::new();
    let now = Utc::now();

    // 1. topics=fleet: connect, receive seq 1, disconnect, miss seq 2, reconnect with Last-Event-ID=1
    let fleet_resp = client
        .get(format!("{base_url}/v1/stream/events?topics=fleet"))
        .send()
        .await
        .expect("connect fleet SSE");
    assert_eq!(fleet_resp.status(), reqwest::StatusCode::OK);
    let mut fleet_reader = ReqwestSseReader::new(fleet_resp);

    let r1 = client
        .post(format!("{base_url}/v1/ingest/events"))
        .json(&IngestEventsRequest {
            events: vec![sample_heartbeat(
                "rc-1",
                "octo/demo",
                "agent-a[bot]",
                "run-1",
                now,
            )],
        })
        .send()
        .await
        .expect("ingest rc-1");
    assert_eq!(r1.status(), reqwest::StatusCode::OK);

    let first_fleet = tokio::time::timeout(Duration::from_secs(3), fleet_reader.next_frame())
        .await
        .expect("initial fleet frame timeout")
        .expect("initial fleet frame");
    assert_eq!(first_fleet.event.as_deref(), Some(SSE_EVENT_FLEET_UPDATED));
    assert_eq!(first_fleet.id.as_deref(), Some("1"));
    drop(fleet_reader);

    // Missed escalation during disconnect (seq 2), without a new heartbeat.
    let mut trigger = sample_heartbeat("rc-2", "octo/demo", "agent-a[bot]", "run-1", now);
    trigger.event = events::ESCALATION_TRIGGERED.into();
    trigger.stage = Some(Stage::Feedback.into());
    trigger.fields = fields_from_serialize(&serde_json::json!({
        "label": "needs-human", "reason_code": "blocked", "diagnostic": "not-for-fleet"
    }));
    let r2 = client
        .post(format!("{base_url}/v1/ingest/events"))
        .json(&IngestEventsRequest {
            events: vec![trigger],
        })
        .send()
        .await
        .expect("ingest rc-2");
    assert_eq!(r2.status(), reqwest::StatusCode::OK);

    let fleet_reconnect = client
        .get(format!("{base_url}/v1/stream/events?topics=fleet"))
        .header("Last-Event-ID", "1")
        .send()
        .await
        .expect("reconnect fleet SSE");
    assert_eq!(fleet_reconnect.status(), reqwest::StatusCode::OK);
    let mut fleet_reconnect_reader = ReqwestSseReader::new(fleet_reconnect);

    let fleet_resync_frame =
        tokio::time::timeout(Duration::from_secs(3), fleet_reconnect_reader.next_frame())
            .await
            .expect("fleet resync timeout")
            .expect("fleet resync frame");
    assert_eq!(
        fleet_resync_frame.event.as_deref(),
        Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
    );
    assert_eq!(fleet_resync_frame.id.as_deref(), Some("2"));
    let fleet_resync: StreamResyncRequiredEvent =
        serde_json::from_str(&fleet_resync_frame.data).unwrap();
    assert_eq!(
        fleet_resync.reason,
        RESYNC_REASON_PROJECTION_TOPIC_RECONNECT
    );
    assert_eq!(fleet_resync.last_event_id, Some(1));
    assert_eq!(fleet_resync.replay_window, 10);
    let snapshot = || async {
        client
            .get(format!(
                "{base_url}/v1/fleet/agents?repo=octo/demo&agent=agent-a%5Bbot%5D"
            ))
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap()["agents"][0]
            .clone()
    };
    let restored = snapshot().await;
    assert_eq!(restored["escalation"]["state"], "unknown");
    assert_eq!(restored["escalation"]["stage"], "feedback");
    assert_eq!(restored["outstanding_escalation_count"], 0);
    assert!(!restored.to_string().contains("not-for-fleet"));

    // 2. topics=lifecycle: reconciler emits seq: None lifecycle update while disconnected (0 new telemetry_events)
    reconciler
        .reconcile_issue("octo/demo", 175, None, Utc::now())
        .await
        .expect("reconcile issue 175");

    let lifecycle_reconnect = client
        .get(format!(
            "{base_url}/v1/stream/events?topics=lifecycle&repo=octo/demo"
        ))
        .header("Last-Event-ID", "2")
        .send()
        .await
        .expect("reconnect lifecycle SSE");
    assert_eq!(lifecycle_reconnect.status(), reqwest::StatusCode::OK);
    let mut lifecycle_reader = ReqwestSseReader::new(lifecycle_reconnect);

    let lc_resync_frame =
        tokio::time::timeout(Duration::from_secs(3), lifecycle_reader.next_frame())
            .await
            .expect("lifecycle resync timeout")
            .expect("lifecycle resync frame");
    assert_eq!(
        lc_resync_frame.event.as_deref(),
        Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
    );
    assert_eq!(lc_resync_frame.id.as_deref(), Some("2"));
    let lc_resync: StreamResyncRequiredEvent = serde_json::from_str(&lc_resync_frame.data).unwrap();
    assert_eq!(lc_resync.reason, RESYNC_REASON_PROJECTION_TOPIC_RECONNECT);
    assert_eq!(lc_resync.last_event_id, Some(2));

    // Subsequent live reconciler update streams normally after resync.
    reconciler
        .reconcile_issue("octo/demo", 176, None, Utc::now())
        .await
        .expect("reconcile issue 176");
    let lc_live = tokio::time::timeout(Duration::from_secs(3), lifecycle_reader.next_frame())
        .await
        .expect("live lifecycle timeout")
        .expect("live lifecycle frame");
    assert_eq!(lc_live.event.as_deref(), Some(SSE_EVENT_LIFECYCLE_UPDATED));
    assert_eq!(lc_live.id.as_deref(), Some("2"));
    let lc_live_parsed: LifecycleUpdatedEvent = serde_json::from_str(&lc_live.data).unwrap();
    assert_eq!(lc_live_parsed.lifecycle.issue_number, 176);
    drop(lifecycle_reader);

    // 3. topics=fleet,lifecycle,events (combined): replays seq 2, then emits stream.resync_required
    let combined_reconnect = client
        .get(format!(
            "{base_url}/v1/stream/events?topics=fleet,lifecycle,events"
        ))
        .header("Last-Event-ID", "1")
        .send()
        .await
        .expect("reconnect combined SSE");
    assert_eq!(combined_reconnect.status(), reqwest::StatusCode::OK);
    let mut combined_reader = ReqwestSseReader::new(combined_reconnect);

    let combined_replayed =
        tokio::time::timeout(Duration::from_secs(3), combined_reader.next_frame())
            .await
            .expect("combined replay timeout")
            .expect("combined replay frame");
    assert_eq!(
        combined_replayed.event.as_deref(),
        Some(SSE_EVENT_TELEMETRY_EVENT)
    );
    assert_eq!(combined_replayed.id.as_deref(), Some("2"));

    let combined_resync_frame =
        tokio::time::timeout(Duration::from_secs(3), combined_reader.next_frame())
            .await
            .expect("combined resync timeout")
            .expect("combined resync frame");
    assert_eq!(
        combined_resync_frame.event.as_deref(),
        Some(SSE_EVENT_STREAM_RESYNC_REQUIRED)
    );
    assert_eq!(combined_resync_frame.id.as_deref(), Some("2"));
    let combined_resync: StreamResyncRequiredEvent =
        serde_json::from_str(&combined_resync_frame.data).unwrap();
    assert_eq!(
        combined_resync.reason,
        RESYNC_REASON_PROJECTION_TOPIC_RECONNECT
    );
    assert_eq!(combined_resync.last_event_id, Some(1));
    drop(combined_reader);

    // 4. topics=events only: replays seq 2 and continues directly to live seq 3 without resync
    let events_reconnect = client
        .get(format!("{base_url}/v1/stream/events?topics=events"))
        .header("Last-Event-ID", "1")
        .send()
        .await
        .expect("reconnect events-only SSE");
    assert_eq!(events_reconnect.status(), reqwest::StatusCode::OK);
    let mut events_reader = ReqwestSseReader::new(events_reconnect);

    let ev_replayed = tokio::time::timeout(Duration::from_secs(3), events_reader.next_frame())
        .await
        .expect("events-only replay timeout")
        .expect("events-only replay frame");
    assert_eq!(
        ev_replayed.event.as_deref(),
        Some(SSE_EVENT_TELEMETRY_EVENT)
    );
    assert_eq!(ev_replayed.id.as_deref(), Some("2"));

    let mut next = sample_heartbeat(
        "rc-3",
        "octo/demo",
        "agent-a[bot]",
        "run-1",
        now + ChronoDuration::seconds(2),
    );
    next.issue_number = Some(47);
    next.issue_trace_id = Some(compute_issue_trace_id("octo/demo", 47));
    let r3 = client
        .post(format!("{base_url}/v1/ingest/events"))
        .json(&IngestEventsRequest { events: vec![next] })
        .send()
        .await
        .expect("ingest rc-3");
    assert_eq!(r3.status(), reqwest::StatusCode::OK);

    let ev_live = tokio::time::timeout(Duration::from_secs(3), events_reader.next_frame())
        .await
        .expect("events-only live timeout")
        .expect("events-only live frame");
    assert_eq!(ev_live.event.as_deref(), Some(SSE_EVENT_TELEMETRY_EVENT));
    assert_eq!(ev_live.id.as_deref(), Some("3"));

    let switched =
        tokio::time::timeout(Duration::from_secs(3), fleet_reconnect_reader.next_frame())
            .await
            .unwrap()
            .unwrap();
    let switched = serde_json::from_str::<serde_json::Value>(&switched.data).unwrap();
    assert_eq!(switched["agent"]["issue_number"], 47);
    assert_eq!(switched["agent"]["escalation"], restored["escalation"]);
    assert_eq!(restored["escalation"]["issue_number"], 46);

    let closed = GitHubIssueSnapshot {
        number: 46,
        state: "closed".into(),
        state_reason: None,
        labels: vec![],
        created_at: now - ChronoDuration::minutes(5),
        updated_at: now + ChronoDuration::seconds(3),
        closed_at: Some(now + ChronoDuration::seconds(3)),
    };
    reconciler
        .reconcile_issue("octo/demo", 46, Some(&closed), closed.updated_at)
        .await
        .unwrap();
    let resolved =
        tokio::time::timeout(Duration::from_secs(3), fleet_reconnect_reader.next_frame())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(resolved.event.as_deref(), Some(SSE_EVENT_FLEET_UPDATED));
    let resolved = serde_json::from_str::<serde_json::Value>(&resolved.data).unwrap();
    let current = snapshot().await;
    assert_eq!(resolved["agent"]["escalation"], current["escalation"]);
    assert_eq!(current["escalation"]["state"], "resolved");
    assert_eq!(
        current["escalation"]["resolved_at"],
        serde_json::json!(closed.updated_at)
    );
    assert_eq!(current["issue_number"], 47);

    server_handle.abort();
}

#[cfg(unix)]
mod process_shutdown {
    use super::*;
    use std::io::{ErrorKind, Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::process::ExitStatus;
    use tokio::time::{sleep, timeout};

    const PROMPT: Duration = Duration::from_secs(2);

    async fn start() -> (ChildGuard, SocketAddr) {
        let addr = SocketAddr::from(([127, 0, 0, 1], free_loopback_port()));
        let server = spawn_api_server(
            &addr.to_string(),
            Path::new(":memory:"),
            &["--no-ui", "--stream-heartbeat-interval-ms", "60000"],
            &[],
        );
        timeout(
            Duration::from_secs(10),
            wait_until_healthy(&format!("http://{addr}")),
        )
        .await
        .expect("API startup timed out");
        (server, addr)
    }

    fn signal(server: &ChildGuard, name: &str) {
        let status = Command::new("kill")
            .arg(name)
            .arg(server.0.id().to_string())
            .status()
            .expect("send signal");
        assert!(status.success(), "failed to send {name}");
    }

    async fn exit(server: &mut ChildGuard, limit: Duration) -> (ExitStatus, String) {
        let status = timeout(limit, async {
            loop {
                if let Some(status) = server.0.try_wait().expect("poll API process") {
                    return status;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("API process did not exit in time");
        let mut stderr = String::new();
        server
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        (status, stderr)
    }

    fn stalled_request(addr: SocketAddr) -> TcpStream {
        let mut stream = TcpStream::connect_timeout(&addr, PROMPT).unwrap();
        stream.set_read_timeout(Some(PROMPT)).unwrap();
        stream.set_write_timeout(Some(PROMPT)).unwrap();
        // Wait for the handler to request the body, then deliberately withhold it.
        stream
            .write_all(
                b"POST /v1/ingest/events HTTP/1.1\r\nHost: localhost\r\n\
                  Content-Type: application/json\r\nContent-Length: 32\r\n\
                  Expect: 100-continue\r\n\r\n",
            )
            .unwrap();
        let mut response = [0; 12];
        stream.read_exact(&mut response).unwrap();
        assert_eq!(&response, b"HTTP/1.1 100");
        stream
    }

    #[tokio::test]
    async fn interrupt_closes_sse_and_exits_successfully() {
        let (mut server, addr) = start().await;
        let mut response = timeout(
            PROMPT,
            reqwest::get(format!("http://{addr}/v1/stream/events?topics=events")),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        signal(&server, "-INT");
        let (status, stderr) = exit(&mut server, PROMPT).await;
        assert!(status.success(), "{status}: {stderr}");
        let chunk = timeout(PROMPT, response.chunk()).await.unwrap().unwrap();
        assert!(chunk.is_none(), "expected clean SSE EOF");
    }

    #[tokio::test]
    async fn stalled_drain_forces_exit_after_five_seconds() {
        let (mut server, addr) = start().await;
        let _request = stalled_request(addr);
        let started = Instant::now();
        signal(&server, "-TERM");
        let (status, stderr) = exit(&mut server, Duration::from_secs(7)).await;
        assert!(started.elapsed() >= Duration::from_millis(4900));
        assert_eq!(status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains("forcing exit: 5s shutdown deadline"),
            "{stderr}"
        );
    }

    #[tokio::test]
    async fn second_interrupt_forces_exit_during_drain() {
        let (mut server, addr) = start().await;
        let _request = stalled_request(addr);
        signal(&server, "-INT");
        timeout(PROMPT, async {
            loop {
                if let Err(err) = tokio::net::TcpStream::connect(addr).await {
                    match err.kind() {
                        ErrorKind::ConnectionRefused => break,
                        // Linux can reset a pending connection as the listener closes.
                        ErrorKind::ConnectionReset => {}
                        _ => panic!("probe listener: {err}"),
                    }
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("listener did not close");
        assert!(server.0.try_wait().unwrap().is_none());
        signal(&server, "-INT");
        let (status, stderr) = exit(&mut server, PROMPT).await;
        assert_eq!(status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("forcing exit: second signal"), "{stderr}");
    }
}

#[tokio::test]
async fn graceful_shutdown_closes_active_sse_stream_and_exits_promptly() {
    struct IdleGitHubClient;
    impl GitHubTimelineClient for IdleGitHubClient {
        fn fetch_timeline<'a>(
            &'a self,
            _repo: &'a str,
            _target: GitHubTimelineTarget,
            _etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<GitHubTimelineBatch>, GitHubTimelineClientError>,
        > {
            Box::pin(async { Ok(ConditionalResponse::NotModified) })
        }

        fn fetch_issue_snapshot<'a>(
            &'a self,
            _repo: &'a str,
            _issue_number: u64,
            _etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<GitHubIssueSnapshot>, GitHubTimelineClientError>,
        > {
            Box::pin(async { Ok(ConditionalResponse::NotModified) })
        }

        fn fetch_pr_snapshot<'a>(
            &'a self,
            _repo: &'a str,
            _pr_number: u64,
            _etag: Option<&'a str>,
        ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubPrSnapshot>, GitHubTimelineClientError>>
        {
            Box::pin(async { Ok(ConditionalResponse::NotModified) })
        }

        fn list_recently_updated_issues<'a>(
            &'a self,
            _repo: &'a str,
            _since: DateTime<Utc>,
            _etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<Vec<GitHubIssueSnapshot>>, GitHubTimelineClientError>,
        > {
            Box::pin(async { Ok(ConditionalResponse::NotModified) })
        }
    }

    let store: Arc<dyn TelemetryStore> =
        Arc::new(SqliteTelemetryStore::open_in_memory().expect("sqlite"));
    let hub = TelemetryEventHub::new();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    let reconciler = Arc::new(
        GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::new(IdleGitHubClient),
            ReconcilerConfig::for_repos(["octo/demo"]),
        )
        .with_event_hub(hub.clone()),
    );
    let reconciler_handle = tokio::spawn({
        let reconciler = Arc::clone(&reconciler);
        let rx = shutdown_rx.clone();
        async move {
            reconciler.run_until_shutdown(rx).await;
        }
    });

    let router = build_telemetry_router(
        Arc::clone(&store),
        reconciler,
        fabrica_core::secret::SecretRedactor::new(),
        TelemetryServerConfig {
            event_hub: Some(hub.clone()),
            stream_heartbeat_interval: Duration::from_secs(60),
            shutdown: Some(shutdown_rx.clone()),
            ..TelemetryServerConfig::default()
        },
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        let mut rx = shutdown_rx;
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                loop {
                    if *rx.borrow() {
                        break;
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await
    });

    // Connect an SSE client and verify it is actively receiving live events.
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("http://{addr}/v1/stream/events?topics=events"))
        .send()
        .await
        .expect("connect SSE");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let mut reader = ReqwestSseReader::new(resp);

    let ingest_resp = client
        .post(format!("http://{addr}/v1/ingest/events"))
        .json(&IngestEventsRequest {
            events: vec![sample_heartbeat(
                "shutdown-ev-1",
                "octo/demo",
                "agent-a[bot]",
                "run-shutdown",
                Utc::now(),
            )],
        })
        .send()
        .await
        .expect("ingest event");
    assert_eq!(ingest_resp.status(), reqwest::StatusCode::OK);

    let frame = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
        .await
        .expect("live frame timeout")
        .expect("live frame");
    assert_eq!(frame.event.as_deref(), Some(SSE_EVENT_TELEMETRY_EVENT));

    // Signal graceful shutdown while the SSE client is still connected.
    shutdown_tx.send(true).expect("send shutdown signal");

    let eof = tokio::time::timeout(Duration::from_secs(2), reader.next_frame())
        .await
        .expect("SSE client should observe EOF promptly on shutdown");
    assert!(eof.is_none(), "expected SSE stream EOF after shutdown");

    let serve_result = tokio::time::timeout(Duration::from_secs(2), server_handle)
        .await
        .expect("axum::serve should exit promptly on graceful shutdown")
        .expect("server task should not panic");
    serve_result.expect("axum::serve should return Ok(())");

    tokio::time::timeout(Duration::from_secs(2), reconciler_handle)
        .await
        .expect("reconciler task should exit promptly on shutdown")
        .expect("reconciler task should not panic");
}

#[tokio::test]
async fn end_to_end_agents_roster_and_activity_over_sqlite() {
    let store: Arc<dyn TelemetryStore> =
        Arc::new(SqliteTelemetryStore::open_in_memory().expect("sqlite"));

    let auth = fabrica_telemetry::TelemetryAuthConfig {
        ingest_token: Some(fabrica_core::secret::SecretString::new("agents-ingest")),
        read_token: Some(fabrica_core::secret::SecretString::new("agents-read")),
        allow_insecure_no_auth: false,
    }
    .resolve("0.0.0.0:8080".parse().unwrap())
    .expect("valid auth");

    let router = build_telemetry_router(
        Arc::clone(&store),
        Arc::new(NoopRepoSyncStatusProvider),
        fabrica_core::secret::SecretRedactor::new(),
        TelemetryServerConfig {
            auth,
            ..TelemetryServerConfig::default()
        },
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::new();
    let now = Utc::now();
    let alejandro = "octo-agent-alejandro[bot]";
    let beatriz = "octo-agent-beatriz[bot]";

    let make_rec = |event_id: &str,
                    repo: &str,
                    agent: &str,
                    event: &str,
                    stage: Option<Stage>,
                    issue: Option<u64>,
                    pr: Option<u64>,
                    ts: DateTime<Utc>,
                    fields: serde_json::Map<String, serde_json::Value>| {
        let corr = CorrelationContext {
            agent: agent.to_string(),
            repo: repo.to_string(),
            run_id: "run-e2e".to_string(),
            stage: stage.map(StageId::from),
            issue_number: issue,
            issue_trace_id: issue.map(|n| compute_issue_trace_id(repo, n)),
            pr_number: pr,
            ..Default::default()
        };
        let mut rec = LogRecord::new(LogLevel::Info, event, &corr, ts, fields);
        rec.event_id = event_id.to_string();
        rec
    };

    let mut copilot_fields = serde_json::Map::new();
    copilot_fields.insert("ai_credits".to_string(), serde_json::json!(4.25));
    copilot_fields.insert("input_tokens".to_string(), serde_json::json!(3000));
    copilot_fields.insert("output_tokens".to_string(), serde_json::json!(900));
    copilot_fields.insert(
        event_fields::DURATION_MS.to_string(),
        serde_json::json!(20_000),
    );

    let mut gate_fields = serde_json::Map::new();
    gate_fields.insert(
        event_fields::SOURCE.to_string(),
        serde_json::json!("runner_gate"),
    );
    gate_fields.insert(
        event_fields::DURATION_MS.to_string(),
        serde_json::json!(5_000),
    );

    let old_ts = now - ChronoDuration::hours(48);
    let recent_base = now - ChronoDuration::minutes(30);

    let batch = IngestEventsRequest {
        events: vec![
            // Older event outside the 24h window
            make_rec(
                "old-review",
                "octo/repo-a",
                alejandro,
                events::REVIEW_SUBMITTED,
                Some(Stage::Review),
                Some(9),
                Some(90),
                old_ts,
                serde_json::Map::new(),
            ),
            // Live heartbeats across two repos
            sample_heartbeat("hb-a", "octo/repo-a", alejandro, "run-a", now),
            sample_heartbeat("hb-b", "octo/repo-b", alejandro, "run-b", now),
            sample_heartbeat("hb-beatriz", "octo/repo-a", beatriz, "run-c", now),
            // Alejandro authors & merges #101 in repo-a
            make_rec(
                "claim-101",
                "octo/repo-a",
                alejandro,
                events::WORK_CLAIMED,
                Some(Stage::Implementation),
                Some(101),
                None,
                recent_base,
                serde_json::Map::new(),
            ),
            make_rec(
                "copilot-101",
                "octo/repo-a",
                alejandro,
                events::COPILOT_COMPLETED,
                Some(Stage::Implementation),
                Some(101),
                Some(1001),
                recent_base + ChronoDuration::minutes(2),
                copilot_fields,
            ),
            make_rec(
                "gate-101",
                "octo/repo-a",
                alejandro,
                events::COMMAND_COMPLETED,
                Some(Stage::Implementation),
                Some(101),
                Some(1001),
                recent_base + ChronoDuration::minutes(3),
                gate_fields,
            ),
            make_rec(
                "merged-101",
                "octo/repo-a",
                alejandro,
                events::PR_MERGED,
                None,
                Some(101),
                Some(1001),
                recent_base + ChronoDuration::minutes(5),
                serde_json::Map::new(),
            ),
            // Alejandro reviews #202 in repo-b (and also authored it -> both roles)
            make_rec(
                "claim-202",
                "octo/repo-b",
                alejandro,
                events::WORK_CLAIMED,
                Some(Stage::Implementation),
                Some(202),
                None,
                recent_base + ChronoDuration::minutes(6),
                serde_json::Map::new(),
            ),
            make_rec(
                "review-202",
                "octo/repo-b",
                alejandro,
                events::REVIEW_SUBMITTED,
                Some(Stage::Review),
                Some(202),
                Some(2002),
                recent_base + ChronoDuration::minutes(7),
                serde_json::Map::new(),
            ),
            make_rec(
                "esc-202",
                "octo/repo-b",
                alejandro,
                events::ESCALATION_TRIGGERED,
                Some(Stage::Feedback),
                Some(202),
                Some(2002),
                recent_base + ChronoDuration::minutes(8),
                serde_json::Map::new(),
            ),
        ],
    };

    let ingest_resp = client
        .post(format!("{base_url}/v1/ingest/events"))
        .bearer_auth("agents-ingest")
        .json(&batch)
        .send()
        .await
        .expect("ingest events");
    assert_eq!(ingest_resp.status(), reqwest::StatusCode::OK);

    // Upsert lifecycles to verify join in recent_issues
    store
        .upsert_issue_lifecycle(&IssueLifecycleSummary {
            repo: "octo/repo-a".to_string(),
            issue_number: 101,
            issue_trace_id: compute_issue_trace_id("octo/repo-a", 101),
            status: IssueLifecycleStatus::Merged,
            owner_agent: Some(alejandro.to_string()),
            pr_number: Some(1001),
            issue_created_at: None,
            triage_completed_at: None,
            first_claimed_at: None,
            pr_opened_at: None,
            handoff_at: None,
            merged_at: Some(recent_base + ChronoDuration::minutes(5)),
            closed_at: None,
            merged_by: Some(alejandro.to_string()),
            lead_time_ms: None,
            cycle_time_ms: None,
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: 0,
            active_agent_execution_ms: 25_000,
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
            total_ai_credits: 4.25,
            total_input_tokens: 3000,
            total_output_tokens: 900,
            updated_at: recent_base + ChronoDuration::minutes(5),
        })
        .await
        .unwrap();
    store
        .upsert_issue_lifecycle(&IssueLifecycleSummary {
            repo: "octo/repo-b".to_string(),
            issue_number: 202,
            issue_trace_id: compute_issue_trace_id("octo/repo-b", 202),
            status: IssueLifecycleStatus::Escalated,
            owner_agent: Some(alejandro.to_string()),
            pr_number: Some(2002),
            issue_created_at: None,
            triage_completed_at: None,
            first_claimed_at: None,
            pr_opened_at: None,
            handoff_at: None,
            merged_at: None,
            closed_at: None,
            merged_by: None,
            lead_time_ms: None,
            cycle_time_ms: None,
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: 0,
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
            review_rounds: 1,
            escalation_count: 1,
            total_ai_credits: 0.0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            updated_at: recent_base + ChronoDuration::minutes(8),
        })
        .await
        .unwrap();

    // 1. Auth enforcement on both endpoints
    assert_eq!(
        client
            .get(format!("{base_url}/v1/agents"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .get(format!(
                "{base_url}/v1/agents/octo-agent-alejandro%5Bbot%5D/activity"
            ))
            .bearer_auth("agents-ingest")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    // 2. All-repo roster filtered to the last 24h (excludes old-review)
    let from_24h = (now - ChronoDuration::hours(24)).to_rfc3339();
    let all_repo_roster: AgentsSummaryResponse = client
        .get(format!("{base_url}/v1/agents"))
        .query(&[("from", from_24h.as_str())])
        .bearer_auth("agents-read")
        .send()
        .await
        .expect("GET /v1/agents")
        .json()
        .await
        .expect("roster json");

    assert_eq!(all_repo_roster.agents.len(), 2);
    let a = &all_repo_roster.agents[0];
    assert_eq!(a.agent, alejandro);
    assert_eq!(a.overall_status, FleetAgentStatus::Active);
    assert_eq!(a.repos, vec!["octo/repo-a", "octo/repo-b"]);
    assert_eq!(a.active_issue_count, 2);
    assert_eq!(a.authored_issues, 2);
    assert_eq!(a.merged_prs, 1);
    assert_eq!(a.reviews_submitted, 1);
    assert_eq!(a.escalations, 1);
    assert!((a.total_ai_credits - 4.25).abs() < f64::EPSILON);

    // 3. Single-repo roster (octo/repo-a only)
    let repo_a_roster: AgentsSummaryResponse = client
        .get(format!("{base_url}/v1/agents"))
        .query(&[("repo", "octo/repo-a"), ("from", from_24h.as_str())])
        .bearer_auth("agents-read")
        .send()
        .await
        .expect("GET /v1/agents?repo=octo/repo-a")
        .json()
        .await
        .expect("repo-a roster json");
    assert_eq!(repo_a_roster.agents.len(), 2);
    assert_eq!(repo_a_roster.agents[0].repos, vec!["octo/repo-a"]);
    assert_eq!(repo_a_roster.agents[0].authored_issues, 1);
    assert_eq!(repo_a_roster.agents[0].reviews_submitted, 0);

    // 4. Percent-encoded [bot] drill-down with cursor pagination over SQLite
    let page1: AgentActivityResponse = client
        .get(format!(
            "{base_url}/v1/agents/octo-agent-alejandro%5Bbot%5D/activity"
        ))
        .query(&[("from", from_24h.as_str()), ("limit", "3")])
        .bearer_auth("agents-read")
        .send()
        .await
        .expect("GET activity page 1")
        .json()
        .await
        .expect("activity page 1 json");

    assert_eq!(page1.agent, alejandro);
    assert_eq!(page1.overall_status, FleetAgentStatus::Active);
    assert_eq!(page1.fleet_states.len(), 2);
    assert_eq!(page1.repos.len(), 2);
    assert_eq!(page1.totals.authored_issues, 2);
    assert_eq!(page1.totals.merged_prs, 1);
    assert_eq!(page1.totals.reviews_submitted, 1);
    assert_eq!(page1.totals.escalations, 1);
    assert_eq!(page1.totals.active_execution_ms, 25_000);
    assert_eq!(page1.totals.total_input_tokens, 3000);
    assert_eq!(page1.totals.total_output_tokens, 900);

    // recent_issues preserves author+reviewer roles and lifecycle status
    assert_eq!(page1.recent_issues.len(), 2);
    assert_eq!(page1.recent_issues[0].repo, "octo/repo-b");
    assert_eq!(page1.recent_issues[0].issue_number, 202);
    assert_eq!(
        page1.recent_issues[0].roles,
        vec![AgentIssueRole::Author, AgentIssueRole::Reviewer]
    );
    assert_eq!(
        page1.recent_issues[0].status,
        IssueLifecycleStatus::Escalated
    );
    assert_eq!(page1.recent_issues[1].repo, "octo/repo-a");
    assert_eq!(page1.recent_issues[1].issue_number, 101);
    assert_eq!(page1.recent_issues[1].roles, vec![AgentIssueRole::Author]);
    assert_eq!(page1.recent_issues[1].status, IssueLifecycleStatus::Merged);

    // Cursor pagination over SQLite returns descending non-overlapping event pages
    assert_eq!(page1.recent_events.len(), 3);
    assert!(page1.recent_events[0].seq > page1.recent_events[1].seq);
    let cursor = page1.next_cursor.expect("expected next_cursor");

    let page2: AgentActivityResponse = client
        .get(format!(
            "{base_url}/v1/agents/octo-agent-alejandro%5Bbot%5D/activity"
        ))
        .query(&[
            ("from", from_24h.as_str()),
            ("limit", "3"),
            ("cursor", cursor.as_str()),
        ])
        .bearer_auth("agents-read")
        .send()
        .await
        .expect("GET activity page 2")
        .json()
        .await
        .expect("activity page 2 json");
    assert_eq!(page2.recent_events.len(), 3);
    assert!(page2.recent_events[0].seq < page1.recent_events.last().unwrap().seq);

    // 5. Malformed query/path parameters return 400 application/json ApiErrorResponse
    for (path, expected_error) in [
        ("/v1/agents?from=not-a-timestamp", "invalid_query"),
        ("/v1/agents/agent-a/activity?limit=abc", "invalid_query"),
        ("/v1/agents/%FF/activity", "invalid_path"),
    ] {
        let resp = client
            .get(format!("{base_url}{path}"))
            .bearer_auth("agents-read")
            .send()
            .await
            .unwrap_or_else(|err| panic!("GET {path} failed: {err}"));
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST, "{path}");
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.starts_with("application/json"),
            "expected application/json for {path}, got {content_type:?}"
        );
        let err: ApiErrorResponse = resp
            .json()
            .await
            .unwrap_or_else(|parse_err| panic!("expected JSON error for {path}: {parse_err}"));
        assert_eq!(err.error, expected_error, "{path}");
        assert!(!err.message.trim().is_empty(), "{path}");
    }

    server_handle.abort();
}

#[tokio::test]
async fn issues_list_and_timeline_endpoints_end_to_end_over_sqlite() {
    use chrono::TimeZone;
    use fabrica_core::secret::{SecretRedactor, SecretString};
    use fabrica_core::telemetry::event_fields;
    use fabrica_core::telemetry_api::{
        AgentIssueRole, IssueLifecycleStatus, IssueLifecycleSummary, IssueParticipantRecord,
        IssueTimelineResponse, IssuesListResponse, PhaseBucket, TimelineEntrySource,
    };
    use fabrica_telemetry::TelemetryAuthConfig;
    use serde_json::{Map, json};

    let dt = |hour: u32, min: u32| Utc.with_ymd_and_hms(2026, 12, 12, hour, min, 0).unwrap();

    let store: Arc<dyn TelemetryStore> =
        Arc::new(SqliteTelemetryStore::open_in_memory().expect("sqlite"));

    let make_lc = |repo: &str,
                   issue_number: u64,
                   status: IssueLifecycleStatus,
                   owner: &str,
                   updated_at: DateTime<Utc>| IssueLifecycleSummary {
        repo: repo.to_string(),
        issue_number,
        issue_trace_id: format!("trace-{repo}-{issue_number}"),
        status,
        owner_agent: Some(owner.to_string()),
        pr_number: Some(issue_number + 100),
        issue_created_at: Some(dt(8, 0)),
        triage_completed_at: Some(dt(8, 10)),
        first_claimed_at: Some(dt(8, 20)),
        pr_opened_at: Some(dt(8, 40)),
        handoff_at: None,
        merged_at: (status == IssueLifecycleStatus::Merged).then_some(dt(9, 0)),
        closed_at: None,
        merged_by: (status == IssueLifecycleStatus::Merged).then(|| "human-maintainer".to_string()),
        lead_time_ms: Some(3_600_000),
        cycle_time_ms: Some(2_400_000),
        pre_claim_triage_wait_ms: 600_000,
        pre_claim_backlog_wait_ms: 600_000,
        active_agent_execution_ms: 1_200_000,
        remote_ci_wait_ms: 0,
        peer_review_queue_wait_ms: 0,
        human_wait_ms: 1_200_000,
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
        total_ai_credits: 2.0,
        total_input_tokens: 8_000,
        total_output_tokens: 1_500,
        updated_at,
    };

    let mut lc1 = make_lc(
        "octo/alpha",
        10,
        IssueLifecycleStatus::Merged,
        "agent-a[bot]",
        dt(10, 0),
    );
    lc1.active_agent_execution_ms = 600_000;
    lc1.human_wait_ms = 120_000;
    lc1.unattributed_gap_ms = 1_680_000;
    let lc2 = make_lc(
        "octo/beta",
        20,
        IssueLifecycleStatus::InProgress,
        "agent-b[bot]",
        dt(11, 0),
    );
    let lc3 = make_lc(
        "octo/alpha",
        30,
        IssueLifecycleStatus::AwaitingReview,
        "agent-a[bot]",
        dt(12, 0),
    );
    for lc in [&lc1, &lc2, &lc3] {
        store.upsert_issue_lifecycle(lc).await.unwrap();
    }

    let mut trigger = LogRecord::new(
        LogLevel::Info,
        events::ESCALATION_TRIGGERED,
        &CorrelationContext {
            agent: "former-agent".into(),
            repo: lc2.repo.clone(),
            issue_number: Some(lc2.issue_number),
            issue_trace_id: Some(lc2.issue_trace_id.clone()),
            ..Default::default()
        },
        dt(10, 30),
        Map::new(),
    );
    trigger.event_id = "beta-trigger".into();
    store.ingest_events(&[trigger]).await.unwrap();
    store
        .upsert_github_timeline_events(&[StoredGitHubTimelineEvent {
            repo: lc2.repo.clone(),
            entity_type: "issue".into(),
            entity_number: lc2.issue_number,
            github_event_id: "beta-label".into(),
            event_type: "labeled".into(),
            actor: None,
            label_name: Some("needs-human".into()),
            pr_number: None,
            merge_commit_sha: None,
            state_reason: None,
            occurred_at: dt(10, 29),
        }])
        .await
        .unwrap();

    store
        .upsert_issue_participants(&[
            IssueParticipantRecord {
                repo: "octo/alpha".to_string(),
                issue_number: 10,
                issue_trace_id: lc1.issue_trace_id.clone(),
                agent: "agent-a[bot]".to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: dt(8, 20),
                last_seen_at: dt(9, 0),
            },
            IssueParticipantRecord {
                repo: "octo/alpha".to_string(),
                issue_number: 10,
                issue_trace_id: lc1.issue_trace_id.clone(),
                agent: "agent-b[bot]".to_string(),
                role: AgentIssueRole::Reviewer,
                first_seen_at: dt(8, 45),
                last_seen_at: dt(8, 50),
            },
            IssueParticipantRecord {
                repo: "octo/beta".to_string(),
                issue_number: 20,
                issue_trace_id: lc2.issue_trace_id.clone(),
                agent: "agent-b[bot]".to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: dt(10, 30),
                last_seen_at: dt(11, 0),
            },
        ])
        .await
        .unwrap();

    // Seed runner events and GitHub issue + PR timeline milestones for octo/alpha#10
    let mut impl_fields = Map::new();
    impl_fields.insert("model".to_string(), json!("claude-sonnet-4"));
    impl_fields.insert(event_fields::DURATION_MS.to_string(), json!(450_000));
    impl_fields.insert("ai_credits".to_string(), json!(1.5));
    impl_fields.insert("input_tokens".to_string(), json!(6_000));
    impl_fields.insert("output_tokens".to_string(), json!(1_100));

    let mut review_fields = Map::new();
    review_fields.insert("model".to_string(), json!("gpt-5"));
    review_fields.insert(event_fields::DURATION_MS.to_string(), json!(150_000));
    review_fields.insert("ai_credits".to_string(), json!(0.5));
    review_fields.insert("input_tokens".to_string(), json!(2_000));
    review_fields.insert("output_tokens".to_string(), json!(400));

    let make_ev = |id: &str,
                   agent: &str,
                   stage: Option<Stage>,
                   event: &str,
                   ts: DateTime<Utc>,
                   fields: Map<String, serde_json::Value>| {
        let corr = CorrelationContext {
            agent: agent.to_string(),
            repo: "octo/alpha".to_string(),
            run_id: "run-e2e".to_string(),
            stage: stage.map(StageId::from),
            issue_number: Some(10),
            issue_trace_id: Some(lc1.issue_trace_id.clone()),
            pr_number: Some(110),
            ..Default::default()
        };
        let mut rec = LogRecord::new(LogLevel::Info, event, &corr, ts, fields);
        rec.event_id = id.to_string();
        rec
    };

    store
        .ingest_events(&[
            make_ev(
                "iss-ev-1",
                "agent-a[bot]",
                None,
                events::WORK_CLAIMED,
                dt(8, 20),
                Map::from_iter([
                    ("tier".into(), json!(3)),
                    ("target_type".into(), json!("issue")),
                ]),
            ),
            make_ev(
                "iss-escalation",
                "agent-a[bot]",
                None,
                events::ESCALATION_TRIGGERED,
                dt(8, 22),
                Map::from_iter([("label".into(), json!("needs-clarification"))]),
            ),
            make_ev(
                "iss-reclaim",
                "agent-a[bot]",
                None,
                events::WORK_CLAIMED,
                dt(8, 27),
                Map::from_iter([
                    ("tier".into(), json!(3)),
                    ("target_type".into(), json!("issue")),
                    ("target_number".into(), json!(10)),
                ]),
            ),
            make_ev(
                "iss-ev-2",
                "agent-a[bot]",
                Some(Stage::Implementation),
                events::COPILOT_COMPLETED,
                dt(8, 35),
                impl_fields,
            ),
            make_ev(
                "iss-ev-3",
                "agent-a[bot]",
                Some(Stage::Implementation),
                events::PR_OPENED,
                dt(8, 40),
                Map::new(),
            ),
            make_ev(
                "iss-ev-4",
                "agent-b[bot]",
                Some(Stage::Review),
                events::COPILOT_COMPLETED,
                dt(8, 50),
                review_fields,
            ),
        ])
        .await
        .unwrap();

    let hold = StoredGitHubTimelineEvent {
        repo: lc1.repo.clone(),
        entity_type: "issue".into(),
        entity_number: lc1.issue_number,
        github_event_id: "gh-hold".into(),
        event_type: "labeled".into(),
        actor: None,
        label_name: Some("needs-clarification".into()),
        pr_number: None,
        merge_commit_sha: None,
        state_reason: None,
        occurred_at: dt(8, 21),
    };
    store
        .upsert_github_timeline_events(&[
            StoredGitHubTimelineEvent {
                github_event_id: "gh-release".into(),
                event_type: "unlabeled".into(),
                occurred_at: dt(8, 23),
                ..hold.clone()
            },
            hold,
            StoredGitHubTimelineEvent {
                repo: "octo/alpha".to_string(),
                entity_type: "issue".to_string(),
                entity_number: 10,
                github_event_id: "gh-issue-1".to_string(),
                event_type: "unlabeled".to_string(),
                actor: Some("human-maintainer".to_string()),
                label_name: Some("needs-triage".to_string()),
                pr_number: None,
                merge_commit_sha: None,
                state_reason: None,
                occurred_at: dt(8, 10),
            },
            StoredGitHubTimelineEvent {
                repo: "octo/alpha".to_string(),
                entity_type: "pr".to_string(),
                entity_number: 110,
                github_event_id: "gh-pr-1".to_string(),
                event_type: "merged".to_string(),
                actor: Some("human-maintainer".to_string()),
                label_name: None,
                pr_number: Some(110),
                merge_commit_sha: Some("abcdef1234".to_string()),
                state_reason: None,
                occurred_at: dt(9, 0),
            },
        ])
        .await
        .unwrap();

    let policy = TelemetryAuthConfig {
        ingest_token: Some(SecretString::new("ingest-secret")),
        read_token: Some(SecretString::new("read-secret")),
        allow_insecure_no_auth: false,
    }
    .resolve("127.0.0.1:0".parse().unwrap())
    .unwrap();

    let router = build_telemetry_router(
        Arc::clone(&store),
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::new(),
        TelemetryServerConfig {
            auth: policy,
            ..TelemetryServerConfig::default()
        },
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::new();

    // 1. Auth enforced on both endpoints
    assert_eq!(
        client
            .get(format!("{base_url}/v1/issues"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .get(format!("{base_url}/v1/issues/10/timeline?repo=octo/alpha"))
            .bearer_auth("ingest-secret")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    // 2. All-repo aggregation + cursor pagination (limit=2)
    let page1: IssuesListResponse = client
        .get(format!("{base_url}/v1/issues?limit=2"))
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page1.issues.len(), 2);
    assert_eq!(page1.issues[0].issue_number, 30);
    assert_eq!(page1.issues[1].issue_number, 20);
    let cursor = page1.next_cursor.expect("page1 should have next_cursor");

    let page2: IssuesListResponse = client
        .get(format!("{base_url}/v1/issues"))
        .query(&[("limit", "2"), ("cursor", cursor.as_str())])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page2.issues.len(), 1);
    assert_eq!(page2.issues[0].issue_number, 10);
    assert!(page2.next_cursor.is_none());

    // Invalid cursor -> 400
    assert_eq!(
        client
            .get(format!("{base_url}/v1/issues?cursor=not-valid-base64"))
            .bearer_auth("read-secret")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );

    // 3. Single-repo + single-status filter
    let single_repo: IssuesListResponse = client
        .get(format!(
            "{base_url}/v1/issues?repo=octo/alpha&status=merged"
        ))
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(single_repo.issues.len(), 1);
    assert_eq!(single_repo.issues[0].issue_number, 10);

    // 3b. Comma-separated multi-status filtering + cursor pagination + duplicate tokens + combined filters
    let in_flight_p1: IssuesListResponse = client
        .get(format!(
            "{base_url}/v1/issues?status=in_progress,awaiting_review&limit=1"
        ))
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(in_flight_p1.issues.len(), 1);
    assert_eq!(in_flight_p1.issues[0].issue_number, 30);
    let in_flight_cursor = in_flight_p1
        .next_cursor
        .expect("in-flight page1 should have next_cursor");

    let in_flight_p2: IssuesListResponse = client
        .get(format!("{base_url}/v1/issues"))
        .query(&[
            ("status", "in_progress,awaiting_review"),
            ("limit", "1"),
            ("cursor", in_flight_cursor.as_str()),
        ])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(in_flight_p2.issues.len(), 1);
    assert_eq!(in_flight_p2.issues[0].issue_number, 20);
    assert!(in_flight_p2.next_cursor.is_none());

    // Duplicate tokens produce the same deduplicated result set
    let dup_tokens: IssuesListResponse = client
        .get(format!(
            "{base_url}/v1/issues?status=in_progress,awaiting_review,in_progress"
        ))
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        dup_tokens
            .issues
            .iter()
            .map(|i| i.issue_number)
            .collect::<Vec<_>>(),
        vec![30, 20]
    );

    // Multi-status combined with repo, agent, role, and time window
    let combined_multi: IssuesListResponse = client
        .get(format!("{base_url}/v1/issues"))
        .query(&[
            ("status", "merged,in_progress"),
            ("agent", "agent-b[bot]"),
            ("role", "reviewer"),
            ("repo", "octo/alpha"),
            ("from", "2026-12-12T08:00:00Z"),
            ("to", "2026-12-12T12:00:00Z"),
        ])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(combined_multi.issues.len(), 1);
    assert_eq!(combined_multi.issues[0].issue_number, 10);

    let outstanding = format!("{base_url}/v1/issues?escalation=outstanding&limit=1");
    assert_eq!(
        client.get(&outstanding).send().await.unwrap().status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    let filtered: IssuesListResponse = client
        .get(&outstanding)
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(filtered.issues, vec![lc2]);
    assert_eq!(filtered.next_cursor, None);

    // Empty, repeated or unsupported filter values return 400 Bad Request.
    for bad_query in [
        "escalation=",
        "escalation=resolved",
        "escalation=outstanding,unknown",
        "escalation=outstanding&escalation=outstanding",
        "status=",
        "status=in_progress,",
        "status=,escalated",
        "status=in_progress,,awaiting_review",
        "status=not_a_status",
        "status=in_progress,not_a_status",
    ] {
        assert_eq!(
            client
                .get(format!("{base_url}/v1/issues?{bad_query}"))
                .bearer_auth("read-secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::BAD_REQUEST,
            "expected 400 for ?{bad_query}"
        );
    }

    // 4. Per-agent & role slicing across repos (agent-b[bot]: reviewer on alpha#10, author on beta#20)
    let any_role: IssuesListResponse = client
        .get(format!("{base_url}/v1/issues"))
        .query(&[("agent", "agent-b[bot]"), ("role", "any")])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(any_role.issues.len(), 2);

    let reviewer_only: IssuesListResponse = client
        .get(format!("{base_url}/v1/issues"))
        .query(&[("agent", "agent-b[bot]"), ("role", "reviewer")])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reviewer_only.issues.len(), 1);
    assert_eq!(reviewer_only.issues[0].repo, "octo/alpha");
    assert_eq!(reviewer_only.issues[0].issue_number, 10);

    let author_only: IssuesListResponse = client
        .get(format!("{base_url}/v1/issues"))
        .query(&[("agent", "agent-b[bot]"), ("role", "author")])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(author_only.issues.len(), 1);
    assert_eq!(author_only.issues[0].repo, "octo/beta");
    assert_eq!(author_only.issues[0].issue_number, 20);

    // 5. Empty window -> 200 with empty list; inverted window -> 400
    let empty_window: IssuesListResponse = client
        .get(format!("{base_url}/v1/issues"))
        .query(&[
            ("from", "2026-12-13T00:00:00Z"),
            ("to", "2026-12-14T00:00:00Z"),
        ])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty_window.issues.len(), 0);
    assert!(empty_window.next_cursor.is_none());

    assert_eq!(
        client
            .get(format!("{base_url}/v1/issues"))
            .query(&[
                ("from", "2026-12-14T00:00:00Z"),
                ("to", "2026-12-13T00:00:00Z"),
            ])
            .bearer_auth("read-secret")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );

    // 6. Timeline validation: missing repo -> 400, blank repo -> 400, unknown issue -> 404
    assert_eq!(
        client
            .get(format!("{base_url}/v1/issues/10/timeline"))
            .bearer_auth("read-secret")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .get(format!("{base_url}/v1/issues/10/timeline?repo=%20%20"))
            .bearer_auth("read-secret")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .get(format!("{base_url}/v1/issues/999/timeline?repo=octo/alpha"))
            .bearer_auth("read-secret")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::NOT_FOUND
    );

    // 7. Timeline 200 joins runner + GitHub issue/PR milestones, phase spans, and stage breakdown
    let timeline: IssueTimelineResponse = client
        .get(format!("{base_url}/v1/issues/10/timeline?repo=octo/alpha"))
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(timeline.summary.repo, "octo/alpha");
    assert_eq!(timeline.summary.issue_number, 10);
    assert_eq!(timeline.entries.len(), 10);
    assert_eq!(timeline.post_escalation_requeue_ms, 240_000);
    assert!(timeline.post_escalation_requeue_ms <= timeline.summary.unattributed_gap_ms);
    assert_eq!(timeline.entries[0].source, TimelineEntrySource::GitHub);
    assert_eq!(timeline.entries[0].event, "unlabeled");
    assert_eq!(timeline.entries[1].source, TimelineEntrySource::Runner);
    assert_eq!(timeline.entries[1].event, events::WORK_CLAIMED);
    assert_eq!(
        timeline.entries.last().unwrap().source,
        TimelineEntrySource::GitHub
    );
    assert_eq!(timeline.entries.last().unwrap().event, "merged");
    assert_eq!(timeline.entries.last().unwrap().pr_number, Some(110));

    assert!(
        timeline
            .phase_spans
            .iter()
            .any(|s| s.bucket == PhaseBucket::PreClaimTriageWait)
    );
    assert!(
        timeline
            .phase_spans
            .iter()
            .any(|s| s.bucket == PhaseBucket::ActiveAgentExecution)
    );
    assert_eq!(timeline.stage_breakdown.len(), 2);

    // Ingestion can outpace reconciliation. Don't exceed the visible summary's gap.
    lc1.unattributed_gap_ms = 60_000;
    store.upsert_issue_lifecycle(&lc1).await.unwrap();
    let stale: IssueTimelineResponse = client
        .get(format!("{base_url}/v1/issues/10/timeline?repo=octo/alpha"))
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stale.post_escalation_requeue_ms, 60_000);

    server_handle.abort();
}

#[tokio::test]
async fn kpis_summary_and_locks_health_endpoints_end_to_end_over_sqlite() {
    use chrono::TimeZone;
    use fabrica_core::secret::{SecretRedactor, SecretString};
    use fabrica_core::telemetry_api::{
        AgentIssueRole, IssueLifecycleStatus, IssueLifecycleSummary, IssueParticipantRecord,
        KpisSummaryResponse, LocksHealthResponse,
    };
    use fabrica_telemetry::TelemetryAuthConfig;
    use serde_json::{Map, json};

    let dt = |hour: u32, min: u32| Utc.with_ymd_and_hms(2026, 12, 12, hour, min, 0).unwrap();

    let store: Arc<dyn TelemetryStore> =
        Arc::new(SqliteTelemetryStore::open_in_memory().expect("sqlite"));

    // Seed lifecycles across two repos:
    // - octo/alpha#10: Merged autonomously by agent-a[bot] (reviewed by agent-b[bot]), with rework
    // - octo/beta#20: Merged via human handoff by agent-b[bot]
    // - octo/alpha#30: InProgress owned by agent-a[bot] (active CONWIP)
    let lc_alpha_10 = IssueLifecycleSummary {
        repo: "octo/alpha".to_string(),
        issue_number: 10,
        issue_trace_id: compute_issue_trace_id("octo/alpha", 10),
        status: IssueLifecycleStatus::Merged,
        owner_agent: Some("agent-a[bot]".to_string()),
        pr_number: Some(110),
        issue_created_at: Some(dt(8, 0)),
        triage_completed_at: Some(dt(8, 10)),
        first_claimed_at: Some(dt(8, 20)),
        pr_opened_at: Some(dt(8, 50)),
        handoff_at: None,
        merged_at: Some(dt(9, 0)),
        closed_at: None,
        merged_by: Some("agent-a[bot]".to_string()),
        lead_time_ms: Some(3_600_000),
        cycle_time_ms: Some(2_400_000),
        pre_claim_triage_wait_ms: 600_000,
        pre_claim_backlog_wait_ms: 600_000,
        active_agent_execution_ms: 1_200_000,
        remote_ci_wait_ms: 300_000,
        peer_review_queue_wait_ms: 600_000,
        human_wait_ms: 0,
        unattributed_gap_ms: 300_000,
        rework_ms: 450_000,
        rework_unavailable: false,
        rework_active_agent_execution_ms: 250_000,
        rework_remote_ci_wait_ms: 100_000,
        rework_peer_review_queue_wait_ms: 100_000,
        workflow: fabrica_core::telemetry::WorkflowId::default(),
        has_runner_telemetry: false,
        pre_claim_human_wait_ms: 0,
        first_pass_ms: 0,
        backward_loop_ms: 0,
        intra_phase_loop_ms: 0,
        backward_loop_cycles: 0,
        intra_phase_loop_cycles: 0,
        loop_breakdown: Vec::new(),
        rework_rounds: 1,
        review_rounds: 1,
        escalation_count: 0,
        total_ai_credits: 3.0,
        total_input_tokens: 9_000,
        total_output_tokens: 1_500,
        updated_at: dt(9, 0),
    };
    let lc_beta_20 = IssueLifecycleSummary {
        repo: "octo/beta".to_string(),
        issue_number: 20,
        issue_trace_id: compute_issue_trace_id("octo/beta", 20),
        status: IssueLifecycleStatus::Merged,
        owner_agent: Some("agent-b[bot]".to_string()),
        pr_number: Some(220),
        issue_created_at: Some(dt(9, 0)),
        triage_completed_at: Some(dt(9, 5)),
        first_claimed_at: Some(dt(9, 10)),
        pr_opened_at: Some(dt(9, 30)),
        handoff_at: Some(dt(9, 40)),
        merged_at: Some(dt(10, 0)),
        closed_at: None,
        merged_by: Some("human-maintainer".to_string()),
        lead_time_ms: Some(3_600_000),
        cycle_time_ms: Some(3_000_000),
        pre_claim_triage_wait_ms: 300_000,
        pre_claim_backlog_wait_ms: 300_000,
        active_agent_execution_ms: 1_200_000,
        remote_ci_wait_ms: 300_000,
        peer_review_queue_wait_ms: 300_000,
        human_wait_ms: 1_200_000,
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
        total_input_tokens: 3_000,
        total_output_tokens: 500,
        updated_at: dt(10, 0),
    };
    let lc_alpha_30 = IssueLifecycleSummary {
        repo: "octo/alpha".to_string(),
        issue_number: 30,
        issue_trace_id: compute_issue_trace_id("octo/alpha", 30),
        status: IssueLifecycleStatus::InProgress,
        owner_agent: Some("agent-a[bot]".to_string()),
        pr_number: None,
        issue_created_at: Some(dt(10, 0)),
        triage_completed_at: None,
        first_claimed_at: Some(dt(10, 5)),
        pr_opened_at: None,
        handoff_at: None,
        merged_at: None,
        closed_at: None,
        merged_by: None,
        lead_time_ms: None,
        cycle_time_ms: None,
        pre_claim_triage_wait_ms: 0,
        pre_claim_backlog_wait_ms: 0,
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
        updated_at: dt(10, 15),
    };
    for lc in [&lc_alpha_10, &lc_beta_20, &lc_alpha_30] {
        store.upsert_issue_lifecycle(lc).await.unwrap();
    }

    store
        .upsert_issue_participants(&[
            IssueParticipantRecord {
                repo: "octo/alpha".to_string(),
                issue_number: 10,
                issue_trace_id: lc_alpha_10.issue_trace_id.clone(),
                agent: "agent-a[bot]".to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: dt(8, 20),
                last_seen_at: dt(9, 0),
            },
            IssueParticipantRecord {
                repo: "octo/alpha".to_string(),
                issue_number: 10,
                issue_trace_id: lc_alpha_10.issue_trace_id.clone(),
                agent: "agent-b[bot]".to_string(),
                role: AgentIssueRole::Reviewer,
                first_seen_at: dt(8, 52),
                last_seen_at: dt(8, 55),
            },
            IssueParticipantRecord {
                repo: "octo/beta".to_string(),
                issue_number: 20,
                issue_trace_id: lc_beta_20.issue_trace_id.clone(),
                agent: "agent-b[bot]".to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: dt(9, 10),
                last_seen_at: dt(10, 0),
            },
            IssueParticipantRecord {
                repo: "octo/alpha".to_string(),
                issue_number: 30,
                issue_trace_id: lc_alpha_30.issue_trace_id.clone(),
                agent: "agent-a[bot]".to_string(),
                role: AgentIssueRole::Author,
                first_seen_at: dt(10, 5),
                last_seen_at: dt(10, 15),
            },
        ])
        .await
        .unwrap();

    // Seed events for copilot usage, escalations, backlog anomalies, and lock health
    let make_ev = |id: &str,
                   repo: &str,
                   agent: &str,
                   event: &str,
                   issue_number: Option<u64>,
                   ts: DateTime<Utc>,
                   fields: Map<String, serde_json::Value>| {
        let corr = CorrelationContext {
            agent: agent.to_string(),
            repo: repo.to_string(),
            run_id: "run-kpi".to_string(),
            issue_number,
            ..Default::default()
        };
        let mut rec = LogRecord::new(LogLevel::Info, event, &corr, ts, fields);
        rec.event_id = id.to_string();
        rec
    };

    let mut copilot_a = Map::new();
    copilot_a.insert("duration_ms".to_string(), json!(120_000));
    copilot_a.insert("copilot_llm_ms".to_string(), json!(90_000));
    copilot_a.insert("ai_credits".to_string(), json!(3.0));
    copilot_a.insert("input_tokens".to_string(), json!(9_000));
    copilot_a.insert("output_tokens".to_string(), json!(1_500));

    let mut copilot_b = Map::new();
    copilot_b.insert("ai_credits".to_string(), json!(1.0));
    copilot_b.insert("input_tokens".to_string(), json!(3_000));
    copilot_b.insert("output_tokens".to_string(), json!(500));

    let mut esc_fields = Map::new();
    esc_fields.insert("reason_code".to_string(), json!("max_rework_rounds"));

    let mut acq_1 = Map::new();
    acq_1.insert("wait_ms".to_string(), json!(100));
    let mut acq_2 = Map::new();
    acq_2.insert("wait_ms".to_string(), json!(400));
    let mut rel_1 = Map::new();
    rel_1.insert("hold_ms".to_string(), json!(1_000));
    let mut rel_2 = Map::new();
    rel_2.insert("hold_ms".to_string(), json!(2_000));

    let seed_events = vec![
        make_ev(
            "kpi-command-b",
            "octo/beta",
            "agent-a[bot]",
            events::COMMAND_COMPLETED,
            Some(20),
            dt(9, 30),
            Map::from_iter([("duration_ms".into(), json!(12_000))]),
        ),
        make_ev(
            "kpi-copilot-a",
            "octo/alpha",
            "agent-a[bot]",
            events::COPILOT_COMPLETED,
            Some(10),
            dt(8, 45),
            copilot_a,
        ),
        make_ev(
            "kpi-copilot-b",
            "octo/beta",
            "agent-b[bot]",
            events::COPILOT_COMPLETED,
            Some(20),
            dt(9, 25),
            copilot_b,
        ),
        make_ev(
            "kpi-esc-a",
            "octo/alpha",
            "agent-a[bot]",
            events::ESCALATION_TRIGGERED,
            Some(30),
            dt(10, 12),
            esc_fields,
        ),
        make_ev(
            "kpi-anom-a",
            "octo/alpha",
            "agent-a[bot]",
            events::BACKLOG_ROW_MALFORMED,
            None,
            dt(10, 14),
            Map::new(),
        ),
        make_ev(
            "lock-acq-a",
            "octo/alpha",
            "agent-a[bot]",
            events::LOCK_ACQUIRED,
            Some(10),
            dt(8, 20),
            acq_1,
        ),
        make_ev(
            "lock-cont-a",
            "octo/alpha",
            "agent-a[bot]",
            events::LOCK_CONTENTION,
            Some(10),
            dt(8, 21),
            Map::new(),
        ),
        make_ev(
            "lock-rel-a",
            "octo/alpha",
            "agent-a[bot]",
            events::LOCK_RELEASED,
            Some(10),
            dt(8, 22),
            rel_1,
        ),
        make_ev(
            "lock-retry-a",
            "octo/alpha",
            "agent-a[bot]",
            events::BACKLOG_CONFLICT_RETRYING,
            Some(10),
            dt(8, 23),
            Map::new(),
        ),
        make_ev(
            "lock-acq-b",
            "octo/beta",
            "agent-b[bot]",
            events::LOCK_ACQUIRED,
            Some(20),
            dt(9, 10),
            acq_2,
        ),
        make_ev(
            "lock-stale-b",
            "octo/beta",
            "agent-b[bot]",
            events::LOCK_STALE_DELETED,
            Some(20),
            dt(9, 11),
            Map::new(),
        ),
        make_ev(
            "lock-exh-b",
            "octo/beta",
            "agent-b[bot]",
            events::LOCK_ACQUIRE_EXHAUSTED,
            Some(20),
            dt(9, 12),
            Map::new(),
        ),
        make_ev(
            "lock-rel-b",
            "octo/beta",
            "agent-b[bot]",
            events::LOCK_RELEASED,
            Some(20),
            dt(9, 13),
            rel_2,
        ),
    ];
    store.ingest_events(&seed_events).await.unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let policy = TelemetryAuthConfig {
        ingest_token: Some(SecretString::new("ingest-secret")),
        read_token: Some(SecretString::new("read-secret")),
        allow_insecure_no_auth: false,
    }
    .resolve(addr)
    .expect("auth");
    let app = build_telemetry_router(
        Arc::clone(&store),
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig {
            auth: policy,
            ..Default::default()
        },
    );
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let client = reqwest::Client::new();
    let base_url = format!("http://{addr}");

    for path in ["/v1/kpis/summary", "/v1/kpis/quality", "/v1/locks/health"] {
        assert_eq!(
            client
                .get(format!("{base_url}{path}"))
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            client
                .get(format!("{base_url}{path}"))
                .bearer_auth("ingest-secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::UNAUTHORIZED
        );
    }

    for params in [
        "bucket=hour&window=30d",
        "from=2026-01-01T00:00:00Z&to=2026-04-02T00:00:00Z",
        "rolling=1d",
        "limit=101",
        "model=%20",
        "workflow=security_review",
    ] {
        let res = client
            .get(format!("{base_url}/v1/kpis/quality?{params}"))
            .bearer_auth("read-secret")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::BAD_REQUEST, "{params}");
    }
    let quality: serde_json::Value = client
        .get(format!(
            "{base_url}/v1/kpis/quality?repo=sample/empty&bucket=month&from=2024-02-29T23:00:00Z&to=2024-04-01T00:00:00Z"
        ))
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(quality["summary"]["sample_size"], 0);
    assert_eq!(
        quality["summary"]["ci_failure"]["per_100"],
        serde_json::Value::Null
    );
    assert_eq!(quality["buckets"].as_array().unwrap().len(), 2);
    assert_eq!(quality["buckets"][0]["is_partial"], true);
    assert_eq!(quality["buckets"][1]["is_partial"], false);
    assert_eq!(
        quality["buckets"][1]["sample"]["from"],
        "2024-03-01T00:00:00Z"
    );

    // 2. GET /v1/kpis/summary — all repos
    let all_kpis: KpisSummaryResponse = client
        .get(format!("{base_url}/v1/kpis/summary"))
        .query(&[
            ("from", "2026-12-12T08:00:00Z"),
            ("to", "2026-12-12T11:00:00Z"),
        ])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all_kpis.merged_prs, 2);
    assert_eq!(all_kpis.human_merged_prs, 1);
    assert_eq!(all_kpis.active_conwip, 1);
    assert_eq!(all_kpis.lead_time_ms.count, 2);
    assert_eq!(all_kpis.cycle_time_ms.count, 2);
    assert_eq!(
        all_kpis.escalations_by_reason.get("max_rework_rounds"),
        Some(&1)
    );
    assert_eq!(all_kpis.backlog_row_malformed_count, 1);
    assert_eq!(all_kpis.backlog_prerequisite_anomaly_count, 0);
    assert!((all_kpis.total_ai_credits - 4.0).abs() < 1e-6);
    assert!((all_kpis.credits_per_merge.unwrap() - 2.0).abs() < 1e-6);
    assert!((all_kpis.tokens_per_merge.unwrap() - 7_000.0).abs() < 1e-6);
    // 7 non-overlapping phase bucket means sum to mean lead time (3_600_000ms), orthogonal to rework_ms
    let pb = &all_kpis.phase_breakdown;
    assert_eq!(pb.copilot_llm_ms.count, 1);
    assert_eq!(pb.copilot_llm_ms.mean_ms, Some(90_000.0));
    assert_eq!(pb.local_checks_ms.count, 1);
    assert_eq!(pb.local_checks_ms.mean_ms, Some(12_000.0));
    let phase_mean_sum = pb.pre_claim_triage_wait_ms.mean_ms.unwrap()
        + pb.pre_claim_backlog_wait_ms.mean_ms.unwrap()
        + pb.active_agent_execution_ms.mean_ms.unwrap()
        + pb.remote_ci_wait_ms.mean_ms.unwrap()
        + pb.peer_review_queue_wait_ms.mean_ms.unwrap()
        + pb.human_wait_ms.mean_ms.unwrap()
        + pb.unattributed_gap_ms.mean_ms.unwrap();
    assert!((phase_mean_sum - all_kpis.lead_time_ms.mean_ms.unwrap()).abs() < 1e-6);
    assert_eq!(pb.rework_ms.count, 2);
    assert!((pb.rework_ms.mean_ms.unwrap() - 225_000.0).abs() < 1e-6);
    // Option A additive first-pass and rework sub-totals sum cleanly to 100% of mean Lead Time
    assert_eq!(pb.first_pass_active_agent_execution_ms.count, 2);
    assert!((pb.first_pass_active_agent_execution_ms.mean_ms.unwrap() - 1_075_000.0).abs() < 1e-6);
    assert!((pb.first_pass_remote_ci_wait_ms.mean_ms.unwrap() - 250_000.0).abs() < 1e-6);
    assert!((pb.first_pass_peer_review_queue_wait_ms.mean_ms.unwrap() - 400_000.0).abs() < 1e-6);
    assert!((pb.rework_active_agent_execution_ms.mean_ms.unwrap() - 125_000.0).abs() < 1e-6);
    assert!((pb.rework_remote_ci_wait_ms.mean_ms.unwrap() - 50_000.0).abs() < 1e-6);
    assert!((pb.rework_peer_review_queue_wait_ms.mean_ms.unwrap() - 50_000.0).abs() < 1e-6);
    let option_a_mean_sum = pb.pre_claim_triage_wait_ms.mean_ms.unwrap()
        + pb.pre_claim_backlog_wait_ms.mean_ms.unwrap()
        + pb.first_pass_active_agent_execution_ms.mean_ms.unwrap()
        + pb.first_pass_remote_ci_wait_ms.mean_ms.unwrap()
        + pb.first_pass_peer_review_queue_wait_ms.mean_ms.unwrap()
        + pb.rework_ms.mean_ms.unwrap()
        + pb.human_wait_ms.mean_ms.unwrap()
        + pb.unattributed_gap_ms.mean_ms.unwrap();
    assert!((option_a_mean_sum - all_kpis.lead_time_ms.mean_ms.unwrap()).abs() < 1e-6);

    // 3. GET /v1/kpis/summary — single repo (octo/alpha)
    let alpha_kpis: KpisSummaryResponse = client
        .get(format!("{base_url}/v1/kpis/summary"))
        .query(&[
            ("repo", "octo/alpha"),
            ("from", "2026-12-12T08:00:00Z"),
            ("to", "2026-12-12T11:00:00Z"),
        ])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(alpha_kpis.merged_prs, 1);
    assert_eq!(alpha_kpis.human_merged_prs, 0);
    assert_eq!(alpha_kpis.active_conwip, 1);
    assert_eq!(alpha_kpis.phase_breakdown.local_checks_ms.count, 0);
    assert_eq!(alpha_kpis.phase_breakdown.copilot_llm_ms, pb.copilot_llm_ms);
    assert!((alpha_kpis.total_ai_credits - 3.0).abs() < 1e-6);
    assert!((alpha_kpis.phase_breakdown.rework_ms.p50_ms.unwrap() - 450_000.0).abs() < 1e-6);

    // 4. GET /v1/kpis/summary — per-agent slicing (agent-b[bot] reviewed alpha#10 but authored beta#20)
    let agent_b_kpis: KpisSummaryResponse = client
        .get(format!("{base_url}/v1/kpis/summary"))
        .query(&[
            ("agent", "agent-b[bot]"),
            ("from", "2026-12-12T08:00:00Z"),
            ("to", "2026-12-12T11:00:00Z"),
        ])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(agent_b_kpis.merged_prs, 1);
    assert_eq!(agent_b_kpis.human_merged_prs, 1);
    assert_eq!(agent_b_kpis.phase_breakdown.copilot_llm_ms.count, 0);
    assert_eq!(
        agent_b_kpis.phase_breakdown.local_checks_ms,
        pb.local_checks_ms
    );
    assert!(agent_b_kpis.escalations_by_reason.is_empty());
    assert!((agent_b_kpis.total_ai_credits - 1.0).abs() < 1e-6);

    // 5. GET /v1/locks/health — all repos
    let all_locks: LocksHealthResponse = client
        .get(format!("{base_url}/v1/locks/health"))
        .query(&[
            ("from", "2026-12-12T08:00:00Z"),
            ("to", "2026-12-12T11:00:00Z"),
        ])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all_locks.acquisitions, 2);
    assert_eq!(all_locks.contention_events, 1);
    assert!((all_locks.contention_rate - (1.0 / 3.0)).abs() < 1e-9);
    assert_eq!(all_locks.stale_locks_deleted, 1);
    assert_eq!(all_locks.acquire_exhausted_count, 1);
    assert_eq!(all_locks.conflict_retries, 1);
    assert_eq!(all_locks.lock_wait_ms.count, 2);
    assert_eq!(all_locks.lock_hold_ms.count, 2);

    // 6. GET /v1/locks/health — single repo (octo/alpha)
    let alpha_locks: LocksHealthResponse = client
        .get(format!("{base_url}/v1/locks/health"))
        .query(&[
            ("repo", "octo/alpha"),
            ("from", "2026-12-12T08:00:00Z"),
            ("to", "2026-12-12T11:00:00Z"),
        ])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(alpha_locks.acquisitions, 1);
    assert_eq!(alpha_locks.contention_events, 1);
    assert!((alpha_locks.contention_rate - 0.5).abs() < 1e-9);
    assert_eq!(alpha_locks.stale_locks_deleted, 0);
    assert_eq!(alpha_locks.conflict_retries, 1);

    // 7. Empty window -> 200 zeroed; inverted window -> 400
    let empty_kpis: KpisSummaryResponse = client
        .get(format!("{base_url}/v1/kpis/summary"))
        .query(&[
            ("from", "2026-12-13T00:00:00Z"),
            ("to", "2026-12-14T00:00:00Z"),
        ])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty_kpis.merged_prs, 0);
    assert_eq!(empty_kpis.credits_per_merge, None);

    let empty_locks: LocksHealthResponse = client
        .get(format!("{base_url}/v1/locks/health"))
        .query(&[
            ("from", "2026-12-13T00:00:00Z"),
            ("to", "2026-12-14T00:00:00Z"),
        ])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty_locks.acquisitions, 0);
    assert_eq!(empty_locks.contention_rate, 0.0);

    for path in ["/v1/kpis/summary", "/v1/locks/health"] {
        assert_eq!(
            client
                .get(format!("{base_url}{path}"))
                .query(&[
                    ("from", "2026-12-14T00:00:00Z"),
                    ("to", "2026-12-13T00:00:00Z"),
                ])
                .bearer_auth("read-secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::BAD_REQUEST
        );
    }

    server_handle.abort();
}

#[tokio::test]
async fn kpis_summary_http_excludes_untracked_merges_counts_human_merged_by_and_surfaces_active_work()
 {
    use chrono::TimeZone;
    use fabrica_core::secret::SecretRedactor;
    use fabrica_core::telemetry_api::{
        IssueLifecycleStatus, IssueLifecycleSummary, KpisSummaryResponse,
    };
    use fabrica_telemetry::TelemetryAuthConfig;

    let dt = |h: u32, m: u32| Utc.with_ymd_and_hms(2026, 12, 12, h, m, 0).unwrap();

    let store: Arc<dyn TelemetryStore> =
        Arc::new(SqliteTelemetryStore::open_in_memory().expect("open sqlite"));

    // Untracked pre-telemetry merged issue (#22) merged by a human without handoff_at
    store
        .upsert_issue_lifecycle(&IssueLifecycleSummary {
            repo: "octo/alpha".to_string(),
            issue_number: 22,
            issue_trace_id: compute_issue_trace_id("octo/alpha", 22),
            status: IssueLifecycleStatus::Merged,
            owner_agent: None,
            pr_number: Some(122),
            issue_created_at: Some(dt(7, 0)),
            triage_completed_at: None,
            first_claimed_at: None,
            pr_opened_at: None,
            handoff_at: None,
            merged_at: Some(dt(9, 0)),
            closed_at: Some(dt(9, 0)),
            merged_by: Some("maintainer-tim".to_string()),
            lead_time_ms: Some(7_200_000),
            cycle_time_ms: None,
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: 7_200_000,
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
            updated_at: dt(9, 0),
        })
        .await
        .unwrap();

    // Tracked merged issue (#23) autonomously merged by a bot
    store
        .upsert_issue_lifecycle(&IssueLifecycleSummary {
            repo: "octo/alpha".to_string(),
            issue_number: 23,
            issue_trace_id: compute_issue_trace_id("octo/alpha", 23),
            status: IssueLifecycleStatus::Merged,
            owner_agent: Some("agent-a[bot]".to_string()),
            pr_number: Some(123),
            issue_created_at: Some(dt(8, 0)),
            triage_completed_at: Some(dt(8, 5)),
            first_claimed_at: Some(dt(8, 15)),
            pr_opened_at: Some(dt(8, 35)),
            handoff_at: None,
            merged_at: Some(dt(9, 15)),
            closed_at: Some(dt(9, 15)),
            merged_by: Some("agent-a[bot]".to_string()),
            lead_time_ms: Some(4_500_000),
            cycle_time_ms: Some(3_600_000),
            pre_claim_triage_wait_ms: 300_000,
            pre_claim_backlog_wait_ms: 600_000,
            active_agent_execution_ms: 1_800_000,
            remote_ci_wait_ms: 600_000,
            peer_review_queue_wait_ms: 900_000,
            human_wait_ms: 0,
            unattributed_gap_ms: 300_000,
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
            total_ai_credits: 2.0,
            total_input_tokens: 4_000,
            total_output_tokens: 1_000,
            updated_at: dt(9, 15),
        })
        .await
        .unwrap();

    // Active escalated issue (#128) waiting on a human
    store
        .upsert_issue_lifecycle(&IssueLifecycleSummary {
            repo: "octo/alpha".to_string(),
            issue_number: 128,
            issue_trace_id: compute_issue_trace_id("octo/alpha", 128),
            status: IssueLifecycleStatus::Escalated,
            owner_agent: Some("agent-a[bot]".to_string()),
            pr_number: Some(228),
            issue_created_at: Some(dt(8, 0)),
            triage_completed_at: None,
            first_claimed_at: Some(dt(8, 10)),
            pr_opened_at: Some(dt(8, 33)),
            handoff_at: None,
            merged_at: None,
            closed_at: None,
            merged_by: None,
            lead_time_ms: None,
            cycle_time_ms: None,
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: 600_000,
            active_agent_execution_ms: 1_380_000,
            remote_ci_wait_ms: 0,
            peer_review_queue_wait_ms: 0,
            human_wait_ms: 34_200_000,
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
            escalation_count: 1,
            total_ai_credits: 3.5,
            total_input_tokens: 7_000,
            total_output_tokens: 2_000,
            updated_at: dt(10, 0),
        })
        .await
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let policy = TelemetryAuthConfig {
        ingest_token: None,
        read_token: None,
        allow_insecure_no_auth: true,
    }
    .resolve(addr)
    .expect("auth");
    let app = build_telemetry_router(
        Arc::clone(&store),
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig {
            auth: policy,
            ..Default::default()
        },
    );
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let client = reqwest::Client::new();
    let kpis: KpisSummaryResponse = client
        .get(format!("http://{addr}/v1/kpis/summary"))
        .query(&[
            ("repo", "octo/alpha"),
            ("from", "2026-12-12T08:00:00Z"),
            ("to", "2026-12-12T11:00:00Z"),
        ])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(kpis.merged_prs, 2);
    assert_eq!(kpis.human_merged_prs, 1);
    assert_eq!(kpis.lead_time_ms.count, 2);
    assert_eq!(kpis.cycle_time_ms.count, 1);
    // Phase breakdown excludes untracked #22 -> count=1, undiluted active execution
    assert_eq!(kpis.phase_breakdown.active_agent_execution_ms.count, 1);
    assert_eq!(
        kpis.phase_breakdown.active_agent_execution_ms.mean_ms,
        Some(1_800_000.0)
    );
    assert_eq!(
        kpis.phase_breakdown.active_agent_execution_ms.p50_ms,
        Some(1_800_000.0)
    );
    // Active / escalated work surfaced separately
    assert_eq!(kpis.active_work.issue_count, 1);
    assert_eq!(kpis.active_work.escalated_count, 1);
    assert_eq!(kpis.active_work.total_active_agent_execution_ms, 1_380_000);
    assert_eq!(kpis.active_work.total_human_wait_ms, 34_200_000);

    server_handle.abort();
}

#[tokio::test]
async fn kpis_summary_and_fleet_http_expose_conwip_capacity_across_single_multi_conflict_and_mixed_runners()
 {
    use fabrica_core::secret::SecretRedactor;
    use fabrica_core::telemetry_api::{
        CommandBaselinesResponse, FleetAgentsResponse, IssueLifecycleStatus, IssueLifecycleSummary,
        KpisSummaryResponse, LocksHealthResponse, RepoConwipCapacity,
    };
    use fabrica_telemetry::TelemetryAuthConfig;
    use serde_json::json;

    let now = Utc::now();
    let store: Arc<dyn TelemetryStore> =
        Arc::new(SqliteTelemetryStore::open_in_memory().expect("open sqlite"));

    let make_lc =
        |repo: &str, num: u64, status: IssueLifecycleStatus, owner: &str| IssueLifecycleSummary {
            repo: repo.to_string(),
            issue_number: num,
            issue_trace_id: compute_issue_trace_id(repo, num),
            status,
            owner_agent: Some(owner.to_string()),
            pr_number: Some(num + 100),
            issue_created_at: Some(now - ChronoDuration::minutes(30)),
            triage_completed_at: None,
            first_claimed_at: Some(now - ChronoDuration::minutes(20)),
            pr_opened_at: None,
            handoff_at: (status == IssueLifecycleStatus::AwaitingHumanMerge)
                .then_some(now - ChronoDuration::minutes(5)),
            merged_at: None,
            closed_at: None,
            merged_by: None,
            lead_time_ms: None,
            cycle_time_ms: None,
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: 0,
            active_agent_execution_ms: 60_000,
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
            escalation_count: u32::from(status == IssueLifecycleStatus::Escalated),
            total_ai_credits: 0.0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            updated_at: now - ChronoDuration::seconds(10),
        };

    // octo/alpha: 2 in_flight + 1 awaiting_human_merge = 3 active_conwip, 1 escalated
    // Live conflicting caps: agent-a cap=2 (newer -> wins) vs agent-b cap=4; plus mixed-version agent-old (None)
    for (num, status, owner) in [
        (1, IssueLifecycleStatus::InProgress, "agent-a[bot]"),
        (2, IssueLifecycleStatus::AwaitingReview, "agent-b[bot]"),
        (3, IssueLifecycleStatus::AwaitingHumanMerge, "agent-a[bot]"),
        (4, IssueLifecycleStatus::Escalated, "agent-b[bot]"),
    ] {
        store
            .upsert_issue_lifecycle(&make_lc("octo/alpha", num, status, owner))
            .await
            .unwrap();
    }

    // octo/beta: 1 awaiting_human_merge, only offline stopped runner with preserved cap=5
    store
        .upsert_issue_lifecycle(&make_lc(
            "octo/beta",
            10,
            IssueLifecycleStatus::AwaitingHumanMerge,
            "agent-c[bot]",
        ))
        .await
        .unwrap();

    // Start in-process HTTP server
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let policy = TelemetryAuthConfig {
        ingest_token: None,
        read_token: None,
        allow_insecure_no_auth: true,
    }
    .resolve(addr)
    .unwrap();
    let app = build_telemetry_router(
        Arc::clone(&store),
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::default(),
        TelemetryServerConfig {
            auth: policy,
            ..Default::default()
        },
    );
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let client = reqwest::Client::new();

    // Ingest heartbeats + runner.stopped over HTTP /v1/ingest/events
    let mut hb_a = sample_heartbeat(
        "http-conwip-a",
        "octo/alpha",
        "agent-a[bot]",
        "run-a",
        now - ChronoDuration::seconds(5),
    );
    hb_a.fields
        .insert("max_active_backlog_items".to_string(), json!(2));

    let mut hb_b = sample_heartbeat(
        "http-conwip-b",
        "octo/alpha",
        "agent-b[bot]",
        "run-b",
        now - ChronoDuration::seconds(15),
    );
    hb_b.fields
        .insert("max_active_backlog_items".to_string(), json!(4));

    let mut hb_old = sample_heartbeat(
        "http-conwip-old",
        "octo/alpha",
        "agent-old[bot]",
        "run-old",
        now - ChronoDuration::seconds(2),
    );
    hb_old.fields.remove("max_active_backlog_items");

    let mut hb_c = sample_heartbeat(
        "http-conwip-c",
        "octo/beta",
        "agent-c[bot]",
        "run-c",
        now - ChronoDuration::seconds(60),
    );
    hb_c.fields
        .insert("max_active_backlog_items".to_string(), json!(5));

    let mut stop_c = LogRecord::new(
        LogLevel::Info,
        events::RUNNER_STOPPED,
        &CorrelationContext {
            agent: "agent-c[bot]".to_string(),
            repo: "octo/beta".to_string(),
            run_id: "run-c".to_string(),
            ..Default::default()
        },
        now - ChronoDuration::seconds(50),
        fields_from_serialize(&fabrica_core::telemetry::RunnerStoppedFields {
            reason: fabrica_core::telemetry::RunnerStopReason::CompletedOnce,
            exit_code: 0,
            uptime_ms: 10_000,
        }),
    );
    stop_c.event_id = "http-conwip-stop-c".to_string();

    let mut hb_gamma = sample_heartbeat(
        "http-conwip-gamma",
        "octo/gamma",
        "agent-g[bot]",
        "run-g",
        now - ChronoDuration::seconds(4),
    );
    hb_gamma.fields.remove("max_active_backlog_items");

    client
        .post(format!("http://{addr}/v1/ingest/events"))
        .json(&IngestEventsRequest {
            events: vec![hb_a, hb_b, hb_old, hb_c, stop_c, hb_gamma],
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // 1. GET /v1/fleet/agents surfaces max_active_backlog_items and preserves it on stopped agent-c
    let fleet: FleetAgentsResponse = client
        .get(format!("http://{addr}/v1/fleet/agents"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let agent_c_view = fleet
        .agents
        .iter()
        .find(|a| a.agent == "agent-c[bot]")
        .expect("agent-c view");
    assert_eq!(agent_c_view.max_active_backlog_items, Some(5));
    let agent_old_view = fleet
        .agents
        .iter()
        .find(|a| a.agent == "agent-old[bot]")
        .expect("agent-old view");
    assert_eq!(agent_old_view.max_active_backlog_items, None);

    // 2. GET /v1/kpis/summary (all repos -> partial cap due to octo/gamma omitting cap)
    let all_kpis: KpisSummaryResponse = client
        .get(format!("http://{addr}/v1/kpis/summary"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all_kpis.conwip_capacity.repos_total, 3);
    assert_eq!(all_kpis.conwip_capacity.repos_with_cap, 2);
    assert_eq!(all_kpis.conwip_capacity.max_active_backlog_items, None);
    assert!(!all_kpis.conwip_capacity.over_capacity);
    assert_eq!(all_kpis.conwip_capacity.active_conwip, 5);
    assert_eq!(
        all_kpis.conwip_capacity.repos,
        vec![
            RepoConwipCapacity {
                repo: "octo/alpha".to_string(),
                active_conwip: 3,
                in_flight_count: 2,
                awaiting_human_merge_count: 1,
                escalated_count: 1,
                max_active_backlog_items: Some(2),
                cap_conflict: true,
                over_capacity: true,
            },
            RepoConwipCapacity {
                repo: "octo/beta".to_string(),
                active_conwip: 1,
                in_flight_count: 0,
                awaiting_human_merge_count: 1,
                escalated_count: 0,
                max_active_backlog_items: Some(5),
                cap_conflict: false,
                over_capacity: false,
            },
            RepoConwipCapacity {
                repo: "octo/gamma".to_string(),
                active_conwip: 1,
                in_flight_count: 1,
                awaiting_human_merge_count: 0,
                escalated_count: 0,
                max_active_backlog_items: None,
                cap_conflict: false,
                over_capacity: false,
            },
        ]
    );

    // 3. GET /v1/kpis/summary?repo=octo/alpha&agent=agent-b[bot] keeps conwip_capacity repo-scoped
    let scoped: KpisSummaryResponse = client
        .get(format!("http://{addr}/v1/kpis/summary"))
        .query(&[("repo", "octo/alpha"), ("agent", "agent-b[bot]")])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(scoped.active_conwip, 1);
    assert_eq!(scoped.active_work.issue_count, 2); // #2 awaiting_review + #4 escalated
    assert_eq!(scoped.conwip_capacity.repos_total, 1);
    assert_eq!(scoped.conwip_capacity.active_conwip, 3);
    assert_eq!(scoped.conwip_capacity.max_active_backlog_items, Some(2));
    assert!(scoped.conwip_capacity.over_capacity);

    for (query, expected) in [
        ("", &all_kpis.conwip_capacity),
        ("?repo=octo%2Falpha", &scoped.conwip_capacity),
    ] {
        let capacity: serde_json::Value = client
            .get(format!("http://{addr}/v1/kpis/conwip{query}"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(capacity, json!(expected));
    }

    // 4. Existing endpoints remain intact
    let _: LocksHealthResponse = client
        .get(format!("http://{addr}/v1/locks/health"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let _: CommandBaselinesResponse = client
        .get(format!("http://{addr}/v1/baselines/commands"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    server_handle.abort();
}

#[tokio::test]
async fn reviews_effectiveness_and_baselines_endpoints_end_to_end_over_sqlite() {
    use fabrica_core::secret::{SecretRedactor, SecretString};
    use fabrica_core::telemetry_api::{
        CiBaselinesResponse, CommandBaselinesResponse, ReviewsEffectivenessResponse,
    };
    use fabrica_telemetry::{TelemetryAuthConfig, compute_host_profile_hash};
    use serde_json::{Map, json};

    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("reviews_baselines_e2e.sqlite");
    let store: Arc<dyn TelemetryStore> = Arc::new(SqliteTelemetryStore::open(&db_path).unwrap());

    let policy = TelemetryAuthConfig {
        ingest_token: Some(SecretString::new("ingest-secret")),
        read_token: Some(SecretString::new("read-secret")),
        allow_insecure_no_auth: false,
    }
    .resolve("127.0.0.1:0".parse().unwrap())
    .unwrap();

    let router = build_telemetry_router(
        Arc::clone(&store),
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::new(),
        TelemetryServerConfig {
            auth: policy,
            ..TelemetryServerConfig::default()
        },
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::new();

    let ts = |hour: u32, min: u32| -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(&format!("2026-12-12T{hour:02}:{min:02}:00Z"))
            .unwrap()
            .with_timezone(&Utc)
    };

    let make_ev = |id: &str,
                   repo: &str,
                   agent: &str,
                   stage: Option<Stage>,
                   issue_number: Option<u64>,
                   pr_number: Option<u64>,
                   event: &str,
                   occurred: DateTime<Utc>,
                   fields: Map<String, serde_json::Value>| {
        let corr = CorrelationContext {
            agent: agent.to_string(),
            repo: repo.to_string(),
            run_id: format!("run-{id}"),
            stage: stage.map(StageId::from),
            issue_number,
            issue_trace_id: issue_number.map(|n| compute_issue_trace_id(repo, n)),
            pr_number,
            ..Default::default()
        };
        let mut rec = LogRecord::new(LogLevel::Info, event, &corr, occurred, fields);
        rec.event_id = id.to_string();
        rec
    };

    let host_linux = HostProfile {
        os: "linux".to_string(),
        arch: "x86_64".to_string(),
        cpu_count: 8,
        containerized: true,
    };
    let host_mac = HostProfile {
        os: "macos".to_string(),
        arch: "aarch64".to_string(),
        cpu_count: 10,
        containerized: false,
    };
    let host_linux_hash = compute_host_profile_hash(&host_linux);

    let mut impl_sonnet = Map::new();
    impl_sonnet.insert("model".to_string(), json!("claude-sonnet-4"));
    impl_sonnet.insert(event_fields::DURATION_MS.to_string(), json!(60_000));

    let mut impl_gemini = Map::new();
    impl_gemini.insert("model".to_string(), json!("gemini-2.5-pro"));
    impl_gemini.insert(event_fields::DURATION_MS.to_string(), json!(50_000));

    let mut claim_pr_100_r1 = Map::new();
    claim_pr_100_r1.insert("target_type".to_string(), json!("pr"));
    claim_pr_100_r1.insert("queue_wait_ms".to_string(), json!(12_000));

    let mut rev_100_r1 = Map::new();
    rev_100_r1.insert(event_fields::VERDICT.to_string(), json!("request_changes"));
    rev_100_r1.insert("blocking_count".to_string(), json!(2));
    rev_100_r1.insert("non_blocking_count".to_string(), json!(1));
    rev_100_r1.insert("model".to_string(), json!("gpt-5-codex"));

    let mut fb_100_r1 = Map::new();
    fb_100_r1.insert("implemented_count".to_string(), json!(2));
    fb_100_r1.insert("declined_count".to_string(), json!(0));
    fb_100_r1.insert("deferred_count".to_string(), json!(1));

    let mut claim_pr_100_r2 = Map::new();
    claim_pr_100_r2.insert("target_type".to_string(), json!("pr"));
    claim_pr_100_r2.insert("queue_wait_ms".to_string(), json!(6_000));

    let mut rev_100_r2 = Map::new();
    rev_100_r2.insert(event_fields::VERDICT.to_string(), json!("approve"));
    rev_100_r2.insert("blocking_count".to_string(), json!(0));
    rev_100_r2.insert("non_blocking_count".to_string(), json!(0));
    rev_100_r2.insert("model".to_string(), json!("gpt-5-codex"));

    let mut claim_pr_200 = Map::new();
    claim_pr_200.insert("target_type".to_string(), json!("pr"));
    claim_pr_200.insert("queue_wait_ms".to_string(), json!(18_000));

    let mut rev_200 = Map::new();
    rev_200.insert(event_fields::VERDICT.to_string(), json!("approve"));
    rev_200.insert("blocking_count".to_string(), json!(0));
    rev_200.insert("non_blocking_count".to_string(), json!(1));
    rev_200.insert("model".to_string(), json!("claude-opus-4"));

    let cmd_fields = |fp: &str, cache: &str, host: &HostProfile, branch: &str, dur: u64| {
        let mut f = Map::new();
        f.insert(event_fields::SOURCE.to_string(), json!("runner_gate"));
        f.insert("command_fingerprint".to_string(), json!(fp));
        f.insert("cache_state".to_string(), json!(cache));
        f.insert(
            "host_profile_hash".to_string(),
            json!(compute_host_profile_hash(host)),
        );
        f.insert("branch_context".to_string(), json!(branch));
        f.insert(event_fields::DURATION_MS.to_string(), json!(dur));
        f.insert("exit_code".to_string(), json!(0));
        f
    };

    let ci_check_fields = |name: &str, runner: &str, branch: &str, dur: u64| {
        let mut f = Map::new();
        f.insert("check_name".to_string(), json!(name));
        f.insert("runner_label".to_string(), json!(runner));
        f.insert("branch_context".to_string(), json!(branch));
        f.insert("conclusion".to_string(), json!("success"));
        f.insert(event_fields::DURATION_MS.to_string(), json!(dur));
        f
    };

    let ci_run_fields = |branch: &str, wait_ms: u64| {
        let mut f = Map::new();
        f.insert("branch_context".to_string(), json!(branch));
        f.insert("outcome".to_string(), json!("passed"));
        f.insert(event_fields::WAIT_MS.to_string(), json!(wait_ms));
        f
    };

    let batch = IngestEventsRequest {
        events: vec![
            // Review lifecycle in octo/alpha (author=agent-a, reviewer=agent-b)
            make_ev(
                "e2e-impl-10",
                "octo/alpha",
                "agent-a[bot]",
                Some(Stage::Implementation),
                Some(10),
                None,
                events::COPILOT_COMPLETED,
                ts(9, 0),
                impl_sonnet,
            ),
            make_ev(
                "e2e-pr-100",
                "octo/alpha",
                "agent-a[bot]",
                Some(Stage::Implementation),
                Some(10),
                Some(100),
                events::PR_OPENED,
                ts(9, 5),
                Map::new(),
            ),
            make_ev(
                "e2e-rclaim-100-1",
                "octo/alpha",
                "agent-b[bot]",
                Some(Stage::Review),
                Some(10),
                Some(100),
                events::WORK_CLAIMED,
                ts(9, 10),
                claim_pr_100_r1,
            ),
            make_ev(
                "e2e-rev-100-1",
                "octo/alpha",
                "agent-b[bot]",
                Some(Stage::Review),
                Some(10),
                Some(100),
                events::REVIEW_SUBMITTED,
                ts(9, 15),
                rev_100_r1,
            ),
            make_ev(
                "e2e-fb-100-1",
                "octo/alpha",
                "agent-a[bot]",
                Some(Stage::Feedback),
                Some(10),
                Some(100),
                events::FEEDBACK_COMPLETED,
                ts(9, 25),
                fb_100_r1,
            ),
            make_ev(
                "e2e-rclaim-100-2",
                "octo/alpha",
                "agent-b[bot]",
                Some(Stage::Review),
                Some(10),
                Some(100),
                events::WORK_CLAIMED,
                ts(9, 30),
                claim_pr_100_r2,
            ),
            make_ev(
                "e2e-rev-100-2",
                "octo/alpha",
                "agent-b[bot]",
                Some(Stage::Review),
                Some(10),
                Some(100),
                events::REVIEW_SUBMITTED,
                ts(9, 35),
                rev_100_r2,
            ),
            // Review lifecycle in octo/beta (author=agent-c, reviewer=agent-a)
            make_ev(
                "e2e-impl-20",
                "octo/beta",
                "agent-c[bot]",
                Some(Stage::Implementation),
                Some(20),
                None,
                events::COPILOT_COMPLETED,
                ts(10, 0),
                impl_gemini,
            ),
            make_ev(
                "e2e-pr-200",
                "octo/beta",
                "agent-c[bot]",
                Some(Stage::Implementation),
                Some(20),
                Some(200),
                events::PR_OPENED,
                ts(10, 5),
                Map::new(),
            ),
            make_ev(
                "e2e-rclaim-200",
                "octo/beta",
                "agent-a[bot]",
                Some(Stage::Review),
                Some(20),
                Some(200),
                events::WORK_CLAIMED,
                ts(10, 10),
                claim_pr_200,
            ),
            make_ev(
                "e2e-rev-200",
                "octo/beta",
                "agent-a[bot]",
                Some(Stage::Review),
                Some(20),
                Some(200),
                events::REVIEW_SUBMITTED,
                ts(10, 15),
                rev_200,
            ),
            // Command baselines across two repos, two hosts, two agents
            make_ev(
                "e2e-cmd-1",
                "octo/alpha",
                "agent-a[bot]",
                Some(Stage::Implementation),
                Some(10),
                Some(100),
                events::COMMAND_COMPLETED,
                ts(9, 2),
                cmd_fields("cmd:cargo-test", "warm", &host_linux, "pr", 2_000),
            ),
            make_ev(
                "e2e-cmd-2",
                "octo/alpha",
                "agent-a[bot]",
                Some(Stage::Implementation),
                Some(10),
                Some(100),
                events::COMMAND_COMPLETED,
                ts(9, 4),
                cmd_fields("cmd:cargo-test", "warm", &host_linux, "pr", 4_000),
            ),
            make_ev(
                "e2e-cmd-3",
                "octo/beta",
                "agent-c[bot]",
                Some(Stage::Implementation),
                Some(20),
                Some(200),
                events::COMMAND_COMPLETED,
                ts(10, 2),
                cmd_fields("cmd:cargo-test", "cold", &host_mac, "main", 8_000),
            ),
            // CI check + CI run baselines
            make_ev(
                "e2e-ci-1",
                "octo/alpha",
                "agent-a[bot]",
                Some(Stage::CiFix),
                Some(10),
                Some(100),
                events::CI_CHECK_COMPLETED,
                ts(9, 6),
                ci_check_fields("rust-test", "ubuntu-latest", "pr", 20_000),
            ),
            make_ev(
                "e2e-ci-2",
                "octo/beta",
                "agent-c[bot]",
                Some(Stage::CiFix),
                Some(20),
                Some(200),
                events::CI_CHECK_COMPLETED,
                ts(10, 6),
                ci_check_fields("rust-test", "ubuntu-latest", "main", 15_000),
            ),
            make_ev(
                "e2e-cirun-1",
                "octo/alpha",
                "agent-a[bot]",
                Some(Stage::CiFix),
                Some(10),
                Some(100),
                events::CI_RUN_COMPLETED,
                ts(9, 7),
                ci_run_fields("pr", 42_000),
            ),
            make_ev(
                "e2e-cirun-main-wait",
                "octo/alpha",
                "agent-a[bot]",
                Some(Stage::CiFix),
                Some(10),
                Some(100),
                events::CI_RUN_COMPLETED,
                ts(9, 8),
                ci_run_fields("main_baseline", 30_000),
            ),
        ],
    };

    let ingest_resp: IngestResponse = client
        .post(format!("{base_url}/v1/ingest/events"))
        .bearer_auth("ingest-secret")
        .json(&batch)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ingest_resp.accepted, 18);

    // 1. Auth enforced on all three endpoints
    for path in [
        "/v1/reviews/effectiveness",
        "/v1/baselines/commands",
        "/v1/baselines/ci",
    ] {
        assert_eq!(
            client
                .get(format!("{base_url}{path}"))
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::UNAUTHORIZED
        );
    }

    // 2. GET /v1/reviews/effectiveness: all-repo aggregation
    let all_reviews: ReviewsEffectivenessResponse = client
        .get(format!("{base_url}/v1/reviews/effectiveness"))
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all_reviews.groups.len(), 2);

    let g0 = &all_reviews.groups[0];
    assert_eq!(g0.author_model, "claude-sonnet-4");
    assert_eq!(g0.reviewer_model, "gpt-5-codex");
    assert_eq!(g0.review_count, 2);
    assert_eq!(g0.blocking_findings, 2);
    assert_eq!(g0.non_blocking_findings, 1);
    assert_eq!(g0.fixed_count, 2);
    assert_eq!(g0.disputed_count, 0);
    assert_eq!(g0.deferred_count, 1);
    assert!((g0.first_pass_approval_rate - 0.0).abs() < 1e-9);
    assert!((g0.mean_rework_rounds - 1.0).abs() < 1e-9);
    assert_eq!(g0.review_queue_wait_ms.count, 2);
    assert_eq!(g0.review_queue_wait_ms.mean_ms, Some(9_000.0));

    let g1 = &all_reviews.groups[1];
    assert_eq!(g1.author_model, "gemini-2.5-pro");
    assert_eq!(g1.reviewer_model, "claude-opus-4");
    assert_eq!(g1.review_count, 1);
    assert!((g1.first_pass_approval_rate - 1.0).abs() < 1e-9);
    assert!((g1.mean_rework_rounds - 0.0).abs() < 1e-9);
    assert_eq!(g1.review_queue_wait_ms.p50_ms, Some(18_000.0));

    // Single-repo & per-agent review slicing
    let beta_reviews: ReviewsEffectivenessResponse = client
        .get(format!("{base_url}/v1/reviews/effectiveness"))
        .query(&[("repo", "octo/beta")])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(beta_reviews.groups.len(), 1);
    assert_eq!(beta_reviews.groups[0].reviewer_model, "claude-opus-4");

    let agent_b_reviews: ReviewsEffectivenessResponse = client
        .get(format!("{base_url}/v1/reviews/effectiveness"))
        .query(&[("agent", "agent-b[bot]")])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(agent_b_reviews.groups.len(), 1);
    assert_eq!(agent_b_reviews.groups[0].reviewer_model, "gpt-5-codex");

    // Windowed cross-boundary slice starting after PR 100 round 1 & feedback (`ts(9, 25)`),
    // before PR 100 round 2 (`ts(9, 35)`): resolves pre-window author model (`claude-sonnet-4`),
    // pairs pre-window review claim (`ts(9, 30)` -> 6_000ms), preserves `first_pass_approval_rate == 0.0`,
    // and excludes pre-window feedback dispositions.
    let windowed_reviews: ReviewsEffectivenessResponse = client
        .get(format!("{base_url}/v1/reviews/effectiveness"))
        .query(&[
            ("repo", "octo/alpha"),
            ("from", "2026-12-12T09:32:00Z"),
            ("to", "2026-12-12T09:40:00Z"),
        ])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(windowed_reviews.groups.len(), 1);
    let wg = &windowed_reviews.groups[0];
    assert_eq!(wg.author_model, "claude-sonnet-4");
    assert_eq!(wg.reviewer_model, "gpt-5-codex");
    assert_eq!(wg.review_count, 1);
    assert_eq!(wg.fixed_count, 0);
    assert_eq!(wg.deferred_count, 0);
    assert!((wg.first_pass_approval_rate - 0.0).abs() < 1e-9);
    assert_eq!(wg.review_queue_wait_ms.count, 1);
    assert_eq!(wg.review_queue_wait_ms.p50_ms, Some(6_000.0));

    // 3. GET /v1/baselines/commands: all-repo, filter params, per-agent, max_recent_samples
    let all_cmds: CommandBaselinesResponse = client
        .get(format!("{base_url}/v1/baselines/commands"))
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all_cmds.groups.len(), 2);

    let filtered_cmds: CommandBaselinesResponse = client
        .get(format!("{base_url}/v1/baselines/commands"))
        .query(&[
            ("repo", "octo/alpha"),
            ("agent", "agent-a[bot]"),
            ("command_fingerprint", "cmd:cargo-test"),
            ("host_profile_hash", host_linux_hash.as_str()),
            ("cache_state", "warm"),
            ("branch_context", "pr"),
            ("max_recent_samples", "1"),
        ])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(filtered_cmds.groups.len(), 1);
    assert_eq!(filtered_cmds.groups[0].distribution.count, 2);
    assert_eq!(filtered_cmds.groups[0].distribution.mean_ms, Some(3_000.0));
    assert_eq!(filtered_cmds.groups[0].recent_samples.len(), 1);
    assert_eq!(filtered_cmds.groups[0].recent_samples[0].duration_ms, 4_000);

    // 4. GET /v1/baselines/ci: default ci_check, filters, per-agent, and explicit source=ci_run
    let all_ci: CiBaselinesResponse = client
        .get(format!("{base_url}/v1/baselines/ci"))
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all_ci.groups.len(), 2);

    let main_ci: CiBaselinesResponse = client
        .get(format!("{base_url}/v1/baselines/ci"))
        .query(&[
            ("agent", "agent-c[bot]"),
            ("check_name", "rust-test"),
            ("runner_label", "ubuntu-latest"),
            ("branch_context", "main"),
        ])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(main_ci.groups.len(), 1);
    assert_eq!(main_ci.groups[0].repo, "octo/beta");
    assert_eq!(main_ci.groups[0].distribution.p50_ms, Some(15_000.0));

    let ci_run: CiBaselinesResponse = client
        .get(format!("{base_url}/v1/baselines/ci"))
        .query(&[("source", "ci_run")])
        .bearer_auth("read-secret")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ci_run.groups.len(), 1);
    assert_eq!(ci_run.groups[0].repo, "octo/alpha");
    assert_eq!(ci_run.groups[0].branch_context, "pr");
    assert_eq!(ci_run.groups[0].distribution.count, 1);
    assert_eq!(ci_run.groups[0].distribution.p50_ms, Some(42_000.0));

    // 5. Empty time window returns 200 with empty groups across all three endpoints
    for path in [
        "/v1/reviews/effectiveness",
        "/v1/baselines/commands",
        "/v1/baselines/ci",
    ] {
        let val: serde_json::Value = client
            .get(format!("{base_url}{path}"))
            .query(&[
                ("from", "2027-01-01T00:00:00Z"),
                ("to", "2027-01-02T00:00:00Z"),
            ])
            .bearer_auth("read-secret")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(val["groups"], json!([]));
    }

    server_handle.abort();
}

#[test]
fn cli_help_hides_database_url_env_value() {
    let secret_pw = "super-secret-help-pg-pw-9481";
    let dsn = format!("postgres://admin:{secret_pw}@db.example.internal:5432/telemetry");

    let output = Command::new(bin_path())
        .arg("--help")
        .env("FABRICA_TELEMETRY_DATABASE_URL", &dsn)
        .output()
        .expect("run fabrica-telemetry-api --help");

    assert!(
        output.status.success(),
        "--help should succeed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("FABRICA_TELEMETRY_DATABASE_URL"),
        "expected env var name in --help output"
    );
    assert!(
        !stdout.contains(secret_pw) && !stderr.contains(secret_pw),
        "database URL password leaked in --help output"
    );
    assert!(
        !stdout.contains("db.example.internal") && !stderr.contains("db.example.internal"),
        "database URL env value leaked in --help output"
    );
}

#[test]
fn startup_errors_never_leak_database_url_credentials() {
    let cases = [
        (
            "unsupported scheme",
            "mysql://admin:secret-mysql-pw-1122@db.example.internal:3306/telemetry",
            "secret-mysql-pw-1122",
        ),
        (
            "malformed postgres port",
            "postgres://admin:secret-pg-badport-3344@db.example.internal:notaport/telemetry",
            "secret-pg-badport-3344",
        ),
        (
            "unreachable postgres host",
            "postgresql://admin:secret-pg-conn-5566@127.0.0.1:1/telemetry",
            "secret-pg-conn-5566",
        ),
        (
            "malformed scheme with credentials before delimiter",
            "user:secret-before-delim-7788@db.example.internal/db?next=http://other",
            "secret-before-delim-7788",
        ),
    ];

    for (label, dsn, secret) in cases {
        let output = Command::new(bin_path())
            .env_remove("FABRICA_TELEMETRY_BIND")
            .env_remove("FABRICA_TELEMETRY_INGEST_TOKEN")
            .env_remove("FABRICA_TELEMETRY_READ_TOKEN")
            .env("FABRICA_TELEMETRY_DATABASE_URL", dsn)
            .output()
            .expect("run fabrica-telemetry-api");

        assert!(
            !output.status.success(),
            "case '{label}' should fail startup"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stdout.contains(secret) && !stderr.contains(secret),
            "case '{label}' leaked password '{secret}' in stdout='{stdout}' stderr='{stderr}'"
        );
    }
}

#[tokio::test]
async fn ingest_events_and_metrics_isolate_malformed_items_in_batch() {
    use fabrica_core::secret::SecretRedactor;
    use serde_json::json;

    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("ingest_partial_batch.sqlite");
    let store: Arc<dyn TelemetryStore> =
        Arc::new(SqliteTelemetryStore::open(&db_path).expect("open sqlite store"));

    let router = build_telemetry_router(
        Arc::clone(&store),
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::new(),
        TelemetryServerConfig::default(),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let base_url = format!("http://{addr}");
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let client = reqwest::Client::new();
    let now = Utc::now();

    // 1. POST /v1/ingest/events with two valid events and one malformed item -> 200 OK
    let ev_hb = sample_heartbeat("partial-ev-hb", "octo/alpha", "agent-a[bot]", "run-1", now);
    let ev_claimed = {
        let corr = CorrelationContext {
            agent: "agent-a[bot]".to_string(),
            repo: "octo/alpha".to_string(),
            run_id: "run-1".to_string(),
            stage: Some(StageId::from(Stage::Implementation)),
            issue_number: Some(46),
            ..Default::default()
        };
        let mut rec = LogRecord::new(
            LogLevel::Info,
            events::WORK_CLAIMED,
            &corr,
            now,
            serde_json::Map::new(),
        );
        rec.event_id = "partial-ev-claimed".to_string();
        rec
    };

    let events_payload = json!({
        "events": [
            ev_hb,
            {
                "telemetry_schema_version": 1,
                "event_id": "partial-ev-bad",
                "ts": "not-an-rfc3339-timestamp",
                "issue_number": "wrong-type"
            },
            ev_claimed
        ]
    });

    let events_resp = client
        .post(format!("{base_url}/v1/ingest/events"))
        .json(&events_payload)
        .send()
        .await
        .expect("post /v1/ingest/events");
    assert_eq!(events_resp.status(), reqwest::StatusCode::OK);
    let events_body: IngestResponse = events_resp.json().await.expect("parse events response");
    assert_eq!(events_body.accepted, 2);
    assert_eq!(events_body.duplicates, 0);
    assert_eq!(events_body.rejected, 1);

    // Verify both valid events were persisted in SQLite and projected to fleet state.
    let stored_events = store
        .list_events_after_seq(None, None, 0, 10)
        .await
        .expect("list stored events");
    let stored_ids: Vec<&str> = stored_events
        .iter()
        .map(|ev| ev.record.event_id.as_str())
        .collect();
    assert_eq!(stored_ids, vec!["partial-ev-hb", "partial-ev-claimed"]);

    let fleet: FleetAgentsResponse = client
        .get(format!("{base_url}/v1/fleet/agents?repo=octo/alpha"))
        .send()
        .await
        .expect("get fleet")
        .error_for_status()
        .expect("fleet 200")
        .json()
        .await
        .expect("parse fleet");
    assert_eq!(fleet.agents.len(), 1);
    assert_eq!(fleet.agents[0].agent, "agent-a[bot]");

    // 2. POST /v1/ingest/metrics with two valid metrics and one malformed item -> 200 OK
    let mut labels = BTreeMap::new();
    labels.insert("repo".to_string(), "octo/alpha".to_string());
    labels.insert("agent".to_string(), "agent-a[bot]".to_string());
    let metric_1 = MetricRecord::counter("fabrica.pr.merged.count", 1.0, labels.clone(), now);
    let metric_2 = MetricRecord::histogram("fabrica.stage.duration_ms", 250.0, labels, now);

    let metrics_payload = json!({
        "metrics": [
            metric_1,
            {
                "telemetry_schema_version": 1,
                "event_id": "partial-metric-bad",
                "name": "fabrica.bad",
                "kind": "not_a_metric_kind",
                "value": "NaN"
            },
            metric_2
        ]
    });

    let metrics_resp = client
        .post(format!("{base_url}/v1/ingest/metrics"))
        .json(&metrics_payload)
        .send()
        .await
        .expect("post /v1/ingest/metrics");
    assert_eq!(metrics_resp.status(), reqwest::StatusCode::OK);
    let metrics_body: IngestResponse = metrics_resp.json().await.expect("parse metrics response");
    assert_eq!(metrics_body.accepted, 2);
    assert_eq!(metrics_body.duplicates, 0);
    assert_eq!(metrics_body.rejected, 1);

    // Re-submitting the two valid metrics confirms both were persisted in SQLite.
    let dup_metrics_resp: IngestResponse = client
        .post(format!("{base_url}/v1/ingest/metrics"))
        .json(&IngestMetricsRequest {
            metrics: vec![metric_1, metric_2],
        })
        .send()
        .await
        .expect("re-post valid metrics")
        .error_for_status()
        .expect("re-post 200")
        .json()
        .await
        .expect("parse re-post response");
    assert_eq!(dup_metrics_resp.accepted, 0);
    assert_eq!(dup_metrics_resp.duplicates, 2);
    assert_eq!(dup_metrics_resp.rejected, 0);

    // 3. Invalid top-level JSON and invalid envelopes still return 400 / 422
    let bad_json_events = client
        .post(format!("{base_url}/v1/ingest/events"))
        .header("content-type", "application/json")
        .body("{malformed")
        .send()
        .await
        .expect("post malformed json events");
    assert_eq!(bad_json_events.status(), reqwest::StatusCode::BAD_REQUEST);

    let non_array_events = client
        .post(format!("{base_url}/v1/ingest/events"))
        .json(&json!({ "events": "not-an-array" }))
        .send()
        .await
        .expect("post non-array events");
    assert_eq!(
        non_array_events.status(),
        reqwest::StatusCode::UNPROCESSABLE_ENTITY
    );

    let missing_metrics = client
        .post(format!("{base_url}/v1/ingest/metrics"))
        .json(&json!({ "unexpected": [] }))
        .send()
        .await
        .expect("post missing metrics envelope");
    assert_eq!(
        missing_metrics.status(),
        reqwest::StatusCode::UNPROCESSABLE_ENTITY
    );

    let non_array_metrics = client
        .post(format!("{base_url}/v1/ingest/metrics"))
        .json(&json!({ "metrics": 42 }))
        .send()
        .await
        .expect("post non-array metrics");
    assert_eq!(
        non_array_metrics.status(),
        reqwest::StatusCode::UNPROCESSABLE_ENTITY
    );

    // Positional-sequence envelopes (`[[]]`, `[[null]]`) must be rejected with 422.
    for endpoint in ["/v1/ingest/events", "/v1/ingest/metrics"] {
        for raw_seq in ["[[]]", "[[null]]"] {
            let seq_resp = client
                .post(format!("{base_url}{endpoint}"))
                .header("content-type", "application/json")
                .body(raw_seq)
                .send()
                .await
                .expect("post positional sequence envelope");
            assert_eq!(
                seq_resp.status(),
                reqwest::StatusCode::UNPROCESSABLE_ENTITY,
                "expected 422 for {endpoint} body {raw_seq}"
            );
        }
    }

    // Raw JSON with duplicate known fields must be isolated as rejected and not persisted.
    let valid_raw_ev = sample_heartbeat(
        "partial-ev-raw-valid",
        "octo/alpha",
        "agent-a[bot]",
        "run-1",
        now,
    );
    let valid_raw_ev_json = serde_json::to_string(&valid_raw_ev).expect("serialize valid event");
    let dup_head_sha_ev_json = format!(
        r#"{{"telemetry_schema_version":1,"event_id":"partial-ev-dup-head-sha","ts":"{}","level":"info","event":"runner.heartbeat","agent":"agent-a[bot]","repo":"octo/alpha","run_id":"run-1","head_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}"#,
        now.to_rfc3339()
    );
    let dup_ev_resp = client
        .post(format!("{base_url}/v1/ingest/events"))
        .header("content-type", "application/json")
        .body(format!(
            r#"{{"events":[{valid_raw_ev_json},{dup_head_sha_ev_json}]}}"#
        ))
        .send()
        .await
        .expect("post raw duplicate-field event batch");
    assert_eq!(dup_ev_resp.status(), reqwest::StatusCode::OK);
    let dup_ev_body: IngestResponse = dup_ev_resp
        .json()
        .await
        .expect("parse duplicate-field event response");
    assert_eq!(dup_ev_body.accepted, 1);
    assert_eq!(dup_ev_body.duplicates, 0);
    assert_eq!(dup_ev_body.rejected, 1);

    let stored_after_dup = store
        .list_events_after_seq(None, None, 0, 10)
        .await
        .expect("list stored events after duplicate-field batch");
    let stored_ids_after_dup: Vec<&str> = stored_after_dup
        .iter()
        .map(|ev| ev.record.event_id.as_str())
        .collect();
    assert_eq!(
        stored_ids_after_dup,
        vec![
            "partial-ev-hb",
            "partial-ev-claimed",
            "partial-ev-raw-valid"
        ]
    );

    server_handle.abort();
}
