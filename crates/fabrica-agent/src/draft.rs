use crate::runner::{AgentError, CycleError, IssueAgentRunner};
use fabrica_core::agent::{
    AgentPullRequest, DraftTransitionOutcome, LABEL_NEEDS_REVIEW, has_any_label_ci,
};
use fabrica_core::config::{LogLevel, ReconciliationMode};
use fabrica_core::convergence::{
    AgentPullRequestDetail, AuthoredPrDecision, CheckRunInfo, CiCheckStatus, CiChecksSummary,
    CiReadMode, ForegroundReason, is_pr_mergeability_unknown, needs_pre_review_sync,
};
use fabrica_core::telemetry::{CorrelationContext, LogRecord, events};
use serde_json::{Map, json};
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

pub(crate) const MAX_MERGEABILITY_RETRIES: u32 = 3;

pub(crate) struct QueueObservation {
    pub checks: Vec<CheckRunInfo>,
    pub summary: CiChecksSummary,
    pub decision: AuthoredPrDecision,
}

static UNSUPPORTED_REPOS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub(crate) fn supported(repo: &str) -> bool {
    !UNSUPPORTED_REPOS
        .lock()
        .expect("draft capability cache poisoned")
        .contains(&repo.to_ascii_lowercase())
}

pub(crate) fn unsupported_warning(
    corr: &CorrelationContext,
    now: chrono::DateTime<chrono::Utc>,
    operation: &str,
    status_code: Option<u16>,
    details: &str,
) -> Option<LogRecord> {
    UNSUPPORTED_REPOS
        .lock()
        .expect("draft capability cache poisoned")
        .insert(corr.repo.to_ascii_lowercase())
        .then(|| {
            LogRecord::new(
                LogLevel::Warn,
                events::PR_DRAFT_UNSUPPORTED,
                corr,
                now,
                Map::from_iter([
                    ("operation".into(), json!(operation)),
                    ("status_code".into(), json!(status_code)),
                    ("details".into(), json!(details)),
                ]),
            )
        })
}

pub(crate) enum DraftChange {
    CiPassed,
    CiNotRequired,
    Stage5Rework,
    Stage5PushNoCiWait,
    Stage6Entry,
}

impl IssueAgentRunner {
    /// GitHub computes mergeability asynchronously after a push. Never follow
    /// that computation onto a replacement head or a retargeted PR.
    pub(crate) async fn review_head(
        &self,
        number: u64,
        head: &str,
        branch: &str,
        issue: u64,
        poll_unknown: bool,
    ) -> Result<Option<AgentPullRequestDetail>, AgentError> {
        let mut retries = 0;
        loop {
            let detail = self
                .ports
                .github
                .get_pr_uncached(&self.ctx.repo, number)
                .await?;
            let pr = &detail.pr;
            if !self.can_advance_owned_pr(pr)
                || pr.head_ref != branch
                || !pr.head_sha.eq_ignore_ascii_case(head)
                || !self.pr_links_issue_verified(pr, issue, None).await
            {
                return Ok(None);
            }
            if !poll_unknown
                || !is_pr_mergeability_unknown(&detail)
                || retries == MAX_MERGEABILITY_RETRIES
            {
                return Ok(Some(detail));
            }
            if self
                .ports
                .runtime
                .sleep_or_shutdown(Duration::from_secs(2))
                .await
            {
                return Ok(None);
            }
            retries += 1;
        }
    }

