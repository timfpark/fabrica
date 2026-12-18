use super::*;
use crate::http::{
    NoopRepoSyncStatusProvider, TelemetryAuthConfig, TelemetryServerConfig,
    build_router_with_warning_sink, build_telemetry_router,
};
use crate::test_support::InMemoryTelemetryStore;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, header::AUTHORIZATION};
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry_api::{BoxFuture, TelemetryStore, TelemetryStoreError};
use futures_util::{StreamExt, stream};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::timeout;
use tower::ServiceExt;

const SECRET: &str = "synthetic-app-key";
const ID: &str = "b171d12c-2123-425e-98b8-034456789abc";
const ISSUE: &str = r#"{"installation":{"id":11},"repository":{"id":22,"full_name":"demo/widget"},"action":"opened","issue":{"number":42,"body":"private text"}}"#;
const SIGNATURE: &str = "x-hub-signature-256";
const EVENT: &str = "x-github-event";
const DELIVERY: &str = "x-github-delivery";

fn request(event: &str, body: &str) -> Request {
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    Request::post("/v1/webhooks/github")
        .header("content-type", "application/json; charset=utf-8")
        .header(
            SIGNATURE,
            format!("sha256={}", hex::encode(mac.finalize().into_bytes())),
        )
        .header(EVENT, event)
        .header(DELIVERY, ID)
        .body(Body::from(body.to_owned()))
        .unwrap()
}

#[derive(Default)]
struct ControlledStore {
    inner: InMemoryTelemetryStore,
    calls: AtomicUsize,
    commit: Notify,
    reject: bool,
}

impl TelemetryStore for ControlledStore {
    fabrica_core::delegate_telemetry_store!(self => self.inner, except: [insert_webhook]);

    fn insert_webhook(
        &self,
        delivery: WebhookDelivery,
    ) -> BoxFuture<'_, Result<WebhookInsert, TelemetryStoreError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.reject {
                return Err(TelemetryStoreError::Query("private database detail".into()));
            }
            self.commit.notified().await;
            self.inner.insert_webhook(delivery).await
        })
    }
}

struct Fixture {
    router: Router,
    receiver: Arc<GitHubWebhookReceiver>,
    store: Arc<ControlledStore>,
    warnings: Arc<Mutex<Vec<serde_json::Value>>>,
}

impl Fixture {
    fn new(reject: bool) -> Self {
        let store = Arc::new(ControlledStore {
            reject,
            ..Default::default()
        });
        let receiver = Arc::new(
            GitHubWebhookReceiver::new(
                NonZeroU64::new(7).unwrap(),
                SecretString::new(SECRET),
                BTreeMap::from([
                    (
                        (11_u64.try_into().unwrap(), 22_u64.try_into().unwrap()),
                        "demo/widget".into(),
                    ),
                    (
                        (33_u64.try_into().unwrap(), 44_u64.try_into().unwrap()),
                        "demo/other".into(),
                    ),
                ]),
                Arc::default(),
            )
            .unwrap(),
        );
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let captured = warnings.clone();
        let router = build_router_with_warning_sink(
            store.clone(),
            Arc::new(NoopRepoSyncStatusProvider),
            SecretRedactor::new(),
            TelemetryServerConfig {
                github_webhook: Some(receiver.clone()),
                auth: TelemetryAuthConfig {
                    ingest_token: Some(SecretString::new("test-ingest")),
                    read_token: Some(SecretString::new("test-read")),
                    allow_insecure_no_auth: true,
                }
                .resolve("127.0.0.1:8080".parse().unwrap())
                .unwrap(),
                ..Default::default()
            },
            move |warning| captured.lock().unwrap().push(warning),
        );
        Self {
            router,
            receiver,
            store,
            warnings,
        }
    }

