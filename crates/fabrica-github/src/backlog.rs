use crate::backlog_lock::{
    BacklogLockClient, BacklogLockLease, LockError, LockRuntime, SystemLockRuntime,
};
use crate::gh::{GhClient, GhError, GhExecutor, NativeBlockedBySnapshot};
use crate::prerequisites::{PrerequisiteResolver, RowEligibilityStatus};
use fabrica_core::agent::{
    AgentPortError, AgentPullRequest, BacklogOwners, HandoffGuard, Tier3ClaimGuard,
    check_issue_eligible_for_in_lock_claim, extract_pr_linked_issues_without_trace, pr_links_issue,
};
use fabrica_core::backlog::{
    BacklogDocument, BacklogMutation, BacklogPatchError, BacklogSchemaError, BacklogTarget,
    ClaimConwipLimit, CompletePatchOptions, ConflictPrecondition, DependencySource, LiveIssueState,
    ParentDisposition, PatchedBacklog, PrerequisiteStateEvaluation, RowMalformedReason,
    SyncDependenciesReport, SyncDependenciesSummary, SyncDependencyEdgeReport,
    SyncDependencyStatus, VerificationOutcome, evaluate_live_prerequisite_state,
    format_agent_owner_cell, is_stale_unblocked, parse_backlog_document,
    patch_backlog_body_with_complete_options, should_unblock_on_complete,
};
use fabrica_core::config::{LocksConfig, LogLevel};
use fabrica_core::marker::TrustedActorPolicy;
use fabrica_core::telemetry::{
    CorrelationContext, LogRecord, MetricsSinkPort, TelemetrySink, events,
};
use serde_json::{Map, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

const STAGE6_EXHAUSTION_RETRY_DELAY_SECS: u64 = 10;

fn stale_claim(reason: &str) -> BacklogMutationOutcome {
    BacklogMutationOutcome::AbortedIneligible {
        reason: reason.into(),
        claim_rolled_back: false,
    }
}

enum RetryPrecheck {
    CanRetry,
    Reapply(Box<PatchedBacklog>),
    Return(BacklogMutationOutcome),
}

#[derive(Debug, thiserror::Error)]
pub enum BacklogCoordinatorError {
    #[error("backlog revalidation failed: {0}")]
    ClaimCheck(#[from] AgentPortError),

    #[error("GitHub API error: {0}")]
    Gh(#[from] GhError),

    #[error(
        "GitHub API error ({source}); failed to roll back provisional assignee on issue #{issue_number}: {rollback}"
    )]
    ClaimRollbackFailed {
        issue_number: u64,
        #[source]
        source: GhError,
        rollback: GhError,
    },

    #[error("lock error: {0}")]
    Lock(#[from] LockError),

    #[error("backlog patch error: {0}")]
    Patch(#[from] BacklogPatchError),

    #[error("parent mutation agent does not match the backlog lock holder")]
    HolderMismatch,
}

/// Terminal outcome of a locked Backlog Issue mutation under ADR 0004 Sections 4–5.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BacklogMutationOutcome {
    /// Mutation persisted and passed semantic post-write verification.
    Updated { verify_retries: u32, no_op: bool },
    /// Aborted without mutating GitHub due to table-level `backlog.schema_error`.
    AbortedSchemaError(BacklogSchemaError),
    /// Aborted without mutating GitHub due to targeted `backlog.row_malformed`.
    AbortedMalformedTargetRow {
        issue_number: u64,
        reason: RowMalformedReason,
    },
    /// Target row was not present in the backlog table (for non-idempotent actions).
    AbortedRowNotFound { issue_number: u64 },
    /// Stage 1 claim aborted because the target row is already owned by a different actor.
    AbortedAlreadyClaimed {
        current_owner: String,
        claim_rolled_back: bool,
    },
    /// Stage 1 claim aborted because the live individual issue failed in-lock eligibility checks.
    AbortedIneligible {
        reason: String,
        claim_rolled_back: bool,
    },
    /// Stage 1 claim aborted because the repo-wide CONWIP cap was reached inside the lock.
    AbortedConwipCapReached {
        active: usize,
        max: usize,
        claim_rolled_back: bool,
    },
    /// Non-claim row mutation aborted because `Owner` is not the mutating agent.
    AbortedNotOwned {
        issue_number: u64,
        current_owner: Option<String>,
    },
    /// Concurrent human edit superseded the row (`human_superseded`); claim rolled back if Stage 1.
    ConflictAbortedHumanSuperseded {
        details: String,
        claim_rolled_back: bool,
    },
    /// Stage 1 claim failed acquisition exhaustion and rolled back individual issue assignee.
    AcquireExhaustedClaimRolledBack,
    /// Lock acquisition exhausted; no edit was made or issue comment posted.
    AcquireExhaustedProceeded,
    /// Stage 2/3–5 release or Stage 6 complete hit acquisition exhaustion and posted diagnostic note.
    AcquireExhaustedNotedOnIssue,
    /// Stage 1 claim failed verification after bounded retries and rolled back individual issue assignee.
    VerificationFailedClaimRolledBack { retries_attempted: u32 },
    /// Verification failed after bounded retries; logged without commenting on the issue.
    VerificationFailedProceeded { retries_attempted: u32 },
    /// Stages 2–6 failed verification after bounded retries and posted concise diagnostic note.
    VerificationFailedNotedOnIssue { retries_attempted: u32 },
}

/// Coordinates locked Backlog Issue mutations, pre-write fencing, semantic post-write
/// verification, concurrent human UI conflict reconciliation, and stage-specific fallbacks
/// per ADR 0004 Sections 4–5.
pub struct BacklogCoordinator<'a, E: GhExecutor, R: LockRuntime = SystemLockRuntime> {
    gh: &'a GhClient<E>,
    repo: String,
    backlog_issue_number: u64,
    lock_client: BacklogLockClient<'a, E, R>,
    telemetry: &'a dyn TelemetrySink,
    corr: CorrelationContext,
    claim_conwip_limit: Option<ClaimConwipLimit>,
    claim_guard: Option<&'a dyn Tier3ClaimGuard>,
    handoff_guard: Option<&'a dyn HandoffGuard>,
    dependency_source: DependencySource,
    trusted_actor_policy: TrustedActorPolicy,
}

impl<'a, E: GhExecutor> BacklogCoordinator<'a, E, SystemLockRuntime> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gh: &'a GhClient<E>,
        repo: impl Into<String>,
        backlog_issue_number: u64,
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
            backlog_issue_number,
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

impl<'a, E: GhExecutor, R: LockRuntime> BacklogCoordinator<'a, E, R> {
    #[allow(clippy::too_many_arguments)]
    pub fn with_runtime(
        gh: &'a GhClient<E>,
        repo: impl Into<String>,
        backlog_issue_number: u64,
        default_branch: Option<String>,
        locks: LocksConfig,
        holder: impl Into<String>,
        run_id: impl Into<String>,
        telemetry: &'a dyn TelemetrySink,
        metrics: &'a dyn MetricsSinkPort,
        corr: CorrelationContext,
        runtime: R,
    ) -> Self {
        let repo_str = repo.into();
        let holder_str = holder.into();
        let trusted_actor_policy = TrustedActorPolicy::new(&holder_str, Vec::<String>::new());
        let lock_client = BacklogLockClient::with_runtime(
            gh,
            repo_str.clone(),
            default_branch,
            locks,
            holder_str,
            run_id,
            telemetry,
            metrics,
            corr.clone(),
            runtime,
        );
        Self {
            gh,
            repo: repo_str,
            backlog_issue_number,
            lock_client,
            telemetry,
            corr,
            claim_conwip_limit: None,
            claim_guard: None,
            handoff_guard: None,
            dependency_source: DependencySource::Table,
            trusted_actor_policy,
        }
    }

    /// Configures the repo-wide CONWIP limit enforced atomically inside `refs/fabrica/locks/backlog`
    /// for `BacklogMutation::Claim`.
    #[must_use]
    pub const fn with_claim_conwip(mut self, limit: ClaimConwipLimit) -> Self {
        self.claim_conwip_limit = Some(limit);
        self
    }

    pub(crate) fn with_claim_guard(mut self, guard: &'a dyn Tier3ClaimGuard) -> Self {
        self.claim_guard = Some(guard);
        self
    }

    pub(crate) fn with_handoff_guard(mut self, guard: &'a dyn HandoffGuard) -> Self {
        self.handoff_guard = Some(guard);
        self
    }

    /// Configures the ADR 0019 `backlog.dependency_source` (`Merged`, `Table`, or `Native`) used
    /// for completion unblocking, claim conflict retries and structural edit cycle checks.
    #[must_use]
    pub const fn with_dependency_source(mut self, dependency_source: DependencySource) -> Self {
        self.dependency_source = dependency_source;
        self
    }

    /// Configures the ADR 0016 [`TrustedActorPolicy`] used for in-lock verified `fabrica:trace`
    /// PR linkage checks.
    #[must_use]
    pub fn with_trusted_actor_policy(mut self, policy: TrustedActorPolicy) -> Self {
        self.trusted_actor_policy = policy;
        self
    }

    pub const fn lock_client(&self) -> &BacklogLockClient<'a, E, R> {
        &self.lock_client
    }

    /// Executes a complete ADR 0004 & ADR 0019 locked Backlog Issue mutation with guaranteed safe
    /// SHA-checked lock release on every exit path.
    ///
    /// In `DependencySource::Merged` mode for `Complete` / `ReconcileComplete`, prefetches
    /// dependent rows' native `blockedBy` state before acquiring `refs/fabrica/locks/backlog` so
    /// critical-section hold time stays minimal. Closed native `blocked_by` edges are never
    /// deleted.
    pub async fn apply_mutation(
        &self,
        mutation: &BacklogMutation,
    ) -> Result<BacklogMutationOutcome, BacklogCoordinatorError> {
        if self.handoff_guard.is_some()
            != matches!(mutation, BacklogMutation::ReconcileHandoff { .. })
        {
            return Err(BacklogCoordinatorError::HolderMismatch);
        }
        if self.claim_guard.is_some()
            && !matches!(mutation, BacklogMutation::Claim { agent, .. } if agent.eq_ignore_ascii_case(self.lock_client.holder()))
        {
            return Err(BacklogCoordinatorError::HolderMismatch);
        }
        if let BacklogMutation::ReplaceRow { agent, .. } | BacklogMutation::Decompose { agent, .. } =
            mutation
            && !format_agent_owner_cell(agent)?
                .eq_ignore_ascii_case(&format_agent_owner_cell(self.lock_client.holder())?)
        {
            return Err(BacklogCoordinatorError::HolderMismatch);
        }
        let mut prefetched_blocked_by = if self.dependency_source == DependencySource::Merged
            && matches!(
                mutation,
                BacklogMutation::Complete { .. } | BacklogMutation::ReconcileComplete { .. }
            ) {
            self.prefetch_merged_complete_native_blockers(mutation.issue_number())
                .await?
        } else {
            HashMap::new()
        };

        let Some(lease) = self.acquire_with_stage_recovery(mutation).await? else {
            return self.handle_acquire_exhausted_fallback(mutation).await;
        };

        let mut active_lease = Some(lease);
        let result = self
            .apply_mutation_inner(&mut active_lease, mutation, &mut prefetched_blocked_by)
            .await;

        // Always execute safe SHA-checked release on every exit path.
        if let Some(remaining_lease) = active_lease.take() {
            let release_result = self.lock_client.release(remaining_lease).await;
            if let (Ok(_), Err(release_err)) = (&result, release_result) {
                return Err(BacklogCoordinatorError::Lock(release_err));
            }
        }

        result
    }

    async fn prefetch_merged_complete_native_blockers(
        &self,
        completed_issue: u64,
    ) -> Result<HashMap<u64, Option<NativeBlockedBySnapshot>>, BacklogCoordinatorError> {
        let issue = self
            .gh
            .get_issue(&self.repo, self.backlog_issue_number)
            .await?;
        let body = issue.body.unwrap_or_default();
        let Ok(doc) = parse_backlog_document(&body, Some(&self.repo)) else {
            return Ok(HashMap::new());
        };
        let candidates: Vec<u64> = doc
            .valid_rows()
            .filter(|(_, valid)| {
                valid.issue_number != completed_issue
                    && should_unblock_on_complete(valid, completed_issue)
            })
            .map(|(_, valid)| valid.issue_number)
            .collect();
        if candidates.is_empty() {
            return Ok(HashMap::new());
        }
        let hydrated = self
            .gh
            .get_issue_states_batch(&self.repo, &candidates, true)
            .await?;
        Ok(hydrated
            .into_iter()
            .map(|(num, entry)| (num, entry.blocked_by))
            .collect())
    }

    async fn build_complete_options(
        &self,
        body: &str,
        mutation: &BacklogMutation,
        previously_unblocked: &[u64],
        prefetched_blocked_by: &mut HashMap<u64, Option<NativeBlockedBySnapshot>>,
    ) -> Result<CompletePatchOptions, BacklogCoordinatorError> {
        let (BacklogMutation::Complete { issue_number }
        | BacklogMutation::ReconcileComplete { issue_number }) = mutation
        else {
            return Ok(CompletePatchOptions {
                dependency_source: self.dependency_source,
                native_still_blocked_issues: BTreeSet::new(),
            });
        };

        if self.dependency_source != DependencySource::Merged {
            return Ok(CompletePatchOptions {
                dependency_source: self.dependency_source,
                native_still_blocked_issues: BTreeSet::new(),
            });
        }

        let Ok(doc) = parse_backlog_document(body, Some(&self.repo)) else {
            return Ok(CompletePatchOptions {
                dependency_source: self.dependency_source,
                native_still_blocked_issues: BTreeSet::new(),
            });
        };

        let candidates: Vec<u64> = doc
            .valid_rows()
            .filter(|(_, valid)| {
                valid.issue_number != *issue_number
                    && (should_unblock_on_complete(valid, *issue_number)
                        || (previously_unblocked.contains(&valid.issue_number)
                            && is_stale_unblocked(valid)))
            })
            .map(|(_, valid)| valid.issue_number)
            .collect();

        let missing: Vec<u64> = candidates
            .iter()
            .copied()
            .filter(|n| !prefetched_blocked_by.contains_key(n))
            .collect();
        if !missing.is_empty() {
            let hydrated = self
                .gh
                .get_issue_states_batch(&self.repo, &missing, true)
                .await?;
            for (num, entry) in hydrated {
                prefetched_blocked_by.insert(num, entry.blocked_by);
            }
        }

        let mut native_still_blocked_issues = BTreeSet::new();
        for dep in candidates {
            let snapshot = prefetched_blocked_by.get(&dep).and_then(Option::as_ref);
            if has_unsatisfied_native_blockers(snapshot) {
                native_still_blocked_issues.insert(dep);
            }
        }

        Ok(CompletePatchOptions {
            dependency_source: self.dependency_source,
            native_still_blocked_issues,
        })
    }

    async fn merged_edit_cycle(
        &self,
        mutation: &BacklogMutation,
        candidate: &PatchedBacklog,
    ) -> Result<Option<String>, BacklogCoordinatorError> {
        if self.dependency_source != DependencySource::Merged
            || !matches!(
                mutation,
                BacklogMutation::InsertRow { .. }
                    | BacklogMutation::ReplaceRow { .. }
                    | BacklogMutation::UpdatePrerequisites { .. }
                    | BacklogMutation::Decompose { .. }
            )
        {
            return Ok(None);
        }

        // Scope the Stage 1 cache to this candidate: both rows and blockers can change on retry.
        let doc = parse_backlog_document(&candidate.body, Some(&self.repo))
            .map_err(BacklogPatchError::SchemaError)?;
        let mut resolver = self.prerequisite_resolver(mutation.issue_number());
        let native_edges = resolver.hydrate_cycle_edges(&doc).await?;
        Ok(doc.verify_acyclic(&native_edges).err())
    }

    fn prerequisite_resolver(&self, issue_number: u64) -> PrerequisiteResolver<'a, E> {
        PrerequisiteResolver::new(
            self.gh,
            &self.repo,
            &BacklogTarget::Issue {
                issue_number: self.backlog_issue_number,
            },
            self.telemetry,
            self.corr_for(Some(issue_number)),
        )
        .with_dependency_source(self.dependency_source)
    }

    async fn acquire_with_stage_recovery(
        &self,
        mutation: &BacklogMutation,
    ) -> Result<Option<BacklogLockLease>, BacklogCoordinatorError> {
        match self
            .lock_client
            .acquire(mutation.lock_purpose(), Some(mutation.issue_number()))
            .await
        {
            Ok(lease) => Ok(Some(lease)),
            Err(LockError::AcquireExhausted { .. }) => {
                // ADR 0004 Section 4: Stage 6 completion waits 10s and runs one final cycle.
                if matches!(mutation, BacklogMutation::Complete { .. }) {
                    self.lock_client
                        .runtime()
                        .sleep(Duration::from_secs(STAGE6_EXHAUSTION_RETRY_DELAY_SECS))
                        .await;
                    match self
                        .lock_client
                        .acquire(mutation.lock_purpose(), Some(mutation.issue_number()))
                        .await
                    {
                        Ok(lease) => Ok(Some(lease)),
                        Err(LockError::AcquireExhausted { .. }) => Ok(None),
                        Err(other) => Err(BacklogCoordinatorError::Lock(other)),
                    }
                } else {
                    Ok(None)
                }
            }
            Err(other) => Err(BacklogCoordinatorError::Lock(other)),
        }
    }

    async fn apply_mutation_inner(
        &self,
        active_lease: &mut Option<BacklogLockLease>,
        mutation: &BacklogMutation,
        prefetched_blocked_by: &mut HashMap<u64, Option<NativeBlockedBySnapshot>>,
    ) -> Result<BacklogMutationOutcome, BacklogCoordinatorError> {
        let max_fencing_restarts = self.lock_client.locks_config().max_acquire_attempts.max(1);
        let max_verify_retries = self.lock_client.locks_config().max_verify_retries;
        let verify_delay = Duration::from_millis(self.lock_client.locks_config().verify_delay_ms);
        let abort_schema_error = |err| {
            self.emit_schema_error(&err, Some(mutation.issue_number()));
            BacklogMutationOutcome::AbortedSchemaError(err)
        };

        let mut fencing_restarts: u32 = 0;
        let mut original_rescope: Option<PatchedBacklog> = None;
        let mut guarded_retry = None;
        let mut verify_attempt = 0;

        'write: loop {
            if let Some(guard) = self.handoff_guard
                && !guard.revalidate().await?
            {
                return Ok(stale_claim("handoff evidence changed under backlog lease"));
            }
            let current_body = if let Some(body) = guarded_retry.take() {
                body
            } else {
                self.gh
                    .get_issue_uncached(&self.repo, self.backlog_issue_number)
                    .await?
                    .0
                    .body
                    .unwrap_or_default()
            };
            let claim_limit = if let Some(guard) = self.claim_guard {
                let doc = match parse_backlog_document(&current_body, Some(&self.repo)) {
                    Ok(doc) => doc,
                    Err(err) => return Ok(abort_schema_error(err)),
                };
                let resolver = self.prerequisite_resolver(mutation.issue_number());
                let scan = crate::agent_adapter::scan_document(resolver, &doc).await?;
                let Some(limit) = guard
                    .revalidate(&scan, &BacklogOwners::from_document(&doc))
                    .await?
                else {
                    return Ok(stale_claim("selection changed under backlog lease"));
                };
                Some(limit)
            } else {
                self.claim_conwip_limit
            };
            let candidate = if let Some(original) = &original_rescope {
                // Rebuild on the new lease's body without accepting a new parent baseline.
                match original.retry_precondition(
                    &current_body,
                    Some(&self.repo),
                    mutation,
                    self.claim_conwip_limit,
                    self.dependency_source,
                ) {
                    ConflictPrecondition::Reapply(patch) => Ok(*patch),
                    ConflictPrecondition::HumanSuperseded { details } => {
                        self.emit_conflict_aborted(mutation, "human_superseded");
                        return self
                            .handle_human_superseded_fallback(mutation, details)
                            .await;
                    }
                    ConflictPrecondition::SchemaError(err) => {
                        Err(BacklogPatchError::SchemaError(err))
                    }
                    ConflictPrecondition::CanRetry { .. }
                    | ConflictPrecondition::ConwipCapReached { .. } => {
                        unreachable!("rescope retries require a structural patch")
                    }
                }
            } else {
                let complete_options = self
                    .build_complete_options(&current_body, mutation, &[], prefetched_blocked_by)
                    .await?;
                patch_backlog_body_with_complete_options(
                    &current_body,
                    Some(&self.repo),
                    mutation,
                    &[],
                    claim_limit,
                    &complete_options,
                )
            };
            let mut patched = match candidate {
                Ok(p) => p,
                Err(BacklogPatchError::SchemaError(err)) => return Ok(abort_schema_error(err)),
                Err(BacklogPatchError::HandoffChanged { .. }) => {
                    return Ok(stale_claim("handoff outcome or owner changed"));
                }
                Err(BacklogPatchError::MalformedTargetRow {
                    issue_number,
                    row_index,
                    raw_issue,
                    reason,
                }) => {
                    self.emit_row_malformed(row_index, &raw_issue, &reason, Some(issue_number));
                    return Ok(BacklogMutationOutcome::AbortedMalformedTargetRow {
                        issue_number,
                        reason,
                    });
                }
                Err(BacklogPatchError::RowNotFound { issue_number }) => {
                    return Ok(BacklogMutationOutcome::AbortedRowNotFound { issue_number });
                }
                Err(BacklogPatchError::AlreadyClaimed { current_owner, .. }) => {
                    let claim_rolled_back = self.rollback_claim_assignee_if_user(mutation).await?;
                    return Ok(BacklogMutationOutcome::AbortedAlreadyClaimed {
                        current_owner,
                        claim_rolled_back,
                    });
                }
                Err(BacklogPatchError::ConwipCapReached { active, max }) => {
                    let claim_rolled_back = self.rollback_claim_assignee_if_user(mutation).await?;
                    return Ok(BacklogMutationOutcome::AbortedConwipCapReached {
                        active,
                        max,
                        claim_rolled_back,
                    });
                }
                Err(BacklogPatchError::NotOwnedByAgent {
                    issue_number,
                    agent,
                    current_owner,
                }) => {
                    self.emit_not_owned(mutation, issue_number, &agent, current_owner.as_deref());
                    return Ok(BacklogMutationOutcome::AbortedNotOwned {
                        issue_number,
                        current_owner,
                    });
                }
                Err(other) => return Err(BacklogCoordinatorError::Patch(other)),
            };

            // Inside the lock and before pre-write fencing, re-verify live individual issue
            // eligibility and live open PRs for Stage 1 Tier 3 `Claim`.
            if let BacklogMutation::Claim {
                issue_number,
                agent,
            } = mutation
                && self.claim_guard.is_none()
                && let Err(reason) = self
                    .verify_in_lock_claim_eligibility(*issue_number, agent)
                    .await?
            {
                let claim_rolled_back = self.rollback_claim_assignee_if_user(mutation).await?;
                return Ok(BacklogMutationOutcome::AbortedIneligible {
                    reason,
                    claim_rolled_back,
                });
            }

            if matches!(
                mutation,
                BacklogMutation::Complete { .. } | BacklogMutation::ReconcileComplete { .. }
            ) {
                for (row_index, raw_issue, reason) in &patched.preserved_malformed_rows {
                    self.emit_row_malformed(
                        *row_index,
                        raw_issue,
                        reason,
                        Some(mutation.issue_number()),
                    );
                }
            }

            if let Some(details) = self.merged_edit_cycle(mutation, &patched).await? {
                return Err(BacklogPatchError::InvariantViolation(details).into());
            }

            if !patched.changed {
                self.emit_backlog_updated(mutation, 0);
                return Ok(BacklogMutationOutcome::Updated {
                    verify_retries: 0,
                    no_op: true,
                });
            }

            // Pre-write ownership and remaining-TTL fencing immediately before mutating GitHub.
            let lease_ref = active_lease
                .as_ref()
                .expect("active lease present before pre-write fencing");
            let fence = self
                .lock_client
                .verify_pre_write_fencing_with_date(lease_ref)
                .await;
            if let Some(guard) = self.claim_guard {
                match fence {
                    Ok((_, date)) if guard.permits_write(date) => {}
                    Ok(_) => return Ok(stale_claim("deferral age no longer verified")),
                    Err(LockError::OwnershipLost { .. } | LockError::InsufficientTtl { .. }) => {
                        return Ok(stale_claim("backlog lease lost or expiring"));
                    }
                    Err(err) => return Err(err.into()),
                }
            } else if let Err(err) = fence {
                match err {
                    LockError::OwnershipLost { .. } | LockError::InsufficientTtl { .. } => {
                        if let Some(old_lease) = active_lease.take() {
                            let _ = self.lock_client.release(old_lease).await;
                        }
                        if fencing_restarts + 1 < max_fencing_restarts {
                            fencing_restarts += 1;
                            match self
                                .lock_client
                                .acquire(mutation.lock_purpose(), Some(mutation.issue_number()))
                                .await
                            {
                                Ok(new_lease) => {
                                    *active_lease = Some(new_lease);
                                    if matches!(
                                        mutation,
                                        BacklogMutation::Decompose {
                                            disposition: ParentDisposition::RescopeParent { .. },
                                            ..
                                        }
                                    ) {
                                        original_rescope.get_or_insert(patched);
                                    }
                                    continue;
                                }
                                Err(LockError::AcquireExhausted { .. }) => {
                                    return self.handle_acquire_exhausted_fallback(mutation).await;
                                }
                                Err(other) => return Err(BacklogCoordinatorError::Lock(other)),
                            }
                        }
                        return self.handle_acquire_exhausted_fallback(mutation).await;
                    }
                    other => return Err(BacklogCoordinatorError::Lock(other)),
                }
            }

            // A lost PATCH response can still mean success. Settle and read
            // back under the lease; never let transport retries reuse a fence.
            let write_error = if self.claim_guard.is_some() || self.handoff_guard.is_some() {
                self.gh
                    .update_issue_body_once(&self.repo, self.backlog_issue_number, &patched.body)
                    .await
                    .err()
            } else {
                self.gh
                    .update_issue_body(&self.repo, self.backlog_issue_number, &patched.body)
                    .await?;
                None
            };

            // Semantic post-write verification and bounded concurrent human edit reconciliation.
            loop {
                self.lock_client.runtime().sleep(verify_delay).await;

                let (fresh_issue, _) = self
                    .gh
                    .get_issue_uncached(&self.repo, self.backlog_issue_number)
                    .await?;
                let fresh_body = fresh_issue.body.unwrap_or_default();

                let verification = patched.verify(
                    &fresh_body,
                    Some(&self.repo),
                    mutation,
                    self.dependency_source,
                );

                if self.handoff_guard.is_some() && verification != VerificationOutcome::Verified {
                    if let Some(error) = write_error {
                        return Err(error.into());
                    }
                    if verify_attempt >= max_verify_retries {
                        self.emit_verification_failed(mutation, verify_attempt);
                        return self
                            .handle_verification_failed_fallback(mutation, verify_attempt)
                            .await;
                    }
                    verify_attempt += 1;
                    self.emit_conflict_retrying(mutation, verify_attempt, &[]);
                    continue 'write;
                }
                // A preference retry is another fenced write of the *same*
                // decision. Rebuild the entire window, not just the target.
                if self.claim_guard.is_some() && verification != VerificationOutcome::Verified {
                    if let Some(error) = write_error {
                        return Err(error.into());
                    }
                    let doc = parse_backlog_document(&fresh_body, Some(&self.repo))
                        .map_err(BacklogPatchError::SchemaError)?;
                    let Some((_, _, target)) = doc.find_valid_row(mutation.issue_number()) else {
                        return Err(AgentPortError::Backlog(
                            "claim row missing or malformed after write".into(),
                        )
                        .into());
                    };
                    if target.owner.is_some() || verify_attempt >= max_verify_retries {
                        self.emit_verification_failed(mutation, verify_attempt);
                        return Err(AgentPortError::Backlog(
                            "claim not verified after write".into(),
                        )
                        .into());
                    }
                    verify_attempt += 1;
                    self.emit_conflict_retrying(mutation, verify_attempt, &[]);
                    guarded_retry = Some(fresh_body);
                    continue 'write;
                }
                match verification {
                    VerificationOutcome::Verified => {
                        self.emit_backlog_updated(mutation, verify_attempt);
                        return Ok(BacklogMutationOutcome::Updated {
                            verify_retries: verify_attempt,
                            no_op: false,
                        });
                    }
                    VerificationOutcome::SchemaError(schema_err) => {
                        self.emit_schema_error(&schema_err, Some(mutation.issue_number()));
                        self.emit_verification_failed(mutation, verify_attempt);
                        return self
                            .handle_verification_failed_fallback(mutation, verify_attempt)
                            .await;
                    }
                    VerificationOutcome::Failed { .. } => {
                        if verify_attempt >= max_verify_retries {
                            self.emit_verification_failed(mutation, verify_attempt);
                            return self
                                .handle_verification_failed_fallback(mutation, verify_attempt)
                                .await;
                        }

                        let mut retry_body = fresh_body;

                        // Complete any merged-mode hydration and patch computation BEFORE the
                        // final ownership/TTL fence so no network I/O runs between fencing and
                        // PATCH. When the lease must be re-acquired (including if it expired
                        // during live claim/prerequisite checks or dependent hydration), re-fetch
                        // the Backlog Issue uncached under the new lock, re-evaluate preconditions
                        // (including live issue eligibility, open PRs, and hybrid cycles for
                        // `Claim`), recompute the patch, and fence again immediately before writing.
                        let repatched = loop {
                            let candidate_repatched = match self
                                .evaluate_conflict_retry_preconditions(
                                    &retry_body,
                                    &patched,
                                    mutation,
                                    verify_attempt,
                                )
                                .await?
                            {
                                RetryPrecheck::Return(outcome) => return Ok(outcome),
                                RetryPrecheck::Reapply(patch) => *patch,
                                RetryPrecheck::CanRetry => {
                                    let retry_complete_options = self
                                        .build_complete_options(
                                            &retry_body,
                                            mutation,
                                            &patched.unblocked_dependent_issues,
                                            prefetched_blocked_by,
                                        )
                                        .await?;
                                    patch_backlog_body_with_complete_options(
                                        &retry_body,
                                        Some(&self.repo),
                                        mutation,
                                        &patched.unblocked_dependent_issues,
                                        self.claim_conwip_limit,
                                        &retry_complete_options,
                                    )?
                                }
                            };

                            let lease_ref = active_lease
                                .as_ref()
                                .expect("active lease present before conflict retry");
                            match self.lock_client.verify_pre_write_fencing(lease_ref).await {
                                Ok(_) => break Some(candidate_repatched),
                                Err(
                                    LockError::OwnershipLost { .. }
                                    | LockError::InsufficientTtl { .. },
                                ) => {
                                    if let Some(old_lease) = active_lease.take() {
                                        let _ = self.lock_client.release(old_lease).await;
                                    }
                                    if fencing_restarts + 1 >= max_fencing_restarts {
                                        return self
                                            .handle_acquire_exhausted_fallback(mutation)
                                            .await;
                                    }
                                    fencing_restarts += 1;
                                    match self
                                        .lock_client
                                        .acquire(
                                            mutation.lock_purpose(),
                                            Some(mutation.issue_number()),
                                        )
                                        .await
                                    {
                                        Ok(new_lease) => {
                                            *active_lease = Some(new_lease);
                                        }
                                        Err(LockError::AcquireExhausted { .. }) => {
                                            return self
                                                .handle_acquire_exhausted_fallback(mutation)
                                                .await;
                                        }
                                        Err(other) => {
                                            return Err(BacklogCoordinatorError::Lock(other));
                                        }
                                    }

                                    let (reacquired_issue, _) = self
                                        .gh
                                        .get_issue_uncached(&self.repo, self.backlog_issue_number)
                                        .await?;
                                    retry_body = reacquired_issue.body.unwrap_or_default();

                                    let reacquired_verification = patched.verify(
                                        &retry_body,
                                        Some(&self.repo),
                                        mutation,
                                        self.dependency_source,
                                    );
                                    match reacquired_verification {
                                        VerificationOutcome::Verified => {
                                            break None;
                                        }
                                        VerificationOutcome::SchemaError(schema_err) => {
                                            self.emit_schema_error(
                                                &schema_err,
                                                Some(mutation.issue_number()),
                                            );
                                            self.emit_verification_failed(mutation, verify_attempt);
                                            return self
                                                .handle_verification_failed_fallback(
                                                    mutation,
                                                    verify_attempt,
                                                )
                                                .await;
                                        }
                                        VerificationOutcome::Failed { .. } => {}
                                    }
                                }
                                Err(other) => return Err(BacklogCoordinatorError::Lock(other)),
                            }
                        };

                        let Some(repatched) = repatched else {
                            self.emit_backlog_updated(mutation, verify_attempt);
                            return Ok(BacklogMutationOutcome::Updated {
                                verify_retries: verify_attempt,
                                no_op: false,
                            });
                        };

                        patched
                            .expected_prerequisites
                            .extend(repatched.expected_prerequisites);
                        for issue in repatched.unblocked_dependent_issues {
                            if !patched.unblocked_dependent_issues.contains(&issue) {
                                patched.unblocked_dependent_issues.push(issue);
                            }
                        }
                        verify_attempt += 1;
                        self.emit_conflict_retrying(
                            mutation,
                            verify_attempt,
                            &repatched.reapplied_unblocked_issues,
                        );
                        self.gh
                            .update_issue_body(
                                &self.repo,
                                self.backlog_issue_number,
                                &repatched.body,
                            )
                            .await?;
                    }
                }
            }
        }
    }

    async fn evaluate_conflict_retry_preconditions(
        &self,
        body: &str,
        patch: &PatchedBacklog,
        mutation: &BacklogMutation,
        verify_attempt: u32,
    ) -> Result<RetryPrecheck, BacklogCoordinatorError> {
        let mut precondition = patch.retry_precondition(
            body,
            Some(&self.repo),
            mutation,
            self.claim_conwip_limit,
            self.dependency_source,
        );
        if let ConflictPrecondition::Reapply(candidate) = &precondition
            && let Some(details) = self.merged_edit_cycle(mutation, candidate).await?
        {
            precondition = ConflictPrecondition::HumanSuperseded { details };
        }
        match precondition {
            ConflictPrecondition::Reapply(candidate) => Ok(RetryPrecheck::Reapply(candidate)),
            ConflictPrecondition::SchemaError(schema_err) => {
                self.emit_schema_error(&schema_err, Some(mutation.issue_number()));
                self.emit_verification_failed(mutation, verify_attempt);
                Ok(RetryPrecheck::Return(
                    self.handle_verification_failed_fallback(mutation, verify_attempt)
                        .await?,
                ))
            }
            ConflictPrecondition::HumanSuperseded { details } => {
                self.emit_conflict_aborted(mutation, "human_superseded");
                Ok(RetryPrecheck::Return(
                    self.handle_human_superseded_fallback(mutation, details)
                        .await?,
                ))
            }
            ConflictPrecondition::ConwipCapReached { active, max } => {
                self.emit_conflict_aborted(mutation, "conwip_cap_reached");
                let claim_rolled_back = self.rollback_claim_assignee_if_user(mutation).await?;
                Ok(RetryPrecheck::Return(
                    BacklogMutationOutcome::AbortedConwipCapReached {
                        active,
                        max,
                        claim_rolled_back,
                    },
                ))
            }
            ConflictPrecondition::CanRetry { prerequisites } => {
                // For Stage 1 claim, ensure no new unsatisfied prerequisites were added and
                // re-verify live individual issue eligibility and open PRs before pre-write
                // fencing so any lease expiry during those lookups is caught before writing.
                if let BacklogMutation::Claim {
                    issue_number,
                    agent,
                } = mutation
                {
                    if !prerequisites.is_empty()
                        || self.dependency_source != DependencySource::Table
                    {
                        let doc = match parse_backlog_document(body, Some(&self.repo)) {
                            Ok(doc) => doc,
                            Err(schema_err) => {
                                self.emit_schema_error(&schema_err, Some(*issue_number));
                                self.emit_verification_failed(mutation, verify_attempt);
                                return Ok(RetryPrecheck::Return(
                                    self.handle_verification_failed_fallback(
                                        mutation,
                                        verify_attempt,
                                    )
                                    .await?,
                                ));
                            }
                        };
                        let mut resolver = self.prerequisite_resolver(*issue_number);
                        let status = match resolver
                            .evaluate_claim_retry_for_issue(&doc, *issue_number, &prerequisites)
                            .await
                        {
                            Ok(status) => status,
                            Err(err) => {
                                return Err(self
                                    .rollback_claim_assignee_on_error(*issue_number, agent, err)
                                    .await);
                            }
                        };
                        match status {
                            RowEligibilityStatus::Eligible => {}
                            RowEligibilityStatus::BlockedCycle { .. } => {
                                self.emit_conflict_aborted(mutation, "human_superseded");
                                return Ok(RetryPrecheck::Return(
                                    self.handle_human_superseded_fallback(
                                        mutation,
                                        format!("row #{issue_number} gained cyclic prerequisites"),
                                    )
                                    .await?,
                                ));
                            }
                            RowEligibilityStatus::BlockedOpen { .. }
                            | RowEligibilityStatus::BlockedAnomaly { .. } => {
                                self.emit_conflict_aborted(mutation, "human_superseded");
                                return Ok(RetryPrecheck::Return(
                                    self.handle_human_superseded_fallback(
                                        mutation,
                                        format!(
                                            "row #{issue_number} gained unsatisfied prerequisite(s)"
                                        ),
                                    )
                                    .await?,
                                ));
                            }
                        }
                    }

                    if let Err(reason) = self
                        .verify_in_lock_claim_eligibility(*issue_number, agent)
                        .await?
                    {
                        let claim_rolled_back =
                            self.rollback_claim_assignee_if_user(mutation).await?;
                        return Ok(RetryPrecheck::Return(
                            BacklogMutationOutcome::AbortedIneligible {
                                reason,
                                claim_rolled_back,
                            },
                        ));
                    }
                }
                Ok(RetryPrecheck::CanRetry)
            }
        }
    }

    async fn verify_in_lock_claim_eligibility(
        &self,
        issue_number: u64,
        agent: &str,
    ) -> Result<Result<(), String>, BacklogCoordinatorError> {
        let live_issue = match self.gh.get_issue_uncached(&self.repo, issue_number).await {
            Ok((issue, _)) => issue,
            Err(err) => {
                return Err(self
                    .rollback_claim_assignee_on_error(issue_number, agent, err)
                    .await);
            }
        };
        let agent_issue = crate::agent_adapter::map_issue(live_issue);
        if let Err(reason) = check_issue_eligible_for_in_lock_claim(&agent_issue, agent) {
            return Ok(Err(reason));
        }

        let open_prs = match self.gh.list_open_pull_requests(&self.repo).await {
            Ok((prs, _)) => prs,
            Err(err) => {
                return Err(self
                    .rollback_claim_assignee_on_error(issue_number, agent, err)
                    .await);
            }
        };
        let agent_prs: Vec<_> = open_prs
            .into_iter()
            .map(crate::agent_adapter::map_pr)
            .collect();
        if let Some(existing_pr) = self
            .find_open_linked_pr_verified(&agent_prs, issue_number)
            .await
        {
            return Ok(Err(format!(
                "open pull request #{} already links to issue #{issue_number}",
                existing_pr.number
            )));
        }

        Ok(Ok(()))
    }

    async fn find_open_linked_pr_verified<'b>(
        &self,
        open_prs: &'b [AgentPullRequest],
        issue_number: u64,
    ) -> Option<&'b AgentPullRequest> {
        let mut write_perm_cache: HashMap<String, bool> = HashMap::new();
        let backlog_issue = Some(self.backlog_issue_number);

        for pr in open_prs {
            if !pr.state.eq_ignore_ascii_case("open") {
                continue;
            }
            if extract_pr_linked_issues_without_trace(pr, &self.repo).contains(&issue_number) {
                return Some(pr);
            }
            if !pr.body.contains("fabrica:") {
                continue;
            }

            let pr_author = pr.author_marker_actor();
            let policy = if pr.is_fork
                && !self
                    .trusted_actor_policy
                    .is_in_trusted_pool(&pr_author.login)
                && pr_author.is_explicit_non_bot_user()
            {
                let normalized = pr_author
                    .login
                    .trim()
                    .trim_start_matches('@')
                    .to_ascii_lowercase();
                let has_write = if let Some(&cached) = write_perm_cache.get(&normalized) {
                    cached
                } else {
                    let live = self
                        .gh
                        .user_has_write_permission(&self.repo, &normalized)
                        .await
                        .unwrap_or(false);
                    write_perm_cache.insert(normalized.clone(), live);
                    live
                };
                if has_write {
                    self.trusted_actor_policy
                        .clone()
                        .with_write_authorized_logins([normalized])
                } else {
                    self.trusted_actor_policy.clone()
                }
            } else {
                self.trusted_actor_policy.clone()
            };

            if pr_links_issue(pr, issue_number, &self.repo, backlog_issue, &policy) {
                return Some(pr);
            }
        }
        None
    }

    async fn rollback_claim_assignee_on_error(
        &self,
        issue_number: u64,
        agent: &str,
        source: GhError,
    ) -> BacklogCoordinatorError {
        if !fabrica_core::diagnostics::is_bot_login(agent) {
            let agent_owned = agent.to_string();
            if let Err(rollback) = self
                .gh
                .remove_assignees(&self.repo, issue_number, std::slice::from_ref(&agent_owned))
                .await
            {
                return BacklogCoordinatorError::ClaimRollbackFailed {
                    issue_number,
                    source,
                    rollback,
                };
            }
        }
        BacklogCoordinatorError::Gh(source)
    }

    async fn handle_acquire_exhausted_fallback(
        &self,
        mutation: &BacklogMutation,
    ) -> Result<BacklogMutationOutcome, BacklogCoordinatorError> {
        match mutation {
            BacklogMutation::Claim {
                issue_number,
                agent,
            } => {
                if !fabrica_core::diagnostics::is_bot_login(agent) {
                    self.gh
                        .remove_assignees(&self.repo, *issue_number, std::slice::from_ref(agent))
                        .await?;
                }
                Ok(BacklogMutationOutcome::AcquireExhaustedClaimRolledBack)
            }
            BacklogMutation::UpdateOutcome { .. }
            | BacklogMutation::ReconcileHandoff { .. }
            | BacklogMutation::ReconcileComplete { .. }
            | BacklogMutation::InsertRow { .. }
            | BacklogMutation::ReplaceRow { .. }
            | BacklogMutation::UpdatePrerequisites { .. }
            | BacklogMutation::Decompose { .. } => {
                Ok(BacklogMutationOutcome::AcquireExhaustedProceeded)
            }
            BacklogMutation::Release { issue_number, .. } => {
                let note = format!(
                    "Note: Could not clear the Backlog Issue (#{}) `Owner` cell for #{issue_number} due to `refs/fabrica/locks/backlog` contention. Cleanup continued; please reconcile the backlog row if needed.",
                    self.backlog_issue_number
                );
                self.gh
                    .comment_issue(&self.repo, *issue_number, &note)
                    .await?;
                Ok(BacklogMutationOutcome::AcquireExhaustedNotedOnIssue)
            }
            BacklogMutation::Complete { issue_number } => {
                let note = format!(
                    "Note: Could not remove completed row #{issue_number} from Backlog Issue #{} due to sustained `refs/fabrica/locks/backlog` contention. Proceeding to cleanup; please remove the row manually if still present.",
                    self.backlog_issue_number
                );
                self.gh
                    .comment_issue(&self.repo, *issue_number, &note)
                    .await?;
                Ok(BacklogMutationOutcome::AcquireExhaustedNotedOnIssue)
            }
        }
    }

    async fn rollback_claim_assignee_if_user(
        &self,
        mutation: &BacklogMutation,
    ) -> Result<bool, BacklogCoordinatorError> {
        if let BacklogMutation::Claim {
            issue_number,
            agent,
        } = mutation
        {
            if !fabrica_core::diagnostics::is_bot_login(agent) {
                self.gh
                    .remove_assignees(&self.repo, *issue_number, std::slice::from_ref(agent))
                    .await?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    async fn handle_human_superseded_fallback(
        &self,
        mutation: &BacklogMutation,
        details: String,
    ) -> Result<BacklogMutationOutcome, BacklogCoordinatorError> {
        match mutation {
            BacklogMutation::Claim {
                issue_number,
                agent,
            } => {
                if !fabrica_core::diagnostics::is_bot_login(agent) {
                    self.gh
                        .remove_assignees(&self.repo, *issue_number, std::slice::from_ref(agent))
                        .await?;
                }
                Ok(BacklogMutationOutcome::ConflictAbortedHumanSuperseded {
                    details,
                    claim_rolled_back: true,
                })
            }
            _ => Ok(BacklogMutationOutcome::ConflictAbortedHumanSuperseded {
                details,
                claim_rolled_back: false,
            }),
        }
    }

    async fn handle_verification_failed_fallback(
        &self,
        mutation: &BacklogMutation,
        retries_attempted: u32,
    ) -> Result<BacklogMutationOutcome, BacklogCoordinatorError> {
        match mutation {
            BacklogMutation::Claim {
                issue_number,
                agent,
            } => {
                if !fabrica_core::diagnostics::is_bot_login(agent) {
                    self.gh
                        .remove_assignees(&self.repo, *issue_number, std::slice::from_ref(agent))
                        .await?;
                }
                Ok(BacklogMutationOutcome::VerificationFailedClaimRolledBack { retries_attempted })
            }
            BacklogMutation::UpdateOutcome { issue_number, .. }
            | BacklogMutation::Release { issue_number, .. } => {
                let note = format!(
                    "Note: Backlog Issue (#{}) `{}` update for #{issue_number} failed post-write verification after {retries_attempted} retry(ies) due to concurrent edits. Please reconcile the backlog row if needed.",
                    self.backlog_issue_number,
                    mutation.action_name()
                );
                self.gh
                    .comment_issue(&self.repo, *issue_number, &note)
                    .await?;
                Ok(BacklogMutationOutcome::VerificationFailedNotedOnIssue { retries_attempted })
            }
            BacklogMutation::Complete { issue_number } => {
                let note = format!(
                    "Note: Backlog Issue (#{}) cleanup for closed issue #{issue_number} encountered sustained concurrent edits and failed post-write verification after {retries_attempted} retry(ies). Proceeding to cleanup.",
                    self.backlog_issue_number
                );
                self.gh
                    .comment_issue(&self.repo, *issue_number, &note)
                    .await?;
                Ok(BacklogMutationOutcome::VerificationFailedNotedOnIssue { retries_attempted })
            }
            BacklogMutation::Decompose {
                issue_number,
                children,
                ..
            } => {
                let refs = children
                    .iter()
                    .map(|child| format!("#{}", child.issue_number))
                    .collect::<Vec<_>>()
                    .join(", ");
                let note = format!(
                    "Backlog Issue #{} decomposition of #{issue_number} failed verification after {retries_attempted} retry(ies). Please reconcile the table using the already-created children: {refs}.",
                    self.backlog_issue_number
                );
                self.gh
                    .comment_issue(&self.repo, *issue_number, &note)
                    .await?;
                Ok(BacklogMutationOutcome::VerificationFailedNotedOnIssue { retries_attempted })
            }
            BacklogMutation::ReconcileComplete { .. }
            | BacklogMutation::ReconcileHandoff { .. }
            | BacklogMutation::InsertRow { .. }
            | BacklogMutation::ReplaceRow { .. }
            | BacklogMutation::UpdatePrerequisites { .. } => {
                Ok(BacklogMutationOutcome::VerificationFailedProceeded { retries_attempted })
            }
        }
    }

    fn corr_for(&self, issue_number: Option<u64>) -> CorrelationContext {
        let mut corr = self.corr.clone();
        if issue_number.is_some() {
            corr.issue_number = issue_number;
        }
        corr
    }

    fn emit_schema_error(&self, err: &BacklogSchemaError, issue_number: Option<u64>) {
        let mut fields = Map::new();
        fields.insert(
            "backlog_issue".to_string(),
            json!(self.backlog_issue_number),
        );
        fields.insert("reason_code".to_string(), json!(err.reason_code()));
        fields.insert("details".to_string(), json!(err.details()));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Error,
            events::BACKLOG_SCHEMA_ERROR,
            &self.corr_for(issue_number),
            self.lock_client.runtime().now_utc(),
            fields,
        ));
    }

    fn emit_row_malformed(
        &self,
        row_index: usize,
        raw_issue: &str,
        reason: &RowMalformedReason,
        issue_number: Option<u64>,
    ) {
        let mut fields = Map::new();
        fields.insert(
            "backlog_issue".to_string(),
            json!(self.backlog_issue_number),
        );
        fields.insert("row_index".to_string(), json!(row_index));
        fields.insert("raw_issue".to_string(), json!(raw_issue));
        fields.insert("reason_code".to_string(), json!(reason.reason_code()));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::BACKLOG_ROW_MALFORMED,
            &self.corr_for(issue_number),
            self.lock_client.runtime().now_utc(),
            fields,
        ));
    }

    fn emit_backlog_updated(&self, mutation: &BacklogMutation, verify_retries: u32) {
        let mut fields = Map::new();
        fields.insert(
            "backlog_issue".to_string(),
            json!(self.backlog_issue_number),
        );
        fields.insert("action".to_string(), json!(mutation.action_name()));
        fields.insert("verify_retries".to_string(), json!(verify_retries));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Info,
            events::BACKLOG_UPDATED,
            &self.corr_for(Some(mutation.issue_number())),
            self.lock_client.runtime().now_utc(),
            fields,
        ));
    }

    fn emit_conflict_retrying(
        &self,
        mutation: &BacklogMutation,
        attempt: u32,
        reapplied_unblocked_issues: &[u64],
    ) {
        let mut fields = Map::new();
        fields.insert(
            "backlog_issue".to_string(),
            json!(self.backlog_issue_number),
        );
        fields.insert("action".to_string(), json!(mutation.action_name()));
        fields.insert("attempt".to_string(), json!(attempt));
        if !reapplied_unblocked_issues.is_empty() {
            fields.insert(
                "reapplied_unblocked_issues".to_string(),
                json!(reapplied_unblocked_issues),
            );
        }
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::BACKLOG_CONFLICT_RETRYING,
            &self.corr_for(Some(mutation.issue_number())),
            self.lock_client.runtime().now_utc(),
            fields,
        ));
    }

    fn emit_conflict_aborted(&self, mutation: &BacklogMutation, reason_code: &str) {
        let mut fields = Map::new();
        fields.insert(
            "backlog_issue".to_string(),
            json!(self.backlog_issue_number),
        );
        fields.insert("action".to_string(), json!(mutation.action_name()));
        fields.insert("reason_code".to_string(), json!(reason_code));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::BACKLOG_CONFLICT_ABORTED,
            &self.corr_for(Some(mutation.issue_number())),
            self.lock_client.runtime().now_utc(),
            fields,
        ));
    }

    fn emit_not_owned(
        &self,
        mutation: &BacklogMutation,
        issue_number: u64,
        expected_owner: &str,
        current_owner: Option<&str>,
    ) {
        let mut fields = Map::new();
        fields.insert(
            "backlog_issue".to_string(),
            json!(self.backlog_issue_number),
        );
        fields.insert("action".to_string(), json!(mutation.action_name()));
        fields.insert("expected_owner".to_string(), json!(expected_owner));
        fields.insert("current_owner".to_string(), json!(current_owner));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::BACKLOG_NOT_OWNED,
            &self.corr_for(Some(issue_number)),
            self.lock_client.runtime().now_utc(),
            fields,
        ));
    }

    fn emit_verification_failed(&self, mutation: &BacklogMutation, retries_attempted: u32) {
        let mut fields = Map::new();
        fields.insert(
            "backlog_issue".to_string(),
            json!(self.backlog_issue_number),
        );
        fields.insert("action".to_string(), json!(mutation.action_name()));
        fields.insert("retries_attempted".to_string(), json!(retries_attempted));
        self.telemetry.emit(LogRecord::new(
            LogLevel::Error,
            events::BACKLOG_VERIFICATION_FAILED,
            &self.corr_for(Some(mutation.issue_number())),
            self.lock_client.runtime().now_utc(),
            fields,
        ));
    }
}

