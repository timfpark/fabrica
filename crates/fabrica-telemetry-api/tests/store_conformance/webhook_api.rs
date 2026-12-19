use super::{
    IsolatedPostgresSchema, SqliteTelemetryStore, TEST_POSTGRES_URL_ENV, TelemetryStore, dt,
    events, make_event,
};
use chrono::Utc;
use fabrica_core::telemetry_api::{GitHubSweepCheckpoint, IssueLifecycleSummary};
use fabrica_core::webhook::{WebhookDelivery, WebhookDeliveryKey, WebhookInsert};
use fabrica_telemetry::webhook::normalize_webhook;
use hmac::{Hmac, Mac};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx_core::executor::Executor;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

const SECRET: &str = "synthetic-receiver-secret";
const READ: &str = "synthetic-stream-read";
const REPO: &str = "demo/widget";

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn start(
    database: &str,
    key: Option<&Path>,
    rest: &str,
    paused: bool,
) -> (Server, String, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fabrica-telemetry-api"));
    command.env_clear();
    if paused {
        command.args(["--no-ui", "--no-migrate"]);
    }
    if let Some(key) = key {
        command
            .env("FABRICA_TELEMETRY_WEBHOOK_APP_ID", "7")
            .env("FABRICA_TELEMETRY_WEBHOOK_SECRET_FILE", key)
            .env(
                "FABRICA_TELEMETRY_WEBHOOK_REPOS",
                "11:22:demo/widget,11:23:demo/second",
            )
            .env("FABRICA_TELEMETRY_WEBHOOK_PAUSED", paused.to_string());
    } else {
        command.args(["--repos", REPO]);
    }
    let mut child = command
        .env("FABRICA_TELEMETRY_DATABASE_URL", database)
        .env("FABRICA_TELEMETRY_READ_TOKEN", READ)
        .env("FABRICA_TELEMETRY_INGEST_TOKEN", "synthetic-ingest")
        .env("FABRICA_GITHUB_READ_TOKEN", "ghs_synthetic_recovery")
        .args([
            "--bind",
            "127.0.0.1:0",
            "--github-api-base-url",
            rest,
            "--stream-heartbeat-interval-ms",
            "100",
            "--reconciler-active-interval",
            if paused { "60" } else { "4" },
        ])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let server = Server(child);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in lines {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let url = timeout(Duration::from_secs(10), async {
        loop {
            let line = rx.recv().await.expect("API exited before listening");
            if let Some(bound) = line.strip_prefix("fabrica-telemetry-api listening on ") {
                break bound.split_whitespace().next().unwrap().to_owned();
            }
        }
    })
    .await
    .expect("API startup timed out");
    (server, url, rx)
}

fn body(repo: &str, issue: u64) -> String {
    let id = if repo == REPO { 22 } else { 44 };
    json!({
        "installation":{"id":11}, "repository":{"id":id,"full_name":repo},
        "issue":{"number":issue,"updated_at":"2026-12-17T01:02:03Z","body":"private prose"},
        "action":"labeled","label":{"name":"ready"},"sender":{"login":"sender"}
    })
    .to_string()
}

async fn drained(store: &dyn TelemetryStore) {
    timeout(Duration::from_secs(3), async {
        while store.oldest_pending_webhook().await.unwrap().is_some() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("receipt was not drained");
}

async fn projected(store: &dyn TelemetryStore, issue: u64) {
    drained(store).await;
    let events = store.get_issue_github_timeline(REPO, issue).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].label_name.as_deref(), Some("ready"));
}

fn signed(
    client: &Client,
    url: &str,
    event: &str,
    id: Uuid,
    secret: &str,
    payload: String,
) -> reqwest::RequestBuilder {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(payload.as_bytes());
    client
        .post(format!("{url}/v1/webhooks/github"))
        .header("Content-Type", "application/json")
        .header("X-GitHub-Event", event)
        .header("X-GitHub-Delivery", id.to_string())
        .header(
            "X-Hub-Signature-256",
            format!("sha256={}", hex::encode(mac.finalize().into_bytes())),
        )
        .body(payload)
}

async fn github(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rest = format!("http://{}", listener.local_addr().unwrap());
    let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (rest, mock)
}

async fn unavailable_github() -> (String, tokio::task::JoinHandle<()>) {
    github(
        axum::Router::new()
            .fallback(|| async { (StatusCode::SERVICE_UNAVAILABLE, "private REST detail") }),
    )
    .await
}

async fn exercise(database: &str, store: &dyn TelemetryStore) {
    let key = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(key.path(), format!("{SECRET}\n")).unwrap();
    let (rest, mock) = unavailable_github().await;
    store
        .upsert_fleet_state(&super::make_fleet_state(
            "demo/other",
            "agent",
            "run",
            super::RunnerState::Idle,
            None,
            Utc::now(),
        ))
        .await
        .unwrap();
    let (server, url, mut logs) = start(database, Some(key.path()), &rest, false).await;
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let stream = format!("{url}/v1/stream/events?topics=wakeups&repo=demo%2Fwidget");
    assert_eq!(
        client
            .get(&stream)
            .bearer_auth("synthetic-ingest")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let subscribe = async || {
        client
            .get(&stream)
            .bearer_auth(READ)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
    };
    let mut subscriber = subscribe().await;
    let stalled = subscribe().await;
    let delivery = Uuid::new_v4();
    let post = async |repo: &str, secret: &str, id: Uuid| {
        let mut request = signed(&client, &url, "issues", id, secret, body(repo, 42));
        if secret != SECRET {
            request = request.bearer_auth("synthetic-ingest");
        }
        request.send().await.unwrap().status()
    };
    assert_eq!(
        post(REPO, "other-app", delivery).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post("demo/other", SECRET, delivery).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(REPO, SECRET, Uuid::nil()).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let (one, two) = tokio::join!(post(REPO, SECRET, delivery), post(REPO, SECRET, delivery));
    let mut statuses = [one, two];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::ACCEPTED, StatusCode::NO_CONTENT]);
    projected(store, 42).await;
    let mut frames = String::new();
    while !frames
        .split_once("github.wakeup")
        .is_some_and(|(_, tail)| tail.contains("stream.heartbeat"))
    {
        frames.push_str(std::str::from_utf8(&subscriber.chunk().await.unwrap().unwrap()).unwrap());
    }
    assert_eq!(frames.matches("event: github.wakeup").count(), 1);
    assert!(frames.contains("\"issue\":42") && !frames.contains("private prose"));
    let health = client
        .get(format!("{url}/v1/health"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!health.contains("webhook"));
    timeout(Duration::from_secs(8), async {
        let mut observed = [false; 6];
        while !observed.iter().all(|v| *v) {
            let line = logs.recv().await.unwrap();
            for private in [
                SECRET,
                READ,
                "ghs_synthetic_recovery",
                "synthetic-ingest",
                "private prose",
                "sha256=",
                "private REST detail",
                "private storage detail",
            ] {
                assert!(!line.contains(private));
            }
            let record: Value = serde_json::from_str(&line).unwrap();
            match record["event"].as_str() {
                Some("telemetry.webhook_outcomes") if record["duplicate"] == 1 => {
                    assert_eq!(record["accepted"], 1);
                    assert_eq!(record["rejected"], 2);
                    assert_eq!(record["failed"], 1);
                    observed[0] = true;
                }
                Some("telemetry.webhook_queue") => {
                    observed[1] = record["oldest_pending_age_ms"].is_null();
                }
                Some("telemetry.webhook_processing") => {
                    observed[2] = record["projection_lag_ms"].is_number();
                }
                Some("telemetry.rest_sweep") if record["repo"] == REPO => {
                    observed[3] = record["last_synced_at"].is_null();
                }
                Some("telemetry.webhook_failed") => {
                    observed[4] = record["reason"] == "commit";
                }
                Some("telemetry.rest_sweep") if record["repo"] == "demo/other" => {
                    observed[5] = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("missing private diagnostics");
    drop((subscriber, stalled, server));

    let pending = WebhookDelivery {
        key: WebhookDeliveryKey {
            app_id: 7.try_into().unwrap(),
            delivery_id: Uuid::new_v4(),
        },
        received_at: Utc::now(),
        receipt: normalize_webhook("issues", body(REPO, 43).as_bytes())
            .unwrap()
            .unwrap(),
    };
    assert_eq!(
        store.insert_webhook(pending).await.unwrap(),
        WebhookInsert::Inserted
    );
    let (_paused, url, _logs) = start(database, Some(key.path()), &rest, true).await;
    assert_eq!(
        client
            .post(format!("{url}/v1/webhooks/github"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    projected(store, 43).await;
    mock.abort();
}

#[tokio::test]
async fn sqlite_webhook_binary() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("webhooks.db");
    let store = SqliteTelemetryStore::open(&db).unwrap();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_fixture AFTER INSERT ON github_webhook_deliveries
         WHEN NEW.delivery_id = '00000000-0000-0000-0000-000000000000'
         BEGIN SELECT RAISE(ROLLBACK, 'private storage detail'); END;",
        )
        .unwrap();
    exercise(db.to_str().unwrap(), &store).await;
}

#[tokio::test]
async fn postgres_webhook_binary() {
    let Some(env) = IsolatedPostgresSchema::setup().await else {
        return;
    };
    env.store.pool().execute(
        "ALTER TABLE github_webhook_deliveries ADD CHECK (delivery_id <> '00000000-0000-0000-0000-000000000000')"
    ).await.unwrap();
    exercise(postgres_url(&env).as_str(), &env.store).await;
    env.teardown().await;
}

fn postgres_url(env: &IsolatedPostgresSchema) -> reqwest::Url {
    let mut url = reqwest::Url::parse(&std::env::var(TEST_POSTGRES_URL_ENV).unwrap()).unwrap();
    url.query_pairs_mut()
        .append_pair("options", &format!("-csearch_path={}", env.schema_name));
    url
}

// Replay the runner's reserved-path handoff (#20 -> PR #100) on a fixed GitHub clock.
async fn handoff_history(
    database: &str,
    store: &dyn TelemetryStore,
    enabled: bool,
) -> IssueLifecycleSummary {
    use axum::{Json, Router, extract::Query, routing::get};
    use std::collections::BTreeMap;

    let created = dt("2025-01-01T10:00:00Z");
    let handoff = dt("2025-01-01T10:10:00Z");
    let merged = dt("2025-01-01T10:20:00Z");
    let closed = dt("2025-01-01T10:25:00Z");
    let mut claim = make_event(
        "claim",
        events::WORK_CLAIMED,
        REPO,
        "agent-adam",
        created,
        Some(20),
        None,
    );
    claim.fields.insert("tier".into(), json!(3));
    let mut gate = make_event(
        "gate",
        events::PR_HANDOFF_HUMAN_MERGE,
        REPO,
        "agent-adam",
        handoff,
        Some(20),
        None,
    );
    gate.pr_number = Some(100);
    store.ingest_events(&[claim, gate]).await.unwrap();
    let boundary = GitHubSweepCheckpoint {
        since: handoff - chrono::Duration::seconds(30),
        last_synced_at: Some(handoff),
    };
    store.checkpoint_github_sweep(REPO, boundary).await.unwrap();
    let pr = json!({"number":100,"state":"closed","created_at":created,"updated_at":merged,
        "merged":true,"merged_at":merged,"closed_at":merged,"merged_by":{"login":"maintainer-alice"},
        "merge_commit_sha":"a".repeat(40)});
    let issue = json!({"number":20,"state":"closed","created_at":created,"updated_at":closed,
        "closed_at":closed,"state_reason":"completed"});
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    if enabled {
        let key = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(key.path(), SECRET).unwrap();
        let (rest, outage) = unavailable_github().await;
        let (server, url, _logs) = start(database, Some(key.path()), &rest, false).await;
        let post = async |event: &str, id: u128, mut payload: Value| {
            payload["installation"] = json!({"id":11});
            payload["repository"] = json!({"id":22, "full_name":REPO});
            // Stream the oversized delivery so an early Content-Length rejection
            // cannot reset the connection while the client is still writing.
            signed(
                &client,
                &url,
                event,
                Uuid::from_u128(id),
                SECRET,
                payload.to_string(),
            )
            .header("Transfer-Encoding", "chunked")
            .send()
            .await
            .unwrap()
            .status()
        };
        let merge = json!({"action":"closed","pull_request":pr});
        assert_eq!(
            post("pull_request", 1, merge.clone()).await,
            StatusCode::ACCEPTED
        );
        drained(store).await;
        assert_eq!(post("pull_request", 1, merge).await, StatusCode::NO_CONTENT);
        // A late label must not undo the merge. The issue closure misses the fast path.
        let late = json!({"action":"labeled","label":{"name":"needs-human"},
            "issue":{"number":20,"updated_at":handoff}});
        assert_eq!(post("issues", 2, late).await, StatusCode::ACCEPTED);
        drained(store).await;
        let mut oversized = json!({"action":"closed","issue":issue});
        oversized["issue"]["body"] = json!("x".repeat(1024 * 1024));
        assert_eq!(
            post("issues", 3, oversized).await,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let partial = store.get_issue_lifecycle(REPO, 20).await.unwrap().unwrap();
        assert_eq!((partial.merged_at, partial.closed_at), (Some(merged), None));
        let rows = store
            .get_issue_events(REPO, &partial.issue_trace_id)
            .await
            .unwrap();
        assert_eq!(
            rows.iter()
                .filter(|r| r.record.event == events::PR_MERGED_RECONCILED)
                .count(),
            1
        );
        assert!(
            !rows
                .iter()
                .any(|r| r.record.event == events::ISSUE_COMPLETED_RECONCILED)
        );
        drop(server);
        outage.abort();
    }

    // After a gap longer than the default lookback, boot without any receiver settings.
    let snapshot = issue.clone();
    let (tx, mut sweeps) = tokio::sync::mpsc::unbounded_channel();
    let rest = Router::new()
        .route("/repos/demo/widget/issues", get(move |Query(query): Query<BTreeMap<String,String>>| {
            tx.send(dt(&query["since"])).unwrap();
            let list = json!([issue]);
            async move { Json(list) }
        }))
        .route("/repos/demo/widget/issues/20", get(move || async move { Json(snapshot) }))
        .route("/repos/demo/widget/issues/20/timeline", get(move || async move {
            Json(json!([{"id":41,"event":"labeled","label":{"name":"needs-human"},"created_at":handoff},
                {"id":42,"event":"closed","created_at":closed}]))
        }))
        .route("/repos/demo/widget/pulls/100", get(move || async move { Json(pr) }))
        .route("/repos/demo/widget/issues/100/timeline", get(move || async move {
            Json(json!([{"id":43,"event":"closed","created_at":merged}]))
        }));
    let (origin, mock) = github(rest).await;
    let (server, url, _logs) = start(database, None, &origin, false).await;
    assert_eq!(
        client
            .post(format!("{url}/v1/webhooks/github"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    timeout(Duration::from_secs(10), async {
        assert_eq!(sweeps.recv().await.unwrap(), boundary.since);
        let probe = GitHubSweepCheckpoint {
            since: created,
            last_synced_at: None,
        };
        while store
            .checkpoint_github_sweep(REPO, probe)
            .await
            .unwrap()
            .last_synced_at
            <= Some(handoff)
        {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("REST failed to backfill from the pre-outage sweep");
    drop(server);
    mock.abort();
    assert_eq!(
        store.pending_timeline_repairs(REPO).await.unwrap(),
        [].into()
    );
    let summary = store.get_issue_lifecycle(REPO, 20).await.unwrap().unwrap();
    assert_eq!(summary.first_claimed_at, Some(created));
    assert_eq!(summary.handoff_at, Some(handoff));
    assert_eq!(summary.merged_by.as_deref(), Some("maintainer-alice"));
    assert_eq!(
        (summary.merged_at, summary.closed_at),
        (Some(merged), Some(closed))
    );
    let rows = store
        .get_issue_events(REPO, &summary.issue_trace_id)
        .await
        .unwrap();
    let history = store.get_issue_github_timeline(REPO, 20).await.unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|e| e.event_type == "labeled")
            .map(|e| e.github_event_id.as_str())
            .collect::<Vec<_>>(),
        ["41"]
    );
    for event in [
        events::PR_MERGED_RECONCILED,
        events::ISSUE_COMPLETED_RECONCILED,
    ] {
        assert_eq!(rows.iter().filter(|r| r.record.event == event).count(), 1);
    }
    summary
}

#[tokio::test]
async fn sqlite_webhook_parity() {
    let dir = tempfile::tempdir().unwrap();
    let run = async |enabled| {
        let path = dir.path().join(format!("parity-{enabled}.db"));
        let store = SqliteTelemetryStore::open(&path).unwrap();
        handoff_history(path.to_str().unwrap(), &store, enabled).await
    };
    assert_eq!(run(false).await, run(true).await);
}

#[tokio::test]
async fn postgres_webhook_parity() {
    let Some(polling) = IsolatedPostgresSchema::setup().await else {
        return;
    };
    let expected = handoff_history(postgres_url(&polling).as_str(), &polling.store, false).await;
    polling.teardown().await;
    let assisted = IsolatedPostgresSchema::setup().await.unwrap();
    let actual = handoff_history(postgres_url(&assisted).as_str(), &assisted.store, true).await;
    assisted.teardown().await;
    assert_eq!(actual, expected);
}
