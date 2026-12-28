use super::{ReviewHistory, ReviewProgress};
use crate::runner::{AgentError, IssueAgentRunner};
use fabrica_core::agent::{AgentPullRequest, LABEL_NEEDS_REVIEW};
use fabrica_core::attempt::PrConversationComment;
use fabrica_core::config::{FabricaConfig, LogLevel};
use fabrica_core::convergence::{
    ReviewDismissalOutcome, ReviewDismissalRequest, ReviewDismissalState,
    are_required_approvals_met, count_distinct_peer_approvals,
};
use fabrica_core::telemetry::{CorrelationContext, LogRecord};
use serde_json::{Map, json};
use std::ops::ControlFlow;

/// Only constructed from the validated, unrepaired review and its successful POST.
pub(super) struct SubstituteApproval {
    pub id: u64,
    pub body: String,
    pub comments: Vec<PrConversationComment>,
    pub history: ReviewHistory,
}

impl IssueAgentRunner {
    pub(super) async fn reconcile_substitute_approval(
        &self,
        pr: &AgentPullRequest,
        corr: &CorrelationContext,
        progress: &mut ReviewProgress,
        mut approval: SubstituteApproval,
    ) -> Result<(usize, bool), AgentError> {
        let author = pr.author.as_deref().unwrap_or_default();
        let requests: Vec<_> = approval
            .history
            .reviews
            .iter()
            .filter(|r| approval.history.targets.iter().any(|t| t.review_id == r.id))
            .map(|r| ReviewDismissalRequest {
                review_id: r.id,
                original_reviewer: r.author.clone(),
                review_sha: r.commit_id.clone().unwrap_or_default(),
                approval_id: approval.id,
                substitute_reviewer: self.ctx.agent_login.clone(),
                head_sha: pr.head_sha.clone(),
                reason: format!(
                    "Independent verification of all prior findings on PR #{}.",
                    pr.number
                ),
            })
            .collect();

        let mut failure = None;
        for request in &requests {
            let (outcome, error) = match self
                .dismiss_verified_review(pr, progress, &approval, request)
                .await
            {
                Ok(outcome) => (outcome, None),
                Err(err) => (ReviewDismissalOutcome::Unknown, Some(err)),
            };
            let name = self.record_dismissal(corr, request, outcome, error.as_ref());
            if !matches!(
                outcome,
                ReviewDismissalOutcome::Verified | ReviewDismissalOutcome::AlreadySuperseded
            ) {
                failure = Some((request, name));
                break;
            }
            // The next target must see exactly the previous write, not a changed discussion.
            for review in &mut approval.history.reviews {
                if review.id == request.review_id {
                    review.state = "DISMISSED".into();
                }
            }
            approval
                .history
                .targets
                .retain(|t| t.review_id != request.review_id);
        }

        let github = &self.ports.github;
        let reviews = github.get_pr_reviews(&self.ctx.repo, pr.number).await?;
        let ControlFlow::Continue(live) = self.check_review_freshness(pr, true, progress).await?
        else {
            let count = count_distinct_peer_approvals(author, None, &pr.head_sha, &reviews).len();
            return Ok((count, false));
        };
        let count = count_distinct_peer_approvals(
            author,
            live.head_pusher.as_deref(),
            &pr.head_sha,
            &reviews,
        )
        .len();
        if let Some((request, outcome)) = failure {
            let note = format!(
                "PR #{}: `{}` could not confirm dismissal after submitting review {} on `{}`. Target: `{}` review {} ({outcome}). Check the current head and outstanding reviews before recovery.",
                pr.number,
                request.substitute_reviewer,
                request.approval_id,
                request.head_sha,
                request.original_reviewer,
                request.review_id
            );
            if let Err(error) = github
                .comment_issue(&self.ctx.repo, pr.number, &self.redact(&note))
                .await
            {
                self.ports.telemetry.emit(LogRecord::new(
                    LogLevel::Warn,
                    "review.dismissal_note_failed",
                    corr,
                    self.ports.runtime.now_utc(),
                    Map::from_iter([
                        ("review_id".into(), json!(request.review_id)),
                        ("error".into(), json!(self.redact(&error.to_string()))),
                    ]),
                ));
            }
            return Ok((count, false));
        }
        let remove = !requests.is_empty()
            && are_required_approvals_met(
                author,
                live.head_pusher.as_deref(),
                &pr.head_sha,
                self.config.review.required_approvals,
                live.decision.as_deref(),
                &reviews,
            )
            && requests.iter().all(|request| {
                request.inspect(author, &pr.head_sha, &reviews) == ReviewDismissalState::Dismissed
            });
        if remove {
            github
                .remove_issue_label(&self.ctx.repo, pr.number, LABEL_NEEDS_REVIEW)
                .await?;
        }
        Ok((count, remove))
    }