/// Outcome of running [`sync_backlog_dependencies`] (ADR 0019 Section 7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncDependenciesOutcome {
    pub report: SyncDependenciesReport,
    /// `true` when the target GitHub host does not support native `blocked_by`.
    pub capability_unsupported: bool,
}

/// Idempotently backfills native GitHub `blocked_by` links from valid Markdown `Prerequisite`
/// entries in the central Backlog Issue without mutating Backlog Issue Markdown (ADR 0019 Section 7).
///
/// Defaults to dry-run (`apply == false`), reporting missing edges as
/// [`SyncDependencyStatus::WouldCreate`]. When `apply == true`, creates only missing valid
/// non-cyclic edges via [`GhClient::add_blocked_by`].
pub async fn sync_backlog_dependencies<E: GhExecutor>(
    gh: &GhClient<E>,
    repo: &str,
    backlog_issue_number: u64,
    apply: bool,
) -> SyncDependenciesOutcome {
    let dry_run = !apply;
    let error_outcome = |error: String, capability_unsupported: bool| SyncDependenciesOutcome {
        report: SyncDependenciesReport {
            ok: false,
            dry_run,
            repo: repo.to_string(),
            backlog_issue: Some(backlog_issue_number),
            malformed_rows_skipped: 0,
            edges: Vec::new(),
            summary: SyncDependenciesSummary::default(),
            error: Some(error),
        },
        capability_unsupported,
    };

    let caps = match gh.probe_work_graph_capabilities(repo).await {
        Ok(caps) => caps,
        Err(err) => {
            return error_outcome(
                format!("failed to probe native blocked_by capability on '{repo}': {err}"),
                false,
            );
        }
    };
    if !caps.blocked_by {
        return error_outcome(
            format!(
                "native GitHub blocked_by is unavailable on '{repo}' (owner_type={}): {}",
                caps.repo_owner_type.as_str(),
                caps.blocked_by_reason_or_default()
            ),
            true,
        );
    }

    let backlog_issue = match gh.get_issue(repo, backlog_issue_number).await {
        Ok(issue) => issue,
        Err(err) => {
            return error_outcome(
                format!("failed to fetch central Backlog Issue #{backlog_issue_number}: {err}"),
                false,
            );
        }
    };
    let body = backlog_issue.body.unwrap_or_default();
    let doc = match parse_backlog_document(&body, Some(repo)) {
        Ok(doc) => doc,
        Err(err) => {
            return error_outcome(
                format!("failed to parse Backlog Issue #{backlog_issue_number}: {err}"),
                false,
            );
        }
    };

    let mut edges = match plan_dependency_edges(gh, repo, &doc).await {
        Ok(edges) => edges,
        Err(err) => {
            return error_outcome(
                format!("failed to hydrate issue states and blockedBy relationships: {err}"),
                false,
            );
        }
    };
    if apply {
        apply_dependency_edges(gh, repo, &mut edges).await;
    }
    let summary = SyncDependenciesSummary::from_edges(&edges);
    SyncDependenciesOutcome {
        report: SyncDependenciesReport {
            ok: summary.failed == 0,
            dry_run,
            repo: repo.to_string(),
            backlog_issue: Some(backlog_issue_number),
            malformed_rows_skipped: doc.malformed_rows().count(),
            edges,
            summary,
            error: None,
        },
        capability_unsupported: false,
    }
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn plan_dependency_edges(
    gh: &GhClient<impl GhExecutor>,
    repo: &str,
    doc: &BacklogDocument,
) -> Result<Vec<SyncDependencyEdgeReport>, GhError> {
    let mut seen_edges: HashSet<(u64, u64)> = HashSet::new();
    let mut candidate_edges: Vec<(u64, u64)> = Vec::new();
    let mut all_issue_numbers: BTreeSet<u64> = BTreeSet::new();

    for (_, valid) in doc.valid_rows() {
        for &prereq in &valid.prerequisites {
            if seen_edges.insert((valid.issue_number, prereq)) {
                candidate_edges.push((valid.issue_number, prereq));
                all_issue_numbers.insert(valid.issue_number);
                all_issue_numbers.insert(prereq);
            }
        }
    }

    let numbers_vec: Vec<u64> = all_issue_numbers.into_iter().collect();
    let hydrated = gh.get_issue_states_batch(repo, &numbers_vec, true).await?;

    let mut existing_native_edges: HashSet<(u64, u64)> = HashSet::new();
    let mut unified_graph: HashMap<u64, BTreeSet<u64>> = HashMap::new();

    for (&issue_number, entry) in &hydrated {
        if let Some(snapshot) = &entry.blocked_by {
            for node in &snapshot.nodes {
                let same_repo = node
                    .repo_name_with_owner
                    .as_deref()
                    .is_none_or(|r| r.eq_ignore_ascii_case(repo));
                if same_repo {
                    existing_native_edges.insert((issue_number, node.number));
                    unified_graph
                        .entry(issue_number)
                        .or_default()
                        .insert(node.number);
                }
            }
        }
    }

    let is_existing_issue = |num: u64| -> bool {
        matches!(
            hydrated.get(&num).map(|e| &e.state),
            Some(LiveIssueState::Open | LiveIssueState::Closed { .. })
        )
    };

    for &(target, blocker) in &candidate_edges {
        if target != blocker && is_existing_issue(target) && is_existing_issue(blocker) {
            unified_graph.entry(target).or_default().insert(blocker);
        }
    }

    let mut edges = Vec::with_capacity(candidate_edges.len());

    for (target, blocker) in candidate_edges {
        if target == blocker {
            edges.push(SyncDependencyEdgeReport {
                issue_number: target,
                prerequisite_number: blocker,
                status: SyncDependencyStatus::Skipped,
                message: "self-referential prerequisite".to_string(),
            });
            continue;
        }

        match hydrated.get(&target).map(|e| &e.state) {
            Some(LiveIssueState::Missing) | None => {
                edges.push(SyncDependencyEdgeReport {
                    issue_number: target,
                    prerequisite_number: blocker,
                    status: SyncDependencyStatus::Skipped,
                    message: format!("target issue #{target} not found"),
                });
                continue;
            }
            Some(LiveIssueState::PullRequest) => {
                edges.push(SyncDependencyEdgeReport {
                    issue_number: target,
                    prerequisite_number: blocker,
                    status: SyncDependencyStatus::Skipped,
                    message: format!("target #{target} is a pull request, not an issue"),
                });
                continue;
            }
            Some(LiveIssueState::Open | LiveIssueState::Closed { .. }) => {}
        }

        match hydrated.get(&blocker).map(|e| &e.state) {
            Some(LiveIssueState::Missing) | None => {
                edges.push(SyncDependencyEdgeReport {
                    issue_number: target,
                    prerequisite_number: blocker,
                    status: SyncDependencyStatus::Skipped,
                    message: format!("prerequisite issue #{blocker} not found"),
                });
                continue;
            }
            Some(LiveIssueState::PullRequest) => {
                edges.push(SyncDependencyEdgeReport {
                    issue_number: target,
                    prerequisite_number: blocker,
                    status: SyncDependencyStatus::Skipped,
                    message: format!("prerequisite #{blocker} is a pull request, not an issue"),
                });
                continue;
            }
            Some(LiveIssueState::Open | LiveIssueState::Closed { .. }) => {}
        }

        if existing_native_edges.contains(&(target, blocker)) {
            edges.push(SyncDependencyEdgeReport {
                issue_number: target,
                prerequisite_number: blocker,
                status: SyncDependencyStatus::AlreadyExists,
                message: "native blocked_by link already exists".to_string(),
            });
            continue;
        }

        if graph_can_reach(&unified_graph, blocker, target) {
            edges.push(SyncDependencyEdgeReport {
                issue_number: target,
                prerequisite_number: blocker,
                status: SyncDependencyStatus::Skipped,
                message: "would participate in a dependency cycle".to_string(),
            });
            continue;
        }

        edges.push(SyncDependencyEdgeReport {
            issue_number: target,
            prerequisite_number: blocker,
            status: SyncDependencyStatus::WouldCreate,
            message: "would create native blocked_by link".to_string(),
        });
    }
    Ok(edges)
}

pub(crate) async fn apply_dependency_edges(
    gh: &GhClient<impl GhExecutor>,
    repo: &str,
    edges: &mut [SyncDependencyEdgeReport],
) {
    let mut blocker_ids = HashMap::new();
    for edge in edges {
        if edge.status != SyncDependencyStatus::WouldCreate {
            continue;
        }
        let (target, blocker) = (edge.issue_number, edge.prerequisite_number);
        let blocker_db_id = if let Some(&cached_id) = blocker_ids.get(&blocker) {
            cached_id
        } else {
            match gh.get_issue_uncached(repo, blocker).await {
                Ok((issue, _))
                    if issue.number == blocker
                        && issue.pull_request.is_none()
                        && let Some(id) = issue.id.filter(|id| *id > 0) =>
                {
                    blocker_ids.insert(blocker, id);
                    id
                }
                Ok(_) => {
                    edge.status = SyncDependencyStatus::Failed;
                    edge.message = format!(
                        "prerequisite issue #{blocker} response did not match an issue with a numeric database id"
                    );
                    continue;
                }
                Err(err) => {
                    edge.status = SyncDependencyStatus::Failed;
                    edge.message =
                        format!("failed to resolve database id for prerequisite #{blocker}: {err}");
                    continue;
                }
            }
        };

        (edge.status, edge.message) = match gh.add_blocked_by(repo, target, blocker_db_id).await {
            Ok(true) => (
                SyncDependencyStatus::Created,
                "created native blocked_by link".into(),
            ),
            Ok(false) => (
                SyncDependencyStatus::AlreadyExists,
                "native blocked_by link already exists".into(),
            ),
            Err(err) => (
                SyncDependencyStatus::Failed,
                format!("failed to create native blocked_by link: {err}"),
            ),
        };
    }
}

fn graph_can_reach(graph: &HashMap<u64, BTreeSet<u64>>, start: u64, goal: u64) -> bool {
    let mut visited = HashSet::new();
    let mut stack = vec![start];
    while let Some(node) = stack.pop() {
        if node == goal {
            return true;
        }
        if !visited.insert(node) {
            continue;
        }
        if let Some(neighbors) = graph.get(&node) {
            for &next in neighbors {
                if !visited.contains(&next) {
                    stack.push(next);
                }
            }
        }
    }
    false
}

/// Returns `true` when `snapshot` is missing, truncated, contains redacted private cross-repo
/// blockers, or contains any visible blocker that does not satisfy ADR 0004's
/// `CLOSED (COMPLETED | null)` rule (ADR 0019 Section 3).
fn has_unsatisfied_native_blockers(snapshot: Option<&NativeBlockedBySnapshot>) -> bool {
    let Some(snapshot) = snapshot else {
        return true;
    };
    if snapshot.has_next_page || snapshot.inaccessible_cross_repo_count() > 0 {
        return true;
    }
    snapshot.nodes.iter().any(|node| {
        evaluate_live_prerequisite_state(&node.state) != PrerequisiteStateEvaluation::Satisfied
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::GhCommandOutput;
    use chrono::{DateTime, TimeZone, Utc};
    use fabrica_core::backlog_lock::LockCommitMetadata;
    use fabrica_core::secret::SecretRedactor;
    use fabrica_core::telemetry::NoopMetricsSinkPort;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct RecordedCall {
        method: String,
        endpoint: String,
        body: Option<String>,
    }

    struct QueueExecutor {
        responses: Mutex<VecDeque<GhCommandOutput>>,
        calls: Mutex<Vec<RecordedCall>>,
    }

    impl QueueExecutor {
        fn new(responses: Vec<GhCommandOutput>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl GhExecutor for QueueExecutor {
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
                .find(|a| a.starts_with("/repos/") || a.as_str() == "/graphql")
                .cloned()
                .unwrap_or_default();
            let body = args
                .windows(2)
                .find(|w| w[0] == "--input")
                .and_then(|w| std::fs::read_to_string(&w[1]).ok());
            self.calls.lock().unwrap().push(RecordedCall {
                method,
                endpoint,
                body,
            });
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("queued mock response");
            std::future::ready(Ok(next))
        }
    }

    struct TestRuntime {
        now: DateTime<Utc>,
        sleeps_ms: Mutex<Vec<u64>>,
        counter: AtomicUsize,
    }

    impl TestRuntime {
        fn new(now: DateTime<Utc>) -> Self {
            Self {
                now,
                sleeps_ms: Mutex::new(Vec::new()),
                counter: AtomicUsize::new(1),
            }
        }

        fn sleeps(&self) -> Vec<u64> {
            self.sleeps_ms.lock().unwrap().clone()
        }
    }

    impl LockRuntime for TestRuntime {
        fn sleep(&self, duration: Duration) -> impl std::future::Future<Output = ()> + Send {
            self.sleeps_ms
                .lock()
                .unwrap()
                .push(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
            std::future::ready(())
        }
        fn next_jitter(&self) -> f64 {
            0.5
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

    fn issue_resp(number: u64, body_md: &str) -> GhCommandOutput {
        let json_body = json!({
            "number": number,
            "title": "Backlog",
            "body": body_md,
            "state": "open",
            "labels": [],
            "assignees": []
        })
        .to_string();
        http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", &json_body)
    }

    fn live_issue_resp(number: u64, labels: &[&str], assignees: &[&str]) -> GhCommandOutput {
        let json_body = json!({
            "number": number,
            "title": format!("Issue #{number}"),
            "body": "Body",
            "state": "open",
            "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
            "assignees": assignees.iter().map(|a| json!({"login": a})).collect::<Vec<_>>()
        })
        .to_string();
        http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", &json_body)
    }

    fn open_prs_resp(prs: &[serde_json::Value]) -> GhCommandOutput {
        let json_body = serde_json::Value::Array(prs.to_vec()).to_string();
        http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", &json_body)
    }

    fn closing_issues_resp(links: &[(u64, Option<u64>)]) -> GhCommandOutput {
        let mut repository = json!({});
        for (pr, issue) in links {
            let nodes: Vec<_> = issue
                .iter()
                .map(|n| {
                    json!({
                        "number": n, "repository": {"nameWithOwner": "example-org/example-repo"}
                    })
                })
                .collect();
            repository[format!("pr{pr}")] = json!({"closingIssuesReferences": {
                "totalCount": nodes.len(), "pageInfo": {"hasNextPage": false}, "nodes": nodes
            }});
        }
        let body = json!({"data": {"repository": repository}});
        http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            &body.to_string(),
        )
    }

    fn pr_json(
        number: u64,
        state: &str,
        head_ref: &str,
        body: &str,
        author: &str,
        labels: &[&str],
    ) -> serde_json::Value {
        json!({
            "number": number,
            "title": format!("PR #{number}"),
            "body": body,
            "state": state,
            "user": { "login": author },
            "head": { "ref": head_ref, "sha": "a".repeat(40) },
            "base": { "ref": "main", "sha": "b".repeat(40) },
            "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(),
            "assignees": []
        })
    }

    fn acquire_sequence(sha: &str) -> Vec<GhCommandOutput> {
        vec![
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                r#"{"commit":{"tree":{"sha":"tree-1"}}}"#,
            ),
            http_resp(
                201,
                "Created",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                &json!({"sha": sha, "message": "ok", "committer": {"date": "2026-12-10T18:30:00Z"}})
                    .to_string(),
            ),
            http_resp(201, "Created", "Thu, 10 Dec 2026 18:30:00 GMT", "{}"),
        ]
    }

    fn release_sequence(sha: &str) -> Vec<GhCommandOutput> {
        vec![
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:15 GMT",
                &json!({"object": {"sha": sha}}).to_string(),
            ),
            http_resp(204, "No Content", "Thu, 10 Dec 2026 18:30:15 GMT", ""),
        ]
    }

    fn corr() -> CorrelationContext {
        CorrelationContext {
            agent: "agent-alpha".to_string(),
            repo: "example-org/example-repo".to_string(),
            run_id: "run-1".to_string(),
            ..Default::default()
        }
    }

    const EDIT_BODY: &str = "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n\
                             |---|---|---|---|---|---|\n\
                             | 10 | #10 Dependent | | | Waiting | #9 |\n";
    const EDIT_DATE: &str = "Thu, 10 Dec 2026 18:30:10 GMT";

    fn rewrite_prerequisite() -> BacklogMutation {
        BacklogMutation::UpdatePrerequisites {
            old: 9,
            new: vec![11],
            targets: None,
        }
    }

    fn edit_graph(blocker_repo: &str) -> GhCommandOutput {
        let issue = |nodes: Vec<serde_json::Value>| {
            json!({
                "__typename": "Issue", "state": "OPEN",
                "blockedBy": {
                    "totalCount": nodes.len(), "pageInfo": {"hasNextPage": false}, "nodes": nodes
                }
            })
        };
        let graph = json!({"data": {"repository": {
            "i10": issue(vec![]),
            "i11": issue(vec![
                json!({"number": 10, "state": "OPEN", "repository": {"nameWithOwner": blocker_repo}}),
                json!({"number": 12, "state": "OPEN", "repository": {"nameWithOwner": "example-org/example-repo"}})
            ]),
            "i12": issue(vec![])
        }}});
        http_resp(200, "OK", EDIT_DATE, &graph.to_string())
    }

    fn blocker_graph(issue: u64, blockers: &[u64]) -> GhCommandOutput {
        let nodes: Vec<_> = blockers
            .iter()
            .map(|number| {
                json!({
                    "number": number, "state": "OPEN",
                    "repository": {"nameWithOwner": "Example-Org/Example-Repo"}
                })
            })
            .collect();
        let graph = json!({"data": {"repository": {
            format!("i{issue}"): {
                "__typename": "Issue", "state": "OPEN",
                "blockedBy": {
                    "totalCount": nodes.len(), "pageInfo": {"hasNextPage": false}, "nodes": nodes
                }
            }
        }}});
        http_resp(200, "OK", EDIT_DATE, &graph.to_string())
    }

    async fn run_structural_edit(
        source: DependencySource,
        mutation: &BacklogMutation,
        responses: Vec<GhCommandOutput>,
    ) -> (
        Result<BacklogMutationOutcome, BacklogCoordinatorError>,
        Vec<RecordedCall>,
    ) {
        run_structural_edit_with_attempts(source, mutation, responses, 1).await
    }

    async fn run_structural_edit_with_attempts(
        source: DependencySource,
        mutation: &BacklogMutation,
        responses: Vec<GhCommandOutput>,
        max_acquire_attempts: u32,
    ) -> (
        Result<BacklogMutationOutcome, BacklogCoordinatorError>,
        Vec<RecordedCall>,
    ) {
        let gh =
            GhClient::with_executor(QueueExecutor::new(responses), None, SecretRedactor::new())
                .without_sleep();
        let sink = RecordingSink::new();
        let coordinator = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".into()),
            LocksConfig {
                max_acquire_attempts,
                ..LocksConfig::default()
            },
            "agent-alpha",
            "run-1",
            &sink,
            &NoopMetricsSinkPort,
            corr(),
            TestRuntime::new(Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap()),
        )
        .with_dependency_source(source);
        let result = coordinator.apply_mutation(mutation).await;
        (result, gh.executor_for_test().calls())
    }

    #[tokio::test]
    async fn structural_edits_reject_hybrid_cycles_in_the_candidate_before_patch() {
        use fabrica_core::backlog::{InsertPosition, NewBacklogRow, ParentDisposition};
        let child = NewBacklogRow {
            issue_number: 11,
            title: "Child".into(),
            subsystems: vec![],
            outcome: "Open".into(),
            prerequisites: vec![],
        };
        let parent = "| 9 | #9 Parent | | | Open | None |\n";
        let owned = EDIT_BODY.replace("| | Waiting", "| @other | Waiting");
        for (body, mutation) in [
            (EDIT_BODY.to_owned(), rewrite_prerequisite()),
            // Owned #10 gains a prerequisite on #11, which has no row of its own.
            (owned.clone(), rewrite_prerequisite()),
            (
                owned.replace("#9", "#11"),
                BacklogMutation::InsertRow {
                    position: InsertPosition::EndOfTable,
                    row: child.clone(),
                },
            ),
            (
                owned.replace("#9", "#11") + parent,
                BacklogMutation::ReplaceRow {
                    issue_number: 9,
                    agent: "agent-alpha".into(),
                    children: vec![child.clone()],
                },
            ),
            (
                format!("{EDIT_BODY}{parent}"),
                BacklogMutation::Decompose {
                    issue_number: 9,
                    agent: "agent-alpha".into(),
                    children: vec![child],
                    disposition: ParentDisposition::ReplaceWithChildren,
                    downstream: [(10, vec![11])].into(),
                },
            ),
        ] {
            let mut responses = acquire_sequence("lock-1");
            responses.extend([
                issue_resp(1, &body),
                edit_graph("Example-Org/Example-Repo"),
                blocker_graph(12, &[]),
            ]);
            responses.extend(release_sequence("lock-1"));
            let (result, calls) =
                run_structural_edit(DependencySource::Merged, &mutation, responses).await;
            assert!(
                matches!(
                    result,
                    Err(BacklogCoordinatorError::Patch(BacklogPatchError::InvariantViolation(ref details)))
                        if details.contains("prerequisite cycle")
                ),
                "{mutation:?}: {result:?}"
            );
            assert!(!calls.iter().any(|c| c.method == "PATCH"));
            assert_eq!(calls.last().unwrap().method, "DELETE");
            let query = calls.iter().find(|c| c.endpoint == "/graphql").unwrap();
            let body = query.body.as_deref().unwrap();
            assert!(body.contains("i10:") && body.contains("i11:") && !body.contains("i9:"));
        }
    }

    #[tokio::test]
    async fn structural_edit_rejects_off_table_cycle_before_initial_or_retry_patch() {
        for retry in [false, true] {
            let mut responses = acquire_sequence("lock-1");
            responses.extend([
                issue_resp(1, EDIT_BODY),
                edit_graph("other-org/example-repo"),
            ]);
            if retry {
                responses.extend([
                    blocker_graph(12, &[]),
                    http_resp(200, "OK", EDIT_DATE, r#"{"object":{"sha":"lock-1"}}"#),
                    http_resp(200, "OK", EDIT_DATE, "{}"),
                    issue_resp(1, EDIT_BODY),
                    edit_graph("other-org/example-repo"),
                ]);
            }
            // Only the second native hop closes the candidate's #10 -> #11 table edge.
            responses.push(blocker_graph(12, &[10]));
            responses.extend(release_sequence("lock-1"));
            let (result, calls) =
                run_structural_edit(DependencySource::Merged, &rewrite_prerequisite(), responses)
                    .await;
            let details = match (retry, result) {
                (
                    false,
                    Err(BacklogCoordinatorError::Patch(BacklogPatchError::InvariantViolation(
                        details,
                    ))),
                )
                | (
                    true,
                    Ok(BacklogMutationOutcome::ConflictAbortedHumanSuperseded { details, .. }),
                ) => details,
                (_, other) => panic!("unexpected cycle result: {other:?}"),
            };
            assert!(details.contains("[10, 11, 12, 10]"), "{details}");
            assert_eq!(patched_bodies(&calls).len(), usize::from(retry));
            assert_eq!(calls.last().unwrap().method, "DELETE");
        }
    }

    #[tokio::test]
    async fn structural_edit_retry_rechecks_changed_native_edges_and_new_dependents() {
        for (fresh, graph) in [
            // Same issue numbers, but #11 is now blocked by local #10.
            (EDIT_BODY.to_owned(), edit_graph("example-org/example-repo")),
            // A new owner must not hide the off-table #11 -> #10 blocker on retry.
            (
                EDIT_BODY.replace("| | Waiting", "| @other | Waiting"),
                edit_graph("example-org/example-repo"),
            ),
            // Same blockers, but the retry would rewrite new row #12 to depend on #11.
            (
                format!("{EDIT_BODY}| 12 | #12 Added | | | Waiting | #9 |\n"),
                edit_graph("other-org/example-repo"),
            ),
        ] {
            let mut responses = acquire_sequence("lock-1");
            responses.extend([
                issue_resp(1, EDIT_BODY),
                edit_graph("other-org/example-repo"),
                blocker_graph(12, &[]),
                http_resp(200, "OK", EDIT_DATE, r#"{"object":{"sha":"lock-1"}}"#),
                http_resp(200, "OK", EDIT_DATE, "{}"),
                issue_resp(1, &fresh),
                graph,
            ]);
            if !fresh.contains("#12") {
                responses.push(blocker_graph(12, &[]));
            }
            responses.extend(release_sequence("lock-1"));
            let (result, calls) =
                run_structural_edit(DependencySource::Merged, &rewrite_prerequisite(), responses)
                    .await;
            assert!(
                matches!(
                    result,
                    Ok(BacklogMutationOutcome::ConflictAbortedHumanSuperseded { ref details, .. })
                        if details.contains("prerequisite cycle")
                ),
                "{result:?}"
            );
            let queries: Vec<_> = calls.iter().filter(|c| c.endpoint == "/graphql").collect();
            assert_eq!(queries.len(), if fresh.contains("#12") { 3 } else { 4 });
            assert_eq!(
                queries[2].body.as_deref().unwrap().contains("i12:"),
                fresh.contains("#12")
            );
            assert_eq!(calls.iter().filter(|c| c.method == "PATCH").count(), 1);
            assert_eq!(calls.last().unwrap().method, "DELETE");
        }
    }

    #[tokio::test]
    async fn structural_edit_allows_acyclic_merged_graph_and_skips_reads_in_other_modes() {
        for source in [
            DependencySource::Table,
            DependencySource::Native,
            DependencySource::Merged,
        ] {
            let mut responses = acquire_sequence("lock-1");
            responses.push(issue_resp(1, EDIT_BODY));
            if source == DependencySource::Merged {
                responses.push(edit_graph("other-org/example-repo"));
                responses.push(blocker_graph(12, &[]));
            }
            responses.extend([
                http_resp(200, "OK", EDIT_DATE, r#"{"object":{"sha":"lock-1"}}"#),
                http_resp(200, "OK", EDIT_DATE, "{}"),
                issue_resp(1, &EDIT_BODY.replace("#9", "#11")),
            ]);
            responses.extend(release_sequence("lock-1"));
            let (result, calls) =
                run_structural_edit(source, &rewrite_prerequisite(), responses).await;
            assert_eq!(
                result.unwrap(),
                BacklogMutationOutcome::Updated {
                    verify_retries: 0,
                    no_op: false
                }
            );
            assert_eq!(
                calls.iter().filter(|c| c.endpoint == "/graphql").count(),
                2 * usize::from(source == DependencySource::Merged)
            );
            if source == DependencySource::Merged {
                let patch = calls.iter().position(|c| c.method == "PATCH").unwrap();
                let query = calls[patch - 2].body.as_deref().unwrap();
                assert!(
                    query.contains("i12:") && !query.contains("i10:") && !query.contains("i11:")
                );
                assert!(
                    calls[patch - 1]
                        .endpoint
                        .ends_with("/git/ref/fabrica/locks/backlog")
                );
            }
            assert_eq!(calls.iter().filter(|c| c.method == "PATCH").count(), 1);
        }
    }

    #[tokio::test]
    async fn structural_edit_aborts_on_incomplete_off_table_graph() {
        let missing = http_resp(
            200,
            "OK",
            EDIT_DATE,
            r#"{"data":{"repository":{"i12":null}}}"#,
        );
        let wide = blocker_graph(12, &(13..=1013).collect::<Vec<_>>());
        let deep = (12..43).map(|n| blocker_graph(n, &[n + 1])).collect();
        for (extra_reads, reason) in [
            (vec![missing], "unreadable local blocker #12"),
            (vec![wide], "distinct issues"),
            (deep, "hydration rounds"),
        ] {
            let mut responses = acquire_sequence("lock-1");
            responses.extend([
                issue_resp(1, EDIT_BODY),
                edit_graph("other-org/example-repo"),
            ]);
            let expected_reads = 1 + extra_reads.len();
            responses.extend(extra_reads);
            responses.extend(release_sequence("lock-1"));
            let (result, calls) =
                run_structural_edit(DependencySource::Merged, &rewrite_prerequisite(), responses)
                    .await;
            assert!(
                matches!(&result, Err(BacklogCoordinatorError::Gh(error)) if error.to_string().contains(reason)),
                "{result:?}"
            );
            assert_eq!(
                calls.iter().filter(|c| c.endpoint == "/graphql").count(),
                expected_reads
            );
            assert!(!calls.iter().any(|c| c.method == "PATCH"));
            assert_eq!(calls.last().unwrap().method, "DELETE");
        }
    }

    #[tokio::test]
    async fn structural_edit_stops_on_failed_native_read_or_lease_loss_after_hydration() {
        let mut responses = acquire_sequence("lock-1");
        responses.extend([
            issue_resp(1, EDIT_BODY),
            edit_graph("other-org/example-repo"),
            http_resp(
                200,
                "OK",
                EDIT_DATE,
                r#"{"errors":[{"type":"FORBIDDEN","message":"denied"}]}"#,
            ),
        ]);
        responses.extend(release_sequence("lock-1"));
        let (result, calls) =
            run_structural_edit(DependencySource::Merged, &rewrite_prerequisite(), responses).await;
        assert!(matches!(
            result,
            Err(BacklogCoordinatorError::Gh(GhError::ApiStatus {
                status_code: 403,
                ..
            }))
        ));
        assert!(!calls.iter().any(|c| c.method == "PATCH"));
        assert_eq!(calls.last().unwrap().method, "DELETE");

        let mut responses = acquire_sequence("lock-1");
        let lost = || http_resp(200, "OK", EDIT_DATE, r#"{"object":{"sha":"other"}}"#);
        responses.extend([
            issue_resp(1, EDIT_BODY),
            edit_graph("other-org/example-repo"),
            blocker_graph(12, &[]),
            lost(),
            lost(),
        ]);
        let (result, calls) =
            run_structural_edit(DependencySource::Merged, &rewrite_prerequisite(), responses).await;
        assert_eq!(
            result.unwrap(),
            BacklogMutationOutcome::AcquireExhaustedProceeded
        );
        assert_eq!(calls[5].endpoint, "/graphql");
        assert!(
            !calls
                .iter()
                .any(|c| matches!(c.method.as_str(), "PATCH" | "DELETE"))
        );
    }

    #[tokio::test]
    async fn rejects_parent_edits_on_behalf_of_another_agent_before_acquiring() {
        let gh = GhClient::with_executor(QueueExecutor::new(vec![]), None, SecretRedactor::new());
        let sink = RecordingSink::new();
        let coordinator = BacklogCoordinator::new(
            &gh,
            "example-org/example-repo",
            1,
            None,
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &NoopMetricsSinkPort,
            corr(),
        );
        let edit = BacklogMutation::ReplaceRow {
            issue_number: 9,
            agent: "other".into(),
            children: vec![],
        };
        assert!(matches!(
            coordinator.apply_mutation(&edit).await,
            Err(BacklogCoordinatorError::HolderMismatch)
        ));
        assert!(gh.executor_for_test().calls().is_empty());
    }

    const RESCOPE_PARENT: &str = "| 9 | #9 Parent | | @agent-alpha | Open | #8 |\n";

    fn patched_bodies(calls: &[RecordedCall]) -> Vec<serde_json::Value> {
        calls
            .iter()
            .filter(|c| c.method == "PATCH")
            .map(|c| {
                let payload: serde_json::Value =
                    serde_json::from_str(c.body.as_deref().unwrap()).unwrap();
                payload["body"].clone()
            })
            .collect()
    }

    fn rescope(blockers: &[u64], first_child_refs: &[u64]) -> BacklogMutation {
        use fabrica_core::backlog::{NewBacklogRow, ParentDisposition};
        let child = |issue_number, prerequisites| NewBacklogRow {
            issue_number,
            title: "Child".into(),
            subsystems: vec![],
            outcome: "Open".into(),
            prerequisites,
        };
        BacklogMutation::Decompose {
            issue_number: 9,
            agent: "agent-alpha".into(),
            children: vec![child(11, first_child_refs.to_vec()), child(12, vec![])],
            disposition: ParentDisposition::RescopeParent {
                outcome: "Narrowed".into(),
                child_prerequisites: blockers.to_vec(),
            },
            downstream: [(10, vec![9, 12])].into(),
        }
    }

    #[tokio::test]
    async fn rescope_rejects_invalid_children_and_table_or_merged_cycles_before_writing() {
        let initial = format!("{EDIT_BODY}{RESCOPE_PARENT}");
        let mut targets_parent = rescope(&[], &[]);
        if let BacklogMutation::Decompose { downstream, .. } = &mut targets_parent {
            downstream.insert(9, vec![11]);
        }
        for (mutation, hybrid) in [
            (targets_parent, false),
            (rescope(&[8], &[]), false),
            (rescope(&[11], &[9]), false),
            (rescope(&[11], &[10]), false),
            // Native #11 -> #10 closes #10 -> #9 -> #11.
            (rescope(&[11], &[]), true),
        ] {
            let mut responses = acquire_sequence("lock-1");
            responses.push(issue_resp(1, &initial));
            if hybrid {
                responses.push(edit_graph("example-org/example-repo"));
            }
            responses.extend(release_sequence("lock-1"));
            let (result, calls) =
                run_structural_edit(DependencySource::Merged, &mutation, responses).await;
            assert!(
                matches!(
                    result,
                    Err(BacklogCoordinatorError::Patch(
                        BacklogPatchError::InvariantViolation(_)
                    ))
                ),
                "{mutation:?}: {result:?}"
            );
            assert!(!calls.iter().any(|c| c.method == "PATCH"));
            assert_eq!(calls.last().unwrap().method, "DELETE");
        }
    }

    #[tokio::test]
    async fn rescope_rechecks_parent_after_pre_write_lease_loss() {
        let initial = format!("{EDIT_BODY}{RESCOPE_PARENT}").replace("#8", "#8, #7");
        let unrelated = initial.replace("Waiting", "Human").replace("#8, #7", "7;8");
        let applied = EDIT_BODY.replace("Waiting | #9", "Human | #9, #12")
            + "| 9 | #9 Parent | | @agent-alpha | Narrowed | #7, #8, #11 |\n\
               | 11 | #11 Child | | | Open | None |\n\
               | 12 | #12 Child | | | Open | None |\n";
        let lost = || http_resp(200, "OK", EDIT_DATE, r#"{"object":{"sha":"other"}}"#);
        for fresh in [
            unrelated.clone(),
            initial.replace("Open", "Needs clarification"),
            initial.replace("@agent-alpha", ""),
            initial.replace("@agent-alpha", "@other"),
            initial.replace("#8, #7", "#8"),
        ] {
            let mut responses = acquire_sequence("lock-1");
            responses.extend([
                issue_resp(1, &initial),
                edit_graph("other-org/example-repo"),
                lost(),
                lost(),
            ]);
            // The default branch tree is cached across acquisitions.
            responses.extend(acquire_sequence("lock-2").into_iter().skip(1));
            responses.push(issue_resp(1, &fresh));
            if fresh == unrelated {
                responses.extend([
                    edit_graph("other-org/example-repo"),
                    http_resp(200, "OK", EDIT_DATE, r#"{"object":{"sha":"lock-2"}}"#),
                    http_resp(200, "OK", EDIT_DATE, "{}"),
                    issue_resp(1, &applied),
                ]);
            }
            responses.extend(release_sequence("lock-2"));
            let (result, calls) = run_structural_edit_with_attempts(
                DependencySource::Merged,
                &rescope(&[11], &[]),
                responses,
                2,
            )
            .await;
            if fresh == unrelated {
                assert_eq!(
                    result.unwrap(),
                    BacklogMutationOutcome::Updated {
                        verify_retries: 0,
                        no_op: false,
                    }
                );
                assert_eq!(patched_bodies(&calls), [json!(applied)]);
                let patch = calls.iter().position(|c| c.method == "PATCH").unwrap();
                assert_eq!(calls[patch - 2].endpoint, "/graphql");
                assert_eq!(calls[patch - 1].method, "GET");
                assert!(
                    calls[patch - 1]
                        .endpoint
                        .ends_with("/git/ref/fabrica/locks/backlog")
                );
            } else {
                assert!(
                    matches!(
                        result,
                        Ok(BacklogMutationOutcome::ConflictAbortedHumanSuperseded { .. })
                    ),
                    "{fresh}: {result:?}"
                );
                assert!(!calls.iter().any(|c| c.method == "PATCH"));
            }
            assert_eq!(calls.last().unwrap().method, "DELETE");
        }
    }

    #[tokio::test]
    async fn rescope_writes_one_patch_and_retries_only_unchanged_parent_preconditions() {
        let initial = format!("{EDIT_BODY}{RESCOPE_PARENT}");
        let applied = EDIT_BODY.replace("Waiting | #9", "Waiting | #9, #12")
            + "| 9 | #9 Parent | | @agent-alpha | Narrowed | #8, #11 |\n\
               | 11 | #11 Child | | | Open | None |\n\
               | 12 | #12 Child | | | Open | None |\n";
        let mutation = rescope(&[11], &[]);
        let fence = || http_resp(200, "OK", EDIT_DATE, r#"{"object":{"sha":"lock-1"}}"#);
        for (fresh, retries) in [
            (applied.clone(), Some(0)),
            (initial.replace("Waiting", "Human"), Some(1)),
            (applied.replace("#8, #11", "#8"), None),
            (initial.replace("#8", "#7"), None),
            (initial.replace("Open", "Human"), None),
            (initial.replace("@agent-alpha", ""), None),
            (initial.clone(), None),
        ] {
            let mut responses = acquire_sequence("lock-1");
            responses.extend([
                issue_resp(1, &initial),
                edit_graph("other-org/example-repo"),
                fence(),
                http_resp(200, "OK", EDIT_DATE, "{}"),
                issue_resp(1, &fresh),
            ]);
            let retried = applied.replace("Waiting", "Human");
            if retries == Some(1) {
                responses.extend([
                    edit_graph("other-org/example-repo"),
                    fence(),
                    http_resp(200, "OK", EDIT_DATE, "{}"),
                    issue_resp(1, &retried),
                ]);
            } else if fresh == initial {
                // The table reverted, but a new native edge would close a cycle on retry.
                responses.push(edit_graph("example-org/example-repo"));
            }
            responses.extend(release_sequence("lock-1"));
            let (result, calls) =
                run_structural_edit(DependencySource::Merged, &mutation, responses).await;
            let patches = patched_bodies(&calls);
            if let Some(verify_retries) = retries {
                assert_eq!(
                    result.unwrap(),
                    BacklogMutationOutcome::Updated {
                        verify_retries,
                        no_op: false,
                    }
                );
            } else {
                assert!(matches!(
                    result,
                    Ok(BacklogMutationOutcome::ConflictAbortedHumanSuperseded { .. })
                ));
            }
            if retries == Some(1) {
                assert_eq!(patches, [json!(applied), json!(retried)]);
            } else {
                assert_eq!(patches, [json!(applied)]);
            }
            assert_eq!(calls.last().unwrap().method, "DELETE");
        }
    }

    #[tokio::test]
    async fn decompose_retries_the_entire_edit_or_aborts_if_superseded() {
        use fabrica_core::backlog::{NewBacklogRow, ParentDisposition};
        let initial = "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n\
                       |---|---|---|---|---|---|\n\
                       | 9 | #9 Parent | | | Open | None |\n\
                       | 10 | #10 Dependent | | | Waiting | #9, #8 |\n";
        let applied = initial
            .replace("9 | #9 Parent", "11 | #11 Child")
            .replace("#9, #8", "#11, #8");
        let mutation = BacklogMutation::Decompose {
            issue_number: 9,
            agent: "agent-alpha".into(),
            children: vec![NewBacklogRow {
                issue_number: 11,
                title: "Child".into(),
                subsystems: vec![],
                outcome: "Open".into(),
                prerequisites: vec![],
            }],
            disposition: ParentDisposition::ReplaceWithChildren,
            downstream: [(10, vec![11])].into(),
        };
        let date = "Thu, 10 Dec 2026 18:30:10 GMT";
        let fence = || http_resp(200, "OK", date, r#"{"object":{"sha":"lock-1"}}"#);
        for (fresh, retry, budget) in [
            (initial.replace("Waiting", "Human"), true, 1),
            (initial.replace("| | Open", "| @other | Open"), false, 1),
            (applied.replace("#11, #8", "#9, #8"), false, 1),
            (initial.replace("#9, #8", "#7"), false, 1),
            (
                initial
                    .replace("#9, #8", "#9, #8, #11")
                    .replace("| 10 |", "| 11 | #11 Human | | | Open | None |\n| 10 |"),
                false,
                1,
            ),
            (initial.to_string(), false, 0),
        ] {
            let mut responses = acquire_sequence("lock-1");
            responses.extend([
                issue_resp(1, initial),
                fence(),
                http_resp(200, "OK", date, "{}"),
                issue_resp(1, &fresh),
            ]);
            if retry {
                responses.extend([
                    fence(),
                    http_resp(200, "OK", date, "{}"),
                    issue_resp(1, &applied.replace("Waiting", "Human")),
                ]);
            } else if budget == 0 {
                responses.push(http_resp(201, "Created", date, "{}"));
            }
            responses.extend(release_sequence("lock-1"));
            let gh =
                GhClient::with_executor(QueueExecutor::new(responses), None, SecretRedactor::new())
                    .without_sleep();
            let sink = RecordingSink::new();
            let coordinator = BacklogCoordinator::with_runtime(
                &gh,
                "example-org/example-repo",
                1,
                Some("main".into()),
                LocksConfig {
                    max_verify_retries: budget,
                    ..LocksConfig::default()
                },
                "agent-alpha",
                "run-1",
                &sink,
                &NoopMetricsSinkPort,
                corr(),
                TestRuntime::new(Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap()),
            );
            let outcome = coordinator.apply_mutation(&mutation).await.unwrap();
            let calls = gh.executor_for_test().calls();
            assert!(
                calls[1]
                    .body
                    .as_deref()
                    .unwrap()
                    .contains("purpose: decompose")
            );
            assert_eq!(calls.last().unwrap().method, "DELETE");
            let patches = patched_bodies(&calls);
            if retry {
                assert_eq!(
                    outcome,
                    BacklogMutationOutcome::Updated {
                        verify_retries: 1,
                        no_op: false
                    }
                );
                assert_eq!(
                    patches,
                    [json!(applied), json!(applied.replace("Waiting", "Human"))]
                );
            } else if budget == 0 {
                assert_eq!(
                    outcome,
                    BacklogMutationOutcome::VerificationFailedNotedOnIssue {
                        retries_attempted: 0
                    }
                );
                assert_eq!(patches, [json!(applied)]);
                let note = calls
                    .iter()
                    .find(|c| c.endpoint.ends_with("/issues/9/comments"))
                    .unwrap();
                assert!(note.body.as_deref().unwrap().contains("#11"));
            } else {
                assert!(matches!(
                    outcome,
                    BacklogMutationOutcome::ConflictAbortedHumanSuperseded {
                        claim_rolled_back: false,
                        ..
                    }
                ));
                assert_eq!(patches, [json!(applied)]);
                assert!(
                    sink.events()
                        .iter()
                        .any(|e| e.event == events::BACKLOG_CONFLICT_ABORTED
                            && e.fields["reason_code"] == "human_superseded")
                );
            }
        }
    }

    #[tokio::test]
    async fn handoff_rechecks_under_lease_and_stops_retry_after_closure() {
        struct ClosesAfterPatch(AtomicUsize);
        impl HandoffGuard for ClosesAfterPatch {
            fn revalidate(
                &self,
            ) -> fabrica_core::copilot::BoxFuture<'_, Result<bool, AgentPortError>> {
                Box::pin(async { Ok(self.0.fetch_add(1, Ordering::SeqCst) == 0) })
            }
        }
        let body = "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n|---|---|---|---|---|---|\n| 9 | #9 Second | `docs` | | Ready for human merge: PR #41 | None |\n";
        let mut responses = acquire_sequence("lease");
        responses.extend([
            issue_resp(1, body),
            http_resp(200, "OK", EDIT_DATE, r#"{"object":{"sha":"lease"}}"#),
            http_resp(200, "OK", EDIT_DATE, "{}"),
            issue_resp(1, body),
        ]);
        responses.extend(release_sequence("lease"));
        let gh =
            GhClient::with_executor(QueueExecutor::new(responses), None, SecretRedactor::new())
                .without_sleep();
        let sink = RecordingSink::new();
        let guard = ClosesAfterPatch(AtomicUsize::new(0));
        let outcome = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".into()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &NoopMetricsSinkPort,
            corr(),
            TestRuntime::new(Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap()),
        )
        .with_handoff_guard(&guard)
        .apply_mutation(&BacklogMutation::ReconcileHandoff {
            issue_number: 9,
            pr_number: 41,
            stale: true,
        })
        .await
        .unwrap();
        assert!(matches!(
            outcome,
            BacklogMutationOutcome::AbortedIneligible { .. }
        ));
        assert_eq!(guard.0.load(Ordering::SeqCst), 2);
        let calls = gh.executor_for_test().calls();
        assert_eq!(
            patched_bodies(&calls),
            [json!(body.replace(
                "Ready for human merge: PR #41",
                "Human merge blocked: PR #41 needs base sync"
            ))]
        );
        assert_eq!(calls.last().unwrap().method, "DELETE");
    }

    struct AgeFence(DateTime<Utc>);

    impl Tier3ClaimGuard for AgeFence {
        fn revalidate<'a>(
            &'a self,
            scan: &'a fabrica_core::agent::BacklogScanSnapshot,
            owners: &'a BacklogOwners,
        ) -> fabrica_core::copilot::BoxFuture<'a, Result<Option<ClaimConwipLimit>, AgentPortError>>
        {
            Box::pin(async move {
                assert_eq!(owners.0[0].0, "other");
                assert_eq!(owners.0[0].1.subsystems, ["agent"]);
                Ok((scan
                    .eligible_items
                    .iter()
                    .map(|item| item.issue_number)
                    .collect::<Vec<_>>()
                    == [8, 9])
                .then_some(ClaimConwipLimit {
                    max_active_backlog_items: 3,
                    extra_pr_only_count: 0,
                }))
            })
        }

        fn permits_write(&self, date: Option<DateTime<Utc>>) -> bool {
            date.is_some_and(|date| date < self.0)
        }
    }

    #[tokio::test]
    async fn tier3_guarded_claim_reports_pre_write_schema_error_without_patching() {
        let mut responses = acquire_sequence("lease");
        responses.push(issue_resp(1, "No backlog table"));
        responses.extend(release_sequence("lease"));
        let gh =
            GhClient::with_executor(QueueExecutor::new(responses), None, SecretRedactor::new())
                .without_sleep();
        let sink = RecordingSink::new();
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();
        let outcome = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".into()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &NoopMetricsSinkPort,
            corr(),
            TestRuntime::new(now),
        )
        .with_claim_guard(&AgeFence(now + chrono::TimeDelta::seconds(60)))
        .apply_mutation(&BacklogMutation::claim(9, "agent-alpha"))
        .await
        .unwrap();

        assert!(matches!(
            outcome,
            BacklogMutationOutcome::AbortedSchemaError(
                BacklogSchemaError::MissingBacklogTable { .. }
            )
        ));
        assert!(sink.events().iter().any(|event| {
            event.event == events::BACKLOG_SCHEMA_ERROR
                && event.fields["reason_code"] == "missing_backlog_table"
        }));
        let calls = gh.executor_for_test().calls();
        assert!(!calls.iter().any(|call| call.method == "PATCH"));
        assert_eq!(calls.last().unwrap().method, "DELETE");
        assert!(calls.last().unwrap().endpoint.ends_with("locks/backlog"));
    }

    #[tokio::test]
    async fn tier3_checks_server_age_and_rebuilds_the_window_before_every_patch() {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 7 | #7 Busy | `agent` | `@other` | In progress | None |
| 8 | #8 First | `agent` | | Ready | None |
| 9 | #9 Second | `docs` | | Ready | None |
";
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();
        let states = || {
            http_resp(
                200,
                "OK",
                EDIT_DATE,
                r#"{"data":{"repository":{
            "i7":{"__typename":"Issue","state":"OPEN"},
            "i8":{"__typename":"Issue","state":"OPEN"},
            "i9":{"__typename":"Issue","state":"OPEN"}}}}"#,
            )
        };
        let fence = |date| http_resp(200, "OK", date, r#"{"object":{"sha":"lease"}}"#);
        for (expiry, blocked, writes) in [
            (10, false, 0),
            (11, false, 1),
            (12, true, 1),
            (12, false, 2),
        ] {
            let mut responses = acquire_sequence("lease");
            responses.extend([issue_resp(1, body), states(), fence(EDIT_DATE)]);
            let mut human_edit = format!("Keep this edit\n\n{body}");
            if blocked {
                human_edit = human_edit.replace("Ready | None", "Ready | #7");
            }
            let claimed =
                human_edit.replace("`docs` | | Ready", "`docs` | `@agent-alpha` | In progress");
            if writes > 0 {
                responses.extend([
                    http_resp(200, "OK", EDIT_DATE, "{}"),
                    issue_resp(1, &human_edit),
                    states(),
                ]);
                if !blocked {
                    responses.push(fence("Thu, 10 Dec 2026 18:30:11 GMT"));
                }
            }
            if writes == 2 {
                responses.extend([
                    // The retry persisted despite a lost response. A transport
                    // replay would send a third, unfenced PATCH.
                    http_resp(502, "Bad Gateway", EDIT_DATE, "{}"),
                    issue_resp(1, &claimed),
                ]);
            }
            responses.extend(release_sequence("lease"));
            let gh =
                GhClient::with_executor(QueueExecutor::new(responses), None, SecretRedactor::new())
                    .without_sleep();
            let sink = RecordingSink::new();
            let guard = AgeFence(now + chrono::TimeDelta::seconds(expiry));
            let outcome = BacklogCoordinator::with_runtime(
                &gh,
                "example-org/example-repo",
                1,
                Some("main".into()),
                LocksConfig::default(),
                "agent-alpha",
                "run-1",
                &sink,
                &NoopMetricsSinkPort,
                corr(),
                TestRuntime::new(now),
            )
            .with_claim_guard(&guard)
            .apply_mutation(&BacklogMutation::claim(9, "agent-alpha"))
            .await
            .unwrap();
            let calls = gh.executor_for_test().calls();
            let patches = patched_bodies(&calls);
            assert_eq!(patches.len(), writes);
            assert_eq!(calls.last().unwrap().method, "DELETE");
            assert!(calls.last().unwrap().endpoint.ends_with("locks/backlog"));
            if writes == 2 {
                assert_eq!(patches[1], claimed);
                assert_eq!(
                    outcome,
                    BacklogMutationOutcome::Updated {
                        verify_retries: 1,
                        no_op: false
                    }
                );
            } else {
                assert!(matches!(
                    outcome,
                    BacklogMutationOutcome::AbortedIneligible { .. }
                ));
            }
        }
    }

    #[tokio::test]
    async fn retries_once_after_benign_human_ui_overwrite_and_succeeds() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
";
        // Human saved browser snapshot adding row #10, wiping our claim on #9!
        let overwritten_by_human = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
| 10 | #10 Human added | `docs` | | New | None |
";
        // After our bounded retry, both our claim on #9 AND the human's new row #10 are present!
        let verified_after_retry = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | `@agent-alpha` | In progress | None |
| 10 | #10 Human added | `docs` | | New | None |
";

        let mut responses = acquire_sequence("lock-sha-1");
        // Initial read
        responses.push(issue_resp(1, initial_body));
        // In-lock live individual issue & open-PR re-check (non-bot actor self-assigned before lock)
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        // Pre-write fencing OK
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        // PATCH #1
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET #1 -> sees human overwrite (row #9 still unclaimed, row #10 added)
        responses.push(issue_resp(1, overwritten_by_human));
        // Retry in-lock live issue & open-PR re-check before pre-write fencing
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        // Retry pre-write fencing OK immediately before PATCH #2
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        // PATCH #2 (re-applied onto overwritten_by_human, preserving row #10!)
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:11 GMT", "{}"));
        // Verification GET #2 -> passes semantic predicate!
        responses.push(issue_resp(1, verified_after_retry));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(9, "agent-alpha"))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::Updated {
                verify_retries: 1,
                no_op: false
            }
        );

        // Confirm second PATCH preserved the human's newly added row #10!
        let patches: Vec<_> = gh
            .executor_for_test()
            .calls()
            .into_iter()
            .filter(|c| c.method == "PATCH")
            .collect();
        assert_eq!(patches.len(), 2);
        let second_patch_body = patches[1].body.as_deref().unwrap();
        assert!(second_patch_body.contains("#10 Human added"));
        assert!(second_patch_body.contains("`@agent-alpha`"));

        let events = sink.events();
        assert!(events.iter().any(|e| {
            e.event == events::BACKLOG_CONFLICT_RETRYING && e.fields["attempt"] == json!(1)
        }));
        assert!(events.iter().any(|e| e.event == events::BACKLOG_UPDATED));
        assert!(events.iter().any(|e| e.event == events::LOCK_RELEASED));
        let ingest_json =
            serde_json::to_string(&fabrica_core::telemetry_api::IngestEventsRequest {
                events: events.clone(),
            })
            .expect("serialize backlog.updated batch");
        let _: fabrica_core::telemetry_api::IngestEventsRequest = serde_json::from_str(
            &ingest_json,
        )
        .expect("backlog.updated telemetry batch must deserialize cleanly as IngestEventsRequest");
    }

    #[tokio::test]
    async fn aborts_claim_on_human_superseded_and_rolls_back_issue_assignee() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
";
        // Human explicitly assigned #9 to maintainer-carol in the UI!
        let human_superseded = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | `@maintainer-carol` | Handling manually | None |
";

        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        responses.push(issue_resp(1, human_superseded));
        // Rollback assignee DELETE /repos/.../issues/9/assignees
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:11 GMT", "{}"));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(9, "agent-alpha"))
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            BacklogMutationOutcome::ConflictAbortedHumanSuperseded {
                claim_rolled_back: true,
                ..
            }
        ));

        let calls = gh.executor_for_test().calls();
        assert!(
            calls
                .iter()
                .any(|c| c.method == "DELETE" && c.endpoint.ends_with("/issues/9/assignees"))
        );

        let events = sink.events();
        assert!(events.iter().any(|e| {
            e.event == events::BACKLOG_CONFLICT_ABORTED
                && e.fields["reason_code"] == json!("human_superseded")
        }));
        assert!(
            !events
                .iter()
                .any(|e| e.event == events::BACKLOG_CONFLICT_RETRYING)
        );
    }

    #[tokio::test]
    async fn stage6_complete_waits_10s_and_retries_once_on_exhaustion_then_notes_closed_issue() {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();
        let active_meta = LockCommitMetadata::new(
            "beta-lock",
            "agent-beta",
            "run-b",
            fabrica_core::backlog_lock::LockPurpose::Claim,
            Some(5),
            now,
            60,
        )
        .format_message();

        let locks = LocksConfig {
            max_acquire_attempts: 1,
            ..LocksConfig::default()
        };

        // Cycle 1: tree sha + attempt 1 -> 422 against unexpired lock
        // Sleep 10s
        // Cycle 2 (final): attempt 1 (tree sha cached!) -> 422 against unexpired lock
        // Fallback: POST diagnostic comment on closed issue #9
        let responses = vec![
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                r#"{"commit":{"tree":{"sha":"tree-1"}}}"#,
            ),
            http_resp(
                201,
                "Created",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                r#"{"sha":"my-1","message":"ok","committer":{"date":"2026-12-10T18:30:00Z"}}"#,
            ),
            http_resp(422, "Unprocessable Entity", "Thu, 10 Dec 2026 18:30:00 GMT", "{}"),
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                r#"{"object":{"sha":"beta-sha"}}"#,
            ),
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                &json!({"sha":"beta-sha","message":active_meta,"committer":{"date":"2026-12-10T18:30:00Z"}}).to_string(),
            ),
            // Second (final) cycle after 10s wait
            http_resp(
                201,
                "Created",
                "Thu, 10 Dec 2026 18:30:10 GMT",
                r#"{"sha":"my-2","message":"ok","committer":{"date":"2026-12-10T18:30:10Z"}}"#,
            ),
            http_resp(422, "Unprocessable Entity", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"),
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:10 GMT",
                r#"{"object":{"sha":"beta-sha"}}"#,
            ),
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:10 GMT",
                &json!({"sha":"beta-sha","message":active_meta,"committer":{"date":"2026-12-10T18:30:00Z"}}).to_string(),
            ),
            // Comment on closed issue #9
            http_resp(201, "Created", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"),
        ];

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            locks,
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::complete(9))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::AcquireExhaustedNotedOnIssue
        );
        assert_eq!(coord.lock_client().runtime().sleeps(), vec![10_000]);

        let calls = gh.executor_for_test().calls();
        assert!(
            calls
                .iter()
                .any(|c| c.method == "POST" && c.endpoint.ends_with("/issues/9/comments"))
        );
    }

    #[tokio::test]
    async fn stage1_reconcile_complete_acquire_exhausted_skips_comment_and_stage6_sleep() {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();
        let active_meta = LockCommitMetadata::new(
            "beta-lock",
            "agent-beta",
            "run-b",
            fabrica_core::backlog_lock::LockPurpose::Claim,
            Some(5),
            now,
            60,
        )
        .format_message();

        let locks = LocksConfig {
            max_acquire_attempts: 1,
            ..LocksConfig::default()
        };

        // Single acquire attempt fails against unexpired lock; no 10s Stage 6 retry and no comment.
        let responses = vec![
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                r#"{"commit":{"tree":{"sha":"tree-1"}}}"#,
            ),
            http_resp(
                201,
                "Created",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                r#"{"sha":"my-1","message":"ok","committer":{"date":"2026-12-10T18:30:00Z"}}"#,
            ),
            http_resp(422, "Unprocessable Entity", "Thu, 10 Dec 2026 18:30:00 GMT", "{}"),
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                r#"{"object":{"sha":"beta-sha"}}"#,
            ),
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                &json!({"sha":"beta-sha","message":active_meta,"committer":{"date":"2026-12-10T18:30:00Z"}}).to_string(),
            ),
        ];

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            locks,
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::reconcile_complete(9))
            .await
            .unwrap();
        assert_eq!(outcome, BacklogMutationOutcome::AcquireExhaustedProceeded);
        assert!(
            coord.lock_client().runtime().sleeps().is_empty(),
            "Stage 1 reconciliation must not perform Stage 6 10s sleep"
        );

        let calls = gh.executor_for_test().calls();
        assert!(
            !calls
                .iter()
                .any(|c| c.method == "POST" && c.endpoint.ends_with("/comments")),
            "Stage 1 reconciliation must not post diagnostic comments on closed issues"
        );

        let events = sink.events();
        assert!(
            events
                .iter()
                .any(|e| e.event == events::LOCK_ACQUIRE_EXHAUSTED)
        );
    }

    #[tokio::test]
    async fn fails_safe_without_mutating_on_malformed_target_row_and_releases_lock() {
        let malformed_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Dup 1 | `backlog` | | | None |
| 9 | #9 Dup 2 | `backlog` | | | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, malformed_body));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(9, "agent-alpha"))
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            BacklogMutationOutcome::AbortedMalformedTargetRow {
                issue_number: 9,
                reason: RowMalformedReason::DuplicateIssueNumber { issue_number: 9 }
            }
        ));

        let calls = gh.executor_for_test().calls();
        assert!(
            !calls.iter().any(|c| c.method == "PATCH"),
            "must never PATCH Backlog Issue when target row is malformed"
        );
        assert!(
            calls
                .iter()
                .any(|c| c.method == "DELETE"
                    && c.endpoint.ends_with("/git/refs/fabrica/locks/backlog")),
            "must release lock safely on fail-safe abort"
        );
    }

    #[tokio::test]
    async fn aborts_write_on_pre_write_fencing_loss_reacquires_and_completes() {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
";
        let claimed = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | `@agent-alpha` | In progress | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, body));
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        // Pre-write fencing detects another agent's SHA -> MUST abort PATCH, release (skipping DELETE), and re-acquire!
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"other-sha"}}"#,
        ));
        // Safe release check on old lease -> still other-sha (no DELETE)
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"object":{"sha":"other-sha"}}"#,
        ));
        // Re-acquire fresh lock (tree sha is already cached!)
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:12 GMT",
            r#"{"sha":"lock-sha-2","message":"ok","committer":{"date":"2026-12-10T18:30:12Z"}}"#,
        ));
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:12 GMT",
            "{}",
        ));
        // Re-read Backlog Issue
        responses.push(issue_resp(1, body));
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        // Pre-write fencing passes on lock-sha-2
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:13 GMT",
            r#"{"object":{"sha":"lock-sha-2"}}"#,
        ));
        // Single PATCH
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:13 GMT", "{}"));
        // Verification GET succeeds
        responses.push(issue_resp(1, claimed));
        responses.extend(release_sequence("lock-sha-2"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(9, "agent-alpha"))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::Updated {
                verify_retries: 0,
                no_op: false
            }
        );

        let calls = gh.executor_for_test().calls();
        assert_eq!(
            calls.iter().filter(|c| c.method == "PATCH").count(),
            1,
            "must only PATCH after fencing succeeds"
        );
        let events = sink.events();
        assert!(events.iter().any(|e| {
            e.event == events::LOCK_OWNERSHIP_LOST && e.fields["phase"] == json!("pre_write")
        }));
    }

    #[tokio::test]
    async fn emits_verification_failed_and_rolls_back_claim_after_sustained_conflicts() {
        let unclaimed = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, unclaimed));
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification #1 overwritten
        responses.push(issue_resp(1, unclaimed));
        // Retry live re-check + fencing OK + PATCH #2
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:11 GMT", "{}"));
        // Verification #2 STILL overwritten (retry budget = 1 exhausted!)
        responses.push(issue_resp(1, unclaimed));
        // Rollback assignee DELETE
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:12 GMT", "{}"));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(9, "agent-alpha"))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::VerificationFailedClaimRolledBack {
                retries_attempted: 1
            }
        );

        let events = sink.events();
        assert!(events.iter().any(|e| {
            e.event == events::BACKLOG_VERIFICATION_FAILED
                && e.fields["retries_attempted"] == json!(1)
                && e.fields["action"] == json!("claim")
        }));
    }

    #[tokio::test]
    async fn stage6_complete_after_tier3_verifies_the_locked_table_without_a_second_patch() {
        let before = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 17 | #17 Done | `agent` | @agent-alpha | In progress | None |
| 18 | #18 Free | `agent` | | Blocked on prerequisites | #17 |
| 19 | #19 Waiting | `agent` | | Blocked on prerequisites | #17, #20 |
| 21 | #21 Owned | `agent` | @agent-beta | Blocked on prerequisites | #17 |
";
        let after = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 18 | #18 Free | `agent` | | Ready for implementation | None |
| 19 | #19 Waiting | `agent` | | Blocked on prerequisites | #20 |
| 21 | #21 Owned | `agent` | @agent-beta | Blocked on prerequisites | None |
";
        let mut responses = acquire_sequence("tier3");
        responses.push(issue_resp(1, before));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"tier3"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        responses.push(issue_resp(1, after));
        responses.extend(release_sequence("tier3"));
        responses.extend(acquire_sequence("author").into_iter().skip(1));
        responses.push(issue_resp(1, after));
        responses.extend(release_sequence("author"));
        let gh =
            GhClient::with_executor(QueueExecutor::new(responses), None, SecretRedactor::new())
                .without_sleep();
        let sink = RecordingSink::new();
        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".into()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &NoopMetricsSinkPort,
            corr(),
            TestRuntime::new(Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap()),
        );
        for (mutation, no_op) in [
            (BacklogMutation::reconcile_complete(17), false),
            (BacklogMutation::complete(17), true),
        ] {
            assert_eq!(
                coord.apply_mutation(&mutation).await.unwrap(),
                BacklogMutationOutcome::Updated {
                    verify_retries: 0,
                    no_op
                }
            );
        }
        let calls = gh.executor_for_test().calls();
        let mut writes = calls.iter().filter(|c| c.method == "PATCH");
        let body: serde_json::Value =
            serde_json::from_str(writes.next().unwrap().body.as_deref().unwrap()).unwrap();
        assert_eq!(body["body"], after);
        assert!(writes.next().is_none());
    }

    #[tokio::test]
    async fn stage6_complete_verifies_unblocked_outcome_and_recomputes_on_conflict_retry() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `agent` | `@agent-alpha` | PR #40 awaiting checks/review | None |
