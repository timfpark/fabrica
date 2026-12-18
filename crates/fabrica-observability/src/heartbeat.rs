use chrono::{DateTime, Utc};
use fabrica_core::config::LogLevel;
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry::{
    CorrelationContext, HeartbeatRuntimeConfig, HeartbeatStatePort, HostProfile, LogRecord,
    RevisionTracker, RunnerHeartbeatFields, RunnerLiveSnapshot, RunnerRevision, RunnerState,
    RunnerStopReason, RunnerStoppedFields, TelemetrySink, events, fields_from_serialize,
    truncate_error_for_heartbeat,
};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

struct HeartbeatInner {
    snapshot: RunnerLiveSnapshot,
    runtime_config: HeartbeatRuntimeConfig,
    tracker: RevisionTracker,
}

/// Publishes immediate state-change `runner.heartbeat` (`info`), periodic `runner.heartbeat`
/// (`debug`), and shutdown `runner.stopped` events per ADR 0007 Section 2.
pub struct HeartbeatReporter {
    inner: RwLock<HeartbeatInner>,
    telemetry: Arc<dyn TelemetrySink>,
    redactor: Arc<RwLock<SecretRedactor>>,
    base_corr: CorrelationContext,
    runner_version: String,
    host_profile: HostProfile,
    heartbeat_interval_seconds: u64,
}

