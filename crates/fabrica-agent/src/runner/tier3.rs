//! Tier 3 proposals are poll-local. The lease holder must reproduce the
//! decision from the document it is about to patch, without rereading ages.

use super::{AgentError, IssueAgentRunner, OwnershipVerification, delivery, verify_sole_ownership};
use chrono::{DateTime, Utc};
use fabrica_core::agent::{
    AgentIssue, AgentPortError, AgentPullRequest, BacklogMutationStatus, BacklogOwners,
    BacklogScanSnapshot, DeferralEvidence, EligibleBacklogItem, TIER1_EXCLUDED_LABELS,
    TIER3_PREFERENCE_WINDOW, Tier3ClaimGuard, check_issue_eligible_for_in_lock_claim,
    count_extra_conwip_items, is_issue_eligible_for_tier3_claim, rank_tier3_candidates,
};
use fabrica_core::backlog::{
    BacklogMutation, ClaimConwipLimit, DependencySource, VerificationOutcome,
    parse_backlog_document, verify_backlog_mutation,
};
use fabrica_core::config::{EffectiveConflictPolicy, FabricaConfig, LogLevel};
use fabrica_core::copilot::BoxFuture;
use fabrica_core::telemetry::{CorrelationContext, LogRecord};
use serde_json::json;

pub(super) struct Selection<'a> {
    runner: &'a IssueAgentRunner,
    pub policy: EffectiveConflictPolicy,
    owners: &'a BacklogOwners,
    scan: &'a BacklogScanSnapshot,
    eligible: Vec<EligibleBacklogItem>,
    evidence: Option<DeferralEvidence>,
    pub first: u64,
    pub target: EligibleBacklogItem,
}

impl IssueAgentRunner {
    pub(super) fn active_issues(&self, issues: &[AgentIssue], tentative: Option<u64>) -> usize {
        issues
            .iter()
            .filter(|issue| {
                issue.is_open()
                    && !issue.is_pull_request
                    && self.ctx.backlog_target.issue_number() != Some(issue.number)
                    && !issue.has_any_label(TIER1_EXCLUDED_LABELS)
                    && !(tentative == Some(issue.number)
                        && !self.is_bot_actor()
                        && check_issue_eligible_for_in_lock_claim(issue, &self.ctx.agent_login)
                            .is_ok())
            })
            .map(|issue| issue.number)
            .chain(self.pending.issues.iter().copied())
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    }

    pub(super) fn claim_capacity(
        &self,
        scan: &BacklogScanSnapshot,
        prs: &[AgentPullRequest],
    ) -> Option<ClaimConwipLimit> {
        let max_active_backlog_items = self.config.limits.max_active_backlog_items as usize;
        let extra_pr_only_count = count_extra_conwip_items(scan, prs, &self.pending.issues);
        (scan.active_owner_count.saturating_add(extra_pr_only_count) < max_active_backlog_items)
            .then_some(ClaimConwipLimit {
                max_active_backlog_items,
                extra_pr_only_count,
            })
    }

    async fn live_candidate(
        &self,
        prs: &[AgentPullRequest],
        number: u64,
        tentative: Option<u64>,
    ) -> Result<Option<AgentIssue>, AgentPortError> {
        if self.pending.issues.contains(&number) {
            return Ok(None);
        }
        if let Some(pr) = self.find_open_linked_pr_verified(prs, number).await {
            if tentative.is_none() {
                self.emit_work_claim_skipped(
                    number,
                    pr.number,
                    "open_pr_exists",
                    pr.author.as_deref(),
                );
            }
            return Ok(None);
        }
        let issue = self
            .ports
            .github
            .get_issue_uncached(&self.ctx.repo, number)
            .await?;
        let eligible = if tentative == Some(number) {
            check_issue_eligible_for_in_lock_claim(&issue, &self.ctx.agent_login).is_ok()
        } else {
            is_issue_eligible_for_tier3_claim(&issue)
        };
        if issue.number != number {
            return Err(AgentPortError::GitHub(format!(
                "expected live issue #{number}"
            )));
        }
        Ok(eligible.then_some(issue))
    }

