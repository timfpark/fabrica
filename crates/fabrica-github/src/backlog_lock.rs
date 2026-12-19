use crate::gh::{CreateGitRefResult, GhClient, GhError, GhExecutor};
use chrono::{DateTime, Utc};
use fabrica_core::backlog_lock::{
    BACKLOG_LOCK_REF, FencingCheckResult, LockCommitMetadata, LockPurpose, clamp_ttl_seconds,
    compute_equal_jitter_backoff_ms, compute_stale_delete_jitter_ms, evaluate_lock_expiry,
    evaluate_pre_write_fencing,
};
use fabrica_core::config::{LocksConfig, LogLevel};
use fabrica_core::telemetry::{
    CorrelationContext, LogRecord, METRIC_LOCK_HOLD_MS, METRIC_LOCK_WAIT_MS, MetricRecord,
    MetricsSinkPort, TelemetrySink, WorkflowId, events,
};
use serde_json::{Map, json};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub mod manual;
mod watermark;
pub use watermark::GitRefWorkflowWatermarkStore;

const MAX_STALE_OR_RACE_RETRIES: u32 = 3;

/// Pluggable runtime hooks for sleep, jitter, clock fallback, and UUID generation,
/// enabling deterministic unit tests without wall-clock delays.
pub trait LockRuntime: Send + Sync {
    fn sleep(&self, duration: Duration) -> impl std::future::Future<Output = ()> + Send;
    fn next_jitter(&self) -> f64;
    fn now_utc(&self) -> DateTime<Utc>;
    fn new_lock_id(&self) -> String;
}

/// Production runtime using `tokio::time::sleep`, `rand`, `Utc::now`, and UUID v4.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemLockRuntime;

impl LockRuntime for SystemLockRuntime {
    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }

    fn next_jitter(&self) -> f64 {
        rand::random::<f64>()
    }

    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn new_lock_id(&self) -> String {
        Uuid::new_v4().to_string()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("invalid workflow lock name, purpose or TTL")]
    InvalidWorkflowLock,

    #[error("GitHub response missing a valid Date header; cannot determine lease TTL")]
    MissingServerDate,

    #[error("GitHub API error during lock operation: {0}")]
    Gh(#[from] GhError),

    #[error(
        "lock acquisition exhausted after {attempts} attempt(s) ({total_wait_ms}ms wait) for action '{action}'"
    )]
    AcquireExhausted {
        attempts: u32,
        total_wait_ms: u64,
        action: LockPurpose,
    },

    #[error("lock ownership lost (expected {expected_sha}, observed {observed_sha:?})")]
    OwnershipLost {
        expected_sha: String,
        observed_sha: Option<String>,
    },

    #[error(
        "insufficient remaining lock TTL before write ({remaining_ttl_seconds}s remaining, need >= {required_seconds}s)"
    )]
    InsufficientTtl {
        remaining_ttl_seconds: i64,
        required_seconds: u64,
    },
}

/// Active lease handle for the Backlog or a named workflow.
///
/// Always release via [`BacklogLockClient::release`] (or execute within
/// [`BacklogLockClient::with_lock`] / `BacklogCoordinator`, which guarantees SHA-checked release
/// on every exit path).
#[derive(Debug)]
pub struct BacklogLockLease {
    pub lock_ref: String,
    pub lock_id: String,
    pub lock_sha: String,
    pub holder: String,
    pub run_id: String,
    pub purpose: LockPurpose,
    pub issue_number: Option<u64>,
    pub committer_date: DateTime<Utc>,
    pub ttl_seconds: u64,
    pub attempt: u32,
    pub wait_ms: u64,
    acquired_utc: DateTime<Utc>,
    acquired_at: Instant,
    lost: bool,
    released: bool,
}

impl BacklogLockLease {
    pub fn hold_ms(&self) -> u64 {
        u64::try_from(self.acquired_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub const fn is_released(&self) -> bool {
        self.released
    }
}

/// Outcome of a safe SHA-checked lock release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockReleaseReport {
    pub verified: bool,
    pub hold_ms: u64,
    pub observed_sha: Option<String>,
}

/// ADR 0004 Git-ref lease client. Defaults to the Backlog unless scoped with `for_workflow`.
pub struct BacklogLockClient<'a, E: GhExecutor, R: LockRuntime = SystemLockRuntime> {
    gh: &'a GhClient<E>,
    repo: String,
    default_branch: Option<String>,
    locks: LocksConfig,
    lock_ref: String,
    ttl_seconds: u64,
    holder: String,
    run_id: String,
    telemetry: &'a dyn TelemetrySink,
    metrics: &'a dyn MetricsSinkPort,
    corr: CorrelationContext,
    runtime: R,
    manual: bool,
    cached_tree_sha: Mutex<Option<String>>,
}

impl<'a, E: GhExecutor> BacklogLockClient<'a, E, SystemLockRuntime> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gh: &'a GhClient<E>,
        repo: impl Into<String>,
        default_branch: Option<String>,
        locks: LocksConfig,
        holder: impl Into<String>,
        run_id: impl Into<String>,
        telemetry: &'a dyn TelemetrySink,
        metrics: &'a dyn MetricsSinkPort,
        corr: CorrelationContext,
    ) -> Self {
        Self::with_runtime(
            gh,
            repo,
            default_branch,
            locks,
            holder,
            run_id,
            telemetry,
            metrics,
            corr,
            SystemLockRuntime,
        )
    }
}