    async fn dismiss_verified_review(
        &self,
        pr: &AgentPullRequest,
        progress: &mut ReviewProgress,
        approval: &SubstituteApproval,
        request: &ReviewDismissalRequest,
    ) -> Result<ReviewDismissalOutcome, AgentError> {
        let policy = self.config.trusted_actor_policy(&self.ctx.agent_login);
        let mut live = self.review_history(pr).await?;
        let author = pr.author.as_deref().unwrap_or_default();
        if request.inspect(author, &pr.head_sha, &live.reviews) != ReviewDismissalState::Actionable
            || !live
                .reviews
                .iter()
                .any(|r| r.id == approval.id && r.body.lines().eq(approval.body.lines()))
        {
            return Ok(ReviewDismissalOutcome::Stale);
        }
        live.reviews.retain(|r| r.id != approval.id);
        if live != approval.history {
            return Ok(ReviewDismissalOutcome::Stale);
        }
        // CLI/environment overrides and explicit config are fixed for this runner.
        // A default-branch allowlist can be revoked during the model session.
        if self.ctx.explicit_config_path.is_none()
            && self.ctx.cli_overrides.trusted_agent_logins.is_none()
            && self.ctx.env_overrides.trusted_agent_logins.is_none()
        {
            let yaml = self.ports.git.refresh_origin_main_config()?;
            let current = FabricaConfig::load_from_yaml_str(
                yaml.as_deref(),
                &self.ctx.env_overrides,
                &self.ctx.cli_overrides,
            )
            .map_err(|err| AgentError::FatalConfig(err.to_string()))?;
            if current
                .trusted_actor_policy(&self.ctx.agent_login)
                .trusted_logins()
                != policy.trusted_logins()
            {
                return Ok(ReviewDismissalOutcome::Stale);
            }
        }
        let ControlFlow::Continue(live) = self.check_review_freshness(pr, true, progress).await?
        else {
            return Ok(ReviewDismissalOutcome::Stale);
        };
        if live.comments != approval.comments {
            return Ok(ReviewDismissalOutcome::Stale);
        }
        Ok(self
            .ports
            .github
            .dismiss_pr_review(&self.ctx.repo, pr.number, request, &policy)
            .await?)
    }

    fn record_dismissal(
        &self,
        corr: &CorrelationContext,
        request: &ReviewDismissalRequest,
        outcome: ReviewDismissalOutcome,
        error: Option<&AgentError>,
    ) -> &'static str {
        let mut fields = Map::new();
        fields.insert(
            "original_reviewer".into(),
            json!(self.redact(&request.original_reviewer)),
        );
        fields.insert(
            "substitute_reviewer".into(),
            json!(self.redact(&request.substitute_reviewer)),
        );
        fields.insert("review_id".into(), json!(request.review_id));
        fields.insert("review_sha".into(), json!(request.review_sha));
        fields.insert("approval_id".into(), json!(request.approval_id));
        let (level, name) = match outcome {
            ReviewDismissalOutcome::Verified => (LogLevel::Info, "verified"),
            ReviewDismissalOutcome::AlreadySuperseded => (LogLevel::Info, "already_superseded"),
            ReviewDismissalOutcome::Stale => (LogLevel::Warn, "stale"),
            ReviewDismissalOutcome::Unknown => (LogLevel::Warn, "unknown"),
            ReviewDismissalOutcome::DeniedOrUnsupported { status_code } => {
                fields.insert("status_code".into(), json!(status_code));
                (LogLevel::Warn, "denied_or_unsupported")
            }
        };
        fields.insert("outcome".into(), json!(name));
        if let Some(err) = error {
            fields.insert("error".into(), json!(self.redact(&err.to_string())));
        }
        self.ports.telemetry.emit(LogRecord::new(
            level,
            "review.dismissal",
            corr,
            self.ports.runtime.now_utc(),
            fields,
        ));
        name
    }
}
