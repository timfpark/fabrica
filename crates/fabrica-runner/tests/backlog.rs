use chrono::{DateTime, TimeZone, Utc};
use fabrica_core::backlog::{BacklogMutation, BacklogTarget, parse_backlog_document};
use fabrica_core::config::{LocksConfig, LogFormat, LogLevel};
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry::{
    CorrelationContext, METRIC_LOCK_HOLD_MS, METRIC_LOCK_WAIT_MS, events,
};
use fabrica_github::backlog::{BacklogCoordinator, BacklogMutationOutcome};
use fabrica_github::backlog_lock::LockRuntime;
use fabrica_github::gh::{GhClient, GhCommandOutput, GhError, GhExecutor};
use fabrica_github::prerequisites::PrerequisiteResolver;
use fabrica_observability::logger::StructuredLogger;
use fabrica_observability::metrics::JsonlMetricsSink;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tempfile::tempdir;

#[derive(Clone, Default)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct QueueExecutor(Mutex<VecDeque<GhCommandOutput>>);

impl GhExecutor for QueueExecutor {
    fn exec(
        &self,
        _args: &[String],
        _cwd: Option<&Path>,
        _env_overrides: &[(String, String)],
        _env_removals: &[String],
    ) -> impl std::future::Future<Output = Result<GhCommandOutput, GhError>> + Send {
        let next = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("queued mock response");
        std::future::ready(Ok(next))
    }
}

struct DeterministicRuntime {
    now: DateTime<Utc>,
    counter: AtomicUsize,
}

impl LockRuntime for DeterministicRuntime {
    fn sleep(&self, _duration: Duration) -> impl std::future::Future<Output = ()> + Send {
        std::future::ready(())
    }
    fn next_jitter(&self) -> f64 {
        0.5
    }
    fn now_utc(&self) -> DateTime<Utc> {
        self.now
    }
    fn new_lock_id(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::SeqCst);
        format!("00000000-0000-4000-8000-{n:012}")
    }
}

fn http_resp(status: u16, reason: &str, body: &str) -> GhCommandOutput {
    GhCommandOutput {
        status_code: i32::from(status >= 400),
        stdout: format!(
            "HTTP/2.0 {status} {reason}\r\nDate: Thu, 10 Dec 2026 18:30:10 GMT\r\n\r\n{body}"
        ),
        stderr: String::new(),
    }
}