| 22 | #22 Dependent story | `agent` | | Blocked on prerequisites | #19 |
| 28 | #28 Pre-existing stale | `agent` | | Blocked on prerequisites | None |
";
        // Concurrent human UI save overwrites our completion and adds a new dependent row #29.
        let overwritten_by_human = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `agent` | `@agent-alpha` | PR #40 awaiting checks/review | None |
| 22 | #22 Dependent story | `agent` | | Blocked on prerequisites | #19 |
| 28 | #28 Pre-existing stale | `agent` | | Blocked on prerequisites | None |
| 29 | #29 Newly added dependent | `agent` | | Blocked on prerequisites | #19 |
";
        // After retry, both #22 and #29 are unblocked while pre-existing stale #28 stays untouched.
        let verified_after_retry = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Dependent story | `agent` | | Ready for implementation | None |
| 28 | #28 Pre-existing stale | `agent` | | Blocked on prerequisites | None |
| 29 | #29 Newly added dependent | `agent` | | Ready for implementation | None |
";

        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        // PATCH #1
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET #1 sees human overwrite with #29 added
        responses.push(issue_resp(1, overwritten_by_human));
        // Retry pre-write fencing OK
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        // PATCH #2 recomputes unblocked rows ([22, 29])
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:11 GMT", "{}"));
        // Verification GET #2 passes while ignoring unrelated stale row #28
        responses.push(issue_resp(1, verified_after_retry));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::complete(19))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::Updated {
                verify_retries: 1,
                no_op: false
            }
        );

        let patches: Vec<_> = gh
            .executor_for_test()
            .calls()
            .into_iter()
            .filter(|c| c.method == "PATCH")
            .collect();
        assert_eq!(patches.len(), 2);

        let second_patch_body = patches[1].body.as_deref().unwrap();
        assert!(second_patch_body.contains(
            "| 22 | #22 Dependent story | `agent` | | Ready for implementation | None |"
        ));
        assert!(second_patch_body.contains(
            "| 29 | #29 Newly added dependent | `agent` | | Ready for implementation | None |"
        ));
        assert!(second_patch_body.contains(
            "| 28 | #28 Pre-existing stale | `agent` | | Blocked on prerequisites | None |"
        ));

        let events = sink.events();
        assert!(events.iter().any(|e| {
            e.event == events::BACKLOG_CONFLICT_RETRYING
                && e.fields["attempt"] == json!(1)
                && e.fields["action"] == json!("complete")
                && !e.fields.contains_key("reapplied_unblocked_issues")
        }));
        assert!(events.iter().any(|e| e.event == events::BACKLOG_UPDATED));
    }

    #[tokio::test]
    async fn stage6_complete_fails_verification_when_human_reverts_unblocked_outcome() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `agent` | `@agent-alpha` | PR #40 awaiting checks/review | None |