    async fn send(&self, req: Request, status: StatusCode) -> Bytes {
        let response = self.router.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), status);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        if status.is_success() {
            assert!(body.is_empty());
        } else {
            serde_json::from_slice::<ApiErrorResponse>(&body).unwrap();
        }
        body
    }

    async fn hints(&self) -> axum::body::BodyDataStream {
        let req = Request::get("/v1/stream/events?topics=wakeups&repo=demo%2Fwidget")
            .header(AUTHORIZATION, "Bearer test-read")
            .body(Body::empty())
            .unwrap();
        let response = self.router.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.into_body().into_data_stream()
    }

    async fn assert_quiet(&self, hints: &mut axum::body::BodyDataStream) {
        let wait = Duration::from_millis(10);
        assert!(
            timeout(wait, self.receiver.drainer.notified())
                .await
                .is_err()
        );
        assert!(timeout(wait, hints.next()).await.is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn opt_in_and_signature_are_required_even_with_bearer_or_insecure_mode() {
    let app = build_telemetry_router(
        Arc::new(InMemoryTelemetryStore::new()),
        Arc::new(NoopRepoSyncStatusProvider),
        SecretRedactor::new(),
        TelemetryServerConfig::default(),
    );
    let response = app.oneshot(request("issues", ISSUE)).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let f = Fixture::new(false);
    let mut hints = f.hints().await;
    let mut missing = request("issues", ISSUE);
    missing.headers_mut().remove(SIGNATURE);
    missing.headers_mut().insert(
        AUTHORIZATION,
        HeaderValue::from_static("Bearer test-ingest"),
    );
    let expected = f.send(missing, StatusCode::UNAUTHORIZED).await;
    let mut duplicate = request("issues", ISSUE);
    let value = duplicate.headers()[SIGNATURE].clone();
    duplicate.headers_mut().append(SIGNATURE, value);
    let mut malformed = request("issues", ISSUE);
    malformed
        .headers_mut()
        .insert(SIGNATURE, HeaderValue::from_static("sha256=invalid"));
    let mut changed = request("issues", ISSUE);
    *changed.body_mut() = Body::from(format!("{ISSUE}\n"));
    let mut invalid_json = request("issues", ISSUE);
    *invalid_json.body_mut() = Body::from("{");
    invalid_json.headers_mut().remove(EVENT);
    for req in [duplicate, malformed, changed, invalid_json] {
        assert_eq!(f.send(req, StatusCode::UNAUTHORIZED).await, expected);
    }
    f.send(
        Request::get("/v1/agents").body(Body::empty()).unwrap(),
        StatusCode::UNAUTHORIZED,
    )
    .await;
    f.send(
        Request::post("/v1/ingest/events")
            .body(Body::empty())
            .unwrap(),
        StatusCode::UNAUTHORIZED,
    )
    .await;
    assert_eq!(f.store.calls.load(Ordering::Relaxed), 0);
    assert_eq!(f.receiver.outcome_counts().rejected, 5);
    f.assert_quiet(&mut hints).await;
}

#[tokio::test(start_paused = true)]
async fn rejects_encoding_media_and_streamed_overflow_without_truncating() {
    let f = Fixture::new(false);
    let mut hints = f.hints().await;
    for (name, value) in [("content-type", "text/plain"), ("content-encoding", "gzip")] {
        let mut req = request("issues", ISSUE);
        req.headers_mut()
            .insert(name, HeaderValue::from_static(value));
        f.send(req, StatusCode::UNSUPPORTED_MEDIA_TYPE).await;
    }
    let limit = 1024 * 1024;
    let body = ISSUE.to_owned() + &" ".repeat(limit - ISSUE.len());
    let mut declared = request("issues", ISSUE);
    declared
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(limit + 1));
    f.send(declared, StatusCode::PAYLOAD_TOO_LARGE).await;
    let mut overflow = request("issues", &body);
    *overflow.body_mut() = Body::from_stream(stream::iter([
        Ok::<_, std::io::Error>(Bytes::from(body.clone())),
        Ok(Bytes::from_static(b" ")),
    ]));
    f.send(overflow, StatusCode::PAYLOAD_TOO_LARGE).await;
    assert_eq!(f.store.calls.load(Ordering::Relaxed), 0);
    f.assert_quiet(&mut hints).await;
    f.store.commit.notify_one();
    f.send(request("issues", &body), StatusCode::ACCEPTED).await;
}

#[tokio::test(start_paused = true)]
async fn signed_but_invalid_out_of_scope_and_ignored_inputs_do_no_work() {
    let f = Fixture::new(false);
    let mut hints = f.hints().await;
    for name in [EVENT, DELIVERY] {
        let mut missing = request("issues", ISSUE);
        missing.headers_mut().remove(name);
        f.send(missing, StatusCode::BAD_REQUEST).await;
        let mut duplicate = request("issues", ISSUE);
        let value = duplicate.headers()[name].clone();
        duplicate.headers_mut().append(name, value);
        f.send(duplicate, StatusCode::BAD_REQUEST).await;
    }
    let mut bad_id = request("issues", ISSUE);
    bad_id
        .headers_mut()
        .insert(DELIVERY, HeaderValue::from_static("invalid"));
    for req in [
        bad_id,
        request("pull_request", ISSUE),
        request("issues", "{"),
    ] {
        f.send(req, StatusCode::BAD_REQUEST).await;
    }
    for body in [
        ISSUE.replace("11", "33"),
        ISSUE.replace("22", "44"),
        ISSUE.replace("widget", "Widget"),
        ISSUE.replace("opened", "milestoned").replace("22", "44"),
    ] {
        f.send(request("issues", &body), StatusCode::FORBIDDEN)
            .await;
    }
    let ping = r#"{"hook_id":1,"zen":"hello","installation":{"id":11},"repository":{"id":22,"full_name":"demo/other"}}"#;
    f.send(request("ping", ping), StatusCode::FORBIDDEN).await;
    f.send(
        request("ping", r#"{"hook_id":1,"zen":"hello"}"#),
        StatusCode::NO_CONTENT,
    )
    .await;
    f.send(
        request("issues", &ISSUE.replace("opened", "milestoned")),
        StatusCode::NO_CONTENT,
    )
    .await;
    assert_eq!(f.receiver.outcome_counts().ignored, 2);
    assert_eq!(f.store.calls.load(Ordering::Relaxed), 0);
    f.assert_quiet(&mut hints).await;
}

#[tokio::test(start_paused = true)]
async fn concurrent_delivery_only_notifies_after_the_winning_commit() {
    let f = Fixture::new(false);
    let mut hints = f.hints().await;
    let post = || tokio::spawn(f.router.clone().oneshot(request("issues", ISSUE)));
    let mut first = post();
    let mut second = post();
    f.assert_quiet(&mut hints).await;
    assert_eq!(f.store.calls.load(Ordering::Relaxed), 2);
    assert!(!first.is_finished() && !second.is_finished());
    f.store.commit.notify_one();
    let (winner, other) = tokio::select! {
        result = &mut first => (result, second),
        result = &mut second => (result, first),
        () = tokio::time::sleep(Duration::from_secs(10)) => panic!("missed GitHub deadline"),
    };
    assert_eq!(winner.unwrap().unwrap().status(), StatusCode::ACCEPTED);
    let pending = f.store.pending_webhooks(Utc::now(), 10).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].delivery.key.app_id.get(), 7);
    assert_eq!(pending[0].delivery.key.delivery_id.to_string(), ID);
    timeout(Duration::from_secs(1), f.receiver.drainer.notified())
        .await
        .unwrap();
    let frame = timeout(Duration::from_secs(1), hints.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let frame = std::str::from_utf8(&frame).unwrap();
    assert!(frame.contains("github.wakeup") && frame.contains("\"issue\":42"));
    assert!(!frame.contains("private text"));
    f.store.commit.notify_one();
    assert_eq!(
        other.await.unwrap().unwrap().status(),
        StatusCode::NO_CONTENT
    );
    let counts = f.receiver.outcome_counts();
    assert_eq!((counts.accepted, counts.duplicate), (1, 1));
    f.assert_quiet(&mut hints).await;
}

#[tokio::test(start_paused = true)]
async fn overload_timeout_and_failed_commit_are_private_and_never_notify() {
    let f = Fixture::new(true);
    let mut hints = f.hints().await;
    let unavailable = f
        .send(request("issues", ISSUE), StatusCode::SERVICE_UNAVAILABLE)
        .await;
    assert!(
        !std::str::from_utf8(&unavailable)
            .unwrap()
            .contains("private")
    );
    f.assert_quiet(&mut hints).await;
    assert_eq!(f.warnings.lock().unwrap().len(), 1);
    assert!(!format!("{:?}", f.warnings.lock().unwrap()).contains("private"));

    let f = Fixture::new(false);
    let mut hints = f.hints().await;
    let permits = f
        .receiver
        .capacity
        .try_acquire_many(MAX_IN_FLIGHT.try_into().unwrap())
        .unwrap();
    f.send(request("issues", ISSUE), StatusCode::SERVICE_UNAVAILABLE)
        .await;
    assert_eq!(f.store.calls.load(Ordering::Relaxed), 0);
    drop(permits);
    timeout(
        Duration::from_secs(10),
        f.send(request("issues", ISSUE), StatusCode::SERVICE_UNAVAILABLE),
    )
    .await
    .unwrap();
    assert_eq!(f.store.calls.load(Ordering::Relaxed), 1);
    assert_eq!(f.warnings.lock().unwrap().len(), 2);
    assert_eq!(f.receiver.outcome_counts().failed, 2);
    f.assert_quiet(&mut hints).await;
}