impl<'a, E: GhExecutor, R: LockRuntime> BacklogLockClient<'a, E, R> {
    #[allow(clippy::too_many_arguments)]
    pub fn with_runtime(
        gh: &'a GhClient<E>,
        repo: impl Into<String>,
        default_branch: Option<String>,
        locks: LocksConfig,
        holder: impl Into<String>,
        run_id: impl Into<String>,
        telemetry: &'a dyn TelemetrySink,
        metrics: &'a dyn MetricsSinkPort,
        corr: CorrelationContext,
        runtime: R,
    ) -> Self {
        Self {
            gh,
            repo: repo.into(),
            default_branch,
            lock_ref: BACKLOG_LOCK_REF.into(),
            ttl_seconds: locks.backlog_ttl_seconds,
            locks,
            holder: holder.into(),
            run_id: run_id.into(),
            telemetry,
            metrics,
            corr,
            runtime,
            manual: false,
            cached_tree_sha: Mutex::new(None),
        }
    }

    /// Scope acquisition, contention, renewal and release to one workflow.
    /// The runner lease namespace and the Backlog's TTL policy are reserved.
    pub fn for_workflow(
        mut self,
        workflow: &WorkflowId,
        ttl_seconds: u64,
    ) -> Result<Self, LockError> {
        if matches!(workflow.as_str(), "backlog" | "runner")
            || ttl_seconds <= self.locks.min_remaining_ttl_seconds
        {
            return Err(LockError::InvalidWorkflowLock);
        }
        self.lock_ref = format!("refs/fabrica/locks/{workflow}");
        self.ttl_seconds = clamp_ttl_seconds(None, ttl_seconds).0;
        self.corr.workflow = Some(workflow.clone());
        Ok(self)
    }

    fn ref_path(&self) -> &str {
        self.lock_ref.trim_start_matches("refs/")
    }

    pub const fn locks_config(&self) -> &LocksConfig {
        &self.locks
    }

    pub(crate) fn holder(&self) -> &str {
        &self.holder
    }

    pub const fn runtime(&self) -> &R {
        &self.runtime
    }

    fn server_now(&self, date: Option<DateTime<Utc>>) -> Result<DateTime<Utc>, LockError> {
        match date {
            Some(now) => Ok(now),
            None if self.manual || self.lock_ref != BACKLOG_LOCK_REF => {
                Err(LockError::MissingServerDate)
            }
            None => Ok(self.runtime.now_utc()),
        }
    }

    async fn delete_ref(&self) -> Result<(), GhError> {
        if self.manual || self.lock_ref != BACKLOG_LOCK_REF {
            // A retried DELETE would no longer be fenced by the last SHA check.
            let endpoint = format!("/repos/{}/git/{}", self.repo, self.lock_ref);
            match self
                .gh
                .write_git_ref_once("DELETE", &endpoint, None)
                .await?
            {
                204 | 404 | 422 => {}
                status_code => {
                    return Err(GhError::ApiStatus {
                        status_code,
                        message: "could not delete Git ref lock".into(),
                    });
                }
            }
        } else {
            self.gh.delete_git_ref(&self.repo, self.ref_path()).await?;
        }
        Ok(())
    }

    async fn resolve_tree_sha(&self) -> Result<String, GhError> {
        if let Some(cached) = self
            .cached_tree_sha
            .lock()
            .expect("tree sha cache poisoned")
            .clone()
        {
            return Ok(cached);
        }

        let branch = match &self.default_branch {
            Some(b) => b.clone(),
            None => self.gh.get_repo_default_branch(&self.repo).await?,
        };
        let tree_sha = self.gh.get_commit_tree_sha(&self.repo, &branch).await?;
        *self
            .cached_tree_sha
            .lock()
            .expect("tree sha cache poisoned") = Some(tree_sha.clone());
        Ok(tree_sha)
    }

