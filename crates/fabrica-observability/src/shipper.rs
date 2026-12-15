use chrono::Utc;
use fabrica_core::config::{LogLevel, ObservabilityConfig};
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_core::telemetry::{
    CorrelationContext, LogRecord, MetricRecord, MetricsSinkPort, TelemetrySink, events,
    is_milestone_event, redact_log_record, redact_metric_record, truncate_error_for_heartbeat,
};
use fabrica_core::telemetry_api::{IngestEventsRequest, IngestMetricsRequest};
use serde::de::DeserializeOwned;
use serde_json::{Map, json};
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

/// Default maximum byte size per on-disk NDJSON spool file (4 MiB).
pub const DEFAULT_SPOOL_MAX_BYTES: usize = 4 * 1024 * 1024;

const MAX_SPOOL_SEGMENT_LEN: usize = 64;
const MIN_SPOOL_READ_CAP_BYTES: usize = 1024 * 1024;

static SPOOL_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, thiserror::Error)]
pub enum TelemetryShipperError {
    #[error("failed to initialize telemetry HTTP shipper: {0}")]
    Init(String),
}

/// Configuration for the non-blocking runner-to-API HTTP batch shipper (ADR 0007 Section 1).
#[derive(Debug, Clone)]
pub struct TelemetryShipperConfig {
    pub api_url: String,
    pub ingest_token: Option<SecretString>,
    pub batch_size: usize,
    pub flush_interval: Duration,
    pub buffer_capacity: usize,
    pub http_timeout: Duration,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub drop_warning_interval: Duration,
    /// Optional directory for bounded per-`(repo, agent)` on-shutdown NDJSON spool files.
    /// Defaults to `None` (in-memory only).
    pub spool_dir: Option<PathBuf>,
    /// Maximum byte size enforced per spool file (events and metrics independently).
    pub spool_max_bytes: usize,
}

impl TelemetryShipperConfig {
    pub fn from_observability(
        obs: &ObservabilityConfig,
        ingest_token: Option<SecretString>,
    ) -> Option<Self> {
        let api_url = obs.telemetry_api_url.as_ref()?.trim().trim_end_matches('/');
        if api_url.is_empty() {
            return None;
        }
        Some(Self {
            api_url: api_url.to_string(),
            ingest_token,
            batch_size: obs.telemetry_batch_size.max(1),
            flush_interval: Duration::from_millis(obs.telemetry_flush_interval_ms.max(1)),
            buffer_capacity: obs.telemetry_buffer_capacity.max(1),
            http_timeout: Duration::from_secs(5),
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: None,
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
        })
    }

    #[must_use]
    pub fn with_spool_dir(mut self, spool_dir: Option<PathBuf>) -> Self {
        self.spool_dir = spool_dir;
        self
    }
}

/// Computes a deterministic, filesystem-safe, collision-resistant spool filename stem for a
/// normalized `(repo, agent)` pair.
pub fn spool_file_stem(repo: &str, agent: &str) -> String {
    let norm_repo = repo.trim().to_ascii_lowercase();
    let norm_agent = agent.trim().trim_start_matches('@').to_ascii_lowercase();

    let sanitized_repo = sanitize_spool_segment(&norm_repo, "repo");
    let sanitized_agent = sanitize_spool_segment(&norm_agent, "agent");
    let hash = fnv1a_32_folded(&norm_repo, &norm_agent);

    format!("{sanitized_repo}--{sanitized_agent}-{hash:08x}")
}

fn sanitize_spool_segment(raw: &str, fallback: &str) -> String {
    let mut segment = String::new();
    let mut prev_dash = false;

    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            segment.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !segment.is_empty() {
            segment.push('-');
            prev_dash = true;
        }
    }

    let trimmed = segment.trim_matches('-');
    let bounded = if trimmed.len() > MAX_SPOOL_SEGMENT_LEN {
        trimmed[..MAX_SPOOL_SEGMENT_LEN].trim_matches('-')
    } else {
        trimmed
    };

    if bounded.is_empty() {
        fallback.to_string()
    } else {
        bounded.to_string()
    }
}

fn fnv1a_32_folded(norm_repo: &str, norm_agent: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in norm_repo
        .as_bytes()
        .iter()
        .chain(std::iter::once(&0u8))
        .chain(norm_agent.as_bytes().iter())
    {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[derive(Debug, Clone)]
struct SpoolPaths {
    events_path: PathBuf,
    metrics_path: PathBuf,
}

impl SpoolPaths {
    fn new(dir: &Path, repo: &str, agent: &str) -> Self {
        let stem = spool_file_stem(repo, agent);
        Self {
            events_path: dir.join(format!("{stem}.events.ndjson")),
            metrics_path: dir.join(format!("{stem}.metrics.ndjson")),
        }
    }
}

/// Bounded in-memory event ring buffer that drops the oldest non-milestone event first
/// on overflow per ADR 0007 Section 1.
#[derive(Debug)]
pub struct BoundedEventBuffer {
    capacity: usize,
    items: VecDeque<LogRecord>,
    dropped_total: u64,
    dropped_since_warn: u64,
}

impl BoundedEventBuffer {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            items: VecDeque::with_capacity(cap.min(256)),
            dropped_total: 0,
            dropped_since_warn: 0,
        }
    }

    /// Pushes a record to the back of the buffer. Returns `true` if an entry was dropped/evicted.
    pub fn push(&mut self, record: LogRecord) -> bool {
        let evicted = if self.items.len() >= self.capacity {
            if let Some(pos) = self
                .items
                .iter()
                .position(|r| !is_milestone_event(&r.event))
            {
                self.items.remove(pos);
            } else if !is_milestone_event(&record.event) {
                self.dropped_total = self.dropped_total.saturating_add(1);
                self.dropped_since_warn = self.dropped_since_warn.saturating_add(1);
                return true;
            } else {
                self.items.pop_front();
            }
            self.dropped_total = self.dropped_total.saturating_add(1);
            self.dropped_since_warn = self.dropped_since_warn.saturating_add(1);
            true
        } else {
            false
        };
        self.items.push_back(record);
        evicted
    }

    /// Re-queues a failed batch at the front while enforcing capacity and milestone preservation.
    pub fn requeue_front(&mut self, mut batch: Vec<LogRecord>) -> u64 {
        let mut evicted_count = 0u64;
        while let Some(record) = batch.pop() {
            if self.items.len() >= self.capacity {
                // Evict oldest non-milestone from the buffer if possible; otherwise drop the
                // incoming non-milestone item or oldest item.
                if let Some(pos) = self
                    .items
                    .iter()
                    .position(|r| !is_milestone_event(&r.event))
                {
                    self.items.remove(pos);
                } else if !is_milestone_event(&record.event) {
                    self.dropped_total = self.dropped_total.saturating_add(1);
                    self.dropped_since_warn = self.dropped_since_warn.saturating_add(1);
                    evicted_count = evicted_count.saturating_add(1);
                    continue;
                } else {
                    self.items.pop_front();
                }
                self.dropped_total = self.dropped_total.saturating_add(1);
                self.dropped_since_warn = self.dropped_since_warn.saturating_add(1);
                evicted_count = evicted_count.saturating_add(1);
            }
            self.items.push_front(record);
        }
        evicted_count
    }

    pub fn drain_batch(&mut self, max_batch: usize) -> Vec<LogRecord> {
        let count = self.items.len().min(max_batch.max(1));
        self.items.drain(..count).collect()
    }

    pub fn drain_all(&mut self) -> Vec<LogRecord> {
        self.items.drain(..).collect()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub const fn dropped_total(&self) -> u64 {
        self.dropped_total
    }

    pub fn take_dropped_since_warn(&mut self) -> u64 {
        std::mem::take(&mut self.dropped_since_warn)
    }
}

/// Bounded in-memory metric ring buffer dropping oldest entries on overflow.
#[derive(Debug)]
pub struct BoundedMetricBuffer {
    capacity: usize,
    items: VecDeque<MetricRecord>,
    dropped_total: u64,
    dropped_since_warn: u64,
}

impl BoundedMetricBuffer {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            items: VecDeque::with_capacity(cap.min(256)),
            dropped_total: 0,
            dropped_since_warn: 0,
        }
    }

    pub fn push(&mut self, metric: MetricRecord) -> bool {
        let evicted = if self.items.len() >= self.capacity {
            self.items.pop_front();
            self.dropped_total = self.dropped_total.saturating_add(1);
            self.dropped_since_warn = self.dropped_since_warn.saturating_add(1);
            true
        } else {
            false
        };
        self.items.push_back(metric);
        evicted
    }

    pub fn requeue_front(&mut self, mut batch: Vec<MetricRecord>) -> u64 {
        let mut evicted_count = 0u64;
        while let Some(metric) = batch.pop() {
            if self.items.len() >= self.capacity {
                self.items.pop_back();
                self.dropped_total = self.dropped_total.saturating_add(1);
                self.dropped_since_warn = self.dropped_since_warn.saturating_add(1);
                evicted_count = evicted_count.saturating_add(1);
            }
            self.items.push_front(metric);
        }
        evicted_count
    }

    pub fn drain_batch(&mut self, max_batch: usize) -> Vec<MetricRecord> {
        let count = self.items.len().min(max_batch.max(1));
        self.items.drain(..count).collect()
    }

    pub fn drain_all(&mut self) -> Vec<MetricRecord> {
        self.items.drain(..).collect()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn take_dropped_since_warn(&mut self) -> u64 {
        std::mem::take(&mut self.dropped_since_warn)
    }
}

