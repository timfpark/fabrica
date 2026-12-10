use fabrica_core::config::{MetricsSink, ObservabilityConfig};
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry::{MetricKind, MetricRecord, MetricsSinkPort};
use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum MetricsSinkError {
    #[error("observability.metrics_file is required when metrics_sink is 'jsonl'")]
    MissingMetricsFile,

    #[error("failed to initialize metrics sink: {0}")]
    Init(String),
}

/// No-op sink for `observability.metrics_sink: none`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopMetricsSink;

impl MetricsSinkPort for NoopMetricsSink {
    fn record(&self, _metric: MetricRecord) {}
}

/// Appends versioned, redacted JSONL metric records to a local file (`metrics_sink: jsonl`).
pub struct JsonlMetricsSink {
    path: PathBuf,
    redactor: Arc<RwLock<SecretRedactor>>,
    lock: Mutex<()>,
}

impl JsonlMetricsSink {
    pub fn new(
        path: impl Into<PathBuf>,
        redactor: Arc<RwLock<SecretRedactor>>,
    ) -> Result<Self, MetricsSinkError> {
        let path = path.into();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| MetricsSinkError::Init(e.to_string()))?;
        }
        Ok(Self {
            path,
            redactor,
            lock: Mutex::new(()),
        })
    }
}

impl MetricsSinkPort for JsonlMetricsSink {
    fn record(&self, metric: MetricRecord) {
        let raw = serde_json::to_string(&metric).unwrap_or_else(|_| "{}".to_string());
        let line = {
            let guard = self
                .redactor
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.redact(&raw)
        };

        if let Ok(_guard) = self.lock.lock()
            && let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

/// Exports canonical `fabrica.*` metrics via OTLP/HTTP JSON (`rustls`) when `metrics_sink: otlp`.
pub struct OtlpMetricsSink {
    endpoint: String,
    headers: Vec<(String, String)>,
    client: reqwest::Client,
    redactor: Arc<RwLock<SecretRedactor>>,
}

impl OtlpMetricsSink {
    pub fn new(
        endpoint: impl Into<String>,
        headers_raw: Option<&str>,
        redactor: Arc<RwLock<SecretRedactor>>,
    ) -> Result<Self, MetricsSinkError> {
        let endpoint_str = endpoint.into();
        let trimmed = endpoint_str.trim().trim_end_matches('/');
        let full_endpoint = if trimmed.ends_with("/v1/metrics") {
            trimmed.to_string()
        } else {
            format!("{trimmed}/v1/metrics")
        };

        let headers = headers_raw.map_or_default(parse_otlp_headers);

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .user_agent(format!(
                "fabrica-observability/{}",
                env!("CARGO_PKG_VERSION")
            ))
            .build()
            .map_err(|e| MetricsSinkError::Init(e.to_string()))?;

        Ok(Self {
            endpoint: full_endpoint,
            headers,
            client,
            redactor,
        })
    }

    /// Exports a single metric record asynchronously to the OTLP/HTTP JSON endpoint.
    pub async fn export_metric(&self, metric: &MetricRecord) -> Result<(), String> {
        let payload = build_otlp_metric_payload(metric);
        let mut req = self
            .client
            .post(&self.endpoint)
            .header("Content-Type", "application/json")
            .json(&payload);
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }

        let resp = req.send().await.map_err(|e| {
            let guard = self
                .redactor
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.redact(&e.to_string())
        })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            let guard = self
                .redactor
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            return Err(format!(
                "OTLP export returned HTTP {status}: {}",
                guard.redact(body.trim())
            ));
        }

        Ok(())
    }
}

impl MetricsSinkPort for OtlpMetricsSink {
    fn record(&self, metric: MetricRecord) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let client = self.client.clone();
            let endpoint = self.endpoint.clone();
            let headers = self.headers.clone();
            let payload = build_otlp_metric_payload(&metric);
            handle.spawn(async move {
                let mut req = client
                    .post(&endpoint)
                    .header("Content-Type", "application/json")
                    .json(&payload);
                for (k, v) in &headers {
                    req = req.header(k, v);
                }
                let _ = req.send().await;
            });
        }
    }
}

fn parse_otlp_headers(raw: &str) -> Vec<(String, String)> {
    raw.split(',')
        .filter_map(|entry| {
            let (k, v) = entry.trim().split_once('=')?;
            let k = k.trim();
            let v = v.trim();
            if k.is_empty() || v.is_empty() {
                None
            } else {
                Some((k.to_string(), v.to_string()))
            }
        })
        .collect()
}

