use chrono::Utc;
use fabrica_core::backlog_lock::compute_equal_jitter_backoff_ms;
use fabrica_core::config::{LocksConfig, LogLevel};
use fabrica_core::runner_lease::{
    LeaseContention, RunnerLease, RunnerLeaseError, RunnerLeaseIdentity, runner_lease_ref,
};
use fabrica_core::telemetry::{CorrelationContext, LogRecord, TelemetrySink, events};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};

const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

/// Independent of signal cancellation: keep renewing until foreground cleanup has drained.
pub struct RunnerLeaseGuard {
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<(), RunnerLeaseError>>,
}

struct Monitor {
    locks: LocksConfig,
    holder: RunnerLeaseIdentity,
    shutdown: watch::Sender<bool>,
    lost: Arc<AtomicBool>,
    telemetry: Arc<dyn TelemetrySink>,
}

impl RunnerLeaseGuard {
    /// `None` means shutdown was requested before admission.
    pub async fn acquire<L: RunnerLease + 'static>(
        backend: L,
        locks: LocksConfig,
        holder: RunnerLeaseIdentity,
        shutdown: watch::Sender<bool>,
        lost: Arc<AtomicBool>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Result<Option<Self>, RunnerLeaseError> {
        let monitor = Monitor {
            locks,
            holder,
            shutdown,
            lost,
            telemetry,
        };
        let Some((lease, started)) = monitor.acquire(&backend).await? else {
            return Ok(None);
        };
        monitor.emit(
            LogLevel::Info,
            events::LOCK_ACQUIRED,
            [
                ("lock_id", json!(lease.as_ref().lease_id)),
                ("expires_at", json!(lease.as_ref().expires_at)),
            ],
        );
        let (stop, mut stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut lease = lease;
            let result = monitor
                .renew(&backend, &mut lease, started, &mut stopped)
                .await;
            if let Err(error) = result {
                monitor.fence();
                monitor.emit(
                    LogLevel::Error,
                    events::LOCK_OWNERSHIP_LOST,
                    [("phase", json!("renew"))],
                );
                return Err(error);
            }
            monitor.release(&backend, lease, started).await;
            Ok(())
        });
        Ok(Some(Self { stop, task }))
    }

    pub async fn finish(self) -> Result<(), RunnerLeaseError> {
        let _ = self.stop.send(());
        self.task
            .await
            .map_err(|_| RunnerLeaseError::Backend("renewal task failed".into()))?
    }
}

impl Monitor {
    fn fence(&self) {
        self.lost.store(true, Ordering::Release);
        self.shutdown.send_replace(true);
    }

