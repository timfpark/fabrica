use chrono::Utc;
use fabrica_core::config::{LogLevel, ObservabilityConfig};
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_core::telemetry::{
    CorrelationContext, LogRecord, MetricRecord, MetricsSinkPort, TelemetrySink, events,
    is_milestone_event, redact_log_record, redact_metric_record, truncate_error_for_heartbeat,
};
use fabrica_core::telemetry_api::{IngestEventsRequest, IngestMetricsRequest, IngestResponse};
use serde::de::DeserializeOwned;
use serde_json::{Map, json};
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

/// Default maximum byte size per on-disk NDJSON spool file (4 MiB).
pub const DEFAULT_SPOOL_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Default maximum duration allowed for bounded spool filesystem I/O operations.
pub const DEFAULT_SPOOL_IO_TIMEOUT: Duration = Duration::from_secs(2);

const MAX_SPOOL_SEGMENT_LEN: usize = 64;
const MIN_SPOOL_READ_CAP_BYTES: usize = 1024 * 1024;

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
    /// Maximum duration allowed for bounded spool filesystem I/O (startup load, cleanup,
    /// and shutdown persistence) before degrading gracefully.
    pub spool_io_timeout: Duration,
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
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
        })
    }

    #[must_use]
    pub fn with_spool_dir(mut self, spool_dir: Option<PathBuf>) -> Self {
        self.spool_dir = spool_dir;
        self
    }

    #[must_use]
    pub fn with_spool_io_timeout(mut self, spool_io_timeout: Duration) -> Self {
        self.spool_io_timeout = spool_io_timeout;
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

#[derive(Debug, Clone, Copy)]
struct EventPushOutcome {
    evicted: bool,
    evicted_index: Option<usize>,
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
        self.push_inner(record).evicted
    }

    fn push_inner(&mut self, record: LogRecord) -> EventPushOutcome {
        if self.items.len() >= self.capacity {
            let evicted_index = if let Some(pos) = self
                .items
                .iter()
                .position(|r| !is_milestone_event(&r.event))
            {
                self.items.remove(pos);
                Some(pos)
            } else if !is_milestone_event(&record.event) {
                self.dropped_total = self.dropped_total.saturating_add(1);
                self.dropped_since_warn = self.dropped_since_warn.saturating_add(1);
                return EventPushOutcome {
                    evicted: true,
                    evicted_index: None,
                };
            } else {
                self.items.pop_front();
                Some(0)
            };
            self.dropped_total = self.dropped_total.saturating_add(1);
            self.dropped_since_warn = self.dropped_since_warn.saturating_add(1);
            self.items.push_back(record);
            EventPushOutcome {
                evicted: true,
                evicted_index,
            }
        } else {
            self.items.push_back(record);
            EventPushOutcome {
                evicted: false,
                evicted_index: None,
            }
        }
    }

    /// Merges older `spooled` records chronologically ahead of any live records already
    /// buffered, applying the normal bounded `push` overflow policy (preserving milestone
    /// priority and evicting oldest non-milestones first).
    ///
    /// Returns `(surviving_spooled, evicted_any)` where `surviving_spooled` is the exact
    /// count of spooled records retained as a contiguous prefix of the buffer.
    pub fn merge_spooled_front(&mut self, spooled: Vec<LogRecord>) -> (usize, bool) {
        if spooled.is_empty() {
            return (0, false);
        }
        let live: Vec<LogRecord> = self.items.drain(..).collect();
        let mut evicted_any = false;
        for record in spooled {
            if self.push_inner(record).evicted {
                evicted_any = true;
            }
        }
        let mut surviving_spooled = self.items.len();
        for record in live {
            let outcome = self.push_inner(record);
            if outcome.evicted {
                evicted_any = true;
            }
            if let Some(idx) = outcome.evicted_index
                && idx < surviving_spooled
            {
                surviving_spooled = surviving_spooled.saturating_sub(1);
            }
        }
        (surviving_spooled, evicted_any)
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

    /// Merges older `spooled` metrics chronologically ahead of any live metrics already
    /// buffered, applying the normal bounded `push` (oldest-first eviction) policy.
    ///
    /// Returns `(surviving_spooled, evicted_any)` where `surviving_spooled` is the exact
    /// count of spooled metrics retained as a contiguous prefix of the buffer.
    pub fn merge_spooled_front(&mut self, spooled: Vec<MetricRecord>) -> (usize, bool) {
        if spooled.is_empty() {
            return (0, false);
        }
        let live: Vec<MetricRecord> = self.items.drain(..).collect();
        let mut evicted_any = false;
        for metric in spooled {
            if self.push(metric) {
                evicted_any = true;
            }
        }
        let mut surviving_spooled = self.items.len();
        for metric in live {
            if self.push(metric) {
                evicted_any = true;
                surviving_spooled = surviving_spooled.saturating_sub(1);
            }
        }
        (surviving_spooled, evicted_any)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpoolLoadStatus {
    /// Spool loading has not completed yet (still running or aborted before completion).
    Pending,
    /// No spool file existed on disk at startup (or an empty/consumed file was already removed).
    NotPresent,
    /// Spool file existed and was read completely to EOF.
    LoadedComplete,
    /// Spool file could not be safely read completely (I/O error, timeout, or non-regular file);
    /// the original file on disk must be preserved rather than deleted or overwritten.
    PreservedIncomplete,
}

#[derive(Default)]
struct PartialRejections {
    last_warn: Option<Instant>,
    since_warn: usize,
}

struct ShipperBuffers {
    events: BoundedEventBuffer,
    metrics: BoundedMetricBuffer,
    events_spool_status: SpoolLoadStatus,
    metrics_spool_status: SpoolLoadStatus,
    active_events_spool_path: Option<PathBuf>,
    active_metrics_spool_path: Option<PathBuf>,
    spooled_events_remaining: usize,
    spooled_metrics_remaining: usize,
    last_drop_warn: Option<Instant>,
    last_reject_warn: Option<Instant>,
    rejected_events_since_warn: u64,
    rejected_metrics_since_warn: u64,
    partial_events: PartialRejections,
    partial_metrics: PartialRejections,
}

#[derive(Clone)]
struct ShipperWarnSink {
    redactor: Arc<RwLock<SecretRedactor>>,
    stderr_sink: Arc<dyn TelemetrySink>,
    warn_corr: CorrelationContext,
    drop_warning_interval: Duration,
}

impl ShipperWarnSink {
    fn emit_drop_warning(&self, dropped_events: u64, dropped_metrics: u64) {
        let mut fields = Map::new();
        fields.insert("dropped_events".to_string(), json!(dropped_events));
        fields.insert("dropped_metrics".to_string(), json!(dropped_metrics));
        self.stderr_sink.emit(LogRecord::new(
            LogLevel::Warn,
            events::TELEMETRY_SHIP_DROPPED,
            &self.warn_corr,
            Utc::now(),
            fields,
        ));
    }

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

    fn record_rejections(
        &self,
        buffers: &Arc<Mutex<ShipperBuffers>>,
        endpoint: &str,
        batch_len: usize,
        outcome: PostOutcome,
    ) {
        let mut fields = Map::new();
        let status = match outcome {
            PostOutcome::PartialBatchRejected { status, rejected } => {
                let rejected = {
                    let mut guard = buffers
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let pending = if endpoint == "events" {
                        &mut guard.partial_events
                    } else {
                        &mut guard.partial_metrics
                    };
                    pending.since_warn = pending.since_warn.saturating_add(rejected);
                    if !self.warning_due(&mut pending.last_warn) {
                        return;
                    }
                    std::mem::take(&mut pending.since_warn)
                };
                fields.insert("reason".to_string(), json!("partial_batch_rejected"));
                fields.insert("rejected".to_string(), json!(rejected));
                status
            }
            PostOutcome::PermanentClientError {
                status,
                error_summary,
            } => {
                let count = u64::try_from(batch_len).unwrap_or(u64::MAX);
                let (dropped_events, dropped_metrics) = {
                    let mut guard = buffers
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let pending = if endpoint == "events" {
                        &mut guard.rejected_events_since_warn
                    } else {
                        &mut guard.rejected_metrics_since_warn
                    };
                    *pending = pending.saturating_add(count);
                    if !self.warning_due(&mut guard.last_reject_warn) {
                        return;
                    }
                    (
                        std::mem::take(&mut guard.rejected_events_since_warn),
                        std::mem::take(&mut guard.rejected_metrics_since_warn),
                    )
                };
                fields.insert("reason".to_string(), json!("permanent_client_error"));
                fields.insert("dropped_events".to_string(), json!(dropped_events));
                fields.insert("dropped_metrics".to_string(), json!(dropped_metrics));
                let error_summary = self.redact_error_summary(&error_summary);
                if !error_summary.is_empty() {
                    fields.insert("error".to_string(), json!(error_summary));
                }
                status
            }
            PostOutcome::Delivered | PostOutcome::Retryable => return,
        };
        fields.insert("endpoint".to_string(), json!(endpoint));
        fields.insert("http_status".to_string(), json!(status));
        self.stderr_sink.emit(LogRecord::new(
            LogLevel::Warn,
            events::TELEMETRY_SHIP_DROPPED,
            &self.warn_corr,
            Utc::now(),
            fields,
        ));
    }

    fn warning_due(&self, last_warn: &mut Option<Instant>) -> bool {
        let now = Instant::now();
        if last_warn.is_some_and(|prev| now.duration_since(prev) < self.drop_warning_interval) {
            return false;
        }
        *last_warn = Some(now);
        true
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PostOutcome {
    Delivered,
    PartialBatchRejected { status: u16, rejected: usize },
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
    spool_io: Arc<dyn SpoolIo>,
    spool_max_bytes: usize,
    spool_io_timeout: Duration,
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
        Self::start_with_spool_io(
            config,
            redactor,
            stderr_sink,
            warn_corr,
            Arc::new(OsSpoolIo),
        )
    }

    fn start_with_spool_io(
        config: &TelemetryShipperConfig,
        redactor: Arc<RwLock<SecretRedactor>>,
        stderr_sink: Arc<dyn TelemetrySink>,
        warn_corr: CorrelationContext,
        spool_io: Arc<dyn SpoolIo>,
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
        let spool_io_timeout = config.spool_io_timeout;
        let initial_spool_status = if spool.is_some() {
            SpoolLoadStatus::Pending
        } else {
            SpoolLoadStatus::NotPresent
        };

        let buffers = Arc::new(Mutex::new(ShipperBuffers {
            events: BoundedEventBuffer::new(config.buffer_capacity),
            metrics: BoundedMetricBuffer::new(config.buffer_capacity),
            events_spool_status: initial_spool_status,
            metrics_spool_status: initial_spool_status,
            active_events_spool_path: None,
            active_metrics_spool_path: None,
            spooled_events_remaining: 0,
            spooled_metrics_remaining: 0,
            last_drop_warn: None,
            last_reject_warn: None,
            rejected_events_since_warn: 0,
            rejected_metrics_since_warn: 0,
            partial_events: PartialRejections::default(),
            partial_metrics: PartialRejections::default(),
        }));
        let notify = Arc::new(Notify::new());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let worker_buffers = buffers.clone();
        let worker_redactor = redactor.clone();
        let worker_notify = notify.clone();
        let worker_config = config.clone();
        let worker_warn_sink = warn_sink.clone();
        let worker_spool = spool.clone();
        let worker_spool_io = spool_io.clone();

        let handle = tokio::spawn(async move {
            run_shipper_loop(
                client,
                worker_config,
                worker_buffers,
                worker_redactor,
                worker_warn_sink,
                worker_spool,
                worker_spool_io,
                worker_notify,
                shutdown_rx,
            )
            .await;
        });

        Ok(Arc::new(Self {
            buffers,
            redactor,
            warn_sink,
            spool,
            spool_io,
            spool_max_bytes,
            spool_io_timeout,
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
    /// to bounded per-`(repo, agent)` NDJSON spool files within a bounded I/O budget.
    pub async fn shutdown_and_flush(&self, timeout: Duration) {
        let started = Instant::now();
        let _ = self.shutdown_tx.send(true);
        self.notify.notify_one();
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let had_worker = handle.is_some();

        let http_budget = if self.spool.is_some() && timeout > self.spool_io_timeout {
            timeout.saturating_sub(self.spool_io_timeout)
        } else {
            timeout
        };
        if let Some(mut h) = handle
            && tokio::time::timeout(http_budget, &mut h).await.is_err()
        {
            h.abort();
            let _ = h.await;
        }

        if let Some(spool) = &self.spool {
            let spool_budget = if timeout > self.spool_io_timeout {
                timeout
                    .saturating_sub(started.elapsed())
                    .min(self.spool_io_timeout)
            } else {
                self.spool_io_timeout
            };
            self.persist_spool_on_shutdown(spool, had_worker, spool_budget)
                .await;
        }
    }

    async fn persist_spool_on_shutdown(
        &self,
        spool: &SpoolPaths,
        had_worker: bool,
        spool_budget: Duration,
    ) {
        let (
            remaining_events,
            remaining_metrics,
            events_status,
            metrics_status,
            retired_events_path,
            retired_metrics_path,
        ) = {
            let mut guard = self
                .buffers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ev = guard.events.drain_all();
            let met = guard.metrics.drain_all();
            let (ev_status, ev_retired) =
                if guard.events_spool_status == SpoolLoadStatus::LoadedComplete {
                    guard.events_spool_status = SpoolLoadStatus::NotPresent;
                    (
                        SpoolLoadStatus::LoadedComplete,
                        guard.active_events_spool_path.take(),
                    )
                } else {
                    (guard.events_spool_status, None)
                };
            let (met_status, met_retired) =
                if guard.metrics_spool_status == SpoolLoadStatus::LoadedComplete {
                    guard.metrics_spool_status = SpoolLoadStatus::NotPresent;
                    (
                        SpoolLoadStatus::LoadedComplete,
                        guard.active_metrics_spool_path.take(),
                    )
                } else {
                    (guard.metrics_spool_status, None)
                };
            guard.spooled_events_remaining = 0;
            guard.spooled_metrics_remaining = 0;
            (ev, met, ev_status, met_status, ev_retired, met_retired)
        };

        if !had_worker
            && remaining_events.is_empty()
            && remaining_metrics.is_empty()
            && events_status != SpoolLoadStatus::LoadedComplete
            && metrics_status != SpoolLoadStatus::LoadedComplete
        {
            return;
        }

        let events_action = prepare_events_spool_action(
            &remaining_events,
            events_status,
            retired_events_path,
            self.spool_max_bytes,
            &self.warn_sink,
        );
        let metrics_action = prepare_metrics_spool_action(
            &remaining_metrics,
            metrics_status,
            retired_metrics_path,
            self.spool_max_bytes,
            &self.warn_sink,
        );

        if matches!(events_action, SpoolShutdownAction::None)
            && matches!(metrics_action, SpoolShutdownAction::None)
        {
            return;
        }

        let events_pending_count = match &events_action {
            SpoolShutdownAction::Write { lines, .. } => {
                u64::try_from(lines.len()).unwrap_or(u64::MAX)
            }
            SpoolShutdownAction::None | SpoolShutdownAction::Remove(_) => 0,
        };
        let metrics_pending_count = match &metrics_action {
            SpoolShutdownAction::Write { lines, .. } => {
                u64::try_from(lines.len()).unwrap_or(u64::MAX)
            }
            SpoolShutdownAction::None | SpoolShutdownAction::Remove(_) => 0,
        };

        let spool_paths = spool.clone();
        let spool_io = self.spool_io.clone();
        let io_result = run_bounded_blocking_io(spool_budget, move || {
            let ev_res = execute_spool_shutdown_action(
                spool_io.as_ref(),
                &spool_paths.events_path,
                &events_action,
            );
            let met_res = execute_spool_shutdown_action(
                spool_io.as_ref(),
                &spool_paths.metrics_path,
                &metrics_action,
            );
            (ev_res, met_res)
        })
        .await;

        match io_result {
            Ok((ev_res, met_res)) => {
                report_spool_shutdown_io_error(
                    "events",
                    events_pending_count,
                    ev_res,
                    &self.warn_sink,
                );
                report_spool_shutdown_io_error(
                    "metrics",
                    metrics_pending_count,
                    met_res,
                    &self.warn_sink,
                );
            }
            Err(err) => {
                self.warn_sink.emit_spool_warning(
                    err.reason(),
                    "spool",
                    events_pending_count,
                    metrics_pending_count,
                    None,
                    Some(&err.message("shutdown spool persistence")),
                );
            }
        }
    }

    fn emit_drop_warning(&self, dropped_events: u64, dropped_metrics: u64) {
        self.warn_sink
            .emit_drop_warning(dropped_events, dropped_metrics);
    }
}

#[derive(Debug)]
enum BoundedIoError {
    TimedOut,
    SpawnFailed(io::Error),
    Panicked,
}

impl BoundedIoError {
    const fn reason(&self) -> &'static str {
        match self {
            Self::TimedOut => "spool_io_timeout",
            Self::SpawnFailed(_) | Self::Panicked => "spool_io_error",
        }
    }

    fn message(&self, op: &str) -> String {
        match self {
            Self::TimedOut => format!("{op} timed out"),
            Self::SpawnFailed(err) => format!("failed to spawn thread for {op}: {err}"),
            Self::Panicked => format!("{op} worker exited unexpectedly"),
        }
    }
}

/// Runs blocking filesystem I/O on a detached OS thread bounded by `timeout` so a stalled
/// filesystem neither blocks the Tokio runtime nor prevents process/runtime shutdown.
async fn run_bounded_blocking_io<T, F>(timeout: Duration, op: F) -> Result<T, BoundedIoError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("fabrica-spool-io".to_string())
        .spawn(move || {
            let value = op();
            let _ = tx.send(value);
        })
        .map_err(BoundedIoError::SpawnFailed)?;

    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(BoundedIoError::Panicked),
        Err(_) => Err(BoundedIoError::TimedOut),
    }
}

#[derive(Debug)]
enum SpoolOpenError {
    NotFound,
    NonRegularFile,
    Io(io::Error),
}

trait SpoolIo: Send + Sync + 'static {
    fn open_regular_file(&self, path: &Path) -> Result<Box<dyn Read + Send>, SpoolOpenError>;
    fn write_atomic(&self, path: &Path, lines: &[&str]) -> io::Result<()>;
    fn remove_regular_file(&self, path: &Path) -> io::Result<()>;
    fn rename_regular_file(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn list_replaying_files(&self, path: &Path) -> io::Result<Vec<PathBuf>>;
    fn cleanup_stale_tmp_files(&self, path: &Path);
}

struct OsSpoolIo;

impl SpoolIo for OsSpoolIo {
    fn open_regular_file(&self, path: &Path) -> Result<Box<dyn Read + Send>, SpoolOpenError> {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(SpoolOpenError::NotFound);
            }
            Err(err) => return Err(SpoolOpenError::Io(err)),
        };
        if !meta.file_type().is_file() {
            return Err(SpoolOpenError::NonRegularFile);
        }

        let file = match File::open(path) {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(SpoolOpenError::NotFound);
            }
            Err(err) => return Err(SpoolOpenError::Io(err)),
        };
        let opened_meta = file.metadata().map_err(SpoolOpenError::Io)?;
        if !opened_meta.file_type().is_file() {
            return Err(SpoolOpenError::NonRegularFile);
        }
        Ok(Box::new(file))
    }

    fn write_atomic(&self, path: &Path, lines: &[&str]) -> io::Result<()> {
        write_spool_file_atomic(path, lines)
    }

    fn remove_regular_file(&self, path: &Path) -> io::Result<()> {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() => fs::remove_file(path),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "refusing to remove non-regular spool path",
            )),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn rename_regular_file(&self, from: &Path, to: &Path) -> io::Result<()> {
        if from == to {
            return Ok(());
        }
        match fs::symlink_metadata(from) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "refusing to rename non-regular spool path",
                ));
            }
            Err(err) => return Err(err),
        }
        match fs::symlink_metadata(to) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "refusing to overwrite non-regular spool target path",
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        fs::rename(from, to)
    }

    fn list_replaying_files(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        list_replaying_files_in_dir(path)
    }

    fn cleanup_stale_tmp_files(&self, path: &Path) {
        cleanup_stale_tmp_files_in_dir(path);
    }
}