pub fn build_otlp_metric_payload(metric: &MetricRecord) -> Value {
    let time_unix_nano = metric.ts.timestamp_nanos_opt().unwrap_or(0).to_string();

    let attributes: Vec<Value> = metric
        .labels
        .iter()
        .map(|(k, v)| {
            json!({
                "key": k,
                "value": { "stringValue": v }
            })
        })
        .collect();

    let metric_body = match metric.kind {
        MetricKind::Counter => json!({
            "name": metric.name,
            "sum": {
                "isMonotonic": true,
                "aggregationTemporality": 1,
                "dataPoints": [{
                    "attributes": attributes,
                    "timeUnixNano": time_unix_nano,
                    "asDouble": metric.value
                }]
            }
        }),
        MetricKind::Histogram => json!({
            "name": metric.name,
            "gauge": {
                "dataPoints": [{
                    "attributes": attributes,
                    "timeUnixNano": time_unix_nano,
                    "asDouble": metric.value
                }]
            }
        }),
    };

    json!({
        "resourceMetrics": [{
            "resource": {
                "attributes": [{
                    "key": "service.name",
                    "value": { "stringValue": "fabrica-runner" }
                }]
            },
            "scopeMetrics": [{
                "scope": {
                    "name": "fabrica",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "metrics": [metric_body]
            }]
        }]
    })
}

/// Constructs the configured [`MetricsSinkPort`] implementation from [`ObservabilityConfig`].
pub fn build_metrics_sink(
    obs: &ObservabilityConfig,
    otlp_endpoint: Option<String>,
    otlp_headers: Option<&str>,
    redactor: Arc<RwLock<SecretRedactor>>,
) -> Result<Arc<dyn MetricsSinkPort>, MetricsSinkError> {
    match obs.metrics_sink {
        MetricsSink::None => Ok(Arc::new(NoopMetricsSink)),
        MetricsSink::Jsonl => {
            let file = obs
                .metrics_file
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or(MetricsSinkError::MissingMetricsFile)?;
            Ok(Arc::new(JsonlMetricsSink::new(file, redactor)?))
        }
        MetricsSink::Otlp => {
            if let Some(ep) = otlp_endpoint.filter(|s| !s.trim().is_empty()) {
                Ok(Arc::new(OtlpMetricsSink::new(ep, otlp_headers, redactor)?))
            } else {
                Ok(Arc::new(NoopMetricsSink))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use fabrica_core::secret::SecretString;
    use fabrica_core::telemetry::{METRIC_COPILOT_CREDITS, METRIC_STAGE_DURATION_MS};
    use std::collections::BTreeMap;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn jsonl_metrics_sink_writes_redacted_versioned_records() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("metrics.jsonl");
        let mut r = SecretRedactor::new();
        r.register(&SecretString::new("secret-metric-val"));
        let sink = JsonlMetricsSink::new(&file, Arc::new(RwLock::new(r))).unwrap();

        let mut labels = BTreeMap::new();
        labels.insert("repo".to_string(), "octo/demo".to_string());
        labels.insert("leak".to_string(), "secret-metric-val".to_string());
        sink.record(MetricRecord::counter(
            METRIC_COPILOT_CREDITS,
            2.5,
            labels,
            Utc::now(),
        ));

        let contents = std::fs::read_to_string(&file).unwrap();
        assert!(contents.contains("\"telemetry_schema_version\":1"));
        assert!(contents.contains("fabrica.copilot.credits"));
        assert!(!contents.contains("secret-metric-val"));
        assert!(contents.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn otlp_metrics_sink_exports_json_payload_with_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.starts_with("POST /v1/metrics HTTP/1.1"));
            assert!(req.contains("x-api-key: synthetic-key"));
            assert!(req.contains("fabrica.stage.duration_ms"));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
        });

        let sink = OtlpMetricsSink::new(
            format!("http://{addr}"),
            Some("x-api-key=synthetic-key"),
            Arc::new(RwLock::new(SecretRedactor::new())),
        )
        .unwrap();

        let mut labels = BTreeMap::new();
        labels.insert("repo".to_string(), "octo/demo".to_string());
        let metric = MetricRecord::histogram(METRIC_STAGE_DURATION_MS, 1234.0, labels, Utc::now());
        sink.export_metric(&metric).await.unwrap();

        server.await.unwrap();
    }
}