| 22 | #22 Dependent story | `agent` | | Blocked on prerequisites | #19 |
";
        // Row #19 is gone and #22's Prerequisite is None, but #22's Outcome was reverted to Blocked.
        let reverted_outcome = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Dependent story | `agent` | | Blocked on prerequisites | None |
";

        let locks = LocksConfig {
            max_verify_retries: 0,
            ..LocksConfig::default()
        };

        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET sees reverted Outcome on unblocked row #22
        responses.push(issue_resp(1, reverted_outcome));
        // Diagnostic comment posted on closed issue #19
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            "{}",
        ));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            locks,
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::complete(19))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::VerificationFailedNotedOnIssue {
                retries_attempted: 0
            }
        );

        let calls = gh.executor_for_test().calls();
        assert!(
            calls
                .iter()
                .any(|c| c.method == "POST" && c.endpoint.ends_with("/issues/19/comments"))
        );

        let events = sink.events();
        assert!(events.iter().any(|e| {
            e.event == events::BACKLOG_VERIFICATION_FAILED
                && e.fields["retries_attempted"] == json!(0)
                && e.fields["action"] == json!("complete")
        }));
    }

    #[tokio::test]
    async fn stage1_reconcile_complete_verification_failed_skips_comment() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `agent` | `@agent-alpha` | PR #40 awaiting checks/review | None |