#[tokio::test]
async fn composes_core_github_and_observability_for_stage1_scan_and_locked_stage6_completion() {
    let repo = "example-org/example-repo";
    let backlog_before = "\
# Backlog

| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 4 | #4 Base ADR | `backlog` | `@agent-alpha` | PR #25 awaiting checks/review | None |
| 9 | #9 Parser | `backlog` | | Blocked | #4 |
| 10 | #10 Bad prereq | `agent` | | Blocked | TBD |
";
    let backlog_after_complete = "\
# Backlog

| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | Blocked | None |
| 10 | #10 Bad prereq | `agent` | | Blocked | TBD |
";

    let log_buf = SharedBuffer::default();
    let redactor = Arc::new(RwLock::new(SecretRedactor::new()));
    let logger = StructuredLogger::with_writer(
        LogFormat::Json,
        LogLevel::Info,
        redactor.clone(),
        Box::new(log_buf.clone()),
    );

    let tmp = tempdir().unwrap();
    let metrics_path = tmp.path().join("metrics.jsonl");
    let metrics = JsonlMetricsSink::new(metrics_path.clone(), redactor).unwrap();

    let corr = CorrelationContext {
        agent: "agent-alpha".to_string(),
        repo: repo.to_string(),
        run_id: "run-integration-1".to_string(),
        ..Default::default()
    };

    // Scripted sequence:
    // 1. Stage 1 scan checks #4 live state (OPEN -> #9 blocked normally)
    // 2. Stage 6 complete(#4): acquire lock, read backlog, fencing, PATCH, verify GET, release lock
    let responses = VecDeque::from([
        // Stage 1 prerequisite query for #4 (OPEN)
        http_resp(
            200,
            "OK",
            r#"{"number":4,"title":"Base ADR","state":"open","state_reason":null,"labels":[],"assignees":[]}"#,
        ),
        // Stage 6 complete: tree SHA, orphan commit, POST ref
        http_resp(200, "OK", r#"{"commit":{"tree":{"sha":"tree-1"}}}"#),
        http_resp(
            201,
            "Created",
            r#"{"sha":"lock-sha-1","message":"ok","committer":{"date":"2026-12-10T18:30:00Z"}}"#,
        ),
        http_resp(201, "Created", "{}"),
        // Read Backlog Issue uncached
        http_resp(
            200,
            "OK",
            &json!({"number":1,"title":"Backlog","body":backlog_before,"state":"open","labels":[],"assignees":[]}).to_string(),
        ),
        // Pre-write fencing OK
        http_resp(200, "OK", r#"{"object":{"sha":"lock-sha-1"}}"#),
        // PATCH Backlog Issue
        http_resp(200, "OK", "{}"),
        // Post-write semantic verification GET uncached
        http_resp(
            200,
            "OK",
            &json!({"number":1,"title":"Backlog","body":backlog_after_complete,"state":"open","labels":[],"assignees":[]}).to_string(),
        ),
        // Safe SHA-checked release GET + DELETE
        http_resp(200, "OK", r#"{"object":{"sha":"lock-sha-1"}}"#),
        http_resp(204, "No Content", ""),
    ]);

    let gh = GhClient::with_executor(
        QueueExecutor(Mutex::new(responses)),
        None,
        SecretRedactor::new(),
    )
    .without_sleep();

    // Step 1: Stage 1 read-only scan
    let doc = parse_backlog_document(backlog_before, Some(repo)).unwrap();
    let target = BacklogTarget::Issue { issue_number: 1 };
    let mut resolver = PrerequisiteResolver::new(&gh, repo, &target, &logger, corr.clone())
        .with_dependency_source(fabrica_core::backlog::DependencySource::Table);
    let report = resolver.evaluate_backlog(&doc).await.unwrap();
    assert_eq!(report.active_owner_count, 1);
    assert_eq!(report.eligible_issues, Vec::<u64>::new());
    assert_eq!(report.malformed_row_count, 1);

    // Step 2: Stage 6 locked completion
    let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 10).unwrap();
    let coord = BacklogCoordinator::with_runtime(
        &gh,
        repo,
        1,
        Some("main".to_string()),
        LocksConfig::default(),
        "agent-alpha",
        "run-integration-1",
        &logger,
        &metrics,
        corr,
        DeterministicRuntime {
            now,
            counter: AtomicUsize::new(1),
        },
    );
    let outcome = coord
        .apply_mutation(&BacklogMutation::complete(4))
        .await
        .unwrap();
    assert_eq!(
        outcome,
        BacklogMutationOutcome::Updated {
            verify_retries: 0,
            no_op: false
        }
    );

    // Verify NDJSON structured log stream
    let log_text = String::from_utf8(log_buf.0.lock().unwrap().clone()).unwrap();
    let parsed_logs: Vec<Value> = log_text
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid NDJSON log line"))
        .collect();
    let event_names: Vec<&str> = parsed_logs
        .iter()
        .filter_map(|v| v.get("event").and_then(Value::as_str))
        .collect();
    assert!(event_names.contains(&events::BACKLOG_ROW_MALFORMED));
    assert!(event_names.contains(&events::LOCK_ACQUIRED));
    assert!(event_names.contains(&events::BACKLOG_UPDATED));
    assert!(event_names.contains(&events::LOCK_RELEASED));

    // Verify JSONL metrics emitted
    let metrics_text = std::fs::read_to_string(&metrics_path).unwrap();
    assert!(metrics_text.contains(METRIC_LOCK_WAIT_MS));
    assert!(metrics_text.contains(METRIC_LOCK_HOLD_MS));
}
