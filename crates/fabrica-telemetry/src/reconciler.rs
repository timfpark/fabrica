use crate::issues::for_each_issue_lifecycle;
use crate::stream::TelemetryEventHub;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use fabrica_core::config::LogLevel;
use fabrica_core::merge_ci::{
    CI_WINDOW, CiOutcome, CiReadFailure, MergeCi, MergeCiUpdate, MergeKey,
};
use fabrica_core::secret::SecretRedactor;
use fabrica_core::stage::{Stage, StageId};
use fabrica_core::telemetry::{CorrelationContext, LogRecord, compute_issue_trace_id, events};
use fabrica_core::telemetry_api::{
    ConditionalResponse, GitHubIssueSnapshot, GitHubPrSnapshot, GitHubSweepCheckpoint,
    GitHubTimelineBatch, GitHubTimelineClient, GitHubTimelineClientError, GitHubTimelineTarget,
    IssueLifecycleStatus, IssueLifecycleSummary, IssuesQuery, RepoSyncStatus,
    StoredGitHubTimelineEvent, StoredTelemetryEvent, TelemetryStore, TelemetryStoreError,
    TimeRangeQuery, TimelineDecompositionInput, TimelinePhaseBreakdown, UnitTopologyProjection,
    decompose_issue_timeline,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

mod backfill;
mod drain;
pub use drain::WebhookProcessingStatus;
mod projection;
pub use projection::WebhookProjection;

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
const MAX_LINKAGE_RETRIES_PER_PASS: usize = 10;
const MAX_LINKAGE_RETRIES_PER_ISSUE: u8 = 10;

/// Configuration for [`GitHubTimelineReconciler`].
#[derive(Debug, Clone)]
pub struct ReconcilerConfig {
    pub repos: Vec<String>,
    pub active_poll_interval: Duration,
    pub sweep_interval: Duration,
    pub sweep_lookback: Duration,
    /// Pending historical units per active tick across all repositories. Zero disables backfill.
    pub topology_backfill_limit: usize,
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
            topology_backfill_limit: 100,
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

    fn allowlist(&self) -> Vec<String> {
        self.repos
            .iter()
            .map(|r| r.trim())
            .filter(|r| !r.is_empty())
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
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
    PrSnapshot { repo: String, issue: u64, pr: u64 },
}

struct SweepCheckpoint {
    boundary: GitHubSweepCheckpoint,
    etag: Option<String>,
    failed: bool,
}

#[derive(Clone, Copy)]
enum IssueRead<'a> {
    Poll(Option<&'a GitHubIssueSnapshot>),
    Repair,
    Stored,
    Project(GitHubTimelineTarget, Option<&'a GitHubPrSnapshot>),
}

/// Read-only background GitHub timeline reconciler programmed against `fabrica-core`'s
/// [`TelemetryStore`] and [`GitHubTimelineClient`] port traits (ADR 0007 Section 5).
pub struct GitHubTimelineReconciler<S: TelemetryStore + ?Sized, C: GitHubTimelineClient + ?Sized> {
    store: Arc<S>,
    client: Arc<C>,
    config: ReconcilerConfig,
    redactor: SecretRedactor,
    diagnostic_sink: Box<dyn Fn(Value) + Send + Sync>,
    event_hub: Option<TelemetryEventHub>,
    receiver: Option<Arc<crate::GitHubWebhookReceiver>>,
    webhooks: drain::WebhookWorker,
    etags: RwLock<HashMap<EtagKey, String>>,
    linkage_retries: RwLock<HashMap<String, HashMap<u64, u8>>>,
    pending_pr_refreshes: RwLock<HashMap<String, BTreeSet<u64>>>,
    excluded_backlog_issues: RwLock<HashSet<(String, u64)>>,
    sweep_checkpoints: RwLock<BTreeMap<String, SweepCheckpoint>>,
}

impl<S: TelemetryStore + ?Sized, C: GitHubTimelineClient + ?Sized> GitHubTimelineReconciler<S, C> {
    pub fn new(store: Arc<S>, client: Arc<C>, config: ReconcilerConfig) -> Self {
        Self {
            store,
            client,
            config,
            redactor: SecretRedactor::new(),
            diagnostic_sink: Box::new(|record| eprintln!("{record}")),
            event_hub: None,
            receiver: None,
            webhooks: drain::WebhookWorker::default(),
            etags: RwLock::new(HashMap::new()),
            linkage_retries: RwLock::new(HashMap::new()),
            pending_pr_refreshes: RwLock::new(HashMap::new()),
            excluded_backlog_issues: RwLock::new(HashSet::new()),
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

    /// Include the receiver's private counters and sweep its repositories even
    /// before the first delivery or runner heartbeat.
    #[must_use]
    pub fn with_webhook_receiver(mut self, receiver: Arc<crate::GitHubWebhookReceiver>) -> Self {
        self.receiver = Some(receiver);
        self
    }

    pub fn config(&self) -> &ReconcilerConfig {
        &self.config
    }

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

    async fn read_timeline(
        &self,
        repo: &str,
        target: GitHubTimelineTarget,
        key: &EtagKey,
    ) -> Result<ConditionalResponse<GitHubTimelineBatch>, ReconcilerError> {
        let repairing = self
            .store
            .pending_timeline_repairs(repo)
            .await?
            .contains(&target);
        let cached = if repairing { None } else { self.get_etag(key) };
        let mut response = self
            .client
            .fetch_timeline(repo, target, cached.as_deref())
            .await?;
        if let ConditionalResponse::Modified { value, etag } = &mut response {
            if value
                .coverage
                .as_ref()
                .is_some_and(|c| c.repo != repo || c.target != target)
            {
                return Err(GitHubTimelineClientError::Request(
                    "timeline coverage target mismatch".into(),
                )
                .into());
            }
            // A fallback key built from time and label cannot distinguish cycles
            // and would survive alongside the eventual native transition.
            value.events.retain(|event| {
                !(event.is_transition() && event.github_event_id.starts_with("synthetic:"))
            });
            if repairing || value.incomplete_linkage {
                *etag = None;
            }
        }
        Ok(response)
    }

    fn log_reconcile_error(
        &self,
        operation: &str,
        repo: &str,
        issue_number: Option<u64>,
        err: &ReconcilerError,
    ) {
        // Adapter errors can contain arbitrary response text, even after token redaction.
        let reason = match err {
            ReconcilerError::Store(_) => "store",
            ReconcilerError::GitHub(GitHubTimelineClientError::RateLimited(_)) => "rate_limit",
            ReconcilerError::GitHub(GitHubTimelineClientError::Auth(_)) => "auth",
            ReconcilerError::GitHub(GitHubTimelineClientError::Request(_)) => "request",
        };
        (self.diagnostic_sink)(json!({
            "event":"telemetry.reconciliation_failed", "level":"warn", "operation":operation,
            "repo":self.redactor.redact(repo), "issue":issue_number, "reason":reason,
        }));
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
        if excluded {
            self.set_incomplete_linkage(repo, issue_number, false);
        }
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

    fn set_incomplete_linkage(&self, repo: &str, issue_number: u64, incomplete: bool) {
        let mut retries = self
            .linkage_retries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if incomplete {
            retries
                .entry(repo.to_owned())
                .or_default()
                .entry(issue_number)
                .or_insert(MAX_LINKAGE_RETRIES_PER_ISSUE);
        } else if let Some(pending) = retries.get_mut(repo) {
            pending.remove(&issue_number);
        }
    }

    fn count_linkage_retry(&self, repo: &str, issue_number: u64) {
        let mut retries = self
            .linkage_retries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pending) = retries.get_mut(repo)
            && let Some(remaining) = pending.get_mut(&issue_number)
        {
            *remaining -= 1;
            if *remaining == 0 {
                pending.remove(&issue_number);
                (self.diagnostic_sink)(json!({
                    "event":"telemetry.linkage_retries_exhausted", "level":"warn",
                    "repo":self.redactor.redact(repo), "issue":issue_number,
                }));
            }
        }
    }

    /// Reconciles all active, escalated, and `awaiting_human_merge` issues for `repo`
    /// plus original escalation threads and bounded terminal PR linkage retries.
    pub async fn reconcile_active_issues(
        &self,
        repo: &str,
        now: DateTime<Utc>,
    ) -> Result<ReconcilePassSummary, ReconcilerError> {
        let _guard = self.webhooks.lock_repo(repo).await;
        self.active_pass(repo, now).await
    }

    async fn active_pass(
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
        let pending = self
            .linkage_retries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(repo)
            .cloned()
            .unwrap_or_default();
        let mut terminal_retries = BTreeSet::new();
        let mut terminal_links = BTreeMap::new();
        for_each_issue_lifecycle(self.store.as_ref(), &query, LIST_PAGE_SIZE, |lc| {
            excluded_participant_issues.remove(&lc.issue_number);
            if is_terminal(&lc) {
                if let Some(pr) = lc.pr_number.filter(|pr| target_prs.contains(pr)) {
                    terminal_links.insert(lc.issue_number, pr);
                }
                if terminal_retries.len() >= MAX_LINKAGE_RETRIES_PER_PASS
                    || !pending.contains_key(&lc.issue_number)
                {
                    target_issues.remove(&lc.issue_number);
                    return;
                }
                terminal_retries.insert(lc.issue_number);
            }
            target_issues.insert(lc.issue_number, Some(lc));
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
        self.reconcile_escalation_prs(repo, target_prs, &terminal_links, &mut summary)
            .await?;
        // A PR write can commit before a pass aborts or a lifecycle write fails.
        // Keep those PRs pending even if the next poll gets a 304 or skips a merge.
        let mut refreshed = self
            .pending_pr_refreshes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(repo)
            .cloned()
            .unwrap_or_default();
        let keys: Vec<_> = terminal_links
            .iter()
            .filter(|(issue, pr)| refreshed.contains(pr) && !target_issues.contains_key(issue))
            .map(|(&issue, _)| (repo.to_owned(), issue))
            .collect();
        if !keys.is_empty() {
            for ((_, issue), lc) in self.store.get_issue_lifecycles_batch(&keys).await? {
                if is_terminal(&lc) && lc.pr_number.as_ref() == terminal_links.get(&issue) {
                    target_issues.insert(issue, Some(lc));
                }
            }
        }
        for (issue_number, existing) in target_issues {
            let read = if terminal_links.contains_key(&issue_number)
                && !terminal_retries.contains(&issue_number)
            {
                IssueRead::Stored
            } else {
                IssueRead::Poll(None)
            };
            match self
                .reconcile_issue_with_existing(repo, issue_number, read, existing.as_ref(), now)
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
                    if let Some(pr) = terminal_links.get(&issue_number) {
                        refreshed.remove(pr);
                    }
                    summary.failed_issues += 1;
                    self.log_reconcile_error("active_issue", repo, Some(issue_number), &err);
                }
            }
            if terminal_retries.contains(&issue_number) {
                self.count_linkage_retry(repo, issue_number);
            }
        }

        if let Some(pending) = self
            .pending_pr_refreshes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(repo)
        {
            pending.retain(|pr| !refreshed.contains(pr));
        }
        Ok(summary)
    }

    async fn reconcile_escalation_prs(
        &self,
        repo: &str,
        mut target_prs: BTreeSet<u64>,
        terminal_links: &BTreeMap<u64, u64>,
        summary: &mut ReconcilePassSummary,
    ) -> Result<(), ReconcilerError> {
        // A closed PR can reopen. Only a recorded PR timeline merge is terminal.
        let numbers: Vec<_> = target_prs.iter().copied().collect();
        let mut previous: HashMap<_, _> = terminal_links
            .values()
            .map(|&pr| (pr, HashMap::new()))
            .collect();
        for event in self.store.list_github_work_events(repo, &numbers).await? {
            if event.entity_type != "pr" {
                continue;
            }
            if event.event_type == "merged" && !event.github_event_id.starts_with("snapshot:") {
                target_prs.remove(&event.entity_number);
            } else if let Some(facts) = previous.get_mut(&event.entity_number)
                && let Some(fact) = pr_lifecycle_fact(&event)
            {
                facts.insert(event.github_event_id, fact);
            }
        }
        for pr in target_prs {
            match self
                .reconcile_escalation_pr(repo, pr, previous.get(&pr))
                .await
            {
                Ok((count, _)) => summary.inserted_github_events += count,
                Err(err) if is_pass_abort_error(&err) => return Err(err),
                Err(err) => {
                    summary.failed_issues += 1;
                    self.log_reconcile_error("escalation_pr", repo, Some(pr), &err);
                }
            }
        }

        Ok(())
    }

    async fn reconcile_escalation_pr(
        &self,
        repo: &str,
        pr: u64,
        previous: Option<&HashMap<String, PrLifecycleFact>>,
    ) -> Result<(usize, bool), ReconcilerError> {
        let key = EtagKey::PrTimeline(repo.to_owned(), pr);
        let ConditionalResponse::Modified { mut value, etag } = self
            .read_timeline(repo, GitHubTimelineTarget::Pr(pr), &key)
            .await?
        else {
            return Ok((0, false));
        };
        let complete = value.coverage.is_some() && !value.incomplete_linkage;
        value.events.retain(|event| {
            event.is_transition() || matches!(event.event_type.as_str(), "merged" | "reviewed")
        });
        let mut inserted = 0;
        if !value.events.is_empty() || value.coverage.is_some() {
            let mut changes = crate::fleet::FleetChanges::default();
            if self.event_hub.is_some() {
                changes.watch(self.store.as_ref(), repo).await?;
            }
            // Coverage can remove a blocker even when no native rows changed.
            let refresh = previous.is_some_and(|facts| {
                if value.coverage.as_ref().is_some_and(|coverage| {
                    facts.iter().any(|(id, fact)| {
                        id.starts_with(fabrica_core::webhook::PROVISIONAL_TIMELINE_PREFIX)
                            && matches!(fact, PrLifecycleFact::Blocker(at, ..) if *at < coverage.before)
                    })
                }) {
                    return true;
                }
                let mut seen = HashSet::new();
                value.events.iter().rev().any(|event| {
                    event.entity_type == "pr"
                        && event.entity_number == pr
                        && seen.insert(&event.github_event_id)
                        && facts.get(&event.github_event_id).copied() != pr_lifecycle_fact(event)
                })
            });
            inserted = self.store.apply_github_timeline(value).await?;
            if refresh {
                self.pending_pr_refreshes
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .entry(repo.to_owned())
                    .or_default()
                    .insert(pr);
            }
            if let Some(hub) = &self.event_hub {
                changes.publish(self.store.as_ref(), hub).await;
            }
        }
        self.set_etag(key, etag);
        Ok((inserted, complete))
    }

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

    async fn sweep_pass(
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

    /// Reconciles a single `(repo, issue_number)` against GitHub's timeline and issue/PR
    /// snapshots, deduplicates milestones into `github_timeline_events`, emits synthetic
    /// `pr.merged_reconciled` / `issue.completed_reconciled` events when a human merges a
    /// `pr.handoff_human_merge` PR, and atomically replaces the issue lifecycle and topology.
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
        let _guard = self.webhooks.lock_repo(repo).await;
        let existing = self.store.get_issue_lifecycle(repo, issue_number).await?;
        self.reconcile_issue_with_existing(
            repo,
            issue_number,
            IssueRead::Poll(prefetched_snapshot),
            existing.as_ref(),
            now,
        )
        .await
    }

    async fn reconcile_issue_with_existing(
        &self,
        repo: &str,
        issue_number: u64,
        read: IssueRead<'_>,
        existing: Option<&IssueLifecycleSummary>,
        now: DateTime<Utc>,
    ) -> Result<Option<ReconcileIssueOutcome>, ReconcilerError> {
        let mut changes = crate::fleet::FleetChanges::default();
        // A subscriber may connect while the GitHub requests are in flight.
        if self.event_hub.is_some() {
            changes.watch(self.store.as_ref(), repo).await?;
        }
        let result = self
            .reconcile_and_store(repo, issue_number, read, existing, now, &mut changes)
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
        read: IssueRead<'_>,
        existing: Option<&IssueLifecycleSummary>,
        now: DateTime<Utc>,
        changes: &mut crate::fleet::FleetChanges,
    ) -> Result<Option<ReconcileIssueOutcome>, ReconcilerError> {
        let mut batch = GitHubTimelineBatch::default();
        let mut pending_etags: Vec<(EtagKey, Option<String>)> = Vec::new();

        // 1. Authoritative issue snapshot
        let fetched_snapshot = match read {
            IssueRead::Stored | IssueRead::Project(..) => None,
            IssueRead::Poll(Some(snap)) => Some(snap.clone()),
            IssueRead::Poll(None) | IssueRead::Repair => {
                let key = EtagKey::IssueSnapshot(repo.to_string(), issue_number);
                let etag = self.get_etag(&key);
                match self
                    .client
                    .fetch_issue_snapshot(repo, issue_number, etag.as_deref())
                    .await?
                {
                    ConditionalResponse::NotModified if matches!(read, IssueRead::Repair) => {
                        return Err(drain::incomplete_refresh());
                    }
                    ConditionalResponse::NotModified => None,
                    ConditionalResponse::Modified { value, etag } => {
                        pending_etags.push((key, etag));
                        Some(value)
                    }
                }
            }
        };

        let backlog = fetched_snapshot.as_ref().map_or_else(
            || self.is_excluded_backlog_issue(repo, issue_number),
            |snap| self.is_backlog_issue_snapshot(snap),
        );
        if backlog {
            self.store
                .delete_issue_lifecycle(repo, issue_number)
                .await?;
            self.mark_backlog_issue_excluded(repo, issue_number, true);
            // A transition may have been projected before the Backlog label was known.
            if !matches!(read, IssueRead::Repair)
                || !self
                    .store
                    .pending_timeline_repairs(repo)
                    .await?
                    .contains(&GitHubTimelineTarget::Issue(issue_number))
            {
                for (key, etag) in pending_etags {
                    self.set_etag(key, etag);
                }
                return Ok(None);
            }
        } else if let Some(snap) = fetched_snapshot.as_ref() {
            self.mark_backlog_issue_excluded(repo, issue_number, false);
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
        let mut incomplete_linkage = None;
        if matches!(read, IssueRead::Poll(_) | IssueRead::Repair)
            && let ConditionalResponse::Modified { value, etag } = self
                .read_timeline(repo, GitHubTimelineTarget::Issue(issue_number), &tl_key)
                .await?
        {
            incomplete_linkage = Some(value.incomplete_linkage);
            pending_etags.push((tl_key, etag));
            batch.events.extend(value.events);
            batch.coverage = value.coverage;
            batch.legacy_links = value.legacy_links;
            batch.incomplete_linkage = value.incomplete_linkage;
        }

        let coverage = batch.coverage.as_ref().map(|c| c.before);
        if matches!(read, IssueRead::Repair) && (coverage.is_none() || batch.incomplete_linkage) {
            return Err(drain::incomplete_refresh());
        }
        let mut inserted_github_events = if batch.events.is_empty() && batch.coverage.is_none() {
            0
        } else {
            self.store.apply_github_timeline(batch).await?
        };
        if backlog {
            return Ok(None);
        }

        // 3. Load runner events + stored GitHub timeline events to determine linked PR
        let issue_trace_id = existing.map_or_else(
            || compute_issue_trace_id(repo, issue_number),
            |lc| lc.issue_trace_id.clone(),
        );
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

        runner_events.sort_by(runner_replay_order);
        let (pr_number, ambiguous_link) = resolve_pr_link(&runner_events, &github_events);
        if let IssueRead::Project(target, _) = read {
            if ambiguous_link
                || matches!(target, GitHubTimelineTarget::Pr(pr) if pr_number != Some(pr))
            {
                return Ok(None);
            }
            let backlog = self.config.backlog_label.trim().to_ascii_lowercase();
            if !backlog.is_empty() && compute_active_labels(None, &github_events).contains(&backlog)
            {
                self.store
                    .delete_issue_lifecycle(repo, issue_number)
                    .await?;
                self.mark_backlog_issue_excluded(repo, issue_number, true);
                return Ok(None);
            }
        }
        if matches!(read, IssueRead::Stored) && existing.and_then(|lc| lc.pr_number) != pr_number {
            return Ok(None);
        }

        // 4. Fetch linked PR snapshot for authoritative merged_at / merged_by / merge_commit_sha
        let mut pr_snapshot = match read {
            IssueRead::Project(_, snapshot) => snapshot.cloned(),
            _ => None,
        };
        if matches!(read, IssueRead::Poll(_) | IssueRead::Repair)
            && let Some(pr_num) = pr_number
        {
            // A 304 reuses this issue's lifecycle, not another issue's view of the PR.
            let pr_key = EtagKey::PrSnapshot {
                repo: repo.to_string(),
                issue: issue_number,
                pr: pr_num,
            };
            let pr_etag = existing
                .filter(|_| !matches!(read, IssueRead::Repair))
                .filter(|lc| lc.pr_number == Some(pr_num) && lc.pr_opened_at.is_some())
                .and_then(|_| self.get_etag(&pr_key));
            if let ConditionalResponse::Modified { value, etag } = self
                .client
                .fetch_pr_snapshot(repo, pr_num, pr_etag.as_deref())
                .await?
            {
                pending_etags.push((pr_key, etag));
                pr_snapshot = Some(value);
            } else if matches!(read, IssueRead::Repair) {
                return Err(drain::incomplete_refresh());
            }
        }

        // The timeline join still uses the previous lifecycle's PR until step 7.
        let mut merge = pr_snapshot.as_ref().and_then(|pr| {
            Some(merge_snapshot(
                repo,
                pr.number,
                pr.merged_at?,
                pr.merged_by.clone(),
                pr.merge_commit_sha.clone(),
            ))
        });
        if existing.and_then(|lc| lc.pr_number) != pr_number
            || matches!(read, IssueRead::Project(..))
        {
            github_events.retain(|ev| ev.entity_type != "pr");
            if let Some(pr_num) = pr_number {
                let id = format!("snapshot:pr:{pr_num}:merged");
                let has_snapshot = github_events.iter().any(|ev| ev.github_event_id == id);
                for event in self.store.list_github_work_events(repo, &[pr_num]).await? {
                    if event.entity_type != "pr" || event.entity_number != pr_num {
                        continue;
                    }
                    if event.github_event_id == id {
                        if !ambiguous_link && !has_snapshot && pr_snapshot.is_none() {
                            merge = Some(event);
                        }
                    } else {
                        github_events.push(event);
                    }
                }
            }
        }
        if let Some(mut event) = merge {
            event.entity_type = "issue".into();
            event.entity_number = issue_number;
            inserted_github_events += self
                .store
                .upsert_github_timeline_events(std::slice::from_ref(&event))
                .await?;
            github_events
                .retain(|e| e.entity_type != "issue" || e.github_event_id != event.github_event_id);
            github_events.push(event);
        }

        // 5. Derive the lifecycle and topology from the same timeline decomposition.
        // A repaired label or closure must not survive through a cached summary.
        let mut previous = existing.cloned();
        if let (Some(before), Some(lc)) = (coverage, previous.as_mut()) {
            lc.triage_completed_at = lc.triage_completed_at.filter(|at| *at >= before);
            lc.closed_at = lc.closed_at.filter(|at| *at >= before);
        }
        let materialize = |records: &[LogRecord]| {
            materialize_issue_projection(
                repo,
                issue_number,
                &issue_trace_id,
                records,
                &github_events,
                fetched_snapshot.as_ref(),
                pr_snapshot.as_ref(),
                previous.as_ref(),
                now,
            )
        };
        let (mut lifecycle, mut topology) = materialize(&runner_events);

        // 6. Emit synthetic reconciled milestones for Stage 6 human-merge close-out
        let synthetic = build_human_merge_reconciled_events(
            &self.config.reconciler_agent,
            &lifecycle,
            &runner_events,
            &github_events,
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
            for ev in synthetic {
                if outcome.accepted_event_ids.contains(&ev.event_id) {
                    emitted_reconciled_events.push(ev.event.clone());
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
                    runner_events.push(ev);
                }
            }
            // Include newly persisted merge milestones just as a subsequent replay would.
            if !emitted_reconciled_events.is_empty() {
                (lifecycle, topology) = materialize(&runner_events);
            }
        }

        // 7. Even unchanged totals can hide revised visits or an empty projection.
        // Commit both before publishing the lifecycle or advancing validators.
        self.store
            .replace_unit_topology_projection(&topology, Some(&lifecycle))
            .await?;
        if matches!(read, IssueRead::Stored) && existing == Some(&lifecycle) {
            return Ok(None);
        }
        if let Some(incomplete) = incomplete_linkage {
            self.set_incomplete_linkage(repo, issue_number, incomplete);
        }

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
        }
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
        let repos: Vec<_> = self
            .config
            .repos
            .iter()
            .map(|r| r.trim().to_owned())
            .filter(|r| !r.is_empty())
            .collect();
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
                Some(age) if age >= ChronoDuration::days(30) => None,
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

    async fn poll_repositories(&self, active: bool, sweep: bool, now: DateTime<Utc>) {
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

    fn initial_sweep_since(&self, now: DateTime<Utc>) -> DateTime<Utc> {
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

fn is_pass_abort_error(err: &ReconcilerError) -> bool {
    matches!(
        err,
        ReconcilerError::GitHub(
            GitHubTimelineClientError::RateLimited(_) | GitHubTimelineClientError::Auth(_)
        )
    )
}

fn is_terminal(lc: &IssueLifecycleSummary) -> bool {
    lc.status == IssueLifecycleStatus::Closed
        || (lc.status == IssueLifecycleStatus::Merged && lc.closed_at.is_some())
}

fn merge_snapshot(
    repo: &str,
    pr: u64,
    occurred_at: DateTime<Utc>,
    actor: Option<String>,
    merge_commit_sha: Option<String>,
) -> StoredGitHubTimelineEvent {
    StoredGitHubTimelineEvent {
        repo: repo.into(),
        entity_type: "pr".into(),
        entity_number: pr,
        github_event_id: format!("snapshot:pr:{pr}:merged"),
        event_type: "merged".into(),
        actor,
        label_name: None,
        pr_number: Some(pr),
        merge_commit_sha,
        state_reason: None,
        occurred_at,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrLifecycleFact {
    Blocker(DateTime<Utc>, &'static str, bool),
    Merge(DateTime<Utc>),
}

fn pr_lifecycle_fact(event: &StoredGitHubTimelineEvent) -> Option<PrLifecycleFact> {
    match event.event_type.as_str() {
        "labeled" | "unlabeled" => Some(PrLifecycleFact::Blocker(
            event.occurred_at,
            fabrica_core::escalations::blocker(event.label_name.as_deref()?)?,
            event.event_type == "labeled",
        )),
        "merged" => Some(PrLifecycleFact::Merge(event.occurred_at)),
        _ => None,
    }
}

fn is_authoritative_pr_link_event(ev: &StoredGitHubTimelineEvent) -> bool {
    ev.entity_type == "issue"
        && ev
            .pr_number
            .is_some_and(|pr| pr > 0 && pr != ev.entity_number)
        && ev.event_type.eq_ignore_ascii_case("connected")
}

pub(crate) fn runner_replay_order(a: &LogRecord, b: &LogRecord) -> std::cmp::Ordering {
    a.ts.cmp(&b.ts).then_with(|| a.event_id.cmp(&b.event_id))
}

// Keep polling's stable tie-break for partial histories, but don't project a
// delivery onto a guessed link when the latest correlations disagree.
fn resolve_pr_link(
    runner_events: &[LogRecord],
    github_events: &[StoredGitHubTimelineEvent],
) -> (Option<u64>, bool) {
    let mut runner = runner_events
        .iter()
        .rev()
        .filter(|e| {
            !matches!(
                e.event.as_str(),
                events::PR_MERGED_RECONCILED | events::ISSUE_COMPLETED_RECONCILED
            )
        })
        .filter_map(|ev| Some((ev.ts, ev.pr_number.filter(|n| *n > 0)?)));
    if let Some((at, pr)) = runner.next() {
        let ambiguous = runner.take_while(|(ts, _)| *ts == at).any(|(_, n)| n != pr);
        return (Some(pr), ambiguous);
    }
    let mut github = github_events
        .iter()
        .rev()
        .filter(|ev| is_authoritative_pr_link_event(ev))
        .filter_map(|ev| Some((ev.occurred_at, ev.pr_number?)));
    let Some((at, pr)) = github.next() else {
        return (None, false);
    };
    let ambiguous = github.take_while(|(ts, _)| *ts == at).any(|(_, n)| n != pr);
    (Some(pr), ambiguous)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn materialize_issue_projection(
    repo: &str,
    issue_number: u64,
    issue_trace_id: &str,
    runner_events: &[LogRecord],
    github_events: &[StoredGitHubTimelineEvent],
    issue_snapshot: Option<&GitHubIssueSnapshot>,
    pr_snapshot: Option<&GitHubPrSnapshot>,
    existing: Option<&IssueLifecycleSummary>,
    now: DateTime<Utc>,
) -> (IssueLifecycleSummary, UnitTopologyProjection) {
    let mut sorted_runner = runner_events.to_vec();
    sorted_runner.sort_by(runner_replay_order);

    let mut sorted_github = github_events.to_vec();
    sorted_github.sort_by(StoredGitHubTimelineEvent::cmp_replay_order);

    let (pr_number, _) = resolve_pr_link(&sorted_runner, &sorted_github);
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
        .find(|e| {
            e.event == events::PR_OPENED && (e.pr_number.is_none() || e.pr_number == pr_number)
        })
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
        .find(|e| {
            e.event == events::PR_HANDOFF_HUMAN_MERGE
                && (e.pr_number.is_none() || e.pr_number == pr_number)
        })
        .map(|e| e.ts)
        .or_else(|| {
            existing
                .filter(|lc| lc.pr_number == pr_number)
                .and_then(|lc| lc.handoff_at)
        });

    let matching_github_merged = sorted_github
        .iter()
        .filter(|ev| {
            ev.event_type.eq_ignore_ascii_case("merged")
                && pr_number.is_some()
                && ev.pr_number == pr_number
        })
        .max_by_key(|ev| (ev.entity_type == "issue", ev.occurred_at));

    let runner_merge = sorted_runner.iter().rev().find(|e| {
        matches!(
            e.event.as_str(),
            events::PR_MERGED | events::PR_MERGED_RECONCILED
        ) && (e.pr_number.is_none() || e.pr_number == pr_number)
    });

    let merged_at = pr_snapshot
        .and_then(|pr| pr.merged_at)
        .or_else(|| matching_github_merged.map(|ev| ev.occurred_at))
        .or_else(|| runner_merge.map(|e| e.ts))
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
            runner_merge.and_then(|e| {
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
    let mut breakdown = decompose_issue_timeline(&TimelineDecompositionInput {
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

    let lifecycle = IssueLifecycleSummary {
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
        loop_breakdown: std::mem::take(&mut breakdown.loop_breakdown),
        review_rounds,
        escalation_count,
        total_ai_credits,
        total_input_tokens,
        total_output_tokens,
        updated_at,
    };
    let topology = issue_topology(&lifecycle, breakdown);
    (lifecycle, topology)
}

fn issue_topology(
    lifecycle: &IssueLifecycleSummary,
    breakdown: TimelinePhaseBreakdown,
) -> UnitTopologyProjection {
    UnitTopologyProjection {
        repo: lifecycle.repo.clone(),
        workflow: lifecycle.workflow.clone(),
        unit_key: lifecycle.issue_trace_id.clone(),
        issue_number: Some(lifecycle.issue_number),
        has_runner_telemetry: lifecycle.has_runner_telemetry,
        stage_executions: breakdown.stage_executions,
        transitions: breakdown.transitions,
        loop_cycles: breakdown.loop_cycles,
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

    let mut states = sorted_github.iter().rev().filter(|e| {
        e.entity_type == "issue"
            && (e.event_type.eq_ignore_ascii_case("closed")
                || e.event_type.eq_ignore_ascii_case("reopened"))
    });
    if let Some(last) = states.next() {
        if last.event_type.eq_ignore_ascii_case("reopened")
            || states
                .take_while(|e| e.occurred_at == last.occurred_at)
                .any(|e| {
                    e.event_type.eq_ignore_ascii_case("reopened")
                        && (last.is_provisional() || e.is_provisional())
                })
        {
            return None;
        }
        return Some(last.occurred_at);
    }

    sorted_runner
        .iter()
        .rev()
        .find(|e| e.event == events::ISSUE_COMPLETED)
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

pub(crate) fn update_reconciled_fields(
    record: &mut LogRecord,
    lifecycle: &IssueLifecycleSummary,
    github_events: &[StoredGitHubTimelineEvent],
) {
    let fields = &mut record.fields;
    match record.event.as_str() {
        events::PR_MERGED_RECONCILED => {
            if let Some(at) = lifecycle.handoff_at {
                fields.insert("handoff_at".into(), json!(at.to_rfc3339()));
            }
        }
        events::ISSUE_COMPLETED_RECONCILED => {
            if let Some(reason) = github_events.iter().find_map(|e| {
                (e.entity_type == "issue" && e.event_type == "closed" && e.occurred_at == record.ts)
                    .then_some(e.state_reason.as_ref())
                    .flatten()
            }) {
                fields.insert("state_reason".into(), json!(reason));
            }
        }
        _ => return,
    }
    if let Some(by) = &lifecycle.merged_by {
        fields.insert("merged_by".into(), json!(by));
    }
    if let Some(lt) = lifecycle.lead_time_ms {
        fields.insert("lead_time_ms".into(), json!(lt));
    }
    if let Some(ct) = lifecycle.cycle_time_ms {
        fields.insert("cycle_time_ms".into(), json!(ct));
    }
    fields.insert("human_wait_ms".into(), json!(lifecycle.human_wait_ms));
}

fn build_human_merge_reconciled_events(
    reconciler_agent: &str,
    lifecycle: &IssueLifecycleSummary,
    runner_events: &[LogRecord],
    github_events: &[StoredGitHubTimelineEvent],
) -> Vec<LogRecord> {
    let (Some(handoff), Some(merged_at), Some(pr_num)) = (
        lifecycle.handoff_at,
        lifecycle.merged_at,
        lifecycle.pr_number,
    ) else {
        return Vec::new();
    };
    if merged_at < handoff {
        return Vec::new();
    }
    let merge_commit_sha = github_events
        .iter()
        .find(|event| {
            event.entity_type == "issue"
                && event.pr_number == Some(pr_num)
                && event.event_type == "merged"
                && event.occurred_at == merged_at
        })
        .and_then(|event| event.merge_commit_sha.clone());

    let mut out = Vec::new();
    let has_pr_merged = runner_events.iter().any(|e| {
        (e.pr_number.is_none() || e.pr_number == Some(pr_num))
            && matches!(
                e.event.as_str(),
                events::PR_MERGED | events::PR_MERGED_RECONCILED
            )
    });

    let corr = CorrelationContext {
        agent: reconciler_agent.to_string(),
        repo: lifecycle.repo.clone(),
        run_id: "reconciler".to_string(),
        workflow: Some(lifecycle.workflow.clone()),
        stage: None,
        issue_number: Some(lifecycle.issue_number),
        issue_trace_id: Some(lifecycle.issue_trace_id.clone()),
        pr_number: lifecycle.pr_number,
        base_sha: None,
        head_sha: None,
        merge_commit_sha,
        copilot_session_id: None,
    };
    if !has_pr_merged {
        let mut fields = Map::new();
        fields.insert("reconciled".to_string(), json!(true));
        fields.insert("merged_at".to_string(), json!(merged_at.to_rfc3339()));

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

    if let Some(closed_at) = lifecycle.closed_at
        && github_events.iter().any(|e| {
            e.entity_type == "issue" && e.event_type == "closed" && e.occurred_at == closed_at
        })
    {
        let has_issue_completed = runner_events.iter().any(|e| {
            matches!(
                e.event.as_str(),
                events::ISSUE_COMPLETED | events::ISSUE_COMPLETED_RECONCILED
            )
        });
        if !has_issue_completed {
            let mut fields = Map::new();
            fields.insert("reconciled".to_string(), json!(true));
            fields.insert("closed_at".to_string(), json!(closed_at.to_rfc3339()));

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

    for record in &mut out {
        update_reconciled_fields(record, lifecycle, github_events);
    }
    out
}

#[cfg(test)]
mod tests;
