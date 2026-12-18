//! Private, live-only runner wakeups (ADR 0024).

use std::time::Duration;

use chrono::{DateTime, Utc};
use fabrica_core::backlog_lock::compute_equal_jitter_backoff_ms;
use fabrica_core::pool::validate_repo_slug;
use fabrica_core::secret::SecretString;
use fabrica_core::telemetry_api::BoxFuture;
use fabrica_core::webhook::{GitHubWakeup, SSE_EVENT_GITHUB_WAKEUP, Wakeup, WakeupPort};
use reqwest::{Client, Response, StatusCode, Url, header};
use serde::Deserialize;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout};

const SILENCE: Duration = Duration::from_secs(45);
const EVENT_STREAM: &str = "text/event-stream";
const MAX_FRAME_BYTES: usize = 8 * 1024;

/// Deliberately excludes request errors, response bodies, URLs and headers.
#[derive(Debug, thiserror::Error)]
pub enum WakeupFailure {
    #[error("wakeup subscription returned HTTP {0}")]
    Http(u16),
    #[error("wakeup subscription did not return an event stream")]
    NotStream,
    #[error("wakeup connection failed")]
    Network,
    #[error("wakeup stream disconnected")]
    Disconnected,
    #[error("wakeup stream silent for 45 seconds")]
    Silent,
}

pub struct WakeupReceiver(broadcast::Receiver<Wakeup>);

fn notifications() -> (broadcast::Sender<Wakeup>, WakeupReceiver) {
    let (tx, rx) = broadcast::channel(1);
    (tx, WakeupReceiver(rx))
}

impl WakeupPort for WakeupReceiver {
    fn discard_pending(&mut self) {
        self.0 = self.0.resubscribe();
    }

    fn next(&mut self) -> BoxFuture<'_, Option<Wakeup>> {
        Box::pin(async {
            match self.0.recv().await {
                Ok(wakeup) => Some(wakeup),
                Err(broadcast::error::RecvError::Closed) => None,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // A refresh supersedes the whole burst, including its buffered tail.
                    self.0 = self.0.resubscribe();
                    Some(Wakeup::Refresh)
                }
            }
        })
    }
}

/// A dedicated read subscription, independent of the telemetry exporter.
pub struct WakeupClient {
    http: Client,
    url: Url,
    read_token: SecretString,
    repo: String,
    max_backoff_ms: u64,
}

impl WakeupClient {
    /// Supply the origin and read credential directly from the operator, never the checkout.
    pub fn new(
        origin: &str,
        read_token: SecretString,
        repo: &str,
        discovery_interval: Duration,
    ) -> Result<Self, &'static str> {
        const INVALID_ORIGIN: &str = "expected a bare HTTPS wakeup origin";
        // Reject paths and userinfo before URL parsing can normalize them away.
        let (scheme, authority) = origin.split_once("://").ok_or(INVALID_ORIGIN)?;
        let authority = authority.strip_suffix('/').unwrap_or(authority);
        if !scheme.eq_ignore_ascii_case("https")
            || authority.is_empty()
            || authority.contains(['/', '\\', '@', '?', '#'])
            || origin.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(INVALID_ORIGIN);
        }
        let mut url = Url::parse(origin).map_err(|_| INVALID_ORIGIN)?;
        if !url.has_host() {
            return Err(INVALID_ORIGIN);
        }
        if read_token.is_empty() || !read_token.expose().bytes().all(|b| b.is_ascii_graphic()) {
            return Err("invalid wakeup read token");
        }
        validate_repo_slug(repo).map_err(|_| "invalid wakeup repository")?;
        if discovery_interval < Duration::from_secs(1) {
            return Err("wakeup discovery interval must be at least one second");
        }
        url.set_path("/v1/stream/events");
        url.query_pairs_mut()
            .append_pair("topics", "wakeups")
            .append_pair("repo", repo);
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| "failed to initialize wakeup client")?;
        Ok(Self {
            http,
            url,
            read_token,
            repo: repo.to_owned(),
            max_backoff_ms: u64::try_from(discovery_interval.as_millis()).unwrap_or(u64::MAX),
        })
    }

    fn request(&self) -> reqwest::RequestBuilder {
        self.http
            .get(self.url.clone())
            .header(header::ACCEPT, EVENT_STREAM)
            .bearer_auth(self.read_token.expose())
    }

    async fn open(&self) -> Result<Response, WakeupFailure> {
        let response = timeout(SILENCE, self.request().send())
            .await
            .map_err(|_| WakeupFailure::Silent)?
            .map_err(|_| WakeupFailure::Network)?;
        if response.status() != StatusCode::OK {
            return Err(WakeupFailure::Http(response.status().as_u16()));
        }
        let media_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next());
        if !media_type.is_some_and(|v| v.trim().eq_ignore_ascii_case(EVENT_STREAM)) {
            return Err(WakeupFailure::NotStream);
        }
        Ok(response)
    }

    /// Starts without waiting for a connection. Shutdown or dropping the receiver
    /// cancels the entire worker, including a pending handshake or retry sleep.
    pub fn start(
        self,
        mut shutdown: watch::Receiver<bool>,
        warn: impl Fn(WakeupFailure) + Send + 'static,
    ) -> (WakeupReceiver, JoinHandle<()>) {
        let (tx, receiver) = notifications();
        let worker = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|stop| *stop) => {}
                () = tx.closed() => {}
                () = self.run(&tx, warn) => {}
            }
        });
        (receiver, worker)
    }

    async fn run(&self, tx: &broadcast::Sender<Wakeup>, warn: impl Fn(WakeupFailure)) {
        let mut failures = 0_u32;
        loop {
            let error = match self.open().await {
                Ok(mut response) => {
                    if failures > 0 {
                        let _ = tx.send(Wakeup::Refresh);
                    }
                    let connected = Instant::now();
                    let mut stream = Stream::new();
                    let error = loop {
                        if let Err(error) =
                            stream.read_chunk(&self.repo, tx, response.chunk()).await
                        {
                            break error;
                        }
                    };
                    let _ = tx.send(Wakeup::Refresh);
                    // A server repeatedly accepting and closing must still back off.
                    if connected.elapsed() >= SILENCE {
                        failures = 0;
                    }
                    error
                }
                Err(error) => error,
            };
            failures = failures.saturating_add(1);
            warn(error);
            let delay = compute_equal_jitter_backoff_ms(
                failures,
                2_000,
                self.max_backoff_ms,
                rand::random(),
            );
            sleep(Duration::from_millis(delay)).await;
        }
    }
}