| 22 | #22 Dependent story | `agent` | | Blocked on prerequisites | #19 |
";
        let reverted_outcome = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Dependent story | `agent` | | Blocked on prerequisites | None |
";

        let locks = LocksConfig {
            max_verify_retries: 0,
            ..LocksConfig::default()
        };

        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET sees reverted Outcome on unblocked row #22; no comment posted.
        responses.push(issue_resp(1, reverted_outcome));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            locks,
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::reconcile_complete(19))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::VerificationFailedProceeded {
                retries_attempted: 0
            }
        );

        let calls = gh.executor_for_test().calls();
        assert!(
            !calls
                .iter()
                .any(|c| c.method == "POST" && c.endpoint.ends_with("/comments")),
            "Stage 1 reconciliation must not post diagnostic comments on verification failure"
        );

        let events = sink.events();
        assert!(events.iter().any(|e| {
            e.event == events::BACKLOG_VERIFICATION_FAILED
                && e.fields["retries_attempted"] == json!(0)
                && e.fields["action"] == json!("complete")
        }));
    }

    #[tokio::test]
    async fn stage6_complete_conflict_retry_reapplies_unblocked_outcome_when_reverted() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `agent` | `@agent-alpha` | PR #40 awaiting checks/review | None |
| 22 | #22 Dependent story | `agent` | | Blocked on prerequisites | #19 |
| 28 | #28 Pre-existing stale | `agent` | | Blocked on prerequisites | None |
";
        // Partial revert: #19 stays removed and #22 Prerequisite stays None, but #22 Outcome is
        // reverted back to Blocked on prerequisites.
        let partial_revert = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Dependent story | `agent` | | Blocked on prerequisites | None |