struct ShipperBuffers {
    events: BoundedEventBuffer,
    metrics: BoundedMetricBuffer,
    events_spool_pending: bool,
    metrics_spool_pending: bool,
    spooled_events_remaining: usize,
    spooled_metrics_remaining: usize,
    last_drop_warn: Option<Instant>,
    last_reject_warn: Option<Instant>,
    rejected_events_since_warn: u64,
    rejected_metrics_since_warn: u64,
}

#[derive(Clone)]
struct ShipperWarnSink {
    redactor: Arc<RwLock<SecretRedactor>>,
    stderr_sink: Arc<dyn TelemetrySink>,
    warn_corr: CorrelationContext,
    drop_warning_interval: Duration,
}

impl ShipperWarnSink {
    fn redact_error_summary(&self, raw: &str) -> String {
        let truncated = truncate_error_for_heartbeat(raw);
        let guard = self
            .redactor
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.redact(&truncated)
    }

    fn emit_spool_warning(
        &self,
        reason: &str,
        endpoint: &str,
        dropped_events: u64,
        dropped_metrics: u64,
        corrupt_lines: Option<u64>,
        raw_error: Option<&str>,
    ) {
        let mut fields = Map::new();
        fields.insert("reason".to_string(), json!(reason));
        fields.insert("endpoint".to_string(), json!(endpoint));
        fields.insert("dropped_events".to_string(), json!(dropped_events));
        fields.insert("dropped_metrics".to_string(), json!(dropped_metrics));
        if let Some(corrupt) = corrupt_lines {
            fields.insert("corrupt_lines".to_string(), json!(corrupt));
        }
        if let Some(raw) = raw_error {
            let error_summary = self.redact_error_summary(raw);
            if !error_summary.is_empty() {
                fields.insert("error".to_string(), json!(error_summary));
            }
        }
        self.stderr_sink.emit(LogRecord::new(
            LogLevel::Warn,
            events::TELEMETRY_SHIP_DROPPED,
            &self.warn_corr,
            Utc::now(),
            fields,
        ));
    }