struct Stream {
    decoder: Decoder,
    deadline: Instant,
}

impl Stream {
    fn new() -> Self {
        Self {
            decoder: Decoder::default(),
            deadline: Instant::now() + SILENCE,
        }
    }

    async fn read_chunk<B: AsRef<[u8]>>(
        &mut self,
        repo: &str,
        tx: &broadcast::Sender<Wakeup>,
        next_chunk: impl Future<Output = Result<Option<B>, reqwest::Error>>,
    ) -> Result<(), WakeupFailure> {
        let chunk = tokio::select! {
            biased;
            () = sleep_until(self.deadline) => return Err(WakeupFailure::Silent),
            result = next_chunk => match result {
                Ok(Some(bytes)) => bytes,
                Ok(None) => return Err(WakeupFailure::Disconnected),
                Err(_) => return Err(WakeupFailure::Network),
            }
        };
        for bytes in chunk.as_ref().chunks(MAX_FRAME_BYTES) {
            for &byte in bytes {
                if let Some(frame) = self.decoder.push(byte, repo) {
                    self.deadline = Instant::now() + SILENCE;
                    if let Frame::Wake(wakeup) = frame {
                        let _ = tx.send(wakeup);
                    }
                }
            }
            tokio::task::consume_budget().await;
        }
        Ok(())
    }
}

#[derive(Debug)]
enum Frame {
    Heartbeat,
    Wake(Wakeup),
}

#[derive(Default)]
struct Decoder {
    frame: Vec<u8>,
    previous_cr: bool,
    in_line: bool,
    overflow: bool,
}

impl Decoder {
    fn push(&mut self, byte: u8, repo: &str) -> Option<Frame> {
        // Normalize CR, LF and CRLF, even across chunk boundaries. On overflow
        // discard through the blank line, never parsing a prefix or suffix.
        let after_cr = std::mem::replace(&mut self.previous_cr, byte == b'\r');
        if after_cr && byte == b'\n' {
            return None;
        }
        let newline = matches!(byte, b'\r' | b'\n');
        if newline && !self.in_line {
            let frame = if self.overflow {
                None
            } else {
                parse_frame(&self.frame, repo)
            };
            self.frame.clear();
            self.overflow = false;
            return frame;
        }
        self.in_line = !newline;
        if self.frame.len() < MAX_FRAME_BYTES {
            self.frame.push(if newline { b'\n' } else { byte });
        } else {
            self.overflow = true;
        }
        None
    }
}

fn parse_frame(bytes: &[u8], repo: &str) -> Option<Frame> {
    #[derive(Deserialize)]
    struct Heartbeat {
        #[serde(rename = "server_time")]
        _server_time: DateTime<Utc>,
    }
    #[derive(Deserialize)]
    struct Resync {
        reason: String,
    }

    let mut event = "";
    let mut data = String::new();
    for line in std::str::from_utf8(bytes).ok()?.lines() {
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => event = value,
            "data" => {
                data.push_str(value);
                data.push('\n');
            }
            "id" => return None, // Live-only topic; never accept replay frames.
            _ => {}
        }
    }
    match event {
        SSE_EVENT_GITHUB_WAKEUP => {
            let hint: GitHubWakeup = serde_json::from_str(&data).ok()?;
            (hint.repo == repo).then_some(Frame::Wake(Wakeup::Hint(hint)))
        }
        "stream.heartbeat" => {
            serde_json::from_str::<Heartbeat>(&data).ok()?;
            Some(Frame::Heartbeat)
        }
        "stream.resync_required" => {
            let resync: Resync = serde_json::from_str(&data).ok()?;
            (!resync.reason.is_empty()).then_some(Frame::Wake(Wakeup::Refresh))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
