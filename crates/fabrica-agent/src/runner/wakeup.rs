use fabrica_core::agent::{AgentPortError, AgentRuntimePort};
use fabrica_core::config::LogLevel;
use fabrica_core::telemetry::LogRecord;
use fabrica_core::webhook::{GitHubWakeup, Wakeup, WakeupPort};
use serde_json::{Map, json};
use std::time::Duration;
use tokio::time::Instant;

impl super::IssueAgentRunner {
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
pub(super) enum Poll {
    Once,
    Scheduled,
    Early,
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

    /// `None` means shutdown. Only the idle caller races hints, never a running cycle.
    pub(super) async fn wait(
        &mut self,
        runtime: &dyn AgentRuntimePort,
        interval: Duration,
        source: Option<&mut (dyn WakeupPort + 'static)>,
        matches: impl Fn(&GitHubWakeup) -> bool,
    ) -> Option<Poll> {
        // An extra read (including its I/O time) spends part of the original wait.
        if let Some((start, delay)) = self.interrupted.take() {
            let left = delay.saturating_sub(start.elapsed()).min(interval);
            return (!runtime.sleep_or_shutdown(left).await).then_some(Poll::Scheduled);
        }
        let start = Instant::now();
        let mut timer = runtime.sleep_or_shutdown(interval);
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
                    || self.last_attempt.is_some_and(|at| at.elapsed() < interval)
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
                self.interrupted = Some((start, interval));
                return Some(Poll::Early);
            }
        }
        (!timer.await).then_some(Poll::Scheduled)
    }
}
