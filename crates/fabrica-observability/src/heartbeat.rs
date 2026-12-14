use chrono::{DateTime, Utc};
use fabrica_core::config::LogLevel;
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry::{
    CorrelationContext, HeartbeatStatePort, HostProfile, LogRecord, RunnerHeartbeatFields,
    RunnerLiveSnapshot, RunnerState, RunnerStopReason, RunnerStoppedFields, TelemetrySink, events,
    fields_from_serialize, truncate_error_for_heartbeat,
};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Publishes immediate state-change `runner.heartbeat` (`info`), periodic `runner.heartbeat`
/// (`debug`), and shutdown `runner.stopped` events per ADR 0007 Section 2.
pub struct HeartbeatReporter {
    state: RwLock<RunnerLiveSnapshot>,
    telemetry: Arc<dyn TelemetrySink>,
    redactor: Arc<RwLock<SecretRedactor>>,
    base_corr: CorrelationContext,
    runner_version: String,
    host_profile: HostProfile,
    polling_interval_seconds: u64,
    heartbeat_interval_seconds: u64,
    max_active_backlog_items: Option<u32>,
}

impl HeartbeatReporter {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        telemetry: Arc<dyn TelemetrySink>,
        redactor: Arc<RwLock<SecretRedactor>>,
        base_corr: CorrelationContext,
        runner_version: impl Into<String>,
        host_profile: HostProfile,
        polling_interval_seconds: u64,
        heartbeat_interval_seconds: u64,
        max_active_backlog_items: Option<u32>,
    ) -> Self {
        Self {
            state: RwLock::new(RunnerLiveSnapshot::default()),
            telemetry,
            redactor,
            base_corr,
            runner_version: runner_version.into(),
            host_profile,
            polling_interval_seconds,
            heartbeat_interval_seconds,
            max_active_backlog_items,
        }
    }

    /// Emits a periodic `runner.heartbeat` event at `debug` level.
    pub fn emit_periodic_tick(&self, now: DateTime<Utc>) {
        let snap = self.snapshot();
        self.emit_heartbeat_record(LogLevel::Debug, &snap, now);
    }

    /// Emits a `runner.stopped` event on graceful exit, `--once` completion, or fatal error.
    pub fn emit_stopped(
        &self,
        reason: RunnerStopReason,
        exit_code: i32,
        uptime_ms: u64,
        now: DateTime<Utc>,
    ) {
        let level = match reason {
            RunnerStopReason::FatalError => LogLevel::Warn,
            RunnerStopReason::Signal | RunnerStopReason::CompletedOnce => LogLevel::Info,
        };
        let payload = RunnerStoppedFields {
            reason,
            exit_code,
            uptime_ms,
        };
        let fields = fields_from_serialize(&payload);
        self.telemetry.emit(LogRecord::new(
            level,
            events::RUNNER_STOPPED,
            &self.base_corr,
            now,
            fields,
        ));
    }

    /// Spawns the periodic background heartbeat ticker.
    /// Returns `None` when `heartbeat_interval_seconds == 0` (allowed only when `telemetry_api_url` is null).
    pub fn spawn_periodic_task(
        self: &Arc<Self>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Option<JoinHandle<()>> {
        if self.heartbeat_interval_seconds == 0 {
            return None;
        }
        let interval = Duration::from_secs(self.heartbeat_interval_seconds);
        let reporter = self.clone();
        Some(tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = tokio::time::sleep(interval) => {
                        if *shutdown_rx.borrow() {
                            return;
                        }
                        reporter.emit_periodic_tick(Utc::now());
                    }
                    _ = shutdown_rx.changed() => {
                        return;
                    }
                }
            }
        }))
    }

    fn redact_and_truncate_error(&self, error: Option<String>) -> Option<String> {
        error.map(|raw| {
            let redacted = {
                let guard = self
                    .redactor
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.redact(&raw)
            };
            truncate_error_for_heartbeat(&redacted)
        })
    }

    fn emit_heartbeat_record(
        &self,
        level: LogLevel,
        snap: &RunnerLiveSnapshot,
        now: DateTime<Utc>,
    ) {
        let mut corr = self.base_corr.clone();
        if snap.workflow.is_some() {
            corr.workflow.clone_from(&snap.workflow);
        }
        corr.stage.clone_from(&snap.stage);
        corr.issue_number = snap.issue_number;
        corr.issue_trace_id.clone_from(&snap.issue_trace_id);
        corr.pr_number = snap.pr_number;

        let payload = RunnerHeartbeatFields {
            state: snap.state,
            runner_version: self.runner_version.clone(),
            host_profile: self.host_profile.clone(),
            stage_started_at: if snap.state == RunnerState::Active {
                snap.stage_started_at
            } else {
                None
            },
            model: snap.model.clone(),
            active_issue_count: snap.active_issue_count,
            polling_interval_seconds: self.polling_interval_seconds,
            heartbeat_interval_seconds: self.heartbeat_interval_seconds,
            max_active_backlog_items: self.max_active_backlog_items,
            last_error: snap.last_error.clone(),
        };

        let fields = fields_from_serialize(&payload);
        self.telemetry.emit(LogRecord::new(
            level,
            events::RUNNER_HEARTBEAT,
            &corr,
            now,
            fields,
        ));
    }
}

