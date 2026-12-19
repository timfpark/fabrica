use super::{
    DEFAULT_SWEEP_INTERVAL_SECONDS, GitHubTimelineReconciler, LIST_PAGE_SIZE, ReconcilerError,
};
use crate::lifecycle_queries::for_each_issue_lifecycle;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use fabrica_core::merge_ci::{
    CI_WINDOW, CiOutcome, CiReadFailure, Coverage, MergeCi, MergeCiUpdate, MergeKey,
};
use fabrica_core::regression::{REGRESSION_WINDOW, RegressionEvidence, RegressionUpdate};
use fabrica_core::reversal::{History, REVERSAL_WINDOW, ReversalEvidence, ReversalUpdate};
use fabrica_core::telemetry_api::{
    GitHubTimelineClient, GitHubTimelineClientError, IssuesQuery, RepoSyncStatus, TelemetryStore,
    TelemetryStoreError, TimeRangeQuery,
};
use serde_json::json;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

const DELIVERY_REFRESH_WINDOW: ChronoDuration = ChronoDuration::days(30);

impl<S: TelemetryStore + ?Sized, C: GitHubTimelineClient + ?Sized> GitHubTimelineReconciler<S, C> {
    /// Returns the last complete REST sweep per configured or reconciled repository
    /// (for `GET /v1/health`).
    pub fn repo_sync_statuses(&self) -> Vec<RepoSyncStatus> {
        let synced = self
            .sweep_checkpoints
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut repos: BTreeSet<String> = self
            .config
            .repos
            .iter()
            .map(|r| r.trim())
            .filter(|r| !r.is_empty())
            .map(ToString::to_string)
            .collect();
        repos.extend(synced.keys().cloned());
        repos
            .into_iter()
            .map(|repo| RepoSyncStatus {
                last_synced_at: synced.get(&repo).and_then(|s| s.boundary.last_synced_at),
                repo,
            })
            .collect()
    }

    /// Resolves the set of repositories to reconcile on this pass.
    ///
    /// When `config.repos` is non-empty, reconciliation is restricted strictly to that
    /// explicit allowlist. Otherwise, repositories are dynamically discovered from
    /// fleet state, issue lifecycles, participants, and original escalation targets.
    pub async fn discover_target_repos(&self) -> Result<Vec<String>, TelemetryStoreError> {
        let allowlist = self.config.allowlist();
        if !allowlist.is_empty() {
            return Ok(allowlist);
        }

        let mut discovered = BTreeSet::new();
        if let Some(receiver) = &self.receiver {
            discovered.extend(receiver.repositories().cloned());
        }

        for agent in self.store.list_fleet_agents(None, None).await? {
            let repo = agent.repo.trim();
            if !repo.is_empty() {
                discovered.insert(repo.to_string());
            }
        }

        for_each_issue_lifecycle(
            self.store.as_ref(),
            &IssuesQuery::default(),
            LIST_PAGE_SIZE,
            |lc| {
                let repo = lc.repo.trim();
                if !repo.is_empty() {
                    discovered.insert(repo.to_string());
                }
            },
        )
        .await?;

        for participant in self
            .store
            .list_issue_participants(&TimeRangeQuery::default(), None)
            .await?
        {
            let repo = participant.repo.trim();
            if !repo.is_empty() {
                discovered.insert(repo.to_string());
            }
        }

        for trigger in crate::escalations::list_triggers(self.store.as_ref(), None).await? {
            let repo = trigger.record.repo.trim();
            if !repo.is_empty() && trigger.record.pr_number.is_some_and(|n| n > 0) {
                discovered.insert(repo.to_owned());
            }
        }

        Ok(discovered.into_iter().collect())
    }

    /// Runs the background polling loop (default 60s active/handoff poll, 300s sweep)
    /// until `shutdown` transitions to `true` or its sender is dropped.
    pub async fn run_until_shutdown(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        tokio::select! {
            biased;
            () = wait_for_shutdown(&mut shutdown) => {}
            () = self.run_webhook_drain() => {}
            () = self.run_merge_ci() => {}
            () = self.run_polls() => {}
        }
    }