    /// Acquires the selected lock using fresh orphan commits, atomic `POST /git/refs`,
    /// equal-jitter exponential backoff on unexpired `422` contention, and race-mitigated
    /// server-clock stale-lock takeover per ADR 0004 Section 4.
    pub async fn acquire(
        &self,
        purpose: LockPurpose,
        issue_number: Option<u64>,
    ) -> Result<BacklogLockLease, LockError> {
        if !purpose.matches_ref(&self.lock_ref) {
            return Err(LockError::InvalidWorkflowLock);
        }
        let tree_sha = self.resolve_tree_sha().await?;
        let max_attempts = self.locks.max_acquire_attempts.max(1);
        let mut attempt: u32 = 1;
        let mut bonus_retries: u32 = 0;
        let mut total_wait_ms: u64 = 0;

        loop {
            // Create a fresh orphan lock commit per attempt so GitHub's server-stamped
            // committer.date reflects the moment of acquisition rather than when contention started.
            let lock_id = self.runtime.new_lock_id();
            let mut metadata = LockCommitMetadata::new(
                &lock_id,
                &self.holder,
                &self.run_id,
                purpose,
                issue_number,
                self.runtime.now_utc(),
                self.ttl_seconds,
            );
            metadata.lock_ref.clone_from(&self.lock_ref);
            let created_commit = self
                .gh
                .create_orphan_commit(&self.repo, &tree_sha, &metadata.format_message())
                .await?;

            let created = if self.lock_ref == BACKLOG_LOCK_REF {
                matches!(
                    self.gh
                        .create_git_ref(&self.repo, &self.lock_ref, &created_commit.sha)
                        .await?,
                    CreateGitRefResult::Created { .. }
                )
            } else {
                self.gh
                    .publish_git_ref_once(&self.repo, &self.lock_ref, &created_commit.sha, true)
                    .await?
            };
            if created {
                let lease = BacklogLockLease {
                    lock_ref: self.lock_ref.clone(),
                    lock_id,
                    lock_sha: created_commit.sha,
                    holder: self.holder.clone(),
                    run_id: self.run_id.clone(),
                    purpose,
                    issue_number,
                    committer_date: created_commit.committer_date,
                    ttl_seconds: self.ttl_seconds,
                    attempt,
                    wait_ms: total_wait_ms,
                    acquired_utc: metadata.acquired_at,
                    acquired_at: Instant::now(),
                    lost: false,
                    released: false,
                };
                self.emit_lock_acquired(&lease);
                return Ok(lease);
            }

            let lookup = self.gh.get_git_ref(&self.repo, self.ref_path()).await?;

            let Some(existing_sha) = lookup.sha else {
                // Previous holder released between POST 422 and GET; retry immediately.
                if bonus_retries < MAX_STALE_OR_RACE_RETRIES {
                    bonus_retries += 1;
                    continue;
                }
                if attempt < max_attempts {
                    attempt += 1;
                    continue;
                }
                self.emit_acquire_exhausted(attempt, total_wait_ms, purpose, issue_number);
                return Err(LockError::AcquireExhausted {
                    attempts: attempt,
                    total_wait_ms,
                    action: purpose,
                });
            };

            let server_now = self.server_now(lookup.server_date)?;
            let existing_commit = self.gh.get_git_commit(&self.repo, &existing_sha).await?;

            let parsed_meta =
                LockCommitMetadata::parse_for_ref(&existing_commit.message, &self.lock_ref).ok();
            let holder_name = parsed_meta
                .as_ref()
                .map_or_else(|| "unknown".to_string(), |m| m.holder.clone());
            let stale_lock_id = parsed_meta
                .as_ref()
                .map_or_else(|| "unknown".to_string(), |m| m.lock_id.clone());
            let (effective_ttl, _used_fallback) = clamp_ttl_seconds(
                parsed_meta.as_ref().map(|m| m.ttl_seconds),
                self.ttl_seconds,
            );

            let expiry = evaluate_lock_expiry(
                server_now,
                existing_commit.committer_date,
                effective_ttl,
                self.locks.clock_skew_grace_seconds,
            );

            if expiry.expired {
                self.emit_lock_contention(&holder_name, attempt, 0, true, issue_number);

                // Race-mitigated stale-lock cleanup (ADR 0004 Section 4 step 4):
                // sleep [100, 500] ms jitter, re-verify SHA == existing_sha, then DELETE.
                let jitter_ms = compute_stale_delete_jitter_ms(self.runtime.next_jitter());
                self.runtime.sleep(Duration::from_millis(jitter_ms)).await;
                total_wait_ms = total_wait_ms.saturating_add(jitter_ms);

                let recheck = self.gh.get_git_ref(&self.repo, self.ref_path()).await?;
                if recheck.sha.as_deref() == Some(existing_sha.as_str()) {
                    self.delete_ref().await?;
                    self.emit_lock_stale_deleted(
                        &stale_lock_id,
                        &holder_name,
                        &existing_sha,
                        expiry.expired_by_seconds,
                        issue_number,
                    );
                }

                if bonus_retries < MAX_STALE_OR_RACE_RETRIES {
                    bonus_retries += 1;
                    continue;
                }
                if attempt < max_attempts {
                    attempt += 1;
                    continue;
                }

                self.emit_acquire_exhausted(attempt, total_wait_ms, purpose, issue_number);
                return Err(LockError::AcquireExhausted {
                    attempts: attempt,
                    total_wait_ms,
                    action: purpose,
                });
            }

            if attempt >= max_attempts {
                self.emit_lock_contention(&holder_name, attempt, 0, false, issue_number);
                self.emit_acquire_exhausted(attempt, total_wait_ms, purpose, issue_number);
                return Err(LockError::AcquireExhausted {
                    attempts: attempt,
                    total_wait_ms,
                    action: purpose,
                });
            }

            let backoff_ms = compute_equal_jitter_backoff_ms(
                attempt,
                self.locks.initial_backoff_ms,
                self.locks.max_backoff_ms,
                self.runtime.next_jitter(),
            );
            self.emit_lock_contention(&holder_name, attempt, backoff_ms, false, issue_number);
            self.runtime.sleep(Duration::from_millis(backoff_ms)).await;
            total_wait_ms = total_wait_ms.saturating_add(backoff_ms);
            attempt += 1;
        }
    }

    /// Advance a workflow lease by one fast-forward. Never replay an ambiguous PATCH.
    pub async fn renew(&self, lease: &mut BacklogLockLease) -> Result<(), LockError> {
        if self.lock_ref == BACKLOG_LOCK_REF || lease.lock_ref != self.lock_ref {
            return Err(LockError::InvalidWorkflowLock);
        }
        let outcome = match self.try_renew(lease).await {
            Err(LockError::Gh(GhError::ApiStatus {
                status_code: 404 | 422,
                ..
            })) => Err(self.ownership_lost(lease, None, "renew")),
            Err(error @ LockError::Gh(_)) => {
                // An ambiguous failure can consume the remaining TTL or hide a changed tip.
                self.check_fence(lease, "renew").await.and(Err(error))
            }
            result => result,
        };
        if matches!(
            outcome,
            Err(LockError::OwnershipLost { .. } | LockError::InsufficientTtl { .. })
        ) {
            lease.lost = true;
        }
        outcome
    }

    async fn try_renew(&self, lease: &mut BacklogLockLease) -> Result<(), LockError> {
        let (_, date) = self.check_fence(lease, "renew").await?;
        let mut metadata = LockCommitMetadata::new(
            &lease.lock_id,
            &lease.holder,
            &lease.run_id,
            lease.purpose,
            lease.issue_number,
            lease.acquired_utc,
            lease.ttl_seconds,
        );
        metadata.lock_ref.clone_from(&lease.lock_ref);
        metadata.stamp_renewal(date.ok_or(LockError::MissingServerDate)?);
        let tree = self.resolve_tree_sha().await?;
        let commit = self
            .gh
            .create_git_commit(
                &self.repo,
                &tree,
                &metadata.format_message(),
                &[&lease.lock_sha],
            )
            .await?;
        // Commit creation may have retried past the original lease's safe window.
        self.evaluate_fence(lease, "renew", Some(&lease.lock_sha), commit.committer_date)?;
        if !self
            .gh
            .publish_git_ref_once(&self.repo, &self.lock_ref, &commit.sha, false)
            .await?
        {
            return Err(self.ownership_lost(lease, None, "renew"));
        }
        lease.lock_sha = commit.sha;
        lease.committer_date = commit.committer_date;
        Ok(())
    }