    /// Observation may promote a Draft but never performs a repair.
    pub(crate) async fn reconcile_review_queue(
        &self,
        pr: &AgentPullRequest,
        issue: u64,
    ) -> Result<Option<QueueObservation>, CycleError> {
        if !has_any_label_ci(&pr.labels, &[LABEL_NEEDS_REVIEW]) {
            return Ok(None);
        }
        let checks = self
            .read_ci_checks(&pr.head_sha, CiReadMode::Uncached)
            .await
            .map_err(CycleError::read)?;
        let summary = self.head_ci(&pr.head_sha, &checks);
        let mut decision = self.authored_pr_decision(pr, &pr.head_sha, &summary);
        if summary.status != CiCheckStatus::Unavailable
            && !matches!(
                decision,
                AuthoredPrDecision::Hold(_) | AuthoredPrDecision::Foreground(_)
            )
        {
            let promote = decision == AuthoredPrDecision::EligibleForPromotion;
            let Some(mut live) = self
                .review_head(pr.number, &pr.head_sha, &pr.head_ref, issue, promote)
                .await
                .map_err(CycleError::read)?
            else {
                return Ok(None);
            };
            decision = self.authored_pr_decision(&live.pr, &pr.head_sha, &summary);
            if matches!(decision, AuthoredPrDecision::Hold(_)) {
                return Ok(None);
            }
            if needs_pre_review_sync(&live, self.config.merge.mode) {
                decision = AuthoredPrDecision::Foreground(ForegroundReason::BaseSync);
            } else if promote && decision == AuthoredPrDecision::EligibleForPromotion {
                if !self
                    .issue_allows_work(issue)
                    .await
                    .map_err(CycleError::read)?
                {
                    return Ok(None);
                }
                let mut corr = self.pr_corr(Some(issue), pr.number, None);
                corr.head_sha = Some(live.pr.head_sha.clone());
                if self.config.reconciliation.mode == ReconciliationMode::Enabled {
                    self.promote_queued_draft(&live.pr, &corr).await;
                } else {
                    let reason = if summary.status == CiCheckStatus::NotRequired {
                        DraftChange::CiNotRequired
                    } else {
                        DraftChange::CiPassed
                    };
                    self.change_draft_state(&mut live.pr, reason, &corr).await?;
                }
            }
        }
        Ok(Some(QueueObservation {
            checks,
            summary,
            decision,
        }))
    }

    pub(crate) fn draft_lifecycle_enabled(&self) -> bool {
        self.config.review.draft_pr_lifecycle && supported(&self.ctx.repo)
    }

    pub(crate) fn record_draft_unsupported(
        &self,
        corr: &CorrelationContext,
        operation: &str,
        status_code: Option<u16>,
        details: &str,
    ) {
        if let Some(record) = unsupported_warning(
            corr,
            self.ports.runtime.now_utc(),
            operation,
            status_code,
            &self.redact(details),
        ) {
            self.ports.telemetry.emit(record);
        }
    }

    pub(crate) async fn change_draft_state(
        &self,
        pr: &mut AgentPullRequest,
        change: DraftChange,
        corr: &CorrelationContext,
    ) -> Result<(), AgentError> {
        let (draft, reason) = match change {
            DraftChange::CiPassed => (false, "ci_passed"),
            DraftChange::CiNotRequired => (false, "ci_not_required"),
            DraftChange::Stage5Rework => (true, "stage5_rework"),
            DraftChange::Stage5PushNoCiWait if self.config.review.wait_for_ci => return Ok(()),
            DraftChange::Stage5PushNoCiWait => (false, "stage5_push_no_ci_wait"),
            DraftChange::Stage6Entry => (false, "stage6_entry"),
        };
        if pr.is_draft == draft
            || !self.draft_lifecycle_enabled()
            || !pr.is_authored_by(&self.ctx.agent_login)
        {
            return Ok(());
        }

        let mut corr = corr.clone();
        // A pre-push conversion applies to the remote head, not the pending local commit.
        if draft {
            corr.head_sha = Some(pr.head_sha.clone());
        }
        let node_id = pr.node_id.as_deref();
        let outcome = if draft {
            self.ports.github.convert_pr_to_draft(node_id).await?
        } else {
            self.ports.github.mark_pr_ready_for_review(node_id).await?
        };
        match outcome {
            DraftTransitionOutcome::UnsupportedPlan { details } => {
                self.record_draft_unsupported(
                    &corr,
                    if draft {
                        "convert_to_draft"
                    } else {
                        "mark_ready"
                    },
                    None,
                    &details,
                );
                return Ok(());
            }
            DraftTransitionOutcome::Changed => self.ports.telemetry.emit(LogRecord::new(
                LogLevel::Info,
                events::PR_DRAFT_STATE_CHANGED,
                &corr,
                self.ports.runtime.now_utc(),
                Map::from_iter([
                    ("from".into(), json!(if draft { "ready" } else { "draft" })),
                    ("to".into(), json!(if draft { "draft" } else { "ready" })),
                    ("reason".into(), json!(reason)),
                ]),
            )),
            DraftTransitionOutcome::NoOp => {}
        }
        pr.is_draft = draft;
        Ok(())
    }
}
