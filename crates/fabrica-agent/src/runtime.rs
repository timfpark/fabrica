use chrono::{DateTime, Utc};
use fabrica_core::agent::AgentRuntimePort;
use fabrica_core::copilot::BoxFuture;
use std::time::Duration;
use tokio::sync::watch;

const CLAIM_JITTER_MIN_MS: u64 = 500;
const CLAIM_JITTER_MAX_MS: u64 = 1500;

/// Production [`AgentRuntimePort`] backed by `Utc::now()`, `rand`, and a shutdown watch channel.
#[derive(Debug, Clone)]
pub struct SystemAgentRuntime {
    shutdown_rx: watch::Receiver<bool>,
}

impl SystemAgentRuntime {
    pub fn new(shutdown_rx: watch::Receiver<bool>) -> Self {
        Self { shutdown_rx }
    }
}

impl AgentRuntimePort for SystemAgentRuntime {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn is_shutdown(&self) -> bool {
        *self.shutdown_rx.borrow()
    }

    fn sleep_or_shutdown(&self, duration: Duration) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let mut rx = self.shutdown_rx.clone();
            if *rx.borrow() {
                return true;
            }
            tokio::select! {
                () = tokio::time::sleep(duration) => *rx.borrow(),
                res = rx.changed() => {
                    match res {
                        Ok(()) => *rx.borrow(),
                        Err(_) => true,
                    }
                }
            }
        })
    }

    fn claim_jitter_duration(&self) -> Duration {
        let span = CLAIM_JITTER_MAX_MS.saturating_sub(CLAIM_JITTER_MIN_MS) + 1;
        let offset = rand::random::<u64>() % span;
        Duration::from_millis(CLAIM_JITTER_MIN_MS + offset)
    }
}