    /// Enforces ADR 0004 pre-write ownership (`object.sha == my_lock_sha`) and remaining-TTL
    /// (`>= locks.min_remaining_ttl_seconds`) fencing immediately before mutating GitHub.
    pub async fn verify_pre_write_fencing(
        &self,
        lease: &BacklogLockLease,
    ) -> Result<i64, LockError> {
        self.verify_pre_write_fencing_with_date(lease)
            .await
            .map(|(ttl, _)| ttl)
    }

    /// Return the original GitHub Date alongside the TTL. A missing Date is
    /// unknown for deferrals even if the ordinary lock permits a clock fallback.
    pub async fn verify_pre_write_fencing_with_date(
        &self,
        lease: &BacklogLockLease,
    ) -> Result<(i64, Option<DateTime<Utc>>), LockError> {
        self.check_fence(lease, "pre_write").await
    }

    async fn check_fence(
        &self,
        lease: &BacklogLockLease,
        phase: &str,
    ) -> Result<(i64, Option<DateTime<Utc>>), LockError> {
        if lease.lost || lease.lock_ref != self.lock_ref {
            return Err(LockError::OwnershipLost {
                expected_sha: lease.lock_sha.clone(),
                observed_sha: None,
            });
        }
        let lookup = self.gh.get_git_ref(&self.repo, self.ref_path()).await?;
        if lookup.sha.is_none() {
            return Err(self.ownership_lost(lease, None, phase));
        }
        let server_now = self.server_now(lookup.server_date)?;
        let remaining = self.evaluate_fence(lease, phase, lookup.sha.as_deref(), server_now)?;
        Ok((remaining, lookup.server_date))
    }

    fn evaluate_fence(
        &self,
        lease: &BacklogLockLease,
        phase: &str,
        observed: Option<&str>,
        server_now: DateTime<Utc>,
    ) -> Result<i64, LockError> {
        match evaluate_pre_write_fencing(
            observed,
            &lease.lock_sha,
            server_now,
            lease.committer_date,
            lease.ttl_seconds,
            self.locks.min_remaining_ttl_seconds,
        ) {
            FencingCheckResult::Valid {
                remaining_ttl_seconds,
            } => Ok(remaining_ttl_seconds),
            FencingCheckResult::OwnershipLost { observed_sha } => {
                Err(self.ownership_lost(lease, observed_sha, phase))
            }
            FencingCheckResult::InsufficientTtl {
                remaining_ttl_seconds,
                required_seconds,
            } => {
                self.emit_ownership_lost(
                    lease,
                    Some(&lease.lock_sha),
                    phase,
                    Some(remaining_ttl_seconds),
                );
                Err(LockError::InsufficientTtl {
                    remaining_ttl_seconds,
                    required_seconds,
                })
            }
        }
    }

    /// Performs safe SHA-checked release per ADR 0004 Section 4 step 6:
    /// only deletes the selected ref when `object.sha == lease.lock_sha`.
    pub async fn release(
        &self,
        mut lease: BacklogLockLease,
    ) -> Result<LockReleaseReport, LockError> {
        if lease.lock_ref != self.lock_ref {
            return Err(LockError::InvalidWorkflowLock);
        }
        lease.released = true;
        let hold_ms = lease.hold_ms();

        let lookup = self.gh.get_git_ref(&self.repo, self.ref_path()).await?;
        let verified = if !lease.lost && lookup.sha.as_deref() == Some(lease.lock_sha.as_str()) {
            self.delete_ref().await?;
            true
        } else {
            self.emit_ownership_lost(&lease, lookup.sha.as_deref(), "release", None);
            false
        };

        self.emit_lock_released(&lease, verified, hold_ms);

        Ok(LockReleaseReport {
            verified,
            hold_ms,
            observed_sha: lookup.sha,
        })
    }

    /// Acquires the lock, executes `critical_section`, and guarantees safe SHA-checked release
    /// on every exit path (RAII-style scoped async critical section).
    pub async fn with_lock<T, Err, F, Fut>(
        &self,
        purpose: LockPurpose,
        issue_number: Option<u64>,
        critical_section: F,
    ) -> Result<(T, LockReleaseReport), Err>
    where
        Err: From<LockError>,
        F: FnOnce(&BacklogLockLease) -> Fut,
        Fut: std::future::Future<Output = Result<T, Err>>,
    {
        let lease = self.acquire(purpose, issue_number).await?;
        let outcome = critical_section(&lease).await;
        let release_res = self.release(lease).await;

        match (outcome, release_res) {
            (Ok(value), Ok(report)) => Ok((value, report)),
            (Err(err), _) => Err(err),
            (Ok(_), Err(release_err)) => Err(Err::from(release_err)),
        }
    }

    fn corr_for(&self, issue_number: Option<u64>) -> CorrelationContext {
        let mut corr = self.corr.clone();
        if issue_number.is_some() {
            corr.issue_number = issue_number;
        }
        corr
    }

