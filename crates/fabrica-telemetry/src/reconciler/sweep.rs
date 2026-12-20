use super::{
    GitHubTimelineReconciler, IssueRead, ReconcilePassSummary, ReconcilerError, SweepCheckpoint,
    is_pass_abort_error,
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use fabrica_core::telemetry_api::{
    ConditionalResponse, GitHubSweepCheckpoint, GitHubTimelineClient, GitHubTimelineClientError,
    TelemetryStore, TelemetryStoreError,
};
use std::collections::BTreeMap;

const SWEEP_OVERLAP_SECONDS: i64 = 30;

impl<S: TelemetryStore + ?Sized, C: GitHubTimelineClient + ?Sized> GitHubTimelineReconciler<S, C> {
    /// Sweeps recently updated GitHub issues. The initial `since` is pinned before
    /// requesting the first page; restarts resume from the durable boundary.
    pub async fn reconcile_sweep(
        &self,
        repo: &str,
        since: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<ReconcilePassSummary, ReconcilerError> {
        self.sweep_pass(repo, since, now, false).await
    }

    async fn begin_sweep(
        &self,
        repo: &str,
        since: DateTime<Utc>,
    ) -> Result<(DateTime<Utc>, Option<String>), TelemetryStoreError> {
        if let Some(state) = self
            .sweep_checkpoints
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(repo)
        {
            // A cancellation or early return must restore ordinary active polling.
            state.failed = true;
            return Ok((state.boundary.since, state.etag.take()));
        }
        let boundary = self
            .store
            .checkpoint_github_sweep(
                repo,
                GitHubSweepCheckpoint {
                    since,
                    last_synced_at: None,
                },
            )
            .await?;
        self.sweep_checkpoints
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                repo.into(),
                SweepCheckpoint {
                    boundary,
                    etag: None,
                    failed: true,
                },
            );
        Ok((boundary.since, None))
    }

    pub(super) async fn sweep_pass(
        &self,
        repo: &str,
        since: DateTime<Utc>,
        now: DateTime<Utc>,
        include_active: bool,
    ) -> Result<ReconcilePassSummary, ReconcilerError> {
        let _guard = self.webhooks.lock_repo(repo).await;
        let checkpoint = self.begin_sweep(repo, since).await;
        let active_complete = if include_active {
            match self.active_pass(repo, now).await {
                Ok(summary) => summary.failed_issues == 0,
                Err(err) if is_pass_abort_error(&err) => return Err(err),
                Err(err) => {
                    self.log_reconcile_error("active_pass", repo, None, &err);
                    false
                }
            }
        } else {
            true
        };
        let (since, cached_etag) = checkpoint?;
        let response = self
            .client
            .list_recently_updated_issues(repo, since, cached_etag.as_deref())
            .await?;

        let mut summary = ReconcilePassSummary {
            repo: repo.to_string(),
            ..ReconcilePassSummary::default()
        };

        let etag = match response {
            ConditionalResponse::NotModified => {
                if cached_etag.is_none() {
                    return Err(GitHubTimelineClientError::Request(
                        "uncached sweep returned 304".into(),
                    )
                    .into());
                }
                summary.not_modified = true;
                cached_etag
            }
            ConditionalResponse::Modified { value, etag } => {
                let keys: Vec<_> = value
                    .iter()
                    .filter(|snapshot| !self.is_backlog_issue_snapshot(snapshot))
                    .map(|snapshot| (repo.to_owned(), snapshot.number))
                    .collect();
                let lifecycles = if keys.is_empty() {
                    BTreeMap::new()
                } else {
                    self.store.get_issue_lifecycles_batch(&keys).await?
                };

                for snapshot in value {
                    if self.is_backlog_issue_snapshot(&snapshot) {
                        if let Err(err) = self
                            .store
                            .delete_issue_lifecycle(repo, snapshot.number)
                            .await
                        {
                            let reconciler_err = ReconcilerError::Store(err);
                            summary.failed_issues += 1;
                            self.log_reconcile_error(
                                "sweep_issue",
                                repo,
                                Some(snapshot.number),
                                &reconciler_err,
                            );
                            continue;
                        }
                        self.mark_backlog_issue_excluded(repo, snapshot.number, true);
                        continue;
                    }
                    let existing = lifecycles.get(&(repo.to_owned(), snapshot.number));
                    match self
                        .reconcile_issue_with_existing(
                            repo,
                            snapshot.number,
                            IssueRead::Poll(Some(&snapshot)),
                            existing,
                            now,
                        )
                        .await
                    {
                        Ok(Some(outcome)) => {
                            summary.issues_reconciled += 1;
                            summary.inserted_github_events += outcome.inserted_github_events;
                            summary.emitted_reconciled_events +=
                                outcome.emitted_reconciled_events.len();
                        }
                        Ok(None) => {}
                        Err(err) if is_pass_abort_error(&err) => {
                            return Err(err);
                        }
                        Err(err) => {
                            summary.failed_issues += 1;
                            self.log_reconcile_error(
                                "sweep_issue",
                                repo,
                                Some(snapshot.number),
                                &err,
                            );
                        }
                    }
                }

                etag.filter(|tag| !tag.trim().is_empty())
            }
        };

        if active_complete && summary.failed_issues == 0 {
            let boundary = self
                .store
                .checkpoint_github_sweep(
                    repo,
                    GitHubSweepCheckpoint {
                        since: now - ChronoDuration::seconds(SWEEP_OVERLAP_SECONDS),
                        last_synced_at: Some(now),
                    },
                )
                .await?;
            self.sweep_checkpoints
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    repo.to_owned(),
                    SweepCheckpoint {
                        boundary,
                        etag,
                        failed: false,
                    },
                );
        }

        Ok(summary)
    }
}