#[derive(Debug)]
enum SpoolReadOutcome<T> {
    NotFound,
    Complete {
        records: Vec<T>,
        corrupt_lines: u64,
        remove_errors: Vec<io::Error>,
        active_path: Option<PathBuf>,
    },
    Incomplete {
        records: Vec<T>,
        corrupt_lines: u64,
        reason: &'static str,
        error: String,
    },
}

fn read_spool_records_from_reader<T, R, F>(
    reader: R,
    max_bytes: usize,
    mut redact: F,
) -> SpoolReadOutcome<T>
where
    T: DeserializeOwned,
    R: Read,
    F: FnMut(T) -> T,
{
    let read_cap = max_bytes.saturating_mul(2).max(MIN_SPOOL_READ_CAP_BYTES);
    let read_cap_u64 = u64::try_from(read_cap).unwrap_or(u64::MAX);
    let mut buf_reader = BufReader::new(reader.take(read_cap_u64.saturating_add(1)));
    let mut raw_line = Vec::new();
    let mut records = Vec::new();
    let mut corrupt_lines = 0u64;
    let mut bytes_read = 0u64;

    loop {
        raw_line.clear();
        match buf_reader.read_until(b'\n', &mut raw_line) {
            Ok(0) => break,
            Ok(n) => {
                bytes_read = bytes_read.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
                if bytes_read > read_cap_u64 {
                    return SpoolReadOutcome::Incomplete {
                        records,
                        corrupt_lines,
                        reason: "spool_read_error",
                        error: format!("spool file exceeded read cap of {read_cap_u64} bytes"),
                    };
                }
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
                return SpoolReadOutcome::Incomplete {
                    records,
                    corrupt_lines,
                    reason: "spool_read_error",
                    error: err.to_string(),
                };
            }
        }
    }

    SpoolReadOutcome::Complete {
        records,
        corrupt_lines,
        remove_errors: Vec::new(),
        active_path: None,
    }
}

fn load_spool_file<T, F>(
    spool_io: &dyn SpoolIo,
    path: &Path,
    max_bytes: usize,
    redact: F,
) -> SpoolReadOutcome<T>
where
    T: DeserializeOwned,
    F: FnMut(T) -> T,
{
    let stale_replaying = match spool_io.list_replaying_files(path) {
        Ok(files) => files,
        Err(err) => {
            return SpoolReadOutcome::Incomplete {
                records: Vec::new(),
                corrupt_lines: 0,
                reason: "spool_list_error",
                error: err.to_string(),
            };
        }
    };
    spool_io.cleanup_stale_tmp_files(path);
    let (source_path, reader) = match spool_io.open_regular_file(path) {
        Ok(r) => (path.to_path_buf(), r),
        Err(SpoolOpenError::NotFound) => {
            let mut recovered = None;
            for candidate in &stale_replaying {
                match spool_io.open_regular_file(candidate) {
                    Ok(r) => {
                        recovered = Some((candidate.clone(), r));
                        break;
                    }
                    Err(SpoolOpenError::NotFound) => {}
                    Err(SpoolOpenError::NonRegularFile) => {
                        return SpoolReadOutcome::Incomplete {
                            records: Vec::new(),
                            corrupt_lines: 0,
                            reason: "spool_non_regular_file",
                            error: "spool path is not a regular file".to_string(),
                        };
                    }
                    Err(SpoolOpenError::Io(err)) => {
                        return SpoolReadOutcome::Incomplete {
                            records: Vec::new(),
                            corrupt_lines: 0,
                            reason: "spool_read_error",
                            error: err.to_string(),
                        };
                    }
                }
            }
            let Some(found) = recovered else {
                return SpoolReadOutcome::NotFound;
            };
            found
        }
        Err(SpoolOpenError::NonRegularFile) => {
            return SpoolReadOutcome::Incomplete {
                records: Vec::new(),
                corrupt_lines: 0,
                reason: "spool_non_regular_file",
                error: "spool path is not a regular file".to_string(),
            };
        }
        Err(SpoolOpenError::Io(err)) => {
            return SpoolReadOutcome::Incomplete {
                records: Vec::new(),
                corrupt_lines: 0,
                reason: "spool_read_error",
                error: err.to_string(),
            };
        }
    };

    let mut outcome = read_spool_records_from_reader(reader, max_bytes, redact);
    if let SpoolReadOutcome::Complete {
        records,
        corrupt_lines,
        remove_errors,
        active_path,
    } = &mut outcome
    {
        if records.is_empty() {
            if let Err(err) = spool_io.remove_regular_file(&source_path) {
                remove_errors.push(err);
            }
            for stale in &stale_replaying {
                if stale != &source_path
                    && let Err(err) = spool_io.remove_regular_file(stale)
                {
                    remove_errors.push(err);
                }
            }
        } else {
            // Isolate the loaded generation under a single deterministic pair-scoped `.replaying`
            // slot so a later stalled asynchronous cleanup thread can never remove a newer
            // generation persisted to `path` during shutdown, while keeping on-disk replay
            // storage strictly bounded even if file removals fail across repeated restarts.
            let isolated_path = spool_replaying_path(path);
            if let Err(err) = spool_io.rename_regular_file(&source_path, &isolated_path) {
                return SpoolReadOutcome::Incomplete {
                    records: std::mem::take(records),
                    corrupt_lines: *corrupt_lines,
                    reason: "spool_isolate_error",
                    error: err.to_string(),
                };
            }
            *active_path = Some(isolated_path.clone());
            for stale in &stale_replaying {
                if stale != &source_path
                    && stale != &isolated_path
                    && let Err(err) = spool_io.remove_regular_file(stale)
                {
                    remove_errors.push(err);
                }
            }
        }
    }
    outcome
}

fn interpret_spool_read_outcome<T>(
    endpoint: &str,
    outcome: SpoolReadOutcome<T>,
    warn_sink: &ShipperWarnSink,
) -> (Vec<T>, SpoolLoadStatus, Option<PathBuf>) {
    match outcome {
        SpoolReadOutcome::NotFound => (Vec::new(), SpoolLoadStatus::NotPresent, None),
        SpoolReadOutcome::Complete {
            records,
            corrupt_lines,
            remove_errors,
            active_path,
        } => {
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
            for err in remove_errors {
                warn_sink.emit_spool_warning(
                    "spool_remove_error",
                    endpoint,
                    0,
                    0,
                    None,
                    Some(&err.to_string()),
                );
            }
            let status = if records.is_empty() {
                SpoolLoadStatus::NotPresent
            } else {
                SpoolLoadStatus::LoadedComplete
            };
            (records, status, active_path)
        }
        SpoolReadOutcome::Incomplete {
            records,
            corrupt_lines,
            reason,
            error,
        } => {
            warn_sink.emit_spool_warning(
                reason,
                endpoint,
                0,
                0,
                if corrupt_lines > 0 {
                    Some(corrupt_lines)
                } else {
                    None
                },
                Some(&error),
            );
            (records, SpoolLoadStatus::PreservedIncomplete, None)
        }
    }
}

