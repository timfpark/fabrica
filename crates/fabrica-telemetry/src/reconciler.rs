use crate::issues::for_each_issue_lifecycle;
use crate::stream::TelemetryEventHub;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use fabrica_core::config::LogLevel;
use fabrica_core::secret::SecretRedactor;
use fabrica_core::stage::{Stage, StageId};
use fabrica_core::telemetry::{CorrelationContext, LogRecord, compute_issue_trace_id, events};
use fabrica_core::telemetry_api::{
    ConditionalResponse, GitHubIssueSnapshot, GitHubPrSnapshot, GitHubTimelineBatch,
    GitHubTimelineClient, GitHubTimelineClientError, IssueLifecycleStatus, IssueLifecycleSummary,
    IssuesQuery, RepoSyncStatus, StoredGitHubTimelineEvent, StoredTelemetryEvent, TelemetryStore,
    TelemetryStoreError, TimeRangeQuery, TimelineDecompositionInput, decompose_issue_timeline,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

/// Default poll interval for active and `awaiting_human_merge` issues per ADR 0007 Section 5.
pub const DEFAULT_ACTIVE_POLL_INTERVAL_SECONDS: u64 = 60;

/// Default sweep interval for recently updated issues per ADR 0007 Section 5.
pub const DEFAULT_SWEEP_INTERVAL_SECONDS: u64 = 300;

/// Default initial lookback window for the first sweep pass (1 hour).
pub const DEFAULT_SWEEP_LOOKBACK_SECONDS: u64 = 3600;

/// Default synthetic agent identifier recorded on reconciled milestone events.
pub const DEFAULT_RECONCILER_AGENT: &str = "github-reconciler";

/// Default label identifying the central Backlog Issue excluded from `issue_lifecycles`.
pub const DEFAULT_BACKLOG_LABEL: &str = fabrica_core::init::BACKLOG_ISSUE_LABEL;

const LIST_PAGE_SIZE: usize = 100;
const SWEEP_OVERLAP_SECONDS: i64 = 30;

/// Configuration for [`GitHubTimelineReconciler`].
#[derive(Debug, Clone)]
pub struct ReconcilerConfig {
    pub repos: Vec<String>,
    pub active_poll_interval: Duration,
    pub sweep_interval: Duration,
    pub sweep_lookback: Duration,
    pub reconciler_agent: String,
    pub backlog_label: String,
}

impl Default for ReconcilerConfig {
    fn default() -> Self {
        Self {
            repos: Vec::new(),
            active_poll_interval: Duration::from_secs(DEFAULT_ACTIVE_POLL_INTERVAL_SECONDS),
            sweep_interval: Duration::from_secs(DEFAULT_SWEEP_INTERVAL_SECONDS),
            sweep_lookback: Duration::from_secs(DEFAULT_SWEEP_LOOKBACK_SECONDS),
            reconciler_agent: DEFAULT_RECONCILER_AGENT.to_string(),
            backlog_label: DEFAULT_BACKLOG_LABEL.to_string(),
        }
    }
}

impl ReconcilerConfig {
    pub fn for_repos(repos: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            repos: repos.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReconcilerError {
    #[error("telemetry store error during reconciliation: {0}")]
    Store(#[from] TelemetryStoreError),

    #[error("GitHub timeline client error during reconciliation: {0}")]
    GitHub(#[from] GitHubTimelineClientError),
}

/// Result of reconciling a single `(repo, issue_number)`.
#[derive(Debug, Clone, PartialEq)]
pub struct ReconcileIssueOutcome {
    pub lifecycle: IssueLifecycleSummary,
    pub inserted_github_events: usize,
    pub emitted_reconciled_events: Vec<String>,
}

/// Aggregate summary of an active-issue or sweep reconciliation pass for one repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcilePassSummary {
    pub repo: String,
    pub issues_reconciled: usize,
    pub failed_issues: usize,
    pub inserted_github_events: usize,
    pub emitted_reconciled_events: usize,
    pub not_modified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum EtagKey {
    IssueTimeline(String, u64),
    PrTimeline(String, u64),
    IssueSnapshot(String, u64),
    PrSnapshot(String, u64),
}

struct SweepCheckpoint {
    since: DateTime<Utc>,
    etag: Option<String>,
}

/// Read-only background GitHub timeline reconciler programmed against `fabrica-core`'s
/// [`TelemetryStore`] and [`GitHubTimelineClient`] port traits (ADR 0007 Section 5).
pub struct GitHubTimelineReconciler<S: TelemetryStore + ?Sized, C: GitHubTimelineClient + ?Sized> {
    store: Arc<S>,
    client: Arc<C>,
    config: ReconcilerConfig,
    redactor: SecretRedactor,
    event_hub: Option<TelemetryEventHub>,
    etags: RwLock<HashMap<EtagKey, String>>,
    excluded_backlog_issues: RwLock<HashSet<(String, u64)>>,
    last_synced_at: RwLock<BTreeMap<String, DateTime<Utc>>>,
    sweep_checkpoints: RwLock<BTreeMap<String, SweepCheckpoint>>,
}

impl<S: TelemetryStore + ?Sized, C: GitHubTimelineClient + ?Sized> GitHubTimelineReconciler<S, C> {
    pub fn new(store: Arc<S>, client: Arc<C>, config: ReconcilerConfig) -> Self {
        Self {
            store,
            client,
            config,
            redactor: SecretRedactor::new(),
            event_hub: None,
            etags: RwLock::new(HashMap::new()),
            excluded_backlog_issues: RwLock::new(HashSet::new()),
            last_synced_at: RwLock::new(BTreeMap::new()),
            sweep_checkpoints: RwLock::new(BTreeMap::new()),
        }
    }

    #[must_use]
    pub fn with_redactor(mut self, redactor: SecretRedactor) -> Self {
        self.redactor = redactor;
        self
    }

    /// Attaches a live [`TelemetryEventHub`] so reconciled issue lifecycles and synthetic
    /// milestone events are broadcast to SSE subscribers without coupling reconciliation to HTTP.
    #[must_use]
    pub fn with_event_hub(mut self, hub: TelemetryEventHub) -> Self {
        self.event_hub = Some(hub);
        self
    }

    pub fn config(&self) -> &ReconcilerConfig {
        &self.config
    }

    /// Returns the last successful sync timestamp per configured or reconciled repository
    /// (for `GET /v1/health`).
    pub fn repo_sync_statuses(&self) -> Vec<RepoSyncStatus> {
        let synced = self
            .last_synced_at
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
                last_synced_at: synced.get(&repo).copied(),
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
        let allowlist: BTreeSet<String> = self
            .config
            .repos
            .iter()
            .map(|r| r.trim())
            .filter(|r| !r.is_empty())
            .map(ToString::to_string)
            .collect();
        if !allowlist.is_empty() {
            return Ok(allowlist.into_iter().collect());
        }

        let mut discovered = BTreeSet::new();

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

    fn get_etag(&self, key: &EtagKey) -> Option<String> {
        self.etags
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    fn set_etag(&self, key: EtagKey, etag: Option<String>) {
        let mut cache = self
            .etags
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(tag) = etag.filter(|t| !t.trim().is_empty()) {
            cache.insert(key, tag);
        } else {
            cache.remove(&key);
        }
    }

    fn log_reconcile_error(
        &self,
        operation: &str,
        repo: &str,
        issue_number: Option<u64>,
        err: &ReconcilerError,
    ) {
        let redacted = self.redactor.redact(&err.to_string());
        if let Some(issue) = issue_number {
            eprintln!(
                "fabrica-telemetry reconciler {operation} failed for {repo}#{issue}: {redacted}"
            );
        } else {
            eprintln!("fabrica-telemetry reconciler {operation} failed for {repo}: {redacted}");
        }
    }

    fn record_repo_sync(&self, repo: &str, now: DateTime<Utc>) {
        self.last_synced_at
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(repo.to_string(), now);
    }

    fn is_backlog_issue_snapshot(&self, snapshot: &GitHubIssueSnapshot) -> bool {
        let target = self.config.backlog_label.trim();
        if target.is_empty() {
            return false;
        }
        snapshot
            .labels
            .iter()
            .any(|label| label.trim().eq_ignore_ascii_case(target))
    }

    fn mark_backlog_issue_excluded(&self, repo: &str, issue_number: u64, excluded: bool) {
        let mut set = self
            .excluded_backlog_issues
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (repo.to_string(), issue_number);
        if excluded {
            set.insert(key);
        } else {
            set.remove(&key);
        }
    }

    fn is_excluded_backlog_issue(&self, repo: &str, issue_number: u64) -> bool {
        self.excluded_backlog_issues
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&(repo.to_string(), issue_number))
    }

    /// Reconciles all active, escalated, and `awaiting_human_merge` issues for `repo`
    /// plus the original threads recorded by escalation triggers.
    pub async fn reconcile_active_issues(
        &self,
        repo: &str,
        now: DateTime<Utc>,
    ) -> Result<ReconcilePassSummary, ReconcilerError> {
        let query = IssuesQuery {
            range: TimeRangeQuery {
                repo: Some(repo.to_owned()),
                ..TimeRangeQuery::default()
            },
            ..IssuesQuery::default()
        };
        let mut target_issues = BTreeMap::new();
        let mut excluded_participant_issues = BTreeSet::new();
        for participant in self
            .store
            .list_issue_participants(&query.range, None)
            .await?
        {
            if self.is_excluded_backlog_issue(repo, participant.issue_number) {
                excluded_participant_issues.insert(participant.issue_number);
            } else {
                target_issues.insert(participant.issue_number, None);
            }
        }

        let mut target_prs = BTreeSet::new();
        for trigger in crate::escalations::list_triggers(self.store.as_ref(), Some(repo)).await? {
            let Some(pr) = trigger.record.pr_number.filter(|n| *n > 0) else {
                continue;
            };
            target_prs.insert(pr);
            if let Some(issue) = trigger.record.issue_number.filter(|n| *n > 0)
                && !self.is_excluded_backlog_issue(repo, issue)
            {
                target_issues.insert(issue, None);
            }
        }

        // Resolve tentative targets before any writes or GitHub calls. Only keep
        // full rows for work that still needs polling, not all terminal history.
        for_each_issue_lifecycle(self.store.as_ref(), &query, LIST_PAGE_SIZE, |lc| {
            excluded_participant_issues.remove(&lc.issue_number);
            if lc.status == IssueLifecycleStatus::Closed
                || (lc.status == IssueLifecycleStatus::Merged && lc.closed_at.is_some())
            {
                target_issues.remove(&lc.issue_number);
            } else {
                target_issues.insert(lc.issue_number, Some(lc));
            }
        })
        .await?;

        let mut summary = ReconcilePassSummary {
            repo: repo.to_string(),
            ..ReconcilePassSummary::default()
        };

        for issue_number in excluded_participant_issues {
            if let Err(err) = self.store.delete_issue_lifecycle(repo, issue_number).await {
                let reconciler_err = ReconcilerError::Store(err);
                summary.failed_issues += 1;
                self.log_reconcile_error("active_issue", repo, Some(issue_number), &reconciler_err);
            }
        }

        // Refresh PR evidence before materializing issues that join these timelines.
        self.reconcile_escalation_prs(repo, target_prs, &mut summary)
            .await?;
        for (issue_number, existing) in target_issues {
            match self
                .reconcile_issue_with_existing(repo, issue_number, None, existing.as_ref(), now)
                .await
            {
                Ok(Some(outcome)) => {
                    summary.issues_reconciled += 1;
                    summary.inserted_github_events += outcome.inserted_github_events;
                    summary.emitted_reconciled_events += outcome.emitted_reconciled_events.len();
                }
                Ok(None) => {}
                Err(err) if is_pass_abort_error(&err) => {
                    return Err(err);
                }
                Err(err) => {
                    summary.failed_issues += 1;
                    self.log_reconcile_error("active_issue", repo, Some(issue_number), &err);
                }
            }
        }

        self.record_repo_sync(repo, now);
        Ok(summary)
    }

    async fn reconcile_escalation_prs(
        &self,
        repo: &str,
        mut target_prs: BTreeSet<u64>,
        summary: &mut ReconcilePassSummary,
    ) -> Result<(), ReconcilerError> {
        // A closed PR can reopen. Only a recorded PR timeline merge is terminal.
        let numbers: Vec<_> = target_prs.iter().copied().collect();
        for event in self.store.list_github_work_events(repo, &numbers).await? {
            if event.entity_type == "pr" && event.event_type == "merged" {
                target_prs.remove(&event.entity_number);
            }
        }
        for pr in target_prs {
            match self.reconcile_escalation_pr(repo, pr).await {
                Ok(count) => summary.inserted_github_events += count,
                Err(err) if is_pass_abort_error(&err) => return Err(err),
                Err(err) => {
                    summary.failed_issues += 1;
                    self.log_reconcile_error("escalation_pr", repo, Some(pr), &err);
                }
            }
        }

        Ok(())
    }

    async fn reconcile_escalation_pr(&self, repo: &str, pr: u64) -> Result<usize, ReconcilerError> {
        let key = EtagKey::PrTimeline(repo.to_owned(), pr);
        let cached = self.get_etag(&key);
        // GitHub serves both thread kinds through /issues/{number}/timeline.
        let ConditionalResponse::Modified { value, etag } = self
            .client
            .fetch_issue_timeline(repo, pr, cached.as_deref())
            .await?
        else {
            return Ok(0);
        };
        let mut value = value.events;
        value.retain(|event| {
            matches!(
                event.event_type.as_str(),
                "labeled" | "unlabeled" | "closed" | "reopened" | "merged"
            )
        });
        for event in &mut value {
            event.entity_type = "pr".into();
            event.pr_number = Some(pr);
        }
        let mut inserted = 0;
        if !value.is_empty() {
            let mut changes = crate::fleet::FleetChanges::default();
            if self.event_hub.is_some() {
                changes.watch(self.store.as_ref(), repo).await?;
            }
            inserted = self.store.upsert_github_timeline_events(&value).await?;
            if let Some(hub) = &self.event_hub {
                changes.publish(self.store.as_ref(), hub).await;
            }
        }
        self.set_etag(key, etag);
        Ok(inserted)
    }

    /// Sweeps recently updated GitHub issues for `repo` since `since` using conditional
    /// `ETag` polling and reconciles each returned issue.
    pub async fn reconcile_sweep(
        &self,
        repo: &str,
        since: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<ReconcilePassSummary, ReconcilerError> {
        // Pin the initial lookback before any fallible work so it cannot slide past a failed issue.
        let cached_etag = self
            .sweep_checkpoints
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(repo.to_owned())
            .or_insert(SweepCheckpoint { since, etag: None })
            .etag
            .clone();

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
                            Some(&snapshot),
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

        if summary.failed_issues == 0 {
            let checkpoint = SweepCheckpoint {
                since: now - ChronoDuration::seconds(SWEEP_OVERLAP_SECONDS),
                etag,
            };
            self.sweep_checkpoints
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(repo.to_owned(), checkpoint);
        }

        self.record_repo_sync(repo, now);
        Ok(summary)
    }

    /// Reconciles a single `(repo, issue_number)` against GitHub's timeline and issue/PR
    /// snapshots, deduplicates milestones into `github_timeline_events`, emits synthetic
    /// `pr.merged_reconciled` / `issue.completed_reconciled` events when a human merges a
    /// `pr.handoff_human_merge` PR, and materializes `issue_lifecycles`.
    ///
    /// Returns `Ok(None)` without materializing `issue_lifecycles` (and purges any
    /// pre-existing `issue_lifecycles` and `issue_participants` rows) when the issue
    /// carries the configured central Backlog Issue label (`config.backlog_label`,
    /// default `fabrica:backlog`).
    pub async fn reconcile_issue(
        &self,
        repo: &str,
        issue_number: u64,
        prefetched_snapshot: Option<&GitHubIssueSnapshot>,
        now: DateTime<Utc>,
    ) -> Result<Option<ReconcileIssueOutcome>, ReconcilerError> {
        let existing = self.store.get_issue_lifecycle(repo, issue_number).await?;
        self.reconcile_issue_with_existing(
            repo,
            issue_number,
            prefetched_snapshot,
            existing.as_ref(),
            now,
        )
        .await
    }

    async fn reconcile_issue_with_existing(
        &self,
        repo: &str,
        issue_number: u64,
        prefetched_snapshot: Option<&GitHubIssueSnapshot>,
        existing: Option<&IssueLifecycleSummary>,
        now: DateTime<Utc>,
    ) -> Result<Option<ReconcileIssueOutcome>, ReconcilerError> {
        let mut changes = crate::fleet::FleetChanges::default();
        // A subscriber may connect while the GitHub requests are in flight.
        if self.event_hub.is_some() {
            changes.watch(self.store.as_ref(), repo).await?;
        }
        let result = self
            .reconcile_and_store(
                repo,
                issue_number,
                prefetched_snapshot,
                existing,
                now,
                &mut changes,
            )
            .await;
        // Timeline writes can commit even if a subsequent GitHub fetch fails.
        if let Some(hub) = &self.event_hub {
            changes.publish(self.store.as_ref(), hub).await;
        }
        result
    }

    async fn reconcile_and_store(
        &self,
        repo: &str,
        issue_number: u64,
        prefetched_snapshot: Option<&GitHubIssueSnapshot>,
        existing: Option<&IssueLifecycleSummary>,
        now: DateTime<Utc>,
        changes: &mut crate::fleet::FleetChanges,
    ) -> Result<Option<ReconcileIssueOutcome>, ReconcilerError> {
        let mut batch = GitHubTimelineBatch::default();
        let mut pending_etags: Vec<(EtagKey, Option<String>)> = Vec::new();

        // 1. Authoritative issue snapshot
        let fetched_snapshot = if let Some(snap) = prefetched_snapshot {
            Some(snap.clone())
        } else {
            let key = EtagKey::IssueSnapshot(repo.to_string(), issue_number);
            let etag = self.get_etag(&key);
            match self
                .client
                .fetch_issue_snapshot(repo, issue_number, etag.as_deref())
                .await?
            {
                ConditionalResponse::NotModified => None,
                ConditionalResponse::Modified { value, etag } => {
                    pending_etags.push((key, etag));
                    Some(value)
                }
            }
        };

        if let Some(snap) = fetched_snapshot.as_ref() {
            if self.is_backlog_issue_snapshot(snap) {
                self.store
                    .delete_issue_lifecycle(repo, issue_number)
                    .await?;
                self.mark_backlog_issue_excluded(repo, issue_number, true);
                for (key, etag) in pending_etags {
                    self.set_etag(key, etag);
                }
                return Ok(None);
            }
            self.mark_backlog_issue_excluded(repo, issue_number, false);
        } else if self.is_excluded_backlog_issue(repo, issue_number) {
            self.store
                .delete_issue_lifecycle(repo, issue_number)
                .await?;
            return Ok(None);
        }

        if let Some(snap) = fetched_snapshot.as_ref() {
            batch.events.push(StoredGitHubTimelineEvent {
                repo: repo.to_string(),
                entity_type: "issue".to_string(),
                entity_number: issue_number,
                github_event_id: format!("snapshot:issue:{issue_number}:created"),
                event_type: "created".to_string(),
                actor: None,
                label_name: None,
                pr_number: None,
                merge_commit_sha: None,
                state_reason: None,
                occurred_at: snap.created_at,
            });
            if let Some(closed_at) = snap.closed_at {
                batch.events.push(StoredGitHubTimelineEvent {
                    repo: repo.to_string(),
                    entity_type: "issue".to_string(),
                    entity_number: issue_number,
                    github_event_id: format!("snapshot:issue:{issue_number}:closed"),
                    event_type: "closed".to_string(),
                    actor: None,
                    label_name: None,
                    pr_number: None,
                    merge_commit_sha: None,
                    state_reason: snap.state_reason.clone(),
                    occurred_at: closed_at,
                });
            }
        }

        // 2. Issue timeline events (labels, cross-references, close/reopen)
        let tl_key = EtagKey::IssueTimeline(repo.to_string(), issue_number);
        let tl_etag = self.get_etag(&tl_key);
        if let ConditionalResponse::Modified { value, etag } = self
            .client
            .fetch_issue_timeline(repo, issue_number, tl_etag.as_deref())
            .await?
        {
            pending_etags.push((tl_key, etag));
            batch.events.extend(value.events);
            batch.legacy_links = value.legacy_links;
        }

        let mut inserted_github_events = if batch.events.is_empty() {
            0
        } else {
            self.store.apply_github_timeline(batch).await?
        };

        // 3. Load runner events + stored GitHub timeline events to determine linked PR
        let issue_trace_id = compute_issue_trace_id(repo, issue_number);
        let mut runner_events: Vec<LogRecord> = self
            .store
            .get_issue_events(repo, &issue_trace_id)
            .await?
            .into_iter()
            .map(|e| e.record)
            .collect();
        let mut github_events = self
            .store
            .get_issue_github_timeline(repo, issue_number)
            .await?;

        let pr_number = resolve_pr_number(&runner_events, &github_events);

        // 4. Fetch linked PR snapshot for authoritative merged_at / merged_by / merge_commit_sha
        let mut pr_snapshot: Option<GitHubPrSnapshot> = None;
        if let Some(pr_num) = pr_number {
            let pr_key = EtagKey::PrSnapshot(repo.to_string(), pr_num);
            let pr_etag = self.get_etag(&pr_key);
            if let ConditionalResponse::Modified { value, etag } = self
                .client
                .fetch_pr_snapshot(repo, pr_num, pr_etag.as_deref())
                .await?
            {
                pending_etags.push((pr_key, etag));
                if let Some(merged_at) = value.merged_at {
                    let merge_ev = StoredGitHubTimelineEvent {
                        repo: repo.to_string(),
                        entity_type: "issue".to_string(),
                        entity_number: issue_number,
                        github_event_id: format!("snapshot:pr:{pr_num}:merged"),
                        event_type: "merged".to_string(),
                        actor: value.merged_by.clone(),
                        label_name: None,
                        pr_number: Some(pr_num),
                        merge_commit_sha: value.merge_commit_sha.clone(),
                        state_reason: None,
                        occurred_at: merged_at,
                    };
                    inserted_github_events += self
                        .store
                        .upsert_github_timeline_events(std::slice::from_ref(&merge_ev))
                        .await?;
                    github_events = self
                        .store
                        .get_issue_github_timeline(repo, issue_number)
                        .await?;
                }
                pr_snapshot = Some(value);
            }
        }

        // The timeline join still uses the previous lifecycle's PR until step 7.
        if existing.and_then(|lc| lc.pr_number) != pr_number {
            github_events.retain(|ev| ev.entity_type != "pr");
            if let Some(pr_num) = pr_number {
                let mut pr_events = self.store.list_github_work_events(repo, &[pr_num]).await?;
                pr_events.retain(|ev| ev.entity_type == "pr" && ev.entity_number == pr_num);
                pr_events.sort_by(|a, b| {
                    (a.occurred_at, &a.github_event_id).cmp(&(b.occurred_at, &b.github_event_id))
                });
                github_events.extend(pr_events);
            }
        }

        // 5. Materialize lifecycle using fabrica-core's phase-decomposition calculator
        let lifecycle = materialize_issue_lifecycle(
            repo,
            issue_number,
            &issue_trace_id,
            &runner_events,
            &github_events,
            fetched_snapshot.as_ref(),
            pr_snapshot.as_ref(),
            existing,
            now,
        );

        // 6. Emit synthetic reconciled milestones for Stage 6 human-merge close-out
        let synthetic = build_human_merge_reconciled_events(
            &self.config.reconciler_agent,
            &lifecycle,
            &runner_events,
            fetched_snapshot.as_ref(),
            pr_snapshot.as_ref(),
        );

        let mut emitted_reconciled_events = Vec::new();
        let mut max_synthetic_seq: Option<i64> = None;
        if !synthetic.is_empty() {
            let outcome = self.store.ingest_events(&synthetic).await?;
            let seq_by_id: HashMap<&str, i64> = outcome
                .accepted_event_seqs
                .iter()
                .map(|(id, seq)| (id.as_str(), *seq))
                .collect();
            for ev in &synthetic {
                if outcome.accepted_event_ids.contains(&ev.event_id) {
                    emitted_reconciled_events.push(ev.event.clone());
                    runner_events.push(ev.clone());
                    if let Some(&seq) = seq_by_id.get(ev.event_id.as_str()) {
                        max_synthetic_seq = Some(max_synthetic_seq.map_or(seq, |m| m.max(seq)));
                        changes.advance(repo, seq);
                        if let Some(ref hub) = self.event_hub {
                            hub.publish_telemetry_event(StoredTelemetryEvent {
                                seq,
                                record: ev.clone(),
                            });
                        }
                    }
                }
            }
        }

        // 7. Persist materialized issue_lifecycles row before caching ETags so a transient
        // store failure cannot cause subsequent polls to short-circuit on 304 Not Modified.
        self.store.upsert_issue_lifecycle(&lifecycle).await?;

        if let Some(ref hub) = self.event_hub {
            hub.publish_lifecycle_updated(max_synthetic_seq, lifecycle.clone());
        }

        for (key, etag) in pending_etags {
            self.set_etag(key, etag);
        }

        Ok(Some(ReconcileIssueOutcome {
            lifecycle,
            inserted_github_events,
            emitted_reconciled_events,
        }))
    }

    /// Runs the background polling loop (default 60s active/handoff poll, 300s sweep)
    /// until `shutdown` transitions to `true` or its sender is dropped.
    pub async fn run_until_shutdown(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        if *shutdown.borrow() {
            return;
        }

        let mut active_tick = tokio::time::interval(self.config.active_poll_interval);
        active_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut sweep_tick = tokio::time::interval(self.config.sweep_interval);
        sweep_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                biased;
                () = wait_for_shutdown(&mut shutdown) => {
                    break;
                }
                _ = active_tick.tick() => {
                    let pass = async {
                        let now = Utc::now();
                        let repos = match self.discover_target_repos().await {
                            Ok(repos) => repos,
                            Err(err) => {
                                self.log_reconcile_error(
                                    "discover_repos",
                                    "*",
                                    None,
                                    &ReconcilerError::Store(err),
                                );
                                return;
                            }
                        };
                        for repo in &repos {
                            if let Err(err) = self.reconcile_active_issues(repo, now).await {
                                self.log_reconcile_error("active_pass", repo, None, &err);
                            }
                        }
                    };
                    tokio::select! {
                        biased;
                        () = wait_for_shutdown(&mut shutdown) => {
                            break;
                        }
                        () = pass => {}
                    }
                }
                _ = sweep_tick.tick() => {
                    let pass = async {
                        let now = Utc::now();
                        let repos = match self.discover_target_repos().await {
                            Ok(repos) => repos,
                            Err(err) => {
                                self.log_reconcile_error(
                                    "discover_repos",
                                    "*",
                                    None,
                                    &ReconcilerError::Store(err),
                                );
                                return;
                            }
                        };
                        for repo in &repos {
                            let since = self.compute_sweep_since(repo, now);
                            if let Err(err) = self.reconcile_sweep(repo, since, now).await {
                                self.log_reconcile_error("sweep_pass", repo, None, &err);
                            }
                        }
                    };
                    tokio::select! {
                        biased;
                        () = wait_for_shutdown(&mut shutdown) => {
                            break;
                        }
                        () = pass => {}
                    }
                }
            }
        }
    }

    fn compute_sweep_since(&self, repo: &str, now: DateTime<Utc>) -> DateTime<Utc> {
        if let Some(checkpoint) = self
            .sweep_checkpoints
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(repo)
        {
            checkpoint.since
        } else {
            let lookback = ChronoDuration::from_std(self.config.sweep_lookback)
                .unwrap_or_else(|_| ChronoDuration::seconds(3600));
            now - lookback
        }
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

fn is_pass_abort_error(err: &ReconcilerError) -> bool {
    matches!(
        err,
        ReconcilerError::GitHub(
            GitHubTimelineClientError::RateLimited(_) | GitHubTimelineClientError::Auth(_)
        )
    )
}

fn is_authoritative_pr_link_event(ev: &StoredGitHubTimelineEvent) -> bool {
    ev.pr_number.is_some() && ev.event_type.eq_ignore_ascii_case("connected")
}

fn resolve_pr_number(
    runner_events: &[LogRecord],
    github_events: &[StoredGitHubTimelineEvent],
) -> Option<u64> {
    runner_events
        .iter()
        .rev()
        .find_map(|ev| ev.pr_number)
        .or_else(|| {
            github_events
                .iter()
                .rev()
                .filter(|ev| is_authoritative_pr_link_event(ev))
                .find_map(|ev| ev.pr_number)
        })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn materialize_issue_lifecycle(
    repo: &str,
    issue_number: u64,
    issue_trace_id: &str,
    runner_events: &[LogRecord],
    github_events: &[StoredGitHubTimelineEvent],
    issue_snapshot: Option<&GitHubIssueSnapshot>,
    pr_snapshot: Option<&GitHubPrSnapshot>,
    existing: Option<&IssueLifecycleSummary>,
    now: DateTime<Utc>,
) -> IssueLifecycleSummary {
    let mut sorted_runner = runner_events.to_vec();
    sorted_runner.sort_by_key(|e| e.ts);

    let mut sorted_github = github_events.to_vec();
    sorted_github.sort_by_key(|e| e.occurred_at);

    let pr_number = resolve_pr_number(&sorted_runner, &sorted_github);
    let existing_matches_pr =
        pr_number.is_some() && existing.and_then(|lc| lc.pr_number) == pr_number;

    let issue_created_at = issue_snapshot
        .map(|s| s.created_at)
        .or_else(|| {
            sorted_github
                .iter()
                .find(|ev| ev.event_type.eq_ignore_ascii_case("created"))
                .map(|ev| ev.occurred_at)
        })
        .or_else(|| existing.and_then(|lc| lc.issue_created_at))
        .or_else(|| sorted_runner.first().map(|e| e.ts));

    let triage_completed_at = sorted_github
        .iter()
        .find(|ev| ev.is_issue_triage_removal())
        .map(|ev| ev.occurred_at)
        .or_else(|| existing.and_then(|lc| lc.triage_completed_at));

    let first_claimed_at = sorted_runner
        .iter()
        .find(|e| e.event == events::WORK_CLAIMED)
        .map(|e| e.ts)
        .or_else(|| existing.and_then(|lc| lc.first_claimed_at));

    let pr_opened_at = sorted_runner
        .iter()
        .find(|e| e.event == events::PR_OPENED)
        .map(|e| e.ts)
        .or_else(|| pr_snapshot.map(|pr| pr.created_at))
        .or_else(|| {
            existing_matches_pr
                .then(|| existing.and_then(|lc| lc.pr_opened_at))
                .flatten()
        });

    let handoff_at = sorted_runner
        .iter()
        .rev()
        .find(|e| e.event == events::PR_HANDOFF_HUMAN_MERGE)
        .map(|e| e.ts)
        .or_else(|| existing.and_then(|lc| lc.handoff_at));

    let matching_github_merged = sorted_github.iter().rev().find(|ev| {
        ev.event_type.eq_ignore_ascii_case("merged")
            && pr_number.is_some()
            && ev.pr_number == pr_number
    });

    let merged_at = pr_snapshot
        .and_then(|pr| pr.merged_at)
        .or_else(|| matching_github_merged.map(|ev| ev.occurred_at))
        .or_else(|| {
            sorted_runner
                .iter()
                .rev()
                .find(|e| {
                    matches!(
                        e.event.as_str(),
                        events::PR_MERGED | events::PR_MERGED_RECONCILED
                    )
                })
                .map(|e| e.ts)
        })
        .or_else(|| {
            existing_matches_pr
                .then(|| existing.and_then(|lc| lc.merged_at))
                .flatten()
        });

    let closed_at = resolve_closed_at(issue_snapshot, &sorted_github, &sorted_runner, existing);

    let merged_by = pr_snapshot
        .and_then(|pr| pr.merged_by.clone())
        .or_else(|| matching_github_merged.and_then(|ev| ev.actor.clone()))
        .or_else(|| {
            sorted_runner
                .iter()
                .rev()
                .find(|e| {
                    matches!(
                        e.event.as_str(),
                        events::PR_MERGED | events::PR_MERGED_RECONCILED
                    )
                })
                .and_then(|e| {
                    e.fields
                        .get("merged_by")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .or_else(|| {
                            (e.event == events::PR_MERGED && !e.agent.trim().is_empty())
                                .then(|| e.agent.clone())
                        })
                })
        })
        .or_else(|| {
            existing_matches_pr
                .then(|| existing.and_then(|lc| lc.merged_by.clone()))
                .flatten()
        });

    let owner_agent = sorted_runner
        .iter()
        .rev()
        .find(|e| {
            !e.agent.trim().is_empty()
                && ((e.event == events::WORK_CLAIMED
                    && e.stage.as_ref().and_then(StageId::as_known_stage) != Some(Stage::Review))
                    || matches!(
                        e.event.as_str(),
                        events::PR_OPENED
                            | events::PR_HANDOFF_HUMAN_MERGE
                            | events::PR_MERGED
                            | events::ISSUE_COMPLETED
                    ))
        })
        .map(|e| e.agent.clone())
        .or_else(|| existing.and_then(|lc| lc.owner_agent.clone()));

    let status = derive_lifecycle_status(
        merged_at,
        closed_at,
        handoff_at,
        first_claimed_at,
        pr_opened_at,
        issue_snapshot,
        &sorted_github,
        &sorted_runner,
    );

    let latest_runner_at = sorted_runner.last().map(|e| e.ts);
    let latest_github_at = sorted_github.last().map(|e| e.occurred_at);
    let updated_at = [
        latest_runner_at,
        merged_at,
        closed_at,
        handoff_at,
        pr_opened_at,
        first_claimed_at,
        triage_completed_at,
        issue_created_at,
        latest_github_at,
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(now);

    let decomposition_created_at = issue_created_at.unwrap_or(now);
    let breakdown = decompose_issue_timeline(&TimelineDecompositionInput {
        issue_created_at: decomposition_created_at,
        triage_completed_at,
        merged_at,
        closed_at,
        as_of: Some(now),
        runner_events: sorted_runner.clone(),
        github_events: sorted_github,
    });

    let mut review_rounds: u32 = 0;
    let mut escalation_count: u32 = 0;
    let mut total_ai_credits: f64 = 0.0;
    let mut total_input_tokens: u64 = 0;
    let mut total_output_tokens: u64 = 0;

    for ev in &sorted_runner {
        match ev.event.as_str() {
            events::REVIEW_SUBMITTED => {
                review_rounds = review_rounds.saturating_add(1);
            }
            events::ESCALATION_TRIGGERED => {
                escalation_count = escalation_count.saturating_add(1);
            }
            events::COPILOT_COMPLETED => {
                if let Some(credits) = ev
                    .fields
                    .get("ai_credits")
                    .or_else(|| ev.fields.get("credits"))
                    .and_then(Value::as_f64)
                    && credits.is_finite()
                    && credits >= 0.0
                {
                    total_ai_credits += credits;
                }
                if let Some(inp) = ev.fields.get("input_tokens").and_then(Value::as_u64) {
                    total_input_tokens = total_input_tokens.saturating_add(inp);
                }
                if let Some(out) = ev.fields.get("output_tokens").and_then(Value::as_u64) {
                    total_output_tokens = total_output_tokens.saturating_add(out);
                }
            }
            _ => {}
        }
    }

    IssueLifecycleSummary {
        repo: repo.to_string(),
        issue_number,
        issue_trace_id: issue_trace_id.to_string(),
        workflow: sorted_runner
            .first()
            .map(|event| &event.workflow)
            .or_else(|| existing.map(|summary| &summary.workflow))
            .cloned()
            .unwrap_or_default(),
        has_runner_telemetry: !sorted_runner.is_empty(),
        status,
        owner_agent,
        pr_number,
        issue_created_at,
        triage_completed_at,
        first_claimed_at,
        pr_opened_at,
        handoff_at,
        merged_at,
        closed_at,
        merged_by,
        lead_time_ms: breakdown.lead_time_ms,
        cycle_time_ms: breakdown.cycle_time_ms,
        pre_claim_triage_wait_ms: breakdown.pre_claim_triage_wait_ms,
        pre_claim_backlog_wait_ms: breakdown.pre_claim_backlog_wait_ms,
        active_agent_execution_ms: breakdown.active_agent_execution_ms,
        remote_ci_wait_ms: breakdown.remote_ci_wait_ms,
        peer_review_queue_wait_ms: breakdown.peer_review_queue_wait_ms,
        human_wait_ms: breakdown.human_wait_ms,
        unattributed_gap_ms: breakdown.unattributed_gap_ms,
        rework_ms: breakdown.rework_ms,
        rework_active_agent_execution_ms: breakdown.rework_active_agent_execution_ms,
        rework_remote_ci_wait_ms: breakdown.rework_remote_ci_wait_ms,
        rework_peer_review_queue_wait_ms: breakdown.rework_peer_review_queue_wait_ms,
        rework_rounds: breakdown.rework_rounds,
        pre_claim_human_wait_ms: breakdown.pre_claim_human_wait_ms,
        first_pass_ms: breakdown.first_pass_ms,
        backward_loop_ms: breakdown.backward_loop_ms,
        intra_phase_loop_ms: breakdown.intra_phase_loop_ms,
        backward_loop_cycles: breakdown.backward_loop_cycles,
        intra_phase_loop_cycles: breakdown.intra_phase_loop_cycles,
        loop_breakdown: breakdown.loop_breakdown,
        review_rounds,
        escalation_count,
        total_ai_credits,
        total_input_tokens,
        total_output_tokens,
        updated_at,
    }
}

fn resolve_closed_at(
    issue_snapshot: Option<&GitHubIssueSnapshot>,
    sorted_github: &[StoredGitHubTimelineEvent],
    sorted_runner: &[LogRecord],
    existing: Option<&IssueLifecycleSummary>,
) -> Option<DateTime<Utc>> {
    if let Some(snap) = issue_snapshot {
        if snap.state.eq_ignore_ascii_case("open") {
            return None;
        }
        if snap.closed_at.is_some() {
            return snap.closed_at;
        }
    }

    let mut github_closed: Option<DateTime<Utc>> = None;
    let mut saw_state_event = false;
    for ev in sorted_github.iter().filter(|ev| ev.entity_type == "issue") {
        if ev.event_type.eq_ignore_ascii_case("closed") {
            github_closed = Some(ev.occurred_at);
            saw_state_event = true;
        } else if ev.event_type.eq_ignore_ascii_case("reopened") {
            github_closed = None;
            saw_state_event = true;
        }
    }
    if saw_state_event {
        return github_closed;
    }

    sorted_runner
        .iter()
        .rev()
        .find(|e| {
            matches!(
                e.event.as_str(),
                events::ISSUE_COMPLETED | events::ISSUE_COMPLETED_RECONCILED
            )
        })
        .map(|e| e.ts)
        .or_else(|| existing.and_then(|lc| lc.closed_at))
}

#[allow(clippy::too_many_arguments)]
fn derive_lifecycle_status(
    merged_at: Option<DateTime<Utc>>,
    closed_at: Option<DateTime<Utc>>,
    handoff_at: Option<DateTime<Utc>>,
    first_claimed_at: Option<DateTime<Utc>>,
    pr_opened_at: Option<DateTime<Utc>>,
    issue_snapshot: Option<&GitHubIssueSnapshot>,
    sorted_github: &[StoredGitHubTimelineEvent],
    sorted_runner: &[LogRecord],
) -> IssueLifecycleStatus {
    if merged_at.is_some() {
        return IssueLifecycleStatus::Merged;
    }
    if closed_at.is_some() {
        return IssueLifecycleStatus::Closed;
    }
    if handoff_at.is_some() {
        return IssueLifecycleStatus::AwaitingHumanMerge;
    }

    let active_labels = compute_active_labels(issue_snapshot, sorted_github);
    let escalated_by_label =
        active_labels.contains("needs-human") || active_labels.contains("needs-clarification");
    let latest_escalation_ts = sorted_runner
        .iter()
        .rev()
        .find(|e| e.event == events::ESCALATION_TRIGGERED)
        .map(|e| e.ts);
    let latest_progress_ts = sorted_runner
        .iter()
        .rev()
        .find(|e| {
            matches!(
                e.event.as_str(),
                events::WORK_CLAIMED | events::PR_OPENED | events::PR_HANDOFF_HUMAN_MERGE
            )
        })
        .map(|e| e.ts);
    let escalated_by_runner = match (latest_escalation_ts, latest_progress_ts) {
        (Some(esc), Some(prog)) => esc > prog,
        (Some(_), None) => true,
        (None, _) => false,
    };

    if escalated_by_label || escalated_by_runner {
        return IssueLifecycleStatus::Escalated;
    }

    if active_labels.contains("needs-review") {
        return IssueLifecycleStatus::AwaitingReview;
    }
    if let Some(opened_ts) = pr_opened_at {
        let later_author_work = sorted_runner.iter().any(|e| {
            e.ts > opened_ts
                && e.event == events::WORK_CLAIMED
                && e.stage.as_ref().and_then(StageId::as_known_stage) != Some(Stage::Review)
        });
        if !later_author_work {
            return IssueLifecycleStatus::AwaitingReview;
        }
    }

    if first_claimed_at.is_some() {
        return IssueLifecycleStatus::InProgress;
    }

    IssueLifecycleStatus::Open
}

fn compute_active_labels(
    issue_snapshot: Option<&GitHubIssueSnapshot>,
    sorted_github: &[StoredGitHubTimelineEvent],
) -> BTreeSet<String> {
    if let Some(snap) = issue_snapshot {
        return snap.labels.iter().map(|l| l.to_ascii_lowercase()).collect();
    }

    let mut active = BTreeSet::new();
    for ev in sorted_github.iter().filter(|ev| ev.entity_type == "issue") {
        let Some(label) = ev.label_name.as_deref() else {
            continue;
        };
        let lower = label.to_ascii_lowercase();
        if ev.event_type.eq_ignore_ascii_case("labeled") {
            active.insert(lower);
        } else if ev.event_type.eq_ignore_ascii_case("unlabeled") {
            active.remove(&lower);
        }
    }
    active
}

fn build_human_merge_reconciled_events(
    reconciler_agent: &str,
    lifecycle: &IssueLifecycleSummary,
    runner_events: &[LogRecord],
    issue_snapshot: Option<&GitHubIssueSnapshot>,
    pr_snapshot: Option<&GitHubPrSnapshot>,
) -> Vec<LogRecord> {
    let had_handoff = lifecycle.handoff_at.is_some()
        || runner_events
            .iter()
            .any(|e| e.event == events::PR_HANDOFF_HUMAN_MERGE);
    if !had_handoff {
        return Vec::new();
    }

    let Some(merged_at) = lifecycle.merged_at else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let has_pr_merged = runner_events.iter().any(|e| {
        matches!(
            e.event.as_str(),
            events::PR_MERGED | events::PR_MERGED_RECONCILED
        )
    });

    if !has_pr_merged {
        let pr_num = lifecycle.pr_number.unwrap_or(0);
        let corr = CorrelationContext {
            agent: reconciler_agent.to_string(),
            repo: lifecycle.repo.clone(),
            run_id: "reconciler".to_string(),
            workflow: None,
            stage: None,
            issue_number: Some(lifecycle.issue_number),
            issue_trace_id: Some(lifecycle.issue_trace_id.clone()),
            pr_number: lifecycle.pr_number,
            base_sha: None,
            head_sha: None,
            merge_commit_sha: pr_snapshot.and_then(|p| p.merge_commit_sha.clone()),
            copilot_session_id: None,
        };
        let mut fields = Map::new();
        fields.insert("reconciled".to_string(), json!(true));
        fields.insert("merged_at".to_string(), json!(merged_at.to_rfc3339()));
        if let Some(by) = &lifecycle.merged_by {
            fields.insert("merged_by".to_string(), json!(by));
        }
        if let Some(handoff_at) = lifecycle.handoff_at {
            fields.insert("handoff_at".to_string(), json!(handoff_at.to_rfc3339()));
        }
        if let Some(lt) = lifecycle.lead_time_ms {
            fields.insert("lead_time_ms".to_string(), json!(lt));
        }
        if let Some(ct) = lifecycle.cycle_time_ms {
            fields.insert("cycle_time_ms".to_string(), json!(ct));
        }
        fields.insert("human_wait_ms".to_string(), json!(lifecycle.human_wait_ms));

        let mut record = LogRecord::new(
            LogLevel::Info,
            events::PR_MERGED_RECONCILED,
            &corr,
            merged_at,
            fields,
        );
        record.event_id = format!(
            "reconciled:{}:issue:{}:pr:{}:merged",
            lifecycle.repo, lifecycle.issue_number, pr_num
        );
        out.push(record);
    }

    if let Some(closed_at) = lifecycle.closed_at {
        let has_issue_completed = runner_events.iter().any(|e| {
            matches!(
                e.event.as_str(),
                events::ISSUE_COMPLETED | events::ISSUE_COMPLETED_RECONCILED
            )
        });
        if !has_issue_completed {
            let corr = CorrelationContext {
                agent: reconciler_agent.to_string(),
                repo: lifecycle.repo.clone(),
                run_id: "reconciler".to_string(),
                workflow: None,
                stage: None,
                issue_number: Some(lifecycle.issue_number),
                issue_trace_id: Some(lifecycle.issue_trace_id.clone()),
                pr_number: lifecycle.pr_number,
                base_sha: None,
                head_sha: None,
                merge_commit_sha: pr_snapshot.and_then(|p| p.merge_commit_sha.clone()),
                copilot_session_id: None,
            };
            let mut fields = Map::new();
            fields.insert("reconciled".to_string(), json!(true));
            fields.insert("closed_at".to_string(), json!(closed_at.to_rfc3339()));
            if let Some(reason) = issue_snapshot.and_then(|s| s.state_reason.as_ref()) {
                fields.insert("state_reason".to_string(), json!(reason));
            }
            if let Some(by) = &lifecycle.merged_by {
                fields.insert("merged_by".to_string(), json!(by));
            }
            if let Some(lt) = lifecycle.lead_time_ms {
                fields.insert("lead_time_ms".to_string(), json!(lt));
            }
            if let Some(ct) = lifecycle.cycle_time_ms {
                fields.insert("cycle_time_ms".to_string(), json!(ct));
            }
            fields.insert("human_wait_ms".to_string(), json!(lifecycle.human_wait_ms));

            let mut record = LogRecord::new(
                LogLevel::Info,
                events::ISSUE_COMPLETED_RECONCILED,
                &corr,
                closed_at,
                fields,
            );
            record.event_id = format!(
                "reconciled:{}:issue:{}:completed",
                lifecycle.repo, lifecycle.issue_number
            );
            out.push(record);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::InMemoryTelemetryStore;
    use fabrica_core::telemetry::event_fields;
    use fabrica_core::telemetry_api::{
        BoxFuture, IssueLifecycleKey, IssueLifecycleMap, IssuesListResponse, PaginationQuery,
    };
    use std::sync::Mutex;

    fn dt(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[derive(Default)]
    struct LifecycleStoreSpy {
        inner: InMemoryTelemetryStore,
        pages: Mutex<HashMap<Option<String>, Result<IssuesListResponse, TelemetryStoreError>>>,
        singles: Mutex<Vec<IssueLifecycleKey>>,
        batches: Mutex<Vec<Vec<IssueLifecycleKey>>>,
    }

    impl TelemetryStore for LifecycleStoreSpy {
        fabrica_core::delegate_telemetry_store!(
            self => self.inner,
            except: [list_issue_lifecycles, get_issue_lifecycle, get_issue_lifecycles_batch]
        );

        fn list_issue_lifecycles<'a>(
            &'a self,
            query: &'a IssuesQuery,
            pagination: &'a PaginationQuery,
        ) -> BoxFuture<'a, Result<IssuesListResponse, TelemetryStoreError>> {
            assert!(matches!(pagination.limit, Some(1..=100)));
            let mut page = self
                .pages
                .lock()
                .unwrap()
                .remove(&pagination.cursor)
                .expect("unexpected lifecycle page request");
            if let Ok(page) = &mut page
                && let Some(repo) = &query.range.repo
            {
                page.issues.retain(|lc| lc.repo == *repo);
            }
            Box::pin(async move { page })
        }

        fn get_issue_lifecycle<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
        ) -> BoxFuture<'a, Result<Option<IssueLifecycleSummary>, TelemetryStoreError>> {
            self.singles
                .lock()
                .unwrap()
                .push((repo.into(), issue_number));
            self.inner.get_issue_lifecycle(repo, issue_number)
        }

        fn get_issue_lifecycles_batch<'a>(
            &'a self,
            keys: &'a [IssueLifecycleKey],
        ) -> BoxFuture<'a, Result<IssueLifecycleMap, TelemetryStoreError>> {
            self.batches.lock().unwrap().push(keys.to_vec());
            self.inner.get_issue_lifecycles_batch(keys)
        }
    }

    #[derive(Default)]
    struct MockGitHubState {
        issue_snapshots: HashMap<(String, u64), (GitHubIssueSnapshot, String)>,
        issue_errors: HashMap<(String, u64), GitHubTimelineClientError>,
        pr_snapshots: HashMap<(String, u64), (GitHubPrSnapshot, String)>,
        timelines: HashMap<(String, u64), (Vec<StoredGitHubTimelineEvent>, String)>,
        timeline_errors: HashMap<(String, u64), GitHubTimelineClientError>,
        recent_issues: HashMap<String, (Vec<GitHubIssueSnapshot>, String)>,
        sweep_requests: HashMap<String, Vec<DateTime<Utc>>>,
        issue_snapshot_calls: HashMap<(String, u64), usize>,
        calls: usize,
    }

    #[derive(Default)]
    struct MockGitHubTimelineClient {
        state: Mutex<MockGitHubState>,
        timeline_gate: Option<tokio::sync::Barrier>,
    }

    impl MockGitHubTimelineClient {
        fn set_issue_snapshot(&self, repo: &str, snap: GitHubIssueSnapshot, etag: &str) {
            self.state
                .lock()
                .unwrap()
                .issue_snapshots
                .insert((repo.to_string(), snap.number), (snap, etag.to_string()));
        }

        fn set_issue_error(&self, repo: &str, issue_number: u64, err: GitHubTimelineClientError) {
            self.state
                .lock()
                .unwrap()
                .issue_errors
                .insert((repo.to_string(), issue_number), err);
        }

        fn set_timeline_error(
            &self,
            repo: &str,
            issue_number: u64,
            err: GitHubTimelineClientError,
        ) {
            self.state
                .lock()
                .unwrap()
                .timeline_errors
                .insert((repo.to_string(), issue_number), err);
        }

        fn set_pr_snapshot(&self, repo: &str, snap: GitHubPrSnapshot, etag: &str) {
            self.state
                .lock()
                .unwrap()
                .pr_snapshots
                .insert((repo.to_string(), snap.number), (snap, etag.to_string()));
        }

        fn set_timeline(
            &self,
            repo: &str,
            issue_number: u64,
            events: Vec<StoredGitHubTimelineEvent>,
            etag: &str,
        ) {
            self.state
                .lock()
                .unwrap()
                .timelines
                .insert((repo.to_string(), issue_number), (events, etag.to_string()));
        }

        fn set_recent_issues(&self, repo: &str, issues: Vec<GitHubIssueSnapshot>, etag: &str) {
            self.state
                .lock()
                .unwrap()
                .recent_issues
                .insert(repo.to_string(), (issues, etag.to_string()));
        }

        fn issue_snapshot_calls(&self, repo: &str, issue_number: u64) -> usize {
            self.state
                .lock()
                .unwrap()
                .issue_snapshot_calls
                .get(&(repo.to_string(), issue_number))
                .copied()
                .unwrap_or(0)
        }
    }

    impl GitHubTimelineClient for MockGitHubTimelineClient {
        fn fetch_issue_timeline<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
            etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<GitHubTimelineBatch>, GitHubTimelineClientError>,
        > {
            Box::pin(async move {
                if let Some(gate) = &self.timeline_gate {
                    gate.wait().await;
                    gate.wait().await;
                }
                let mut st = self.state.lock().unwrap();
                st.calls += 1;
                if let Some(err) = st.timeline_errors.get(&(repo.to_string(), issue_number)) {
                    return Err(err.clone());
                }
                let Some((events, current_etag)) =
                    st.timelines.get(&(repo.to_string(), issue_number))
                else {
                    return Ok(ConditionalResponse::Modified {
                        value: GitHubTimelineBatch::default(),
                        etag: None,
                    });
                };
                if etag == Some(current_etag.as_str()) {
                    return Ok(ConditionalResponse::NotModified);
                }
                Ok(ConditionalResponse::Modified {
                    value: GitHubTimelineBatch {
                        events: events.clone(),
                        ..Default::default()
                    },
                    etag: Some(current_etag.clone()),
                })
            })
        }

        fn fetch_issue_snapshot<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
            etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<GitHubIssueSnapshot>, GitHubTimelineClientError>,
        > {
            Box::pin(async move {
                let mut st = self.state.lock().unwrap();
                st.calls += 1;
                *st.issue_snapshot_calls
                    .entry((repo.to_string(), issue_number))
                    .or_insert(0) += 1;
                if let Some(err) = st.issue_errors.get(&(repo.to_string(), issue_number)) {
                    return Err(err.clone());
                }
                let Some((snap, current_etag)) =
                    st.issue_snapshots.get(&(repo.to_string(), issue_number))
                else {
                    return Err(GitHubTimelineClientError::Request("not found".to_string()));
                };
                if etag == Some(current_etag.as_str()) {
                    return Ok(ConditionalResponse::NotModified);
                }
                Ok(ConditionalResponse::Modified {
                    value: snap.clone(),
                    etag: Some(current_etag.clone()),
                })
            })
        }

        fn fetch_pr_snapshot<'a>(
            &'a self,
            repo: &'a str,
            pr_number: u64,
            etag: Option<&'a str>,
        ) -> BoxFuture<'a, Result<ConditionalResponse<GitHubPrSnapshot>, GitHubTimelineClientError>>
        {
            Box::pin(async move {
                let mut st = self.state.lock().unwrap();
                st.calls += 1;
                let Some((snap, current_etag)) =
                    st.pr_snapshots.get(&(repo.to_string(), pr_number))
                else {
                    return Err(GitHubTimelineClientError::Request("not found".to_string()));
                };
                if etag == Some(current_etag.as_str()) {
                    return Ok(ConditionalResponse::NotModified);
                }
                Ok(ConditionalResponse::Modified {
                    value: snap.clone(),
                    etag: Some(current_etag.clone()),
                })
            })
        }

        fn list_recently_updated_issues<'a>(
            &'a self,
            repo: &'a str,
            since: DateTime<Utc>,
            etag: Option<&'a str>,
        ) -> BoxFuture<
            'a,
            Result<ConditionalResponse<Vec<GitHubIssueSnapshot>>, GitHubTimelineClientError>,
        > {
            Box::pin(async move {
                let mut st = self.state.lock().unwrap();
                st.calls += 1;
                st.sweep_requests
                    .entry(repo.to_owned())
                    .or_default()
                    .push(since);
                let Some((issues, current_etag)) = st.recent_issues.get(repo) else {
                    return Ok(ConditionalResponse::Modified {
                        value: Vec::new(),
                        etag: None,
                    });
                };
                if etag == Some(current_etag.as_str()) {
                    return Ok(ConditionalResponse::NotModified);
                }
                Ok(ConditionalResponse::Modified {
                    value: issues
                        .iter()
                        .filter(|issue| issue.updated_at > since)
                        .cloned()
                        .collect(),
                    etag: Some(current_etag.clone()),
                })
            })
        }
    }

    fn make_runner_event(
        event: &str,
        agent: &str,
        stage: Option<Stage>,
        issue_number: u64,
        pr_number: Option<u64>,
        ts: DateTime<Utc>,
        fields: Map<String, Value>,
    ) -> LogRecord {
        let corr = CorrelationContext {
            agent: agent.to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-1".to_string(),
            workflow: None,
            stage: stage.map(Into::into),
            issue_number: Some(issue_number),
            issue_trace_id: Some(compute_issue_trace_id("octo/demo", issue_number)),
            pr_number,
            base_sha: None,
            head_sha: None,
            merge_commit_sha: None,
            copilot_session_id: None,
        };
        LogRecord::new(LogLevel::Info, event, &corr, ts, fields)
    }

    #[tokio::test]
    async fn human_merge_close_out_transitions_awaiting_human_merge_and_deduplicates() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        // Seed runner events up to Stage 6 pr.handoff_human_merge
        let mut impl_fields = Map::new();
        impl_fields.insert(event_fields::DURATION_MS.to_string(), json!(600_000)); // 10m
        impl_fields.insert("ai_credits".to_string(), json!(2.5));
        impl_fields.insert("input_tokens".to_string(), json!(12_000));
        impl_fields.insert("output_tokens".to_string(), json!(3_000));

        let runner_events = vec![
            make_runner_event(
                events::WORK_CLAIMED,
                "agent-a[bot]",
                Some(Stage::Implementation),
                45,
                None,
                dt("2026-12-11T10:20:00Z"),
                Map::new(),
            ),
            make_runner_event(
                events::COPILOT_COMPLETED,
                "agent-a[bot]",
                Some(Stage::Implementation),
                45,
                Some(90),
                dt("2026-12-11T10:30:00Z"),
                impl_fields,
            ),
            make_runner_event(
                events::PR_OPENED,
                "agent-a[bot]",
                Some(Stage::Implementation),
                45,
                Some(90),
                dt("2026-12-11T10:31:00Z"),
                Map::new(),
            ),
            make_runner_event(
                events::PR_HANDOFF_HUMAN_MERGE,
                "agent-a[bot]",
                None,
                45,
                Some(90),
                dt("2026-12-11T10:40:00Z"),
                Map::new(),
            ),
        ];
        store.ingest_events(&runner_events).await.unwrap();

        // Phase 1: PR is still open (awaiting human merge)
        client.set_issue_snapshot(
            "octo/demo",
            GitHubIssueSnapshot {
                number: 45,
                state: "open".to_string(),
                state_reason: None,
                labels: vec!["require-human-merge".to_string()],
                created_at: dt("2026-12-11T10:00:00Z"),
                closed_at: None,
                updated_at: dt("2026-12-11T10:40:00Z"),
            },
            "\"iss-v1\"",
        );
        client.set_pr_snapshot(
            "octo/demo",
            GitHubPrSnapshot {
                number: 90,
                state: "open".to_string(),
                created_at: dt("2026-12-11T10:31:00Z"),
                merged_at: None,
                merged_by: None,
                merge_commit_sha: None,
                closed_at: None,
                updated_at: dt("2026-12-11T10:40:00Z"),
            },
            "\"pr-v1\"",
        );
        client.set_timeline(
            "octo/demo",
            45,
            vec![StoredGitHubTimelineEvent {
                repo: "octo/demo".to_string(),
                entity_type: "issue".to_string(),
                entity_number: 45,
                github_event_id: "1001".to_string(),
                event_type: "unlabeled".to_string(),
                actor: Some("maintainer".to_string()),
                label_name: Some("needs-triage".to_string()),
                pr_number: None,
                merge_commit_sha: None,
                state_reason: None,
                occurred_at: dt("2026-12-11T10:10:00Z"),
            }],
            "\"tl-v1\"",
        );

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        let before_merge = reconciler
            .reconcile_issue("octo/demo", 45, None, dt("2026-12-11T10:50:00Z"))
            .await
            .unwrap()
            .expect("non-backlog issue reconciled");
        assert_eq!(
            before_merge.lifecycle.status,
            IssueLifecycleStatus::AwaitingHumanMerge
        );
        assert_eq!(before_merge.lifecycle.lead_time_ms, None);
        assert_eq!(before_merge.emitted_reconciled_events, Vec::<String>::new());

        // Phase 2: Human merges PR #90 and GitHub closes Issue #45 at 11:00:00Z
        client.set_issue_snapshot(
            "octo/demo",
            GitHubIssueSnapshot {
                number: 45,
                state: "closed".to_string(),
                state_reason: Some("completed".to_string()),
                labels: vec![],
                created_at: dt("2026-12-11T10:00:00Z"),
                closed_at: Some(dt("2026-12-11T11:00:00Z")),
                updated_at: dt("2026-12-11T11:00:00Z"),
            },
            "\"iss-v2\"",
        );
        client.set_pr_snapshot(
            "octo/demo",
            GitHubPrSnapshot {
                number: 90,
                state: "closed".to_string(),
                created_at: dt("2026-12-11T10:31:00Z"),
                merged_at: Some(dt("2026-12-11T11:00:00Z")),
                merged_by: Some("maintainer".to_string()),
                merge_commit_sha: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string()),
                closed_at: Some(dt("2026-12-11T11:00:00Z")),
                updated_at: dt("2026-12-11T11:00:00Z"),
            },
            "\"pr-v2\"",
        );

        let after_merge = reconciler
            .reconcile_issue("octo/demo", 45, None, dt("2026-12-11T11:01:00Z"))
            .await
            .unwrap()
            .expect("non-backlog issue reconciled");
        assert_eq!(after_merge.lifecycle.status, IssueLifecycleStatus::Merged);
        assert_eq!(
            after_merge.lifecycle.merged_by.as_deref(),
            Some("maintainer")
        );
        // Lead time: 10:00 -> 11:00 = 60m = 3_600_000 ms
        assert_eq!(after_merge.lifecycle.lead_time_ms, Some(3_600_000));
        // Cycle time: 10:20 -> 11:00 = 40m = 2_400_000 ms
        assert_eq!(after_merge.lifecycle.cycle_time_ms, Some(2_400_000));
        // Pre-claim triage: 10:00 -> 10:10 = 10m = 600_000 ms
        assert_eq!(after_merge.lifecycle.pre_claim_triage_wait_ms, 600_000);
        // Pre-claim backlog: 10:10 -> 10:20 = 10m = 600_000 ms
        assert_eq!(after_merge.lifecycle.pre_claim_backlog_wait_ms, 600_000);
        // Human wait: 10:40 handoff -> 11:00 merge = 20m = 1_200_000 ms
        assert_eq!(after_merge.lifecycle.human_wait_ms, 1_200_000);
        // Active execution: 10:20 -> 10:30 = 10m = 600_000 ms
        assert_eq!(after_merge.lifecycle.active_agent_execution_ms, 600_000);
        assert_eq!(after_merge.lifecycle.total_input_tokens, 12_000);
        assert_eq!(after_merge.lifecycle.total_output_tokens, 3_000);
        assert!((after_merge.lifecycle.total_ai_credits - 2.5).abs() < 1e-6);

        assert_eq!(
            after_merge.emitted_reconciled_events,
            vec![
                events::PR_MERGED_RECONCILED.to_string(),
                events::ISSUE_COMPLETED_RECONCILED.to_string()
            ]
        );

        // Phase 3: Re-reconciling with unchanged ETags (304 Not Modified) is idempotent
        let repeat = reconciler
            .reconcile_issue("octo/demo", 45, None, dt("2026-12-11T11:02:00Z"))
            .await
            .unwrap()
            .expect("non-backlog issue reconciled");
        assert_eq!(repeat.inserted_github_events, 0);
        assert_eq!(repeat.emitted_reconciled_events, Vec::<String>::new());
        assert_eq!(repeat.lifecycle.status, IssueLifecycleStatus::Merged);
        assert_eq!(repeat.lifecycle.lead_time_ms, Some(3_600_000));
        assert_eq!(repeat.lifecycle.human_wait_ms, 1_200_000);
    }

    #[tokio::test]
    async fn label_pause_intervals_and_rework_attribution_are_materialized_accurately() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        let mut impl_fields = Map::new();
        impl_fields.insert(event_fields::DURATION_MS.to_string(), json!(300_000)); // 5m
        let mut review_fields = Map::new();
        review_fields.insert(event_fields::VERDICT.to_string(), json!("request_changes"));
        let mut feedback_fields = Map::new();
        feedback_fields.insert(event_fields::DURATION_MS.to_string(), json!(300_000)); // 5m

        let runner_events = vec![
            make_runner_event(
                events::WORK_CLAIMED,
                "agent-a[bot]",
                Some(Stage::Implementation),
                50,
                None,
                dt("2026-12-11T10:10:00Z"),
                Map::new(),
            ),
            make_runner_event(
                events::COPILOT_COMPLETED,
                "agent-a[bot]",
                Some(Stage::Implementation),
                50,
                Some(95),
                dt("2026-12-11T10:15:00Z"),
                impl_fields,
            ),
            make_runner_event(
                events::REVIEW_SUBMITTED,
                "agent-b[bot]",
                Some(Stage::Review),
                50,
                Some(95),
                dt("2026-12-11T10:20:00Z"),
                review_fields,
            ),
            make_runner_event(
                events::COPILOT_COMPLETED,
                "agent-a[bot]",
                Some(Stage::Feedback),
                50,
                Some(95),
                dt("2026-12-11T10:25:00Z"),
                feedback_fields,
            ),
            make_runner_event(
                events::PR_MERGED,
                "agent-a[bot]",
                None,
                50,
                Some(95),
                dt("2026-12-11T10:45:00Z"),
                Map::new(),
            ),
        ];
        store.ingest_events(&runner_events).await.unwrap();

        client.set_issue_snapshot(
            "octo/demo",
            GitHubIssueSnapshot {
                number: 50,
                state: "closed".to_string(),
                state_reason: Some("completed".to_string()),
                labels: vec![],
                created_at: dt("2026-12-11T10:00:00Z"),
                closed_at: Some(dt("2026-12-11T10:45:00Z")),
                updated_at: dt("2026-12-11T10:45:00Z"),
            },
            "\"iss-50\"",
        );
        client.set_pr_snapshot(
            "octo/demo",
            GitHubPrSnapshot {
                number: 95,
                state: "closed".to_string(),
                created_at: dt("2026-12-11T10:15:00Z"),
                merged_at: Some(dt("2026-12-11T10:45:00Z")),
                merged_by: Some("agent-a[bot]".to_string()),
                merge_commit_sha: Some("cccccccccccccccccccccccccccccccccccccccc".to_string()),
                closed_at: Some(dt("2026-12-11T10:45:00Z")),
                updated_at: dt("2026-12-11T10:45:00Z"),
            },
            "\"pr-95\"",
        );
        // Human pause via needs-human label: 10:30 -> 10:40 = 10m = 600_000 ms
        client.set_timeline(
            "octo/demo",
            50,
            vec![
                StoredGitHubTimelineEvent {
                    repo: "octo/demo".to_string(),
                    entity_type: "issue".to_string(),
                    entity_number: 50,
                    github_event_id: "3001".to_string(),
                    event_type: "labeled".to_string(),
                    actor: Some("agent-a[bot]".to_string()),
                    label_name: Some("needs-human".to_string()),
                    pr_number: None,
                    merge_commit_sha: None,
                    state_reason: None,
                    occurred_at: dt("2026-12-11T10:30:00Z"),
                },
                StoredGitHubTimelineEvent {
                    repo: "octo/demo".to_string(),
                    entity_type: "issue".to_string(),
                    entity_number: 50,
                    github_event_id: "3002".to_string(),
                    event_type: "unlabeled".to_string(),
                    actor: Some("maintainer".to_string()),
                    label_name: Some("needs-human".to_string()),
                    pr_number: None,
                    merge_commit_sha: None,
                    state_reason: None,
                    occurred_at: dt("2026-12-11T10:40:00Z"),
                },
            ],
            "\"tl-50\"",
        );

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        let outcome = reconciler
            .reconcile_issue("octo/demo", 50, None, dt("2026-12-11T10:46:00Z"))
            .await
            .unwrap()
            .expect("non-backlog issue reconciled");
        let lc = outcome.lifecycle;

        assert_eq!(lc.status, IssueLifecycleStatus::Merged);
        assert_eq!(lc.human_wait_ms, 600_000);
        assert_eq!(lc.rework_rounds, 1);
        assert_eq!(lc.rework_ms, 300_000);
        assert_eq!(lc.rework_active_agent_execution_ms, 300_000);
        assert_eq!(lc.rework_remote_ci_wait_ms, 0);
        assert_eq!(lc.rework_peer_review_queue_wait_ms, 0);
        assert_eq!(lc.review_rounds, 1);
        assert_eq!(lc.active_agent_execution_ms, 600_000);
        // No handoff happened, so no synthetic reconciled events should be emitted
        assert_eq!(outcome.emitted_reconciled_events, Vec::<String>::new());

        // Verify phase buckets sum exactly to lead_time_ms
        let sum = lc.pre_claim_triage_wait_ms
            + lc.pre_claim_backlog_wait_ms
            + lc.active_agent_execution_ms
            + lc.remote_ci_wait_ms
            + lc.peer_review_queue_wait_ms
            + lc.human_wait_ms
            + lc.unattributed_gap_ms;
        assert_eq!(Some(sum), lc.lead_time_ms);
    }

    #[tokio::test]
    async fn sweep_uses_etag_caching_updates_sync_status_and_background_loop_shuts_down() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        let snap = GitHubIssueSnapshot {
            number: 60,
            state: "open".to_string(),
            state_reason: None,
            labels: vec!["needs-triage".to_string()],
            created_at: dt("2026-12-11T09:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T09:30:00Z"),
        };
        client.set_recent_issues("octo/demo", vec![snap.clone()], "\"sweep-1\"");
        client.set_timeline("octo/demo", 60, vec![], "\"tl-60\"");

        let reconciler = Arc::new(GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig {
                repos: vec!["octo/demo".to_string()],
                active_poll_interval: Duration::from_millis(20),
                sweep_interval: Duration::from_millis(20),
                ..ReconcilerConfig::default()
            },
        ));

        let first = reconciler
            .reconcile_sweep(
                "octo/demo",
                dt("2026-12-11T08:00:00Z"),
                dt("2026-12-11T10:00:00Z"),
            )
            .await
            .unwrap();
        assert!(!first.not_modified);
        assert_eq!(first.issues_reconciled, 1);

        let second = reconciler
            .reconcile_sweep(
                "octo/demo",
                dt("2026-12-11T09:59:30Z"),
                dt("2026-12-11T10:05:00Z"),
            )
            .await
            .unwrap();
        assert!(second.not_modified);
        assert_eq!(second.issues_reconciled, 0);

        let statuses = reconciler.repo_sync_statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].repo, "octo/demo");
        assert_eq!(statuses[0].last_synced_at, Some(dt("2026-12-11T10:05:00Z")));

        // Verify background loop runs and exits cleanly on shutdown signal
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(Arc::clone(&reconciler).run_until_shutdown(rx));
        tokio::time::sleep(Duration::from_millis(35)).await;
        tx.send(true).unwrap();
        handle.await.unwrap();
    }

    fn spy_reconciler() -> GitHubTimelineReconciler<LifecycleStoreSpy, MockGitHubTimelineClient> {
        GitHubTimelineReconciler::new(
            Arc::new(LifecycleStoreSpy::default()),
            Arc::new(MockGitHubTimelineClient::default()),
            ReconcilerConfig::default(),
        )
    }

    fn open_snapshot(number: u64) -> GitHubIssueSnapshot {
        GitHubIssueSnapshot {
            number,
            state: "open".into(),
            state_reason: None,
            labels: vec![],
            created_at: dt("2026-12-01T00:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        }
    }

    #[tokio::test]
    async fn reconciled_snapshots_do_not_resolve_a_recurrence_after_the_native_event() {
        use fabrica_core::escalations::EscalationStatus::{Resolved, Unknown};
        use fabrica_core::telemetry::DiagnosticTarget::Issue;

        let repo = "octo/demo";
        let at = dt("2026-12-11T10:00:00Z");
        for pr in [None, Some(22)] {
            let reconciler = spy_reconciler();
            let (store, client) = (&reconciler.store, &reconciler.client);
            let mut first = make_runner_event(
                events::ESCALATION_TRIGGERED,
                "agent",
                None,
                1,
                pr,
                at - chrono::Duration::minutes(1),
                Map::new(),
            );
            first.event_id = "first".into();
            let mut next = first.clone();
            next.ts = at;
            next.event_id = "recurrence".into();
            store.ingest_events(&[next, first]).await.unwrap();
            let mut issue = open_snapshot(1);
            let action = if let Some(number) = pr {
                client.set_pr_snapshot(
                    repo,
                    GitHubPrSnapshot {
                        number,
                        state: "closed".into(),
                        created_at: issue.created_at,
                        merged_at: Some(at),
                        merged_by: None,
                        merge_commit_sha: None,
                        closed_at: Some(at),
                        updated_at: at,
                    },
                    "pr",
                );
                "merged"
            } else {
                issue.state = "closed".into();
                issue.closed_at = Some(at);
                "closed"
            };
            client.set_issue_snapshot(repo, issue, "issue");
            let number = pr.unwrap_or(1);
            client.set_timeline(
                repo,
                number,
                vec![StoredGitHubTimelineEvent {
                    repo: repo.into(),
                    entity_type: "issue".into(),
                    entity_number: number,
                    github_event_id: "native".into(),
                    event_type: action.into(),
                    actor: None,
                    label_name: None,
                    pr_number: None,
                    merge_commit_sha: None,
                    state_reason: None,
                    occurred_at: at,
                }],
                "timeline",
            );
            if let Some(pr) = pr {
                reconciler.reconcile_escalation_pr(repo, pr).await.unwrap();
            }
            for _ in 0..2 {
                reconciler
                    .reconcile_issue(repo, 1, None, at)
                    .await
                    .unwrap()
                    .unwrap();
                let facts = store.get_issue_github_timeline(repo, 1).await.unwrap();
                assert_eq!(facts.iter().filter(|e| e.event_type == action).count(), 2);
                let snapshot = crate::query_escalations(store.as_ref(), repo, None)
                    .await
                    .unwrap();
                let history = &snapshot.items[&Issue(1)];
                assert_eq!(history.previous[0].status, Resolved { at });
                assert_eq!(history.latest.status, Unknown);
            }
        }
    }

    #[tokio::test]
    async fn direct_and_sweep_reads_are_keyed_and_preserve_stored_evidence() {
        let repo = "octo/demo";
        let reconciler = spy_reconciler();
        let (store, client) = (&reconciler.store, &reconciler.client);
        let now = dt("2026-12-11T11:00:00Z");
        client.set_issue_snapshot(repo, open_snapshot(1), "issue");
        client.set_timeline(repo, 1, vec![], "timeline");
        let mut stored = reconciler
            .reconcile_issue(repo, 1, None, now)
            .await
            .unwrap()
            .unwrap()
            .lifecycle;
        stored.owner_agent = Some("previous-agent".into());
        store.upsert_issue_lifecycle(&stored).await.unwrap();

        // Both conditional requests return Not Modified; only the stored row has the owner.
        let outcome = reconciler
            .reconcile_issue(repo, 1, None, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.lifecycle.owner_agent, stored.owner_agent);
        assert_eq!(*store.singles.lock().unwrap(), vec![(repo.into(), 1); 2]);
        assert!(store.batches.lock().unwrap().is_empty());

        let mut backlog = open_snapshot(3);
        backlog.labels.push(DEFAULT_BACKLOG_LABEL.into());
        client.set_recent_issues(
            repo,
            vec![open_snapshot(1), open_snapshot(2), backlog],
            "recent",
        );
        let since = dt("2026-12-11T09:00:00Z");
        let pass = reconciler.reconcile_sweep(repo, since, now).await.unwrap();
        assert_eq!(pass.issues_reconciled, 2);
        assert_eq!(
            store
                .inner
                .get_issue_lifecycle(repo, 1)
                .await
                .unwrap()
                .unwrap()
                .owner_agent,
            stored.owner_agent
        );
        assert!(
            reconciler
                .reconcile_sweep(repo, since, now)
                .await
                .unwrap()
                .not_modified
        );
        client.set_recent_issues(repo, vec![], "empty");
        assert_eq!(
            reconciler
                .reconcile_sweep(repo, since, now)
                .await
                .unwrap()
                .issues_reconciled,
            0
        );
        assert_eq!(store.singles.lock().unwrap().len(), 2);
        assert_eq!(
            *store.batches.lock().unwrap(),
            [vec![(repo.into(), 1), (repo.into(), 2)]]
        );
        assert_eq!(client.state.lock().unwrap().calls, 9);
    }

    #[tokio::test]
    async fn discovery_and_active_poll_reach_lifecycles_after_twenty_thousand_rows() {
        let repo = "octo/demo";
        let now = dt("2026-12-11T11:00:00Z");
        let reconciler = spy_reconciler();
        let (store, client) = (&reconciler.store, &reconciler.client);
        let event = make_runner_event(
            events::WORK_CLAIMED,
            "agent",
            Some(Stage::Implementation),
            2,
            None,
            now,
            Map::new(),
        );
        let participant = fabrica_core::telemetry_api::derive_issue_participant(&event).unwrap();
        store
            .upsert_issue_participants(&[participant])
            .await
            .unwrap();
        client.set_issue_snapshot(repo, open_snapshot(1), "open");
        client.set_issue_snapshot(repo, open_snapshot(3), "merged");

        let seed_pages = || {
            let mut pages = store.pages.lock().unwrap();
            let mut terminal = pre_seeded_backlog_lifecycle(repo, 4);
            terminal.closed_at = terminal.merged_at;
            let mut cursor = None;
            for page in 0..200 {
                let issues = (0..100)
                    .map(|offset| {
                        let issue_number = 20_003 - page * 100 - offset;
                        IssueLifecycleSummary {
                            issue_number,
                            issue_trace_id: compute_issue_trace_id(repo, issue_number),
                            ..terminal.clone()
                        }
                    })
                    .collect();
                let next_cursor = Some(format!("page-{}", page + 1));
                pages.insert(
                    cursor,
                    Ok(IssuesListResponse {
                        issues,
                        next_cursor: next_cursor.clone(),
                    }),
                );
                cursor = next_cursor;
            }
            let mut open = pre_seeded_backlog_lifecycle(repo, 1);
            open.status = IssueLifecycleStatus::Open;
            open.merged_at = None;
            let mut closed = pre_seeded_backlog_lifecycle(repo, 2);
            closed.status = IssueLifecycleStatus::Closed;
            closed.closed_at = Some(now);
            pages.insert(
                cursor,
                Ok(IssuesListResponse {
                    issues: vec![
                        open,
                        closed,
                        pre_seeded_backlog_lifecycle(repo, 3),
                        pre_seeded_backlog_lifecycle("octo/other", 5),
                    ],
                    next_cursor: None,
                }),
            );
        };
        seed_pages();
        assert_eq!(
            reconciler.discover_target_repos().await.unwrap(),
            ["octo/demo", "octo/other"]
        );
        seed_pages();
        let pass = reconciler.reconcile_active_issues(repo, now).await.unwrap();
        assert_eq!(pass.issues_reconciled, 2);
        assert_eq!(client.issue_snapshot_calls(repo, 1), 1);
        assert_eq!(client.issue_snapshot_calls(repo, 2), 0);
        assert_eq!(client.issue_snapshot_calls(repo, 3), 1);
        assert_eq!(client.state.lock().unwrap().calls, 4);
        assert!(store.pages.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn incomplete_lifecycle_pages_abort_before_polling_or_recording_sync() {
        let reconciler = spy_reconciler();
        let (store, client) = (&reconciler.store, &reconciler.client);
        let page = |cursor: &str| {
            Ok(IssuesListResponse {
                issues: vec![pre_seeded_backlog_lifecycle("octo/demo", 1)],
                next_cursor: Some(cursor.into()),
            })
        };
        for last in [
            page("b"),
            page("a"),
            page(""),
            Err(TelemetryStoreError::Connection("offline".into())),
        ] {
            let pages = [
                (None, page("a")),
                (Some("a".into()), page("b")),
                (Some("b".into()), last.clone()),
            ];
            store.pages.lock().unwrap().extend(pages.clone());
            let error = reconciler.discover_target_repos().await.unwrap_err();
            if let Err(expected) = last {
                assert_eq!(error, expected);
            } else {
                assert!(matches!(error, TelemetryStoreError::Query(_)));
            }
            store.pages.lock().unwrap().extend(pages);
            let result = reconciler
                .reconcile_active_issues("octo/demo", dt("2026-12-11T11:00:00Z"))
                .await;
            assert_eq!(result, Err(ReconcilerError::Store(error)));
            assert!(store.pages.lock().unwrap().is_empty());
        }
        assert_eq!(
            reconciler.repo_sync_statuses(),
            Vec::<RepoSyncStatus>::new()
        );
        assert_eq!(client.state.lock().unwrap().calls, 0);
    }

    #[tokio::test]
    async fn empty_lifecycle_list_needs_no_follow_up_requests() {
        let reconciler = spy_reconciler();
        let empty = || {
            reconciler
                .store
                .pages
                .lock()
                .unwrap()
                .insert(None, Ok(IssuesListResponse::default()));
        };
        empty();
        assert_eq!(
            reconciler.discover_target_repos().await.unwrap(),
            Vec::<String>::new()
        );
        empty();
        let pass = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T11:00:00Z"))
            .await
            .unwrap();
        assert_eq!(pass.issues_reconciled, 0);
        assert_eq!(reconciler.client.state.lock().unwrap().calls, 0);
    }

    #[tokio::test]
    async fn partial_initial_sweep_retries_the_original_lookback() {
        check_partial_sweep_retry(None, dt("2026-12-11T09:31:00Z")).await;
    }

    #[tokio::test]
    async fn partial_incremental_sweep_retries_from_the_last_success() {
        check_partial_sweep_retry(Some(dt("2026-12-11T10:25:00Z")), dt("2026-12-11T10:25:00Z"))
            .await;
    }

    async fn check_partial_sweep_retry(previous: Option<DateTime<Utc>>, updated_at: DateTime<Utc>) {
        let repo = "octo/demo";
        let other = "octo/other";
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());
        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos([repo, other]),
        );
        let sweep = async |repo: &str, now| {
            let since = reconciler.compute_sweep_since(repo, now);
            reconciler.reconcile_sweep(repo, since, now).await.unwrap()
        };
        if let Some(now) = previous {
            client.set_recent_issues(repo, vec![], "\"before\"");
            sweep(repo, now).await;
        }

        let issues = [30, 31].map(|number| GitHubIssueSnapshot {
            number,
            state: "open".into(),
            state_reason: None,
            labels: vec![],
            created_at: dt("2026-12-11T09:00:00Z"),
            closed_at: None,
            updated_at,
        });
        client.set_recent_issues(repo, issues.into(), "\"changed\"");
        store.fail_next_lifecycle_upsert("transient write failure");
        let now = dt("2026-12-11T10:30:00Z");
        let partial = sweep(repo, now).await;
        assert_eq!(partial.failed_issues, 1);
        assert_eq!(partial.issues_reconciled, 1);
        assert!(store.get_issue_lifecycle(repo, 30).await.unwrap().is_none());
        assert!(store.get_issue_lifecycle(repo, 31).await.unwrap().is_some());
        sweep(other, now).await;

        let retry_at = dt("2026-12-11T10:35:00Z");
        sweep(other, retry_at).await;
        let retry = sweep(repo, retry_at).await;
        assert_eq!(retry.failed_issues, 0);
        assert_eq!(retry.issues_reconciled, 2);
        assert_eq!(retry.inserted_github_events, 0);
        for number in [30, 31] {
            assert!(
                store
                    .get_issue_lifecycle(repo, number)
                    .await
                    .unwrap()
                    .is_some()
            );
            assert_eq!(
                store
                    .get_issue_github_timeline(repo, number)
                    .await
                    .unwrap()
                    .len(),
                1
            );
        }

        assert!(sweep(repo, dt("2026-12-11T10:40:00Z")).await.not_modified);
        assert!(sweep(repo, dt("2026-12-11T10:45:00Z")).await.not_modified);
        let state = client.state.lock().unwrap();
        let requests = &state.sweep_requests[repo];
        let start = usize::from(previous.is_some());
        let since = if previous.is_some() {
            dt("2026-12-11T10:24:30Z")
        } else {
            dt("2026-12-11T09:30:00Z")
        };
        assert_eq!(
            &requests[start..],
            &[
                since,
                since,
                dt("2026-12-11T10:34:30Z"),
                dt("2026-12-11T10:39:30Z")
            ]
        );
        assert_eq!(state.sweep_requests[other][1], dt("2026-12-11T10:29:30Z"));
    }

    #[tokio::test]
    async fn active_poll_discovers_participants_and_skips_terminal_issues() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        let ev = make_runner_event(
            events::WORK_CLAIMED,
            "agent-a[bot]",
            Some(Stage::Implementation),
            61,
            None,
            dt("2026-12-11T10:05:00Z"),
            Map::new(),
        );
        let participant = fabrica_core::telemetry_api::derive_issue_participant(&ev).unwrap();
        store.ingest_events(&[ev]).await.unwrap();
        store
            .upsert_issue_participants(&[participant])
            .await
            .unwrap();

        client.set_issue_snapshot(
            "octo/demo",
            GitHubIssueSnapshot {
                number: 61,
                state: "closed".to_string(),
                state_reason: Some("completed".to_string()),
                labels: vec![],
                created_at: dt("2026-12-11T10:00:00Z"),
                closed_at: Some(dt("2026-12-11T10:20:00Z")),
                updated_at: dt("2026-12-11T10:20:00Z"),
            },
            "\"iss-61\"",
        );
        client.set_timeline("octo/demo", 61, vec![], "\"tl-61\"");

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        let first = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:21:00Z"))
            .await
            .unwrap();
        assert_eq!(first.issues_reconciled, 1);

        // Once closed, subsequent active polls skip the terminal issue
        let second = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:22:00Z"))
            .await
            .unwrap();
        assert_eq!(second.issues_reconciled, 0);
    }

    #[tokio::test]
    async fn active_and_sweep_isolate_per_issue_errors_and_abort_on_rate_limit_or_auth() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        // Seed two participant issues: #10 will fail with 404, #20 must still reconcile
        for issue_num in [10u64, 20u64] {
            let ev = make_runner_event(
                events::WORK_CLAIMED,
                "agent-a[bot]",
                Some(Stage::Implementation),
                issue_num,
                None,
                dt("2026-12-11T10:05:00Z"),
                Map::new(),
            );
            let participant = fabrica_core::telemetry_api::derive_issue_participant(&ev).unwrap();
            store.ingest_events(&[ev]).await.unwrap();
            store
                .upsert_issue_participants(&[participant])
                .await
                .unwrap();
        }

        client.set_issue_error(
            "octo/demo",
            10,
            GitHubTimelineClientError::Request("HTTP 404 Not Found".to_string()),
        );
        client.set_issue_snapshot(
            "octo/demo",
            GitHubIssueSnapshot {
                number: 20,
                state: "closed".to_string(),
                state_reason: Some("completed".to_string()),
                labels: vec![],
                created_at: dt("2026-12-11T10:00:00Z"),
                closed_at: Some(dt("2026-12-11T10:20:00Z")),
                updated_at: dt("2026-12-11T10:20:00Z"),
            },
            "\"iss-20\"",
        );
        client.set_timeline("octo/demo", 20, vec![], "\"tl-20\"");

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        let active_summary = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:25:00Z"))
            .await
            .unwrap();
        assert_eq!(active_summary.failed_issues, 1);
        assert_eq!(active_summary.issues_reconciled, 1);
        assert_eq!(
            reconciler.repo_sync_statuses()[0].last_synced_at,
            Some(dt("2026-12-11T10:25:00Z"))
        );

        // Sweep also isolates a per-issue timeline failure and does not cache sweep ETag
        let snap_fail = GitHubIssueSnapshot {
            number: 30,
            state: "open".to_string(),
            state_reason: None,
            labels: vec![],
            created_at: dt("2026-12-11T10:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:25:00Z"),
        };
        let snap_ok = GitHubIssueSnapshot {
            number: 31,
            state: "open".to_string(),
            state_reason: None,
            labels: vec![],
            created_at: dt("2026-12-11T10:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:25:00Z"),
        };
        client.set_recent_issues("octo/demo", vec![snap_fail, snap_ok], "\"sweep-partial\"");
        client.set_timeline_error(
            "octo/demo",
            30,
            GitHubTimelineClientError::Request("HTTP 500".to_string()),
        );
        client.set_timeline("octo/demo", 31, vec![], "\"tl-31\"");

        let sweep_summary = reconciler
            .reconcile_sweep(
                "octo/demo",
                dt("2026-12-11T09:00:00Z"),
                dt("2026-12-11T10:30:00Z"),
            )
            .await
            .unwrap();
        assert_eq!(sweep_summary.failed_issues, 1);
        assert_eq!(sweep_summary.issues_reconciled, 1);
        assert!(!sweep_summary.not_modified);

        // Pass-wide RateLimited and Auth errors still abort the pass immediately
        client.set_issue_error(
            "octo/demo",
            10,
            GitHubTimelineClientError::RateLimited("retry after 60s".to_string()),
        );
        let rate_err = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:35:00Z"))
            .await
            .unwrap_err();
        assert!(matches!(
            rate_err,
            ReconcilerError::GitHub(GitHubTimelineClientError::RateLimited(_))
        ));

        client.set_issue_error(
            "octo/demo",
            10,
            GitHubTimelineClientError::Auth("bad credentials".to_string()),
        );
        let auth_err = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:36:00Z"))
            .await
            .unwrap_err();
        assert!(matches!(
            auth_err,
            ReconcilerError::GitHub(GitHubTimelineClientError::Auth(_))
        ));
    }

    enum InterveningUpdate {
        NewerTrigger,
        Resync,
        CountOnlyHeartbeat,
    }

    #[tokio::test]
    async fn overlapping_fleet_reconciliation_corrects_a_resynced_snapshot() {
        check_overlapping_fleet_watch(InterveningUpdate::Resync, true).await;
    }

    #[tokio::test]
    async fn overlapping_fleet_reconciliation_restores_the_streamed_view() {
        check_overlapping_fleet_watch(InterveningUpdate::NewerTrigger, true).await;
    }

    #[tokio::test]
    async fn overlapping_fleet_reconciliation_corrects_a_count_only_heartbeat() {
        check_overlapping_fleet_watch(InterveningUpdate::CountOnlyHeartbeat, true).await;
    }

    #[tokio::test]
    async fn overlapping_fleet_reconciliation_skips_an_already_published_view() {
        check_overlapping_fleet_watch(InterveningUpdate::NewerTrigger, false).await;
    }

    async fn check_overlapping_fleet_watch(update: InterveningUpdate, close_issue: bool) {
        use crate::stream::StreamNotification;
        use crate::test_support::sample_heartbeat_event;
        use crate::{FleetLivenessService, TelemetryIngestionService};
        use fabrica_core::telemetry::RunnerState;
        use fabrica_core::telemetry_api::IngestEventsRequest;

        let repo = "octo/demo";
        let agent = "agent-a";
        let now = dt("2026-12-11T10:00:00Z");
        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let mut rx = hub.subscribe();
        let ingestion = TelemetryIngestionService::new(store.clone()).with_event_hub(hub.clone());
        let client = Arc::new(MockGitHubTimelineClient {
            timeline_gate: Some(tokio::sync::Barrier::new(2)),
            ..Default::default()
        });
        let reconciler = GitHubTimelineReconciler::new(
            store.clone(),
            client.clone(),
            ReconcilerConfig::for_repos([repo]),
        )
        .with_event_hub(hub);
        let label = |n| StoredGitHubTimelineEvent {
            repo: repo.into(),
            entity_type: "issue".into(),
            entity_number: n,
            github_event_id: format!("label-{n}"),
            event_type: "labeled".into(),
            label_name: Some("needs-human".into()),
            actor: None,
            pr_number: None,
            merge_commit_sha: None,
            state_reason: None,
            occurred_at: now - ChronoDuration::minutes(5),
        };
        store
            .upsert_github_timeline_events(&[label(1), label(2)])
            .await
            .unwrap();
        let trigger = |n, minutes| {
            make_runner_event(
                events::ESCALATION_TRIGGERED,
                agent,
                None,
                n,
                None,
                now - ChronoDuration::minutes(minutes),
                Map::from_iter([("label".into(), json!("needs-human"))]),
            )
        };
        let heartbeat = |id, repo, ts| {
            sample_heartbeat_event(
                id,
                repo,
                agent,
                "run-1",
                RunnerState::Idle,
                None,
                None,
                0,
                ts,
            )
        };
        ingestion
            .ingest_events(IngestEventsRequest {
                events: vec![
                    heartbeat("initial", repo, now - ChronoDuration::minutes(1)),
                    trigger(1, 3),
                ],
            })
            .await
            .unwrap();
        let snapshot = GitHubIssueSnapshot {
            number: 2,
            state: if close_issue { "closed" } else { "open" }.into(),
            state_reason: None,
            labels: vec!["needs-human".into()],
            created_at: now - ChronoDuration::minutes(6),
            closed_at: close_issue.then_some(now),
            updated_at: now,
        };
        let during_fetch = async {
            let gate = client.timeline_gate.as_ref().unwrap();
            gate.wait().await;
            let event = match update {
                InterveningUpdate::NewerTrigger => trigger(2, 2),
                InterveningUpdate::Resync => {
                    store.fail_fleet_agent_reads(2);
                    trigger(2, 2)
                }
                InterveningUpdate::CountOnlyHeartbeat => {
                    // The trigger committed, but only a heartbeat has published its count.
                    store.ingest_events(&[trigger(2, 4)]).await.unwrap();
                    heartbeat("next", repo, now)
                }
            };
            ingestion
                .ingest_events(IngestEventsRequest {
                    events: vec![event, heartbeat("other", "octo/other", now)],
                })
                .await
                .unwrap();
            if matches!(update, InterveningUpdate::Resync) {
                let snapshot = store
                    .list_fleet_escalations(Some(repo), Some(agent))
                    .await
                    .unwrap();
                assert_eq!(snapshot.values().next().unwrap().1, 2);
            }
            gate.wait().await;
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            let (result, ()) = tokio::join!(
                reconciler.reconcile_issue(repo, 2, Some(&snapshot), now),
                during_fetch
            );
            result.unwrap();
        })
        .await
        .expect("ingestion must publish while the GitHub request is pending");

        let mut views = Vec::new();
        let mut resyncs = 0;
        while let Ok(notification) = rx.try_recv() {
            match notification {
                StreamNotification::FleetUpdated { view, .. } => views.push(view),
                StreamNotification::FleetResyncRequired {
                    repo: target,
                    agents,
                    ..
                } => {
                    assert_eq!(target, repo);
                    assert_eq!(
                        agents.unwrap().as_ref(),
                        &BTreeSet::from([agent.to_owned()])
                    );
                    resyncs += 1;
                }
                _ => {}
            }
        }
        assert_eq!(
            resyncs,
            usize::from(matches!(update, InterveningUpdate::Resync))
        );
        let mut expected = vec![(repo, Some(1), 1)];
        match update {
            InterveningUpdate::NewerTrigger => expected.push((repo, Some(2), 2)),
            InterveningUpdate::CountOnlyHeartbeat => expected.push((repo, Some(1), 2)),
            InterveningUpdate::Resync => {}
        }
        expected.push(("octo/other", None, 0));
        if close_issue {
            expected.push((repo, Some(1), 1));
        }
        assert_eq!(
            views
                .iter()
                .map(|view| (
                    view.repo.as_str(),
                    view.escalation.as_ref().and_then(|e| e.issue_number),
                    view.outstanding_escalation_count,
                ))
                .collect::<Vec<_>>(),
            expected
        );
        let rest = FleetLivenessService::new(store)
            .list_fleet_agents(Some(repo), None, now)
            .await
            .unwrap();
        assert_eq!(views.iter().rfind(|v| v.repo == repo), rest.agents.first());
    }

    #[tokio::test]
    async fn reconcile_issue_publishes_lifecycle_and_reconciled_events_to_event_hub() {
        use crate::stream::{StreamNotification, TelemetryEventHub};

        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());
        let hub = TelemetryEventHub::new();
        let mut rx = hub.subscribe();

        let t0 = dt("2026-12-11T10:00:00Z");
        let t1 = dt("2026-12-11T10:15:00Z");
        client.set_issue_snapshot(
            "octo/demo",
            GitHubIssueSnapshot {
                number: 77,
                state: "open".to_string(),
                state_reason: None,
                labels: vec![],
                created_at: t0,
                closed_at: None,
                updated_at: t1,
            },
            "\"iss-77\"",
        );
        client.set_timeline("octo/demo", 77, vec![], "\"tl-77\"");

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        )
        .with_event_hub(hub);

        let outcome = reconciler
            .reconcile_issue("octo/demo", 77, None, t1)
            .await
            .unwrap()
            .expect("non-backlog issue reconciled");
        assert_eq!(outcome.lifecycle.issue_number, 77);

        let notif = rx.try_recv().expect("lifecycle.updated notification");
        match notif {
            StreamNotification::LifecycleUpdated { lifecycle, .. } => {
                assert_eq!(lifecycle.repo, "octo/demo");
                assert_eq!(lifecycle.issue_number, 77);
            }
            other => panic!("expected LifecycleUpdated, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn store_failure_does_not_cache_etags_so_next_pass_closes_out_human_merge() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        let runner_events = vec![
            make_runner_event(
                events::WORK_CLAIMED,
                "agent-a[bot]",
                Some(Stage::Implementation),
                75,
                None,
                dt("2026-12-11T10:10:00Z"),
                Map::new(),
            ),
            make_runner_event(
                events::PR_OPENED,
                "agent-a[bot]",
                Some(Stage::Implementation),
                75,
                Some(175),
                dt("2026-12-11T10:20:00Z"),
                Map::new(),
            ),
            make_runner_event(
                events::PR_HANDOFF_HUMAN_MERGE,
                "agent-a[bot]",
                None,
                75,
                Some(175),
                dt("2026-12-11T10:30:00Z"),
                Map::new(),
            ),
        ];
        store.ingest_events(&runner_events).await.unwrap();

        // Phase 1: PR is open (awaiting human merge)
        client.set_issue_snapshot(
            "octo/demo",
            GitHubIssueSnapshot {
                number: 75,
                state: "open".to_string(),
                state_reason: None,
                labels: vec!["require-human-merge".to_string()],
                created_at: dt("2026-12-11T10:00:00Z"),
                closed_at: None,
                updated_at: dt("2026-12-11T10:30:00Z"),
            },
            "\"iss-75-v1\"",
        );
        client.set_pr_snapshot(
            "octo/demo",
            GitHubPrSnapshot {
                number: 175,
                state: "open".to_string(),
                created_at: dt("2026-12-11T10:20:00Z"),
                merged_at: None,
                merged_by: None,
                merge_commit_sha: None,
                closed_at: None,
                updated_at: dt("2026-12-11T10:30:00Z"),
            },
            "\"pr-175-v1\"",
        );
        client.set_timeline("octo/demo", 75, vec![], "\"tl-75-v1\"");

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        let before = reconciler
            .reconcile_issue("octo/demo", 75, None, dt("2026-12-11T10:35:00Z"))
            .await
            .unwrap()
            .expect("non-backlog issue reconciled");
        assert_eq!(
            before.lifecycle.status,
            IssueLifecycleStatus::AwaitingHumanMerge
        );

        // Phase 2: Human merges PR #175 and closes Issue #75, but store write fails transiently
        client.set_issue_snapshot(
            "octo/demo",
            GitHubIssueSnapshot {
                number: 75,
                state: "closed".to_string(),
                state_reason: Some("completed".to_string()),
                labels: vec![],
                created_at: dt("2026-12-11T10:00:00Z"),
                closed_at: Some(dt("2026-12-11T10:45:00Z")),
                updated_at: dt("2026-12-11T10:45:00Z"),
            },
            "\"iss-75-v2\"",
        );
        client.set_pr_snapshot(
            "octo/demo",
            GitHubPrSnapshot {
                number: 175,
                state: "closed".to_string(),
                created_at: dt("2026-12-11T10:20:00Z"),
                merged_at: Some(dt("2026-12-11T10:45:00Z")),
                merged_by: Some("maintainer".to_string()),
                merge_commit_sha: Some("dddddddddddddddddddddddddddddddddddddddd".to_string()),
                closed_at: Some(dt("2026-12-11T10:45:00Z")),
                updated_at: dt("2026-12-11T10:45:00Z"),
            },
            "\"pr-175-v2\"",
        );

        // Inject failure on PR merge milestone upsert (before lifecycle upsert)
        store.fail_next_github_timeline_upsert("simulated sqlite busy");
        let failed_pass = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:46:00Z"))
            .await
            .unwrap();
        assert_eq!(failed_pass.failed_issues, 1);
        assert_eq!(failed_pass.issues_reconciled, 0);

        // Inject failure on lifecycle upsert on the next attempt as well
        store.fail_next_lifecycle_upsert("simulated postgres disconnect");
        let failed_lifecycle = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:47:00Z"))
            .await
            .unwrap();
        assert_eq!(failed_lifecycle.failed_issues, 1);
        assert_eq!(failed_lifecycle.issues_reconciled, 0);

        // Phase 3: Store recovers; because ETags were not cached on failed attempts,
        // the next pass re-fetches and closes out the human merge.
        let recovered = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:48:00Z"))
            .await
            .unwrap();
        assert_eq!(recovered.failed_issues, 0);
        assert_eq!(recovered.issues_reconciled, 1);

        let lifecycles = store
            .list_issue_lifecycles(
                &IssuesQuery {
                    range: TimeRangeQuery {
                        repo: Some("octo/demo".to_string()),
                        ..TimeRangeQuery::default()
                    },
                    statuses: Vec::new(),
                    role: None,
                },
                &PaginationQuery::default(),
            )
            .await
            .unwrap();
        let lc = lifecycles
            .issues
            .into_iter()
            .find(|i| i.issue_number == 75)
            .unwrap();
        assert_eq!(lc.status, IssueLifecycleStatus::Merged);
        assert_eq!(lc.merged_by.as_deref(), Some("maintainer"));
        assert_eq!(lc.human_wait_ms, 900_000);

        let stored_event_names: Vec<String> = store
            .stored_events()
            .into_iter()
            .map(|e| e.record.event)
            .collect();
        assert!(stored_event_names.contains(&events::PR_MERGED_RECONCILED.to_string()));
        assert!(stored_event_names.contains(&events::ISSUE_COMPLETED_RECONCILED.to_string()));
    }

    #[tokio::test]
    async fn run_until_shutdown_cancels_in_flight_pass_promptly() {
        struct HangingGitHubTimelineClient {
            entered: Arc<tokio::sync::Notify>,
        }

        impl GitHubTimelineClient for HangingGitHubTimelineClient {
            fn fetch_issue_timeline<'a>(
                &'a self,
                _repo: &'a str,
                _issue_number: u64,
                _etag: Option<&'a str>,
            ) -> BoxFuture<
                'a,
                Result<ConditionalResponse<GitHubTimelineBatch>, GitHubTimelineClientError>,
            > {
                Box::pin(async move {
                    self.entered.notify_waiters();
                    std::future::pending().await
                })
            }

            fn fetch_issue_snapshot<'a>(
                &'a self,
                _repo: &'a str,
                _issue_number: u64,
                _etag: Option<&'a str>,
            ) -> BoxFuture<
                'a,
                Result<ConditionalResponse<GitHubIssueSnapshot>, GitHubTimelineClientError>,
            > {
                Box::pin(async move {
                    self.entered.notify_waiters();
                    std::future::pending().await
                })
            }

            fn fetch_pr_snapshot<'a>(
                &'a self,
                _repo: &'a str,
                _pr_number: u64,
                _etag: Option<&'a str>,
            ) -> BoxFuture<
                'a,
                Result<ConditionalResponse<GitHubPrSnapshot>, GitHubTimelineClientError>,
            > {
                Box::pin(async move {
                    self.entered.notify_waiters();
                    std::future::pending().await
                })
            }

            fn list_recently_updated_issues<'a>(
                &'a self,
                _repo: &'a str,
                _since: DateTime<Utc>,
                _etag: Option<&'a str>,
            ) -> BoxFuture<
                'a,
                Result<ConditionalResponse<Vec<GitHubIssueSnapshot>>, GitHubTimelineClientError>,
            > {
                Box::pin(async move {
                    self.entered.notify_waiters();
                    std::future::pending().await
                })
            }
        }

        let store = Arc::new(InMemoryTelemetryStore::new());
        let entered = Arc::new(tokio::sync::Notify::new());
        let client = Arc::new(HangingGitHubTimelineClient {
            entered: Arc::clone(&entered),
        });

        // Seed an active issue so the active pass immediately invokes the hanging client.
        let ev = make_runner_event(
            events::WORK_CLAIMED,
            "agent-a[bot]",
            Some(Stage::Implementation),
            42,
            None,
            dt("2026-12-11T10:05:00Z"),
            Map::new(),
        );
        let participant = fabrica_core::telemetry_api::derive_issue_participant(&ev).unwrap();
        store.ingest_events(&[ev]).await.unwrap();
        store
            .upsert_issue_participants(&[participant])
            .await
            .unwrap();

        let mut config = ReconcilerConfig::for_repos(["octo/demo"]);
        config.active_poll_interval = Duration::from_millis(20);
        config.sweep_interval = Duration::from_secs(3600);

        let reconciler = Arc::new(GitHubTimelineReconciler::new(store, client, config));
        let (tx, rx) = watch::channel(false);

        let notified = entered.notified();
        let handle = tokio::spawn(Arc::clone(&reconciler).run_until_shutdown(rx));

        // Wait until the reconciler pass is blocked inside the hanging client call.
        tokio::time::timeout(Duration::from_secs(2), notified)
            .await
            .expect("reconciler should enter hanging client call");

        tx.send(true).unwrap();

        // Shutdown must cancel the in-flight pass and exit promptly.
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("run_until_shutdown must exit promptly on shutdown")
            .expect("reconciler task should not panic");
    }

    #[tokio::test]
    async fn discover_target_repos_uses_allowlist_when_configured_else_discovers_from_store() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        // Seed participant in octo/demo
        let ev = make_runner_event(
            events::WORK_CLAIMED,
            "agent-a[bot]",
            Some(Stage::Implementation),
            88,
            None,
            dt("2026-12-11T10:05:00Z"),
            Map::new(),
        );
        let participant = fabrica_core::telemetry_api::derive_issue_participant(&ev).unwrap();
        store.ingest_events(&[ev]).await.unwrap();
        store
            .upsert_issue_participants(&[participant])
            .await
            .unwrap();

        // Dynamic mode (empty allowlist) discovers octo/demo from store
        let dyn_reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::default(),
        );
        let discovered = dyn_reconciler.discover_target_repos().await.unwrap();
        assert_eq!(discovered, vec!["octo/demo".to_string()]);

        // Explicit allowlist overrides dynamic discovery
        let allow_reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/pinned"]),
        );
        let allowed = allow_reconciler.discover_target_repos().await.unwrap();
        assert_eq!(allowed, vec!["octo/pinned".to_string()]);
    }

    #[tokio::test]
    async fn excludes_backlog_issue_from_sweep_active_and_direct_reconciliation() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        let backlog_snap = GitHubIssueSnapshot {
            number: 1,
            state: "open".to_string(),
            state_reason: None,
            labels: vec!["fabrica:backlog".to_string()],
            created_at: dt("2026-12-01T00:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        };
        let work_snap = GitHubIssueSnapshot {
            number: 42,
            state: "open".to_string(),
            state_reason: None,
            labels: vec![],
            created_at: dt("2026-12-11T09:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        };

        client.set_issue_snapshot("octo/demo", backlog_snap.clone(), "\"backlog-v1\"");
        client.set_issue_snapshot("octo/demo", work_snap.clone(), "\"iss-42-v1\"");
        client.set_timeline("octo/demo", 42, vec![], "\"tl-42\"");
        client.set_recent_issues(
            "octo/demo",
            vec![backlog_snap.clone(), work_snap],
            "\"sweep-backlog\"",
        );

        // Even if a participant record exists for #1, active reconciliation must skip it.
        let ev = make_runner_event(
            events::WORK_CLAIMED,
            "agent-a[bot]",
            Some(Stage::Implementation),
            1,
            None,
            dt("2026-12-11T09:30:00Z"),
            Map::new(),
        );
        let participant = fabrica_core::telemetry_api::derive_issue_participant(&ev).unwrap();
        store.ingest_events(&[ev]).await.unwrap();
        store
            .upsert_issue_participants(&[participant])
            .await
            .unwrap();

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        // 1. Direct reconcile_issue skips #1 (both with prefetched snapshot and fetched snapshot).
        assert_eq!(
            reconciler
                .reconcile_issue(
                    "octo/demo",
                    1,
                    Some(&backlog_snap),
                    dt("2026-12-11T10:01:00Z")
                )
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            reconciler
                .reconcile_issue("octo/demo", 1, None, dt("2026-12-11T10:02:00Z"))
                .await
                .unwrap(),
            None
        );
        // Repeat direct call hitting 304 Not Modified on snapshot still skips #1.
        assert_eq!(
            reconciler
                .reconcile_issue("octo/demo", 1, None, dt("2026-12-11T10:03:00Z"))
                .await
                .unwrap(),
            None
        );

        // 2. Sweep reconciles #42 and skips #1.
        let sweep = reconciler
            .reconcile_sweep(
                "octo/demo",
                dt("2026-12-11T08:00:00Z"),
                dt("2026-12-11T10:04:00Z"),
            )
            .await
            .unwrap();
        assert_eq!(sweep.issues_reconciled, 1);
        assert_eq!(sweep.failed_issues, 0);

        // 3. Active pass skips #1 and reconciles only #42.
        let active = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:05:00Z"))
            .await
            .unwrap();
        assert_eq!(active.issues_reconciled, 1);
        assert_eq!(active.failed_issues, 0);

        let lifecycles = store
            .list_issue_lifecycles(&IssuesQuery::default(), &PaginationQuery::default())
            .await
            .unwrap();
        let issue_numbers: Vec<u64> = lifecycles.issues.iter().map(|i| i.issue_number).collect();
        assert_eq!(issue_numbers, vec![42]);
    }

    #[tokio::test]
    async fn cross_referenced_pr_mentions_do_not_link_unrelated_open_issues_or_poison_re_reconciliation()
     {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        // PR #223 implements #21 and incidentally mentions #157 and #158.
        client.set_pr_snapshot(
            "octo/demo",
            GitHubPrSnapshot {
                number: 223,
                state: "closed".to_string(),
                created_at: dt("2026-12-11T10:00:00Z"),
                merged_at: Some(dt("2026-12-11T11:00:00Z")),
                merged_by: Some("maintainer".to_string()),
                merge_commit_sha: Some("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_string()),
                closed_at: Some(dt("2026-12-11T11:00:00Z")),
                updated_at: dt("2026-12-11T11:00:00Z"),
            },
            "\"pr-223\"",
        );

        for issue_num in [157u64, 158u64] {
            client.set_issue_snapshot(
                "octo/demo",
                GitHubIssueSnapshot {
                    number: issue_num,
                    state: "open".to_string(),
                    state_reason: None,
                    labels: vec![],
                    created_at: dt("2026-12-11T09:00:00Z"),
                    closed_at: None,
                    updated_at: dt("2026-12-11T10:30:00Z"),
                },
                &format!("\"iss-{issue_num}\""),
            );
            // Simulate even legacy/unfiltered `cross-referenced` rows carrying `pr_number: Some(223)`.
            client.set_timeline(
                "octo/demo",
                issue_num,
                vec![StoredGitHubTimelineEvent {
                    repo: "octo/demo".to_string(),
                    entity_type: "issue".to_string(),
                    entity_number: issue_num,
                    github_event_id: format!("xref-{issue_num}-223"),
                    event_type: "cross-referenced".to_string(),
                    actor: Some("agent-a[bot]".to_string()),
                    label_name: None,
                    pr_number: Some(223),
                    merge_commit_sha: None,
                    state_reason: None,
                    occurred_at: dt("2026-12-11T10:00:00Z"),
                }],
                &format!("\"tl-{issue_num}\""),
            );
        }

        // The stale link on #158 must not carry over PR #223's merge or human wait.
        store
            .upsert_github_timeline_events(&[StoredGitHubTimelineEvent {
                repo: "octo/demo".to_string(),
                entity_type: "pr".to_string(),
                entity_number: 223,
                github_event_id: "label-223".to_string(),
                event_type: "labeled".to_string(),
                actor: None,
                label_name: Some("needs-human".to_string()),
                pr_number: Some(223),
                merge_commit_sha: None,
                state_reason: None,
                occurred_at: dt("2026-12-11T10:30:00Z"),
            }])
            .await
            .unwrap();
        store
            .upsert_github_timeline_events(&[StoredGitHubTimelineEvent {
                repo: "octo/demo".to_string(),
                entity_type: "issue".to_string(),
                entity_number: 158,
                github_event_id: "snapshot:pr:223:merged".to_string(),
                event_type: "merged".to_string(),
                actor: Some("maintainer".to_string()),
                label_name: None,
                pr_number: Some(223),
                merge_commit_sha: Some("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_string()),
                state_reason: None,
                occurred_at: dt("2026-12-11T11:00:00Z"),
            }])
            .await
            .unwrap();
        store
            .upsert_issue_lifecycle(&IssueLifecycleSummary {
                repo: "octo/demo".to_string(),
                issue_number: 158,
                issue_trace_id: compute_issue_trace_id("octo/demo", 158),
                status: IssueLifecycleStatus::AwaitingReview,
                owner_agent: None,
                pr_number: Some(223),
                issue_created_at: Some(dt("2026-12-11T09:00:00Z")),
                triage_completed_at: None,
                first_claimed_at: None,
                pr_opened_at: Some(dt("2026-12-11T10:00:00Z")),
                handoff_at: None,
                merged_at: Some(dt("2026-12-11T11:00:00Z")),
                closed_at: None,
                merged_by: Some("maintainer".to_string()),
                lead_time_ms: Some(7_200_000),
                cycle_time_ms: None,
                pre_claim_triage_wait_ms: 0,
                pre_claim_backlog_wait_ms: 0,
                active_agent_execution_ms: 0,
                remote_ci_wait_ms: 0,
                peer_review_queue_wait_ms: 0,
                human_wait_ms: 0,
                unattributed_gap_ms: 0,
                rework_ms: 0,
                rework_active_agent_execution_ms: 0,
                rework_remote_ci_wait_ms: 0,
                rework_peer_review_queue_wait_ms: 0,
                workflow: fabrica_core::telemetry::WorkflowId::default(),
                has_runner_telemetry: false,
                pre_claim_human_wait_ms: 0,
                first_pass_ms: 0,
                backward_loop_ms: 0,
                intra_phase_loop_ms: 0,
                backward_loop_cycles: 0,
                intra_phase_loop_cycles: 0,
                loop_breakdown: Vec::new(),
                rework_rounds: 0,
                review_rounds: 0,
                escalation_count: 0,
                total_ai_credits: 0.0,
                total_input_tokens: 0,
                total_output_tokens: 0,
                updated_at: dt("2026-12-11T11:01:00Z"),
            })
            .await
            .unwrap();

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        let out_157 = reconciler
            .reconcile_issue("octo/demo", 157, None, dt("2026-12-11T11:05:00Z"))
            .await
            .unwrap()
            .expect("issue 157 reconciled");
        assert_eq!(out_157.lifecycle.status, IssueLifecycleStatus::Open);
        assert_eq!(out_157.lifecycle.pr_number, None);
        assert_eq!(out_157.lifecycle.pr_opened_at, None);
        assert_eq!(out_157.lifecycle.merged_at, None);
        assert_eq!(out_157.lifecycle.merged_by, None);

        let out_158 = reconciler
            .reconcile_issue("octo/demo", 158, None, dt("2026-12-11T11:05:00Z"))
            .await
            .unwrap()
            .expect("issue 158 reconciled");
        assert_eq!(out_158.lifecycle.status, IssueLifecycleStatus::Open);
        assert_eq!(out_158.lifecycle.pr_number, None);
        assert_eq!(out_158.lifecycle.pr_opened_at, None);
        assert_eq!(out_158.lifecycle.merged_at, None);
        assert_eq!(out_158.lifecycle.merged_by, None);
        assert_eq!(out_158.lifecycle.human_wait_ms, 0);
    }

    #[tokio::test]
    async fn authoritative_connected_pr_reconciles_merge_without_runner_events() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        client.set_issue_snapshot(
            "octo/demo",
            GitHubIssueSnapshot {
                number: 21,
                state: "closed".to_string(),
                state_reason: Some("completed".to_string()),
                labels: vec![],
                created_at: dt("2026-12-11T09:00:00Z"),
                closed_at: Some(dt("2026-12-11T11:00:00Z")),
                updated_at: dt("2026-12-11T11:00:00Z"),
            },
            "\"iss-21\"",
        );
        client.set_timeline(
            "octo/demo",
            21,
            vec![StoredGitHubTimelineEvent {
                repo: "octo/demo".to_string(),
                entity_type: "issue".to_string(),
                entity_number: 21,
                github_event_id: "conn-21-223".to_string(),
                event_type: "connected".to_string(),
                actor: Some("agent-a[bot]".to_string()),
                label_name: None,
                pr_number: Some(223),
                merge_commit_sha: None,
                state_reason: None,
                occurred_at: dt("2026-12-11T10:00:00Z"),
            }],
            "\"tl-21\"",
        );
        client.set_pr_snapshot(
            "octo/demo",
            GitHubPrSnapshot {
                number: 223,
                state: "closed".to_string(),
                created_at: dt("2026-12-11T10:00:00Z"),
                merged_at: Some(dt("2026-12-11T11:00:00Z")),
                merged_by: Some("maintainer".to_string()),
                merge_commit_sha: Some("ffffffffffffffffffffffffffffffffffffffff".to_string()),
                closed_at: Some(dt("2026-12-11T11:00:00Z")),
                updated_at: dt("2026-12-11T11:00:00Z"),
            },
            "\"pr-223\"",
        );

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        let first = reconciler
            .reconcile_issue("octo/demo", 21, None, dt("2026-12-11T11:05:00Z"))
            .await
            .unwrap()
            .expect("issue 21 reconciled");
        assert_eq!(first.lifecycle.status, IssueLifecycleStatus::Merged);
        assert_eq!(first.lifecycle.pr_number, Some(223));
        assert_eq!(
            first.lifecycle.pr_opened_at,
            Some(dt("2026-12-11T10:00:00Z"))
        );
        assert_eq!(first.lifecycle.merged_at, Some(dt("2026-12-11T11:00:00Z")));
        assert_eq!(first.lifecycle.merged_by.as_deref(), Some("maintainer"));

        // Subsequent 304 Not Modified poll preserves reconciled PR fields.
        let second = reconciler
            .reconcile_issue("octo/demo", 21, None, dt("2026-12-11T11:06:00Z"))
            .await
            .unwrap()
            .expect("issue 21 re-reconciled");
        assert_eq!(second.lifecycle.status, IssueLifecycleStatus::Merged);
        assert_eq!(second.lifecycle.pr_number, Some(223));
        assert_eq!(
            second.lifecycle.pr_opened_at,
            Some(dt("2026-12-11T10:00:00Z"))
        );
        assert_eq!(second.lifecycle.merged_at, Some(dt("2026-12-11T11:00:00Z")));
        assert_eq!(second.lifecycle.merged_by.as_deref(), Some("maintainer"));
    }

    fn pre_seeded_backlog_lifecycle(repo: &str, issue_number: u64) -> IssueLifecycleSummary {
        IssueLifecycleSummary {
            repo: repo.to_string(),
            issue_number,
            issue_trace_id: compute_issue_trace_id(repo, issue_number),
            status: IssueLifecycleStatus::Merged,
            owner_agent: None,
            pr_number: Some(99),
            issue_created_at: Some(dt("2026-12-01T00:00:00Z")),
            triage_completed_at: None,
            first_claimed_at: None,
            pr_opened_at: Some(dt("2026-12-02T00:00:00Z")),
            handoff_at: None,
            merged_at: Some(dt("2026-12-03T00:00:00Z")),
            closed_at: None,
            merged_by: Some("maintainer".to_string()),
            lead_time_ms: Some(172_800_000),
            cycle_time_ms: None,
            pre_claim_triage_wait_ms: 0,
            pre_claim_backlog_wait_ms: 0,
            active_agent_execution_ms: 0,
            remote_ci_wait_ms: 0,
            peer_review_queue_wait_ms: 0,
            human_wait_ms: 0,
            unattributed_gap_ms: 0,
            rework_ms: 0,
            rework_active_agent_execution_ms: 0,
            rework_remote_ci_wait_ms: 0,
            rework_peer_review_queue_wait_ms: 0,
            workflow: fabrica_core::telemetry::WorkflowId::default(),
            has_runner_telemetry: false,
            pre_claim_human_wait_ms: 0,
            first_pass_ms: 0,
            backward_loop_ms: 0,
            intra_phase_loop_ms: 0,
            backward_loop_cycles: 0,
            intra_phase_loop_cycles: 0,
            loop_breakdown: Vec::new(),
            rework_rounds: 0,
            review_rounds: 0,
            escalation_count: 0,
            total_ai_credits: 0.0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            updated_at: dt("2026-12-03T00:01:00Z"),
        }
    }

    #[tokio::test]
    async fn purges_pre_seeded_backlog_issue_row_on_sweep_and_retries_after_store_error() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        let backlog_snap = GitHubIssueSnapshot {
            number: 1,
            state: "open".to_string(),
            state_reason: None,
            labels: vec!["fabrica:backlog".to_string()],
            created_at: dt("2026-12-01T00:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        };
        let work_snap = GitHubIssueSnapshot {
            number: 42,
            state: "open".to_string(),
            state_reason: None,
            labels: vec![],
            created_at: dt("2026-12-11T09:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        };

        client.set_issue_snapshot("octo/demo", backlog_snap.clone(), "\"backlog-v1\"");
        client.set_issue_snapshot("octo/demo", work_snap.clone(), "\"iss-42-v1\"");
        client.set_timeline("octo/demo", 42, vec![], "\"tl-42\"");
        client.set_recent_issues(
            "octo/demo",
            vec![backlog_snap, work_snap],
            "\"sweep-backlog-purge\"",
        );

        store
            .upsert_issue_lifecycle(&pre_seeded_backlog_lifecycle("octo/demo", 1))
            .await
            .unwrap();

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        // Transient delete failure leaves sweep ETag uncached so the next sweep retries.
        store.fail_next_lifecycle_delete("transient delete failure");
        let first_sweep = reconciler
            .reconcile_sweep(
                "octo/demo",
                dt("2026-12-11T08:00:00Z"),
                dt("2026-12-11T10:01:00Z"),
            )
            .await
            .unwrap();
        assert_eq!(first_sweep.failed_issues, 1);
        assert_eq!(first_sweep.issues_reconciled, 1);
        assert!(
            store
                .get_issue_lifecycle("octo/demo", 1)
                .await
                .unwrap()
                .is_some()
        );

        // Retry purges #1 and caches the sweep ETag.
        let second_sweep = reconciler
            .reconcile_sweep(
                "octo/demo",
                dt("2026-12-11T08:00:00Z"),
                dt("2026-12-11T10:02:00Z"),
            )
            .await
            .unwrap();
        assert!(!second_sweep.not_modified);
        assert_eq!(second_sweep.failed_issues, 0);
        assert_eq!(second_sweep.issues_reconciled, 1);
        assert!(
            store
                .get_issue_lifecycle("octo/demo", 1)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_issue_lifecycle("octo/demo", 42)
                .await
                .unwrap()
                .is_some()
        );

        // Subsequent sweep hits cached ETag.
        let third_sweep = reconciler
            .reconcile_sweep(
                "octo/demo",
                dt("2026-12-11T08:00:00Z"),
                dt("2026-12-11T10:03:00Z"),
            )
            .await
            .unwrap();
        assert!(third_sweep.not_modified);
    }

    #[tokio::test]
    async fn purges_pre_seeded_backlog_issue_row_on_active_reconciliation_and_stops_polling() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        let backlog_snap = GitHubIssueSnapshot {
            number: 1,
            state: "open".to_string(),
            state_reason: None,
            labels: vec!["fabrica:backlog".to_string()],
            created_at: dt("2026-12-01T00:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        };
        let work_snap = GitHubIssueSnapshot {
            number: 42,
            state: "open".to_string(),
            state_reason: None,
            labels: vec![],
            created_at: dt("2026-12-11T09:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        };

        client.set_issue_snapshot("octo/demo", backlog_snap, "\"backlog-v1\"");
        client.set_issue_snapshot("octo/demo", work_snap, "\"iss-42-v1\"");
        client.set_timeline("octo/demo", 42, vec![], "\"tl-42\"");

        // Pre-seed #1 as status=Merged with closed_at=None (needs_poll=true) plus active #42.
        store
            .upsert_issue_lifecycle(&pre_seeded_backlog_lifecycle("octo/demo", 1))
            .await
            .unwrap();
        let mut active_42 = pre_seeded_backlog_lifecycle("octo/demo", 42);
        active_42.status = IssueLifecycleStatus::Open;
        active_42.pr_number = None;
        active_42.pr_opened_at = None;
        active_42.merged_at = None;
        active_42.merged_by = None;
        active_42.lead_time_ms = None;
        store.upsert_issue_lifecycle(&active_42).await.unwrap();

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        // Transient delete failure leaves #1's snapshot ETag uncached and retries next pass.
        store.fail_next_lifecycle_delete("transient delete failure");
        let first_active = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:01:00Z"))
            .await
            .unwrap();
        assert_eq!(first_active.failed_issues, 1);
        assert_eq!(first_active.issues_reconciled, 1);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);
        assert!(
            store
                .get_issue_lifecycle("octo/demo", 1)
                .await
                .unwrap()
                .is_some()
        );

        // Second active pass purges #1 from issue_lifecycles.
        let second_active = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:02:00Z"))
            .await
            .unwrap();
        assert_eq!(second_active.failed_issues, 0);
        assert_eq!(second_active.issues_reconciled, 1);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 2);
        assert!(
            store
                .get_issue_lifecycle("octo/demo", 1)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_issue_lifecycle("octo/demo", 42)
                .await
                .unwrap()
                .is_some()
        );

        // Third active pass must no longer poll #1 at all, while continuing to poll #42.
        let third_active = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:03:00Z"))
            .await
            .unwrap();
        assert_eq!(third_active.failed_issues, 0);
        assert_eq!(third_active.issues_reconciled, 1);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 2);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 42), 3);
    }

    #[tokio::test]
    async fn purges_pre_existing_row_on_direct_reconcile_when_issue_later_labeled_backlog() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        let initial_snap = GitHubIssueSnapshot {
            number: 55,
            state: "open".to_string(),
            state_reason: None,
            labels: vec![],
            created_at: dt("2026-12-11T09:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        };
        client.set_issue_snapshot("octo/demo", initial_snap, "\"iss-55-v1\"");
        client.set_timeline("octo/demo", 55, vec![], "\"tl-55\"");

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        // Reconcile #55 before it carries the backlog label.
        assert!(
            reconciler
                .reconcile_issue("octo/demo", 55, None, dt("2026-12-11T10:01:00Z"))
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .get_issue_lifecycle("octo/demo", 55)
                .await
                .unwrap()
                .is_some()
        );

        // Later adding the backlog label causes direct fetched reconcile_issue to purge #55.
        let labeled_snap = GitHubIssueSnapshot {
            number: 55,
            state: "open".to_string(),
            state_reason: None,
            labels: vec!["fabrica:backlog".to_string()],
            created_at: dt("2026-12-11T09:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:05:00Z"),
        };
        client.set_issue_snapshot("octo/demo", labeled_snap.clone(), "\"iss-55-v2\"");

        assert_eq!(
            reconciler
                .reconcile_issue("octo/demo", 55, None, dt("2026-12-11T10:06:00Z"))
                .await
                .unwrap(),
            None
        );
        assert!(
            store
                .get_issue_lifecycle("octo/demo", 55)
                .await
                .unwrap()
                .is_none()
        );

        // Direct reconcile_issue with a prefetched backlog snapshot also purges a pre-seeded row.
        store
            .upsert_issue_lifecycle(&pre_seeded_backlog_lifecycle("octo/demo", 55))
            .await
            .unwrap();
        assert_eq!(
            reconciler
                .reconcile_issue(
                    "octo/demo",
                    55,
                    Some(&labeled_snap),
                    dt("2026-12-11T10:07:00Z")
                )
                .await
                .unwrap(),
            None
        );
        assert!(
            store
                .get_issue_lifecycle("octo/demo", 55)
                .await
                .unwrap()
                .is_none()
        );

        // Repeat direct call hitting 304 Not Modified on an excluded backlog issue also purges
        // any lingering stale row.
        store
            .upsert_issue_lifecycle(&pre_seeded_backlog_lifecycle("octo/demo", 55))
            .await
            .unwrap();
        assert_eq!(
            reconciler
                .reconcile_issue("octo/demo", 55, None, dt("2026-12-11T10:08:00Z"))
                .await
                .unwrap(),
            None
        );
        assert!(
            store
                .get_issue_lifecycle("octo/demo", 55)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn materialize_issue_lifecycle_derives_updated_at_from_actual_activity_not_reconciliation_now()
    {
        let created = dt("2026-12-10T08:00:00Z");
        let claimed = dt("2026-12-10T09:00:00Z");
        let merged = dt("2026-12-10T10:30:00Z");
        let later_now = dt("2026-12-13T18:00:00Z");
        let much_later_now = dt("2026-12-14T22:00:00Z");

        let corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: "octo/demo".to_string(),
            run_id: "run-318".to_string(),
            stage: Some(StageId::from(Stage::Implementation)),
            issue_number: Some(318),
            pr_number: Some(400),
            ..Default::default()
        };
        let runner_events = vec![LogRecord::new(
            LogLevel::Info,
            events::WORK_CLAIMED,
            &corr,
            claimed,
            Map::new(),
        )];
        let pr_snap = GitHubPrSnapshot {
            number: 400,
            state: "closed".to_string(),
            created_at: dt("2026-12-10T10:00:00Z"),
            merged_at: Some(merged),
            closed_at: Some(merged),
            merged_by: Some("octo-agent-alejandro[bot]".to_string()),
            merge_commit_sha: Some("sha-400".to_string()),
            updated_at: merged,
        };
        let issue_snap = GitHubIssueSnapshot {
            number: 318,
            state: "closed".to_string(),
            state_reason: Some("completed".to_string()),
            labels: vec![],
            created_at: created,
            closed_at: Some(merged),
            updated_at: merged,
        };

        let first = materialize_issue_lifecycle(
            "octo/demo",
            318,
            "trace-octo-demo-318",
            &runner_events,
            &[],
            Some(&issue_snap),
            Some(&pr_snap),
            None,
            later_now,
        );
        assert_eq!(first.updated_at, merged);
        assert!(first.has_runner_telemetry);
        assert_eq!(first.first_pass_ms, 90 * 60 * 1000);

        // Re-reconciling the unchanged issue at a later `now` must not advance `updated_at`.
        let second = materialize_issue_lifecycle(
            "octo/demo",
            318,
            "trace-octo-demo-318",
            &runner_events,
            &[],
            Some(&issue_snap),
            Some(&pr_snap),
            Some(&first),
            much_later_now,
        );
        assert_eq!(second.updated_at, merged);

        // A later reconciled GitHub timeline event advances `updated_at` to that event's timestamp.
        let gh_follow = dt("2026-12-10T11:00:00Z");
        let gh_events = vec![StoredGitHubTimelineEvent {
            repo: "octo/demo".to_string(),
            entity_type: "issue".to_string(),
            entity_number: 318,
            pr_number: Some(400),
            github_event_id: "gh-ev-1".to_string(),
            event_type: "commented".to_string(),
            actor: Some("timfpark".to_string()),
            label_name: None,
            merge_commit_sha: None,
            state_reason: None,
            occurred_at: gh_follow,
        }];
        let third = materialize_issue_lifecycle(
            "octo/demo",
            318,
            "trace-octo-demo-318",
            &runner_events,
            &gh_events,
            Some(&issue_snap),
            Some(&pr_snap),
            Some(&second),
            much_later_now,
        );
        assert_eq!(third.updated_at, gh_follow);

        // When no lifecycle or event timestamps exist at all, fall back to `now`.
        let fallback = materialize_issue_lifecycle(
            "octo/demo",
            999,
            "trace-octo-demo-999",
            &[],
            &[],
            None,
            None,
            None,
            later_now,
        );
        assert_eq!(fallback.updated_at, later_now);
    }

    #[tokio::test]
    async fn purges_backlog_issue_participants_stops_active_polling_and_hides_from_agent_analytics()
    {
        use crate::agents::AgentAnalyticsService;
        use fabrica_core::telemetry_api::{AgentIssueRole, IssueParticipantRecord};

        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        let backlog_snap = GitHubIssueSnapshot {
            number: 1,
            state: "open".to_string(),
            state_reason: None,
            labels: vec!["fabrica:backlog".to_string()],
            created_at: dt("2026-12-01T00:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        };
        let work_snap = GitHubIssueSnapshot {
            number: 42,
            state: "open".to_string(),
            state_reason: None,
            labels: vec![],
            created_at: dt("2026-12-11T09:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        };

        client.set_issue_snapshot("octo/demo", backlog_snap, "\"backlog-v1\"");
        client.set_issue_snapshot("octo/demo", work_snap, "\"iss-42-v1\"");
        client.set_timeline("octo/demo", 42, vec![], "\"tl-42\"");

        // Seed both issue_lifecycles and issue_participants for backlog issue #1 and active #42.
        store
            .upsert_issue_lifecycle(&pre_seeded_backlog_lifecycle("octo/demo", 1))
            .await
            .unwrap();
        let mut active_42 = pre_seeded_backlog_lifecycle("octo/demo", 42);
        active_42.status = IssueLifecycleStatus::Open;
        active_42.pr_number = None;
        active_42.pr_opened_at = None;
        active_42.merged_at = None;
        active_42.merged_by = None;
        active_42.lead_time_ms = None;
        store.upsert_issue_lifecycle(&active_42).await.unwrap();

        let backlog_author = IssueParticipantRecord {
            repo: "octo/demo".to_string(),
            issue_number: 1,
            issue_trace_id: compute_issue_trace_id("octo/demo", 1),
            agent: "agent-a[bot]".to_string(),
            role: AgentIssueRole::Author,
            first_seen_at: dt("2026-12-11T09:30:00Z"),
            last_seen_at: dt("2026-12-11T09:45:00Z"),
        };
        let backlog_reviewer = IssueParticipantRecord {
            repo: "octo/demo".to_string(),
            issue_number: 1,
            issue_trace_id: compute_issue_trace_id("octo/demo", 1),
            agent: "agent-b[bot]".to_string(),
            role: AgentIssueRole::Reviewer,
            first_seen_at: dt("2026-12-11T09:50:00Z"),
            last_seen_at: dt("2026-12-11T09:55:00Z"),
        };
        let work_author = IssueParticipantRecord {
            repo: "octo/demo".to_string(),
            issue_number: 42,
            issue_trace_id: compute_issue_trace_id("octo/demo", 42),
            agent: "agent-a[bot]".to_string(),
            role: AgentIssueRole::Author,
            first_seen_at: dt("2026-12-11T09:30:00Z"),
            last_seen_at: dt("2026-12-11T09:45:00Z"),
        };
        store
            .upsert_issue_participants(&[
                backlog_author.clone(),
                backlog_reviewer.clone(),
                work_author,
            ])
            .await
            .unwrap();

        let analytics = AgentAnalyticsService::new(Arc::clone(&store));
        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        // Before reconciliation, AgentAnalyticsService counts both #1 and #42.
        let before_roster = analytics
            .list_agents(&TimeRangeQuery::default(), dt("2026-12-11T10:00:00Z"))
            .await
            .unwrap();
        let before_agent_a = before_roster
            .agents
            .iter()
            .find(|a| a.agent == "agent-a[bot]")
            .expect("agent-a[bot] in roster");
        assert_eq!(before_agent_a.authored_issues, 2);

        // Pass 1 purges both issue_lifecycles and issue_participants for #1.
        let pass1 = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:01:00Z"))
            .await
            .unwrap();
        assert_eq!(pass1.failed_issues, 0);
        assert_eq!(pass1.issues_reconciled, 1);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);
        assert!(
            store
                .get_issue_lifecycle("octo/demo", 1)
                .await
                .unwrap()
                .is_none()
        );
        let remaining_participants = store
            .list_issue_participants(&TimeRangeQuery::default(), None)
            .await
            .unwrap();
        assert!(remaining_participants.iter().all(|p| p.issue_number != 1));
        assert!(remaining_participants.iter().any(|p| p.issue_number == 42));

        // AgentAnalyticsService no longer reports #1 in roster or per-agent activity.
        let after_roster = analytics
            .list_agents(&TimeRangeQuery::default(), dt("2026-12-11T10:01:30Z"))
            .await
            .unwrap();
        let after_agent_a = after_roster
            .agents
            .iter()
            .find(|a| a.agent == "agent-a[bot]")
            .expect("agent-a[bot] in roster");
        assert_eq!(after_agent_a.authored_issues, 1);
        assert!(
            after_roster
                .agents
                .iter()
                .all(|a| a.agent != "agent-b[bot]"),
            "agent-b[bot] had only the excluded backlog issue participant row"
        );

        let activity_a = analytics
            .get_agent_activity(
                "agent-a[bot]",
                &TimeRangeQuery::default(),
                &PaginationQuery::default(),
                dt("2026-12-11T10:01:30Z"),
            )
            .await
            .unwrap();
        assert_eq!(activity_a.totals.authored_issues, 1);
        assert_eq!(activity_a.recent_issues.len(), 1);
        assert_eq!(activity_a.recent_issues[0].issue_number, 42);

        // Pass 2 must not issue any fetch_issue_snapshot calls for #1.
        let pass2 = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:02:00Z"))
            .await
            .unwrap();
        assert_eq!(pass2.failed_issues, 0);
        assert_eq!(pass2.issues_reconciled, 1);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 42), 2);

        // Even if historical reprojection rebuilds issue_participants rows for #1,
        // active polling purges them locally without fetching the GitHub snapshot
        // so AgentAnalyticsService continues to omit the excluded Backlog Issue.
        store
            .upsert_issue_participants(&[backlog_author, backlog_reviewer])
            .await
            .unwrap();
        let pass3 = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:03:00Z"))
            .await
            .unwrap();
        assert_eq!(pass3.failed_issues, 0);
        assert_eq!(pass3.issues_reconciled, 1);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 42), 3);

        let post_reproject_participants = store
            .list_issue_participants(&TimeRangeQuery::default(), None)
            .await
            .unwrap();
        assert!(
            post_reproject_participants
                .iter()
                .all(|p| p.issue_number != 1)
        );
        assert!(
            post_reproject_participants
                .iter()
                .any(|p| p.issue_number == 42)
        );

        let post_reproject_roster = analytics
            .list_agents(&TimeRangeQuery::default(), dt("2026-12-11T10:03:30Z"))
            .await
            .unwrap();
        let post_reproject_agent_a = post_reproject_roster
            .agents
            .iter()
            .find(|a| a.agent == "agent-a[bot]")
            .expect("agent-a[bot] in roster");
        assert_eq!(post_reproject_agent_a.authored_issues, 1);
        assert!(
            post_reproject_roster
                .agents
                .iter()
                .all(|a| a.agent != "agent-b[bot]"),
            "agent-b[bot] had only the re-projected excluded backlog issue participant row"
        );

        let post_reproject_activity_a = analytics
            .get_agent_activity(
                "agent-a[bot]",
                &TimeRangeQuery::default(),
                &PaginationQuery::default(),
                dt("2026-12-11T10:03:30Z"),
            )
            .await
            .unwrap();
        assert_eq!(post_reproject_activity_a.totals.authored_issues, 1);
        assert_eq!(post_reproject_activity_a.recent_issues.len(), 1);
        assert_eq!(post_reproject_activity_a.recent_issues[0].issue_number, 42);
    }

    #[tokio::test]
    async fn reconcile_active_issues_retries_excluded_backlog_participant_purge_after_store_error()
    {
        use fabrica_core::telemetry_api::{AgentIssueRole, IssueParticipantRecord};

        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        let backlog_snap = GitHubIssueSnapshot {
            number: 1,
            state: "open".to_string(),
            state_reason: None,
            labels: vec!["fabrica:backlog".to_string()],
            created_at: dt("2026-12-01T00:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        };
        let work_snap = GitHubIssueSnapshot {
            number: 42,
            state: "open".to_string(),
            state_reason: None,
            labels: vec![],
            created_at: dt("2026-12-11T09:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        };

        client.set_issue_snapshot("octo/demo", backlog_snap, "\"backlog-v1\"");
        client.set_issue_snapshot("octo/demo", work_snap, "\"iss-42-v1\"");
        client.set_timeline("octo/demo", 42, vec![], "\"tl-42\"");

        store
            .upsert_issue_lifecycle(&pre_seeded_backlog_lifecycle("octo/demo", 1))
            .await
            .unwrap();
        let mut active_42 = pre_seeded_backlog_lifecycle("octo/demo", 42);
        active_42.status = IssueLifecycleStatus::Open;
        active_42.pr_number = None;
        active_42.pr_opened_at = None;
        active_42.merged_at = None;
        active_42.merged_by = None;
        active_42.lead_time_ms = None;
        store.upsert_issue_lifecycle(&active_42).await.unwrap();

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        // First active pass discovers and excludes backlog issue #1.
        let initial = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:01:00Z"))
            .await
            .unwrap();
        assert_eq!(initial.failed_issues, 0);
        assert_eq!(initial.issues_reconciled, 1);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);

        // Simulate historical reprojection inserting multiple participant rows for #1.
        store
            .upsert_issue_participants(&[
                IssueParticipantRecord {
                    repo: "octo/demo".to_string(),
                    issue_number: 1,
                    issue_trace_id: compute_issue_trace_id("octo/demo", 1),
                    agent: "agent-a[bot]".to_string(),
                    role: AgentIssueRole::Author,
                    first_seen_at: dt("2026-12-11T09:30:00Z"),
                    last_seen_at: dt("2026-12-11T09:45:00Z"),
                },
                IssueParticipantRecord {
                    repo: "octo/demo".to_string(),
                    issue_number: 1,
                    issue_trace_id: compute_issue_trace_id("octo/demo", 1),
                    agent: "agent-b[bot]".to_string(),
                    role: AgentIssueRole::Reviewer,
                    first_seen_at: dt("2026-12-11T09:50:00Z"),
                    last_seen_at: dt("2026-12-11T09:55:00Z"),
                },
            ])
            .await
            .unwrap();

        // A transient store delete failure is counted once per deduplicated issue without
        // polling GitHub for #1 or aborting reconciliation of active issue #42.
        store.fail_next_lifecycle_delete("transient delete failure");
        let failed_pass = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:02:00Z"))
            .await
            .unwrap();
        assert_eq!(failed_pass.failed_issues, 1);
        assert_eq!(failed_pass.issues_reconciled, 1);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 42), 2);
        let remaining_after_failure = store
            .list_issue_participants(&TimeRangeQuery::default(), None)
            .await
            .unwrap();
        assert_eq!(
            remaining_after_failure
                .iter()
                .filter(|p| p.issue_number == 1)
                .count(),
            2,
            "deduplicated single delete call failed, leaving both participant rows for retry"
        );

        // Subsequent active pass retries the local purge and clears both participant rows.
        let retry_pass = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:03:00Z"))
            .await
            .unwrap();
        assert_eq!(retry_pass.failed_issues, 0);
        assert_eq!(retry_pass.issues_reconciled, 1);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 1);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 42), 3);
        let remaining_after_retry = store
            .list_issue_participants(&TimeRangeQuery::default(), None)
            .await
            .unwrap();
        assert_eq!(remaining_after_retry, Vec::new());
    }

    #[tokio::test]
    async fn purges_participant_only_backlog_issue_on_sweep_and_active_reconciliation() {
        use fabrica_core::telemetry_api::{AgentIssueRole, IssueParticipantRecord};

        let store = Arc::new(InMemoryTelemetryStore::new());
        let client = Arc::new(MockGitHubTimelineClient::default());

        let backlog_snap_1 = GitHubIssueSnapshot {
            number: 1,
            state: "open".to_string(),
            state_reason: None,
            labels: vec!["fabrica:backlog".to_string()],
            created_at: dt("2026-12-01T00:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        };
        let backlog_snap_2 = GitHubIssueSnapshot {
            number: 2,
            state: "open".to_string(),
            state_reason: None,
            labels: vec!["fabrica:backlog".to_string()],
            created_at: dt("2026-12-01T00:00:00Z"),
            closed_at: None,
            updated_at: dt("2026-12-11T10:00:00Z"),
        };

        client.set_issue_snapshot("octo/demo", backlog_snap_1.clone(), "\"backlog-1-v1\"");
        client.set_issue_snapshot("octo/demo", backlog_snap_2.clone(), "\"backlog-2-v1\"");
        client.set_recent_issues("octo/demo", vec![backlog_snap_1], "\"sweep-p-only\"");

        // Seed only issue_participants (no issue_lifecycles rows) for #1 (via sweep) and #2 (via active).
        store
            .upsert_issue_participants(&[
                IssueParticipantRecord {
                    repo: "octo/demo".to_string(),
                    issue_number: 1,
                    issue_trace_id: compute_issue_trace_id("octo/demo", 1),
                    agent: "agent-a[bot]".to_string(),
                    role: AgentIssueRole::Author,
                    first_seen_at: dt("2026-12-11T09:30:00Z"),
                    last_seen_at: dt("2026-12-11T09:45:00Z"),
                },
                IssueParticipantRecord {
                    repo: "octo/demo".to_string(),
                    issue_number: 2,
                    issue_trace_id: compute_issue_trace_id("octo/demo", 2),
                    agent: "agent-a[bot]".to_string(),
                    role: AgentIssueRole::Author,
                    first_seen_at: dt("2026-12-11T09:30:00Z"),
                    last_seen_at: dt("2026-12-11T09:45:00Z"),
                },
            ])
            .await
            .unwrap();

        let reconciler = GitHubTimelineReconciler::new(
            Arc::clone(&store),
            Arc::clone(&client),
            ReconcilerConfig::for_repos(["octo/demo"]),
        );

        let sweep = reconciler
            .reconcile_sweep(
                "octo/demo",
                dt("2026-12-11T08:00:00Z"),
                dt("2026-12-11T10:01:00Z"),
            )
            .await
            .unwrap();
        assert_eq!(sweep.failed_issues, 0);

        let active = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:02:00Z"))
            .await
            .unwrap();
        assert_eq!(active.failed_issues, 0);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 0);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 2), 1);

        let remaining = store
            .list_issue_participants(&TimeRangeQuery::default(), None)
            .await
            .unwrap();
        assert_eq!(remaining, Vec::new());

        // Next active pass polls neither #1 nor #2.
        let active2 = reconciler
            .reconcile_active_issues("octo/demo", dt("2026-12-11T10:03:00Z"))
            .await
            .unwrap();
        assert_eq!(active2.failed_issues, 0);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 1), 0);
        assert_eq!(client.issue_snapshot_calls("octo/demo", 2), 1);
    }
}
