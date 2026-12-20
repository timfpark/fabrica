use fabrica_core::agent::{AgentPortError, LocalCheckRunnerPort, LocalGateCommandResult};
use fabrica_core::config::FabricaConfig;
use fabrica_core::copilot::{BoxFuture, COPILOT_SCRUBBED_ENV_VARS, DEFAULT_TEARDOWN_GRACE_SECONDS};
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry::{
    CacheState, CommandCategory, CommandClassifier, compute_command_fingerprint,
};
#[cfg(unix)]
use process_wrap::tokio::ProcessSession;
use process_wrap::tokio::TokioCommandWrap;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;

#[cfg(unix)]
const POSIX_SIGTERM: i32 = 15;
const MAX_OUTPUT_TAIL_BYTES: usize = 65_536;

/// Deterministic local verification gate executor (`checks.local_command`) using POSIX
/// process-group isolation (`setsid`), wall-clock timeout teardown, shutdown cancellation,
/// and scrubbed child environments.
pub struct SystemLocalCheckRunner {
    redactor: Arc<RwLock<SecretRedactor>>,
    shutdown_rx: watch::Receiver<bool>,
    teardown_grace: Duration,
}

impl SystemLocalCheckRunner {
    pub fn new(redactor: Arc<RwLock<SecretRedactor>>, shutdown_rx: watch::Receiver<bool>) -> Self {
        Self {
            redactor,
            shutdown_rx,
            teardown_grace: Duration::from_secs(DEFAULT_TEARDOWN_GRACE_SECONDS),
        }
    }

    #[must_use]
    pub const fn with_teardown_grace(mut self, grace: Duration) -> Self {
        self.teardown_grace = grace;
        self
    }

    fn redact(&self, text: &str) -> String {
        self.redactor
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .redact(text)
    }
}

impl LocalCheckRunnerPort for SystemLocalCheckRunner {
    fn run_nextest<'a>(
        &'a self,
        workdir: &'a Path,
        suite: &'a fabrica_core::config::RustTestSuite,
        list: bool,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<fabrica_core::test_validity::CommandOutput, AgentPortError>> {
        Box::pin(async move {
            let mut rx = self.shutdown_rx.clone();
            let cancelled = || AgentPortError::LocalCheck("verification cancelled".into());
            if *rx.borrow() {
                return Err(cancelled());
            }
            let mut wrap = TokioCommandWrap::with_new("cargo-nextest", |cmd| {
                cmd.current_dir(workdir)
                    .env_clear()
                    .envs(std::env::vars_os().filter(|(key, _)| {
                        matches!(
                            key.to_str(),
                            Some(
                                "PATH"
                                    | "HOME"
                                    | "TMPDIR"
                                    | "CARGO_HOME"
                                    | "RUSTUP_HOME"
                                    | "SYSTEMROOT"
                            )
                        )
                    }))
                    .env("GIT_TERMINAL_PROMPT", "0")
                    .env("CARGO_TARGET_DIR", workdir.join("target"))
                    .env("NEXTEST_EXPERIMENTAL_LIBTEST_JSON", "1")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .args([
                        "nextest",
                        if list { "list" } else { "run" },
                        "--locked",
                        "--package",
                        &suite.package,
                        "--test",
                        suite.target(),
                        "--ignore-default-filter",
                        "--message-format",
                        if list { "json" } else { "libtest-json" },
                    ]);
                if !list {
                    cmd.args(["--no-fail-fast", "--retries", "0"]);
                }
            });
            #[cfg(unix)]
            wrap.wrap(ProcessSession);
            let error = |e: std::io::Error| AgentPortError::LocalCheck(self.redact(&e.to_string()));
            let mut child = wrap.spawn().map_err(error)?;
            let mut stdout = child
                .stdout()
                .take()
                .expect("piped stdout")
                .take(8 * 1024 * 1024 + 1);
            let mut bytes = Vec::new();
            let exit_code = tokio::select! {
                () = wait_for_shutdown(&mut rx) => {
                    teardown_process_group(child.as_mut(), self.teardown_grace).await;
                    return Err(cancelled());
                }
                () = tokio::time::sleep(timeout) => {
                    teardown_process_group(child.as_mut(), self.teardown_grace).await;
                    return Ok(fabrica_core::test_validity::CommandOutput {
                        stdout: String::new(), exit_code: None, timed_out: true,
                    });
                }
                result = async {
                    stdout.read_to_end(&mut bytes).await?;
                    if bytes.len() > 8 * 1024 * 1024 {
                        return Err(std::io::Error::other("nextest report too large"));
                    }
                    std::pin::Pin::from(child.wait()).await
                } => match result {
                    Ok(status) => status.code(),
                    Err(e) => {
                        teardown_process_group(child.as_mut(), self.teardown_grace).await;
                        return Err(error(e));
                    }
                },
            };
            Ok(fabrica_core::test_validity::CommandOutput {
                stdout: String::from_utf8(bytes)
                    .map_err(|_| AgentPortError::LocalCheck("invalid nextest report".into()))?,
                exit_code,
                timed_out: false,
            })
        })
    }