    async fn run_merge_ci(&self) {
        let mut tick = tokio::time::interval(Duration::from_secs(DEFAULT_SWEEP_INTERVAL_SECONDS));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if let Err(err) = self.reconcile_merge_ci(Utc::now()).await {
                self.log_reconcile_error("merge_ci", "*", None, &err);
            }
            if let Err(err) = self.reconcile_regressions(Utc::now()).await {
                self.log_reconcile_error("regressions", "*", None, &err);
            }
            if let Err(err) = self.reconcile_reversals(Utc::now()).await {
                self.log_reconcile_error("reversals", "*", None, &err);
            }
        }
    }

    /// Advance one bounded, restartable first-parent walk per due delivery.
    pub async fn reconcile_reversals(&self, now: DateTime<Utc>) -> Result<(), ReconcilerError> {
        let repos = self.config.allowlist();
        for merge in self.store.due_reversals(&repos, now).await? {
            let deadline = merge.merged_at + REVERSAL_WINDOW;
            let mut prior = self
                .store
                .reversals(&merge.key)
                .await?
                .filter(|prior| prior.delivery == merge)
                .unwrap_or(ReversalEvidence {
                    delivery: merge,
                    history: History::default(),
                    pending: None,
                    read_failed: false,
                });
            let mut stop = false;
            let evidence = match self.client.fetch_reversals(&prior).await {
                Ok(snapshot) => snapshot,
                Err(err) => {
                    stop = matches!(
                        err,
                        GitHubTimelineClientError::RateLimited(_)
                            | GitHubTimelineClientError::Auth(_)
                    );
                    let key = &prior.delivery.key;
                    self.log_reconcile_error(
                        "reversals",
                        &key.repo,
                        Some(key.pr_number),
                        &err.into(),
                    );
                    prior.read_failed = true;
                    if !stop {
                        // A rewritten branch can leave a saved cursor permanently unreachable.
                        prior.pending = None;
                    }
                    prior
                }
            };
            let next_check = if evidence.read_failed {
                Some(now + ChronoDuration::hours(1))
            } else if evidence.pending.is_some() {
                Some(now + ChronoDuration::minutes(5))
            } else if now < deadline {
                Some((now + ChronoDuration::hours(1)).min(deadline))
            } else if evidence
                .history
                .source_through
                .is_none_or(|through| through < deadline)
            {
                Some(now + ChronoDuration::hours(1))
            } else if now - evidence.delivery.merged_at >= DELIVERY_REFRESH_WINDOW
                && evidence.coverage_at(now) == Coverage::Covered
            {
                None
            } else {
                Some(now + ChronoDuration::weeks(1))
            };
            self.store
                .record_reversals(ReversalUpdate {
                    checked_at: now,
                    next_check,
                    evidence,
                })
                .await?;
            if stop {
                break;
            }
        }
        Ok(())
    }

    /// A closed PR can receive a correction long after CI polling has stopped.
    pub async fn reconcile_regressions(&self, now: DateTime<Utc>) -> Result<(), ReconcilerError> {
        let repos = self.config.allowlist();
        for merge in self.store.due_regressions(&repos, now).await? {
            let mut stop = false;
            let deadline = merge.merged_at + REGRESSION_WINDOW;
            let evidence = match self.client.fetch_regressions(&merge).await {
                Ok(snapshot) => snapshot,
                Err(err) => {
                    stop = matches!(
                        err,
                        GitHubTimelineClientError::RateLimited(_)
                            | GitHubTimelineClientError::Auth(_)
                    );
                    self.log_reconcile_error(
                        "regressions",
                        &merge.key.repo,
                        Some(merge.key.pr_number),
                        &err.into(),
                    );
                    let mut previous = self
                        .store
                        .regressions(&merge.key)
                        .await?
                        .filter(|prior| prior.delivery == merge)
                        .unwrap_or(RegressionEvidence {
                            delivery: merge,
                            reports: Vec::new(),
                            source_through: None,
                        });
                    previous.source_through = None;
                    previous
                }
            };
            let next_check = if now < deadline {
                (now + ChronoDuration::hours(1)).min(deadline)
            } else if evidence
                .source_through
                .is_none_or(|through| through < deadline)
            {
                now + ChronoDuration::hours(1)
            } else {
                now + ChronoDuration::days(7)
            };
            self.store
                .record_regressions(RegressionUpdate {
                    checked_at: now,
                    next_check,
                    evidence,
                })
                .await?;
            if stop {
                break;
            }
        }
        Ok(())
    }

    async fn observe_merge(&self, key: &MergeKey) -> Result<MergeCi, TelemetryStoreError> {
        let (verified, err) = match self.client.verify_merge(key).await {
            Ok(Some(merge)) => match self.client.fetch_merge_ci(&merge).await {
                Ok(ci) => return Ok(ci),
                Err(err) => (Some(merge), err),
            },
            Ok(None) => return Ok(MergeCi::default()),
            Err(err) => (None, err),
        };
        let mut ci = self.store.merge_ci(key).await?.unwrap_or_default();
        if verified.is_some() && verified != ci.delivery {
            // A corrected merge must never inherit the previous SHA's evidence.
            ci = MergeCi {
                delivery: verified,
                ..MergeCi::default()
            };
        }
        ci.read_failure = Some(match err {
            GitHubTimelineClientError::RateLimited(_) => CiReadFailure::RateLimited,
            GitHubTimelineClientError::Auth(_) => CiReadFailure::Permission,
            GitHubTimelineClientError::Request(_) => CiReadFailure::Unavailable,
        });
        self.log_reconcile_error("merge_ci", &key.repo, Some(key.pr_number), &err.into());
        Ok(ci)
    }

    /// Independent of active lifecycle polling: closed deliveries still need late CI.
    pub async fn reconcile_merge_ci(&self, now: DateTime<Utc>) -> Result<(), ReconcilerError> {
        let repos = self.config.allowlist();
        for key in self.store.due_merge_ci(&repos, now).await? {
            let evidence = self.observe_merge(&key).await?;
            if evidence.read_failure.is_none() && evidence.outcome() == CiOutcome::Incomplete {
                eprintln!(
                    "fabrica-telemetry reconciler merge_ci incomplete for {}#{}",
                    key.repo, key.pr_number
                );
            }
            let stop = matches!(
                evidence.read_failure,
                Some(CiReadFailure::RateLimited | CiReadFailure::Permission)
            );
            let next_check = match evidence.delivery.as_ref().map(|m| now - m.merged_at) {
                _ if evidence.read_failure.is_some() => Some(now + ChronoDuration::hours(1)),
                Some(age) if age < CI_WINDOW => {
                    Some(now + ChronoDuration::hours(1).min(CI_WINDOW - age))
                }
                Some(age) if age >= DELIVERY_REFRESH_WINDOW => None,
                _ => Some(now + ChronoDuration::days(7)),
            };
            self.store
                .record_merge_ci(MergeCiUpdate {
                    key,
                    checked_at: now,
                    next_check,
                    evidence,
                })
                .await?;
            if stop {
                break;
            }
        }
        Ok(())
    }

    async fn run_polls(&self) {
        let start = tokio::time::Instant::now();
        let mut active_tick = tokio::time::interval_at(start, self.config.active_poll_interval);
        active_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut after = None;
        let mut topology_after = None;

        let mut sweep_tick = tokio::time::interval_at(start, self.config.sweep_interval);
        sweep_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            // Consume coincident deadlines together, including the initial ticks.
            let (active, sweep) = std::future::poll_fn(|cx| {
                let active = active_tick.poll_tick(cx).is_ready();
                let sweep = sweep_tick.poll_tick(cx).is_ready();
                if active || sweep {
                    std::task::Poll::Ready((active, sweep))
                } else {
                    std::task::Poll::Pending
                }
            })
            .await;
            let now = Utc::now();
            if active {
                self.report_processing(now).await;
                match self.repair_batch(now, after.take()).await {
                    Ok(next) => after = next,
                    Err(err) => self.log_reconcile_error("repair_queue", "*", None, &err),
                }
                match self.backfill_topology(now, topology_after.as_ref()).await {
                    Ok(next) => topology_after = next,
                    Err(err) => self.log_reconcile_error("topology_queue", "*", None, &err.into()),
                }
            }
            self.poll_repositories(active, sweep, now).await;
        }
    }

    fn defer_active(&self, repo: &str, now: DateTime<Utc>) -> bool {
        let status = self.webhook_status(repo);
        !status.failed
            && status.last_received_at.is_some_and(|received| {
                (now - received)
                    .to_std()
                    .is_ok_and(|age| age < self.config.sweep_interval)
            })
            && self
                .sweep_checkpoints
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(repo)
                .is_some_and(|s| !s.failed)
            && self
                .linkage_retries
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(repo)
                .is_none_or(HashMap::is_empty)
    }

    pub(super) async fn poll_repositories(&self, active: bool, sweep: bool, now: DateTime<Utc>) {
        let repos = match self.discover_target_repos().await {
            Ok(repos) => repos,
            Err(err) => {
                self.log_reconcile_error("discover_repos", "*", None, &err.into());
                return;
            }
        };
        for repo in &repos {
            let run_active = if self.defer_active(repo, now) {
                sweep
            } else {
                active
            };
            if sweep {
                let since = self.initial_sweep_since(now);
                if let Err(err) = self.sweep_pass(repo, since, now, run_active).await {
                    self.log_reconcile_error("sweep_pass", repo, None, &err);
                }
            } else if run_active && let Err(err) = self.reconcile_active_issues(repo, now).await {
                self.log_reconcile_error("active_pass", repo, None, &err);
            }
        }
        if sweep {
            for status in self.repo_sync_statuses() {
                (self.diagnostic_sink)(json!({
                    "event":"telemetry.rest_sweep", "repo":self.redactor.redact(&status.repo),
                    "last_synced_at":status.last_synced_at,
                }));
            }
        }
    }

    pub(super) fn initial_sweep_since(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        let lookback = ChronoDuration::from_std(self.config.sweep_lookback)
            .unwrap_or_else(|_| ChronoDuration::seconds(3600));
        now - lookback
    }
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}