| 28 | #28 Pre-existing stale | `agent` | | Blocked on prerequisites | None |
";
        let verified_after_retry = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Dependent story | `agent` | | Ready for implementation | None |
| 28 | #28 Pre-existing stale | `agent` | | Blocked on prerequisites | None |
";

        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        // PATCH #1
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET #1 sees partial revert on #22 Outcome
        responses.push(issue_resp(1, partial_revert));
        // Retry pre-write fencing OK
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        // PATCH #2 re-applies #22 Outcome -> Ready for implementation
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:11 GMT", "{}"));
        // Verification GET #2 succeeds while ignoring unrelated stale row #28
        responses.push(issue_resp(1, verified_after_retry));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(), // max_verify_retries = 1
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::complete(19))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::Updated {
                verify_retries: 1,
                no_op: false
            }
        );

        let patches: Vec<_> = gh
            .executor_for_test()
            .calls()
            .into_iter()
            .filter(|c| c.method == "PATCH")
            .collect();
        assert_eq!(patches.len(), 2);

        let second_patch_body = patches[1].body.as_deref().unwrap();
        assert!(second_patch_body.contains(
            "| 22 | #22 Dependent story | `agent` | | Ready for implementation | None |"
        ));
        assert!(second_patch_body.contains(
            "| 28 | #28 Pre-existing stale | `agent` | | Blocked on prerequisites | None |"
        ));

        let events = sink.events();
        assert!(events.iter().any(|e| {
            e.event == events::BACKLOG_CONFLICT_RETRYING
                && e.fields["attempt"] == json!(1)
                && e.fields["action"] == json!("complete")
                && e.fields["reapplied_unblocked_issues"] == json!([22])
        }));
    }

    #[tokio::test]
    async fn stage6_complete_conflict_retry_fails_verification_if_reverted_outcome_persists() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `agent` | `@agent-alpha` | PR #40 awaiting checks/review | None |
| 22 | #22 Dependent story | `agent` | | Blocked on prerequisites | #19 |
";
        let partial_revert = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Dependent story | `agent` | | Blocked on prerequisites | None |
";

        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        // PATCH #1
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET #1 sees partial revert on #22 Outcome
        responses.push(issue_resp(1, partial_revert));
        // Retry pre-write fencing OK
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        // PATCH #2 re-applies #22 Outcome -> Ready for implementation
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:11 GMT", "{}"));
        // Verification GET #2 STILL sees #22 Outcome reverted to Blocked on prerequisites
        responses.push(issue_resp(1, partial_revert));
        // Diagnostic comment posted on closed issue #19
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:12 GMT",
            "{}",
        ));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(), // max_verify_retries = 1
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::complete(19))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::VerificationFailedNotedOnIssue {
                retries_attempted: 1
            }
        );

        let calls = gh.executor_for_test().calls();
        assert!(
            calls
                .iter()
                .any(|c| c.method == "POST" && c.endpoint.ends_with("/issues/19/comments"))
        );
        let events = sink.events();
        assert!(events.iter().any(|e| {
            e.event == events::BACKLOG_VERIFICATION_FAILED
                && e.fields["retries_attempted"] == json!(1)
                && e.fields["action"] == json!("complete")
        }));
    }

    #[tokio::test]
    async fn bot_claim_aborts_already_claimed_without_mutating_or_removing_assignees() {
        let already_claimed = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 45 | #45 Timeline | `agent` | `@agent-beatriz[bot]` | In progress | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, already_claimed));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alejandro[bot]",
            "run-2",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(45, "agent-alejandro[bot]"))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::AbortedAlreadyClaimed {
                current_owner: "agent-beatriz[bot]".to_string(),
                claim_rolled_back: true,
            }
        );

        let calls = gh.executor_for_test().calls();
        assert!(
            calls.iter().all(|c| c.method != "PATCH"),
            "must not mutate backlog issue when already claimed"
        );
        assert!(
            calls
                .iter()
                .all(|c| !(c.method == "DELETE" && c.endpoint.contains("/assignees"))),
            "bot actors must not call DELETE /assignees"
        );
    }

    #[tokio::test]
    async fn non_bot_claim_aborts_ineligible_inside_lock_and_rolls_back_assignee_once() {
        let unowned = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 45 | #45 Escalated | `agent` | | Needs human | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, unowned));
        // Live individual issue now carries `needs-human` label -> ineligible inside lock.
        responses.push(live_issue_resp(45, &["needs-human"], &["agent-alpha"]));
        // Rollback assignee DELETE /repos/.../issues/45/assignees
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:11 GMT", "{}"));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(45, "agent-alpha"))
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            BacklogMutationOutcome::AbortedIneligible {
                claim_rolled_back: true,
                ..
            }
        ));

        let calls = gh.executor_for_test().calls();
        assert!(calls.iter().all(|c| c.method != "PATCH"));
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.method == "DELETE" && c.endpoint.ends_with("/issues/45/assignees"))
                .count(),
            1,
            "non-bot actor assignee must be rolled back exactly once"
        );
    }

    #[tokio::test]
    async fn claim_aborts_when_conwip_cap_reached_inside_lock_without_mutating() {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 44 | #44 Active | `agent` | `@agent-beatriz[bot]` | In progress | None |
| 45 | #45 Next | `agent` | | Ready for implementation | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, body));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alejandro[bot]",
            "run-2",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        )
        .with_claim_conwip(ClaimConwipLimit {
            max_active_backlog_items: 2,
            extra_pr_only_count: 1,
        });

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(45, "agent-alejandro[bot]"))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::AbortedConwipCapReached {
                active: 2,
                max: 2,
                claim_rolled_back: true,
            }
        );
        assert!(
            gh.executor_for_test()
                .calls()
                .iter()
                .all(|c| c.method != "PATCH")
        );
    }

    #[tokio::test]
    async fn release_and_update_outcome_abort_not_owned_without_mutating() {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 45 | #45 Owned by Beatriz | `agent` | `@agent-beatriz[bot]` | In progress | None |
| 46 | #46 Unowned | `agent` | | Ready for implementation | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, body));
        responses.extend(release_sequence("lock-sha-1"));
        responses.extend(acquire_sequence("lock-sha-2").into_iter().skip(1));
        responses.push(issue_resp(1, body));
        responses.extend(release_sequence("lock-sha-2"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alejandro[bot]",
            "run-2",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let release_outcome = coord
            .apply_mutation(&BacklogMutation::escalate_needs_human(
                45,
                "agent-alejandro[bot]",
            ))
            .await
            .unwrap();
        assert_eq!(
            release_outcome,
            BacklogMutationOutcome::AbortedNotOwned {
                issue_number: 45,
                current_owner: Some("agent-beatriz[bot]".to_string()),
            }
        );

        let update_outcome = coord
            .apply_mutation(&BacklogMutation::pr_opened(46, "agent-alejandro[bot]", 99))
            .await
            .unwrap();
        assert_eq!(
            update_outcome,
            BacklogMutationOutcome::AbortedNotOwned {
                issue_number: 46,
                current_owner: None,
            }
        );

        assert!(
            gh.executor_for_test()
                .calls()
                .iter()
                .all(|c| c.method != "PATCH")
        );

        let not_owned_events: Vec<_> = sink
            .events()
            .into_iter()
            .filter(|e| e.event == events::BACKLOG_NOT_OWNED)
            .collect();
        assert_eq!(not_owned_events.len(), 2);

        assert_eq!(not_owned_events[0].level, LogLevel::Warn);
        assert_eq!(not_owned_events[0].issue_number, Some(45));
        assert!(!not_owned_events[0].fields.contains_key("issue_number"));
        assert_eq!(not_owned_events[0].fields["backlog_issue"], json!(1));
        assert_eq!(not_owned_events[0].fields["action"], json!("release"));
        assert_eq!(
            not_owned_events[0].fields["expected_owner"],
            json!("agent-alejandro[bot]")
        );
        assert_eq!(
            not_owned_events[0].fields["current_owner"],
            json!("agent-beatriz[bot]")
        );

        assert_eq!(not_owned_events[1].level, LogLevel::Warn);
        assert_eq!(not_owned_events[1].issue_number, Some(46));
        assert!(!not_owned_events[1].fields.contains_key("issue_number"));
        assert_eq!(not_owned_events[1].fields["backlog_issue"], json!(1));
        assert_eq!(not_owned_events[1].fields["action"], json!("outcome"));
        assert_eq!(
            not_owned_events[1].fields["expected_owner"],
            json!("agent-alejandro[bot]")
        );
        assert_eq!(not_owned_events[1].fields["current_owner"], json!(null));
    }

    #[tokio::test]
    async fn conflict_retry_ownership_lost_refetches_and_aborts_when_another_agent_claimed_row() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
";
        // Verification #1 sees human UI save that wiped our claim.
        let overwritten_unclaimed = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
";
        // While our lock was lost, another agent claimed #9 under its own lock.
        let claimed_by_peer = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | `@agent-beatriz[bot]` | In progress | None |
";

        let mut responses = acquire_sequence("lock-sha-1");
        // Initial read + live issue & open-PR eligibility + pre-write fencing + PATCH #1
        responses.push(issue_resp(1, initial_body));
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET #1 -> sees unclaimed row
        responses.push(issue_resp(1, overwritten_unclaimed));
        // Retry live issue & open-PR checks run before pre-write fencing
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        // Conflict retry pre-write fencing -> OwnershipLost (other-sha)
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"object":{"sha":"other-sha"}}"#,
        ));
        // Safe release check on old lease -> still other-sha (skips DELETE)
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"object":{"sha":"other-sha"}}"#,
        ));
        // Re-acquire fresh lock (tree sha is already cached)
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:12 GMT",
            r#"{"sha":"lock-sha-2","message":"ok","committer":{"date":"2026-12-10T18:30:12Z"}}"#,
        ));
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:12 GMT",
            "{}",
        ));
        // Re-fetch Backlog Issue uncached under the new lock -> sees peer's claim!
        responses.push(issue_resp(1, claimed_by_peer));
        // Rollback non-bot assignee DELETE /repos/.../issues/9/assignees
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:13 GMT", "{}"));
        // Release new lock
        responses.extend(release_sequence("lock-sha-2"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(9, "agent-alpha"))
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            BacklogMutationOutcome::ConflictAbortedHumanSuperseded {
                claim_rolled_back: true,
                ..
            }
        ));

        let calls = gh.executor_for_test().calls();
        assert_eq!(
            calls.iter().filter(|c| c.method == "PATCH").count(),
            1,
            "must not send a second PATCH overwriting the peer agent's claim"
        );
        assert!(
            calls
                .iter()
                .any(|c| c.method == "DELETE" && c.endpoint.ends_with("/issues/9/assignees")),
            "must roll back non-bot assignee when aborting after lock re-acquisition"
        );
        assert!(
            calls
                .iter()
                .any(|c| c.method == "DELETE"
                    && c.endpoint.ends_with("/git/refs/fabrica/locks/backlog")),
            "must release the newly acquired lock on abort"
        );

        let events = sink.events();
        assert!(events.iter().any(|e| {
            e.event == events::BACKLOG_CONFLICT_ABORTED
                && e.fields["reason_code"] == json!("human_superseded")
        }));
        assert!(
            !events
                .iter()
                .any(|e| e.event == events::BACKLOG_CONFLICT_RETRYING)
        );
    }

    #[tokio::test]
    async fn conflict_retry_insufficient_ttl_refetches_and_preserves_intervening_edits() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