    fn record_permanent_client_error(
        &self,
        buffers: &Arc<Mutex<ShipperBuffers>>,
        endpoint: &str,
        batch_len: usize,
        status: u16,
        raw_error_body: &str,
    ) {
        let count = u64::try_from(batch_len).unwrap_or(u64::MAX);
        let maybe_counts = {
            let mut guard = buffers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if endpoint == "events" {
                guard.rejected_events_since_warn =
                    guard.rejected_events_since_warn.saturating_add(count);
            } else {
                guard.rejected_metrics_since_warn =
                    guard.rejected_metrics_since_warn.saturating_add(count);
            }
            let now = Instant::now();
            let allowed = guard
                .last_reject_warn
                .is_none_or(|prev| now.duration_since(prev) >= self.drop_warning_interval);
            if allowed {
                guard.last_reject_warn = Some(now);
                let ev = std::mem::take(&mut guard.rejected_events_since_warn);
                let met = std::mem::take(&mut guard.rejected_metrics_since_warn);
                Some((ev, met))
            } else {
                None
            }
        };

        if let Some((dropped_events, dropped_metrics)) = maybe_counts {
            let mut fields = Map::new();
            fields.insert("reason".to_string(), json!("permanent_client_error"));
            fields.insert("endpoint".to_string(), json!(endpoint));
            fields.insert("http_status".to_string(), json!(status));
            fields.insert("dropped_events".to_string(), json!(dropped_events));
            fields.insert("dropped_metrics".to_string(), json!(dropped_metrics));
            let error_summary = self.redact_error_summary(raw_error_body);
            if !error_summary.is_empty() {
                fields.insert("error".to_string(), json!(error_summary));
            }
            self.stderr_sink.emit(LogRecord::new(
                LogLevel::Warn,
                events::TELEMETRY_SHIP_DROPPED,
                &self.warn_corr,
                Utc::now(),
                fields,
            ));
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PostOutcome {
    Delivered,
    Retryable,
    PermanentClientError { status: u16, error_summary: String },
}

fn classify_http_status(status: reqwest::StatusCode) -> PostOutcome {
    if status.is_success() {
        return PostOutcome::Delivered;
    }
    if status.is_client_error()
        && !matches!(
            status,
            reqwest::StatusCode::UNAUTHORIZED
                | reqwest::StatusCode::FORBIDDEN
                | reqwest::StatusCode::REQUEST_TIMEOUT
                | reqwest::StatusCode::TOO_MANY_REQUESTS
        )
    {
        return PostOutcome::PermanentClientError {
            status: status.as_u16(),
            error_summary: String::new(),
        };
    }
    PostOutcome::Retryable
}

/// Non-blocking, failure-isolated HTTP batch telemetry shipper.
/// Enqueues redacted `LogRecord` and `MetricRecord` items into bounded ring buffers
/// and posts JSON batches to `/v1/ingest/events` and `/v1/ingest/metrics` on a background task.
/// When `spool_dir` is configured, unsent redacted records remaining at `shutdown_and_flush()`
/// are persisted to bounded per-`(repo, agent)` NDJSON files and replayed on the next `start()`.
pub struct TelemetryShipper {
    buffers: Arc<Mutex<ShipperBuffers>>,
    redactor: Arc<RwLock<SecretRedactor>>,
    warn_sink: ShipperWarnSink,
    spool: Option<SpoolPaths>,
    spool_max_bytes: usize,
    batch_size: usize,
    drop_warning_interval: Duration,
    notify: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl TelemetryShipper {
    pub fn start(
        config: &TelemetryShipperConfig,
        redactor: Arc<RwLock<SecretRedactor>>,
        stderr_sink: Arc<dyn TelemetrySink>,
        warn_corr: CorrelationContext,
    ) -> Result<Arc<Self>, TelemetryShipperError> {
        let client = reqwest::Client::builder()
            .timeout(config.http_timeout)
            .user_agent(format!(
                "fabrica-observability/{}",
                env!("CARGO_PKG_VERSION")
            ))
            .build()
            .map_err(|e| TelemetryShipperError::Init(e.to_string()))?;

        let spool = config
            .spool_dir
            .as_deref()
            .map(|dir| SpoolPaths::new(dir, &warn_corr.repo, &warn_corr.agent));
        let warn_sink = ShipperWarnSink {
            redactor: redactor.clone(),
            stderr_sink,
            warn_corr,
            drop_warning_interval: config.drop_warning_interval,
        };
        let spool_max_bytes = config.spool_max_bytes;

        let mut events_buf = BoundedEventBuffer::new(config.buffer_capacity);
        let mut metrics_buf = BoundedMetricBuffer::new(config.buffer_capacity);
        let mut events_spool_pending = false;
        let mut metrics_spool_pending = false;

        if let Some(spool_paths) = &spool {
            let loaded_events = load_spool_file::<LogRecord, _>(
                &spool_paths.events_path,
                "events",
                spool_max_bytes,
                |rec| {
                    let guard = redactor
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    redact_log_record(&rec, &guard)
                },
                &warn_sink,
            );
            for rec in loaded_events.records {
                events_buf.push(rec);
            }
            if loaded_events.file_existed {
                if events_buf.is_empty() {
                    remove_spool_file_best_effort(&spool_paths.events_path, "events", &warn_sink);
                } else {
                    events_spool_pending = true;
                }
            }

            let loaded_metrics = load_spool_file::<MetricRecord, _>(
                &spool_paths.metrics_path,
                "metrics",
                spool_max_bytes,
                |rec| {
                    let guard = redactor
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    redact_metric_record(&rec, &guard)
                },
                &warn_sink,
            );
            for rec in loaded_metrics.records {
                metrics_buf.push(rec);
            }
            if loaded_metrics.file_existed {
                if metrics_buf.is_empty() {
                    remove_spool_file_best_effort(&spool_paths.metrics_path, "metrics", &warn_sink);
                } else {
                    metrics_spool_pending = true;
                }
            }
        }

        let spooled_events_remaining = if events_spool_pending {
            events_buf.len()
        } else {
            0
        };
        let spooled_metrics_remaining = if metrics_spool_pending {
            metrics_buf.len()
        } else {
            0
        };
        let has_initial_records = !events_buf.is_empty() || !metrics_buf.is_empty();

        let buffers = Arc::new(Mutex::new(ShipperBuffers {
            events: events_buf,
            metrics: metrics_buf,
            events_spool_pending,
            metrics_spool_pending,
            spooled_events_remaining,
            spooled_metrics_remaining,
            last_drop_warn: None,
            last_reject_warn: None,
            rejected_events_since_warn: 0,
            rejected_metrics_since_warn: 0,
        }));
        let notify = Arc::new(Notify::new());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let worker_buffers = buffers.clone();
        let worker_notify = notify.clone();
        let worker_config = config.clone();
        let worker_warn_sink = warn_sink.clone();
        let worker_spool = spool.clone();

        let handle = tokio::spawn(async move {
            run_shipper_loop(
                client,
                worker_config,
                worker_buffers,
                worker_warn_sink,
                worker_spool,
                worker_notify,
                shutdown_rx,
            )
            .await;
        });

        if has_initial_records {
            notify.notify_one();
        }

        Ok(Arc::new(Self {
            buffers,
            redactor,
            warn_sink,
            spool,
            spool_max_bytes,
            batch_size: config.batch_size.max(1),
            drop_warning_interval: config.drop_warning_interval,
            notify,
            shutdown_tx,
            worker: Mutex::new(Some(handle)),
        }))
    }

    /// Enqueues a log record after scrubbing all secrets through `SecretRedactor`.
    /// Never blocks on network I/O.
    pub fn enqueue_event(&self, record: &LogRecord) {
        let redacted = {
            let guard = self
                .redactor
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            redact_log_record(record, &guard)
        };

        let (should_notify, warn_payload) = {
            let mut guard = self
                .buffers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let evicted = guard.events.push(redacted);
            let should_notify = guard.events.len() >= self.batch_size;
            let warn_payload = if evicted {
                maybe_take_drop_warning(&mut guard, self.drop_warning_interval)
            } else {
                None
            };
            (should_notify, warn_payload)
        };

        if let Some((dropped_events, dropped_metrics)) = warn_payload {
            self.emit_drop_warning(dropped_events, dropped_metrics);
        }
        if should_notify {
            self.notify.notify_one();
        }
    }

    /// Enqueues a metric record after scrubbing all secrets through `SecretRedactor`.
    /// Never blocks on network I/O.
    pub fn enqueue_metric(&self, metric: &MetricRecord) {
        let redacted = {
            let guard = self
                .redactor
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            redact_metric_record(metric, &guard)
        };

        let (should_notify, warn_payload) = {
            let mut guard = self
                .buffers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let evicted = guard.metrics.push(redacted);
            let should_notify = guard.metrics.len() >= self.batch_size;
            let warn_payload = if evicted {
                maybe_take_drop_warning(&mut guard, self.drop_warning_interval)
            } else {
                None
            };
            (should_notify, warn_payload)
        };

        if let Some((dropped_events, dropped_metrics)) = warn_payload {
            self.emit_drop_warning(dropped_events, dropped_metrics);
        }
        if should_notify {
            self.notify.notify_one();
        }
    }

    /// Signals the background worker to perform a bounded best-effort final flush and stop.
    /// When `spool_dir` is configured, any unsent redacted events or metrics remaining after
    /// the final flush (including batches interrupted by `timeout`) are atomically persisted
    /// to bounded per-`(repo, agent)` NDJSON spool files.
    pub async fn shutdown_and_flush(&self, timeout: Duration) {
        let _ = self.shutdown_tx.send(true);
        self.notify.notify_one();
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let had_worker = handle.is_some();
        if let Some(mut h) = handle
            && tokio::time::timeout(timeout, &mut h).await.is_err()
        {
            h.abort();
            let _ = h.await;
        }

        if let Some(spool) = &self.spool {
            self.persist_spool_on_shutdown(spool, had_worker);
        }
    }

    fn persist_spool_on_shutdown(&self, spool: &SpoolPaths, had_worker: bool) {
        let (remaining_events, remaining_metrics, had_events_spool, had_metrics_spool) = {
            let mut guard = self
                .buffers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ev = guard.events.drain_all();
            let met = guard.metrics.drain_all();
            let had_ev = std::mem::take(&mut guard.events_spool_pending);
            let had_met = std::mem::take(&mut guard.metrics_spool_pending);
            guard.spooled_events_remaining = 0;
            guard.spooled_metrics_remaining = 0;
            (ev, met, had_ev, had_met)
        };

        if !had_worker
            && remaining_events.is_empty()
            && remaining_metrics.is_empty()
            && !had_events_spool
            && !had_metrics_spool
        {
            return;
        }

        persist_events_spool(
            &spool.events_path,
            &remaining_events,
            had_events_spool,
            self.spool_max_bytes,
            &self.warn_sink,
        );
        persist_metrics_spool(
            &spool.metrics_path,
            &remaining_metrics,
            had_metrics_spool,
            self.spool_max_bytes,
            &self.warn_sink,
        );
    }

    fn emit_drop_warning(&self, dropped_events: u64, dropped_metrics: u64) {
        let mut fields = Map::new();
        fields.insert("dropped_events".to_string(), json!(dropped_events));
        fields.insert("dropped_metrics".to_string(), json!(dropped_metrics));
        self.warn_sink.stderr_sink.emit(LogRecord::new(
            LogLevel::Warn,
            events::TELEMETRY_SHIP_DROPPED,
            &self.warn_sink.warn_corr,
            Utc::now(),
            fields,
        ));
    }
}

struct SpoolLoadResult<T> {
    records: Vec<T>,
    file_existed: bool,
}

fn load_spool_file<T, F>(
    path: &Path,
    endpoint: &str,
    max_bytes: usize,
    mut redact: F,
    warn_sink: &ShipperWarnSink,
) -> SpoolLoadResult<T>
where
    T: DeserializeOwned,
    F: FnMut(T) -> T,
{
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return SpoolLoadResult {
                records: Vec::new(),
                file_existed: false,
            };
        }
        Err(err) => {
            warn_sink.emit_spool_warning(
                "spool_read_error",
                endpoint,
                0,
                0,
                None,
                Some(&err.to_string()),
            );
            return SpoolLoadResult {
                records: Vec::new(),
                file_existed: false,
            };
        }
    };

    let read_cap = max_bytes.saturating_mul(2).max(MIN_SPOOL_READ_CAP_BYTES);
    let read_cap_u64 = u64::try_from(read_cap).unwrap_or(u64::MAX);
    let mut reader = BufReader::new(file.take(read_cap_u64));
    let mut raw_line = Vec::new();
    let mut records = Vec::new();
    let mut corrupt_lines = 0u64;

    loop {
        raw_line.clear();
        match reader.read_until(b'\n', &mut raw_line) {
            Ok(0) => break,
            Ok(_) => {
                let Ok(text) = std::str::from_utf8(&raw_line) else {
                    corrupt_lines = corrupt_lines.saturating_add(1);
                    continue;
                };
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<T>(trimmed) {
                    Ok(rec) => records.push(redact(rec)),
                    Err(_) => {
                        corrupt_lines = corrupt_lines.saturating_add(1);
                    }
                }
            }
            Err(err) => {
                warn_sink.emit_spool_warning(
                    "spool_read_error",
                    endpoint,
                    0,
                    0,
                    if corrupt_lines > 0 {
                        Some(corrupt_lines)
                    } else {
                        None
                    },
                    Some(&err.to_string()),
                );
                return SpoolLoadResult {
                    records,
                    file_existed: true,
                };
            }
        }
    }

    if corrupt_lines > 0 {
        warn_sink.emit_spool_warning(
            "spool_corrupt_lines",
            endpoint,
            0,
            0,
            Some(corrupt_lines),
            None,
        );
    }

    SpoolLoadResult {
        records,
        file_existed: true,
    }
}

fn persist_events_spool(
    path: &Path,
    records: &[LogRecord],
    had_pending_spool: bool,
    max_bytes: usize,
    warn_sink: &ShipperWarnSink,
) {
    if records.is_empty() {
        if had_pending_spool {
            remove_spool_file_best_effort(path, "events", warn_sink);
        }
        return;
    }

    let mut lines: Vec<(bool, String)> = Vec::with_capacity(records.len());
    let mut serialize_errors = 0u64;
    for rec in records {
        match serde_json::to_string(rec) {
            Ok(mut line) => {
                line.push('\n');
                lines.push((is_milestone_event(&rec.event), line));
            }
            Err(_) => {
                serialize_errors = serialize_errors.saturating_add(1);
            }
        }
    }

    let mut total_bytes: usize = lines.iter().map(|(_, s)| s.len()).sum();
    let mut dropped_for_cap = 0u64;
    while total_bytes > max_bytes && !lines.is_empty() {
        let evict_idx = lines.iter().position(|(is_ms, _)| !*is_ms).unwrap_or(0);
        let (_, removed) = lines.remove(evict_idx);
        total_bytes = total_bytes.saturating_sub(removed.len());
        dropped_for_cap = dropped_for_cap.saturating_add(1);
    }

    let total_dropped = dropped_for_cap.saturating_add(serialize_errors);
    if total_dropped > 0 {
        warn_sink.emit_spool_warning("spool_byte_cap", "events", total_dropped, 0, None, None);
    }

    if lines.is_empty() {
        if had_pending_spool {
            remove_spool_file_best_effort(path, "events", warn_sink);
        }
        return;
    }

    let payload_lines: Vec<&str> = lines.iter().map(|(_, s)| s.as_str()).collect();
    if let Err(err) = write_spool_file_atomic(path, &payload_lines) {
        let dropped = u64::try_from(payload_lines.len()).unwrap_or(u64::MAX);
        warn_sink.emit_spool_warning(
            "spool_write_error",
            "events",
            dropped,
            0,
            None,
            Some(&err.to_string()),
        );
    }
}

fn persist_metrics_spool(
    path: &Path,
    records: &[MetricRecord],
    had_pending_spool: bool,
    max_bytes: usize,
    warn_sink: &ShipperWarnSink,
) {
    if records.is_empty() {
        if had_pending_spool {
            remove_spool_file_best_effort(path, "metrics", warn_sink);
        }
        return;
    }

    let mut lines: Vec<String> = Vec::with_capacity(records.len());
    let mut serialize_errors = 0u64;
    for rec in records {
        match serde_json::to_string(rec) {
            Ok(mut line) => {
                line.push('\n');
                lines.push(line);
            }
            Err(_) => {
                serialize_errors = serialize_errors.saturating_add(1);
            }
        }
    }

    let mut total_bytes: usize = lines.iter().map(String::len).sum();
    let mut dropped_for_cap = 0u64;
    while total_bytes > max_bytes && !lines.is_empty() {
        let removed = lines.remove(0);
        total_bytes = total_bytes.saturating_sub(removed.len());
        dropped_for_cap = dropped_for_cap.saturating_add(1);
    }

    let total_dropped = dropped_for_cap.saturating_add(serialize_errors);
    if total_dropped > 0 {
        warn_sink.emit_spool_warning("spool_byte_cap", "metrics", 0, total_dropped, None, None);
    }

    if lines.is_empty() {
        if had_pending_spool {
            remove_spool_file_best_effort(path, "metrics", warn_sink);
        }
        return;
    }

    let payload_lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    if let Err(err) = write_spool_file_atomic(path, &payload_lines) {
        let dropped = u64::try_from(payload_lines.len()).unwrap_or(u64::MAX);
        warn_sink.emit_spool_warning(
            "spool_write_error",
            "metrics",
            0,
            dropped,
            None,
            Some(&err.to_string()),
        );
    }
}

fn write_spool_file_atomic(path: &Path, lines: &[&str]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "spool file path has no parent")
    })?;
    fs::create_dir_all(parent)?;

    let seq = SPOOL_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("spool.ndjson");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let file = opts.open(&tmp_path)?;
    let write_result = (|| -> io::Result<()> {
        let mut writer = BufWriter::new(file);
        for line in lines {
            writer.write_all(line.as_bytes())?;
        }
        writer.flush()?;
        let inner = writer
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?;
        inner.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn remove_spool_file_best_effort(path: &Path, endpoint: &str, warn_sink: &ShipperWarnSink) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            warn_sink.emit_spool_warning(
                "spool_remove_error",
                endpoint,
                0,
                0,
                None,
                Some(&err.to_string()),
            );
        }
    }
}