    fn run_local_check<'a>(
        &'a self,
        workdir: &'a Path,
        command: &'a str,
        timeout: Duration,
        cache_state: CacheState,
        config: &'a FabricaConfig,
    ) -> BoxFuture<'a, Result<LocalGateCommandResult, AgentPortError>> {
        Box::pin(async move {
            let classifier = CommandClassifier::from_config(&config.observability.command_patterns);
            let category = classifier
                .classify(command)
                .unwrap_or(CommandCategory::Check);
            let command_fingerprint = compute_command_fingerprint(command);

            let mut rx = self.shutdown_rx.clone();
            if *rx.borrow() {
                return Ok(LocalGateCommandResult {
                    command: self.redact(command),
                    category,
                    command_fingerprint,
                    cache_state,
                    exit_code: None,
                    passed: false,
                    timed_out: false,
                    cancelled: true,
                    duration_ms: 0,
                    output_tail: String::new(),
                });
            }

            let mut wrap = TokioCommandWrap::with_new("sh", |cmd| {
                cmd.args(["-c", command])
                    .current_dir(workdir)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .env("GIT_TERMINAL_PROMPT", "0");

                // Scrub all GitHub and Copilot credentials from untrusted repo test/check scripts.
                for key in COPILOT_SCRUBBED_ENV_VARS {
                    cmd.env_remove(key);
                }
                for (k, _) in std::env::vars() {
                    if k == "COPILOT_GITHUB_TOKEN" || k.starts_with("COPILOT_PROVIDER_") {
                        cmd.env_remove(&k);
                    }
                }
            });

            #[cfg(unix)]
            wrap.wrap(ProcessSession);

            let started = Instant::now();
            let mut child = wrap
                .spawn()
                .map_err(|e| AgentPortError::LocalCheck(self.redact(&e.to_string())))?;

            let stdout = child.stdout().take();
            let stderr = child.stderr().take();

            let stdout_task = tokio::spawn(async move {
                let mut buf = Vec::new();
                if let Some(mut reader) = stdout {
                    let _ = reader.read_to_end(&mut buf).await;
                }
                String::from_utf8_lossy(&buf).into_owned()
            });
            let stderr_task = tokio::spawn(async move {
                let mut buf = Vec::new();
                if let Some(mut reader) = stderr {
                    let _ = reader.read_to_end(&mut buf).await;
                }
                String::from_utf8_lossy(&buf).into_owned()
            });

            let mut timed_out = false;
            let mut cancelled = false;

            let exit_code = tokio::select! {
                () = wait_for_shutdown(&mut rx) => {
                    cancelled = true;
                    teardown_process_group(child.as_mut(), self.teardown_grace).await;
                    None
                }
                () = tokio::time::sleep(timeout) => {
                    timed_out = true;
                    teardown_process_group(child.as_mut(), self.teardown_grace).await;
                    None
                }
                wait_res = std::pin::Pin::from(child.wait()) => {
                    wait_res.ok().and_then(|s| s.code())
                }
            };

            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let out_str = tokio::time::timeout(Duration::from_secs(2), stdout_task)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            let err_str = tokio::time::timeout(Duration::from_secs(2), stderr_task)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();

            let combined = match (out_str.trim().is_empty(), err_str.trim().is_empty()) {
                (true, true) => String::new(),
                (false, true) => out_str,
                (true, false) => err_str,
                (false, false) => format!("{out_str}\n--- stderr ---\n{err_str}"),
            };
            let output_tail = self.redact(&tail_utf8(&combined, MAX_OUTPUT_TAIL_BYTES));
            let passed = !timed_out && !cancelled && exit_code == Some(0);

            Ok(LocalGateCommandResult {
                command: self.redact(command),
                category,
                command_fingerprint,
                cache_state,
                exit_code,
                passed,
                timed_out,
                cancelled,
                duration_ms,
                output_tail,
            })
        })
    }
}