";
        let overwritten_before_reacquire = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
";
        // An intervening edit added row #10 while we were re-acquiring the lock.
        let body_after_reacquire = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
| 10 | #10 Intervening row | `docs` | | Ready for implementation | None |
";
        let verified_after_retry = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | `@agent-alpha` | In progress | None |
| 10 | #10 Intervening row | `docs` | | Ready for implementation | None |
";

        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET #1 sees overwritten row
        responses.push(issue_resp(1, overwritten_before_reacquire));
        // Retry live issue & open-PR checks run before pre-write fencing
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        // Conflict retry pre-write fencing -> InsufficientTtl (5s remaining < 10s min)
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:55 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        // Release old lease (GET + DELETE)
        responses.extend(release_sequence("lock-sha-1"));
        // Re-acquire fresh lock (tree sha cached)
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:56 GMT",
            r#"{"sha":"lock-sha-2","message":"ok","committer":{"date":"2026-12-10T18:30:56Z"}}"#,
        ));
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:56 GMT",
            "{}",
        ));
        // Re-fetch Backlog Issue uncached under new lock -> includes intervening row #10
        responses.push(issue_resp(1, body_after_reacquire));
        // Re-check live individual issue & open-PR eligibility for Claim
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        // Pre-write fencing on lock-sha-2 succeeds
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:57 GMT",
            r#"{"object":{"sha":"lock-sha-2"}}"#,
        ));
        // PATCH #2
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:57 GMT", "{}"));
        // Verification GET #2 succeeds
        responses.push(issue_resp(1, verified_after_retry));
        responses.extend(release_sequence("lock-sha-2"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(9, "agent-alpha"))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::Updated {
                verify_retries: 1,
                no_op: false
            }
        );

        let patches: Vec<_> = gh
            .executor_for_test()
            .calls()
            .into_iter()
            .filter(|c| c.method == "PATCH")
            .collect();
        assert_eq!(patches.len(), 2);
        let second_patch_body = patches[1].body.as_deref().unwrap();
        assert!(
            second_patch_body.contains("#10 Intervening row"),
            "retry PATCH after lock re-acquisition must preserve intervening edits"
        );
        assert!(second_patch_body.contains("`@agent-alpha`"));
    }

    #[tokio::test]
    async fn conflict_retry_ownership_lost_rechecks_live_issue_eligibility_for_claim() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
";

        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET #1 sees overwritten row
        responses.push(issue_resp(1, initial_body));
        // Retry live issue & open-PR checks run before pre-write fencing
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        // Conflict retry pre-write fencing -> OwnershipLost
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"object":{"sha":"other-sha"}}"#,
        ));
        // Safe release check on old lease -> still other-sha
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"object":{"sha":"other-sha"}}"#,
        ));
        // Re-acquire fresh lock
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:12 GMT",
            r#"{"sha":"lock-sha-2","message":"ok","committer":{"date":"2026-12-10T18:30:12Z"}}"#,
        ));
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:12 GMT",
            "{}",
        ));
        // Re-fetch Backlog Issue uncached under new lock -> row #9 still unowned
        responses.push(issue_resp(1, initial_body));
        // Re-check live individual issue #9 -> now labeled `needs-human`!
        responses.push(live_issue_resp(9, &["needs-human"], &["agent-alpha"]));
        // Rollback non-bot assignee
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:13 GMT", "{}"));
        responses.extend(release_sequence("lock-sha-2"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(9, "agent-alpha"))
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            BacklogMutationOutcome::AbortedIneligible {
                claim_rolled_back: true,
                ..
            }
        ));

        let calls = gh.executor_for_test().calls();
        assert_eq!(
            calls.iter().filter(|c| c.method == "PATCH").count(),
            1,
            "must not send a second PATCH when live issue became ineligible"
        );
    }

    #[tokio::test]
    async fn bot_claim_aborts_ineligible_inside_lock_when_open_linked_pr_exists() {
        let unowned = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 328 | #328 Unblocked PR | `agent` | | Ready for implementation | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, unowned));
        responses.push(live_issue_resp(328, &[], &[]));
        // Live open PR #402 already links to #328 (e.g. caller had a stale `open_prs` snapshot).
        responses.push(open_prs_resp(&[pr_json(
            402,
            "open",
            "issue/328-fix-race",
            "Closes #328",
            "agent-alejandro[bot]",
            &[],
        )]));
        responses.push(closing_issues_resp(&[(402, None)]));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-carlos[bot]",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(328, "agent-carlos[bot]"))
            .await
            .unwrap();
        match outcome {
            BacklogMutationOutcome::AbortedIneligible {
                reason,
                claim_rolled_back,
            } => {
                assert!(claim_rolled_back);
                assert!(
                    reason.contains("#402") && reason.contains("#328"),
                    "reason should name open PR and issue: {reason}"
                );
            }
            other => panic!("expected AbortedIneligible, got {other:?}"),
        }

        let calls = gh.executor_for_test().calls();
        assert!(calls.iter().all(|c| c.method != "PATCH"));
        assert!(
            calls
                .iter()
                .all(|c| !(c.method == "DELETE" && c.endpoint.contains("/assignees"))),
            "bot actor must not call DELETE /assignees"
        );
    }

    #[tokio::test]
    async fn non_bot_claim_aborts_ineligible_on_open_linked_pr_and_rolls_back_assignee() {
        let unowned = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 328 | #328 Human PR | `agent` | | Ready for implementation | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, unowned));
        responses.push(live_issue_resp(328, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[pr_json(
            405,
            "open",
            "feat/human-fix",
            "Manually linked",
            "human-contributor",
            &["needs-human"],
        )]));
        responses.push(closing_issues_resp(&[(405, Some(328))]));
        // Rollback assignee DELETE /repos/.../issues/328/assignees
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:11 GMT", "{}"));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(328, "agent-alpha"))
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            BacklogMutationOutcome::AbortedIneligible {
                claim_rolled_back: true,
                ..
            }
        ));

        let calls = gh.executor_for_test().calls();
        assert!(calls.iter().all(|c| c.method != "PATCH"));
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.method == "DELETE" && c.endpoint.ends_with("/issues/328/assignees"))
                .count(),
            1,
            "non-bot actor assignee must be rolled back exactly once"
        );
    }

    #[tokio::test]
    async fn claim_succeeds_when_only_closed_or_unrelated_prs_exist() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 328 | #328 Eligible | `agent` | | Ready for implementation | None |
";
        let claimed_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 328 | #328 Eligible | `agent` | `@agent-carlos[bot]` | In progress | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(live_issue_resp(328, &[], &[]));
        responses.push(open_prs_resp(&[
            pr_json(
                400,
                "closed",
                "issue/328-abandoned",
                "Closes #328",
                "agent-alejandro[bot]",
                &[],
            ),
            pr_json(
                401,
                "open",
                "issue/999-other",
                "Closes #328",
                "agent-beatriz[bot]",
                &[],
            ),
        ]));
        responses.push(closing_issues_resp(&[(400, Some(328)), (401, None)]));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        responses.push(issue_resp(1, claimed_body));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-carlos[bot]",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(328, "agent-carlos[bot]"))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::Updated {
                verify_retries: 0,
                no_op: false
            }
        );
    }

    #[tokio::test]
    async fn conflict_retry_aborts_ineligible_when_open_linked_pr_appears_before_retry_patch() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET #1 sees overwritten unclaimed row
        responses.push(issue_resp(1, initial_body));
        // Live re-check before retry fencing discovers a newly opened linked PR #50!
        let valid_trace_9 =
            fabrica_core::telemetry::compute_issue_trace_id("example-org/example-repo", 9);
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[pr_json(
            50,
            "open",
            "feat/pr-for-9",
            &format!(
                "<!-- fabrica:trace v=1 issue=9 trace_id={valid_trace_9} claimed_at=2026-12-10T18:30:00Z -->"
            ),
            "agent-beatriz[bot]",
            &[],
        )]));
        responses.push(closing_issues_resp(&[(50, None)]));
        // Rollback non-bot assignee
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:12 GMT", "{}"));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(9, "agent-alpha"))
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            BacklogMutationOutcome::AbortedIneligible {
                claim_rolled_back: true,
                ..
            }
        ));

        let calls = gh.executor_for_test().calls();
        assert_eq!(
            calls.iter().filter(|c| c.method == "PATCH").count(),
            1,
            "must not send a second PATCH when an open linked PR appeared before retry"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.method == "DELETE" && c.endpoint.ends_with("/issues/9/assignees"))
                .count(),
            1,
            "must roll back non-bot assignee when conflict retry aborts on open linked PR"
        );
    }

    #[tokio::test]
    async fn conflict_retry_lease_lost_during_live_checks_prevents_stale_patch() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
";
        // While our live checks ran slowly, our lease expired and another agent added #10.
        let body_after_reacquire = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
| 10 | #10 Peer added during live check | `agent` | | Ready for implementation | None |
";
        let verified_after_retry = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | `@agent-alpha` | In progress | None |
| 10 | #10 Peer added during live check | `agent` | | Ready for implementation | None |
";

        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET #1 sees overwritten unclaimed row
        responses.push(issue_resp(1, initial_body));
        // Live claim checks run BEFORE pre-write fencing and succeed, but take long enough
        // for the lease to be lost to `other-sha` before the retry fence runs.
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        // Pre-write fencing detects OwnershipLost (`other-sha`) — must NOT PATCH stale body!
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:55 GMT",
            r#"{"object":{"sha":"other-sha"}}"#,
        ));
        // Safe release check on old lease sees other-sha (skips DELETE)
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:55 GMT",
            r#"{"object":{"sha":"other-sha"}}"#,
        ));
        // Re-acquire fresh lock (`lock-sha-2`)
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:56 GMT",
            r#"{"sha":"lock-sha-2","message":"ok","committer":{"date":"2026-12-10T18:30:56Z"}}"#,
        ));
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:56 GMT",
            "{}",
        ));
        // Re-fetch Backlog Issue uncached under new lock -> sees peer's #10 row
        responses.push(issue_resp(1, body_after_reacquire));
        // Re-check live issue & open PRs under new lock before final fence
        responses.push(live_issue_resp(9, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        // Final pre-write fencing on `lock-sha-2` immediately before PATCH #2
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:57 GMT",
            r#"{"object":{"sha":"lock-sha-2"}}"#,
        ));
        // PATCH #2
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:57 GMT", "{}"));
        // Verification GET #2 succeeds
        responses.push(issue_resp(1, verified_after_retry));
        responses.extend(release_sequence("lock-sha-2"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(9, "agent-alpha"))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::Updated {
                verify_retries: 1,
                no_op: false
            }
        );

        let calls = gh.executor_for_test().calls();
        let patches: Vec<(usize, &_)> = calls
            .iter()
            .enumerate()
            .filter(|(_, c)| c.method == "PATCH")
            .collect();
        assert_eq!(patches.len(), 2);
        let (second_patch_idx, second_patch) = patches[1];
        assert!(
            second_patch
                .body
                .as_deref()
                .unwrap()
                .contains("#10 Peer added during live check"),
            "retry PATCH must use re-fetched body after lease loss during live checks"
        );
        assert_eq!(
            calls[second_patch_idx - 1].method,
            "GET",
            "pre-write fencing GET must immediately precede retry PATCH"
        );
        assert!(
            calls[second_patch_idx - 1]
                .endpoint
                .ends_with("/git/ref/fabrica/locks/backlog"),
            "final call before retry PATCH must be lock fencing GET, got {}",
            calls[second_patch_idx - 1].endpoint
        );
    }

    #[tokio::test]
    async fn non_bot_claim_rolls_back_assignee_when_open_pr_lookup_fails() {
        let unowned = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 328 | #328 Unblocked PR | `agent` | | Ready for implementation | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, unowned));
        responses.push(live_issue_resp(328, &[], &["agent-alpha"]));
        // Live open-PR lookup fails with a non-retryable API error.
        responses.push(http_resp(
            403,
            "Forbidden",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"message":"Resource not accessible by integration"}"#,
        ));
        // Provisional self-assignment must be rolled back before propagating the error.
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:12 GMT", "{}"));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let err = coord
            .apply_mutation(&BacklogMutation::claim(328, "agent-alpha"))
            .await
            .expect_err("failed PR lookup must return an error");
        assert!(
            matches!(
                err,
                BacklogCoordinatorError::Gh(GhError::ApiStatus {
                    status_code: 403,
                    ..
                })
            ),
            "expected Gh(ApiStatus 403), got {err:?}"
        );

        let calls = gh.executor_for_test().calls();
        assert!(
            calls.iter().all(|c| c.method != "PATCH"),
            "must not PATCH backlog when live PR lookup fails"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.method == "DELETE" && c.endpoint.ends_with("/issues/328/assignees"))
                .count(),
            1,
            "must roll back non-bot provisional assignee on failed PR lookup"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|c| {
                    c.method == "DELETE" && c.endpoint.ends_with("/git/refs/fabrica/locks/backlog")
                })
                .count(),
            1,
            "must still release the backlog lock on error"
        );
    }

    #[tokio::test]
    async fn bot_claim_propagates_error_without_removing_assignees_when_open_pr_lookup_fails() {
        let unowned = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 328 | #328 Unblocked PR | `agent` | | Ready for implementation | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, unowned));
        responses.push(live_issue_resp(328, &[], &[]));
        responses.push(http_resp(
            403,
            "Forbidden",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"message":"Resource not accessible by integration"}"#,
        ));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-carlos[bot]",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let err = coord
            .apply_mutation(&BacklogMutation::claim(328, "agent-carlos[bot]"))
            .await
            .expect_err("failed PR lookup must return an error");
        assert!(matches!(
            err,
            BacklogCoordinatorError::Gh(GhError::ApiStatus {
                status_code: 403,
                ..
            })
        ));

        let calls = gh.executor_for_test().calls();
        assert!(calls.iter().all(|c| c.method != "PATCH"));
        assert!(
            calls
                .iter()
                .all(|c| !(c.method == "DELETE" && c.endpoint.contains("/assignees"))),
            "bot actor must not call DELETE /assignees on failed PR lookup"
        );
    }

    #[tokio::test]
    async fn non_bot_claim_surfaces_rollback_failure_when_open_pr_lookup_and_cleanup_fail() {
        let unowned = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 328 | #328 Unblocked PR | `agent` | | Ready for implementation | None |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, unowned));
        responses.push(live_issue_resp(328, &[], &["agent-alpha"]));
        // Live open-PR lookup fails.
        responses.push(http_resp(
            403,
            "Forbidden",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"message":"PR lookup denied"}"#,
        ));
        // Assignee rollback DELETE also fails.
        responses.push(http_resp(
            422,
            "Unprocessable Entity",
            "Thu, 10 Dec 2026 18:30:12 GMT",
            r#"{"message":"assignee cleanup failed"}"#,
        ));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        );

        let err = coord
            .apply_mutation(&BacklogMutation::claim(328, "agent-alpha"))
            .await
            .expect_err("failed PR lookup and rollback must return an error");
        let msg = err.to_string();
        assert!(
            msg.contains("PR lookup denied") && msg.contains("assignee cleanup failed"),
            "error must surface both the PR lookup failure and assignee rollback failure: {msg}"
        );

        let calls = gh.executor_for_test().calls();
        assert!(calls.iter().all(|c| c.method != "PATCH"));
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.method == "DELETE" && c.endpoint.ends_with("/issues/328/assignees"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn stage6_complete_merged_mode_prefetches_before_lock_withholds_unblocking_and_preserves_edges()
     {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `backlog` | `@agent-alpha` | PR #40 awaiting checks/review | None |
| 22 | #22 Still blocked by open native | `backlog` | | Blocked on prerequisites | #19 |
| 23 | #23 Unblocked (native #19 CLOSED COMPLETED) | `backlog` | | Blocked on prerequisites | #19 |
| 24 | #24 Still blocked by redacted native | `backlog` | | Blocked on prerequisites | #19 |
| 25 | #25 Still blocked by OPEN matching #19 | `backlog` | | Blocked on prerequisites | #19 |
| 26 | #26 Still blocked by NOT_PLANNED matching #19 | `backlog` | | Blocked on prerequisites | #19 |
| 27 | #27 Still blocked by DUPLICATE matching #19 | `backlog` | | Blocked on prerequisites | #19 |
";
        let expected_after = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Still blocked by open native | `backlog` | | Blocked on prerequisites | None |
| 23 | #23 Unblocked (native #19 CLOSED COMPLETED) | `backlog` | | Ready for implementation | None |
| 24 | #24 Still blocked by redacted native | `backlog` | | Blocked on prerequisites | None |
| 25 | #25 Still blocked by OPEN matching #19 | `backlog` | | Blocked on prerequisites | None |
| 26 | #26 Still blocked by NOT_PLANNED matching #19 | `backlog` | | Blocked on prerequisites | None |
| 27 | #27 Still blocked by DUPLICATE matching #19 | `backlog` | | Blocked on prerequisites | None |
";
        let repo = "example-org/example-repo";
        let blocked_by_resp = json!({
            "data": {
                "repository": {
                    "i22": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 2,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 19, "state": "CLOSED", "stateReason": "COMPLETED", "repository": { "nameWithOwner": repo } },
                                { "number": 50, "state": "OPEN", "stateReason": null, "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    },
                    "i23": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 19, "state": "CLOSED", "stateReason": "COMPLETED", "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    },
                    "i24": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": []
                        }
                    },
                    "i25": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 19, "state": "OPEN", "stateReason": null, "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    },
                    "i26": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 19, "state": "CLOSED", "stateReason": "NOT_PLANNED", "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    },
                    "i27": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 19, "state": "CLOSED", "stateReason": "DUPLICATE", "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    }
                }
            }
        });

        let mut responses = vec![
            // Pre-lock read of Backlog Issue #1 + GraphQL blockedBy prefetch BEFORE lock acquire!
            issue_resp(1, initial_body),
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                &blocked_by_resp.to_string(),
            ),
        ];
        responses.extend(acquire_sequence("lock-sha-1"));
        responses.push(issue_resp(1, initial_body));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        responses.push(issue_resp(1, expected_after));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            repo,
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        )
        .with_dependency_source(DependencySource::Merged);

        let outcome = coord
            .apply_mutation(&BacklogMutation::complete(19))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::Updated {
                verify_retries: 0,
                no_op: false,
            }
        );

        let calls = gh.executor_for_test().calls();
        // Verify GraphQL blockedBy prefetch ran BEFORE lock ref creation!
        let graphql_idx = calls
            .iter()
            .position(|c| c.endpoint == "/graphql")
            .expect("expected pre-lock GraphQL blockedBy prefetch");
        let lock_acquire_idx = calls
            .iter()
            .position(|c| c.method == "POST" && c.endpoint.ends_with("/git/refs"))
            .expect("expected lock acquire POST /git/refs");
        assert!(
            graphql_idx < lock_acquire_idx,
            "merged-mode blockedBy prefetch must run before acquiring refs/fabrica/locks/backlog"
        );
        // Never delete closed native blocked_by edges!
        assert!(
            calls
                .iter()
                .all(|c| !c.endpoint.contains("/dependencies/blocked_by")),
            "Stage 6 must never delete native blocked_by edges"
        );

        let patch = calls
            .iter()
            .find(|c| c.method == "PATCH")
            .expect("expected backlog PATCH");
        let patched_body = patch.body.as_deref().unwrap();
        assert!(patched_body.contains(
            "| 22 | #22 Still blocked by open native | `backlog` | | Blocked on prerequisites | None |"
        ));
        assert!(patched_body.contains(
            "| 23 | #23 Unblocked (native #19 CLOSED COMPLETED) | `backlog` | | Ready for implementation | None |"
        ));
        assert!(patched_body.contains(
            "| 24 | #24 Still blocked by redacted native | `backlog` | | Blocked on prerequisites | None |"
        ));
        assert!(patched_body.contains(
            "| 25 | #25 Still blocked by OPEN matching #19 | `backlog` | | Blocked on prerequisites | None |"
        ));
        assert!(patched_body.contains(
            "| 26 | #26 Still blocked by NOT_PLANNED matching #19 | `backlog` | | Blocked on prerequisites | None |"
        ));
        assert!(patched_body.contains(
            "| 27 | #27 Still blocked by DUPLICATE matching #19 | `backlog` | | Blocked on prerequisites | None |"
        ));
    }

    #[tokio::test]
    async fn stage6_complete_merged_mode_conflict_retry_fences_after_new_dependent_hydration() {
        let repo = "example-org/example-repo";
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `backlog` | `@agent-alpha` | PR #40 awaiting checks/review | None |
| 22 | #22 Initial dependent | `backlog` | | Blocked on prerequisites | #19 |
";
        // Concurrent human save reverted removal of #19 and introduced a new dependent row #25.
        let human_overwrote_with_new_dep = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `backlog` | `@agent-alpha` | PR #40 awaiting checks/review | None |
| 22 | #22 Initial dependent | `backlog` | | Blocked on prerequisites | #19 |
| 25 | #25 Newly added dependent | `backlog` | | Blocked on prerequisites | #19 |
";
        // While hydrating #25 outlasted the lease, another peer added row #26 under its own lock.
        let reacquired_body_with_peer_edit = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `backlog` | `@agent-alpha` | PR #40 awaiting checks/review | None |
| 22 | #22 Initial dependent | `backlog` | | Blocked on prerequisites | #19 |
| 25 | #25 Newly added dependent | `backlog` | | Blocked on prerequisites | #19 |
| 26 | #26 Peer added while lease expired | `agent` | | Ready for implementation | None |
";
        let verified_after_retry = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Initial dependent | `backlog` | | Ready for implementation | None |
| 25 | #25 Newly added dependent | `backlog` | | Blocked on prerequisites | None |
| 26 | #26 Peer added while lease expired | `agent` | | Ready for implementation | None |
";

        let initial_prefetch = json!({
            "data": {
                "repository": {
                    "i22": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 19, "state": "CLOSED", "stateReason": "COMPLETED", "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    }
                }
            }
        });
        let new_dep_hydration = json!({
            "data": {
                "repository": {
                    "i25": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 50, "state": "OPEN", "stateReason": null, "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    }
                }
            }
        });

        let mut responses = vec![
            // Pre-lock read + GraphQL prefetch for #22
            issue_resp(1, initial_body),
            http_resp(
                200,
                "OK",
                "Thu, 10 Dec 2026 18:30:00 GMT",
                &initial_prefetch.to_string(),
            ),
        ];
        responses.extend(acquire_sequence("lock-sha-1"));
        // Initial read + pre-write fence + PATCH #1
        responses.push(issue_resp(1, initial_body));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET #1 -> sees human overwrite with new dependent #25
        responses.push(issue_resp(1, human_overwrote_with_new_dep));
        // Retry loop hydrates newly introduced #25 BEFORE pre-write fencing
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:55 GMT",
            &new_dep_hydration.to_string(),
        ));
        // Pre-write fencing detects InsufficientTtl (5s left < 10s min) because hydration outlasted lease!
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:55 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        // Release old lease and re-acquire lock-sha-2 (tree sha cached)
        responses.extend(release_sequence("lock-sha-1"));
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:56 GMT",
            r#"{"sha":"lock-sha-2","message":"ok","committer":{"date":"2026-12-10T18:30:56Z"}}"#,
        ));
        responses.push(http_resp(
            201,
            "Created",
            "Thu, 10 Dec 2026 18:30:56 GMT",
            "{}",
        ));
        // Re-fetch Backlog Issue uncached under lock-sha-2 -> includes peer edit #26
        responses.push(issue_resp(1, reacquired_body_with_peer_edit));
        // Final pre-write fencing on lock-sha-2 immediately before PATCH #2
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:57 GMT",
            r#"{"object":{"sha":"lock-sha-2"}}"#,
        ));
        // PATCH #2
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:57 GMT", "{}"));
        // Verification GET #2 succeeds
        responses.push(issue_resp(1, verified_after_retry));
        responses.extend(release_sequence("lock-sha-2"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            repo,
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        )
        .with_dependency_source(DependencySource::Merged);

        let outcome = coord
            .apply_mutation(&BacklogMutation::complete(19))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::Updated {
                verify_retries: 1,
                no_op: false,
            }
        );

        let calls = gh.executor_for_test().calls();
        let patches: Vec<(usize, &_)> = calls
            .iter()
            .enumerate()
            .filter(|(_, c)| c.method == "PATCH")
            .collect();
        assert_eq!(patches.len(), 2);
        let (second_patch_idx, second_patch) = patches[1];
        assert_eq!(
            calls[second_patch_idx - 1].method,
            "GET",
            "final call before retry PATCH must be lock fencing GET"
        );
        assert!(
            calls[second_patch_idx - 1]
                .endpoint
                .ends_with("/git/ref/fabrica/locks/backlog"),
            "no GraphQL hydration may occur between final lock fence and retry PATCH, got {}",
            calls[second_patch_idx - 1].endpoint
        );
        let second_patch_body = second_patch.body.as_deref().unwrap();
        assert!(second_patch_body.contains("#26 Peer added while lease expired"));
        assert!(second_patch_body.contains(
            "| 22 | #22 Initial dependent | `backlog` | | Ready for implementation | None |"
        ));
        assert!(second_patch_body.contains(
            "| 25 | #25 Newly added dependent | `backlog` | | Blocked on prerequisites | None |"
        ));
    }

    #[tokio::test]
    async fn claim_conflict_retry_merged_mode_rejects_hybrid_cycle_with_completed_direct_prereq() {
        let repo = "example-org/example-repo";
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 10 | #10 Candidate row | `backlog` | | Ready for implementation | None |
";
        // Concurrent human edit reverted our claim and added Markdown prerequisite #11,
        // where #11 is already CLOSED (COMPLETED) (and not in the table) but carries a native
        // blockedBy chain back to #10 through off-table #12.
        let human_added_hybrid_cycle = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 10 | #10 Candidate row | `backlog` | | Ready for implementation | #11 |
";
        let hybrid_cycle_graphql = json!({
            "data": {
                "repository": {
                    "i10": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 0,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": []
                        }
                    },
                    "i11": {
                        "__typename": "Issue", "state": "CLOSED", "stateReason": "COMPLETED",
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 12, "state": "OPEN", "stateReason": null, "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    }
                }
            }
        });

        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(live_issue_resp(10, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET #1 -> sees human edit adding #11
        responses.push(issue_resp(1, human_added_hybrid_cycle));
        // Retry precondition hydrates #10 and #11, then discovers the cycle through #12.
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            &hybrid_cycle_graphql.to_string(),
        ));
        responses.push(blocker_graph(12, &[10]));
        // Rollback non-bot assignee DELETE /repos/.../issues/10/assignees
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:12 GMT", "{}"));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            repo,
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        )
        .with_dependency_source(DependencySource::Merged);

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(10, "agent-alpha"))
            .await
            .unwrap();
        match outcome {
            BacklogMutationOutcome::ConflictAbortedHumanSuperseded {
                details,
                claim_rolled_back,
            } => {
                assert!(claim_rolled_back);
                assert!(
                    details.contains("cyclic"),
                    "expected cyclic prerequisite abort reason, got: {details}"
                );
            }
            other => panic!("expected ConflictAbortedHumanSuperseded, got {other:?}"),
        }

        let calls = gh.executor_for_test().calls();
        assert_eq!(
            calls.iter().filter(|c| c.method == "PATCH").count(),
            1,
            "must not send a second PATCH when retry introduces a hybrid cycle"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.method == "DELETE" && c.endpoint.ends_with("/issues/10/assignees"))
                .count(),
            1,
            "must roll back non-bot assignee when aborting on hybrid cycle"
        );
        let events = sink.events();
        assert!(events.iter().any(|e| {
            e.event == events::BACKLOG_PREREQUISITE_ANOMALY
                && e.issue_number == Some(10)
                && e.fields["reason_code"] == json!("cyclic_prerequisite")
        }));
    }

    #[tokio::test]
    async fn claim_conflict_retry_non_bot_rolls_back_assignee_when_native_lookup_fails() {
        let repo = "example-org/example-repo";
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 10 | #10 Candidate without table prereqs | `backlog` | | Ready for implementation | None |
";

        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(live_issue_resp(10, &[], &["agent-alpha"]));
        responses.push(open_prs_resp(&[]));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        // Verification GET #1 -> sees unclaimed row (overwritten by concurrent human edit)
        responses.push(issue_resp(1, initial_body));
        // Native blockedBy GraphQL hydration fails with a non-retryable 403 API error!
        responses.push(http_resp(
            403,
            "Forbidden",
            "Thu, 10 Dec 2026 18:30:11 GMT",
            r#"{"message":"GraphQL blockedBy denied"}"#,
        ));
        // Non-bot assignee rollback must execute before propagating the error!
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:12 GMT", "{}"));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            repo,
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        )
        .with_dependency_source(DependencySource::Merged);

        let err = coord
            .apply_mutation(&BacklogMutation::claim(10, "agent-alpha"))
            .await
            .expect_err("failed native prerequisite lookup must return an error");
        assert!(
            matches!(
                err,
                BacklogCoordinatorError::Gh(GhError::ApiStatus {
                    status_code: 403,
                    ..
                })
            ),
            "expected Gh(ApiStatus 403), got {err:?}"
        );

        let calls = gh.executor_for_test().calls();
        assert_eq!(
            calls.iter().filter(|c| c.method == "PATCH").count(),
            1,
            "must not send a second PATCH when native lookup fails"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.method == "DELETE" && c.endpoint.ends_with("/issues/10/assignees"))
                .count(),
            1,
            "must roll back non-bot assignee when conflict retry native lookup fails"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|c| {
                    c.method == "DELETE" && c.endpoint.ends_with("/git/refs/fabrica/locks/backlog")
                })
                .count(),
            1,
            "must still release the backlog lock on error"
        );
    }

    #[tokio::test]
    async fn stage6_complete_native_mode_removes_row_without_rewriting_prerequisites_or_edges() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 19 | #19 Completed story | `backlog` | `@agent-alpha` | PR #40 awaiting checks/review | None |