    fn emit(
        &self,
        level: LogLevel,
        event: &str,
        extra: impl IntoIterator<Item = (&'static str, Value)>,
    ) {
        let mut fields = Map::new();
        fields.insert("scope".into(), json!("runner"));
        fields.insert(
            "lock_ref".into(),
            json!(runner_lease_ref(&self.holder.agent)),
        );
        fields.extend(extra.into_iter().map(|(k, v)| (k.into(), v)));
        let corr = CorrelationContext {
            repo: self.holder.repo.clone(),
            agent: self.holder.agent.clone(),
            run_id: self.holder.run_id.clone(),
            ..Default::default()
        };
        self.telemetry
            .emit(LogRecord::new(level, event, &corr, Utc::now(), fields));
    }

    fn backoff(&self, attempt: u32) -> Duration {
        Duration::from_millis(compute_equal_jitter_backoff_ms(
            attempt,
            self.locks.initial_backoff_ms,
            self.locks.max_backoff_ms,
            rand::random(),
        ))
    }

    async fn release<L: RunnerLease>(&self, backend: &L, lease: L::Handle, started: Instant) {
        let release = timeout(RELEASE_TIMEOUT, backend.release(lease)).await;
        let verified = matches!(release, Ok(Ok(true)));
        self.emit(
            if verified {
                LogLevel::Info
            } else {
                LogLevel::Warn
            },
            events::LOCK_RELEASED,
            [
                ("verified", json!(verified)),
                ("hold_ms", json!(started.elapsed().as_millis())),
            ],
        );
    }

    async fn acquire<L: RunnerLease>(
        &self,
        backend: &L,
    ) -> Result<Option<(L::Handle, Instant)>, RunnerLeaseError> {
        let mut shutdown = self.shutdown.subscribe();
        let mut observed_version = None;
        let mut attempt = 0;
        while !*shutdown.borrow() {
            // Start the monotonic budget *before* the server stamps the commit, not
            // after potentially slow ref writes. Never compare server times to local UTC.
            let started = Instant::now();
            let acquire_deadline = self.deadline(started, self.locks.runner_lease_ttl_seconds);
            let acquisition = timeout_at(acquire_deadline, backend.acquire(&self.holder));
            tokio::pin!(acquisition);
            let result = tokio::select! {
                result = &mut acquisition => result.map_err(|_| RunnerLeaseError::AcquireExhausted)?,
                _ = shutdown.changed() => {
                    // Allow a ref creation already sent to GitHub to return its release token.
                    if let Ok(Ok(Ok(lease))) = timeout(RELEASE_TIMEOUT, acquisition).await {
                        self.release(backend, lease, started).await;
                    }
                    return Ok(None);
                }
            };
            match result {
                Ok(lease) => {
                    if *shutdown.borrow()
                        || Instant::now() >= self.deadline(started, lease.as_ref().ttl_seconds)
                    {
                        self.release(backend, lease, started).await;
                        if *shutdown.borrow() {
                            return Ok(None);
                        }
                        return Err(RunnerLeaseError::OwnershipLost);
                    }
                    return Ok(Some((lease, started)));
                }
                Err(RunnerLeaseError::Contended(active)) if observed_version.is_none() => {
                    tokio::select! {
                        _ = shutdown.changed() => return Ok(None),
                        result = self.wait_for_change(backend, &active) => result?,
                    }
                    observed_version = Some(active.version);
                }
                Err(RunnerLeaseError::Contended(active)) => {
                    if observed_version.as_ref() == Some(&active.version) {
                        return Err(RunnerLeaseError::AcquireExhausted);
                    }
                    self.emit(
                        LogLevel::Warn,
                        events::LOCK_CONTENTION,
                        [
                            (
                                "holder",
                                json!(active.metadata.as_ref().map(|m| &m.holder.agent)),
                            ),
                            ("expires_at", json!(active.expires_at)),
                            ("expired", json!(false)),
                            ("confirmed_live", json!(true)),
                        ],
                    );
                    return Err(RunnerLeaseError::Contended(active));
                }
                Err(RunnerLeaseError::Transient(_))
                    if attempt + 1 < self.locks.max_acquire_attempts =>
                {
                    attempt += 1;
                    tokio::select! {
                        _ = shutdown.changed() => return Ok(None),
                        () = sleep(self.backoff(attempt)) => {}
                    }
                }
                Err(err) => return Err(err),
            }
        }
        Ok(None)
    }

    async fn wait_for_change<L: RunnerLease>(
        &self,
        backend: &L,
        active: &LeaseContention,
    ) -> Result<(), RunnerLeaseError> {
        // Server timestamps have one-second resolution; takeover is strictly *past* grace.
        let remaining = (active.takeover_deadline - active.server_now)
            .to_std()
            .unwrap_or_default();
        let deadline = Instant::now() + remaining + Duration::from_secs(1);
        let poll = (Duration::from_secs(self.locks.runner_lease_renew_interval_seconds) / 2)
            .min(Duration::from_secs(15));
        loop {
            let delay = poll.mul_f64(0.9 + rand::random::<f64>() * 0.1);
            sleep_until(deadline.min(Instant::now() + delay)).await;
            if Instant::now() >= deadline {
                return Ok(());
            }
            match timeout_at(deadline, backend.current_version(&self.holder)).await {
                Ok(Ok(Some(version))) if version == active.version => {}
                Ok(Err(RunnerLeaseError::Transient(_))) => {}
                Ok(Err(error)) => return Err(error),
                _ => return Ok(()),
            }
        }
    }

    fn deadline(&self, started: Instant, ttl: u64) -> Instant {
        started + Duration::from_secs(ttl.saturating_sub(self.locks.min_remaining_ttl_seconds))
    }

    async fn renew<L: RunnerLease>(
        &self,
        backend: &L,
        lease: &mut L::Handle,
        mut started: Instant,
        stopped: &mut oneshot::Receiver<()>,
    ) -> Result<(), RunnerLeaseError> {
        let interval = Duration::from_secs(self.locks.runner_lease_renew_interval_seconds);
        let mut next = started + interval;
        let mut attempt = 0_u32;
        loop {
            let deadline = self.deadline(started, lease.as_ref().ttl_seconds);
            tokio::select! {
                biased;
                _ = &mut *stopped => return Ok(()),
                () = sleep_until(next.min(deadline)) => {}
            }
            let before = Instant::now();
            if before >= deadline {
                return Err(RunnerLeaseError::OwnershipLost);
            }
            // Settle an in-flight CAS before releasing: cancelling it can leave us
            // checking the old SHA even though the remote fast-forward succeeded.
            let renewal = timeout_at(deadline, backend.renew(lease));
            tokio::pin!(renewal);
            let result = tokio::select! {
                result = &mut renewal => result,
                _ = &mut *stopped => {
                    return match timeout(RELEASE_TIMEOUT, renewal).await {
                        Ok(Ok(Ok(()) | Err(RunnerLeaseError::Transient(_)))) => Ok(()),
                        Ok(Ok(Err(err))) => Err(err),
                        _ => Err(RunnerLeaseError::OwnershipLost),
                    };
                }
            };
            match result {
                Ok(Ok(())) if Instant::now() < deadline => {
                    started = before;
                    next = started + interval;
                    attempt = 0;
                }
                Ok(Err(RunnerLeaseError::Transient(_))) => {
                    attempt = attempt.saturating_add(1);
                    next = Instant::now() + self.backoff(attempt);
                }
                Ok(Err(err)) => return Err(err),
                _ => return Err(RunnerLeaseError::OwnershipLost),
            }
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.fence();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabrica_core::copilot::BoxFuture;
    use fabrica_core::runner_lease::RunnerLeaseMetadata;
    use fabrica_core::telemetry::NoopTelemetrySink;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Backend {
        crashed: bool,
        rejection: bool,
        stall: bool,
        calls: Arc<Mutex<Vec<&'static str>>>,
    }

    impl RunnerLease for Backend {
        type Handle = Box<RunnerLeaseMetadata>;

        fn acquire<'a>(
            &'a self,
            holder: &'a RunnerLeaseIdentity,
        ) -> BoxFuture<'a, Result<Self::Handle, RunnerLeaseError>> {
            Box::pin(async move {
                let mut calls = self.calls.lock().unwrap();
                let first = calls.is_empty();
                calls.push("acquire");
                let now = chrono::DateTime::UNIX_EPOCH;
                if self.crashed && first {
                    return Err(RunnerLeaseError::Contended(Box::new(LeaseContention {
                        metadata: None,
                        version: "abandoned".into(),
                        server_now: now,
                        expires_at: now + chrono::Duration::seconds(20),
                        takeover_deadline: now + chrono::Duration::seconds(25),
                    })));
                }
                Ok(Box::new(RunnerLeaseMetadata::new(
                    holder.clone(),
                    "lease".into(),
                    now,
                    180,
                )))
            })
        }

        fn current_version<'a>(
            &'a self,
            _: &'a RunnerLeaseIdentity,
        ) -> BoxFuture<'a, Result<Option<String>, RunnerLeaseError>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push("probe");
                Ok(Some("abandoned".into()))
            })
        }

        fn renew<'a>(
            &'a self,
            _: &'a mut Self::Handle,
        ) -> BoxFuture<'a, Result<(), RunnerLeaseError>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push("renew");
                if self.stall {
                    return std::future::pending().await;
                }
                if self.rejection {
                    return Err(RunnerLeaseError::OwnershipLost);
                }
                Ok(())
            })
        }

        fn release(&self, _: Self::Handle) -> BoxFuture<'_, Result<bool, RunnerLeaseError>> {
            Box::pin(async move {
                self.calls.lock().unwrap().push("release");
                Ok(true)
            })
        }
    }

    async fn start(
        backend: &Backend,
        shutdown: &watch::Sender<bool>,
        lost: Arc<AtomicBool>,
    ) -> Option<RunnerLeaseGuard> {
        let holder = RunnerLeaseIdentity {
            repo: "example/demo".into(),
            agent: "pool[bot]".into(),
            run_id: "run-1".into(),
            holder_host: "pod-1".into(),
            pid: 1,
        };
        RunnerLeaseGuard::acquire(
            backend.clone(),
            LocksConfig::default(),
            holder,
            shutdown.clone(),
            lost,
            Arc::new(NoopTelemetrySink),
        )
        .await
        .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn renews_during_foreground_work_and_signal_drain_then_releases_once() {
        let backend = Backend::default();
        let (shutdown, _) = watch::channel(false);
        let guard = start(&backend, &shutdown, Arc::default()).await.unwrap();
        sleep(Duration::from_secs(179)).await;
        assert_eq!(
            *backend.calls.lock().unwrap(),
            ["acquire", "renew", "renew"]
        );
        shutdown.send_replace(true);
        sleep(Duration::from_secs(2)).await;
        guard.finish().await.unwrap();
        assert_eq!(
            *backend.calls.lock().unwrap(),
            ["acquire", "renew", "renew", "renew", "release"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_or_stalled_renewal_fences_work_and_cancels_without_deleting() {
        for stall in [false, true] {
            let backend = Backend {
                rejection: true,
                stall,
                ..Default::default()
            };
            let (shutdown, mut cancelled) = watch::channel(false);
            let lost = Arc::new(AtomicBool::new(false));
            let started = Instant::now();
            let guard = start(&backend, &shutdown, lost.clone()).await.unwrap();
            cancelled.changed().await.unwrap();
            assert!(lost.load(Ordering::Acquire));
            assert_eq!(started.elapsed().as_secs(), if stall { 170 } else { 60 });
            assert!(matches!(
                guard.finish().await,
                Err(RunnerLeaseError::OwnershipLost)
            ));
            assert_eq!(*backend.calls.lock().unwrap(), ["acquire", "renew"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unchanged_crash_version_retries_acquisition_only_after_server_grace() {
        let backend = Backend {
            crashed: true,
            ..Default::default()
        };
        let (shutdown, _) = watch::channel(false);
        let started = Instant::now();
        let guard = start(&backend, &shutdown, Arc::default()).await.unwrap();
        assert_eq!(started.elapsed().as_secs(), 26);
        guard.finish().await.unwrap();
        assert_eq!(
            *backend.calls.lock().unwrap(),
            ["acquire", "probe", "acquire", "release"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_interrupts_remote_holder_wait_without_mutating_the_ref() {
        let backend = Backend {
            crashed: true,
            ..Default::default()
        };
        let (shutdown, _) = watch::channel(false);
        let (guard, ()) = tokio::join!(start(&backend, &shutdown, Arc::default()), async {
            sleep(Duration::from_secs(1)).await;
            shutdown.send_replace(true);
        });
        assert!(guard.is_none());
        assert_eq!(*backend.calls.lock().unwrap(), ["acquire"]);
    }
}