    fn emit_lock_acquired(&self, lease: &BacklogLockLease) {
        let mut fields = Map::new();
        fields.insert("lock_ref".to_string(), json!(lease.lock_ref));
        fields.insert("lock_id".to_string(), json!(lease.lock_id));
        fields.insert("holder".to_string(), json!(lease.holder));
        fields.insert("purpose".to_string(), json!(lease.purpose.as_str()));
        fields.insert("attempt".to_string(), json!(lease.attempt));
        fields.insert("wait_ms".to_string(), json!(lease.wait_ms));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Info,
            events::LOCK_ACQUIRED,
            &self.corr_for(lease.issue_number),
            self.runtime.now_utc(),
            fields,
        ));

        let mut labels = BTreeMap::new();
        labels.insert("repo".to_string(), self.repo.clone());
        labels.insert("agent".to_string(), self.holder.clone());
        labels.insert("lock_ref".to_string(), lease.lock_ref.clone());
        labels.insert("purpose".to_string(), lease.purpose.as_str().to_string());
        #[allow(clippy::cast_precision_loss)]
        self.metrics.record(MetricRecord::histogram(
            METRIC_LOCK_WAIT_MS,
            lease.wait_ms as f64,
            labels,
            self.runtime.now_utc(),
        ));
    }

    fn emit_lock_contention(
        &self,
        holder: &str,
        attempt: u32,
        backoff_ms: u64,
        expired: bool,
        issue_number: Option<u64>,
    ) {
        let mut fields = Map::new();
        fields.insert("lock_ref".to_string(), json!(self.lock_ref));
        fields.insert("holder".to_string(), json!(holder));
        fields.insert("attempt".to_string(), json!(attempt));
        fields.insert("backoff_ms".to_string(), json!(backoff_ms));
        fields.insert("expired".to_string(), json!(expired));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::LOCK_CONTENTION,
            &self.corr_for(issue_number),
            self.runtime.now_utc(),
            fields,
        ));
    }

    fn emit_lock_stale_deleted(
        &self,
        stale_lock_id: &str,
        stale_holder: &str,
        stale_sha: &str,
        expired_by_seconds: i64,
        issue_number: Option<u64>,
    ) {
        let mut fields = Map::new();
        fields.insert("lock_ref".to_string(), json!(self.lock_ref));
        fields.insert("stale_lock_id".to_string(), json!(stale_lock_id));
        fields.insert("stale_holder".to_string(), json!(stale_holder));
        fields.insert("stale_sha".to_string(), json!(stale_sha));
        fields.insert("expired_by_seconds".to_string(), json!(expired_by_seconds));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::LOCK_STALE_DELETED,
            &self.corr_for(issue_number),
            self.runtime.now_utc(),
            fields,
        ));
    }

    fn ownership_lost(
        &self,
        lease: &BacklogLockLease,
        observed_sha: Option<String>,
        phase: &str,
    ) -> LockError {
        self.emit_ownership_lost(lease, observed_sha.as_deref(), phase, None);
        LockError::OwnershipLost {
            expected_sha: lease.lock_sha.clone(),
            observed_sha,
        }
    }

    fn emit_ownership_lost(
        &self,
        lease: &BacklogLockLease,
        observed_sha: Option<&str>,
        phase: &str,
        remaining_ttl_seconds: Option<i64>,
    ) {
        let mut fields = Map::new();
        fields.insert("lock_ref".to_string(), json!(lease.lock_ref));
        fields.insert("lock_id".to_string(), json!(lease.lock_id));
        fields.insert("expected_sha".to_string(), json!(lease.lock_sha));
        fields.insert("observed_sha".to_string(), json!(observed_sha));
        fields.insert("phase".to_string(), json!(phase));
        if let Some(rem) = remaining_ttl_seconds {
            fields.insert("remaining_ttl_seconds".to_string(), json!(rem));
        }
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::LOCK_OWNERSHIP_LOST,
            &self.corr_for(lease.issue_number),
            self.runtime.now_utc(),
            fields,
        ));
    }

    fn emit_acquire_exhausted(
        &self,
        attempts: u32,
        total_wait_ms: u64,
        action: LockPurpose,
        issue_number: Option<u64>,
    ) {
        let mut fields = Map::new();
        fields.insert("lock_ref".to_string(), json!(self.lock_ref));
        fields.insert("attempts".to_string(), json!(attempts));
        fields.insert("total_wait_ms".to_string(), json!(total_wait_ms));
        fields.insert("action".to_string(), json!(action.as_str()));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::LOCK_ACQUIRE_EXHAUSTED,
            &self.corr_for(issue_number),
            self.runtime.now_utc(),
            fields,
        ));
    }

    fn emit_lock_released(&self, lease: &BacklogLockLease, verified: bool, hold_ms: u64) {
        let mut fields = Map::new();
        fields.insert("lock_ref".to_string(), json!(lease.lock_ref));
        fields.insert("lock_id".to_string(), json!(lease.lock_id));
        fields.insert("verified".to_string(), json!(verified));
        fields.insert("hold_ms".to_string(), json!(hold_ms));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Info,
            events::LOCK_RELEASED,
            &self.corr_for(lease.issue_number),
            self.runtime.now_utc(),
            fields,
        ));

        let mut labels = BTreeMap::new();
        labels.insert("repo".to_string(), self.repo.clone());
        labels.insert("agent".to_string(), self.holder.clone());
        labels.insert("lock_ref".to_string(), lease.lock_ref.clone());
        labels.insert("purpose".to_string(), lease.purpose.as_str().to_string());
        labels.insert("verified".to_string(), verified.to_string());
        #[allow(clippy::cast_precision_loss)]
        self.metrics.record(MetricRecord::histogram(
            METRIC_LOCK_HOLD_MS,
            hold_ms as f64,
            labels,
            self.runtime.now_utc(),
        ));
    }
}

#[cfg(test)]
mod tests {
    mod workflow;
    use super::*;
    use crate::gh::GhCommandOutput;
    use chrono::TimeZone;
    use fabrica_core::secret::SecretRedactor;
    use fabrica_core::telemetry::NoopMetricsSinkPort;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RecordedCall {
        method: String,
        endpoint: String,
        input_body: Option<String>,
    }

    struct ScriptedGhExecutor {
        responses: Mutex<VecDeque<GhCommandOutput>>,
        calls: Mutex<Vec<RecordedCall>>,
    }

    impl ScriptedGhExecutor {
        fn new(responses: Vec<GhCommandOutput>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().unwrap().drain(..).collect()
        }
    }

