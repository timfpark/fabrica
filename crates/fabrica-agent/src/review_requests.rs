use crate::runner::IssueAgentRunner;
use fabrica_core::agent::{AgentPortError, AgentPullRequest, ReviewRequestOutcome};
use fabrica_core::completion::human_review_request_target;
use fabrica_core::config::{HumanReviewRequestMode, LogLevel};
use fabrica_core::convergence::PrReview;
use fabrica_core::telemetry::{CorrelationContext, LogRecord, events};
use serde_json::{Map, json};

pub(crate) enum HumanReviewRequest<'a> {
    PeerEscalation {
        issue_number: u64,
    },
    Escalation {
        reviewer: Option<&'a str>,
    },
    Handoff {
        reviewer: Option<&'a str>,
        manual_merge_reviews: Option<&'a [PrReview]>,
    },
}

impl IssueAgentRunner {
    pub(crate) async fn request_human_review(
        &self,
        corr: &CorrelationContext,
        pr: &AgentPullRequest,
        request: HumanReviewRequest<'_>,
    ) {
        let mode = self.config.review.request_human_reviewers;
        let escalations = mode == HumanReviewRequestMode::All;
        let (context, enabled, reviewer, manual_merge) = match request {
            HumanReviewRequest::PeerEscalation { .. } => {
                ("stage4_escalation", escalations, None, None)
            }
            HumanReviewRequest::Escalation { reviewer } => {
                ("stage5_escalation", escalations, reviewer, None)
            }
            HumanReviewRequest::Handoff {
                reviewer,
                manual_merge_reviews,
            } => (
                "stage6_handoff",
                mode != HumanReviewRequestMode::Off,
                reviewer,
                manual_merge_reviews.map(|reviews| (pr.head_sha.as_str(), reviews)),
            ),
        };
        let mut fields = Map::new();
        fields.insert("context".into(), json!(context));
        fields.insert("reviewer".into(), json!(reviewer));
        let failed = |mut fields: Map<String, serde_json::Value>, error: AgentPortError| {
            fields.insert("status_code".into(), json!(null));
            fields.insert("reason".into(), json!(self.redact(&error.to_string())));
            self.ports.telemetry.emit(LogRecord::new(
                LogLevel::Warn,
                events::PR_REVIEW_REQUEST_FAILED,
                corr,
                self.ports.runtime.now_utc(),
                fields,
            ));
        };
        // Unlike Stages 5 and 6, Stage 4 does not already resolve an issue assignee.
        let resolved;
        let reviewer =
            if enabled && let HumanReviewRequest::PeerEscalation { issue_number } = request {
                resolved = match self.resolve_human_owner(issue_number).await {
                    Ok(human) => human.assignee,
                    Err(error) => return failed(fields, error),
                };
                fields.insert("reviewer".into(), json!(resolved));
                resolved.as_deref()
            } else {
                reviewer
            };
        let target = if enabled {
            human_review_request_target(
                reviewer,
                pr.author.as_deref().unwrap_or(""),
                manual_merge,
                &self.config.trusted_actor_policy(&self.ctx.agent_login),
            )
        } else {
            Err("disabled_by_config")
        };
        let (level, event) = match target {
            Err(reason) => {
                fields.insert("reason".into(), json!(reason));
                (LogLevel::Info, events::PR_REVIEW_REQUEST_SKIPPED)
            }
            Ok(login) => match self
                .ports
                .github
                .request_pr_reviewers(&self.ctx.repo, pr.number, login)
                .await
            {
                Ok(ReviewRequestOutcome::Requested) => {
                    (LogLevel::Info, events::PR_REVIEW_REQUESTED)
                }
                Ok(ReviewRequestOutcome::Rejected { status_code }) => {
                    fields.insert("status_code".into(), json!(status_code));
                    fields.insert("reason".into(), json!("rejected"));
                    (LogLevel::Warn, events::PR_REVIEW_REQUEST_FAILED)
                }
                Err(error) => return failed(fields, error),
            },
        };
        self.ports.telemetry.emit(LogRecord::new(
            level,
            event,
            corr,
            self.ports.runtime.now_utc(),
            fields,
        ));
    }
}
