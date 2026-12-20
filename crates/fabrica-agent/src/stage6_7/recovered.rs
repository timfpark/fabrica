use super::{FollowupReport, IssueAgentRunner, VerifiedCompletion};
use chrono::{DateTime, Utc};
use fabrica_core::agent::AgentPortError;
use fabrica_core::completion::{LifecycleTimestamps, followup_origin};
use fabrica_core::convergence::effective_feedback_review_round;
use fabrica_core::copilot::IssueCreditBudget;
use fabrica_core::delivery::DeliveryPr;
use fabrica_core::marker::delivery::DeliveryTarget;
use fabrica_core::prompt::CommentEntry;
use fabrica_core::stage::Stage;
use fabrica_core::telemetry::CorrelationContext;
use serde_json::{Map, json};

impl IssueAgentRunner {
    pub(crate) async fn finish_recovered_followup(
        &self,
        live: &DeliveryPr,
        verified: &VerifiedCompletion,
        target: &DeliveryTarget,
        claimed_at: DateTime<Utc>,
        launch: bool,
    ) {
        let mut corr = self.pr_corr(Some(target.issue), target.pr, Some(Stage::Followup));
        corr.base_sha = Some(target.target_sha.clone());
        corr.head_sha = Some(target.head_sha.clone());
        corr.merge_commit_sha = Some(verified.sha.clone());
        self.emit_stage_transition(&corr, None, Stage::Followup);
        let mut timestamps = LifecycleTimestamps {
            first_claimed_at: Some(claimed_at),
            pr_opened_at: Some(live.created_at),
            ..Default::default()
        };
        let mut fields = Map::new();
        let gh = &self.ports.github;
        let result: Result<_, AgentPortError> = async {
            let issue = gh.get_issue_uncached(&target.repo, target.issue).await;
            if let Ok(linked) = &issue
                && linked.number == target.issue
                && !linked.is_pull_request
            {
                timestamps.issue_created_at = linked.created_at;
            }
            let comments = gh
                .get_pr_conversation_comments(&target.repo, target.pr)
                .await?;
            let resets = gh
                .get_needs_human_unlabel_events(&target.repo, target.pr)
                .await?;
            let author = &self.ctx.agent_login;
            let counts = self
                .evaluate_pr_attempt_counts_verified(
                    target.pr,
                    author,
                    &target.head_sha,
                    &comments,
                    &resets,
                    &corr,
                )
                .await;
            fields.insert("ci_fix_attempts".into(), json!(counts.ci_fix_attempts));
            fields.insert("sync_attempts".into(), json!(counts.sync_attempts));
            let reviews = gh.get_pr_reviews(&target.repo, target.pr).await?;
            let rounds = effective_feedback_review_round(
                author,
                &reviews,
                counts.feedback_attempts,
                counts.reset_at,
            );
            fields.insert("review_rounds".into(), json!(rounds));
            if !launch {
                return Ok(FollowupReport::SKIPPED);
            }
            let mut budget = IssueCreditBudget::new(
                self.config.limits.max_credits_per_issue,
                counts.cumulative_credits,
            );
            fields.insert("total_ai_credits".into(), json!(budget.spent()));
            let issue = issue?;
            if issue.number != target.issue || !issue.is_closed_completed() {
                return Err(AgentPortError::GitHub("completed issue changed".into()));
            }
            let threads = gh.get_pr_review_threads(&target.repo, target.pr).await?;
            let issue_comments = gh.get_issue_comments(&target.repo, target.issue).await?;
            let entries = issue_comments
                .iter()
                .map(CommentEntry::from)
                .collect::<Vec<_>>();
            let diff =
                self.ports
                    .git
                    .recover_pr_diff(target.pr, &target.target_sha, &target.head_sha)?;
            if diff.unified_diff.is_empty() || diff.changed_files.is_empty() {
                return Err(AgentPortError::Git(
                    "missing original PR diff or paths".into(),
                ));
            }
            let report = self
                .execute_stage7_followup(
                    &issue,
                    verified,
                    &live.pr.title,
                    diff,
                    &entries,
                    &reviews,
                    &threads,
                    &comments,
                    &mut budget,
                    &corr,
                    true,
                )
                .await;
            fields.insert("total_ai_credits".into(), json!(budget.spent()));
            Ok(report)
        }
        .await;
        let mut report = match result {
            Ok(report) => report,
            Err(err) => {
                self.log_stage7_error(
                    &corr,
                    target.issue,
                    target.pr,
                    "followup_evidence_unavailable",
                    &err.to_string(),
                    launch,
                )
                .await;
                FollowupReport::SKIPPED
            }
        };
        if !launch
            || report
                .proposal_count
                .is_some_and(|count| count > report.filed_numbers.len())
        {
            self.report_uncertain_filings(verified, &corr, &mut report)
                .await;
        }
        self.emit_completion(&corr, verified, timestamps, &report, fields)
            .await;
    }

    // A crash can lose the response to the very first POST. Look for the original
    // backlink even on closed or already triaged issues; never use it to authorize work.
    async fn report_uncertain_filings(
        &self,
        verified: &VerifiedCompletion,
        corr: &CorrelationContext,
        report: &mut FollowupReport,
    ) {
        let origin = followup_origin(verified.issue, verified.pr, &verified.sha);
        let gh = &self.ports.github;
        let lookup = gh
            .list_issues_updated_since(&verified.repo, verified.at)
            .await;
        let status = match lookup {
            Ok(issues) => {
                report.filed_numbers.extend(
                    issues
                        .iter()
                        .filter(|issue| {
                            !issue.is_pull_request
                                && issue.author.as_ref().is_some_and(|a| {
                                    a.login.eq_ignore_ascii_case(&self.ctx.agent_login)
                                })
                                && issue.body.lines().any(|line| line == origin)
                        })
                        .map(|issue| issue.number),
                );
                report.filed_numbers.sort_unstable();
                report.filed_numbers.dedup();
                "Check for any additional filings"
            }
            Err(err) => {
                self.log_stage7_error(
                    corr,
                    verified.issue,
                    verified.pr,
                    "followup_lookup_failed",
                    &err.to_string(),
                    false,
                )
                .await;
                "Lookup incomplete; check all filings"
            }
        };
        let links = report
            .filed_numbers
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>();
        let note = format!(
            "Stage 7 for PR #{} was interrupted or filing was not confirmed. It will not be repeated. \
             Review possible partial filings: {}. {status} from @{} referencing `{}` before creating more issues.",
            verified.pr,
            if links.is_empty() {
                "none confirmed".into()
            } else {
                links.join(", ")
            },
            self.ctx.agent_login,
            verified.sha
        );
        self.log_stage7_error(
            corr,
            verified.issue,
            verified.pr,
            "followup_interrupted",
            &note,
            false,
        )
        .await;
        if let Err(err) = gh
            .comment_issue(&verified.repo, verified.issue, &self.redact(&note))
            .await
        {
            self.log_stage7_error(
                corr,
                verified.issue,
                verified.pr,
                "followup_notice_failed",
                &err.to_string(),
                false,
            )
            .await;
        }
    }
}
