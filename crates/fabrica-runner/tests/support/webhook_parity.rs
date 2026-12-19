//! Exercise the private SSE wire format without opening a listener or relaxing runner TLS.
use super::*;
use axum::{Router, body::Body, http::Request};
use fabrica_core::pool::{PoolFile, ProvisionPlanRequest, build_provision_plan};
use fabrica_core::telemetry_api::BoxFuture;
use fabrica_core::webhook::{Wakeup, WakeupPort};
use fabrica_telemetry::{
    GitHubWebhookReceiver, NoopRepoSyncStatusProvider, TelemetryAuthConfig, TelemetryServerConfig,
    build_telemetry_router,
};
use fabrica_telemetry_sqlite::SqliteTelemetryStore;
use hmac::{Hmac, Mac};
use http_body_util::BodyExt;
use sha2::Sha256;
use tokio::sync::mpsc;
use tower::ServiceExt;
use uuid::Uuid;

const REPO: &str = "example-org/example-repo";
const SECRET: &str = "synthetic-app-secret";

struct Subscriber(mpsc::UnboundedReceiver<Wakeup>);

impl WakeupPort for Subscriber {
    fn discard_pending(&mut self) {
        while self.0.try_recv().is_ok() {}
    }

    fn next(&mut self) -> BoxFuture<'_, Option<Wakeup>> {
        Box::pin(self.0.recv())
    }
}

async fn subscribe() -> (Router, Body) {
    let receiver = GitHubWebhookReceiver::new(
        7.try_into().unwrap(),
        SecretString::new(SECRET),
        [(
            (11.try_into().unwrap(), 22.try_into().unwrap()),
            REPO.into(),
        )]
        .into(),
        Arc::default(),
    )
    .unwrap();
    let api = build_telemetry_router(
        Arc::new(SqliteTelemetryStore::open_in_memory().unwrap()),
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::new(),
        TelemetryServerConfig {
            auth: TelemetryAuthConfig {
                read_token: Some(SecretString::new("fixture-read")),
                ingest_token: Some(SecretString::new("fixture-ingest")),
                allow_insecure_no_auth: false,
            }
            .resolve("127.0.0.1:8080".parse().unwrap())
            .unwrap(),
            github_webhook: Some(Arc::new(receiver)),
            stream_heartbeat_interval: Duration::from_secs(300),
            ..Default::default()
        },
    );
    let request = Request::get(format!("/v1/stream/events?topics=wakeups&repo={REPO}"))
        .header("authorization", "Bearer fixture-read")
        .body(Body::empty())
        .unwrap();
    let response = api.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), 200);
    (api, response.into_body())
}

async fn deliver(api: &Router, stream: &mut Body, event: &str, mut payload: Value) -> Wakeup {
    payload["installation"] = json!({"id":11});
    payload["repository"] = json!({"id":22, "full_name":REPO});
    let bytes = serde_json::to_vec(&payload).unwrap();
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(&bytes);
    let request = Request::post("/v1/webhooks/github")
        .header("content-type", "application/json")
        .header("x-github-event", event)
        .header("x-github-delivery", Uuid::new_v4().to_string())
        .header(
            "x-hub-signature-256",
            format!("sha256={}", hex::encode(mac.finalize().into_bytes())),
        )
        .body(Body::from(bytes))
        .unwrap();
    assert_eq!(api.clone().oneshot(request).await.unwrap().status(), 202);
    let bytes = stream.frame().await.unwrap().unwrap().into_data().unwrap();
    let frame = std::str::from_utf8(&bytes).unwrap();
    let data = frame.strip_prefix("event: github.wakeup\ndata: ").unwrap();
    Wakeup::Hint(serde_json::from_str(data).unwrap())
}

pub(super) async fn wait_for_external_ci(
    mut peer: IssueAgentRunner,
    state: &Mutex<SharedGitHubState>,
    head: &str,
    enabled: bool,
) -> IssueAgentRunner {
    let pool = tempdir().unwrap();
    let key = pool.path().join("hook");
    let plan = build_provision_plan(
        &ProvisionPlanRequest {
            repo: REPO,
            org: None,
            per_repo: false,
            prefix: None,
            pool_dir: pool.path(),
            count: None,
            name: None,
            readonly_only: true,
            skip_readonly: false,
            webhook_url: enabled.then_some("https://hooks.example/v1/webhooks/github"),
            webhook_secret_file: enabled.then_some(&key),
        },
        &PoolFile::empty(REPO),
        |_| false,
    )
    .unwrap();
    let manifest = plan.read_only_manifest("fixture", REPO, "http://127.0.0.1/callback");
    assert_eq!(manifest.hook_attributes.active, enabled);
    let (tx, rx) = mpsc::unbounded_channel();
    let mut subscription = if manifest.hook_attributes.active {
        peer = peer.with_wakeups(Box::new(Subscriber(rx)));
        Some(subscribe().await)
    } else {
        None
    };
    state.lock().unwrap().check_runs_by_sha.insert(
        head.into(),
        vec![json!({"id":1,"name":"CI","status":"in_progress","conclusion":null})],
    );
    let assert_pending = |reads| {
        let github = state.lock().unwrap();
        assert_eq!(
            github
                .tokens_seen
                .iter()
                .filter(|(actor, call)| actor == "agent-betty"
                    && call.ends_with(&format!("/{head}/check-runs?per_page=100")))
                .count(),
            reads
        );
        assert_eq!(github.prs[0].assignees, Vec::<String>::new());
        assert_eq!(github.submitted_review_payloads, []);
    };
    tokio::time::pause();
    let drive = async move {
        for (index, (event, body)) in [
            (
                "pull_request",
                json!({"action":"opened","pull_request":{"number":100,"head":{"sha":head}}}),
            ),
            // An earlier attempt finished, but GitHub still reports pending external CI.
            (
                "check_run",
                json!({"action":"completed","check_run":{"name":"CI","head_sha":head,
                "conclusion":"success","pull_requests":[{"number":100}]}}),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            // Leave the full cooldown plus jitter between matching notifications.
            tokio::time::sleep(Duration::from_secs(7)).await;
            let before = 1 + index * (1 + usize::from(enabled));
            assert_pending(before);
            if let Some((api, stream)) = &mut subscription {
                assert!(manifest.default_events.iter().any(|name| name == event));
                tx.send(deliver(api, stream, event, body).await).unwrap();
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert_pending(before + usize::from(enabled));
            tokio::time::sleep(Duration::from_secs(52)).await;
        }
        drop((subscription, tx));
        tokio::time::sleep(Duration::from_secs(61)).await;
        assert_pending(if enabled { 6 } else { 4 });
    };
    tokio::select! {
        result = peer.run_loop() => panic!("unexpected exit while waiting: {result:?}"),
        () = drive => {}
    }
    tokio::time::resume();
    peer
}