fn tail_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut start = input.len() - max_bytes;
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }
    format!("[truncated: {} bytes omitted]\n{}", start, &input[start..])
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

async fn teardown_process_group(
    child: &mut dyn process_wrap::tokio::TokioChildWrapper,
    grace: Duration,
) {
    #[cfg(unix)]
    {
        let _ = child.signal(POSIX_SIGTERM);
        if tokio::time::timeout(grace, std::pin::Pin::from(child.wait()))
            .await
            .is_ok()
        {
            return;
        }
    }
    #[cfg(not(unix))]
    let _ = grace;

    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(5), std::pin::Pin::from(child.wait())).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn local_check_runs_command_captures_output_and_enforces_timeout() {
        let tmp = tempdir().unwrap();
        let (_tx, rx) = watch::channel(false);
        let redactor = Arc::new(RwLock::new(SecretRedactor::new()));
        let runner = SystemLocalCheckRunner::new(redactor, rx)
            .with_teardown_grace(Duration::from_millis(200));
        let cfg = FabricaConfig::default();

        let ok = runner
            .run_local_check(
                tmp.path(),
                "echo local_ok",
                Duration::from_secs(5),
                CacheState::Cold,
                &cfg,
            )
            .await
            .unwrap();
        assert!(ok.passed);
        assert_eq!(ok.exit_code, Some(0));
        assert!(ok.output_tail.contains("local_ok"));

        let fail = runner
            .run_local_check(
                tmp.path(),
                "echo boom >&2; exit 2",
                Duration::from_secs(5),
                CacheState::Warm,
                &cfg,
            )
            .await
            .unwrap();
        assert!(!fail.passed);
        assert_eq!(fail.exit_code, Some(2));
        assert!(fail.output_tail.contains("boom"));

        let timed_out = runner
            .run_local_check(
                tmp.path(),
                "sleep 10",
                Duration::from_millis(200),
                CacheState::Warm,
                &cfg,
            )
            .await
            .unwrap();
        assert!(!timed_out.passed);
        assert!(timed_out.timed_out);
    }

    #[tokio::test]
    async fn local_check_tears_down_on_shutdown_signal() {
        let tmp = tempdir().unwrap();
        let (tx, rx) = watch::channel(false);
        let redactor = Arc::new(RwLock::new(SecretRedactor::new()));
        let runner = SystemLocalCheckRunner::new(redactor, rx)
            .with_teardown_grace(Duration::from_millis(200));
        let cfg = FabricaConfig::default();

        let trigger = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = tx.send(true);
        });

        let res = runner
            .run_local_check(
                tmp.path(),
                "sleep 30",
                Duration::from_secs(30),
                CacheState::Cold,
                &cfg,
            )
            .await
            .unwrap();
        trigger.await.unwrap();
        assert!(res.cancelled);
        assert!(!res.passed);
    }
}