    impl GhExecutor for ScriptedGhExecutor {
        fn exec(
            &self,
            args: &[String],
            _cwd: Option<&Path>,
            _env_overrides: &[(String, String)],
            _env_removals: &[String],
        ) -> impl std::future::Future<Output = Result<GhCommandOutput, GhError>> + Send {
            let method = args
                .windows(2)
                .find(|w| w[0] == "--method")
                .map_or_else(String::new, |w| w[1].clone());
            let endpoint = args
                .iter()
                .find(|a| a.starts_with("/repos/"))
                .cloned()
                .unwrap_or_default();
            let input_body = args
                .windows(2)
                .find(|w| w[0] == "--input")
                .and_then(|w| std::fs::read_to_string(&w[1]).ok());
            self.calls.lock().unwrap().push(RecordedCall {
                method,
                endpoint,
                input_body,
            });
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted response queued");
            std::future::ready(Ok(next))
        }
    }

    struct DeterministicRuntime {
        jitters: Mutex<VecDeque<f64>>,
        sleeps_ms: Mutex<Vec<u64>>,
        now: DateTime<Utc>,
        counter: AtomicUsize,
    }

    impl DeterministicRuntime {
        fn new(jitters: Vec<f64>, now: DateTime<Utc>) -> Self {
            Self {
                jitters: Mutex::new(jitters.into()),
                sleeps_ms: Mutex::new(Vec::new()),
                now,
                counter: AtomicUsize::new(1),
            }
        }

        fn sleeps(&self) -> Vec<u64> {
            self.sleeps_ms.lock().unwrap().clone()
        }
    }

    impl LockRuntime for DeterministicRuntime {
        fn sleep(&self, duration: Duration) -> impl std::future::Future<Output = ()> + Send {
            self.sleeps_ms
                .lock()
                .unwrap()
                .push(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
            std::future::ready(())
        }

        fn next_jitter(&self) -> f64 {
            self.jitters.lock().unwrap().pop_front().unwrap_or(0.5)
        }

        fn now_utc(&self) -> DateTime<Utc> {
            self.now
        }

        fn new_lock_id(&self) -> String {
            let n = self.counter.fetch_add(1, Ordering::SeqCst);
            format!("00000000-0000-4000-8000-{n:012}")
        }
    }

    struct RecordingSink(Mutex<Vec<LogRecord>>);

    impl RecordingSink {
        fn new() -> Self {
            Self(Mutex::new(Vec::new()))
        }
        fn events(&self) -> Vec<LogRecord> {
            self.0.lock().unwrap().clone()
        }
    }

    impl TelemetrySink for RecordingSink {
        fn emit(&self, record: LogRecord) {
            self.0.lock().unwrap().push(record);
        }
    }

    fn http_resp(status: u16, reason: &str, date: &str, body: &str) -> GhCommandOutput {
        GhCommandOutput {
            status_code: i32::from(status >= 400),
            stdout: format!("HTTP/2.0 {status} {reason}\r\nDate: {date}\r\n\r\n{body}"),
            stderr: String::new(),
        }
    }

    fn tree_sha_resp() -> GhCommandOutput {
        http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:00 GMT",
            r#"{"commit":{"tree":{"sha":"tree-sha-0001"}}}"#,
        )
    }

    fn commit_resp(sha: &str, committer_date: &str, msg: &str) -> GhCommandOutput {
        let body = json!({
            "sha": sha,
            "message": msg,
            "committer": { "date": committer_date }
        })
        .to_string();
        http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:00 GMT", &body)
    }

