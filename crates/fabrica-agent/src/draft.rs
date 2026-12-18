use crate::runner::{AgentError, IssueAgentRunner};
use fabrica_core::agent::{AgentPullRequest, DraftTransitionOutcome};
use fabrica_core::config::LogLevel;
use fabrica_core::convergence::{
    AuthoredPrDecision, CheckRunInfo, CiCheckStatus, CiChecksSummary, CiReadMode,
    is_draft_promotion_candidate,
};
use fabrica_core::telemetry::{CorrelationContext, LogRecord, events};
use serde_json::{Map, json};
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

static UNSUPPORTED_REPOS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub(crate) enum DraftChange {
    CiPassed,
    CiNotRequired,
    Stage5Rework,
    Stage5PushNoCiWait,
    Stage6Entry,
}

impl IssueAgentRunner {
    /// Return the checks for foreground selection even if the Draft stays queued.
    pub(crate) async fn reconcile_draft(
        &self,
        pr: &AgentPullRequest,
        issue: Option<u64>,
    ) -> Result<Option<(Vec<CheckRunInfo>, CiChecksSummary)>, AgentError> {
        if !is_draft_promotion_candidate(pr, &self.ctx.agent_login, &self.ctx.default_branch)
            || !self.draft_lifecycle_enabled()
        {
            return Ok(None);
        }
        let checks = self
            .read_ci_checks(&pr.head_sha, CiReadMode::Uncached)
            .await?;
        let summary = self.head_ci(&pr.head_sha, &checks);
        if self.authored_pr_decision(pr, &pr.head_sha, &summary)
            == AuthoredPrDecision::EligibleForPromotion
        {
            // GitHub's Ready mutation accepts only a node ID. Recheck the live PR
            // against the checked head and resolved default branch before promotion.
            let mut live = self
                .ports
                .github
                .get_pr_uncached(&self.ctx.repo, pr.number)
                .await?
                .pr;
            if self.authored_pr_decision(&live, &pr.head_sha, &summary)
                == AuthoredPrDecision::EligibleForPromotion
            {
                let mut corr = self.pr_corr(issue, pr.number, None);
                corr.head_sha = Some(live.head_sha.clone());
                let reason = if summary.status == CiCheckStatus::NotRequired {
                    DraftChange::CiNotRequired
                } else {
                    DraftChange::CiPassed
                };
                self.change_draft_state(&mut live, reason, &corr).await?;
            }
        }
        Ok(Some((checks, summary)))
    }

    pub(crate) fn draft_lifecycle_enabled(&self) -> bool {
        self.config.review.draft_pr_lifecycle
            && !UNSUPPORTED_REPOS
                .lock()
                .expect("draft capability cache poisoned")
                .contains(&self.ctx.repo.to_ascii_lowercase())
    }

    pub(crate) fn record_draft_unsupported(
        &self,
        corr: &CorrelationContext,
        operation: &str,
        status_code: Option<u16>,
        details: &str,
    ) {
        if UNSUPPORTED_REPOS
            .lock()
            .expect("draft capability cache poisoned")
            .insert(self.ctx.repo.to_ascii_lowercase())
        {
            self.ports.telemetry.emit(LogRecord::new(
                LogLevel::Warn,
                events::PR_DRAFT_UNSUPPORTED,
                corr,
                self.ports.runtime.now_utc(),
                Map::from_iter([
                    ("operation".into(), json!(operation)),
                    ("status_code".into(), json!(status_code)),
                    ("details".into(), json!(self.redact(details))),
                ]),
            ));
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