async fn load_initial_spools(
    spool: &SpoolPaths,
    spool_io: &Arc<dyn SpoolIo>,
    max_bytes: usize,
    io_timeout: Duration,
    redactor: &Arc<RwLock<SecretRedactor>>,
    buffers: &Arc<Mutex<ShipperBuffers>>,
    warn_sink: &ShipperWarnSink,
) -> bool {
    let paths = spool.clone();
    let io_handle = spool_io.clone();
    let redactor_handle = redactor.clone();

    let load_result = run_bounded_blocking_io(io_timeout, move || {
        let ev_outcome = load_spool_file::<LogRecord, _>(
            io_handle.as_ref(),
            &paths.events_path,
            max_bytes,
            |rec| {
                let guard = redactor_handle
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                redact_log_record(&rec, &guard)
            },
        );
        let met_outcome = load_spool_file::<MetricRecord, _>(
            io_handle.as_ref(),
            &paths.metrics_path,
            max_bytes,
            |rec| {
                let guard = redactor_handle
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                redact_metric_record(&rec, &guard)
            },
        );
        (ev_outcome, met_outcome)
    })
    .await;

    let (ev_outcome, met_outcome) = match load_result {
        Ok(outcomes) => outcomes,
        Err(err) => {
            warn_sink.emit_spool_warning(
                err.reason(),
                "spool",
                0,
                0,
                None,
                Some(&err.message("startup spool load")),
            );
            let mut guard = buffers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.events_spool_status = SpoolLoadStatus::PreservedIncomplete;
            guard.metrics_spool_status = SpoolLoadStatus::PreservedIncomplete;
            return !guard.events.is_empty() || !guard.metrics.is_empty();
        }
    };

    let (ev_records, ev_status, ev_active_path) =
        interpret_spool_read_outcome("events", ev_outcome, warn_sink);
    let (met_records, met_status, met_active_path) =
        interpret_spool_read_outcome("metrics", met_outcome, warn_sink);

    let (has_records, warn_payload) = {
        let mut guard = buffers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (ev_surviving, ev_evicted) = guard.events.merge_spooled_front(ev_records);
        guard.events_spool_status = ev_status;
        guard.active_events_spool_path = if ev_status == SpoolLoadStatus::LoadedComplete {
            ev_active_path
        } else {
            None
        };
        guard.spooled_events_remaining = if ev_status == SpoolLoadStatus::LoadedComplete {
            ev_surviving
        } else {
            0
        };

        let (met_surviving, met_evicted) = guard.metrics.merge_spooled_front(met_records);
        guard.metrics_spool_status = met_status;
        guard.active_metrics_spool_path = if met_status == SpoolLoadStatus::LoadedComplete {
            met_active_path
        } else {
            None
        };
        guard.spooled_metrics_remaining = if met_status == SpoolLoadStatus::LoadedComplete {
            met_surviving
        } else {
            0
        };

        let warn_payload = if ev_evicted || met_evicted {
            maybe_take_drop_warning(&mut guard, warn_sink.drop_warning_interval)
        } else {
            None
        };
        (
            !guard.events.is_empty() || !guard.metrics.is_empty(),
            warn_payload,
        )
    };

    if let Some((dropped_events, dropped_metrics)) = warn_payload {
        warn_sink.emit_drop_warning(dropped_events, dropped_metrics);
    }

    has_records
}

enum SpoolShutdownAction {
    None,
    Write {
        lines: Vec<String>,
        retired_path: Option<PathBuf>,
    },
    Remove(PathBuf),
}

enum SpoolShutdownIoError {
    Write(io::Error),
    Remove(io::Error),
}

fn execute_spool_shutdown_action(
    spool_io: &dyn SpoolIo,
    path: &Path,
    action: &SpoolShutdownAction,
) -> Result<(), SpoolShutdownIoError> {
    match action {
        SpoolShutdownAction::None => Ok(()),
        SpoolShutdownAction::Write {
            lines,
            retired_path,
        } => {
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            spool_io
                .write_atomic(path, &refs)
                .map_err(SpoolShutdownIoError::Write)?;
            if let Some(rp) = retired_path {
                spool_io
                    .remove_regular_file(rp)
                    .map_err(SpoolShutdownIoError::Remove)?;
            }
            Ok(())
        }
        SpoolShutdownAction::Remove(rp) => spool_io
            .remove_regular_file(rp)
            .map_err(SpoolShutdownIoError::Remove),
    }
}

fn report_spool_shutdown_io_error(
    endpoint: &str,
    pending_count: u64,
    result: Result<(), SpoolShutdownIoError>,
    warn_sink: &ShipperWarnSink,
) {
    let Err(err) = result else {
        return;
    };
    let (dropped_events, dropped_metrics) = if endpoint == "events" {
        (pending_count, 0)
    } else {
        (0, pending_count)
    };
    match err {
        SpoolShutdownIoError::Write(io_err) => {
            warn_sink.emit_spool_warning(
                "spool_write_error",
                endpoint,
                dropped_events,
                dropped_metrics,
                None,
                Some(&io_err.to_string()),
            );
        }
        SpoolShutdownIoError::Remove(io_err) => {
            warn_sink.emit_spool_warning(
                "spool_remove_error",
                endpoint,
                0,
                0,
                None,
                Some(&io_err.to_string()),
            );
        }
    }
}

fn prepare_events_spool_action(
    records: &[LogRecord],
    status: SpoolLoadStatus,
    active_spool_path: Option<PathBuf>,
    max_bytes: usize,
    warn_sink: &ShipperWarnSink,
) -> SpoolShutdownAction {
    if matches!(
        status,
        SpoolLoadStatus::PreservedIncomplete | SpoolLoadStatus::Pending
    ) {
        if !records.is_empty() {
            let dropped = u64::try_from(records.len()).unwrap_or(u64::MAX);
            warn_sink.emit_spool_warning(
                "spool_write_skipped",
                "events",
                dropped,
                0,
                None,
                Some("preserving existing spool file after incomplete startup read"),
            );
        }
        return SpoolShutdownAction::None;
    }

    let retired_path = if status == SpoolLoadStatus::LoadedComplete {
        active_spool_path
    } else {
        None
    };
    if records.is_empty() {
        return retired_path.map_or(SpoolShutdownAction::None, SpoolShutdownAction::Remove);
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
        return retired_path.map_or(SpoolShutdownAction::None, SpoolShutdownAction::Remove);
    }

    SpoolShutdownAction::Write {
        lines: lines.into_iter().map(|(_, s)| s).collect(),
        retired_path,
    }
}

fn prepare_metrics_spool_action(
    records: &[MetricRecord],
    status: SpoolLoadStatus,
    active_spool_path: Option<PathBuf>,
    max_bytes: usize,
    warn_sink: &ShipperWarnSink,
) -> SpoolShutdownAction {
    if matches!(
        status,
        SpoolLoadStatus::PreservedIncomplete | SpoolLoadStatus::Pending
    ) {
        if !records.is_empty() {
            let dropped = u64::try_from(records.len()).unwrap_or(u64::MAX);
            warn_sink.emit_spool_warning(
                "spool_write_skipped",
                "metrics",
                0,
                dropped,
                None,
                Some("preserving existing spool file after incomplete startup read"),
            );
        }
        return SpoolShutdownAction::None;
    }

    let retired_path = if status == SpoolLoadStatus::LoadedComplete {
        active_spool_path
    } else {
        None
    };
    if records.is_empty() {
        return retired_path.map_or(SpoolShutdownAction::None, SpoolShutdownAction::Remove);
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
        return retired_path.map_or(SpoolShutdownAction::None, SpoolShutdownAction::Remove);
    }

    SpoolShutdownAction::Write {
        lines,
        retired_path,
    }
}

fn spool_tmp_name(path: &Path) -> String {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("spool.ndjson");
    format!(".{file_name}.tmp")
}

fn spool_tmp_path(path: &Path) -> PathBuf {
    let name = spool_tmp_name(path);
    path.parent()
        .map_or_else(|| PathBuf::from(&name), |p| p.join(&name))
}

fn spool_replaying_name(path: &Path) -> String {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("spool.ndjson");
    format!(".{file_name}.replaying")
}

fn spool_replaying_path(path: &Path) -> PathBuf {
    let name = spool_replaying_name(path);
    path.parent()
        .map_or_else(|| PathBuf::from(&name), |p| p.join(&name))
}

fn spool_replaying_legacy_prefix(path: &Path) -> String {
    format!("{}.", spool_replaying_name(path))
}

/// Lists regular isolated replay files belonging exclusively to `path` (both the deterministic
/// `.replaying` slot and any legacy `.replaying.<pid>.<seq>` files), ordered newest first so
/// crash recovery prefers the most recent generation. Propagates directory enumeration errors
/// (other than `NotFound` / `NotADirectory`) so callers preserve unread generations instead of
/// misclassifying unreadable directories as empty.
fn list_replaying_files_in_dir(path: &Path) -> io::Result<Vec<PathBuf>> {
    let Some(parent) = path.parent() else {
        return Ok(Vec::new());
    };
    let exact_slot = spool_replaying_name(path);
    let legacy_prefix = spool_replaying_legacy_prefix(path);
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new());
        }
        Err(err) => return Err(err),
    };
    let mut found: Vec<(std::time::SystemTime, bool, String, PathBuf)> = Vec::new();
    for entry_res in entries {
        let entry = entry_res?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let is_canonical_slot = name == exact_slot;
        if !is_canonical_slot && !name.starts_with(&legacy_prefix) {
            continue;
        }
        // `DirEntry::file_type` does not follow symlinks; only inspect regular files.
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if ft.is_file() {
            let entry_path = entry.path();
            let meta = match fs::symlink_metadata(&entry_path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            if meta.file_type().is_file() {
                let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                found.push((mtime, is_canonical_slot, name.to_string(), entry_path));
            }
        }
    }
    found.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
    });
    Ok(found.into_iter().map(|(_, _, _, p)| p).collect())
}

