use super::*;
use fabrica_core::webhook::{WakeupKind, WakeupPort};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::{advance, timeout};

const ORIGIN: &str = "https://private.example:8443";
const REPO: &str = "acme/demo";
const READ: &str = "synthetic-read-only";
const POLL: Duration = Duration::from_secs(60);
const DISCOVERY: &str =
    "event: github.wakeup\ndata: {\"v\":1,\"repo\":\"acme/demo\",\"kind\":\"discovery\"}\n\n";
const HEARTBEAT: &str =
    "event: stream.heartbeat\ndata: {\"server_time\":\"2026-01-01T00:00:00Z\"}\n\n";
const RESYNC: &str =
    "event: stream.resync_required\ndata: {\"reason\":\"stream_lagged\",\"replay_window\":0}\n\n";

fn client() -> WakeupClient {
    WakeupClient::new(ORIGIN, READ.into(), REPO, POLL).unwrap()
}

#[test]
fn only_an_explicit_origin_and_read_bearer_can_build_the_request() {
    for origin in [
        "http://localhost",
        "https:///missing",
        "https://user:synthetic-read-only@private.example",
        "https://@private.example",
        "https://private.example/?token=synthetic-read-only",
        "https://private.example/#fragment",
        "https://private.example/v1/ingest",
        "https://private.example/path/..",
        "https://private.example\\other",
        "https:private.example?token=synthetic-read-only://other.example",
    ] {
        let err = WakeupClient::new(origin, READ.into(), REPO, POLL)
            .err()
            .unwrap();
        assert!(!format!("{err:?} {err}").contains(READ));
    }
    for invalid in ["", " ", "two tokens", "bad\r\nheader"] {
        assert!(WakeupClient::new(ORIGIN, invalid.into(), REPO, POLL).is_err());
    }
    assert!(WakeupClient::new(ORIGIN, READ.into(), "a/b&agent=x", POLL).is_err());
    assert!(WakeupClient::new(ORIGIN, READ.into(), REPO, Duration::ZERO).is_err());
    let request = client().request().build().unwrap();
    assert_eq!(request.method(), reqwest::Method::GET);
    assert_eq!(
        request.url().as_str(),
        "https://private.example:8443/v1/stream/events?topics=wakeups&repo=acme%2Fdemo"
    );
    assert_eq!(request.headers()[header::ACCEPT], "text/event-stream");
    let auth = &request.headers()[header::AUTHORIZATION];
    assert!(auth == "Bearer synthetic-read-only" && auth.is_sensitive());
    assert!(!format!("{request:?}").contains(READ));
    assert!(!request.headers().contains_key("last-event-id"));
}

#[test]
fn fragments_adjacent_frames_and_invalid_input_do_not_cross_frame_boundaries() {
    let mut decoder = Decoder::default();
    let ci = "event:github.wakeup\r\ndata: {\"v\":1,\"repo\":\"acme/demo\",\r\ndata:\"kind\":\"ci\",\"pr\":7,\"head_sha\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}\r\n\r\n";
    let input = [
        ": comment\n\nevent: unknown\ndata: {}\n\n".into(),
        DISCOVERY.replace("demo", "other"),
        DISCOVERY.replace(":1", ":2"),
        DISCOVERY.replace("discovery", "unknown"),
        format!("id: 15\n{DISCOVERY}"),
        format!(":{}\n{DISCOVERY}", "a".repeat(100_000)),
        "event: github.wakeup\ndata: {\n\n".into(),
        ci.into(),
        DISCOVERY.replace('\n', "\r"),
        DISCOVERY.into(),
    ]
    .concat();
    let mut frames = Vec::new();
    for byte in input.bytes() {
        if let Some(frame) = decoder.push(byte, REPO) {
            frames.push(frame);
        }
    }
    let [
        Frame::Wake(Wakeup::Hint(hint)),
        Frame::Wake(Wakeup::Hint(first)),
        Frame::Wake(Wakeup::Hint(second)),
    ] = frames.as_slice()
    else {
        panic!("unexpected frames {frames:?}");
    };
    assert_eq!(hint.kind, WakeupKind::Ci);
    assert_eq!(hint.pr.unwrap().get(), 7);
    assert_eq!(hint.head_sha, Some("a".repeat(40)));
    assert_eq!(first.kind, WakeupKind::Discovery);
    assert_eq!(first, second);
}