struct InFlightEventsGuard {
    buffers: Arc<Mutex<ShipperBuffers>>,
    payload: Option<IngestEventsRequest>,
}

impl InFlightEventsGuard {
    fn new(buffers: Arc<Mutex<ShipperBuffers>>, payload: IngestEventsRequest) -> Self {
        Self {
            buffers,
            payload: Some(payload),
        }
    }

    fn payload(&self) -> Option<&IngestEventsRequest> {
        self.payload.as_ref()
    }

    fn disarm(&mut self) {
        self.payload = None;
    }

    fn requeue_now(&mut self) {
        if let Some(payload) = self.payload.take() {
            let mut guard = self
                .buffers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.events.requeue_front(payload.events);
        }
    }
}

impl Drop for InFlightEventsGuard {
    fn drop(&mut self) {
        self.requeue_now();
    }
}

struct InFlightMetricsGuard {
    buffers: Arc<Mutex<ShipperBuffers>>,
    payload: Option<IngestMetricsRequest>,
}

impl InFlightMetricsGuard {
    fn new(buffers: Arc<Mutex<ShipperBuffers>>, payload: IngestMetricsRequest) -> Self {
        Self {
            buffers,
            payload: Some(payload),
        }
    }

    fn payload(&self) -> Option<&IngestMetricsRequest> {
        self.payload.as_ref()
    }

    fn disarm(&mut self) {
        self.payload = None;
    }

    fn requeue_now(&mut self) {
        if let Some(payload) = self.payload.take() {
            let mut guard = self
                .buffers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.metrics.requeue_front(payload.metrics);
        }
    }
}

impl Drop for InFlightMetricsGuard {
    fn drop(&mut self) {
        self.requeue_now();
    }
}

fn mark_spooled_events_consumed(
    buffers: &Arc<Mutex<ShipperBuffers>>,
    batch_len: usize,
    spool: Option<&SpoolPaths>,
    warn_sink: &ShipperWarnSink,
) {
    let should_clear = {
        let mut guard = buffers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.spooled_events_remaining = guard.spooled_events_remaining.saturating_sub(batch_len);
        if guard.events_spool_pending
            && (guard.spooled_events_remaining == 0 || guard.events.is_empty())
        {
            guard.events_spool_pending = false;
            guard.spooled_events_remaining = 0;
            true
        } else {
            false
        }
    };
    if should_clear && let Some(paths) = spool {
        remove_spool_file_best_effort(&paths.events_path, "events", warn_sink);
    }
}

fn mark_spooled_metrics_consumed(
    buffers: &Arc<Mutex<ShipperBuffers>>,
    batch_len: usize,
    spool: Option<&SpoolPaths>,
    warn_sink: &ShipperWarnSink,
) {
    let should_clear = {
        let mut guard = buffers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.spooled_metrics_remaining = guard.spooled_metrics_remaining.saturating_sub(batch_len);
        if guard.metrics_spool_pending
            && (guard.spooled_metrics_remaining == 0 || guard.metrics.is_empty())
        {
            guard.metrics_spool_pending = false;
            guard.spooled_metrics_remaining = 0;
            true
        } else {
            false
        }
    };
    if should_clear && let Some(paths) = spool {
        remove_spool_file_best_effort(&paths.metrics_path, "metrics", warn_sink);
    }
}

fn maybe_take_drop_warning(
    buffers: &mut ShipperBuffers,
    min_interval: Duration,
) -> Option<(u64, u64)> {
    let now = Instant::now();
    let allowed = buffers
        .last_drop_warn
        .is_none_or(|prev| now.duration_since(prev) >= min_interval);
    if !allowed {
        return None;
    }
    let ev = buffers.events.take_dropped_since_warn();
    let met = buffers.metrics.take_dropped_since_warn();
    if ev == 0 && met == 0 {
        return None;
    }
    buffers.last_drop_warn = Some(now);
    Some((ev, met))
}

async fn run_shipper_loop(
    client: reqwest::Client,
    config: TelemetryShipperConfig,
    buffers: Arc<Mutex<ShipperBuffers>>,
    warn_sink: ShipperWarnSink,
    spool: Option<SpoolPaths>,
    notify: Arc<Notify>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let events_url = format!("{}/v1/ingest/events", config.api_url.trim_end_matches('/'));
    let metrics_url = format!("{}/v1/ingest/metrics", config.api_url.trim_end_matches('/'));
    let mut backoff = config.initial_backoff;

    loop {
        tokio::select! {
            () = tokio::time::sleep(config.flush_interval) => {}
            () = notify.notified() => {}
            _ = shutdown_rx.changed() => {
                // Best-effort final flush on shutdown without sleeping on backoff.
                let _ = flush_once(
                    &client,
                    &config,
                    &events_url,
                    &metrics_url,
                    &buffers,
                    &warn_sink,
                    spool.as_ref(),
                )
                .await;
                return;
            }
        }

        if *shutdown_rx.borrow() {
            let _ = flush_once(
                &client,
                &config,
                &events_url,
                &metrics_url,
                &buffers,
                &warn_sink,
                spool.as_ref(),
            )
            .await;
            return;
        }

        let succeeded = flush_once(
            &client,
            &config,
            &events_url,
            &metrics_url,
            &buffers,
            &warn_sink,
            spool.as_ref(),
        )
        .await;
        if succeeded {
            backoff = config.initial_backoff;
        } else {
            let sleep_for = backoff.min(config.max_backoff);
            backoff = backoff.saturating_mul(2).min(config.max_backoff);
            tokio::select! {
                () = tokio::time::sleep(sleep_for) => {}
                _ = shutdown_rx.changed() => {
                    // Best-effort final flush on shutdown even when waking from backoff.
                    let _ = flush_once(
                        &client,
                        &config,
                        &events_url,
                        &metrics_url,
                        &buffers,
                        &warn_sink,
                        spool.as_ref(),
                    )
                    .await;
                    return;
                }
            }
        }
    }
}