impl HeartbeatReporter {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        telemetry: Arc<dyn TelemetrySink>,
        redactor: Arc<RwLock<SecretRedactor>>,
        base_corr: CorrelationContext,
        runner_version: impl Into<String>,
        revision: RunnerRevision,
        host_profile: HostProfile,
        polling_interval_seconds: u64,
        heartbeat_interval_seconds: u64,
        max_active_backlog_items: Option<u32>,
    ) -> Self {
        Self {
            inner: RwLock::new(HeartbeatInner {
                snapshot: RunnerLiveSnapshot::default(),
                tracker: RevisionTracker::new(revision),
                runtime_config: HeartbeatRuntimeConfig {
                    polling_interval_seconds,
                    max_active_backlog_items,
                },
            }),
            telemetry,
            redactor,
            base_corr,
            runner_version: runner_version.into(),
            host_profile,
            heartbeat_interval_seconds,
        }
    }

    /// Emits a periodic `runner.heartbeat` event at `debug` level.
    pub fn emit_periodic_tick(&self, now: DateTime<Utc>) {
        self.emit_heartbeat_record(LogLevel::Debug, now);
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

    fn emit_heartbeat_record(&self, level: LogLevel, now: DateTime<Utc>) {
        let (snap, runtime_config, revision) = {
            let guard = self
                .inner
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                guard.snapshot.clone(),
                guard.runtime_config,
                guard.tracker.revision.clone(),
            )
        };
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
            revision: Some(revision),
            host_profile: self.host_profile.clone(),
            stage_started_at: if snap.state == RunnerState::Active {
                snap.stage_started_at
            } else {
                None
            },
            model: snap.model,
            active_issue_count: snap.active_issue_count,
            polling_interval_seconds: runtime_config.polling_interval_seconds,
            heartbeat_interval_seconds: self.heartbeat_interval_seconds,
            max_active_backlog_items: runtime_config.max_active_backlog_items,
            last_error: snap.last_error,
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
    fn observe_update(&self, sha: &str, restart_pending: bool) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let poll = guard.runtime_config.polling_interval_seconds;
        guard
            .tracker
            .observe(sha, Utc::now(), poll, restart_pending);
    }

    fn update(&self, mut snapshot: RunnerLiveSnapshot) {
        snapshot.last_error = self.redact_and_truncate_error(snapshot.last_error);

        let changed = {
            let mut guard = self
                .inner
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = guard.snapshot.state != snapshot.state
                || guard.snapshot.workflow != snapshot.workflow
                || guard.snapshot.stage != snapshot.stage
                || guard.snapshot.issue_number != snapshot.issue_number
                || guard.snapshot.pr_number != snapshot.pr_number;
            guard.snapshot = snapshot;
            changed
        };

        if changed {
            self.emit_heartbeat_record(LogLevel::Info, Utc::now());
        }
    }

    fn set_last_error(&self, error: Option<String>) {
        let cleaned = self.redact_and_truncate_error(error);
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.snapshot.last_error = cleaned;
    }

    fn update_runtime_config(&self, config: HeartbeatRuntimeConfig) {
        let cap_changed = {
            let mut guard = self
                .inner
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cap_changed =
                guard.runtime_config.max_active_backlog_items != config.max_active_backlog_items;
            guard.runtime_config = config;
            cap_changed
        };

        if cap_changed {
            self.emit_heartbeat_record(LogLevel::Info, Utc::now());
        }
    }

    fn snapshot(&self) -> RunnerLiveSnapshot {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabrica_core::secret::SecretString;
    use fabrica_core::stage::Stage;
    use fabrica_core::telemetry::{MAX_HEARTBEAT_ERROR_BYTES, UpdateMode};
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
            RunnerRevision::new("aaaaaaaaaaaa", UpdateMode::Auto),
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

        reporter.observe_update(&"b".repeat(40), true);
        reporter.emit_periodic_tick(Utc::now());
        reporter.emit_periodic_tick(Utc::now() + chrono::Duration::minutes(10));
        reporter.emit_stopped(RunnerStopReason::CompletedOnce, 0, 1234, Utc::now());

        let records = sink.0.lock().unwrap();
        assert_eq!(records.len(), 4);

        assert_eq!(records[0].event, events::RUNNER_HEARTBEAT);
        assert_eq!(records[0].level, LogLevel::Info);
        assert_eq!(records[0].stage, Some(Stage::Implementation.into()));
        assert_eq!(records[0].fields["max_active_backlog_items"], 5);
        assert_eq!(records[0].fields["revision"]["build_sha"], "aaaaaaaaaaaa");
        assert!(records[0].fields["revision"].get("observation").is_none());
        let err_str = records[0].fields["last_error"].as_str().unwrap();
        assert!(!err_str.contains("super-secret-err-token"));
        assert!(err_str.len() <= MAX_HEARTBEAT_ERROR_BYTES);

        assert_eq!(records[1].event, events::RUNNER_HEARTBEAT);
        assert_eq!(records[1].level, LogLevel::Debug);
        assert_eq!(records[1].fields["max_active_backlog_items"], 5);

        let revision = &records[1].fields["revision"];
        assert_eq!(revision["observation"]["restart_pending"], true);
        assert_eq!(
            revision["observation"]["default_branch_sha"],
            "b".repeat(40)
        );
        assert_eq!(records[2].fields["revision"], *revision);

        assert_eq!(records[3].event, events::RUNNER_STOPPED);
        assert_eq!(records[3].level, LogLevel::Info);
        assert_eq!(records[3].fields["reason"], "completed_once");
        assert_eq!(records[3].fields["exit_code"], 0);
        assert_eq!(records[3].fields["uptime_ms"], 1234);
    }

    #[test]
    fn heartbeat_reporter_updates_runtime_config_and_emits_immediate_info_on_cap_change() {
        let sink = Arc::new(CaptureSink::default());
        let redactor = Arc::new(RwLock::new(SecretRedactor::new()));

        let reporter = HeartbeatReporter::new(
            sink.clone(),
            redactor,
            CorrelationContext {
                agent: "octo-agent-alejandro[bot]".to_string(),
                repo: "octo/demo".to_string(),
                run_id: "run-2".to_string(),
                ..Default::default()
            },
            "0.1.0",
            RunnerRevision::new("unknown", UpdateMode::Pinned),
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
            last_error: None,
        });

        // Changing max_active_backlog_items emits an immediate `info` heartbeat preserving snapshot.
        reporter.update_runtime_config(HeartbeatRuntimeConfig {
            polling_interval_seconds: 45,
            max_active_backlog_items: Some(2),
        });

        // Subsequent periodic ticks carry the updated cap and polling interval.
        reporter.emit_periodic_tick(Utc::now());

        // Identical config or polling-only changes must not emit an extra `info` heartbeat.
        reporter.update_runtime_config(HeartbeatRuntimeConfig {
            polling_interval_seconds: 45,
            max_active_backlog_items: Some(2),
        });
        reporter.update_runtime_config(HeartbeatRuntimeConfig {
            polling_interval_seconds: 30,
            max_active_backlog_items: Some(2),
        });
        reporter.emit_periodic_tick(Utc::now());

        // Clearing and restoring the cap each emit an immediate `info` heartbeat.
        reporter.update_runtime_config(HeartbeatRuntimeConfig {
            polling_interval_seconds: 30,
            max_active_backlog_items: None,
        });
        reporter.update_runtime_config(HeartbeatRuntimeConfig {
            polling_interval_seconds: 30,
            max_active_backlog_items: Some(4),
        });

        let records = sink.0.lock().unwrap();
        assert_eq!(records.len(), 6);

        // 0: initial stage transition with startup cap 5
        assert_eq!(records[0].level, LogLevel::Info);
        assert_eq!(records[0].fields["max_active_backlog_items"], 5);
        assert_eq!(records[0].fields["polling_interval_seconds"], 60);

        // 1: immediate `info` heartbeat on cap 5 -> 2 preserving live snapshot
        assert_eq!(records[1].event, events::RUNNER_HEARTBEAT);
        assert_eq!(records[1].level, LogLevel::Info);
        assert_eq!(records[1].fields["state"], "active");
        assert_eq!(records[1].stage, Some(Stage::Implementation.into()));
        assert_eq!(records[1].issue_number, Some(43));
        assert_eq!(records[1].fields["active_issue_count"], 1);
        assert_eq!(records[1].fields["max_active_backlog_items"], 2);
        assert_eq!(records[1].fields["polling_interval_seconds"], 45);

        // 2: periodic tick with updated cap 2 and polling interval 45
        assert_eq!(records[2].level, LogLevel::Debug);
        assert_eq!(records[2].fields["max_active_backlog_items"], 2);
        assert_eq!(records[2].fields["polling_interval_seconds"], 45);

        // 3: periodic tick picks up polling-only update (30) without an intervening info record
        assert_eq!(records[3].level, LogLevel::Debug);
        assert_eq!(records[3].fields["max_active_backlog_items"], 2);
        assert_eq!(records[3].fields["polling_interval_seconds"], 30);

        // 4: immediate `info` heartbeat when cap changes Some(2) -> None
        assert_eq!(records[4].level, LogLevel::Info);
        assert!(records[4].fields.get("max_active_backlog_items").is_none());

        // 5: immediate `info` heartbeat when cap changes None -> Some(4)
        assert_eq!(records[5].level, LogLevel::Info);
        assert_eq!(records[5].fields["max_active_backlog_items"], 4);
    }
}