#[tokio::test(start_paused = true)]
async fn only_valid_frames_reset_the_45_second_deadline() {
    let mut stream = Stream::new();
    let (tx, mut rx) = broadcast::channel(1);
    let chunk = |s: &'static str| std::future::ready(Ok(Some(s.as_bytes())));
    stream
        .read_chunk(REPO, &tx, chunk(DISCOVERY))
        .await
        .unwrap();
    assert!(matches!(rx.recv().await, Ok(Wakeup::Hint(_))));
    advance(Duration::from_secs(44)).await;
    stream
        .read_chunk(REPO, &tx, chunk(HEARTBEAT))
        .await
        .unwrap();
    let heartbeat = Instant::now();
    advance(Duration::from_secs(44)).await;
    stream
        .read_chunk(
            REPO,
            &tx,
            chunk("event: stream.heartbeat\ndata: {}\n\nevent: github.wakeup\ndata: {"),
        )
        .await
        .unwrap();
    let result = stream
        .read_chunk::<&[u8]>(REPO, &tx, std::future::pending())
        .await;
    assert!(matches!(result, Err(WakeupFailure::Silent)));
    assert_eq!(heartbeat.elapsed(), Duration::from_secs(45));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn burst_lag_coalesces_to_one_refresh_without_replaying_the_tail() {
    let (tx, mut receiver) = notifications();
    let hint = GitHubWakeup::new(REPO.into(), WakeupKind::Discovery, None, None, None).unwrap();
    for _ in 0..4096 {
        tx.send(Wakeup::Hint(hint.clone())).unwrap();
    }
    assert_eq!(receiver.next().await, Some(Wakeup::Refresh));
    tx.send(Wakeup::Hint(hint)).unwrap();
    receiver.discard_pending();
    drop(tx);
    assert_eq!(receiver.next().await, None);
}

// Only the fixture swaps the validated origin for a loopback HTTP listener.
async fn fixture() -> (WakeupClient, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = client();
    client.url.set_scheme("http").unwrap();
    client
        .url
        .set_ip_host(listener.local_addr().unwrap().ip())
        .unwrap();
    client
        .url
        .set_port(Some(listener.local_addr().unwrap().port()))
        .unwrap();
    (client, listener)
}

async fn accept(listener: &TcpListener) -> TcpStream {
    let mut socket = BufReader::new(listener.accept().await.unwrap().0);
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        assert_ne!(socket.read_line(&mut request).await.unwrap(), 0);
    }
    assert!(
        request.starts_with("GET /v1/stream/events?topics=wakeups&repo=acme%2Fdemo HTTP/1.1\r\n")
    );
    assert_eq!(request.matches(READ).count(), 1);
    assert!(request.contains("authorization: Bearer synthetic-read-only\r\n"));
    assert!(!request.to_ascii_lowercase().contains("last-event-id"));
    socket.into_inner()
}

#[tokio::test]
async fn rejection_redirect_and_network_failure_back_off_without_leaking_or_waking() {
    for status in [400, 401, 403, 307, 0] {
        let (client, listener) = fixture().await;
        let (shutdown, stop) = watch::channel(false);
        let (warnings, mut errors) = mpsc::channel(1);
        let (mut rx, task) = client.start(stop, move |e| warnings.try_send(e).unwrap());
        let mut socket = accept(&listener).await;
        if status != 0 {
            let reply = format!(
                "HTTP/1.1 {status} Unavailable\r\nLocation: /other?token={READ}\r\nContent-Length: {}\r\n\r\n{READ}",
                READ.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
        drop(socket);
        let error = timeout(Duration::from_secs(2), errors.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!format!("{error} {error:?}").contains(READ));
        if status == 0 {
            assert!(matches!(error, WakeupFailure::Network));
        } else {
            assert!(matches!(error, WakeupFailure::Http(code) if code == status));
        }
        tokio::time::pause();
        advance(Duration::from_millis(900)).await;
        assert!(timeout(Duration::ZERO, listener.accept()).await.is_err());
        shutdown.send(true).unwrap();
        timeout(Duration::from_millis(10), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rx.next().await, None);
        tokio::time::resume();
    }
}

#[tokio::test]
async fn silence_refreshes_and_dropping_the_consumer_cancels_the_retry() {
    let (client, listener) = fixture().await;
    let (_shutdown, stop) = watch::channel(false);
    let (mut rx, task) = client.start(stop, |e| assert!(matches!(e, WakeupFailure::Silent)));
    let mut socket = accept(&listener).await;
    socket
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
        .await
        .unwrap();
    socket.write_all(DISCOVERY.as_bytes()).await.unwrap();
    assert!(matches!(rx.next().await, Some(Wakeup::Hint(_))));
    tokio::time::pause();
    advance(Duration::from_secs(44)).await;
    assert!(rx.0.try_recv().is_err());
    assert_eq!(
        timeout(Duration::from_millis(1010), rx.next())
            .await
            .unwrap(),
        Some(Wakeup::Refresh)
    );
    drop(rx);
    timeout(Duration::from_millis(10), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn resync_disconnect_and_reconnect_refresh_and_shutdown_interrupts_the_read() {
    const HEADERS: &[u8] =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n\r\n";
    let (client, listener) = fixture().await;
    let (shutdown, stop) = watch::channel(false);
    let (mut rx, task) = client.start(stop, |_| {});
    let mut socket = accept(&listener).await;
    socket.write_all(HEADERS).await.unwrap();
    socket.write_all(DISCOVERY.as_bytes()).await.unwrap();
    assert!(matches!(rx.next().await, Some(Wakeup::Hint(_))));
    socket.write_all(RESYNC.as_bytes()).await.unwrap();
    assert_eq!(rx.next().await, Some(Wakeup::Refresh));
    socket
        .write_all(b"id: 9\nevent: github.wakeup\n")
        .await
        .unwrap();
    drop(socket);
    assert_eq!(rx.next().await, Some(Wakeup::Refresh));
    tokio::time::pause();
    advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    let mut socket = timeout(Duration::from_secs(2), accept(&listener))
        .await
        .unwrap();
    socket.write_all(HEADERS).await.unwrap();
    assert_eq!(rx.next().await, Some(Wakeup::Refresh));
    shutdown.send(true).unwrap();
    timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
}
