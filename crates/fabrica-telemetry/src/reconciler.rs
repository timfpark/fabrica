use crate::stream::TelemetryEventHub;
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry_api::{
    ConditionalResponse, GitHubIssueSnapshot, GitHubPrSnapshot, GitHubSweepCheckpoint,
    GitHubTimelineBatch, GitHubTimelineClient, GitHubTimelineClientError, GitHubTimelineTarget,
    IssueLifecycleSummary, TelemetryStore, TelemetryStoreError,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;

mod active;
mod backfill;
mod drain;
mod issue;
mod lifecycle;
mod milestones;
mod polling;
mod projection;
mod sweep;

pub use drain::WebhookProcessingStatus;
pub(crate) use lifecycle::{IssueEvidence, materialize_issue_projection, runner_replay_order};
use milestones::merge_snapshot;
pub(crate) use milestones::update_reconciled_fields;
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
}

fn is_pass_abort_error(err: &ReconcilerError) -> bool {
    matches!(
        err,
        ReconcilerError::GitHub(
            GitHubTimelineClientError::RateLimited(_) | GitHubTimelineClientError::Auth(_)
        )
    )
}

#[cfg(test)]
mod tests;