    fn test_corr() -> CorrelationContext {
        CorrelationContext {
            agent: "agent-alpha".to_string(),
            repo: "example-org/example-repo".to_string(),
            run_id: "run-0001".to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn acquires_with_orphan_commit_fences_and_releases_safely() {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();
        let exec = ScriptedGhExecutor::new(vec![
            tree_sha_resp(),
            commit_resp("lock-sha-1", "2026-12-10T18:30:00Z", "ok"),
            http_resp(
                201,
                "Created",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                r#"{"ref":"refs/fabrica/locks/backlog"}"#,
            ),
            // Pre-write fencing GET ref at +20s (40s remaining >= 10s) -> valid
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:20 GMT",
                r#"{"object":{"sha":"lock-sha-1"}}"#,
            ),
            http_resp(200, "OK", "", r#"{"object":{"sha":"lock-sha-1"}}"#),
            // Release GET ref -> matches lock-sha-1 -> DELETE
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:21 GMT",
                r#"{"object":{"sha":"lock-sha-1"}}"#,
            ),
            http_resp(204, "No Content", "Thu, 10 Dec 2026 18:30:21 GMT", ""),
        ]);

        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let rt = DeterministicRuntime::new(vec![], now);

        let client = BacklogLockClient::with_runtime(
            &gh,
            "example-org/example-repo",
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-0001",
            &sink,
            &metrics,
            test_corr(),
            rt,
        );

        let lease = client.acquire(LockPurpose::Claim, Some(9)).await.unwrap();
        assert_eq!(lease.lock_sha, "lock-sha-1");

        let (remaining, date) = client
            .verify_pre_write_fencing_with_date(&lease)
            .await
            .unwrap();
        assert_eq!(remaining, 40);
        assert_eq!(date, Some(now + chrono::TimeDelta::seconds(20)));
        let (_, retry_date) = client
            .verify_pre_write_fencing_with_date(&lease)
            .await
            .unwrap();
        assert_eq!(retry_date, None, "never substitute the local lease clock");

        let release = client.release(lease).await.unwrap();
        assert!(release.verified);

        let events = sink.events();
        assert!(events.iter().any(|e| e.event == events::LOCK_ACQUIRED));
        assert!(
            events.iter().any(|e| {
                e.event == events::LOCK_RELEASED && e.fields["verified"] == json!(true)
            })
        );
    }

    #[tokio::test]
    async fn handles_422_contention_equal_jitter_backoff_and_exhaustion() {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();
        let other_meta = LockCommitMetadata::new(
            "other-lock-id",
            "agent-beta",
            "run-other",
            LockPurpose::Claim,
            Some(4),
            now,
            60,
        )
        .format_message();

        let locks = LocksConfig {
            max_acquire_attempts: 3,
            initial_backoff_ms: 500,
            max_backoff_ms: 8000,
            ..LocksConfig::default()
        };

        // All 3 attempts hit 422 against an unexpired lock held by agent-beta
        let mut responses = vec![tree_sha_resp()];
        for _ in 0..3 {
            responses.push(commit_resp("my-sha", "2026-12-10T18:30:05Z", "ok"));
            responses.push(http_resp(
                422,
                "Unprocessable Entity",
                "Thu, 10 Dec 2026 18:30:05 GMT",
                r#"{"message":"Reference already exists"}"#,
            ));
            responses.push(http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:05 GMT",
                r#"{"object":{"sha":"beta-sha"}}"#,
            ));
            responses.push(commit_resp("beta-sha", "2026-12-10T18:30:00Z", &other_meta));
        }

        let exec = ScriptedGhExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        // Jitter 0.0 -> attempt 1 sleeps 250ms, jitter 0.999999 -> attempt 2 sleeps 1000ms
        let rt = DeterministicRuntime::new(vec![0.0, 0.999_999], now);

        let client = BacklogLockClient::with_runtime(
            &gh,
            "example-org/example-repo",
            Some("main".to_string()),
            locks,
            "agent-alpha",
            "run-0001",
            &sink,
            &metrics,
            test_corr(),
            rt,
        );

        let err = client
            .acquire(LockPurpose::Claim, Some(9))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            LockError::AcquireExhausted {
                attempts: 3,
                total_wait_ms: 1250,
                action: LockPurpose::Claim,
            }
        ));
        assert_eq!(client.runtime().sleeps(), vec![250, 1000]);

        let events = sink.events();
        assert_eq!(
            events
                .iter()
                .filter(|e| e.event == events::LOCK_CONTENTION)
                .count(),
            3
        );
        assert!(events.iter().any(|e| {
            e.event == events::LOCK_ACQUIRE_EXHAUSTED
                && e.fields["attempts"] == json!(3)
                && e.fields["total_wait_ms"] == json!(1250)
                && e.fields["action"] == json!("claim")
        }));
    }

    #[tokio::test]
    async fn performs_race_mitigated_stale_takeover_and_skips_delete_if_peer_won_race() {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 35, 0).unwrap();
        let stale_meta = LockCommitMetadata::new(
            "stale-lock-id",
            "agent-crashed",
            "run-old",
            LockPurpose::Claim,
            Some(2),
            Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap(),
            60,
        )
        .format_message();

        // Scenario A: stale lock SHA unchanged after jitter -> deletes stale lock & acquires!
        let exec = ScriptedGhExecutor::new(vec![
            tree_sha_resp(),
            commit_resp("my-sha-1", "2026-12-10T18:35:00Z", "ok"),
            http_resp(
                422,
                "Unprocessable Entity",
                "Thu, 10 Dec 2026 18:35:00 GMT",
                "{}",
            ),
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:35:00 GMT",
                r#"{"object":{"sha":"stale-sha"}}"#,
            ),
            commit_resp("stale-sha", "2026-12-10T18:30:00Z", &stale_meta),
            // Recheck after [100, 500]ms jitter -> still stale-sha!
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:35:00 GMT",
                r#"{"object":{"sha":"stale-sha"}}"#,
            ),
            http_resp(204, "No Content", "Thu, 10 Dec 2026 18:35:00 GMT", ""),
            // Fresh orphan commit and atomic create succeeds!
            commit_resp("my-sha-2", "2026-12-10T18:35:01Z", "ok"),
            http_resp(201, "Created", "Thu, 10 Dec 2026 18:35:01 GMT", "{}"),
        ]);

        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let rt = DeterministicRuntime::new(vec![0.5], now);

        let client = BacklogLockClient::with_runtime(
            &gh,
            "example-org/example-repo",
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-0001",
            &sink,
            &metrics,
            test_corr(),
            rt,
        );

        let lease = client.acquire(LockPurpose::Claim, Some(9)).await.unwrap();
        assert_eq!(lease.lock_sha, "my-sha-2");

        // Stale delete jitter was in [100, 500]ms
        let sleeps = client.runtime().sleeps();
        assert_eq!(sleeps.len(), 1);
        assert!((100..=500).contains(&sleeps[0]));

        let events = sink.events();
        assert!(events.iter().any(|e| {
            e.event == events::LOCK_STALE_DELETED
                && e.fields["stale_lock_id"] == json!("stale-lock-id")
                && e.fields["stale_holder"] == json!("agent-crashed")
                && e.fields["stale_sha"] == json!("stale-sha")
                && e.fields["expired_by_seconds"] == json!(235)
        }));

        // Scenario B: peer replaces stale-sha during [100, 500]ms jitter -> MUST NOT call DELETE!
        let exec_b = ScriptedGhExecutor::new(vec![
            tree_sha_resp(),
            commit_resp("my-sha-b1", "2026-12-10T18:35:00Z", "ok"),
            http_resp(
                422,
                "Unprocessable Entity",
                "Thu, 10 Dec 2026 18:35:00 GMT",
                "{}",
            ),
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:35:00 GMT",
                r#"{"object":{"sha":"stale-sha"}}"#,
            ),
            commit_resp("stale-sha", "2026-12-10T18:30:00Z", &stale_meta),
            // Recheck after jitter observes peer's brand-new SHA -> skip DELETE!
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:35:00 GMT",
                r#"{"object":{"sha":"peer-won-sha"}}"#,
            ),
            // Next retry succeeds after peer releases
            commit_resp("my-sha-b2", "2026-12-10T18:35:01Z", "ok"),
            http_resp(201, "Created", "Thu, 10 Dec 2026 18:35:01 GMT", "{}"),
        ]);
        let gh_b = GhClient::with_executor(exec_b, None, SecretRedactor::new()).without_sleep();
        let sink_b = RecordingSink::new();
        let client_b = BacklogLockClient::with_runtime(
            &gh_b,
            "example-org/example-repo",
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-0001",
            &sink_b,
            &metrics,
            test_corr(),
            DeterministicRuntime::new(vec![0.25], now),
        );
        let lease_b = client_b.acquire(LockPurpose::Claim, Some(9)).await.unwrap();
        assert_eq!(lease_b.lock_sha, "my-sha-b2");
        let calls_b = gh_b.executor_for_test().calls();
        assert!(
            !calls_b.iter().any(|c| c.method == "DELETE"),
            "must NOT call DELETE when another peer replaced the stale SHA during jitter"
        );
        assert!(
            !sink_b
                .events()
                .iter()
                .any(|e| e.event == events::LOCK_STALE_DELETED)
        );
    }

    #[tokio::test]
    async fn fencing_detects_lost_ownership_and_insufficient_ttl_and_release_skips_delete_on_mismatch()
     {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();
        let exec = ScriptedGhExecutor::new(vec![
            tree_sha_resp(),
            commit_resp("my-sha-1", "2026-12-10T18:30:00Z", "ok"),
            http_resp(201, "Created", "Thu, 10 Dec 2026 18:30:00 GMT", "{}"),
            // Pre-write fencing: only 5s left (< 10s required)
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:55 GMT",
                r#"{"object":{"sha":"my-sha-1"}}"#,
            ),
            // Pre-write fencing: another agent took over!
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:56 GMT",
                r#"{"object":{"sha":"other-sha"}}"#,
            ),
            // Safe release: observes other-sha -> MUST NOT call DELETE!
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:57 GMT",
                r#"{"object":{"sha":"other-sha"}}"#,
            ),
        ]);

        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let rt = DeterministicRuntime::new(vec![], now);

        let client = BacklogLockClient::with_runtime(
            &gh,
            "example-org/example-repo",
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-0001",
            &sink,
            &metrics,
            test_corr(),
            rt,
        );

        let lease = client.acquire(LockPurpose::Claim, Some(9)).await.unwrap();

        assert!(matches!(
            client.verify_pre_write_fencing(&lease).await,
            Err(LockError::InsufficientTtl {
                remaining_ttl_seconds: 5,
                required_seconds: 10
            })
        ));

        assert!(matches!(
            client.verify_pre_write_fencing(&lease).await,
            Err(LockError::OwnershipLost {
                observed_sha: Some(ref s),
                ..
            }) if s == "other-sha"
        ));

        let release = client.release(lease).await.unwrap();
        assert!(!release.verified);
        assert_eq!(release.observed_sha.as_deref(), Some("other-sha"));

        let events = sink.events();
        assert!(events.iter().any(|e| {
            e.event == events::LOCK_OWNERSHIP_LOST && e.fields["phase"] == json!("pre_write")
        }));
        assert!(events.iter().any(|e| {
            e.event == events::LOCK_OWNERSHIP_LOST && e.fields["phase"] == json!("release")
        }));
        assert!(
            events.iter().any(|e| {
                e.event == events::LOCK_RELEASED && e.fields["verified"] == json!(false)
            })
        );
    }

    #[tokio::test]
    async fn transient_5xx_retries_do_not_consume_lock_contention_attempts() {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();
        let exec = ScriptedGhExecutor::new(vec![
            tree_sha_resp(),
            commit_resp("my-sha-1", "2026-12-10T18:30:00Z", "ok"),
            // Transient 502 on POST /git/refs -> GhClient retries transparently
            http_resp(
                502,
                "Bad Gateway",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                "bad gateway",
            ),
            http_resp(201, "Created", "Thu, 10 Dec 2026 18:30:01 GMT", "{}"),
        ]);

        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let rt = DeterministicRuntime::new(vec![], now);

        let locks = LocksConfig {
            max_acquire_attempts: 1,
            ..LocksConfig::default()
        };

        let client = BacklogLockClient::with_runtime(
            &gh,
            "example-org/example-repo",
            Some("main".to_string()),
            locks,
            "agent-alpha",
            "run-0001",
            &sink,
            &metrics,
            test_corr(),
            rt,
        );

        let lease = client.acquire(LockPurpose::Claim, Some(9)).await.unwrap();
        assert_eq!(lease.attempt, 1);
        assert!(
            !sink
                .events()
                .iter()
                .any(|e| e.event == events::LOCK_CONTENTION)
        );
    }

    #[tokio::test]
    async fn orphan_commit_payload_omits_author_and_committer_and_sets_empty_parents() {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();
        let exec = ScriptedGhExecutor::new(vec![
            tree_sha_resp(),
            commit_resp("my-sha-1", "2026-12-10T18:30:00Z", "ok"),
            http_resp(201, "Created", "Thu, 10 Dec 2026 18:30:00 GMT", "{}"),
        ]);

        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let rt = DeterministicRuntime::new(vec![], now);

        let client = BacklogLockClient::with_runtime(
            &gh,
            "example-org/example-repo",
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-0001",
            &sink,
            &metrics,
            test_corr(),
            rt,
        );

        let _lease = client.acquire(LockPurpose::Groom, Some(9)).await.unwrap();
        let calls = gh.executor_for_test().calls();
        let commit_call = calls
            .iter()
            .find(|c| c.endpoint.ends_with("/git/commits"))
            .expect("git/commits call");
        let payload: serde_json::Value =
            serde_json::from_str(commit_call.input_body.as_deref().unwrap()).unwrap();
        assert_eq!(payload["tree"], json!("tree-sha-0001"));
        assert!(
            payload["message"]
                .as_str()
                .unwrap()
                .contains("\npurpose: groom\n")
        );
        assert_eq!(payload["parents"], json!([]));
        assert!(payload.get("author").is_none());
        assert!(payload.get("committer").is_none());
    }
}