    pub(super) async fn select_tier3<'a>(
        &'a self,
        candidates: &mut std::slice::Iter<'_, EligibleBacklogItem>,
        scan: &'a BacklogScanSnapshot,
        owners: &'a BacklogOwners,
        prs: &[AgentPullRequest],
    ) -> Result<Option<(Selection<'a>, AgentIssue)>, AgentError> {
        let policy = self
            .config
            .backlog
            .effective_conflict_policy()
            .map_err(|e| AgentError::FatalConfig(e.to_string()))?;
        let mut eligible = Vec::new();
        let mut issues = Vec::new();
        for row in candidates.by_ref() {
            if self.ports.runtime.is_shutdown() {
                return Ok(None);
            }
            if let Some(issue) = self.live_candidate(prs, row.issue_number, None).await? {
                eligible.push(row.clone());
                issues.push(issue);
                if policy == EffectiveConflictPolicy::Off
                    || eligible.len() == TIER3_PREFERENCE_WINDOW
                {
                    break;
                }
            }
        }
        let owned = (policy != EffectiveConflictPolicy::Off
            && scan.malformed_row_count == 0
            && owners.0.len() == scan.active_owner_count
            && owners
                .0
                .iter()
                .map(|(_, item)| item.issue_number)
                .collect::<std::collections::BTreeSet<_>>()
                == scan.active_owner_issues)
            .then(|| {
                owners
                    .0
                    .iter()
                    .map(|(_, item)| item.clone())
                    .collect::<Vec<_>>()
            });
        let Some(choice) = rank_tier3_candidates(policy, &eligible, owned.as_deref()) else {
            return Ok(None);
        };
        let first = choice.first.issue_number;
        let evidence = match delivery::check_deferral(
            self.ports.github.as_ref(),
            &self.ctx.repo,
            policy,
            &eligible,
            choice.proposed.issue_number,
        )
        .await
        {
            Ok(evidence) => evidence,
            Err(error) => {
                self.ports.telemetry.emit(LogRecord::new(
                    LogLevel::Warn,
                    "work.deferral_unavailable",
                    &self.issue_corr(first, None),
                    self.ports.runtime.now_utc(),
                    [("error".into(), json!(self.redact(&error.to_string())))]
                        .into_iter()
                        .collect(),
                ));
                None
            }
        };
        let index = if evidence.is_some() {
            choice.bypassed.len()
        } else {
            0
        };
        let target = eligible[index].clone();
        Ok(Some((
            Selection {
                runner: self,
                policy,
                owners,
                scan,
                eligible,
                evidence,
                first,
                target,
            },
            issues.swap_remove(index),
        )))
    }

    fn claim_config_current(&self) -> Result<bool, AgentPortError> {
        let yaml = if let Some(path) = &self.ctx.explicit_config_path {
            Some(std::fs::read_to_string(path).map_err(|e| AgentPortError::Git(e.to_string()))?)
        } else {
            self.ports.git.refresh_origin_main_config()?
        };
        let mut fresh = FabricaConfig::load_from_yaml_str(
            yaml.as_deref(),
            &self.ctx.env_overrides,
            &self.ctx.cli_overrides,
        )
        .map_err(|e| AgentPortError::Backlog(e.to_string()))?;
        if fresh.backlog.dependency_source == DependencySource::Merged
            && self
                .work_graph_capabilities
                .as_ref()
                .is_some_and(|caps| !caps.blocked_by)
        {
            fresh.backlog.dependency_source = DependencySource::Table;
        }
        Ok(fresh.backlog == self.config.backlog
            && fresh.limits.max_active_issues_per_agent
                == self.config.limits.max_active_issues_per_agent
            && fresh.limits.max_active_backlog_items == self.config.limits.max_active_backlog_items
            && fresh
                .trusted_actor_policy(&self.ctx.agent_login)
                .trusted_logins()
                == self
                    .config
                    .trusted_actor_policy(&self.ctx.agent_login)
                    .trusted_logins())
    }

    /// A transport, verification or unlock error is not evidence that the
    /// PATCH failed. Never undo a user assignment on an unreadable result.
    pub(super) async fn reconcile_claim(
        &self,
        mutation: &BacklogMutation,
        error: AgentPortError,
    ) -> Result<bool, AgentPortError> {
        let Some(backlog) = self.ctx.backlog_target.issue_number() else {
            return Err(error);
        };
        let issue = self
            .ports
            .github
            .get_issue_uncached(&self.ctx.repo, backlog)
            .await?;
        let repo = Some(self.ctx.repo.as_str());
        let doc = parse_backlog_document(&issue.body, repo).map_err(|_| error.clone())?;
        let Some((_, _, row)) = doc.find_valid_row(mutation.issue_number()) else {
            if doc.malformed_rows().next().is_none() {
                return Ok(false);
            }
            return Err(error);
        };
        if !row
            .owner
            .as_deref()
            .is_some_and(|o| o.eq_ignore_ascii_case(&self.ctx.agent_login))
        {
            return Ok(false);
        }
        if verify_backlog_mutation(&issue.body, repo, mutation) != VerificationOutcome::Verified {
            return Err(error);
        }
        let live = self
            .ports
            .github
            .get_issue_uncached(&self.ctx.repo, mutation.issue_number())
            .await?;
        check_issue_eligible_for_in_lock_claim(&live, &self.ctx.agent_login).map_err(|_| error)?;
        Ok(true)
    }
}