impl HeartbeatStatePort for HeartbeatReporter {
    fn update(&self, mut snapshot: RunnerLiveSnapshot) {
        snapshot.last_error = self.redact_and_truncate_error(snapshot.last_error);

        let should_emit = {
            let mut guard = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = guard.state != snapshot.state
                || guard.workflow != snapshot.workflow
                || guard.stage != snapshot.stage
                || guard.issue_number != snapshot.issue_number
                || guard.pr_number != snapshot.pr_number;
            *guard = snapshot.clone();
            changed
        };

        if should_emit {
            self.emit_heartbeat_record(LogLevel::Info, &snapshot, Utc::now());
        }
    }

    fn set_last_error(&self, error: Option<String>) {
        let cleaned = self.redact_and_truncate_error(error);
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.last_error = cleaned;
    }

    fn snapshot(&self) -> RunnerLiveSnapshot {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabrica_core::secret::SecretString;
    use fabrica_core::stage::Stage;
    use fabrica_core::telemetry::MAX_HEARTBEAT_ERROR_BYTES;
    use std::sync::Mutex;

    #[derive(Default)]
    struct CaptureSink(Mutex<Vec<LogRecord>>);

    impl TelemetrySink for CaptureSink {
        fn emit(&self, record: LogRecord) {
            self.0.lock().unwrap().push(record);
        }
    }

    #[test]
    fn heartbeat_reporter_emits_info_on_transition_debug_on_tick_and_redacts_errors() {
        let sink = Arc::new(CaptureSink::default());
        let mut r = SecretRedactor::new();
        r.register(&SecretString::new("super-secret-err-token"));
        let redactor = Arc::new(RwLock::new(r));

        let reporter = HeartbeatReporter::new(
            sink.clone(),
            redactor,
            CorrelationContext {
                agent: "octo-agent-alejandro[bot]".to_string(),
                repo: "octo/demo".to_string(),
                run_id: "run-1".to_string(),
                ..Default::default()
            },
            "0.1.0",
            HostProfile {
                os: "linux".to_string(),
                arch: "x86_64".to_string(),
                cpu_count: 4,
                containerized: false,
            },
            60,
            30,
            Some(5),
        );

        let long_err = format!("failed with super-secret-err-token {}", "x".repeat(400));
        reporter.update(RunnerLiveSnapshot {
            state: RunnerState::Active,
            workflow: None,
            stage: Some(Stage::Implementation.into()),
            stage_started_at: Some(Utc::now()),
            issue_number: Some(43),
            issue_trace_id: Some("trace-43".to_string()),
            pr_number: None,
            model: Some("gemini-4-neon".to_string()),
            active_issue_count: 1,
            last_error: Some(long_err),
        });

        reporter.emit_periodic_tick(Utc::now());
        reporter.emit_stopped(RunnerStopReason::CompletedOnce, 0, 1234, Utc::now());

        let records = sink.0.lock().unwrap();
        assert_eq!(records.len(), 3);

        assert_eq!(records[0].event, events::RUNNER_HEARTBEAT);
        assert_eq!(records[0].level, LogLevel::Info);
        assert_eq!(records[0].stage, Some(Stage::Implementation.into()));
        assert_eq!(records[0].fields["max_active_backlog_items"], 5);
        let err_str = records[0].fields["last_error"].as_str().unwrap();
        assert!(!err_str.contains("super-secret-err-token"));
        assert!(err_str.len() <= MAX_HEARTBEAT_ERROR_BYTES);

        assert_eq!(records[1].event, events::RUNNER_HEARTBEAT);
        assert_eq!(records[1].level, LogLevel::Debug);
        assert_eq!(records[1].fields["max_active_backlog_items"], 5);

        assert_eq!(records[2].event, events::RUNNER_STOPPED);
        assert_eq!(records[2].level, LogLevel::Info);
        assert_eq!(records[2].fields["reason"], "completed_once");
        assert_eq!(records[2].fields["exit_code"], 0);
        assert_eq!(records[2].fields["uptime_ms"], 1234);
    }
}