async fn flush_once(
    client: &reqwest::Client,
    config: &TelemetryShipperConfig,
    events_url: &str,
    metrics_url: &str,
    buffers: &Arc<Mutex<ShipperBuffers>>,
    warn_sink: &ShipperWarnSink,
    spool: Option<&SpoolPaths>,
) -> bool {
    let mut all_ok = true;

    loop {
        let batch = {
            let mut guard = buffers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.events.is_empty() {
                break;
            }
            guard.events.drain_batch(config.batch_size)
        };

        let batch_len = batch.len();
        let mut in_flight =
            InFlightEventsGuard::new(buffers.clone(), IngestEventsRequest { events: batch });
        let outcome = if let Some(payload) = in_flight.payload() {
            post_json(client, events_url, config.ingest_token.as_ref(), payload).await
        } else {
            PostOutcome::Delivered
        };
        match outcome {
            PostOutcome::Delivered => {
                in_flight.disarm();
                mark_spooled_events_consumed(buffers, batch_len, spool, warn_sink);
            }
            PostOutcome::PermanentClientError {
                status,
                error_summary,
            } => {
                in_flight.disarm();
                warn_sink.record_permanent_client_error(
                    buffers,
                    "events",
                    batch_len,
                    status,
                    &error_summary,
                );
                mark_spooled_events_consumed(buffers, batch_len, spool, warn_sink);
            }
            PostOutcome::Retryable => {
                in_flight.requeue_now();
                all_ok = false;
                break;
            }
        }
    }

    if !all_ok {
        return false;
    }

    loop {
        let batch = {
            let mut guard = buffers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.metrics.is_empty() {
                break;
            }
            guard.metrics.drain_batch(config.batch_size)
        };

        let batch_len = batch.len();
        let mut in_flight =
            InFlightMetricsGuard::new(buffers.clone(), IngestMetricsRequest { metrics: batch });
        let outcome = if let Some(payload) = in_flight.payload() {
            post_json(client, metrics_url, config.ingest_token.as_ref(), payload).await
        } else {
            PostOutcome::Delivered
        };
        match outcome {
            PostOutcome::Delivered => {
                in_flight.disarm();
                mark_spooled_metrics_consumed(buffers, batch_len, spool, warn_sink);
            }
            PostOutcome::PermanentClientError {
                status,
                error_summary,
            } => {
                in_flight.disarm();
                warn_sink.record_permanent_client_error(
                    buffers,
                    "metrics",
                    batch_len,
                    status,
                    &error_summary,
                );
                mark_spooled_metrics_consumed(buffers, batch_len, spool, warn_sink);
            }
            PostOutcome::Retryable => {
                in_flight.requeue_now();
                all_ok = false;
                break;
            }
        }
    }

    all_ok
}

async fn post_json<T: serde::Serialize>(
    client: &reqwest::Client,
    url: &str,
    ingest_token: Option<&SecretString>,
    payload: &T,
) -> PostOutcome {
    let mut req = client
        .post(url)
        .header("Content-Type", "application/json")
        .json(payload);
    if let Some(token) = ingest_token
        && !token.is_empty()
    {
        req = req.header("Authorization", format!("Bearer {}", token.expose()));
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            match classify_http_status(status) {
                PostOutcome::PermanentClientError { status, .. } => {
                    let body = resp.text().await.unwrap_or_default();
                    PostOutcome::PermanentClientError {
                        status,
                        error_summary: body,
                    }
                }
                other => other,
            }
        }
        Err(_) => PostOutcome::Retryable,
    }
}

fn level_rank(level: LogLevel) -> u8 {
    match level {
        LogLevel::Debug => 0,
        LogLevel::Info => 1,
        LogLevel::Warn => 2,
        LogLevel::Error => 3,
    }
}

/// Fans out `LogRecord`s synchronously to the local `stderr` sink and asynchronously
/// to the optional [`TelemetryShipper`]. Always forwards `runner.heartbeat` to the shipper
/// even when `stderr` `min_level` is `info` (ADR 0007 Section 2).
pub struct FanoutTelemetrySink {
    local: Arc<dyn TelemetrySink>,
    shipper: Option<Arc<TelemetryShipper>>,
    min_level: LogLevel,
}

impl FanoutTelemetrySink {
    pub fn new(
        local: Arc<dyn TelemetrySink>,
        shipper: Option<Arc<TelemetryShipper>>,
        min_level: LogLevel,
    ) -> Self {
        Self {
            local,
            shipper,
            min_level,
        }
    }
}

impl TelemetrySink for FanoutTelemetrySink {
    fn emit(&self, record: LogRecord) {
        if let Some(shipper) = &self.shipper {
            let always_ship = record.event == events::RUNNER_HEARTBEAT;
            if always_ship || level_rank(record.level) >= level_rank(self.min_level) {
                shipper.enqueue_event(&record);
            }
        }
        self.local.emit(record);
    }
}

/// Fans out `MetricRecord`s to both the configured local metrics sink and the optional
/// [`TelemetryShipper`].
pub struct FanoutMetricsSink {
    local: Arc<dyn MetricsSinkPort>,
    shipper: Option<Arc<TelemetryShipper>>,
}

impl FanoutMetricsSink {
    pub fn new(local: Arc<dyn MetricsSinkPort>, shipper: Option<Arc<TelemetryShipper>>) -> Self {
        Self { local, shipper }
    }
}

impl MetricsSinkPort for FanoutMetricsSink {
    fn record(&self, metric: MetricRecord) {
        if let Some(shipper) = &self.shipper {
            shipper.enqueue_metric(&metric);
        }
        self.local.record(metric);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logger::StructuredLogger;
    use fabrica_core::config::LogFormat;
    use fabrica_core::telemetry::{METRIC_STAGE_DURATION_MS, NoopMetricsSinkPort};
    use std::collections::BTreeMap;
    use std::io::{self, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Clone, Default)]
    struct CaptureSink(Arc<Mutex<Vec<LogRecord>>>);