/// Reclaims any stale regular temporary files belonging exclusively to `path`
/// (both the deterministic `.tmp` slot and any legacy `.tmp.<pid>.<seq>` files).
fn cleanup_stale_tmp_files_in_dir(path: &Path) {
    let Some(parent) = path.parent() else {
        return;
    };
    let exact_tmp = spool_tmp_name(path);
    let legacy_prefix = format!("{exact_tmp}.");
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name != exact_tmp && !name.starts_with(&legacy_prefix) {
            continue;
        }
        // `DirEntry::file_type` does not follow symlinks; only remove regular files.
        if entry.file_type().is_ok_and(|ft| ft.is_file()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn write_spool_file_atomic(path: &Path, lines: &[&str]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "spool file path has no parent")
    })?;
    fs::create_dir_all(parent)?;

    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "spool destination path is not a regular file",
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    cleanup_stale_tmp_files_in_dir(path);

    let tmp_path = spool_tmp_path(path);
    match fs::symlink_metadata(&tmp_path) {
        Ok(meta) if meta.file_type().is_file() => {
            fs::remove_file(&tmp_path)?;
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "refusing to use non-regular spool temp path",
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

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

async fn remove_spool_file_bounded(
    spool_io: &Arc<dyn SpoolIo>,
    path: &Path,
    endpoint: &str,
    io_timeout: Duration,
    warn_sink: &ShipperWarnSink,
) {
    let io_handle = spool_io.clone();
    let target = path.to_path_buf();
    match run_bounded_blocking_io(io_timeout, move || io_handle.remove_regular_file(&target)).await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            warn_sink.emit_spool_warning(
                "spool_remove_error",
                endpoint,
                0,
                0,
                None,
                Some(&err.to_string()),
            );
        }
        Err(err) => {
            warn_sink.emit_spool_warning(
                err.reason(),
                endpoint,
                0,
                0,
                None,
                Some(&err.message("spool file cleanup")),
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

async fn mark_spooled_events_consumed(
    buffers: &Arc<Mutex<ShipperBuffers>>,
    batch_len: usize,
    spool_io: &Arc<dyn SpoolIo>,
    io_timeout: Duration,
    warn_sink: &ShipperWarnSink,
) {
    let target_to_remove = {
        let mut guard = buffers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.spooled_events_remaining = guard.spooled_events_remaining.saturating_sub(batch_len);
        if guard.events_spool_status == SpoolLoadStatus::LoadedComplete
            && (guard.spooled_events_remaining == 0 || guard.events.is_empty())
        {
            guard.events_spool_status = SpoolLoadStatus::NotPresent;
            guard.spooled_events_remaining = 0;
            guard.active_events_spool_path.take()
        } else {
            None
        }
    };
    if let Some(target_path) = target_to_remove {
        remove_spool_file_bounded(spool_io, &target_path, "events", io_timeout, warn_sink).await;
    }
}

async fn mark_spooled_metrics_consumed(
    buffers: &Arc<Mutex<ShipperBuffers>>,
    batch_len: usize,
    spool_io: &Arc<dyn SpoolIo>,
    io_timeout: Duration,
    warn_sink: &ShipperWarnSink,
) {
    let target_to_remove = {
        let mut guard = buffers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.spooled_metrics_remaining = guard.spooled_metrics_remaining.saturating_sub(batch_len);
        if guard.metrics_spool_status == SpoolLoadStatus::LoadedComplete
            && (guard.spooled_metrics_remaining == 0 || guard.metrics.is_empty())
        {
            guard.metrics_spool_status = SpoolLoadStatus::NotPresent;
            guard.spooled_metrics_remaining = 0;
            guard.active_metrics_spool_path.take()
        } else {
            None
        }
    };
    if let Some(target_path) = target_to_remove {
        remove_spool_file_bounded(spool_io, &target_path, "metrics", io_timeout, warn_sink).await;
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

#[allow(clippy::too_many_arguments)]
async fn run_shipper_loop(
    client: reqwest::Client,
    config: TelemetryShipperConfig,
    buffers: Arc<Mutex<ShipperBuffers>>,
    redactor: Arc<RwLock<SecretRedactor>>,
    warn_sink: ShipperWarnSink,
    spool: Option<SpoolPaths>,
    spool_io: Arc<dyn SpoolIo>,
    notify: Arc<Notify>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let events_url = format!("{}/v1/ingest/events", config.api_url.trim_end_matches('/'));
    let metrics_url = format!("{}/v1/ingest/metrics", config.api_url.trim_end_matches('/'));
    let mut backoff = config.initial_backoff;

    if let Some(spool_paths) = &spool {
        let has_initial_records = load_initial_spools(
            spool_paths,
            &spool_io,
            config.spool_max_bytes,
            config.spool_io_timeout,
            &redactor,
            &buffers,
            &warn_sink,
        )
        .await;
        if has_initial_records {
            notify.notify_one();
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
            &spool_io,
        )
        .await;
        return;
    }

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
                    &spool_io,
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
                &spool_io,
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
            &spool_io,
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
                        &spool_io,
                    )
                    .await;
                    return;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn flush_once(
    client: &reqwest::Client,
    config: &TelemetryShipperConfig,
    events_url: &str,
    metrics_url: &str,
    buffers: &Arc<Mutex<ShipperBuffers>>,
    warn_sink: &ShipperWarnSink,
    spool_io: &Arc<dyn SpoolIo>,
) -> bool {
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
        let outcome = post_json(
            client,
            events_url,
            config.ingest_token.as_ref(),
            &mut in_flight.payload,
        )
        .await;
        if outcome == PostOutcome::Retryable {
            in_flight.requeue_now();
            return false;
        }
        warn_sink.record_rejections(buffers, "events", batch_len, outcome);
        mark_spooled_events_consumed(
            buffers,
            batch_len,
            spool_io,
            config.spool_io_timeout,
            warn_sink,
        )
        .await;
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
        let outcome = post_json(
            client,
            metrics_url,
            config.ingest_token.as_ref(),
            &mut in_flight.payload,
        )
        .await;
        if outcome == PostOutcome::Retryable {
            in_flight.requeue_now();
            return false;
        }
        warn_sink.record_rejections(buffers, "metrics", batch_len, outcome);
        mark_spooled_metrics_consumed(
            buffers,
            batch_len,
            spool_io,
            config.spool_io_timeout,
            warn_sink,
        )
        .await;
    }

    true
}

async fn post_json<T: serde::Serialize>(
    client: &reqwest::Client,
    url: &str,
    ingest_token: Option<&SecretString>,
    in_flight: &mut Option<T>,
) -> PostOutcome {
    let Some(payload) = in_flight.as_ref() else {
        return PostOutcome::Delivered;
    };
    let mut req = client
        .post(url)
        .header("Content-Type", "application/json")
        .json(payload);
    if let Some(token) = ingest_token
        && !token.is_empty()
    {
        req = req.header("Authorization", format!("Bearer {}", token.expose()));
    }
    let Ok(resp) = req.send().await else {
        return PostOutcome::Retryable;
    };
    let status = resp.status();
    match classify_http_status(status) {
        PostOutcome::Delivered => {
            // A cancelled or unreadable acknowledgement must not replay an accepted batch.
            *in_flight = None;
            if let Ok(response) = resp.json::<IngestResponse>().await
                && response.rejected > 0
            {
                return PostOutcome::PartialBatchRejected {
                    status: status.as_u16(),
                    rejected: response.rejected,
                };
            }
            PostOutcome::Delivered
        }
        PostOutcome::PermanentClientError { status, .. } => {
            let body = resp.text().await.unwrap_or_default();
            *in_flight = None;
            PostOutcome::PermanentClientError {
                status,
                error_summary: body,
            }
        }
        other => other,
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
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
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
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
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
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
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

    async fn ship_successful_batches(responses: &[(&str, &str)]) -> Vec<LogRecord> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = TelemetryShipperConfig::from_observability(
            &ObservabilityConfig {
                telemetry_api_url: Some(format!("http://{}", listener.local_addr().unwrap())),
                telemetry_batch_size: 3,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let stderr = Arc::new(CaptureSink::default());
        let shipper = TelemetryShipper::start(
            &cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            stderr.clone(),
            CorrelationContext::default(),
        )
        .unwrap();

        for &(endpoint, _) in responses {
            for _ in 0..cfg.batch_size {
                match endpoint {
                    "events" => shipper.enqueue_event(&make_record(
                        LogLevel::Info,
                        events::WORK_CLAIMED,
                        "batch",
                    )),
                    "metrics" => shipper.enqueue_metric(&MetricRecord::counter(
                        METRIC_STAGE_DURATION_MS,
                        1.0,
                        BTreeMap::new(),
                        Utc::now(),
                    )),
                    _ => panic!("unexpected endpoint: {endpoint}"),
                }
            }
        }

        let serve = async {
            for &(endpoint, body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0; 8192];
                let n = socket.read(&mut buf).await.unwrap();
                assert!(
                    String::from_utf8_lossy(&buf[..n])
                        .starts_with(&format!("POST /v1/ingest/{endpoint} "))
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        };
        tokio::join!(
            tokio::time::timeout(Duration::from_secs(3), serve),
            shipper.shutdown_and_flush(Duration::from_secs(2))
        )
        .0
        .expect("successful responses must not stall later batches");
        let buffers = shipper.buffers.lock().unwrap();
        assert!(buffers.events.is_empty() && buffers.metrics.is_empty());
        stderr.0.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn shipper_rate_limits_partial_rejections_per_endpoint_without_retrying() {
        let events_body = r#"{"accepted":1,"duplicates":0,"rejected":2}"#;
        let metrics_body = r#"{"accepted":1,"duplicates":1,"rejected":1}"#;
        let warnings = ship_successful_batches(&[
            ("events", events_body),
            ("events", events_body),
            ("metrics", metrics_body),
            ("metrics", metrics_body),
        ])
        .await;

        assert_eq!(warnings.len(), 2);
        for (warning, endpoint, rejected) in
            [(&warnings[0], "events", 2), (&warnings[1], "metrics", 1)]
        {
            assert_eq!(warning.level, LogLevel::Warn);
            assert_eq!(warning.event, events::TELEMETRY_SHIP_DROPPED);
            assert_eq!(warning.fields["reason"], "partial_batch_rejected");
            assert_eq!(warning.fields["endpoint"], endpoint);
            assert_eq!(warning.fields["http_status"], 200);
            assert_eq!(warning.fields["rejected"], rejected);
            assert!(!warning.fields.contains_key("dropped_events"));
            assert!(!warning.fields.contains_key("dropped_metrics"));
        }
    }

    #[tokio::test]
    async fn shipper_accepts_zero_rejections_and_unreadable_success_bodies_silently() {
        let warnings = ship_successful_batches(&[
            ("events", r#"{"accepted":2,"duplicates":1,"rejected":0}"#),
            ("events", ""),
            ("metrics", "not JSON"),
            ("metrics", r#"{"rejected":3}"#),
        ])
        .await;
        assert_eq!(warnings, Vec::<LogRecord>::new());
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
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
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
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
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
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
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

        // Wait briefly for post-delivery spool cleanup (both primary and isolated `.replaying`
        // files) before even calling shutdown.
        let deadline = Instant::now() + Duration::from_secs(2);
        while (paths.events_path.exists()
            || paths.metrics_path.exists()
            || !list_replaying_files_in_dir(&paths.events_path)
                .unwrap()
                .is_empty()
            || !list_replaying_files_in_dir(&paths.metrics_path)
                .unwrap()
                .is_empty())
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
        assert!(
            list_replaying_files_in_dir(&paths.events_path)
                .unwrap()
                .is_empty(),
            "isolated events replay spool should be removed once delivered"
        );
        assert!(
            list_replaying_files_in_dir(&paths.metrics_path)
                .unwrap()
                .is_empty(),
            "isolated metrics replay spool should be removed once delivered"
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
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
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
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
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
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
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

    struct FailingReader {
        prefix: Vec<u8>,
        offset: usize,
        error_msg: String,
    }

    impl Read for FailingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.offset < self.prefix.len() {
                let remaining = &self.prefix[self.offset..];
                let n = remaining.len().min(buf.len());
                buf[..n].copy_from_slice(&remaining[..n]);
                self.offset += n;
                return Ok(n);
            }
            Err(io::Error::other(self.error_msg.clone()))
        }
    }

    struct InjectedReadErrorSpoolIo {
        events_path: PathBuf,
        prefix: Vec<u8>,
        error_msg: String,
    }

    impl SpoolIo for InjectedReadErrorSpoolIo {
        fn open_regular_file(&self, path: &Path) -> Result<Box<dyn Read + Send>, SpoolOpenError> {
            if path == self.events_path {
                return Ok(Box::new(FailingReader {
                    prefix: self.prefix.clone(),
                    offset: 0,
                    error_msg: self.error_msg.clone(),
                }));
            }
            OsSpoolIo.open_regular_file(path)
        }

        fn write_atomic(&self, path: &Path, lines: &[&str]) -> io::Result<()> {
            OsSpoolIo.write_atomic(path, lines)
        }

        fn remove_regular_file(&self, path: &Path) -> io::Result<()> {
            OsSpoolIo.remove_regular_file(path)
        }

        fn rename_regular_file(&self, from: &Path, to: &Path) -> io::Result<()> {
            OsSpoolIo.rename_regular_file(from, to)
        }

        fn list_replaying_files(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
            OsSpoolIo.list_replaying_files(path)
        }

        fn cleanup_stale_tmp_files(&self, path: &Path) {
            OsSpoolIo.cleanup_stale_tmp_files(path);
        }
    }

    struct StallingSpoolIo {
        stall_open: Option<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
        stall_write: Option<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
    }

    impl SpoolIo for StallingSpoolIo {
        fn open_regular_file(&self, _path: &Path) -> Result<Box<dyn Read + Send>, SpoolOpenError> {
            if let Some(rx_lock) = &self.stall_open
                && let Some(rx) = rx_lock.lock().unwrap().take()
            {
                let _ = rx.recv();
            }
            Err(SpoolOpenError::NotFound)
        }

        fn write_atomic(&self, _path: &Path, _lines: &[&str]) -> io::Result<()> {
            if let Some(rx_lock) = &self.stall_write
                && let Some(rx) = rx_lock.lock().unwrap().take()
            {
                let _ = rx.recv();
            }
            Ok(())
        }

        fn remove_regular_file(&self, _path: &Path) -> io::Result<()> {
            Ok(())
        }

        fn rename_regular_file(&self, _from: &Path, _to: &Path) -> io::Result<()> {
            Ok(())
        }

        fn list_replaying_files(&self, _path: &Path) -> io::Result<Vec<PathBuf>> {
            Ok(Vec::new())
        }

        fn cleanup_stale_tmp_files(&self, _path: &Path) {}
    }

    #[tokio::test]
    async fn spool_rejects_non_regular_inputs_without_blocking() {
        let tmp = tempfile::tempdir().unwrap();
        let corr = CorrelationContext {
            agent: "octo-agent-elena[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-non-regular".to_string(),
            ..Default::default()
        };
        let paths = SpoolPaths::new(tmp.path(), &corr.repo, &corr.agent);

        // Place a directory at the metrics spool path (cross-platform non-regular input).
        fs::create_dir(&paths.metrics_path).unwrap();

        // On Unix, also place a real FIFO (named pipe) with no writer at the events spool path.
        // A naive `File::open` would block forever here.
        #[cfg(unix)]
        {
            let status = std::process::Command::new("mkfifo")
                .arg(&paths.events_path)
                .status()
                .expect("mkfifo should execute");
            assert!(status.success(), "mkfifo should create test FIFO");
        }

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

        let warns = Arc::new(CaptureSink::default());
        let cfg = TelemetryShipperConfig {
            api_url: format!("http://{addr}"),
            ingest_token: None,
            batch_size: 1,
            flush_interval: Duration::from_millis(20),
            buffer_capacity: 16,
            http_timeout: Duration::from_secs(2),
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(50),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: Some(tmp.path().to_path_buf()),
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
            spool_io_timeout: Duration::from_millis(250),
        };

        let start_at = Instant::now();
        let shipper = TelemetryShipper::start(
            &cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            warns.clone(),
            corr,
        )
        .unwrap();
        assert!(
            start_at.elapsed() < Duration::from_millis(200),
            "TelemetryShipper::start must never block on non-regular spool inputs"
        );

        shipper.enqueue_event(&make_record(
            LogLevel::Info,
            events::WORK_CLAIMED,
            "live-after-non-regular",
        ));

        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("shipper must deliver live events without blocking on FIFO/directory")
            .unwrap();
        shipper.shutdown_and_flush(Duration::from_secs(1)).await;

        let reqs = delivered.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].contains("live-after-non-regular"));

        let captured = warns.0.lock().unwrap();
        assert!(
            captured.iter().any(|r| {
                r.event == events::TELEMETRY_SHIP_DROPPED
                    && r.fields.get("reason") == Some(&json!("spool_non_regular_file"))
            }),
            "expected spool_non_regular_file warning"
        );

        // Non-regular paths must be preserved untouched (neither removed nor clobbered).
        assert!(fs::symlink_metadata(&paths.metrics_path).unwrap().is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            assert!(
                fs::symlink_metadata(&paths.events_path)
                    .unwrap()
                    .file_type()
                    .is_fifo(),
                "FIFO at events spool path must remain untouched"
            );
        }
    }

    #[tokio::test]
    async fn spool_bounds_stalled_startup_and_shutdown_io() {
        let tmp = tempfile::tempdir().unwrap();
        let corr = CorrelationContext {
            agent: "octo-agent-felipe[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-stalled-io".to_string(),
            ..Default::default()
        };

        // Part A: stalled startup spool load times out cleanly and shipper still delivers live events.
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

        let (open_release_tx, open_release_rx) = std::sync::mpsc::channel::<()>();
        let stalling_open = Arc::new(StallingSpoolIo {
            stall_open: Some(Mutex::new(Some(open_release_rx))),
            stall_write: None,
        });
        let startup_warns = Arc::new(CaptureSink::default());
        let startup_cfg = TelemetryShipperConfig {
            api_url: format!("http://{addr}"),
            ingest_token: None,
            batch_size: 1,
            flush_interval: Duration::from_millis(20),
            buffer_capacity: 16,
            http_timeout: Duration::from_secs(2),
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(50),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: Some(tmp.path().to_path_buf()),
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
            spool_io_timeout: Duration::from_millis(50),
        };

        let start_at = Instant::now();
        let shipper_startup = TelemetryShipper::start_with_spool_io(
            &startup_cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            startup_warns.clone(),
            corr.clone(),
            stalling_open,
        )
        .unwrap();
        assert!(
            start_at.elapsed() < Duration::from_millis(200),
            "TelemetryShipper::start must return immediately even when storage stalls"
        );

        shipper_startup.enqueue_event(&make_record(
            LogLevel::Info,
            events::PR_OPENED,
            "live-after-startup-stall",
        ));
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("shipper must proceed after startup spool I/O timeout")
            .unwrap();
        shipper_startup
            .shutdown_and_flush(Duration::from_millis(500))
            .await;
        let _ = open_release_tx.send(());

        {
            let reqs = delivered.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert!(reqs[0].contains("live-after-startup-stall"));
            let warns = startup_warns.0.lock().unwrap();
            assert!(
                warns.iter().any(|r| {
                    r.event == events::TELEMETRY_SHIP_DROPPED
                        && r.fields.get("reason") == Some(&json!("spool_io_timeout"))
                }),
                "expected spool_io_timeout warning on stalled startup load"
            );
        }

        // Part B: stalled shutdown persistence returns within bounded timeout without hanging.
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let (write_release_tx, write_release_rx) = std::sync::mpsc::channel::<()>();
        let stalling_write = Arc::new(StallingSpoolIo {
            stall_open: None,
            stall_write: Some(Mutex::new(Some(write_release_rx))),
        });
        let shutdown_warns = Arc::new(CaptureSink::default());
        let shutdown_cfg = TelemetryShipperConfig {
            api_url: format!("http://{dead_addr}"),
            spool_io_timeout: Duration::from_millis(50),
            ..startup_cfg
        };
        let shipper_shutdown = TelemetryShipper::start_with_spool_io(
            &shutdown_cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            shutdown_warns.clone(),
            corr,
            stalling_write,
        )
        .unwrap();
        shipper_shutdown.enqueue_event(&make_record(
            LogLevel::Info,
            events::WORK_CLAIMED,
            "stalled-shutdown-event",
        ));

        let shutdown_at = Instant::now();
        tokio::time::timeout(
            Duration::from_secs(1),
            shipper_shutdown.shutdown_and_flush(Duration::from_millis(250)),
        )
        .await
        .expect("shutdown_and_flush must return within bounded I/O budget when storage stalls");
        assert!(
            shutdown_at.elapsed() < Duration::from_millis(800),
            "shutdown_and_flush took too long ({:?})",
            shutdown_at.elapsed()
        );
        let _ = write_release_tx.send(());

        let warns = shutdown_warns.0.lock().unwrap();
        let timeout_warn = warns
            .iter()
            .find(|r| {
                r.event == events::TELEMETRY_SHIP_DROPPED
                    && r.fields.get("reason") == Some(&json!("spool_io_timeout"))
            })
            .expect("expected spool_io_timeout warning on stalled shutdown write");
        assert_eq!(timeout_warn.fields.get("dropped_events"), Some(&json!(1)));
    }

    #[tokio::test]
    async fn spool_preserves_original_file_on_read_error_before_first_record() {
        let tmp = tempfile::tempdir().unwrap();
        let corr = CorrelationContext {
            agent: "octo-agent-gabriela[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-eio-first".to_string(),
            ..Default::default()
        };
        let paths = SpoolPaths::new(tmp.path(), &corr.repo, &corr.agent);
        let original = make_record(LogLevel::Info, events::PR_OPENED, "unread-original");
        let original_disk = format!("{}\n", serde_json::to_string(&original).unwrap());
        fs::write(&paths.events_path, &original_disk).unwrap();

        // Case 1: API online — startup read fails before first record; original file must NOT be removed.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"accepted\":1,\"duplicates\":0,\"rejected\":0}",
                )
                .await
                .unwrap();
        });

        let warns = Arc::new(CaptureSink::default());
        let io_fail_first = Arc::new(InjectedReadErrorSpoolIo {
            events_path: paths.events_path.clone(),
            prefix: Vec::new(),
            error_msg: "injected EIO before first record".to_string(),
        });
        let cfg = TelemetryShipperConfig {
            api_url: format!("http://{addr}"),
            ingest_token: None,
            batch_size: 1,
            flush_interval: Duration::from_millis(20),
            buffer_capacity: 16,
            http_timeout: Duration::from_secs(2),
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(50),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: Some(tmp.path().to_path_buf()),
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
        };

        let shipper = TelemetryShipper::start_with_spool_io(
            &cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            warns.clone(),
            corr.clone(),
            io_fail_first,
        )
        .unwrap();
        shipper.enqueue_event(&make_record(
            LogLevel::Info,
            events::WORK_CLAIMED,
            "live-event",
        ));
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        shipper.shutdown_and_flush(Duration::from_secs(1)).await;

        assert_eq!(
            fs::read_to_string(&paths.events_path).unwrap(),
            original_disk,
            "original spool file must not be removed when read fails before first record"
        );
        assert!(
            warns.0.lock().unwrap().iter().any(|r| {
                r.event == events::TELEMETRY_SHIP_DROPPED
                    && r.fields.get("reason") == Some(&json!("spool_read_error"))
            }),
            "expected spool_read_error warning"
        );

        // Case 2: API offline — failed shutdown must NOT overwrite original spool file.
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let offline_warns = Arc::new(CaptureSink::default());
        let io_fail_first_offline = Arc::new(InjectedReadErrorSpoolIo {
            events_path: paths.events_path.clone(),
            prefix: Vec::new(),
            error_msg: "injected EIO before first record".to_string(),
        });
        let offline_cfg = TelemetryShipperConfig {
            api_url: format!("http://{dead_addr}"),
            ..cfg
        };
        let shipper_offline = TelemetryShipper::start_with_spool_io(
            &offline_cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            offline_warns.clone(),
            corr,
            io_fail_first_offline,
        )
        .unwrap();
        shipper_offline.enqueue_event(&make_record(
            LogLevel::Info,
            events::ISSUE_COMPLETED,
            "unsent-new-event",
        ));
        shipper_offline
            .shutdown_and_flush(Duration::from_secs(1))
            .await;

        assert_eq!(
            fs::read_to_string(&paths.events_path).unwrap(),
            original_disk,
            "failed shutdown must preserve original spool file instead of overwriting it"
        );
        assert!(
            offline_warns.0.lock().unwrap().iter().any(|r| {
                r.event == events::TELEMETRY_SHIP_DROPPED
                    && r.fields.get("reason") == Some(&json!("spool_write_skipped"))
            }),
            "expected spool_write_skipped warning when preserving incomplete spool"
        );
    }

    #[tokio::test]
    async fn spool_preserves_original_file_on_read_error_after_valid_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let corr = CorrelationContext {
            agent: "octo-agent-hector[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-eio-prefix".to_string(),
            ..Default::default()
        };
        let paths = SpoolPaths::new(tmp.path(), &corr.repo, &corr.agent);
        let rec1 = make_record(LogLevel::Info, events::WORK_CLAIMED, "prefix-record-1");
        let rec2 = make_record(LogLevel::Info, events::PR_OPENED, "unread-suffix-record-2");
        let rec1_line = format!("{}\n", serde_json::to_string(&rec1).unwrap());
        let rec2_line = format!("{}\n", serde_json::to_string(&rec2).unwrap());
        let full_disk = format!("{rec1_line}{rec2_line}");
        fs::write(&paths.events_path, &full_disk).unwrap();

        // Case 1: API online — valid prefix is delivered, yet original file containing suffix is preserved.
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

        let warns = Arc::new(CaptureSink::default());
        let io_fail_after_prefix = Arc::new(InjectedReadErrorSpoolIo {
            events_path: paths.events_path.clone(),
            prefix: rec1_line.as_bytes().to_vec(),
            error_msg: "injected EIO after valid prefix".to_string(),
        });
        let cfg = TelemetryShipperConfig {
            api_url: format!("http://{addr}"),
            ingest_token: None,
            batch_size: 10,
            flush_interval: Duration::from_millis(20),
            buffer_capacity: 16,
            http_timeout: Duration::from_secs(2),
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(50),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: Some(tmp.path().to_path_buf()),
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
        };

        let shipper = TelemetryShipper::start_with_spool_io(
            &cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            warns.clone(),
            corr.clone(),
            io_fail_after_prefix,
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("valid prefix before read error should still be delivered")
            .unwrap();
        shipper.shutdown_and_flush(Duration::from_secs(1)).await;

        {
            let reqs = delivered.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert!(reqs[0].contains(&rec1.event_id));
            assert!(!reqs[0].contains(&rec2.event_id));
        }
        assert_eq!(
            fs::read_to_string(&paths.events_path).unwrap(),
            full_disk,
            "delivering valid prefix must NOT delete original spool file containing unread suffix"
        );
        assert!(
            warns.0.lock().unwrap().iter().any(|r| {
                r.event == events::TELEMETRY_SHIP_DROPPED
                    && r.fields.get("reason") == Some(&json!("spool_read_error"))
            }),
            "expected spool_read_error warning"
        );

        // Case 2: API offline — failed shutdown must NOT replace original spool file with only prefix.
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let offline_warns = Arc::new(CaptureSink::default());
        let io_fail_after_prefix_offline = Arc::new(InjectedReadErrorSpoolIo {
            events_path: paths.events_path.clone(),
            prefix: rec1_line.as_bytes().to_vec(),
            error_msg: "injected EIO after valid prefix".to_string(),
        });
        let offline_cfg = TelemetryShipperConfig {
            api_url: format!("http://{dead_addr}"),
            ..cfg
        };
        let shipper_offline = TelemetryShipper::start_with_spool_io(
            &offline_cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            offline_warns.clone(),
            corr,
            io_fail_after_prefix_offline,
        )
        .unwrap();
        shipper_offline.enqueue_event(&make_record(
            LogLevel::Info,
            events::ISSUE_COMPLETED,
            "new-record-3",
        ));
        shipper_offline
            .shutdown_and_flush(Duration::from_secs(1))
            .await;

        assert_eq!(
            fs::read_to_string(&paths.events_path).unwrap(),
            full_disk,
            "failed shutdown after incomplete read must preserve original spool file with unread suffix"
        );
        assert!(
            offline_warns.0.lock().unwrap().iter().any(|r| {
                r.event == events::TELEMETRY_SHIP_DROPPED
                    && r.fields.get("reason") == Some(&json!("spool_write_skipped"))
            }),
            "expected spool_write_skipped warning"
        );
    }

    #[tokio::test]
    async fn spool_reclaims_interrupted_temp_files_and_keeps_total_storage_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let corr = CorrelationContext {
            agent: "octo-agent-isabel[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-stale-tmp".to_string(),
            ..Default::default()
        };
        let paths = SpoolPaths::new(tmp.path(), &corr.repo, &corr.agent);
        let other_paths = SpoolPaths::new(tmp.path(), &corr.repo, "octo-agent-javier[bot]");

        let sample_len = serde_json::to_string(&make_record(
            LogLevel::Info,
            events::PR_OPENED,
            "surviving-record",
        ))
        .unwrap()
        .len()
            + 1;
        let byte_cap = sample_len * 2 + 40;

        // Seed interrupted-write temp files: both the deterministic `.tmp` slot (simulating a
        // container PID-1 restart collision) and legacy `.tmp.<pid>.<seq>` orphans.
        let exact_tmp = spool_tmp_path(&paths.events_path);
        let events_file_name = paths
            .events_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap();
        let legacy_tmp_1 = tmp.path().join(format!(".{events_file_name}.tmp.1.0"));
        let legacy_tmp_2 = tmp.path().join(format!(".{events_file_name}.tmp.4242.7"));
        let other_pair_tmp = spool_tmp_path(&other_paths.events_path);

        fs::write(&exact_tmp, vec![b'x'; byte_cap]).unwrap();
        fs::write(&legacy_tmp_1, vec![b'y'; byte_cap]).unwrap();
        fs::write(&legacy_tmp_2, vec![b'z'; byte_cap]).unwrap();
        fs::write(&other_pair_tmp, b"unrelated-pair-tmp").unwrap();

        let warns = Arc::new(CaptureSink::default());
        let cfg = TelemetryShipperConfig {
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
            spool_max_bytes: byte_cap,
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
        };

        let shipper = TelemetryShipper::start(
            &cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            warns.clone(),
            corr.clone(),
        )
        .unwrap();
        let rec = make_record(LogLevel::Info, events::PR_OPENED, "surviving-record");
        let rec_id = rec.event_id.clone();
        shipper.enqueue_event(&rec);
        shipper.shutdown_and_flush(Duration::from_secs(2)).await;

        // Persistence must succeed without AlreadyExists errors.
        assert!(
            !warns.0.lock().unwrap().iter().any(|r| {
                r.event == events::TELEMETRY_SHIP_DROPPED
                    && r.fields.get("reason") == Some(&json!("spool_write_error"))
            }),
            "stale temp files must not block subsequent persistence"
        );
        let persisted = fs::read_to_string(&paths.events_path).unwrap();
        assert!(persisted.contains(&rec_id));

        // All stale temp files for this pair must be reclaimed; total pair storage stays <= byte_cap.
        assert!(!exact_tmp.exists(), "deterministic .tmp slot must be gone");
        assert!(!legacy_tmp_1.exists(), "legacy .tmp.1.0 must be reclaimed");
        assert!(
            !legacy_tmp_2.exists(),
            "legacy .tmp.4242.7 must be reclaimed"
        );
        assert!(
            other_pair_tmp.exists(),
            "temp file for an unrelated (repo, agent) pair must not be touched"
        );

        let pair_stem = spool_file_stem(&corr.repo, &corr.agent);
        let pair_total_bytes: u64 = fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.contains(&pair_stem))
            })
            .map(|entry| entry.metadata().unwrap().len())
            .sum();
        assert!(
            pair_total_bytes <= u64::try_from(byte_cap).unwrap(),
            "total spool storage for this pair ({pair_total_bytes}) must stay <= byte_cap ({byte_cap})"
        );

        // On Unix, a symlink planted at the deterministic `.tmp` slot must be refused safely.
        #[cfg(unix)]
        {
            let target_file = tmp.path().join("protected-target.txt");
            fs::write(&target_file, b"do-not-clobber").unwrap();
            std::os::unix::fs::symlink(&target_file, &exact_tmp).unwrap();

            let err = write_spool_file_atomic(&paths.events_path, &["{\"line\":1}\n"])
                .expect_err("symlink at temp slot must be rejected");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                fs::read_to_string(&target_file).unwrap(),
                "do-not-clobber",
                "symlink target must never be overwritten"
            );
        }
    }

    #[test]
    fn merge_spooled_front_preserves_chronological_push_eviction_and_replay_counts() {
        // Capacity 1: newer live non-milestone must replace older spooled non-milestone.
        let mut ev_buf = BoundedEventBuffer::new(1);
        let live_non = make_record(LogLevel::Info, events::PROMPT_RENDERED, "live-non");
        let live_non_id = live_non.event_id.clone();
        assert!(!ev_buf.push(live_non));
        let spooled_non = make_record(LogLevel::Info, events::PROMPT_RENDERED, "spooled-non");
        let (surviving, evicted) = ev_buf.merge_spooled_front(vec![spooled_non]);
        assert_eq!(surviving, 0);
        assert!(evicted);
        let drained = ev_buf.drain_all();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].event_id, live_non_id);

        // Capacity 1: older spooled milestone must survive over newer live non-milestone.
        let mut ms_buf = BoundedEventBuffer::new(1);
        assert!(!ms_buf.push(make_record(
            LogLevel::Info,
            events::PROMPT_RENDERED,
            "live-non"
        )));
        let spooled_ms = make_record(LogLevel::Info, events::PR_OPENED, "spooled-ms");
        let spooled_ms_id = spooled_ms.event_id.clone();
        let (surviving, evicted) = ms_buf.merge_spooled_front(vec![spooled_ms]);
        assert_eq!(surviving, 1);
        assert!(evicted);
        let drained = ms_buf.drain_all();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].event_id, spooled_ms_id);

        // Capacity 1: newer live milestone replaces older spooled milestone.
        let mut ms_vs_ms = BoundedEventBuffer::new(1);
        let live_ms = make_record(LogLevel::Info, events::ISSUE_COMPLETED, "live-ms");
        let live_ms_id = live_ms.event_id.clone();
        assert!(!ms_vs_ms.push(live_ms));
        let (surviving, evicted) = ms_vs_ms.merge_spooled_front(vec![make_record(
            LogLevel::Info,
            events::PR_OPENED,
            "spooled-ms",
        )]);
        assert_eq!(surviving, 0);
        assert!(evicted);
        let drained = ms_vs_ms.drain_all();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].event_id, live_ms_id);

        // Capacity 3: chronological order + milestone priority + exact surviving count.
        let mut multi = BoundedEventBuffer::new(3);
        let l1 = make_record(LogLevel::Info, events::PROMPT_RENDERED, "live-non-1");
        let l2 = make_record(LogLevel::Info, events::ISSUE_COMPLETED, "live-ms-1");
        let l1_id = l1.event_id.clone();
        let l2_id = l2.event_id.clone();
        multi.push(l1);
        multi.push(l2);
        let s1 = make_record(LogLevel::Info, events::PROMPT_RENDERED, "spooled-non-1");
        let s2 = make_record(LogLevel::Info, events::PR_OPENED, "spooled-ms-1");
        let s3 = make_record(LogLevel::Info, events::PROMPT_RENDERED, "spooled-non-2");
        let s2_id = s2.event_id.clone();
        let (surviving, evicted) = multi.merge_spooled_front(vec![s1, s2, s3]);
        assert_eq!(surviving, 1);
        assert!(evicted);
        let ids: Vec<String> = multi.drain_all().into_iter().map(|r| r.event_id).collect();
        assert_eq!(ids, vec![s2_id, l1_id, l2_id]);

        // Metrics capacity 1: newer live metric replaces older spooled metric.
        let mut met_buf = BoundedMetricBuffer::new(1);
        let mut live_labels = BTreeMap::new();
        live_labels.insert("tag".to_string(), "live-metric".to_string());
        let live_met =
            MetricRecord::counter(METRIC_STAGE_DURATION_MS, 2.0, live_labels, Utc::now());
        let live_met_id = live_met.event_id.clone();
        assert!(!met_buf.push(live_met));

        let mut spooled_labels = BTreeMap::new();
        spooled_labels.insert("tag".to_string(), "spooled-metric".to_string());
        let spooled_met =
            MetricRecord::counter(METRIC_STAGE_DURATION_MS, 1.0, spooled_labels, Utc::now());
        let (met_surviving, met_evicted) = met_buf.merge_spooled_front(vec![spooled_met]);
        assert_eq!(met_surviving, 0);
        assert!(met_evicted);
        let drained_met = met_buf.drain_all();
        assert_eq!(drained_met.len(), 1);
        assert_eq!(drained_met[0].event_id, live_met_id);
    }

    struct GatedOpenSpoolIo {
        gate_path: PathBuf,
        entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl SpoolIo for GatedOpenSpoolIo {
        fn open_regular_file(&self, path: &Path) -> Result<Box<dyn Read + Send>, SpoolOpenError> {
            if path == self.gate_path {
                if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
            OsSpoolIo.open_regular_file(path)
        }

        fn write_atomic(&self, path: &Path, lines: &[&str]) -> io::Result<()> {
            OsSpoolIo.write_atomic(path, lines)
        }

        fn remove_regular_file(&self, path: &Path) -> io::Result<()> {
            OsSpoolIo.remove_regular_file(path)
        }

        fn rename_regular_file(&self, from: &Path, to: &Path) -> io::Result<()> {
            OsSpoolIo.rename_regular_file(from, to)
        }

        fn list_replaying_files(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
            OsSpoolIo.list_replaying_files(path)
        }

        fn cleanup_stale_tmp_files(&self, path: &Path) {
            OsSpoolIo.cleanup_stale_tmp_files(path);
        }
    }

    #[tokio::test]
    async fn spool_delayed_startup_merge_preserves_normal_overflow_policy_and_replay_accounting() {
        let tmp = tempfile::tempdir().unwrap();

        // Part A: buffer_capacity = 1 — live non-milestone & live metric arrive while startup
        // spool load is paused; releasing the load must retain the newer live records (not the
        // older spooled records) and still clean up the consumed spool files once delivered.
        let corr_a = CorrelationContext {
            agent: "octo-agent-karen[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-delayed-merge-cap1".to_string(),
            ..Default::default()
        };
        let paths_a = SpoolPaths::new(tmp.path(), &corr_a.repo, &corr_a.agent);
        let spooled_ev_a = make_record(
            LogLevel::Info,
            events::PROMPT_RENDERED,
            "stale-spooled-non-milestone",
        );
        let spooled_ev_a_id = spooled_ev_a.event_id.clone();
        fs::write(
            &paths_a.events_path,
            format!("{}\n", serde_json::to_string(&spooled_ev_a).unwrap()),
        )
        .unwrap();

        let mut spooled_met_labels = BTreeMap::new();
        spooled_met_labels.insert("tag".to_string(), "stale-spooled-metric".to_string());
        let spooled_met_a = MetricRecord::counter(
            METRIC_STAGE_DURATION_MS,
            1.0,
            spooled_met_labels,
            Utc::now(),
        );
        let spooled_met_a_id = spooled_met_a.event_id.clone();
        fs::write(
            &paths_a.metrics_path,
            format!("{}\n", serde_json::to_string(&spooled_met_a).unwrap()),
        )
        .unwrap();

        let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        let delivered_a = Arc::new(Mutex::new(Vec::<String>::new()));
        let delivered_a_srv = delivered_a.clone();
        let server_a = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener_a.accept().await.unwrap();
                let mut buf = vec![0u8; 16384];
                let n = socket.read(&mut buf).await.unwrap();
                delivered_a_srv
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_string());
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"accepted\":1,\"duplicates\":0,\"rejected\":0}",
                    )
                    .await
                    .unwrap();
            }
        });

        let (gate_a_notify, gate_a_wait) = std::sync::mpsc::channel();
        let (release_a_send, release_a_wait) = std::sync::mpsc::channel();
        let gated_io_a = Arc::new(GatedOpenSpoolIo {
            gate_path: paths_a.events_path.clone(),
            entered_tx: Mutex::new(Some(gate_a_notify)),
            release_rx: Mutex::new(Some(release_a_wait)),
        });

        let cfg_a = TelemetryShipperConfig {
            api_url: format!("http://{addr_a}"),
            ingest_token: None,
            batch_size: 1,
            flush_interval: Duration::from_millis(20),
            buffer_capacity: 1,
            http_timeout: Duration::from_secs(2),
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(50),
            drop_warning_interval: Duration::from_secs(60),
            spool_dir: Some(tmp.path().to_path_buf()),
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
            spool_io_timeout: Duration::from_secs(5),
        };
        let shipper_a = TelemetryShipper::start_with_spool_io(
            &cfg_a,
            Arc::new(RwLock::new(SecretRedactor::new())),
            Arc::new(CaptureSink::default()),
            corr_a,
            gated_io_a,
        )
        .unwrap();

        tokio::task::spawn_blocking(move || {
            gate_a_wait
                .recv_timeout(Duration::from_secs(2))
                .expect("startup spool loader should reach gate");
        })
        .await
        .unwrap();

        let live_ev_a = make_record(
            LogLevel::Info,
            events::PROMPT_RENDERED,
            "fresh-live-non-milestone",
        );
        let live_ev_a_id = live_ev_a.event_id.clone();
        shipper_a.enqueue_event(&live_ev_a);

        let mut live_met_labels = BTreeMap::new();
        live_met_labels.insert("tag".to_string(), "fresh-live-metric".to_string());
        let live_met_a =
            MetricRecord::counter(METRIC_STAGE_DURATION_MS, 2.0, live_met_labels, Utc::now());
        let live_met_a_id = live_met_a.event_id.clone();
        shipper_a.enqueue_metric(&live_met_a);

        release_a_send.send(()).unwrap();

        tokio::time::timeout(Duration::from_secs(3), server_a)
            .await
            .expect("shipper should deliver retained live event and metric after merge")
            .unwrap();

        let cleanup_deadline = Instant::now() + Duration::from_secs(2);
        while (!list_replaying_files_in_dir(&paths_a.events_path)
            .unwrap()
            .is_empty()
            || !list_replaying_files_in_dir(&paths_a.metrics_path)
                .unwrap()
                .is_empty())
            && Instant::now() < cleanup_deadline
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        shipper_a.shutdown_and_flush(Duration::from_secs(1)).await;

        {
            let reqs = delivered_a.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            let ev_req = reqs
                .iter()
                .find(|r| r.starts_with("POST /v1/ingest/events "))
                .expect("events request");
            assert!(ev_req.contains(&live_ev_a_id));
            assert!(!ev_req.contains(&spooled_ev_a_id));

            let met_req = reqs
                .iter()
                .find(|r| r.starts_with("POST /v1/ingest/metrics "))
                .expect("metrics request");
            assert!(met_req.contains(&live_met_a_id));
            assert!(!met_req.contains(&spooled_met_a_id));
        }
        assert!(!paths_a.events_path.exists());
        assert!(!paths_a.metrics_path.exists());
        assert_eq!(
            list_replaying_files_in_dir(&paths_a.events_path).unwrap(),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            list_replaying_files_in_dir(&paths_a.metrics_path).unwrap(),
            Vec::<PathBuf>::new()
        );

        // Part B: buffer_capacity = 2, batch_size = 1 — spooled [non-milestone, milestone]
        // merged with buffered [live-non-milestone] must retain [spooled-milestone, live-non]
        // in chronological order and set surviving spooled count = 1 so delivering batch 1
        // clears the isolated spool even when batch 2 fails with HTTP 500.
        let corr_b = CorrelationContext {
            agent: "octo-agent-luis[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-delayed-merge-cap2".to_string(),
            ..Default::default()
        };
        let paths_b = SpoolPaths::new(tmp.path(), &corr_b.repo, &corr_b.agent);
        let spooled_non_b = make_record(
            LogLevel::Info,
            events::PROMPT_RENDERED,
            "evicted-spooled-non-milestone",
        );
        let spooled_ms_b = make_record(LogLevel::Info, events::PR_OPENED, "retained-spooled-ms");
        let spooled_ms_b_id = spooled_ms_b.event_id.clone();
        fs::write(
            &paths_b.events_path,
            format!(
                "{}\n{}\n",
                serde_json::to_string(&spooled_non_b).unwrap(),
                serde_json::to_string(&spooled_ms_b).unwrap()
            ),
        )
        .unwrap();

        let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();
        let requests_b = Arc::new(Mutex::new(Vec::<String>::new()));
        let requests_b_srv = requests_b.clone();
        let batch2_seen = Arc::new(tokio::sync::Notify::new());
        let batch2_seen_srv = batch2_seen.clone();
        let server_b = tokio::spawn(async move {
            // Batch 1 -> 200 OK (spooled milestone); Batch 2 -> 500 (live non-milestone).
            for idx in 0..2 {
                let (mut socket, _) = listener_b.accept().await.unwrap();
                let mut buf = vec![0u8; 16384];
                let n = socket.read(&mut buf).await.unwrap();
                requests_b_srv
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_string());
                if idx == 0 {
                    socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"accepted\":1,\"duplicates\":0,\"rejected\":0}",
                        )
                        .await
                        .unwrap();
                } else {
                    socket
                        .write_all(
                            b"HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                        )
                        .await
                        .unwrap();
                    batch2_seen_srv.notify_one();
                }
            }
        });

        let (milestone_entered_notify, milestone_entered_wait) = std::sync::mpsc::channel();
        let (milestone_release_send, milestone_release_wait) = std::sync::mpsc::channel();
        let gated_io_b = Arc::new(GatedOpenSpoolIo {
            gate_path: paths_b.events_path.clone(),
            entered_tx: Mutex::new(Some(milestone_entered_notify)),
            release_rx: Mutex::new(Some(milestone_release_wait)),
        });

        let cfg_b = TelemetryShipperConfig {
            api_url: format!("http://{addr_b}"),
            batch_size: 1,
            buffer_capacity: 2,
            initial_backoff: Duration::from_secs(30),
            max_backoff: Duration::from_secs(30),
            ..cfg_a
        };
        let shipper_b = TelemetryShipper::start_with_spool_io(
            &cfg_b,
            Arc::new(RwLock::new(SecretRedactor::new())),
            Arc::new(CaptureSink::default()),
            corr_b,
            gated_io_b,
        )
        .unwrap();

        tokio::task::spawn_blocking(move || {
            milestone_entered_wait
                .recv_timeout(Duration::from_secs(2))
                .expect("startup spool loader should reach gate");
        })
        .await
        .unwrap();

        let live_non_b = make_record(
            LogLevel::Info,
            events::PROMPT_RENDERED,
            "retained-live-non-milestone",
        );
        let live_non_b_id = live_non_b.event_id.clone();
        shipper_b.enqueue_event(&live_non_b);
        milestone_release_send.send(()).unwrap();

        tokio::time::timeout(Duration::from_secs(3), batch2_seen.notified())
            .await
            .expect("server should observe both batches in chronological order");
        tokio::time::timeout(Duration::from_secs(2), server_b)
            .await
            .unwrap()
            .unwrap();

        // Because surviving_spooled was accurately 1, delivering batch 1 must have already
        // cleared the isolated `.replaying` spool file even though batch 2 failed with 500.
        assert!(
            list_replaying_files_in_dir(&paths_b.events_path)
                .unwrap()
                .is_empty(),
            "isolated spool should be cleared immediately after the 1 surviving spooled record is delivered"
        );

        // Shut down with server closed -> remaining unsent live record is persisted cleanly.
        shipper_b.shutdown_and_flush(Duration::from_secs(1)).await;

        let reqs_b = requests_b.lock().unwrap();
        assert_eq!(reqs_b.len(), 2);
        assert!(
            reqs_b[0].contains(&spooled_ms_b_id),
            "batch 1 must be the retained spooled milestone in chronological order"
        );
        assert!(
            reqs_b[1].contains(&live_non_b_id),
            "batch 2 must be the retained live record"
        );

        let persisted_b = fs::read_to_string(&paths_b.events_path)
            .expect("unsent live record should persist on shutdown");
        assert!(persisted_b.contains(&live_non_b_id));
        assert!(!persisted_b.contains(&spooled_ms_b_id));
        assert!(!persisted_b.contains(&spooled_non_b.event_id));
    }

    struct StallingCleanupSpoolIo {
        started_tx: std::sync::mpsc::Sender<PathBuf>,
        release_rx: Mutex<std::sync::mpsc::Receiver<()>>,
        finished_tx: std::sync::mpsc::Sender<PathBuf>,
    }

    impl SpoolIo for StallingCleanupSpoolIo {
        fn open_regular_file(&self, path: &Path) -> Result<Box<dyn Read + Send>, SpoolOpenError> {
            OsSpoolIo.open_regular_file(path)
        }

        fn write_atomic(&self, path: &Path, lines: &[&str]) -> io::Result<()> {
            OsSpoolIo.write_atomic(path, lines)
        }

        fn remove_regular_file(&self, path: &Path) -> io::Result<()> {
            let _ = self.started_tx.send(path.to_path_buf());
            {
                let rx = self.release_rx.lock().unwrap();
                let _ = rx.recv();
            }
            let res = OsSpoolIo.remove_regular_file(path);
            let _ = self.finished_tx.send(path.to_path_buf());
            res
        }

        fn rename_regular_file(&self, from: &Path, to: &Path) -> io::Result<()> {
            OsSpoolIo.rename_regular_file(from, to)
        }

        fn list_replaying_files(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
            OsSpoolIo.list_replaying_files(path)
        }

        fn cleanup_stale_tmp_files(&self, path: &Path) {
            OsSpoolIo.cleanup_stale_tmp_files(path);
        }
    }

    #[tokio::test]
    async fn spool_stalled_cleanup_cannot_remove_newer_shutdown_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let corr = CorrelationContext {
            agent: "octo-agent-mateo[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-stalled-cleanup-race".to_string(),
            ..Default::default()
        };
        let paths = SpoolPaths::new(tmp.path(), &corr.repo, &corr.agent);

        // Seed Generation 0 spool files on disk.
        let ev_gen0 = make_record(LogLevel::Info, events::WORK_CLAIMED, "gen0-event");
        let ev_gen0_id = ev_gen0.event_id.clone();
        fs::write(
            &paths.events_path,
            format!("{}\n", serde_json::to_string(&ev_gen0).unwrap()),
        )
        .unwrap();

        let mut met0_labels = BTreeMap::new();
        met0_labels.insert("gen".to_string(), "gen0-metric".to_string());
        let met_gen0 =
            MetricRecord::counter(METRIC_STAGE_DURATION_MS, 10.0, met0_labels, Utc::now());
        let met_gen0_id = met_gen0.event_id.clone();
        fs::write(
            &paths.metrics_path,
            format!("{}\n", serde_json::to_string(&met_gen0).unwrap()),
        )
        .unwrap();

        // Mock server accepts Generation 0 events and metrics, then closes so later sends fail.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 16384];
                let _ = socket.read(&mut buf).await;
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"accepted\":1,\"duplicates\":0,\"rejected\":0}",
                    )
                    .await
                    .unwrap();
            }
            drop(listener);
        });

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let stalling_cleanup = Arc::new(StallingCleanupSpoolIo {
            started_tx,
            release_rx: Mutex::new(release_rx),
            finished_tx,
        });

        let warns = Arc::new(CaptureSink::default());
        let cfg = TelemetryShipperConfig {
            api_url: format!("http://{addr}"),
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
            // Must be generous enough for real `OsSpoolIo` startup reads and shutdown
            // `fsync` + atomic renames on loaded CI runners while still bounding the two
            // intentionally stalled cleanup calls below.
            spool_io_timeout: Duration::from_secs(1),
        };

        let shipper = TelemetryShipper::start_with_spool_io(
            &cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            warns.clone(),
            corr.clone(),
            stalling_cleanup,
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server should accept generation-0 replay")
            .unwrap();

        // Wait until BOTH detached cleanup threads (events and metrics) are stalled inside
        // `remove_regular_file`, and confirm the bounded timeout warnings were emitted so
        // the worker has resumed.
        let stalled_paths = tokio::task::spawn_blocking(move || {
            let p1 = started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("events cleanup thread should stall");
            let p2 = started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("metrics cleanup thread should stall");
            vec![p1, p2]
        })
        .await
        .unwrap();

        let warn_deadline = Instant::now() + Duration::from_secs(5);
        while warns
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|r| {
                r.event == events::TELEMETRY_SHIP_DROPPED
                    && r.fields.get("reason") == Some(&json!("spool_io_timeout"))
            })
            .count()
            < 2
            && Instant::now() < warn_deadline
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let timeout_warn_count = warns
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|r| {
                r.event == events::TELEMETRY_SHIP_DROPPED
                    && r.fields.get("reason") == Some(&json!("spool_io_timeout"))
            })
            .count();
        assert_eq!(
            timeout_warn_count, 2,
            "both stalled events and metrics cleanup calls should time out and warn"
        );
        assert!(
            stalled_paths
                .iter()
                .all(|p| p != &paths.events_path && p != &paths.metrics_path),
            "cleanup must target isolated .replaying.* paths, never the primary spool paths"
        );

        // While both cleanup threads are STILL stalled, enqueue Generation 1 records and
        // persist them via shutdown_and_flush (API is now offline).
        let ev_gen1 = make_record(LogLevel::Info, events::PR_OPENED, "gen1-event");
        let ev_gen1_id = ev_gen1.event_id.clone();
        shipper.enqueue_event(&ev_gen1);

        let mut met1_labels = BTreeMap::new();
        met1_labels.insert("gen".to_string(), "gen1-metric".to_string());
        let met_gen1 =
            MetricRecord::counter(METRIC_STAGE_DURATION_MS, 20.0, met1_labels, Utc::now());
        let met_gen1_id = met_gen1.event_id.clone();
        shipper.enqueue_metric(&met_gen1);

        tokio::time::timeout(
            Duration::from_secs(5),
            shipper.shutdown_and_flush(Duration::from_secs(3)),
        )
        .await
        .expect("shutdown persistence must not block on stalled cleanup threads");

        let post_shutdown_timeout_warns = warns
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|r| {
                r.event == events::TELEMETRY_SHIP_DROPPED
                    && r.fields.get("reason") == Some(&json!("spool_io_timeout"))
            })
            .count();
        assert_eq!(
            post_shutdown_timeout_warns, 2,
            "shutdown spool persistence should complete within spool_io_timeout without timing out"
        );

        // Now release BOTH old cleanup threads and wait for them to execute actual deletions.
        release_tx.send(()).unwrap();
        release_tx.send(()).unwrap();
        tokio::task::spawn_blocking(move || {
            finished_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("first cleanup thread should complete");
            finished_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("second cleanup thread should complete");
        })
        .await
        .unwrap();

        // Generation 1 spool files must remain intact on disk while Generation 0 retired
        // files have been deleted.
        let ev_disk = fs::read_to_string(&paths.events_path)
            .expect("newer events generation must remain on disk after stalled cleanup finishes");
        assert!(ev_disk.contains(&ev_gen1_id));
        assert!(!ev_disk.contains(&ev_gen0_id));

        let met_disk = fs::read_to_string(&paths.metrics_path)
            .expect("newer metrics generation must remain on disk after stalled cleanup finishes");
        assert!(met_disk.contains(&met_gen1_id));
        assert!(!met_disk.contains(&met_gen0_id));

        assert!(
            list_replaying_files_in_dir(&paths.events_path)
                .unwrap()
                .is_empty(),
            "released cleanup should remove the retired generation-0 events file"
        );
        assert!(
            list_replaying_files_in_dir(&paths.metrics_path)
                .unwrap()
                .is_empty(),
            "released cleanup should remove the retired generation-0 metrics file"
        );

        // Also verify crash-recovery when only an isolated `.replaying` file exists on disk
        // (e.g., process crashed after startup isolation and before delivery/shutdown).
        let isolated_events = spool_replaying_path(&paths.events_path);
        fs::rename(&paths.events_path, &isolated_events).unwrap();
        fs::remove_file(&paths.metrics_path).unwrap();

        let recovery_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let recovery_addr = recovery_listener.local_addr().unwrap();
        let recovered = Arc::new(Mutex::new(Vec::<String>::new()));
        let recovered_srv = recovered.clone();
        let recovery_server = tokio::spawn(async move {
            let (mut socket, _) = recovery_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = socket.read(&mut buf).await.unwrap();
            recovered_srv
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

        let recovery_cfg = TelemetryShipperConfig {
            api_url: format!("http://{recovery_addr}"),
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
            ..cfg
        };
        let shipper_recovery = TelemetryShipper::start(
            &recovery_cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            Arc::new(CaptureSink::default()),
            corr,
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(3), recovery_server)
            .await
            .expect("restarted shipper must recover and replay isolated .replaying spool")
            .unwrap();
        shipper_recovery
            .shutdown_and_flush(Duration::from_secs(1))
            .await;

        let reqs = recovered.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].contains(&ev_gen1_id));
        assert_eq!(
            list_replaying_files_in_dir(&paths.events_path).unwrap(),
            Vec::<PathBuf>::new()
        );
    }

    struct FailingListSpoolIo {
        error_msg: String,
    }

    impl SpoolIo for FailingListSpoolIo {
        fn open_regular_file(&self, path: &Path) -> Result<Box<dyn Read + Send>, SpoolOpenError> {
            OsSpoolIo.open_regular_file(path)
        }

        fn write_atomic(&self, path: &Path, lines: &[&str]) -> io::Result<()> {
            OsSpoolIo.write_atomic(path, lines)
        }

        fn remove_regular_file(&self, path: &Path) -> io::Result<()> {
            OsSpoolIo.remove_regular_file(path)
        }

        fn rename_regular_file(&self, from: &Path, to: &Path) -> io::Result<()> {
            OsSpoolIo.rename_regular_file(from, to)
        }

        fn list_replaying_files(&self, _path: &Path) -> io::Result<Vec<PathBuf>> {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                self.error_msg.clone(),
            ))
        }

        fn cleanup_stale_tmp_files(&self, path: &Path) {
            OsSpoolIo.cleanup_stale_tmp_files(path);
        }
    }

    #[tokio::test]
    async fn spool_preserves_isolated_generation_when_replay_discovery_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let corr = CorrelationContext {
            agent: "octo-agent-natalia[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-list-error".to_string(),
            ..Default::default()
        };
        let paths = SpoolPaths::new(tmp.path(), &corr.repo, &corr.agent);

        // Verify `list_replaying_files_in_dir` treats missing/non-directory parents as empty,
        // and propagates genuine enumeration failures.
        let missing_paths = SpoolPaths::new(&tmp.path().join("does-not-exist"), "octo/demo", "a");
        assert_eq!(
            list_replaying_files_in_dir(&missing_paths.events_path).unwrap(),
            Vec::<PathBuf>::new()
        );
        let blocking_file = tmp.path().join("regular-file-parent");
        fs::write(&blocking_file, b"not-a-dir").unwrap();
        let non_dir_paths = SpoolPaths::new(&blocking_file, "octo/demo", "a");
        assert_eq!(
            list_replaying_files_in_dir(&non_dir_paths.events_path).unwrap(),
            Vec::<PathBuf>::new()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let unreadable_dir = tmp.path().join("unreadable-dir");
            fs::create_dir(&unreadable_dir).unwrap();
            fs::set_permissions(&unreadable_dir, fs::Permissions::from_mode(0o000)).unwrap();
            let raw_read_denied = fs::read_dir(&unreadable_dir).is_err();
            let unreadable_paths = SpoolPaths::new(&unreadable_dir, "octo/demo", "a");
            let list_result = list_replaying_files_in_dir(&unreadable_paths.events_path);
            fs::set_permissions(&unreadable_dir, fs::Permissions::from_mode(0o700)).unwrap();
            if raw_read_denied {
                let err =
                    list_result.expect_err("unreadable spool_dir must propagate read_dir error");
                assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            }
        }

        // Seed ONLY isolated replay files (simulating a previous runner crash after isolation,
        // leaving the primary spool paths absent).
        let isolated_ev = make_record(LogLevel::Info, events::PR_OPENED, "isolated-gen0-event");
        let isolated_ev_id = isolated_ev.event_id.clone();
        let isolated_ev_line = format!("{}\n", serde_json::to_string(&isolated_ev).unwrap());
        let isolated_ev_path = spool_replaying_path(&paths.events_path);
        fs::write(&isolated_ev_path, &isolated_ev_line).unwrap();

        let mut isolated_met_labels = BTreeMap::new();
        isolated_met_labels.insert("gen".to_string(), "isolated-gen0-metric".to_string());
        let isolated_met = MetricRecord::counter(
            METRIC_STAGE_DURATION_MS,
            42.0,
            isolated_met_labels,
            Utc::now(),
        );
        let isolated_met_id = isolated_met.event_id.clone();
        let isolated_met_line = format!("{}\n", serde_json::to_string(&isolated_met).unwrap());
        let isolated_met_path = spool_replaying_path(&paths.metrics_path);
        fs::write(&isolated_met_path, &isolated_met_line).unwrap();

        // Step 1: Transient replay discovery failure while API is offline.
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let offline_warns = Arc::new(CaptureSink::default());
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
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
        };
        let failing_list_io = Arc::new(FailingListSpoolIo {
            error_msg: "injected transient read_dir failure".to_string(),
        });
        let shipper_offline = TelemetryShipper::start_with_spool_io(
            &offline_cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            offline_warns.clone(),
            corr.clone(),
            failing_list_io,
        )
        .unwrap();

        // Enqueue new live records and shut down while offline. Because replay discovery failed
        // (PreservedIncomplete), shutdown must NOT write a new primary that would supersede and
        // delete the unread isolated generation on the next restart.
        shipper_offline.enqueue_event(&make_record(
            LogLevel::Info,
            events::WORK_CLAIMED,
            "live-during-list-error",
        ));
        let mut live_met_labels = BTreeMap::new();
        live_met_labels.insert("gen".to_string(), "live-during-list-error".to_string());
        shipper_offline.enqueue_metric(&MetricRecord::counter(
            METRIC_STAGE_DURATION_MS,
            7.0,
            live_met_labels,
            Utc::now(),
        ));
        shipper_offline
            .shutdown_and_flush(Duration::from_secs(2))
            .await;

        assert!(
            !paths.events_path.exists(),
            "offline shutdown after failed replay discovery must not create a new primary events spool"
        );
        assert!(
            !paths.metrics_path.exists(),
            "offline shutdown after failed replay discovery must not create a new primary metrics spool"
        );
        assert_eq!(
            fs::read_to_string(&isolated_ev_path).unwrap(),
            isolated_ev_line,
            "unread isolated events generation must remain intact"
        );
        assert_eq!(
            fs::read_to_string(&isolated_met_path).unwrap(),
            isolated_met_line,
            "unread isolated metrics generation must remain intact"
        );

        {
            let warns = offline_warns.0.lock().unwrap();
            assert_eq!(
                warns
                    .iter()
                    .filter(|r| {
                        r.event == events::TELEMETRY_SHIP_DROPPED
                            && r.fields.get("reason") == Some(&json!("spool_list_error"))
                    })
                    .count(),
                2,
                "expected spool_list_error warnings for both events and metrics"
            );
            assert_eq!(
                warns
                    .iter()
                    .filter(|r| {
                        r.event == events::TELEMETRY_SHIP_DROPPED
                            && r.fields.get("reason") == Some(&json!("spool_write_skipped"))
                    })
                    .count(),
                2,
                "expected spool_write_skipped warnings on shutdown for both events and metrics"
            );
        }

        // Step 2: Directory listing and API recover — unread isolated generation must be replayed.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let delivered = Arc::new(Mutex::new(Vec::<String>::new()));
        let delivered_srv = delivered.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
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
            }
        });

        let recovery_cfg = TelemetryShipperConfig {
            api_url: format!("http://{addr}"),
            ..offline_cfg
        };
        let shipper_recovery = TelemetryShipper::start(
            &recovery_cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            Arc::new(CaptureSink::default()),
            corr,
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect(
                "isolated events and metrics must be recovered and delivered once listing succeeds",
            )
            .unwrap();
        shipper_recovery
            .shutdown_and_flush(Duration::from_secs(1))
            .await;

        let reqs = delivered.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let ev_req = reqs
            .iter()
            .find(|r| r.starts_with("POST /v1/ingest/events "))
            .expect("recovered events request");
        assert!(ev_req.contains(&isolated_ev_id));
        let met_req = reqs
            .iter()
            .find(|r| r.starts_with("POST /v1/ingest/metrics "))
            .expect("recovered metrics request");
        assert!(met_req.contains(&isolated_met_id));

        assert!(!paths.events_path.exists());
        assert!(!paths.metrics_path.exists());
        assert_eq!(
            list_replaying_files_in_dir(&paths.events_path).unwrap(),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            list_replaying_files_in_dir(&paths.metrics_path).unwrap(),
            Vec::<PathBuf>::new()
        );
    }

    struct FailingRemoveSpoolIo {
        error_msg: String,
    }

    impl SpoolIo for FailingRemoveSpoolIo {
        fn open_regular_file(&self, path: &Path) -> Result<Box<dyn Read + Send>, SpoolOpenError> {
            OsSpoolIo.open_regular_file(path)
        }

        fn write_atomic(&self, path: &Path, lines: &[&str]) -> io::Result<()> {
            OsSpoolIo.write_atomic(path, lines)
        }

        fn remove_regular_file(&self, _path: &Path) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                self.error_msg.clone(),
            ))
        }

        fn rename_regular_file(&self, from: &Path, to: &Path) -> io::Result<()> {
            OsSpoolIo.rename_regular_file(from, to)
        }

        fn list_replaying_files(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
            OsSpoolIo.list_replaying_files(path)
        }

        fn cleanup_stale_tmp_files(&self, path: &Path) {
            OsSpoolIo.cleanup_stale_tmp_files(path);
        }
    }

    #[tokio::test]
    async fn spool_bounds_aggregate_storage_across_restarts_when_removals_fail() {
        let tmp = tempfile::tempdir().unwrap();
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let corr = CorrelationContext {
            agent: "octo-agent-oscar[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-remove-fail-bound".to_string(),
            ..Default::default()
        };
        let paths = SpoolPaths::new(tmp.path(), &corr.repo, &corr.agent);
        let pair_stem = spool_file_stem(&corr.repo, &corr.agent);

        let sample_ev_len = serde_json::to_string(&make_record(
            LogLevel::Info,
            events::PR_OPENED,
            "milestone-restart-9",
        ))
        .unwrap()
        .len()
            + 1;
        let byte_cap = sample_ev_len * 2 + 40;

        let base_cfg = TelemetryShipperConfig {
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
            spool_max_bytes: byte_cap,
            spool_io_timeout: DEFAULT_SPOOL_IO_TIMEOUT,
        };

        let mut last_milestone_id = String::new();
        // Simulate 5 consecutive offline restarts where writes and renames succeed but every
        // `remove_regular_file` fails. Total pair files and aggregate bytes must stay strictly
        // bounded (at most primary + 1 deterministic `.replaying` slot per endpoint).
        for restart in 0..5 {
            let warns = Arc::new(CaptureSink::default());
            let failing_remove_io = Arc::new(FailingRemoveSpoolIo {
                error_msg: format!("injected remove failure on restart {restart}"),
            });
            let shipper = TelemetryShipper::start_with_spool_io(
                &base_cfg,
                Arc::new(RwLock::new(SecretRedactor::new())),
                warns.clone(),
                corr.clone(),
                failing_remove_io,
            )
            .unwrap();

            let ms = make_record(
                LogLevel::Info,
                events::PR_OPENED,
                &format!("milestone-restart-{restart}"),
            );
            last_milestone_id.clone_from(&ms.event_id);
            shipper.enqueue_event(&ms);
            shipper.enqueue_event(&make_record(
                LogLevel::Info,
                events::PROMPT_RENDERED,
                &format!("non-ms-restart-{restart}"),
            ));
            let mut met_labels = BTreeMap::new();
            met_labels.insert("restart".to_string(), restart.to_string());
            shipper.enqueue_metric(&MetricRecord::counter(
                METRIC_STAGE_DURATION_MS,
                f64::from(restart + 1),
                met_labels,
                Utc::now(),
            ));
            shipper.shutdown_and_flush(Duration::from_secs(2)).await;

            // Every restart after the first attempts to remove the retired replay slot and must
            // report `spool_remove_error` rather than silently swallowing it.
            if restart >= 1 {
                let remove_warns = warns
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| {
                        r.event == events::TELEMETRY_SHIP_DROPPED
                            && r.fields.get("reason") == Some(&json!("spool_remove_error"))
                    })
                    .count();
                assert!(
                    remove_warns >= 2,
                    "restart {restart} should report spool_remove_error for both events and metrics (got {remove_warns})"
                );
            }

            let mut ev_files = 0usize;
            let mut ev_bytes = 0u64;
            let mut met_files = 0usize;
            let mut met_bytes = 0u64;
            for entry in fs::read_dir(tmp.path()).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.contains(&pair_stem) {
                    continue;
                }
                let size = entry.metadata().unwrap().len();
                if name.contains(".events.ndjson") {
                    ev_files += 1;
                    ev_bytes += size;
                } else if name.contains(".metrics.ndjson") {
                    met_files += 1;
                    met_bytes += size;
                }
            }
            assert!(
                ev_files <= 2,
                "restart {restart}: events spool file count ({ev_files}) must stay <= 2 (primary + 1 replay slot)"
            );
            assert!(
                met_files <= 2,
                "restart {restart}: metrics spool file count ({met_files}) must stay <= 2 (primary + 1 replay slot)"
            );
            let max_aggregate = u64::try_from(byte_cap).unwrap() * 2;
            assert!(
                ev_bytes <= max_aggregate,
                "restart {restart}: aggregate events spool bytes ({ev_bytes}) must stay <= {max_aggregate}"
            );
            assert!(
                met_bytes <= max_aggregate,
                "restart {restart}: aggregate metrics spool bytes ({met_bytes}) must stay <= {max_aggregate}"
            );
        }

        // Also verify startup reclamation reports `spool_remove_error` when a stale legacy
        // `.replaying.<pid>.<seq>` file cannot be deleted alongside an active primary.
        let legacy_name = format!(
            "{}99999.1",
            spool_replaying_legacy_prefix(&paths.events_path)
        );
        let legacy_path = tmp.path().join(legacy_name);
        fs::write(&legacy_path, b"{\"legacy\":true}\n").unwrap();

        let legacy_warns = Arc::new(CaptureSink::default());
        let shipper_legacy = TelemetryShipper::start_with_spool_io(
            &base_cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            legacy_warns.clone(),
            corr.clone(),
            Arc::new(FailingRemoveSpoolIo {
                error_msg: "injected legacy stale remove failure".to_string(),
            }),
        )
        .unwrap();
        shipper_legacy
            .shutdown_and_flush(Duration::from_secs(2))
            .await;
        assert!(
            legacy_warns.0.lock().unwrap().iter().any(|r| {
                r.event == events::TELEMETRY_SHIP_DROPPED
                    && r.fields.get("reason") == Some(&json!("spool_remove_error"))
                    && r.fields
                        .get("error")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| s.contains("injected legacy stale remove failure"))
            }),
            "startup failure removing stale legacy replay file must emit spool_remove_error"
        );

        // Clean recovery once API and removals succeed: latest milestones replay and all files
        // (including the legacy orphan) are reclaimed cleanly.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let delivered = Arc::new(Mutex::new(Vec::<String>::new()));
        let delivered_srv = delivered.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 16384];
                let n = socket.read(&mut buf).await.unwrap();
                delivered_srv
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_string());
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"accepted\":2,\"duplicates\":0,\"rejected\":0}",
                    )
                    .await
                    .unwrap();
            }
        });

        let recovery_cfg = TelemetryShipperConfig {
            api_url: format!("http://{addr}"),
            ..base_cfg
        };
        let shipper_online = TelemetryShipper::start(
            &recovery_cfg,
            Arc::new(RwLock::new(SecretRedactor::new())),
            Arc::new(CaptureSink::default()),
            corr,
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("surviving spooled milestones and metrics should replay once API returns")
            .unwrap();
        shipper_online
            .shutdown_and_flush(Duration::from_secs(1))
            .await;

        let reqs = delivered.lock().unwrap();
        assert!(
            reqs.iter().any(|r| r.contains(&last_milestone_id)),
            "most recent milestone should survive bounded multi-restart outage"
        );
        assert!(!paths.events_path.exists());
        assert!(!paths.metrics_path.exists());
        assert!(!legacy_path.exists());
        assert_eq!(
            list_replaying_files_in_dir(&paths.events_path).unwrap(),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            list_replaying_files_in_dir(&paths.metrics_path).unwrap(),
            Vec::<PathBuf>::new()
        );
    }
}
