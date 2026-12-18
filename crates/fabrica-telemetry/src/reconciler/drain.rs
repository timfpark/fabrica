use super::{GitHubTimelineReconciler, ReconcilerError, is_pass_abort_error};
use chrono::{DateTime, Utc};
use fabrica_core::telemetry_api::{
    GitHubTimelineClient, GitHubTimelineClientError, GitHubTimelineTarget, TelemetryStore,
    TimelineRepairKey,
};
use fabrica_core::webhook::{WebhookDelivery, WebhookDeliveryKey};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard};
use tokio::time::MissedTickBehavior;

const BATCH_SIZE: u32 = 32;

/// Process-local inputs for polling policy, independent of successful REST syncs.
#[derive(Clone, Copy, Debug, Default)]
pub struct WebhookProcessingStatus {
    pub last_received_at: Option<DateTime<Utc>>,
    pub failed: bool,
}

#[derive(Default)]
struct Processing {
    repos: HashMap<String, WebhookProcessingStatus>,
    failed_repairs: BTreeSet<TimelineRepairKey>,
    unrecorded: BTreeSet<WebhookDeliveryKey>,
    drain_failed: bool,
    repair_scan_failed: bool,
}

#[derive(Default)]
pub(super) struct WebhookWorker {
    notify: Arc<Notify>,
    processing: Mutex<Processing>,
    writers: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl WebhookWorker {
    // A PR may join multiple issues. Lock before reading even the batched lifecycle
    // inputs, so a sweep cannot later persist a pre-projection snapshot.
    pub(super) async fn lock_repo(&self, repo: &str) -> OwnedMutexGuard<()> {
        let lock = self
            .writers
            .lock()
            .unwrap()
            .entry(repo.into())
            .or_default()
            .clone();
        lock.lock_owned().await
    }
}

pub(super) fn incomplete_refresh() -> ReconcilerError {
    GitHubTimelineClientError::Request("incomplete timeline refresh".into()).into()
}

impl<S: TelemetryStore + ?Sized, C: GitHubTimelineClient + ?Sized> GitHubTimelineReconciler<S, C> {
    /// Supply this handle to the HTTP receiver. Notifications carry no work or hints.
    pub fn webhook_notify(&self) -> Arc<Notify> {
        self.webhooks.notify.clone()
    }

    pub fn webhook_status(&self, repo: &str) -> WebhookProcessingStatus {
        let state = self.webhooks.processing.lock().unwrap();
        let mut status = state.repos.get(repo).copied().unwrap_or_default();
        status.failed |= state.drain_failed
            || state.repair_scan_failed
            || state.failed_repairs.iter().any(|(name, _)| name == repo);
        status
    }

    pub(super) async fn run_webhook_drain(&self) {
        let period = self.config.active_poll_interval;
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut tick = Utc::now();
        self.webhooks.notify.notify_one();
        loop {
            tokio::select! {
                biased;
                _ = interval.tick() => {
                    tick = Utc::now();
                    let mut state = self.webhooks.processing.lock().unwrap();
                    state.unrecorded.clear();
                    state.drain_failed = false;
                    for status in state.repos.values_mut() {
                        status.failed = false;
                    }
                }
                () = self.webhooks.notify.notified() => {}
            }
            match self.drain_batch(tick).await {
                Ok(true) => self.webhooks.notify.notify_one(),
                Ok(false) => {}
                Err(err) => {
                    self.webhooks.processing.lock().unwrap().drain_failed = true;
                    self.log_reconcile_error("webhook_queue", "*", None, &err);
                }
            }
            tokio::task::yield_now().await;
        }
    }

    pub(super) async fn drain_batch(&self, tick: DateTime<Utc>) -> Result<bool, ReconcilerError> {
        let rows = self.store.pending_webhooks(tick, BATCH_SIZE).await?;
        let full = rows.len() == BATCH_SIZE as usize;
        let mut progressed = false;
        for row in rows {
            let delivery = row.delivery;
            let repo = &delivery.receipt.wakeup.repo;
            if self
                .webhooks
                .processing
                .lock()
                .unwrap()
                .unrecorded
                .contains(&delivery.key)
            {
                continue;
            }
            let at = Utc::now().max(tick);
            let result = match self.store.record_webhook_attempt(delivery.key, at).await {
                Ok(()) => {
                    progressed = true;
                    self.process_webhook(&delivery, at).await
                }
                Err(err) => {
                    // No durable timestamp to exclude this key from the next burst.
                    self.webhooks
                        .processing
                        .lock()
                        .unwrap()
                        .unrecorded
                        .insert(delivery.key);
                    Err(err.into())
                }
            };
            let mut state = self.webhooks.processing.lock().unwrap();
            let status = state.repos.entry(repo.clone()).or_default();
            status.last_received_at = status.last_received_at.max(Some(delivery.received_at));
            if let Err(err) = result {
                status.failed = true;
                self.log_reconcile_error("webhook_projection", repo, None, &err);
            }
        }
        Ok(full && progressed)
    }

    async fn process_webhook(
        &self,
        delivery: &WebhookDelivery,
        at: DateTime<Utc>,
    ) -> Result<(), ReconcilerError> {
        let projected = self.project_webhook(delivery, at).await?;
        for target in projected.repairs {
            self.store
                .set_timeline_repair(&delivery.receipt.wakeup.repo, target, true)
                .await?;
        }
        self.store
            .complete_webhook(delivery.key, at, Utc::now().max(at))
            .await?;
        Ok(())
    }

    pub(super) async fn repair_batch(
        &self,
        now: DateTime<Utc>,
        after: Option<TimelineRepairKey>,
    ) -> Result<Option<TimelineRepairKey>, ReconcilerError> {
        let batch = self
            .store
            .timeline_repair_batch(after, BATCH_SIZE + 1)
            .await;
        self.webhooks.processing.lock().unwrap().repair_scan_failed = batch.is_err();
        let mut keys = batch?;
        let more = keys.len() > BATCH_SIZE as usize;
        keys.truncate(BATCH_SIZE as usize);
        let mut aborted = BTreeSet::new();
        for (repo, target) in &keys {
            if aborted.contains(repo)
                || (self.config.repos.iter().any(|r| !r.trim().is_empty())
                    && !self.config.repos.iter().any(|r| r.trim() == repo))
            {
                continue;
            }
            let result = self.repair_one(repo, *target, now).await;
            let mut state = self.webhooks.processing.lock().unwrap();
            let key = (repo.clone(), *target);
            if let Err(err) = result {
                state.failed_repairs.insert(key);
                if is_pass_abort_error(&err) {
                    aborted.insert(repo);
                }
                self.log_reconcile_error("webhook_repair", repo, Some(target.number()), &err);
            } else {
                state.failed_repairs.remove(&key);
            }
        }
        Ok(if more { keys.last().cloned() } else { None })
    }

    async fn repair_one(
        &self,
        repo: &str,
        target: GitHubTimelineTarget,
        now: DateTime<Utc>,
    ) -> Result<(), ReconcilerError> {
        let _guard = self.webhooks.lock_repo(repo).await;
        self.refresh_target(repo, target, now, true).await?;
        if !self
            .store
            .pending_timeline_repairs(repo)
            .await?
            .contains(&target)
        {
            self.store.set_timeline_repair(repo, target, false).await?;
        }
        Ok(())
    }
}