    impl TelemetrySink for CaptureSink {
        fn emit(&self, record: LogRecord) {
            self.0.lock().unwrap().push(record);
        }
    }

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn make_record(level: LogLevel, event: &str, detail: &str) -> LogRecord {
        let corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-1".to_string(),
            ..Default::default()
        };
        let mut fields = Map::new();
        fields.insert("detail".to_string(), json!(detail));
        LogRecord::new(level, event, &corr, Utc::now(), fields)
    }

    #[test]
    fn bounded_event_buffer_drops_oldest_non_milestone_first_on_overflow() {
        let mut buf = BoundedEventBuffer::new(3);
        assert!(!buf.push(make_record(LogLevel::Info, events::WORK_CLAIMED, "m1")));
        assert!(!buf.push(make_record(LogLevel::Info, events::PROMPT_RENDERED, "nm1")));
        assert!(!buf.push(make_record(LogLevel::Info, events::PR_OPENED, "m2")));

        // Overflow: must evict `PROMPT_RENDERED` (oldest non-milestone), preserving both milestones.
        assert!(buf.push(make_record(LogLevel::Info, events::ISSUE_COMPLETED, "m3")));
        assert_eq!(buf.dropped_total(), 1);
        assert_eq!(buf.len(), 3);

        let drained = buf.drain_batch(10);
        let names: Vec<&str> = drained.iter().map(|r| r.event.as_str()).collect();
        assert_eq!(
            names,
            vec![
                events::WORK_CLAIMED,
                events::PR_OPENED,
                events::ISSUE_COMPLETED
            ]
        );
    }

    #[tokio::test]
    async fn shipper_redacts_secrets_sends_bearer_header_and_ships_debug_heartbeats() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let received = Arc::new(Mutex::new(Vec::<String>::new()));
        let received_srv = received.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 16384];
                let n = socket.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                received_srv.lock().unwrap().push(req);
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"accepted\":1,\"duplicates\":0,\"rejected\":0}",
                    )
                    .await
                    .unwrap();
            }
        });

        let mut redactor = SecretRedactor::new();
        redactor.register(&SecretString::new("super-secret-ingest-tok"));
        redactor.register(&SecretString::new("leaked-payload-secret"));
        let shared_redactor = Arc::new(RwLock::new(redactor));

        let stderr_buf = SharedBuf::default();
        let local_logger = Arc::new(StructuredLogger::with_writer(
            LogFormat::Json,
            LogLevel::Info,
            shared_redactor.clone(),
            Box::new(stderr_buf.clone()),
        ));

        let cfg = TelemetryShipperConfig {
            api_url: format!("http://{addr}"),
            ingest_token: Some(SecretString::new("super-secret-ingest-tok")),
            batch_size: 10,
            flush_interval: Duration::from_millis(50),
            buffer_capacity: 100,
            http_timeout: Duration::from_secs(2),
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(100),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: None,
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
        };
        let shipper = TelemetryShipper::start(
            &cfg,
            shared_redactor,
            local_logger.clone(),
            CorrelationContext::default(),
        )
        .unwrap();

        let fanout_logs =
            FanoutTelemetrySink::new(local_logger, Some(shipper.clone()), LogLevel::Info);
        let fanout_metrics =
            FanoutMetricsSink::new(Arc::new(NoopMetricsSinkPort), Some(shipper.clone()));

        // Debug heartbeat must still be shipped even though stderr min_level is Info
        fanout_logs.emit(make_record(
            LogLevel::Debug,
            events::RUNNER_HEARTBEAT,
            "contains leaked-payload-secret and super-secret-ingest-tok",
        ));

        let mut labels = BTreeMap::new();
        labels.insert("repo".to_string(), "octo/demo".to_string());
        labels.insert("agent".to_string(), "octo-agent-alejandro[bot]".to_string());
        labels.insert("leak".to_string(), "leaked-payload-secret".to_string());
        fanout_metrics.record(MetricRecord::histogram(
            METRIC_STAGE_DURATION_MS,
            42.0,
            labels,
            Utc::now(),
        ));

        shipper.shutdown_and_flush(Duration::from_secs(2)).await;
        server.await.unwrap();

        // stderr should NOT contain the debug heartbeat
        let stderr_text = String::from_utf8(stderr_buf.0.lock().unwrap().clone()).unwrap();
        assert_eq!(stderr_text, "");

        let reqs = received.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let events_req = reqs
            .iter()
            .find(|r| r.starts_with("POST /v1/ingest/events "))
            .expect("events request");
        assert!(
            events_req.contains("authorization: Bearer super-secret-ingest-tok")
                || events_req.contains("Authorization: Bearer super-secret-ingest-tok")
        );
        let events_body = events_req.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(events_body.contains("\"runner.heartbeat\""));
        assert!(!events_body.contains("leaked-payload-secret"));
        assert!(!events_body.contains("super-secret-ingest-tok"));
        assert!(events_body.contains("[REDACTED]"));

        let metrics_req = reqs
            .iter()
            .find(|r| r.starts_with("POST /v1/ingest/metrics "))
            .expect("metrics request");
        let metrics_body = metrics_req.split("\r\n\r\n").nth(1).unwrap_or("");
        assert!(metrics_body.contains(METRIC_STAGE_DURATION_MS));
        assert!(!metrics_body.contains("leaked-payload-secret"));
    }

    #[tokio::test]
    async fn shipper_isolates_failures_emits_drop_warning_and_recovers_after_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = attempts.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let _ = socket.read(&mut buf).await;
                let n = attempts_srv.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Simulate transient 503 outage on first attempt
                    let _ = socket
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                        .await;
                } else {
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"accepted\":2,\"duplicates\":0,\"rejected\":0}",
                        )
                        .await;
                    break;
                }
            }
        });

        let stderr_capture = Arc::new(CaptureSink::default());
        let cfg = TelemetryShipperConfig {
            api_url: format!("http://{addr}"),
            ingest_token: None,
            batch_size: 2,
            flush_interval: Duration::from_millis(25),
            buffer_capacity: 2,
            http_timeout: Duration::from_secs(2),
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(50),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: None,
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
        };
        let shipper = TelemetryShipper::start(
            &cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            stderr_capture.clone(),
            CorrelationContext::default(),
        )
        .unwrap();

        // Push 3 items into capacity-2 buffer to trigger overflow + rate-limited warning
        shipper.enqueue_event(&make_record(LogLevel::Info, events::WORK_CLAIMED, "m1"));
        shipper.enqueue_event(&make_record(LogLevel::Info, events::PROMPT_RENDERED, "nm1"));
        shipper.enqueue_event(&make_record(LogLevel::Info, events::PR_OPENED, "m2"));

        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("server should receive retry and succeed")
            .unwrap();

        shipper.shutdown_and_flush(Duration::from_secs(1)).await;

        assert!(attempts.load(Ordering::SeqCst) >= 2);
        let warns = stderr_capture.0.lock().unwrap();
        assert!(
            warns
                .iter()
                .any(|r| r.event == events::TELEMETRY_SHIP_DROPPED),
            "expected telemetry.ship_dropped warning on overflow"
        );
    }

    #[tokio::test]
    async fn shipper_performs_final_flush_when_shutdown_arrives_during_backoff() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let first_attempt_done = Arc::new(tokio::sync::Notify::new());
        let first_attempt_done_srv = first_attempt_done.clone();
        let received_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let received_bodies_srv = received_bodies.clone();

        let server = tokio::spawn(async move {
            // 1. First attempt fails with 503 so the shipper enters backoff sleep.
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await;
            drop(socket);
            first_attempt_done_srv.notify_one();

            // 2. API recovers: accept the shutdown best-effort final flush.
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            received_bodies_srv.lock().unwrap().push(req);
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"accepted\":2,\"duplicates\":0,\"rejected\":0}",
                )
                .await;
        });

        let cfg = TelemetryShipperConfig {
            api_url: format!("http://{addr}"),
            ingest_token: None,
            batch_size: 10,
            flush_interval: Duration::from_millis(20),
            buffer_capacity: 16,
            http_timeout: Duration::from_secs(2),
            // Very long backoff so the only way the second request arrives within the test timeout
            // is via the shutdown final flush.
            initial_backoff: Duration::from_secs(30),
            max_backoff: Duration::from_secs(30),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: None,
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
        };
        let shipper = TelemetryShipper::start(
            &cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            Arc::new(CaptureSink::default()),
            CorrelationContext::default(),
        )
        .unwrap();

        shipper.enqueue_event(&make_record(LogLevel::Info, events::WORK_CLAIMED, "m1"));

        // Wait until the initial flush fails and the worker is about to enter/is in backoff.
        tokio::time::timeout(Duration::from_secs(2), first_attempt_done.notified())
            .await
            .expect("first flush attempt should occur");
        tokio::time::sleep(Duration::from_millis(25)).await;

        // Enqueue final runner.stopped and trigger shutdown while sleeping in backoff.
        shipper.enqueue_event(&make_record(
            LogLevel::Info,
            events::RUNNER_STOPPED,
            "shutdown",
        ));
        shipper.shutdown_and_flush(Duration::from_secs(2)).await;

        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("server should receive final flush during shutdown")
            .unwrap();

        let bodies = received_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert!(bodies[0].contains("\"work.claimed\""));
        assert!(bodies[0].contains("\"runner.stopped\""));
    }

    #[test]
    fn classify_http_status_separates_retryable_from_permanent_client_errors() {
        assert_eq!(
            classify_http_status(reqwest::StatusCode::OK),
            PostOutcome::Delivered
        );
        assert_eq!(
            classify_http_status(reqwest::StatusCode::ACCEPTED),
            PostOutcome::Delivered
        );

        for retryable in [
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::REQUEST_TIMEOUT,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            reqwest::StatusCode::BAD_GATEWAY,
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert_eq!(
                classify_http_status(retryable),
                PostOutcome::Retryable,
                "expected {retryable} to be retryable"
            );
        }

        for permanent in [
            reqwest::StatusCode::BAD_REQUEST,
            reqwest::StatusCode::PAYLOAD_TOO_LARGE,
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        ] {
            assert_eq!(
                classify_http_status(permanent),
                PostOutcome::PermanentClientError {
                    status: permanent.as_u16(),
                    error_summary: String::new(),
                },
                "expected {permanent} to be a permanent client error"
            );
        }
    }

    #[tokio::test]
    async fn shipper_drops_permanent_4xx_batches_and_continues_delivering_heartbeats() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let delivered_events = Arc::new(Mutex::new(Vec::<String>::new()));
        let delivered_events_srv = delivered_events.clone();
        let delivered_metrics = Arc::new(Mutex::new(Vec::<String>::new()));
        let delivered_metrics_srv = delivered_metrics.clone();

        let server = tokio::spawn(async move {
            // 1. First events batch -> 422 with secret in error body
            // 2. Second events batch (runner.heartbeat) -> 200
            // 3. First metrics batch -> 400
            // 4. Second metrics batch -> 200
            for _ in 0..4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 16384];
                let n = socket.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = req.split("\r\n\r\n").nth(1).unwrap_or("").to_string();

                if req.starts_with("POST /v1/ingest/events ") && body.contains("bad-event") {
                    let err_body =
                        "Failed to deserialize: duplicate field `head_sha` near secret-err-tok-999";
                    let resp = format!(
                        "HTTP/1.1 422 Unprocessable Entity\r\nConnection: close\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}",
                        err_body.len(),
                        err_body
                    );
                    socket.write_all(resp.as_bytes()).await.unwrap();
                } else if req.starts_with("POST /v1/ingest/events ") {
                    delivered_events_srv.lock().unwrap().push(body);
                    socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"accepted\":1,\"duplicates\":0,\"rejected\":0}",
                        )
                        .await
                        .unwrap();
                } else if req.starts_with("POST /v1/ingest/metrics ") && body.contains("bad-metric")
                {
                    let err_body = "invalid metric payload";
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}",
                        err_body.len(),
                        err_body
                    );
                    socket.write_all(resp.as_bytes()).await.unwrap();
                } else {
                    delivered_metrics_srv.lock().unwrap().push(body);
                    socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"accepted\":1,\"duplicates\":0,\"rejected\":0}",
                        )
                        .await
                        .unwrap();
                }
            }
        });

        let mut redactor = SecretRedactor::new();
        redactor.register(&SecretString::new("secret-err-tok-999"));
        let shared_redactor = Arc::new(RwLock::new(redactor));
        let stderr_capture = Arc::new(CaptureSink::default());

        let cfg = TelemetryShipperConfig {
            api_url: format!("http://{addr}"),
            ingest_token: None,
            batch_size: 1,
            flush_interval: Duration::from_millis(20),
            buffer_capacity: 16,
            http_timeout: Duration::from_secs(2),
            initial_backoff: Duration::from_secs(30),
            max_backoff: Duration::from_secs(30),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: None,
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
        };
        let shipper = TelemetryShipper::start(
            &cfg,
            shared_redactor,
            stderr_capture.clone(),
            CorrelationContext::default(),
        )
        .unwrap();

        shipper.enqueue_event(&make_record(
            LogLevel::Info,
            events::REVIEW_SUBMITTED,
            "bad-event",
        ));
        shipper.enqueue_event(&make_record(
            LogLevel::Debug,
            events::RUNNER_HEARTBEAT,
            "alive-heartbeat",
        ));

        let mut bad_labels = BTreeMap::new();
        bad_labels.insert("tag".to_string(), "bad-metric".to_string());
        shipper.enqueue_metric(&MetricRecord::counter(
            METRIC_STAGE_DURATION_MS,
            1.0,
            bad_labels,
            Utc::now(),
        ));
        let mut good_labels = BTreeMap::new();
        good_labels.insert("tag".to_string(), "good-metric".to_string());
        shipper.enqueue_metric(&MetricRecord::counter(
            METRIC_STAGE_DURATION_MS,
            2.0,
            good_labels,
            Utc::now(),
        ));

        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("shipper must not stall on 422/400 batches")
            .unwrap();
        shipper.shutdown_and_flush(Duration::from_secs(1)).await;

        let ev_bodies = delivered_events.lock().unwrap();
        assert_eq!(ev_bodies.len(), 1);
        assert!(ev_bodies[0].contains("\"runner.heartbeat\""));
        assert!(ev_bodies[0].contains("alive-heartbeat"));

        let met_bodies = delivered_metrics.lock().unwrap();
        assert_eq!(met_bodies.len(), 1);
        assert!(met_bodies[0].contains("good-metric"));

        let warns = stderr_capture.0.lock().unwrap();
        let drop_warn = warns
            .iter()
            .find(|r| {
                r.event == events::TELEMETRY_SHIP_DROPPED
                    && r.fields.get("reason") == Some(&json!("permanent_client_error"))
            })
            .expect("expected permanent_client_error warning");
        assert_eq!(drop_warn.fields.get("http_status"), Some(&json!(422)));
        assert_eq!(drop_warn.fields.get("endpoint"), Some(&json!("events")));
        let err_text = drop_warn
            .fields
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        assert!(!err_text.contains("secret-err-tok-999"));
        assert!(err_text.contains("[REDACTED]"));
        // Rate limiting: second rejection (400 on metrics) within 60s should not emit a second warning.
        assert_eq!(
            warns
                .iter()
                .filter(|r| r.event == events::TELEMETRY_SHIP_DROPPED)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn shipper_retries_transient_429_and_500_via_requeue_front() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = attempts.clone();
        let delivered = Arc::new(Mutex::new(Vec::<String>::new()));
        let delivered_srv = delivered.clone();

        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 16384];
                let n = socket.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = req.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                let attempt = attempts_srv.fetch_add(1, Ordering::SeqCst);
                match attempt {
                    0 => {
                        socket
                            .write_all(b"HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                            .await
                            .unwrap();
                    }
                    1 => {
                        socket
                            .write_all(
                                b"HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                            )
                            .await
                            .unwrap();
                    }
                    _ => {
                        delivered_srv.lock().unwrap().push(body);
                        socket
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"accepted\":1,\"duplicates\":0,\"rejected\":0}",
                            )
                            .await
                            .unwrap();
                        break;
                    }
                }
            }
        });

        let stderr_capture = Arc::new(CaptureSink::default());
        let cfg = TelemetryShipperConfig {
            api_url: format!("http://{addr}"),
            ingest_token: None,
            batch_size: 10,
            flush_interval: Duration::from_millis(20),
            buffer_capacity: 16,
            http_timeout: Duration::from_secs(2),
            initial_backoff: Duration::from_millis(15),
            max_backoff: Duration::from_millis(30),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: None,
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
        };
        let shipper = TelemetryShipper::start(
            &cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            stderr_capture.clone(),
            CorrelationContext::default(),
        )
        .unwrap();

        shipper.enqueue_event(&make_record(
            LogLevel::Info,
            events::WORK_CLAIMED,
            "must-retry",
        ));

        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("shipper should retry 429 and 500 and eventually succeed")
            .unwrap();
        shipper.shutdown_and_flush(Duration::from_secs(1)).await;

        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        let bodies = delivered.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert!(bodies[0].contains("must-retry"));
        assert!(stderr_capture.0.lock().unwrap().is_empty());
    }

    #[test]
    fn bounded_event_buffer_preserves_milestones_when_non_milestone_arrives_at_capacity() {
        let mut buf = BoundedEventBuffer::new(2);
        assert!(!buf.push(make_record(LogLevel::Info, events::WORK_CLAIMED, "m1")));
        assert!(!buf.push(make_record(LogLevel::Info, events::PR_OPENED, "m2")));

        // Incoming non-milestone must not evict either milestone.
        assert!(buf.push(make_record(LogLevel::Info, events::PROMPT_RENDERED, "nm1")));
        assert_eq!(buf.dropped_total(), 1);
        let drained = buf.drain_all();
        let names: Vec<&str> = drained.iter().map(|r| r.event.as_str()).collect();
        assert_eq!(names, vec![events::WORK_CLAIMED, events::PR_OPENED]);
    }

    #[test]
    fn spool_file_stem_sanitizes_segments_and_isolates_pairs() {
        let a = spool_file_stem("Octo/Demo", "@Octo-Agent-Alejandro[bot]");
        let b = spool_file_stem("octo/demo", "octo-agent-alejandro[bot]");
        assert_eq!(a, b);
        assert!(!a.contains('/'));
        assert!(!a.contains(".."));

        let c = spool_file_stem("octo/demo", "octo-agent-beatriz[bot]");
        assert_ne!(a, c);

        let traversal = spool_file_stem("../../etc/passwd", "../evil[bot]");
        assert!(!traversal.contains('/'));
        assert!(!traversal.contains(".."));
        assert!(!traversal.contains('\\'));
    }

    #[tokio::test]
    async fn spool_persists_redacted_events_and_metrics_on_outage_and_replays_on_restart() {
        let tmp = tempfile::tempdir().unwrap();

        // Bind then immediately drop a listener so the port refuses connections reliably.
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let mut redactor = SecretRedactor::new();
        redactor.register(&SecretString::new("spool-secret-token-xyz"));
        let shared_redactor = Arc::new(RwLock::new(redactor));
        let corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-outage-1".to_string(),
            ..Default::default()
        };

        let offline_cfg = TelemetryShipperConfig {
            api_url: format!("http://{dead_addr}"),
            ingest_token: None,
            batch_size: 10,
            flush_interval: Duration::from_secs(30),
            buffer_capacity: 16,
            http_timeout: Duration::from_millis(500),
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(50),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: Some(tmp.path().to_path_buf()),
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
        };

        let shipper1 = TelemetryShipper::start(
            &offline_cfg,
            shared_redactor.clone(),
            Arc::new(CaptureSink::default()),
            corr.clone(),
        )
        .unwrap();

        let ev_milestone = make_record(
            LogLevel::Info,
            events::PR_OPENED,
            "opened with spool-secret-token-xyz",
        );
        let ev_id = ev_milestone.event_id.clone();
        shipper1.enqueue_event(&ev_milestone);

        let mut labels = BTreeMap::new();
        labels.insert("repo".to_string(), "octo/demo".to_string());
        labels.insert("leak".to_string(), "spool-secret-token-xyz".to_string());
        let metric = MetricRecord::histogram(METRIC_STAGE_DURATION_MS, 123.0, labels, Utc::now());
        let metric_id = metric.event_id.clone();
        shipper1.enqueue_metric(&metric);

        shipper1.shutdown_and_flush(Duration::from_secs(2)).await;

        let paths = SpoolPaths::new(tmp.path(), &corr.repo, &corr.agent);
        assert!(
            paths.events_path.is_file(),
            "events spool file should exist"
        );
        assert!(
            paths.metrics_path.is_file(),
            "metrics spool file should exist"
        );

        // Verify secrets are redacted on disk.
        let events_disk = fs::read_to_string(&paths.events_path).unwrap();
        assert!(events_disk.contains(&ev_id));
        assert!(!events_disk.contains("spool-secret-token-xyz"));
        assert!(events_disk.contains("[REDACTED]"));

        let metrics_disk = fs::read_to_string(&paths.metrics_path).unwrap();
        assert!(metrics_disk.contains(&metric_id));
        assert!(!metrics_disk.contains("spool-secret-token-xyz"));
        assert!(metrics_disk.contains("[REDACTED]"));

        // Now bring up a live mock API and restart the shipper for the same (repo, agent).
        let live_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = live_listener.local_addr().unwrap();
        let replayed = Arc::new(Mutex::new(Vec::<String>::new()));
        let replayed_srv = replayed.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = live_listener.accept().await.unwrap();
                let mut buf = vec![0u8; 16384];
                let n = socket.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                replayed_srv.lock().unwrap().push(req);
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"accepted\":1,\"duplicates\":0,\"rejected\":0}",
                    )
                    .await
                    .unwrap();
            }
        });

        let online_cfg = TelemetryShipperConfig {
            api_url: format!("http://{live_addr}"),
            ..offline_cfg
        };
        let shipper2 = TelemetryShipper::start(
            &online_cfg,
            shared_redactor,
            Arc::new(CaptureSink::default()),
            corr,
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("restarted shipper should replay spooled events and metrics")
            .unwrap();

        // Wait briefly for post-delivery spool cleanup before even calling shutdown.
        let deadline = Instant::now() + Duration::from_secs(2);
        while (paths.events_path.exists() || paths.metrics_path.exists())
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            !paths.events_path.exists(),
            "events spool file should be removed once delivered"
        );
        assert!(
            !paths.metrics_path.exists(),
            "metrics spool file should be removed once delivered"
        );

        shipper2.shutdown_and_flush(Duration::from_secs(1)).await;

        let reqs = replayed.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let ev_req = reqs
            .iter()
            .find(|r| r.starts_with("POST /v1/ingest/events "))
            .expect("replayed events request");
        assert!(ev_req.contains(&ev_id));
        assert!(!ev_req.contains("spool-secret-token-xyz"));

        let met_req = reqs
            .iter()
            .find(|r| r.starts_with("POST /v1/ingest/metrics "))
            .expect("replayed metrics request");
        assert!(met_req.contains(&metric_id));
        assert!(!met_req.contains("spool-secret-token-xyz"));
    }

    #[tokio::test]
    async fn spool_handles_back_to_back_outages_with_bounded_milestone_retention() {
        let tmp = tempfile::tempdir().unwrap();
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let corr = CorrelationContext {
            agent: "octo-agent-beatriz[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-1".to_string(),
            ..Default::default()
        };

        // Measure one serialized event so we can test both entry capacity (3) and byte cap.
        let sample_len = serde_json::to_string(&make_record(
            LogLevel::Info,
            events::WORK_CLAIMED,
            "milestone-1",
        ))
        .unwrap()
        .len()
            + 1;
        // Allow at most 2 records by byte cap while buffer_capacity is 3.
        let byte_cap = sample_len * 2 + 40;

        let cfg = TelemetryShipperConfig {
            api_url: format!("http://{dead_addr}"),
            ingest_token: None,
            batch_size: 10,
            flush_interval: Duration::from_secs(30),
            buffer_capacity: 3,
            http_timeout: Duration::from_millis(500),
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(50),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: Some(tmp.path().to_path_buf()),
            spool_max_bytes: byte_cap,
        };

        // Outage 1: enqueue 1 milestone + 2 non-milestones; byte cap drops non-milestone first.
        let warns1 = Arc::new(CaptureSink::default());
        let shipper1 = TelemetryShipper::start(
            &cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            warns1.clone(),
            corr.clone(),
        )
        .unwrap();
        shipper1.enqueue_event(&make_record(
            LogLevel::Info,
            events::WORK_CLAIMED,
            "milestone-1",
        ));
        shipper1.enqueue_event(&make_record(
            LogLevel::Info,
            events::PROMPT_RENDERED,
            "non-ms-1",
        ));
        shipper1.enqueue_event(&make_record(
            LogLevel::Info,
            events::PROMPT_RENDERED,
            "non-ms-2",
        ));
        shipper1.shutdown_and_flush(Duration::from_secs(2)).await;

        let paths = SpoolPaths::new(tmp.path(), &corr.repo, &corr.agent);
        let first_bytes = fs::read(&paths.events_path).unwrap();
        assert!(
            first_bytes.len() <= byte_cap,
            "spool file ({}) must not exceed byte cap ({byte_cap})",
            first_bytes.len()
        );
        let first_text = String::from_utf8(first_bytes).unwrap();
        assert!(first_text.contains("milestone-1"));

        // Outage 2 (back-to-back restart while API is still down):
        // enqueue another milestone and non-milestones; both milestones must survive and file stays bounded.
        let warns2 = Arc::new(CaptureSink::default());
        let shipper2 = TelemetryShipper::start(
            &cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            warns2.clone(),
            corr.clone(),
        )
        .unwrap();
        shipper2.enqueue_event(&make_record(
            LogLevel::Info,
            events::PR_OPENED,
            "milestone-2",
        ));
        shipper2.enqueue_event(&make_record(
            LogLevel::Info,
            events::PROMPT_RENDERED,
            "non-ms-3",
        ));
        shipper2.enqueue_event(&make_record(
            LogLevel::Info,
            events::RUNNER_HEARTBEAT,
            "non-ms-4",
        ));
        shipper2.shutdown_and_flush(Duration::from_secs(2)).await;

        let second_bytes = fs::read(&paths.events_path).unwrap();
        assert!(
            second_bytes.len() <= byte_cap,
            "spool file after second outage ({}) must stay <= byte cap ({byte_cap})",
            second_bytes.len()
        );
        let lines: Vec<LogRecord> = String::from_utf8(second_bytes)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<LogRecord>(l).unwrap())
            .collect();
        let names: Vec<&str> = lines.iter().map(|r| r.event.as_str()).collect();
        assert_eq!(names, vec![events::WORK_CLAIMED, events::PR_OPENED]);
    }

    #[tokio::test]
    async fn spool_degrades_gracefully_on_corrupt_lines_and_unwritable_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let corr = CorrelationContext {
            agent: "octo-agent-carlos[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-corrupt".to_string(),
            ..Default::default()
        };

        // Seed a spool file containing invalid UTF-8, truncated JSON, and one valid milestone.
        let paths = SpoolPaths::new(tmp.path(), &corr.repo, &corr.agent);
        let valid = make_record(LogLevel::Info, events::ISSUE_COMPLETED, "valid-survivor");
        let valid_json = serde_json::to_string(&valid).unwrap();
        let mut raw = Vec::new();
        raw.extend_from_slice(b"\xff\xfe\xfd not utf8\n");
        raw.extend_from_slice(b"{\"truncated\": true\n");
        raw.extend_from_slice(valid_json.as_bytes());
        raw.push(b'\n');
        fs::write(&paths.events_path, &raw).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let delivered = Arc::new(Mutex::new(Vec::<String>::new()));
        let delivered_srv = delivered.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = socket.read(&mut buf).await.unwrap();
            delivered_srv
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[..n]).to_string());
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"accepted\":1,\"duplicates\":0,\"rejected\":0}",
                )
                .await
                .unwrap();
        });

        let stderr_capture = Arc::new(CaptureSink::default());
        let cfg = TelemetryShipperConfig {
            api_url: format!("http://{addr}"),
            ingest_token: None,
            batch_size: 10,
            flush_interval: Duration::from_secs(30),
            buffer_capacity: 16,
            http_timeout: Duration::from_secs(2),
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(50),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: Some(tmp.path().to_path_buf()),
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
        };
        let shipper = TelemetryShipper::start(
            &cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            stderr_capture.clone(),
            corr.clone(),
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("valid line from partially corrupt spool should still replay")
            .unwrap();
        shipper.shutdown_and_flush(Duration::from_secs(1)).await;

        {
            let reqs = delivered.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert!(reqs[0].contains("valid-survivor"));

            let warns = stderr_capture.0.lock().unwrap();
            let corrupt_warn = warns
                .iter()
                .find(|r| {
                    r.event == events::TELEMETRY_SHIP_DROPPED
                        && r.fields.get("reason") == Some(&json!("spool_corrupt_lines"))
                })
                .expect("expected single summary warning for corrupt spool lines");
            assert_eq!(corrupt_warn.fields.get("corrupt_lines"), Some(&json!(2)));
        }

        // Unwritable spool path: point spool_dir at an existing regular file so dir creation fails.
        let blocking_file = tmp.path().join("not-a-directory");
        fs::write(&blocking_file, b"file-blocks-dir").unwrap();

        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let unwritable_warns = Arc::new(CaptureSink::default());
        let unwritable_cfg = TelemetryShipperConfig {
            api_url: format!("http://{dead_addr}"),
            spool_dir: Some(blocking_file),
            ..cfg
        };
        let shipper_unwritable = TelemetryShipper::start(
            &unwritable_cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            unwritable_warns.clone(),
            corr,
        )
        .expect("unwritable spool_dir must not fail TelemetryShipper::start");
        shipper_unwritable.enqueue_event(&make_record(
            LogLevel::Info,
            events::WORK_CLAIMED,
            "cannot-persist",
        ));
        shipper_unwritable
            .shutdown_and_flush(Duration::from_secs(2))
            .await;

        let io_warns = unwritable_warns.0.lock().unwrap();
        assert!(
            io_warns.iter().any(|r| {
                r.event == events::TELEMETRY_SHIP_DROPPED
                    && r.fields.get("reason") == Some(&json!("spool_write_error"))
            }),
            "expected spool_write_error warning on unwritable spool_dir"
        );
    }

    #[tokio::test]
    async fn spool_preserves_in_flight_batch_when_shutdown_flush_times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let hanging_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hanging_addr = hanging_listener.local_addr().unwrap();

        let accepted = Arc::new(tokio::sync::Notify::new());
        let accepted_srv = accepted.clone();
        let server = tokio::spawn(async move {
            // Accept connection and intentionally hang without writing a response.
            let (_socket, _) = hanging_listener.accept().await.unwrap();
            accepted_srv.notify_one();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let corr = CorrelationContext {
            agent: "octo-agent-diego[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-timeout".to_string(),
            ..Default::default()
        };
        let cfg = TelemetryShipperConfig {
            api_url: format!("http://{hanging_addr}"),
            ingest_token: None,
            batch_size: 10,
            flush_interval: Duration::from_millis(20),
            buffer_capacity: 16,
            http_timeout: Duration::from_secs(10),
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(50),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: Some(tmp.path().to_path_buf()),
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
        };
        let shipper = TelemetryShipper::start(
            &cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            Arc::new(CaptureSink::default()),
            corr.clone(),
        )
        .unwrap();

        let rec = make_record(LogLevel::Info, events::PR_OPENED, "in-flight-record");
        let rec_id = rec.event_id.clone();
        shipper.enqueue_event(&rec);

        tokio::time::timeout(Duration::from_secs(2), accepted.notified())
            .await
            .expect("hanging server should accept the in-flight request");

        // Trigger shutdown with a short timeout while the HTTP request is still in-flight.
        shipper.shutdown_and_flush(Duration::from_millis(50)).await;
        server.abort();

        let paths = SpoolPaths::new(tmp.path(), &corr.repo, &corr.agent);
        let disk = fs::read_to_string(&paths.events_path)
            .expect("in-flight batch must be restored and persisted to spool on timeout");
        assert!(disk.contains(&rec_id));
        assert!(disk.contains("in-flight-record"));
    }
}
