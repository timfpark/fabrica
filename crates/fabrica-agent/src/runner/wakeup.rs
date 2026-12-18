use fabrica_core::agent::{AgentPortError, AgentPullRequest, AgentRuntimePort};
use fabrica_core::config::LogLevel;
use fabrica_core::telemetry::LogRecord;
use fabrica_core::webhook::{GitHubWakeup, Wakeup, WakeupKind, WakeupPort};
use serde_json::{Map, json};
use std::time::Duration;
use tokio::time::Instant;

impl super::IssueAgentRunner {
    pub(crate) async fn wait_for_ci_poll(
        &self,
        pr: &AgentPullRequest,
        remaining: Duration,
        resume: bool,
    ) -> Option<Poll> {
        let interval = Duration::from_secs(self.config.polling.ci_poll_interval_seconds);
        let delay = interval.min(remaining);
        let runtime = self.ports.runtime.as_ref();
        let Some(wakeups) = &self.wakeups else {
            return (!runtime.sleep_or_shutdown(delay).await).then_some(Poll::Scheduled);
        };
        let Wakeups { source, ci_wait } = &mut *wakeups.lock().await;
        // The cooldown spans watches, but a new head or rerun owns its own timer.
        if !resume {
            ci_wait.interrupted = None;
        }
        ci_wait
            .wait(runtime, delay, interval, Some(source.as_mut()), |hint| {
                hint.kind == WakeupKind::Ci
                    && hint.repo == self.ctx.repo
                    && hint.head_sha.as_deref() == Some(pr.head_sha.as_str())
                    && hint.pr.is_none_or(|number| number.get() == pr.number)
            })
            .await
    }

    pub(super) fn warn_discovery_failure(&self, error: &AgentPortError) {
        self.ports.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            "wakeup.discovery_failed",
            &self.base_corr(),
            self.ports.runtime.now_utc(),
            Map::from_iter([("error".into(), json!(self.redact(&error.to_string())))]),
        ));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Poll {
    Once,
    Scheduled,
    Early,
}

pub(super) struct Wakeups {
    pub(super) source: Box<dyn WakeupPort>,
    ci_wait: PollWait,
}

impl Wakeups {
    pub(super) fn new(source: Box<dyn WakeupPort>) -> Self {
        Self {
            source,
            ci_wait: PollWait::default(),
        }
    }
}

#[derive(Default)]
pub(super) struct PollWait {
    interrupted: Option<(Instant, Duration)>,
    last_attempt: Option<Instant>,
}

impl PollWait {
    /// Immediate re-selection after work also satisfies an overdue ordinary poll.
    pub(super) fn reselect(&mut self) -> Poll {
        if self
            .interrupted
            .is_some_and(|(start, delay)| start.elapsed() >= delay)
        {
            self.interrupted = None;
        }
        Poll::Scheduled
    }

    /// `None` means shutdown. Only waits race hints, never work in progress.
    pub(super) async fn wait(
        &mut self,
        runtime: &dyn AgentRuntimePort,
        delay: Duration,
        cooldown: Duration,
        source: Option<&mut (dyn WakeupPort + 'static)>,
        matches: impl Fn(&GitHubWakeup) -> bool,
    ) -> Option<Poll> {
        // An extra read (including its I/O time) spends part of the original wait.
        if let Some((start, original)) = self.interrupted.take() {
            let left = original.saturating_sub(start.elapsed()).min(delay);
            return (!runtime.sleep_or_shutdown(left).await).then_some(Poll::Scheduled);
        }
        let start = Instant::now();
        let mut timer = runtime.sleep_or_shutdown(delay);
        if let Some(source) = source {
            source.discard_pending();
            loop {
                let signal = tokio::select! {
                    biased;
                    shutdown = &mut timer => return (!shutdown).then_some(Poll::Scheduled),
                    signal = source.next() => signal,
                };
                let Some(signal) = signal else { break };
                if matches!(signal, Wakeup::Hint(ref hint) if !matches(hint))
                    || self.last_attempt.is_some_and(|at| at.elapsed() < cooldown)
                {
                    continue;
                }
                // Keep peers staggered even at the minimum one-second interval.
                let jitter = runtime.claim_jitter_duration() / 4;
                tokio::select! {
                    biased;
                    shutdown = &mut timer => return (!shutdown).then_some(Poll::Scheduled),
                    () = tokio::time::sleep(jitter) => {}
                }
                if runtime.is_shutdown() {
                    return None;
                }
                self.last_attempt = Some(Instant::now());
                self.interrupted = Some((start, delay));
                return Some(Poll::Early);
            }
        }
        (!timer.await).then_some(Poll::Scheduled)
    }
}