impl Selection<'_> {
    pub fn guarded(&self) -> bool {
        self.policy != EffectiveConflictPolicy::Off
    }

    pub async fn still_unassigned(&self) -> Result<bool, AgentPortError> {
        let runner = self.runner;
        let issue = runner
            .ports
            .github
            .get_issue_uncached(&runner.ctx.repo, self.target.issue_number)
            .await?;
        Ok(issue.number == self.target.issue_number && is_issue_eligible_for_tier3_claim(&issue))
    }

    pub async fn verify_assignment(
        &self,
    ) -> Result<(AgentIssue, OwnershipVerification), AgentPortError> {
        let github = &self.runner.ports.github;
        let ctx = &self.runner.ctx;
        let number = self.target.issue_number;
        let live = github.get_issue_uncached(&ctx.repo, number).await?;
        let timeline = github
            .get_issue_assignment_timeline(&ctx.repo, number)
            .await?;
        let ownership = verify_sole_ownership(&ctx.agent_login, &live.assignees, &timeline);
        Ok((live, ownership))
    }

    pub async fn rollback(&self) -> Result<(), AgentPortError> {
        if self.guarded() {
            self.runner
                .try_unassign_self_if_user(self.target.issue_number)
                .await
        } else {
            self.runner
                .unassign_self_from_issue_if_user(self.target.issue_number)
                .await;
            Ok(())
        }
    }

    /// Only ordinary priority can advance through the old scan after a loss.
    pub async fn claim_lost(
        &self,
        corr: &CorrelationContext,
        status: BacklogMutationStatus,
    ) -> Result<bool, AgentPortError> {
        let number = self.target.issue_number;
        let (rolled_back, advance) = match status {
            BacklogMutationStatus::AbortedAlreadyClaimed {
                current_owner,
                claim_rolled_back,
            } => {
                self.runner.emit_work_claim_lost(
                    corr,
                    number,
                    "already_claimed",
                    Some(&current_owner),
                    None,
                    None,
                );
                (claim_rolled_back, true)
            }
            BacklogMutationStatus::AbortedIneligible {
                reason,
                claim_rolled_back,
            } => {
                self.runner.emit_work_claim_lost(
                    corr,
                    number,
                    "ineligible",
                    None,
                    Some(&reason),
                    None,
                );
                (claim_rolled_back, true)
            }
            BacklogMutationStatus::AbortedConwipCapReached {
                active,
                max,
                claim_rolled_back,
            } => {
                self.runner.emit_work_claim_lost(
                    corr,
                    number,
                    "conwip_cap_reached",
                    None,
                    None,
                    Some((active, max)),
                );
                (claim_rolled_back, false)
            }
            other => {
                if self.guarded() {
                    self.runner.emit_work_claim_lost(
                        corr,
                        number,
                        "claim_aborted",
                        None,
                        None,
                        None,
                    );
                }
                (
                    matches!(
                        other,
                        BacklogMutationStatus::AcquireExhaustedClaimRolledBack
                            | BacklogMutationStatus::ConflictAbortedHumanSuperseded {
                                claim_rolled_back: true,
                                ..
                            }
                            | BacklogMutationStatus::VerificationFailedClaimRolledBack { .. }
                    ),
                    false,
                )
            }
        };
        if !rolled_back {
            self.rollback().await?;
        }
        Ok(advance)
    }

    async fn recheck(
        &self,
        scan: &BacklogScanSnapshot,
        owners: &BacklogOwners,
    ) -> Result<Option<ClaimConwipLimit>, AgentPortError> {
        let runner = self.runner;
        let ctx = &runner.ctx;
        let github = &runner.ports.github;
        if owners != self.owners
            || scan.active_owner_count != self.scan.active_owner_count
            || scan.active_owner_issues != self.scan.active_owner_issues
            || scan.malformed_row_count != self.scan.malformed_row_count
            || !runner.claim_config_current()?
        {
            return Ok(None);
        }
        let prs = github.list_open_prs(&ctx.repo).await?;
        let limits = &runner.config.limits;
        let Some(capacity) = runner.claim_capacity(scan, &prs) else {
            return Ok(None);
        };
        let owned = if runner.is_bot_actor() {
            let mut issues = vec![];
            for (owner, item) in &owners.0 {
                if owner.eq_ignore_ascii_case(&ctx.agent_login) {
                    issues.push(
                        github
                            .get_issue_uncached(&ctx.repo, item.issue_number)
                            .await?,
                    );
                }
            }
            issues
        } else {
            github
                .list_assigned_open_issues(&ctx.repo, &ctx.agent_login)
                .await?
        };
        let tentative = Some(self.target.issue_number);
        if runner.active_issues(&owned, tentative) >= limits.max_active_issues_per_agent as usize {
            return Ok(None);
        }
        runner
            .poll_write_permission_cache
            .lock()
            .expect("permission cache")
            .clear();
        let mut matched = 0;
        for row in &scan.eligible_items {
            if runner.ports.runtime.is_shutdown() {
                return Ok(None);
            }
            let expected = self.eligible.get(matched);
            if runner
                .live_candidate(&prs, row.issue_number, tentative)
                .await?
                .is_some()
            {
                if expected != Some(row) {
                    return Ok(None);
                }
                matched += 1;
                if matched == TIER3_PREFERENCE_WINDOW {
                    break;
                }
            } else if expected.is_some_and(|item| item.issue_number == row.issue_number) {
                return Ok(None);
            }
        }
        // Identical ordered, tagged candidates and owners imply the same
        // deterministic ranking. Never upgrade a fallback during revalidation.
        Ok(
            (matched == self.eligible.len() && !runner.ports.runtime.is_shutdown())
                .then_some(capacity),
        )
    }
}

impl Tier3ClaimGuard for Selection<'_> {
    fn revalidate<'a>(
        &'a self,
        scan: &'a BacklogScanSnapshot,
        owners: &'a BacklogOwners,
    ) -> BoxFuture<'a, Result<Option<ClaimConwipLimit>, AgentPortError>> {
        Box::pin(self.recheck(scan, owners))
    }

    fn permits_write(&self, server_date: Option<DateTime<Utc>>) -> bool {
        !self.runner.ports.runtime.is_shutdown()
            && (self.first == self.target.issue_number
                || self.evidence.as_ref().is_some_and(|e| {
                    e.permits(
                        &self.runner.ctx.repo,
                        self.policy,
                        &self.eligible,
                        self.target.issue_number,
                        server_date,
                    )
                }))
    }
}