| 22 | #22 Dependent story | `backlog` | | Blocked on prerequisites | #19 |
";
        let expected_after = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 22 | #22 Dependent story | `backlog` | | Blocked on prerequisites | #19 |
";
        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        responses.push(issue_resp(1, expected_after));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        )
        .with_dependency_source(DependencySource::Native);

        let outcome = coord
            .apply_mutation(&BacklogMutation::complete(19))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::Updated {
                verify_retries: 0,
                no_op: false,
            }
        );

        let calls = gh.executor_for_test().calls();
        assert!(calls.iter().all(|c| c.endpoint != "/graphql"));
        assert!(
            calls
                .iter()
                .all(|c| !c.endpoint.contains("/dependencies/blocked_by"))
        );

        let patch = calls
            .iter()
            .find(|c| c.method == "PATCH")
            .expect("expected backlog PATCH");
        assert!(patch.body.as_deref().unwrap().contains(
            "| 22 | #22 Dependent story | `backlog` | | Blocked on prerequisites | #19 |"
        ));
    }

    #[tokio::test]
    async fn in_lock_claim_ignores_trace_only_pr_with_forged_hash_and_untrusted_fork() {
        let initial_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | | | None |
";
        let expected_after = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 9 | #9 Parser | `backlog` | `@agent-alpha[bot]` | In progress | None |
";
        let valid_trace_9 =
            fabrica_core::telemetry::compute_issue_trace_id("example-org/example-repo", 9);

        let forged_hash_pr = pr_json(
            51,
            "open",
            "feat/forged-trace",
            "<!-- fabrica:trace v=1 issue=9 trace_id=0123456789abcdef0123456789abcdef claimed_at=2026-12-10T18:30:00Z -->",
            "agent-beatriz[bot]",
            &[],
        );
        let untrusted_fork_pr = json!({
            "number": 52,
            "title": "PR #52",
            "body": format!(
                "<!-- fabrica:trace v=1 issue=9 trace_id={valid_trace_9} claimed_at=2026-12-10T18:30:00Z -->"
            ),
            "state": "open",
            "user": { "login": "external-forker", "type": "User" },
            "head": {
                "ref": "feat/fork-trace",
                "sha": "a".repeat(40),
                "repo": { "full_name": "external-forker/example-repo" }
            },
            "base": {
                "ref": "main",
                "sha": "b".repeat(40),
                "repo": { "full_name": "example-org/example-repo" }
            },
            "labels": [],
            "assignees": []
        });

        let mut responses = acquire_sequence("lock-sha-1");
        responses.push(issue_resp(1, initial_body));
        responses.push(live_issue_resp(9, &[], &[]));
        responses.push(open_prs_resp(&[forged_hash_pr, untrusted_fork_pr]));
        responses.push(closing_issues_resp(&[(51, None), (52, None)]));
        // Collaborator permission check for explicit non-bot fork author returns read-only.
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:08 GMT",
            r#"{"permission":"read"}"#,
        ));
        // Lock fence + PATCH + post-write verify + release.
        responses.push(http_resp(
            200,
            "OK",
            "Thu, 10 Dec 2026 18:30:10 GMT",
            r#"{"object":{"sha":"lock-sha-1"}}"#,
        ));
        responses.push(http_resp(200, "OK", "Thu, 10 Dec 2026 18:30:10 GMT", "{}"));
        responses.push(issue_resp(1, expected_after));
        responses.extend(release_sequence("lock-sha-1"));

        let exec = QueueExecutor::new(responses);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let metrics = NoopMetricsSinkPort;
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 18, 30, 0).unwrap();

        let coord = BacklogCoordinator::with_runtime(
            &gh,
            "example-org/example-repo",
            1,
            Some("main".to_string()),
            LocksConfig::default(),
            "agent-alpha[bot]",
            "run-1",
            &sink,
            &metrics,
            corr(),
            TestRuntime::new(now),
        )
        .with_trusted_actor_policy(TrustedActorPolicy::new(
            "agent-alpha[bot]",
            ["agent-beatriz[bot]"],
        ));

        let outcome = coord
            .apply_mutation(&BacklogMutation::claim(9, "agent-alpha[bot]"))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BacklogMutationOutcome::Updated {
                verify_retries: 0,
                no_op: false,
            }
        );
    }

    #[tokio::test]
    async fn sync_backlog_dependencies_dry_run_and_apply_are_idempotent_without_editing_backlog() {
        let backlog_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 10 | #10 Base | `backlog` | | Ready for implementation | None |
| 11 | #11 Needs 10 | `backlog` | | Blocked on prerequisites | #10 |
| 12 | #12 Already linked & missing | `backlog` | | Blocked on prerequisites | #10, #11 |
| 13 | #13 Cyclic A | `backlog` | | Blocked on prerequisites | #14 |
| 14 | #14 Cyclic B | `backlog` | | Blocked on prerequisites | #13 |
| 15 | #15 Missing prereq | `backlog` | | Blocked on prerequisites | #999 |
| bad | Not a valid row | `backlog` | | | #10 |
";
        let probe_ok = http_resp(
            200,
            "OK",
            "Tue, 15 Dec 2026 11:00:00 GMT",
            r#"{"data":{"repository":{"owner":{"__typename":"User"},"issues":{"nodes":[{"blockedBy":{"totalCount":1}}]}}}}"#,
        );
        let empty_bb = json!({"totalCount": 0, "pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": []});
        let batch_resp = http_resp(
            200,
            "OK",
            "Tue, 15 Dec 2026 11:00:01 GMT",
            &json!({
                "data": {
                    "repository": {
                        "i10": {"__typename": "Issue", "state": "OPEN", "stateReason": null, "blockedBy": empty_bb},
                        "i11": {"__typename": "Issue", "state": "OPEN", "stateReason": null, "blockedBy": empty_bb},
                        "i12": {
                            "__typename": "Issue",
                            "state": "OPEN",
                            "stateReason": null,
                            "blockedBy": {
                                "totalCount": 1,
                                "pageInfo": {"hasNextPage": false, "endCursor": null},
                                "nodes": [{
                                    "number": 10,
                                    "state": "OPEN",
                                    "stateReason": null,
                                    "repository": {"nameWithOwner": "example-org/example-repo"}
                                }]
                            }
                        },
                        "i13": {"__typename": "Issue", "state": "OPEN", "stateReason": null, "blockedBy": empty_bb},
                        "i14": {"__typename": "Issue", "state": "OPEN", "stateReason": null, "blockedBy": empty_bb},
                        "i15": {"__typename": "Issue", "state": "OPEN", "stateReason": null, "blockedBy": empty_bb},
                        "i999": null
                    }
                }
            })
            .to_string(),
        );

        // 1. Dry-run makes zero write calls and never mutates the Backlog Issue.
        let dry_exec = QueueExecutor::new(vec![
            probe_ok.clone(),
            issue_resp(1, backlog_body),
            batch_resp.clone(),
        ]);
        let dry_gh = GhClient::with_executor(dry_exec, None, SecretRedactor::new()).without_sleep();
        let dry_out =
            sync_backlog_dependencies(&dry_gh, "example-org/example-repo", 1, false).await;
        assert!(dry_out.report.ok);
        assert!(dry_out.report.dry_run);
        assert!(!dry_out.capability_unsupported);
        assert_eq!(dry_out.report.malformed_rows_skipped, 1);
        assert_eq!(dry_out.report.summary.total_edges, 6);
        assert_eq!(dry_out.report.summary.would_create, 2); // 11<-10, 12<-11
        assert_eq!(dry_out.report.summary.already_exists, 1); // 12<-10
        assert_eq!(dry_out.report.summary.skipped, 3); // 13<-14, 14<-13, 15<-999
        assert_eq!(dry_out.report.summary.created, 0);
        assert_eq!(dry_out.report.summary.failed, 0);

        let dry_calls = dry_gh.executor_for_test().calls();
        assert!(dry_calls.iter().all(|c| c.method != "PATCH"));
        assert!(
            dry_calls
                .iter()
                .all(|c| !c.endpoint.contains("/dependencies/blocked_by"))
        );

        // 2. Apply creates only missing valid non-cyclic edges (#11<-#10 newly created,
        //    #12<-#11 idempotent duplicate 422), never mutating the Backlog Issue body.
        let issue_10_meta = http_resp(
            200,
            "OK",
            "Tue, 15 Dec 2026 11:00:02 GMT",
            r#"{"id":90010,"number":10,"title":"Base","state":"open","labels":[],"assignees":[]}"#,
        );
        let issue_11_meta = http_resp(
            200,
            "OK",
            "Tue, 15 Dec 2026 11:00:03 GMT",
            r#"{"id":90011,"number":11,"title":"Needs 10","state":"open","labels":[],"assignees":[]}"#,
        );
        let add_created = http_resp(201, "Created", "Tue, 15 Dec 2026 11:00:02 GMT", "{}");
        let add_dup_422 = GhCommandOutput {
            status_code: 1,
            stdout: "HTTP/2.0 422 Unprocessable Entity\r\nDate: Tue, 15 Dec 2026 11:00:03 GMT\r\n\r\n{\"message\":\"Blocked by issue already exists\"}".to_string(),
            stderr: String::new(),
        };

        let apply_exec = QueueExecutor::new(vec![
            probe_ok,
            issue_resp(1, backlog_body),
            batch_resp,
            issue_10_meta,
            add_created,
            issue_11_meta,
            add_dup_422,
        ]);
        let apply_gh =
            GhClient::with_executor(apply_exec, None, SecretRedactor::new()).without_sleep();
        let apply_out =
            sync_backlog_dependencies(&apply_gh, "example-org/example-repo", 1, true).await;
        assert!(apply_out.report.ok);
        assert!(!apply_out.report.dry_run);
        assert_eq!(apply_out.report.summary.created, 1);
        assert_eq!(apply_out.report.summary.already_exists, 2);
        assert_eq!(apply_out.report.summary.skipped, 3);
        assert_eq!(apply_out.report.summary.failed, 0);

        let apply_calls = apply_gh.executor_for_test().calls();
        assert!(
            apply_calls.iter().all(|c| c.method != "PATCH"),
            "sync-dependencies must never edit Backlog Issue Markdown"
        );
        let add_calls: Vec<_> = apply_calls
            .iter()
            .filter(|c| c.endpoint.contains("/dependencies/blocked_by"))
            .collect();
        assert_eq!(add_calls.len(), 2);
        assert_eq!(
            add_calls[0].endpoint,
            "/repos/example-org/example-repo/issues/11/dependencies/blocked_by"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(add_calls[0].body.as_deref().unwrap())
                .unwrap(),
            json!({"issue_id": 90010})
        );
        assert_eq!(
            add_calls[1].endpoint,
            "/repos/example-org/example-repo/issues/12/dependencies/blocked_by"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(add_calls[1].body.as_deref().unwrap())
                .unwrap(),
            json!({"issue_id": 90011})
        );
    }

    #[tokio::test]
    async fn sync_backlog_dependencies_fails_fast_when_host_lacks_blocked_by() {
        let undefined_field = http_resp(
            200,
            "OK",
            "Tue, 15 Dec 2026 11:01:00 GMT",
            r#"{"errors":[{"type":"undefinedField","path":["query","repository","issues","nodes","blockedBy"],"message":"Field 'blockedBy' doesn't exist on type 'Issue'"}]}"#,
        );
        let rest_repo = http_resp(
            200,
            "OK",
            "Tue, 15 Dec 2026 11:01:01 GMT",
            r#"{"default_branch":"main","owner":{"type":"Organization"}}"#,
        );
        let exec = QueueExecutor::new(vec![undefined_field, rest_repo]);
        let gh = GhClient::with_executor(exec, None, SecretRedactor::new()).without_sleep();

        let out = sync_backlog_dependencies(&gh, "acme/legacy-ghes", 1, true).await;
        assert!(!out.report.ok);
        assert!(out.capability_unsupported);
        assert!(
            out.report
                .error
                .as_deref()
                .is_some_and(|e| e.contains("blocked_by") && e.contains("Organization"))
        );
    }
}
