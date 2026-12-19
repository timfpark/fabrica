mod suggestions;

use crate::draft::{DraftChange, MAX_MERGEABILITY_RETRIES};
use crate::review_requests::HumanReviewRequest;
use crate::runner::paired_hold::HoldKind;
use crate::runner::{
    ATTEMPT_MARKER_FORMAT_FAILED_REASON, AgentError, CycleOutcome, IssueAgentRunner,
    LocalCheckError, LocalGateOutcome, Poll, PrReclaim,
};
use crate::stage_runtime::StageAttemptOutcome;
use crate::stage6_7::{Stage6Context, Stage6Outcome};
use chrono::{DateTime, SecondsFormat, Utc};
use fabrica_core::agent::{
    AgentIssue, AgentPortError, AgentPullRequest, LABEL_NEEDS_HUMAN, LABEL_NEEDS_REVIEW,
    LocalGateCommandResult, StageRunRequest, WorktreeLease, clean_pr_title,
    extract_subsystems_from_issue_body, format_escalation_comment, has_any_label_ci,
    refresh_pr_body_summary, refresh_pr_validation,
};
use fabrica_core::attempt::{AttemptMarker, AttemptType, PrAttemptCounts};
use fabrica_core::backlog::BacklogMutation;
use fabrica_core::completion::PrMergeFailureKind;
use fabrica_core::config::{GitHubCheckRunsMode, LogLevel, MergeMode};
use fabrica_core::convergence::{
    AgentPullRequestDetail, CheckRunInfo, CiCheckKind, CiCheckStatus, CiChecksSummary,
    CiFailureClass, MergeOriginMainResult, RerunCheckBaseline, Stage5cRequirement, Stage5cSync,
    actionable_unresolved_review_threads, active_bot_changes_requested_reviews,
    active_changes_requested_reviews, are_changes_requested_already_addressed,
    are_required_approvals_met, build_stage5a_feedback_entries, build_stage5a_prior_review_history,
    check_run_duration_ms, classify_ci_failure, count_distinct_peer_approvals,
    effective_feedback_review_round, filter_external_ci_checks, format_ci_fix_comment,
    format_ci_inherited_from_main_comment, format_feedback_summary_comment,
    format_feedback_thread_reply, format_sync_comment, has_main_baseline_recovered_for_checks,
    has_non_infra_ci_failures, has_pending_main_baseline_for_failures, is_check_completed,
    is_check_failing_conclusion, is_post_rerun_snapshot_stale, is_pr_github_behind_or_conflicted,
    is_pr_mergeability_unknown, latest_check_runs_by_name, needs_pre_review_sync,
    plan_stage5c_sync, select_aggregate_ci_failure_class, summarize_check_runs,
};
use fabrica_core::copilot::IssueCreditBudget;
use fabrica_core::output::{
    CiFixStatus, ConflictResolutionStatus, DispositionAction, FeedbackStatus,
    OutputValidationContext, StageOutput,
};
use fabrica_core::prompt::{CommentEntry, FailedJobLog, PromptContext};
use fabrica_core::stage::{Stage, StageId};
use fabrica_core::telemetry::{
    CiBranchContext, CiRunOutcome, CorrelationContext, DiagnosticTarget, EscalationCheck,
    LogRecord, METRIC_CI_CHECK_DURATION_MS, METRIC_CI_WAIT_MS, METRIC_FEEDBACK_DISPOSITIONS_COUNT,
    MetricRecord, event_fields, events, fields_from_serialize,
};
use serde_json::{Map, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::time::Duration;

const MAX_CONVERGENCE_ITERATIONS: u32 = 24;
const MAX_STAGE6_MERGE_RACE_RETRIES: u32 = 2;

enum PushChecks {
    Complete(Option<String>),
    Failed {
        detail: String,
        published: Vec<EscalationCheck>,
    },
}

impl PushChecks {
    fn validation(&self) -> Option<&str> {
        match self {
            Self::Complete(line) => line.as_deref(),
            Self::Failed { .. } => Some("Check Run publication failed."),
        }
    }
}

enum CiRerunOutcome {
    Unlinked,
    Watch(PostRerunExpectation),
    Escalate {
        reason_code: &'static str,
        detail: String,
    },
}

impl IssueAgentRunner {
    // Closing references and the PR body can change without a new commit.
    async fn linked_stage5_pr(
        &self,
        pr_number: u64,
        issue_number: u64,
    ) -> Result<Option<AgentPullRequestDetail>, AgentPortError> {
        let detail = self
            .ports
            .github
            .get_pr_uncached(&self.ctx.repo, pr_number)
            .await?;
        Ok(self
            .pr_links_issue_verified(&detail.pr, issue_number, None)
            .await
            .then_some(detail))
    }

    async fn initial_pr_attempt_counts(
        &self,
        pr: &AgentPullRequest,
        corr: &CorrelationContext,
    ) -> Result<PrAttemptCounts, AgentPortError> {
        let comments = self
            .ports
            .github
            .get_pr_conversation_comments(&self.ctx.repo, pr.number)
            .await?;
        let unlabels = self
            .ports
            .github
            .get_needs_human_unlabel_events(&self.ctx.repo, pr.number)
            .await?;
        Ok(self
            .evaluate_pr_attempt_counts_verified(
                pr.number,
                pr.author.as_deref().map_or("", str::trim),
                &pr.head_sha,
                &comments,
                &unlabels,
                corr,
            )
            .await)
    }

    async fn queue_for_review(
        &self,
        pr: &mut AgentPullRequest,
        corr: &CorrelationContext,
    ) -> Result<(), AgentError> {
        if !has_any_label_ci(&pr.labels, &[LABEL_NEEDS_REVIEW]) {
            self.ports
                .github
                .add_issue_labels(&self.ctx.repo, pr.number, &[LABEL_NEEDS_REVIEW.to_string()])
                .await?;
        }
        self.change_draft_state(pr, DraftChange::Stage5PushNoCiWait, corr)
            .await
    }

    async fn live_rework_head(
        &self,
        pr: &AgentPullRequest,
        issue: u64,
    ) -> Result<Option<AgentPullRequestDetail>, AgentError> {
        let Some(live) = self
            .review_head(pr.number, &pr.head_sha, &pr.head_ref, issue, false)
            .await?
        else {
            return Ok(None);
        };
        if (has_any_label_ci(&pr.labels, &[LABEL_NEEDS_REVIEW])
            && !has_any_label_ci(&live.pr.labels, &[LABEL_NEEDS_REVIEW]))
            || !self.issue_allows_work(issue).await?
            || self.review_in_progress(&live.pr).await?
        {
            return Ok(None);
        }
        Ok(Some(live))
    }

    /// Executes Stage 5 (PR Convergence Loop: 5a Feedback, 5b Watch/Attribute/Fix CI, 5c `main` Sync,
    /// and Human Escalation) per ADRs 0002 & 0003.
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn execute_stage5_convergence(
        &self,
        mut issue: AgentIssue,
        initial_pr_detail: AgentPullRequestDetail,
        claim: Option<PrReclaim>,
    ) -> Result<CycleOutcome, AgentError> {
        let pr_number = initial_pr_detail.pr.number;
        let base_corr = self.pr_corr(Some(issue.number), pr_number, Some(Stage::Feedback));
        let mut init_corr = base_corr.clone();
        init_corr.head_sha = Some(self.redact(&initial_pr_detail.pr.head_sha));
        let setup_corr = self.pr_corr(Some(issue.number), pr_number, None);
        let mut init_setup_corr = setup_corr.clone();
        init_setup_corr.head_sha.clone_from(&init_corr.head_sha);
        let mut initial_setup = Some(self.stage_phase(&init_setup_corr, "setup"));
        let pr_branch = initial_pr_detail.pr.head_ref.clone();
        let initial_pr_author = initial_pr_detail.pr.author.as_deref().map_or("", str::trim);
        let subsystems = extract_subsystems_from_issue_body(&issue.body);

        // The PR was already claimed even if loading the initial retry window fails.
        let init_counts = self
            .initial_pr_attempt_counts(&initial_pr_detail.pr, &init_corr)
            .await;
        if let Some(claim) = claim {
            let reset = init_counts
                .as_ref()
                .ok()
                .and_then(|counts| counts.current_head_reset_at);
            self.emit_pr_reclaim(&setup_corr, pr_number, &claim, reset);
        }
        let init_counts = init_counts?;
        let mut issue_budget = IssueCreditBudget::new(
            self.config.limits.max_credits_per_issue,
            init_counts.cumulative_credits,
        );

        if initial_pr_author.is_empty() {
            drop(initial_setup);
            return self
                .escalate_pr_to_human(
                    issue.number,
                    &initial_pr_detail.pr,
                    Stage::Feedback,
                    "missing_pr_author",
                    &format!(
                        "PR #{pr_number} has no GitHub author login; refusing to advance Stage 5 convergence without verified PR authorship."
                    ),
                    &issue_budget,
                )
                .await;
        }

        if let Some(limit) = issue_budget.limit()
            && issue_budget.is_at_or_over_limit()
        {
            self.stages()
                .emit_issue_budget_exceeded(&base_corr, issue_budget.spent(), limit);
            drop(initial_setup);
            return self
                .escalate_pr_to_human(
                    issue.number,
                    &initial_pr_detail.pr,
                    Stage::Feedback,
                    "budget_exceeded",
                    &format!(
                        "Cumulative issue AI credit budget already reached ({:.2} / {limit:.2}).",
                        issue_budget.spent()
                    ),
                    &issue_budget,
                )
                .await;
        }

        let issue_comments_raw = self
            .ports
            .github
            .get_issue_comments(&self.ctx.repo, issue.number)
            .await?;
        let mut issue_comment_entries: Vec<CommentEntry> =
            issue_comments_raw.iter().map(CommentEntry::from).collect();
        let (agents_guide, adr_index, relevant_adrs) =
            self.load_origin_main_guides(&subsystems, &[], &init_setup_corr);

        let mut seen_completed_checks = HashSet::new();
        let mut infra_reruns_by_head: BTreeMap<String, u32> = BTreeMap::new();
        let mut merge_race_retries_by_head: BTreeMap<String, u32> = BTreeMap::new();
        let mut base_sync_required_heads: HashSet<String> = HashSet::new();
        let mut pending_rerun: Option<PendingCiRerun> = None;
        let mut pending_post_rerun: Option<PostRerunExpectation> = None;
        let mut replacement_after_watch = None;
        let mut completed_feedback: Option<(String, Vec<u64>)> = None;
        let mut prev_stage: Option<Stage> = None;
        let mut retained: Option<(String, Box<dyn WorktreeLease>)> = None;

        for _iteration in 0..MAX_CONVERGENCE_ITERATIONS {
            let mut setup = initial_setup
                .take()
                .unwrap_or_else(|| self.stage_phase(&setup_corr, "setup"));
            if self.ports.runtime.is_shutdown() {
                return Ok(CycleOutcome::Shutdown);
            }

            let head_changed_during_watch = replacement_after_watch.is_some();
            let snapshot = match replacement_after_watch.take() {
                Some(replacement) => Some(replacement),
                None => self.linked_stage5_pr(pr_number, issue.number).await?,
            };
            let Some(mut live_detail) = snapshot else {
                return Ok(CycleOutcome::Idle);
            };
            let current_head_sha = live_detail.pr.head_sha.clone();
            if retained
                .as_ref()
                .is_some_and(|(sha, _)| sha != &current_head_sha)
            {
                retained = None;
            }
            let mut checkout = |corr: &CorrelationContext| -> Result<_, AgentPortError> {
                if let Some((_, wt)) = retained.take() {
                    return Ok(wt);
                }
                let wt = self.ports.git.reconstruct_remote_pr_worktree(&pr_branch)?;
                self.emit_reaped_worktrees(
                    corr,
                    "reconstruct_remote_pr_worktree",
                    wt.reaped_worktrees(),
                );
                Ok(wt)
            };
            let mut rerun_request = pending_rerun.take();
            if head_changed_during_watch
                || rerun_request
                    .as_ref()
                    .is_some_and(|prior| !prior.head_sha.eq_ignore_ascii_case(&current_head_sha))
                || pending_post_rerun
                    .as_ref()
                    .is_some_and(|prior| !prior.head_sha.eq_ignore_ascii_case(&current_head_sha))
            {
                rerun_request = None;
            }
            let pr_author = live_detail
                .pr
                .author
                .as_deref()
                .map_or("", str::trim)
                .to_string();
            let reviews = self
                .ports
                .github
                .get_pr_reviews(&self.ctx.repo, pr_number)
                .await?;
            let threads = self
                .ports
                .github
                .get_pr_review_threads(&self.ctx.repo, pr_number)
                .await?;
            let pr_comments = self
                .ports
                .github
                .get_pr_conversation_comments(&self.ctx.repo, pr_number)
                .await?;
            let unlabel_events = self
                .ports
                .github
                .get_needs_human_unlabel_events(&self.ctx.repo, pr_number)
                .await?;
            let mut iter_corr = self.pr_corr(Some(issue.number), pr_number, Some(Stage::Feedback));
            iter_corr.head_sha = Some(self.redact(&current_head_sha));
            setup.corr.head_sha.clone_from(&iter_corr.head_sha);
            let (counts, comment_policy) = self
                .evaluate_pr_attempt_counts_with_policy(
                    pr_number,
                    &pr_author,
                    &current_head_sha,
                    &pr_comments,
                    &unlabel_events,
                    &iter_corr,
                )
                .await;
            if pr_author.is_empty() {
                drop(setup);
                return self
                    .escalate_pr_to_human(
                        issue.number,
                        &live_detail.pr,
                        Stage::Feedback,
                        "missing_pr_author",
                        &format!(
                            "PR #{pr_number} has no GitHub author login; refusing to advance Stage 5 convergence without verified PR authorship."
                        ),
                        &issue_budget,
                    )
                    .await;
            }
            if !self.can_advance_owned_pr(&live_detail.pr) || live_detail.pr.head_ref != pr_branch {
                return Ok(CycleOutcome::Idle);
            }
            let review_rounds = effective_feedback_review_round(
                &pr_author,
                &reviews,
                counts.feedback_attempts,
                counts.reset_at,
            );

            let has_needs_review = has_any_label_ci(&live_detail.pr.labels, &[LABEL_NEEDS_REVIEW]);
            let claim_timeout =
                Duration::from_secs(self.config.polling.review_claim_timeout_seconds);
            if self
                .has_live_review_claim(
                    &live_detail.pr,
                    &pr_comments,
                    self.ports.runtime.now_utc(),
                    claim_timeout,
                )
                .await?
            {
                return Ok(CycleOutcome::Idle);
            }
            let unresolved_threads = actionable_unresolved_review_threads(&pr_author, &threads);
            let active_changes_requested = active_changes_requested_reviews(&pr_author, &reviews);
            let changes_requested = !active_changes_requested.is_empty();

            let post_rerun = pending_post_rerun
                .take()
                .filter(|exp| exp.head_sha.eq_ignore_ascii_case(&current_head_sha));

            // ---------- Sub-phase 5a: Assess & Address Review Feedback ----------
            let addressed = unresolved_threads.is_empty()
                && changes_requested
                && are_changes_requested_already_addressed(
                    &pr_author,
                    &active_changes_requested,
                    &pr_comments,
                    counts.reset_at,
                    &comment_policy,
                );
            let early_sync = needs_pre_review_sync(&live_detail, self.config.merge.mode);
            // GitHub timestamps can tie within one second. Match the exact
            // just-addressed reviews while the durable marker becomes visible.
            let just_addressed = completed_feedback.as_ref().is_some_and(|(sha, ids)| {
                sha == &current_head_sha
                    && unresolved_threads.is_empty()
                    && active_changes_requested
                        .iter()
                        .all(|review| ids.contains(&review.id))
            });
            let feedback_done = just_addressed || (early_sync && addressed);
            if !has_needs_review
                && !feedback_done
                && (!unresolved_threads.is_empty() || changes_requested)
            {
                setup.corr.stage = Some(Stage::Feedback.into());
                // An interrupted feedback round can leave its marker but no queue label.
                // The author can restore the queue, never dismiss another review.
                let has_active_bot_cr = !active_bot_changes_requested_reviews(
                    &pr_author,
                    &reviews,
                    &self.config.trusted_actor_policy(&self.ctx.agent_login),
                )
                .is_empty();
                let peer_approvals_on_head =
                    count_distinct_peer_approvals(&pr_author, &current_head_sha, &reviews).len();
                let peer_approvals_on_head_met =
                    peer_approvals_on_head >= usize::from(self.config.review.required_approvals);
                if addressed && (has_active_bot_cr || peer_approvals_on_head_met) {
                    if has_active_bot_cr {
                        if let Some(outcome) = self
                            .after_rework(
                                issue.number,
                                &live_detail.pr,
                                &current_head_sha,
                                &iter_corr,
                                true,
                            )
                            .await?
                        {
                            return Ok(outcome);
                        }
                        continue;
                    }
                    let reviewers = active_changes_requested
                        .iter()
                        .map(|r| format!("@{} (`review:{}`)", r.author, r.id))
                        .collect::<Vec<_>>()
                        .join(", ");
                    drop(setup);
                    return self
                        .escalate_pr_to_human(
                            issue.number,
                            &live_detail.pr,
                            Stage::Feedback,
                            "changes_requested_awaiting_reviewer",
                            &format!(
                                "All active CHANGES_REQUESTED review(s) ({reviewers}) were already addressed by a prior Stage 5a feedback round and required peer approvals ({peer_approvals_on_head}/{}) on `{current_head_sha}` are satisfied, but the active CHANGES_REQUESTED review(s) remain. The active CHANGES_REQUESTED reviewer(s) must re-review, approve, or dismiss their review before the PR can proceed.",
                                self.config.review.required_approvals
                            ),
                            &issue_budget,
                        )
                        .await;
                }

                let feedback_entries =
                    build_stage5a_feedback_entries(&unresolved_threads, &active_changes_requested);
                // Short-circuit before spending a Stage 5a Copilot session (or counting against
                // `limits.max_review_rounds`) when zero actionable unresolved inline threads
                // remain and every active `CHANGES_REQUESTED` review has an empty/whitespace-only
                // body. Always escalate to `needs-human` regardless of peer approval status
                // because another reviewer's approval cannot dismiss an active
                // `CHANGES_REQUESTED` review.
                if unresolved_threads.is_empty()
                    && changes_requested
                    && feedback_entries.thread_entries.is_empty()
                {
                    let reviewers = active_changes_requested
                        .iter()
                        .map(|r| format!("@{} (`review:{}`)", r.author, r.id))
                        .collect::<Vec<_>>()
                        .join(", ");
                    drop(setup);
                    return self
                        .escalate_pr_to_human(
                            issue.number,
                            &live_detail.pr,
                            Stage::Feedback,
                            "changes_requested_awaiting_reviewer",
                            &format!(
                                "Active CHANGES_REQUESTED review(s) ({reviewers}) have no actionable summary body and zero unresolved inline review threads remain on `{current_head_sha}`. Skipped Stage 5a Copilot feedback because another reviewer's approval cannot dismiss an active CHANGES_REQUESTED review. The active CHANGES_REQUESTED reviewer(s) must provide actionable feedback, re-review, approve, or dismiss their review before the PR can proceed."
                            ),
                            &issue_budget,
                        )
                        .await;
                }

                let mut fb_corr =
                    self.pr_corr(Some(issue.number), pr_number, Some(Stage::Feedback));
                fb_corr.head_sha = Some(current_head_sha.clone());

                let max_rounds = self.config.limits.max_review_rounds;
                let exceeded = review_rounds > max_rounds;
                self.emit_retry_checked(
                    &fb_corr,
                    "review_rounds",
                    review_rounds,
                    max_rounds,
                    exceeded,
                );
                if exceeded {
                    drop(setup);
                    return self
                        .escalate_pr_to_human(
                            issue.number,
                            &live_detail.pr,
                            Stage::Feedback,
                            "max_review_rounds_exceeded",
                            &format!(
                                "PR #{pr_number} exceeded limits.max_review_rounds ({review_rounds} > {max_rounds})."
                            ),
                            &issue_budget,
                        )
                        .await;
                }

                let mut worktree = match checkout(&fb_corr) {
                    Ok(wt) => wt,
                    Err(err) => {
                        drop(setup);
                        return self
                            .escalate_pr_to_human(
                                issue.number,
                                &live_detail.pr,
                                Stage::Feedback,
                                "worktree_reconstruct_failed",
                                &err.to_string(),
                                &issue_budget,
                            )
                            .await;
                    }
                };
                let credits_before = issue_budget.spent();
                self.emit_stage_transition(&fb_corr, prev_stage, Stage::Feedback);
                prev_stage = Some(Stage::Feedback);
                let real_thread_ids = feedback_entries.real_thread_ids;
                let mut setup = Some(setup);
                let applied = match self.plan_peer_suggestions(
                    worktree.path(),
                    &live_detail.pr,
                    &unresolved_threads,
                    &active_changes_requested,
                    &fb_corr,
                ) {
                    Err(reason) => {
                        self.emit_suggestion_fallback(
                            &fb_corr,
                            reason,
                            "Using feedback hints on the original worktree.",
                        );
                        None
                    }
                    Ok(plan) => {
                        drop(setup.take());
                        match self
                            .apply_peer_suggestions(
                                plan,
                                worktree.as_ref(),
                                &live_detail.pr,
                                &fb_corr,
                            )
                            .await
                        {
                            Ok(applied) => Some(applied),
                            Err(LocalCheckError::Cancelled) => {
                                let _ = worktree.cleanup();
                                return Ok(CycleOutcome::Shutdown);
                            }
                            Err(LocalCheckError::Failed(reason, detail)) => {
                                self.emit_suggestion_fallback(&fb_corr, reason, &detail);
                                setup = Some(self.stage_phase(&fb_corr, "setup"));
                                worktree = match self.restore_feedback_worktree(
                                    worktree,
                                    &pr_branch,
                                    &current_head_sha,
                                    &fb_corr,
                                ) {
                                    Ok(fresh) => fresh,
                                    Err((code, detail)) => {
                                        drop(setup);
                                        return self
                                            .escalate_pr_to_human(
                                                issue.number,
                                                &live_detail.pr,
                                                Stage::Feedback,
                                                code,
                                                &detail,
                                                &issue_budget,
                                            )
                                            .await;
                                    }
                                };
                                None
                            }
                        }
                    }
                };
                let auto_applied = applied.is_some();
                let (prior_head_sha, fb_output, actual_commits_created, local, new_head_sha) =
                    if let Some(applied) = applied {
                        (
                            current_head_sha.clone(),
                            applied.feedback(&unresolved_threads),
                            true,
                            Some(applied.local),
                            applied.head,
                        )
                    } else {
                        if changes_requested {
                            self.change_draft_state(
                                &mut live_detail.pr,
                                DraftChange::Stage5Rework,
                                &fb_corr,
                            )
                            .await?;
                        }
                        let thread_entries = feedback_entries.thread_entries;
                        let expected_ids = feedback_entries.expected_ids;
                        let mut prior_review_history = build_stage5a_prior_review_history(
                            &pr_author,
                            &threads,
                            &reviews,
                            &active_changes_requested,
                            &pr_comments,
                            &comment_policy,
                        );
                        for entry in &mut prior_review_history {
                            entry.id = self.redact(&entry.id);
                            entry.body = self.redact(&entry.body);
                        }

                        let prior_head_sha = self
                            .ports
                            .git
                            .current_head_sha(worktree.path())
                            .unwrap_or_else(|_| current_head_sha.clone());

                        let fb_prompt_ctx = PromptContext {
                            repo: self.ctx.repo.clone(),
                            issue_number: issue.number,
                            issue_title: issue.title.clone(),
                            issue_body: issue.body.clone(),
                            issue_comments: issue_comment_entries.clone(),
                            adr_index: adr_index.clone(),
                            relevant_adrs: relevant_adrs.clone(),
                            agents_guide: agents_guide.clone(),
                            pr_number: Some(pr_number),
                            pr_title: Some(live_detail.pr.title.clone()),
                            pr_body: Some(live_detail.pr.body.clone()),
                            review_threads: thread_entries,
                            prior_review_history,
                            base_branch: Some(self.ctx.default_branch.clone()),
                            head_branch: Some(pr_branch.clone()),
                            head_sha: Some(prior_head_sha.clone()),
                            review_round: Some(review_rounds),
                            max_review_rounds: Some(self.config.limits.max_review_rounds),
                            ..Default::default()
                        };

                        let fb_rendered = self.render_prompt_with_telemetry(
                            Stage::Feedback,
                            &fb_prompt_ctx,
                            &fb_corr,
                        )?;

                        let fb_req = StageRunRequest {
                            stage: Stage::Feedback.into(),
                            workdir: worktree.path().to_path_buf(),
                            base_sha: prior_head_sha.clone(),
                            rendered_prompt: fb_rendered,
                            correlation: fb_corr.clone(),
                            validation_ctx: OutputValidationContext {
                                expected_unresolved_thread_ids: expected_ids,
                                ..Default::default()
                            },
                            host_profile: self.ctx.host_profile.clone(),
                            copilot_home: self.ctx.copilot_home.clone(),
                            timeout_override: None,
                        };

                        drop(setup);
                        let attempt = self
                            .stages()
                            .attempts(&fb_req, &mut issue_budget)
                            .run()
                            .await;
                        let post_run = self.stage_phase(&fb_corr, "post_run");
                        let fb_output = match attempt {
                            StageAttemptOutcome::Cancelled => {
                                let _ = worktree.cleanup();
                                return Ok(CycleOutcome::Shutdown);
                            }
                            StageAttemptOutcome::BudgetExceeded { spent, limit } => {
                                let _ = worktree.cleanup();
                                drop(post_run);
                                let detail = format!(
                                    "Cumulative issue AI credit budget reached ({spent:.2} / {limit:.2})."
                                );
                                return self
                                    .escalate_pr_to_human(
                                        issue.number,
                                        &live_detail.pr,
                                        Stage::Feedback,
                                        "budget_exceeded",
                                        &detail,
                                        &issue_budget,
                                    )
                                    .await;
                            }
                            StageAttemptOutcome::Failed {
                                reason_code,
                                detail,
                            } => {
                                let _ = worktree.cleanup();
                                drop(post_run);
                                return self
                                    .escalate_pr_to_human(
                                        issue.number,
                                        &live_detail.pr,
                                        Stage::Feedback,
                                        &reason_code,
                                        &detail,
                                        &issue_budget,
                                    )
                                    .await;
                            }
                            StageAttemptOutcome::Completed(res) => {
                                if let Some(StageOutput::Feedback(out)) =
                                    res.parsed_output.map(|p| p.output)
                                {
                                    out
                                } else {
                                    let _ = worktree.cleanup();
                                    drop(post_run);
                                    let detail = "Feedback stage did not return a valid FeedbackOutput payload.";
                                    return self
                                        .escalate_pr_to_human(
                                            issue.number,
                                            &live_detail.pr,
                                            Stage::Feedback,
                                            "schema_error",
                                            detail,
                                            &issue_budget,
                                        )
                                        .await;
                                }
                            }
                        };

                        if fb_output.status == FeedbackStatus::Blocked {
                            let detail = fb_output
                                .blocking_reason
                                .as_deref()
                                .unwrap_or("Feedback stage reported status=blocked.");
                            let _ = worktree.cleanup();
                            drop(post_run);
                            return self
                                .escalate_pr_to_human(
                                    issue.number,
                                    &live_detail.pr,
                                    Stage::Feedback,
                                    "feedback_blocked",
                                    detail,
                                    &issue_budget,
                                )
                                .await;
                        }

                        // Independently verify Git commit state (do not trust advisory `commits_created`).
                        let post_fb_sha = self.ports.git.current_head_sha(worktree.path())?;
                        let actual_commits_created = post_fb_sha != prior_head_sha;
                        drop(post_run);
                        let local = if actual_commits_created {
                            match self
                                .run_local_check_gate(
                                    &issue,
                                    Some(pr_number),
                                    worktree.path(),
                                    &pr_branch,
                                    worktree.base_sha(),
                                    Stage::Feedback,
                                    &issue_comment_entries,
                                    &agents_guide,
                                    &adr_index,
                                    &relevant_adrs,
                                    &mut issue_budget,
                                )
                                .await?
                            {
                                LocalGateOutcome::Passed {
                                    last_gate_result, ..
                                } => last_gate_result,
                                LocalGateOutcome::Cancelled => {
                                    let _ = worktree.cleanup();
                                    return Ok(CycleOutcome::Shutdown);
                                }
                                LocalGateOutcome::Escalated {
                                    stage,
                                    reason_code,
                                    detail,
                                } => {
                                    let _ = worktree.cleanup();
                                    return self
                                        .escalate_pr_to_human(
                                            issue.number,
                                            &live_detail.pr,
                                            stage,
                                            &reason_code,
                                            &detail,
                                            &issue_budget,
                                        )
                                        .await;
                                }
                            }
                        } else {
                            None
                        };

                        let new_head_sha = self.ports.git.current_head_sha(worktree.path())?;
                        (
                            prior_head_sha,
                            fb_output,
                            actual_commits_created,
                            local,
                            new_head_sha,
                        )
                    };

                let mut publication = self.stage_phase(
                    &fb_corr,
                    if actual_commits_created {
                        "push"
                    } else {
                        "convergence"
                    },
                );
                // Validate and format the canonical `type=feedback` attempt marker before
                // pushing or mutating PR metadata/review threads so a formatting failure
                // escalates cleanly without partial remote side effects.
                fb_corr.head_sha = Some(new_head_sha.clone());
                publication.corr.head_sha.clone_from(&fb_corr.head_sha);
                let now = self.ports.runtime.now_utc();
                let delta_credits = (issue_budget.spent() - credits_before).max(0.0);
                let marker = AttemptMarker {
                    v: 1,
                    attempt_type: AttemptType::Feedback,
                    count: review_rounds,
                    head: new_head_sha.clone(),
                    from: Some(prior_head_sha.clone()),
                    agent: Some(self.ctx.agent_login.clone()),
                    at: Some(now),
                    credits: (delta_credits > 0.0).then_some(delta_credits),
                };
                let marker_line = match self.format_attempt_marker_or_log(&marker, &fb_corr) {
                    Ok(line) => line,
                    Err(detail) => {
                        let _ = worktree.cleanup();
                        drop(publication);
                        return self
                            .escalate_pr_to_human(
                                issue.number,
                                &live_detail.pr,
                                Stage::Feedback,
                                ATTEMPT_MARKER_FORMAT_FAILED_REASON,
                                &detail,
                                &issue_budget,
                            )
                            .await;
                    }
                };

                // ADR 0003 crash-safety ordering: push BEFORE posting the attempt marker.
                let checks = if actual_commits_created {
                    if let Err(detail) = self
                        .check_adr_publication(worktree.path(), Some(pr_number))
                        .await
                    {
                        let _ = worktree.cleanup();
                        drop(publication);
                        return self
                            .escalate_pr_to_human(
                                issue.number,
                                &live_detail.pr,
                                Stage::Feedback,
                                "adr_allocation",
                                &detail,
                                &issue_budget,
                            )
                            .await;
                    }
                    let Some(current) =
                        self.live_rework_head(&live_detail.pr, issue.number).await?
                    else {
                        return Ok(CycleOutcome::Idle);
                    };
                    live_detail = current;
                    let push_token = self.resolve_git_push_token().await?;
                    self.change_draft_state(
                        &mut live_detail.pr,
                        DraftChange::Stage5Rework,
                        &fb_corr,
                    )
                    .await?;
                    if let Err(err) =
                        self.ports
                            .git
                            .push_branch(worktree.path(), &pr_branch, push_token.as_ref())
                    {
                        let _ = worktree.cleanup();
                        drop(publication);
                        return self
                            .escalate_pr_to_human(
                                issue.number,
                                &live_detail.pr,
                                Stage::Feedback,
                                "git_push_failed",
                                &err.to_string(),
                                &issue_budget,
                            )
                            .await;
                    }
                    let checks = self
                        .publish_stage5_checks(
                            &fb_corr,
                            worktree.path(),
                            &issue,
                            &live_detail.pr,
                            local.as_ref(),
                        )
                        .await?;
                    drop(publication);
                    publication = self.stage_phase(&fb_corr, "convergence");
                    checks
                } else {
                    PushChecks::Complete(None)
                };

                let (pr_title_updated, pr_body_updated) = self
                    .apply_pr_metadata(
                        &mut live_detail.pr,
                        fb_output.pr_title.as_deref(),
                        fb_output.pr_summary_bullets.as_deref(),
                        checks.validation(),
                    )
                    .await?;

                // Post itemized replies on inline review threads, resolve them on GitHub, and post a
                // summary comment for non-thread items.
                let mut non_thread_dispositions = Vec::new();
                for disp in &fb_output.dispositions {
                    if real_thread_ids.contains(&disp.thread_id) {
                        let reply = self.redact(&format_feedback_thread_reply(disp));
                        self.ports
                            .github
                            .reply_to_review_thread(
                                &self.ctx.repo,
                                pr_number,
                                &disp.thread_id,
                                &reply,
                            )
                            .await?;
                        if let Err(err) = self
                            .ports
                            .github
                            .resolve_review_thread(&self.ctx.repo, pr_number, &disp.thread_id)
                            .await
                        {
                            let mut warn_fields = Map::new();
                            warn_fields.insert("thread_id".to_string(), json!(disp.thread_id));
                            warn_fields
                                .insert("error".to_string(), json!(self.redact(&err.to_string())));
                            self.ports.telemetry.emit(LogRecord::new(
                                LogLevel::Warn,
                                "feedback.thread_resolve_failed",
                                &fb_corr,
                                self.ports.runtime.now_utc(),
                                warn_fields,
                            ));
                        }
                    } else {
                        non_thread_dispositions.push(disp);
                    }
                }
                // Always post a feedback summary comment carrying the canonical `type=feedback`
                // attempt marker so all Stage 5a cycles are durably bounded by `limits.max_review_rounds`
                // even without `CHANGES_REQUESTED`.
                let summary_comment = self.redact(&format_feedback_summary_comment(
                    &fb_output,
                    review_rounds,
                    &non_thread_dispositions,
                    &marker_line,
                ));
                self.ports
                    .github
                    .comment_issue(&self.ctx.repo, pr_number, &summary_comment)
                    .await?;

                // Emit `feedback.completed` event & `fabrica.feedback.dispositions.count` metric.
                let implemented_count = fb_output
                    .dispositions
                    .iter()
                    .filter(|d| d.action == DispositionAction::Implemented)
                    .count();
                let declined_count = fb_output
                    .dispositions
                    .iter()
                    .filter(|d| d.action == DispositionAction::Declined)
                    .count();
                let deferred_count = fb_output
                    .dispositions
                    .iter()
                    .filter(|d| d.action == DispositionAction::Deferred)
                    .count();

                if auto_applied {
                    self.ports.telemetry.emit(LogRecord::new(
                        LogLevel::Info,
                        events::FEEDBACK_SUGGESTIONS_AUTO_APPLIED,
                        &fb_corr,
                        now,
                        fields_from_serialize(&json!({
                            "applied_count": implemented_count,
                            "thread_ids": real_thread_ids,
                            "commit_sha": new_head_sha,
                            "local_check_duration_ms": local.as_ref().map(|gate| gate.duration_ms),
                        })),
                    ));
                }
                let mut fb_fields = Map::new();
                fb_fields.insert("auto_applied".into(), json!(auto_applied));
                fb_fields.insert("status".to_string(), json!("addressed"));
                fb_fields.insert("implemented_count".to_string(), json!(implemented_count));
                fb_fields.insert("declined_count".to_string(), json!(declined_count));
                fb_fields.insert("deferred_count".to_string(), json!(deferred_count));
                fb_fields.insert("commits_created".to_string(), json!(actual_commits_created));
                fb_fields.insert("pr_title_updated".to_string(), json!(pr_title_updated));
                fb_fields.insert("pr_body_updated".to_string(), json!(pr_body_updated));
                fb_fields.insert("review_round".to_string(), json!(review_rounds));
                self.ports.telemetry.emit(LogRecord::new(
                    LogLevel::Info,
                    events::FEEDBACK_COMPLETED,
                    &fb_corr,
                    now,
                    fb_fields,
                ));

                for (action, count) in [
                    ("implemented", implemented_count),
                    ("declined", declined_count),
                    ("deferred", deferred_count),
                ] {
                    if count > 0 {
                        let mut labels = BTreeMap::new();
                        labels.insert("repo".to_string(), fb_corr.repo.clone());
                        labels.insert("agent".to_string(), fb_corr.agent.clone());
                        labels.insert("action".to_string(), action.to_string());
                        #[allow(clippy::cast_precision_loss)]
                        self.ports.metrics.record(MetricRecord::counter(
                            METRIC_FEEDBACK_DISPOSITIONS_COUNT,
                            count as f64,
                            labels,
                            now,
                        ));
                    }
                }

                if let PushChecks::Failed { detail, published } = checks {
                    let _ = worktree.cleanup();
                    drop(publication);
                    live_detail.pr.head_sha = new_head_sha;
                    return self
                        .escalate_pr_with_checks(
                            issue.number,
                            &live_detail.pr,
                            Stage::Feedback,
                            "check_run_publish_failed",
                            &detail,
                            &issue_budget,
                            &published,
                        )
                        .await;
                }

                // Guard against Stage 4 <-> Stage 5a ping-pong: when Stage 5a made no new commits
                // on a head SHA that already satisfies required peer approvals and only human
                // `CHANGES_REQUESTED` reviews remain, do not re-apply
                // `needs-review` for another redundant peer review; escalate cleanly instead.
                let peer_approvals_on_head =
                    count_distinct_peer_approvals(&pr_author, &new_head_sha, &reviews).len();
                let peer_approvals_on_head_met =
                    peer_approvals_on_head >= usize::from(self.config.review.required_approvals);
                if !actual_commits_created
                    && changes_requested
                    && peer_approvals_on_head_met
                    && !has_active_bot_cr
                {
                    let reviewers = active_changes_requested
                        .iter()
                        .map(|r| format!("@{} (`review:{}`)", r.author, r.id))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let metadata_note = if pr_title_updated || pr_body_updated {
                        "updated PR metadata and "
                    } else {
                        ""
                    };
                    let _ = worktree.cleanup();
                    drop(publication);
                    return self
                        .escalate_pr_to_human(
                            issue.number,
                            &live_detail.pr,
                            Stage::Feedback,
                            "changes_requested_awaiting_reviewer",
                            &format!(
                                "Stage 5a {metadata_note}made no new commits on `{new_head_sha}` while required peer approvals ({peer_approvals_on_head}/{}) are already satisfied, but active CHANGES_REQUESTED review(s) remain from {reviewers}. The active CHANGES_REQUESTED reviewer(s) must re-review, approve, or dismiss their review before the PR can proceed.",
                                self.config.review.required_approvals
                            ),
                            &issue_budget,
                        )
                        .await;
                }

                // Re-apply `needs-review` and return to Stage 1 whenever re-approval is needed.
                let needs_reapproval = actual_commits_created
                    || changes_requested
                    || !are_required_approvals_met(
                        &pr_author,
                        &new_head_sha,
                        self.config.review.required_approvals,
                        live_detail.review_decision.as_deref(),
                        &reviews,
                    );
                if needs_reapproval {
                    let _ = worktree.cleanup();
                    if let Some(outcome) = self
                        .after_rework(issue.number, &live_detail.pr, &new_head_sha, &fb_corr, true)
                        .await?
                    {
                        return Ok(outcome);
                    }
                    completed_feedback = Some((
                        new_head_sha,
                        active_changes_requested
                            .iter()
                            .map(|review| review.id)
                            .collect(),
                    ));
                    continue;
                }
                drop(publication);
            } else {
                drop(setup);
            }

            // ---------- Sub-phase 5b: Watch, Attribute, and Fix CI ----------
            let mut ci_corr = self.pr_corr(Some(issue.number), pr_number, Some(Stage::CiFix));
            ci_corr.head_sha = Some(current_head_sha.clone());
            let awaiting_review = has_needs_review
                || !are_required_approvals_met(
                    &pr_author,
                    &current_head_sha,
                    self.config.review.required_approvals,
                    live_detail.review_decision.as_deref(),
                    &reviews,
                );
            // CI polls a captured SHA, not the PR's current head or issue links.
            let refresh_after_ci = async || {
                self.linked_stage5_pr(pr_number, issue.number)
                    .await
                    .map(|snapshot| snapshot.filter(|detail| self.can_advance_owned_pr(&detail.pr)))
            };
            let head_changed = |detail: &AgentPullRequestDetail| {
                !detail.pr.head_sha.eq_ignore_ascii_case(&current_head_sha)
            };

            // The watchers own the full remote wait, including retries between polls.
            let ci_summary = match self
                .watch_pr_ci_until_terminal(
                    &live_detail,
                    issue.number,
                    &ci_corr,
                    &mut seen_completed_checks,
                    post_rerun,
                    rerun_request.is_some(),
                    awaiting_review,
                )
                .await
            {
                CiWatchOutcome::Replaced(replacement) => {
                    replacement_after_watch = Some(*replacement);
                    continue;
                }
                CiWatchOutcome::Ineligible => return Ok(CycleOutcome::Idle),
                CiWatchOutcome::SyncRequired => None,
                CiWatchOutcome::Completed(summary) => Some(summary),
                CiWatchOutcome::Cancelled => {
                    return Ok(CycleOutcome::Shutdown);
                }
                CiWatchOutcome::TimedOut {
                    elapsed_secs,
                    last_poll_error,
                    waiting_for_rerun,
                    status,
                    checks,
                } => {
                    let timeout = self.stage_phase(&ci_corr, "convergence");
                    let Some(refreshed) = refresh_after_ci().await? else {
                        return Ok(CycleOutcome::Idle);
                    };
                    if head_changed(&refreshed)
                        || (last_poll_error.is_none()
                            && status != CiCheckStatus::Unavailable
                            && needs_pre_review_sync(&refreshed, self.config.merge.mode))
                    {
                        replacement_after_watch = Some(refreshed);
                        continue;
                    }
                    let detail = match last_poll_error {
                        Some(err) => format!(
                            "CI checks on PR #{pr_number} ({current_head_sha}) did not complete within polling.ci_timeout_seconds ({}s; elapsed {}s; last check-runs API error: {err}).",
                            self.config.polling.ci_timeout_seconds, elapsed_secs
                        ),
                        None if waiting_for_rerun => format!(
                            "CI checks on PR #{pr_number} ({current_head_sha}) did not advance past the pre-rerun terminal snapshot within polling.ci_timeout_seconds ({}s; elapsed {}s).",
                            self.config.polling.ci_timeout_seconds, elapsed_secs
                        ),
                        None if matches!(
                            status,
                            CiCheckStatus::Missing | CiCheckStatus::Unavailable
                        ) =>
                        {
                            format!(
                                "Expected external CI is missing or incomplete on PR #{pr_number} ({current_head_sha}) after polling.ci_timeout_seconds ({}s; elapsed {}s). Check workflow triggers and filters, status permissions and reconciliation.ci against this head, then rerun CI.",
                                self.config.polling.ci_timeout_seconds, elapsed_secs
                            )
                        }
                        None => format!(
                            "CI checks on PR #{pr_number} ({current_head_sha}) did not complete within polling.ci_timeout_seconds ({}s; elapsed {}s).",
                            self.config.polling.ci_timeout_seconds, elapsed_secs
                        ),
                    };
                    drop(timeout);
                    return self
                        .escalate_pr_with_checks(
                            issue.number,
                            &refreshed.pr,
                            Stage::CiFix,
                            "ci_timeout",
                            &detail,
                            &issue_budget,
                            &checks,
                        )
                        .await;
                }
            };

            let ci_status = ci_summary.as_ref().map(|summary| summary.status);
            let failed_checks: Vec<_> = ci_summary
                .iter()
                .flat_map(|summary| &summary.failed_checks)
                .map(EscalationCheck::from)
                .collect();
            if let (Some(prior), Some(ci_summary)) = (rerun_request, ci_summary.as_ref())
                && !has_new_failure(&prior.checks, ci_summary)
            {
                let remaining = match &prior.reason {
                    CiRerunReason::Inherited { targets } => {
                        remaining_failed_checks(targets, ci_summary)
                    }
                    CiRerunReason::Flake { .. } => ci_summary.failed_checks.clone(),
                };
                if !remaining.is_empty() {
                    let rerun = self.stage_phase(&ci_corr, "rerun");
                    match self
                        .rerun_failed_checks(
                            issue.number,
                            &live_detail.pr,
                            remaining,
                            ci_summary,
                            prior.reason,
                            &ci_corr,
                            &mut infra_reruns_by_head,
                        )
                        .await?
                    {
                        CiRerunOutcome::Unlinked => {
                            return Ok(CycleOutcome::Idle);
                        }
                        CiRerunOutcome::Watch(expectation) => {
                            pending_post_rerun = Some(expectation);
                            continue;
                        }
                        CiRerunOutcome::Escalate {
                            reason_code,
                            detail,
                        } => {
                            let Some(refreshed) = refresh_after_ci().await? else {
                                return Ok(CycleOutcome::Idle);
                            };
                            if head_changed(&refreshed) {
                                replacement_after_watch = Some(refreshed);
                                continue;
                            }
                            drop(rerun);
                            return self
                                .escalate_pr_with_checks(
                                    issue.number,
                                    &refreshed.pr,
                                    Stage::CiFix,
                                    reason_code,
                                    &detail,
                                    &issue_budget,
                                    &failed_checks,
                                )
                                .await;
                        }
                    }
                }
            }

            if let Some(ci_summary) = ci_summary
                && ci_summary.status == CiCheckStatus::Failed
            {
                let logs = self.stage_phase(&ci_corr, "logs");
                // Fetch failed run logs (deduplicated per workflow run_id) for attribution & ci_fix context.
                let mut logs_by_run_id: BTreeMap<u64, String> = BTreeMap::new();
                for check in &ci_summary.failed_checks {
                    if let Some(run_id) = check.run_id
                        && !logs_by_run_id.contains_key(&run_id)
                        && let Ok(log) = self
                            .ports
                            .github
                            .get_failed_run_logs(&self.ctx.repo, run_id)
                            .await
                    {
                        logs_by_run_id.insert(run_id, log);
                    }
                }

                // Wait for any in-flight default-branch baseline check runs before attributing so a
                // concurrent merge to `main` does not trigger a spurious `ci_failure_unknown`.
                drop(logs);
                let (main_checks, main_baseline_error) = match self
                    .fetch_main_ci_baseline_waiting_if_pending(
                        &ci_summary.failed_checks,
                        &logs_by_run_id,
                        &ci_corr,
                    )
                    .await
                {
                    MainBaselineWatchOutcome::Ready {
                        checks,
                        baseline_error,
                    } => (checks, baseline_error),
                    MainBaselineWatchOutcome::Cancelled => {
                        return Ok(CycleOutcome::Shutdown);
                    }
                };

                let setup = self.stage_phase(&ci_corr, "setup");
                // Both the PR watch and the default-branch baseline can wait for CI.
                let Some(refreshed) = refresh_after_ci().await? else {
                    return Ok(CycleOutcome::Idle);
                };
                if head_changed(&refreshed)
                    || needs_pre_review_sync(&refreshed, self.config.merge.mode)
                {
                    replacement_after_watch = Some(refreshed);
                    continue;
                }
                live_detail = refreshed;
                let mut classifications = Vec::with_capacity(ci_summary.failed_checks.len());
                let mut inherited_checks = Vec::new();
                for check in &ci_summary.failed_checks {
                    let log_opt = check
                        .run_id
                        .and_then(|id| logs_by_run_id.get(&id).map(String::as_str));
                    let cls = classify_ci_failure(check, &main_checks, log_opt);
                    if cls.classification == CiFailureClass::InheritedFromMain {
                        inherited_checks.push(check);
                    }
                    let mut cls_fields = Map::new();
                    cls_fields.insert(
                        "check_name".to_string(),
                        json!(self.redact(&cls.check_name)),
                    );
                    cls_fields.insert(
                        "classification".to_string(),
                        json!(cls.classification.as_str()),
                    );
                    cls_fields.insert("main_status".to_string(), json!(cls.main_status));
                    cls_fields.insert("action".to_string(), json!(cls.action.as_str()));
                    self.ports.telemetry.emit(LogRecord::new(
                        LogLevel::Warn,
                        events::CI_FAILURE_CLASSIFIED,
                        &ci_corr,
                        self.ports.runtime.now_utc(),
                        cls_fields,
                    ));
                    classifications.push(cls);
                }

                let aggregate_class = select_aggregate_ci_failure_class(&classifications);
                match aggregate_class {
                    CiFailureClass::PrRegression => {
                        let max_ci_fixes = self.config.limits.max_ci_fix_attempts;
                        let exceeded = counts.ci_fix_attempts >= max_ci_fixes;
                        self.emit_retry_checked(
                            &ci_corr,
                            "ci_fix_attempts",
                            counts.ci_fix_attempts,
                            max_ci_fixes,
                            exceeded,
                        );
                        if exceeded {
                            drop(setup);
                            return self
                                .escalate_pr_with_checks(
                                    issue.number,
                                    &live_detail.pr,
                                    Stage::CiFix,
                                    "max_ci_fix_attempts_exceeded",
                                    &format!(
                                        "PR #{pr_number} reached limits.max_ci_fix_attempts ({}/{}).",
                                        counts.ci_fix_attempts, max_ci_fixes
                                    ),
                                    &issue_budget,
                                    &failed_checks,
                                )
                                .await;
                        }

                        // Retry a drifted checkout once before invoking ci_fix on the failing head.
                        let mut retried = false;
                        let (worktree, from_sha) = loop {
                            let wt = match checkout(&ci_corr) {
                                Ok(wt) => wt,
                                Err(err) => {
                                    drop(setup);
                                    return self
                                        .escalate_pr_with_checks(
                                            issue.number,
                                            &live_detail.pr,
                                            Stage::CiFix,
                                            "worktree_reconstruct_failed",
                                            &err.to_string(),
                                            &issue_budget,
                                            &failed_checks,
                                        )
                                        .await;
                                }
                            };
                            let sha = self.ports.git.current_head_sha(wt.path())?;
                            if sha.eq_ignore_ascii_case(&current_head_sha) {
                                break (wt, sha);
                            }
                            let _ = wt.cleanup();
                            if retried {
                                drop(setup);
                                return self.escalate_pr_with_checks(
                                    issue.number, &live_detail.pr, Stage::CiFix,
                                    "worktree_head_mismatch",
                                    &format!("Local worktree HEAD `{sha}` does not match failing PR #{pr_number} HEAD `{current_head_sha}` after reconstructing `{pr_branch}`."),
                                    &issue_budget, &failed_checks,
                                ).await;
                            }
                            retried = true;
                        };

                        self.emit_stage_transition(&ci_corr, prev_stage, Stage::CiFix);
                        prev_stage = Some(Stage::CiFix);

                        let next_attempt = counts.ci_fix_attempts.saturating_add(1);
                        let failed_logs: Vec<FailedJobLog> = ci_summary
                            .failed_checks
                            .iter()
                            .map(|check| self.failed_job_log(check, &logs_by_run_id))
                            .collect();

                        let credits_before = issue_budget.spent();

                        let ci_prompt_ctx = PromptContext {
                            repo: self.ctx.repo.clone(),
                            issue_number: issue.number,
                            issue_title: issue.title.clone(),
                            issue_body: issue.body.clone(),
                            issue_comments: issue_comment_entries.clone(),
                            adr_index: adr_index.clone(),
                            relevant_adrs: relevant_adrs.clone(),
                            agents_guide: agents_guide.clone(),
                            pr_number: Some(pr_number),
                            base_branch: Some(self.ctx.default_branch.clone()),
                            head_branch: Some(pr_branch.clone()),
                            head_sha: Some(from_sha.clone()),
                            failed_checks: failed_logs
                                .iter()
                                .map(|job| job.job_name.clone())
                                .collect(),
                            failed_ci_logs: failed_logs,
                            attempt_number: Some(next_attempt),
                            max_attempts: Some(max_ci_fixes),
                            ..Default::default()
                        };

                        let ci_rendered = self.render_prompt_with_telemetry(
                            Stage::CiFix,
                            &ci_prompt_ctx,
                            &ci_corr,
                        )?;
                        let ci_req = StageRunRequest {
                            stage: Stage::CiFix.into(),
                            workdir: worktree.path().to_path_buf(),
                            base_sha: from_sha.clone(),
                            rendered_prompt: ci_rendered,
                            correlation: ci_corr.clone(),
                            validation_ctx: OutputValidationContext::default(),
                            host_profile: self.ctx.host_profile.clone(),
                            copilot_home: self.ctx.copilot_home.clone(),
                            timeout_override: None,
                        };

                        drop(setup);
                        let attempt = self
                            .stages()
                            .attempts(&ci_req, &mut issue_budget)
                            .run()
                            .await;
                        let post_run = self.stage_phase(&ci_corr, "post_run");
                        let ci_fix_out = match attempt {
                            StageAttemptOutcome::Cancelled => {
                                let _ = worktree.cleanup();
                                return Ok(CycleOutcome::Shutdown);
                            }
                            StageAttemptOutcome::BudgetExceeded { spent, limit } => {
                                let _ = worktree.cleanup();
                                drop(post_run);
                                return self
                                    .escalate_pr_with_checks(
                                        issue.number,
                                        &live_detail.pr,
                                        Stage::CiFix,
                                        "budget_exceeded",
                                        &format!(
                                            "Cumulative issue AI credit budget reached ({spent:.2} / {limit:.2})."
                                        ),
                                        &issue_budget,
                                        &failed_checks,
                                    )
                                    .await;
                            }
                            StageAttemptOutcome::Failed {
                                reason_code,
                                detail,
                            } => {
                                let _ = worktree.cleanup();
                                drop(post_run);
                                return self
                                    .escalate_pr_with_checks(
                                        issue.number,
                                        &live_detail.pr,
                                        Stage::CiFix,
                                        &reason_code,
                                        &detail,
                                        &issue_budget,
                                        &failed_checks,
                                    )
                                    .await;
                            }
                            StageAttemptOutcome::Completed(res) => {
                                if let Some(StageOutput::CiFix(out)) =
                                    res.parsed_output.map(|p| p.output)
                                {
                                    out
                                } else {
                                    let _ = worktree.cleanup();
                                    drop(post_run);
                                    return self
                                        .escalate_pr_with_checks(
                                            issue.number,
                                            &live_detail.pr,
                                            Stage::CiFix,
                                            "schema_error",
                                            "ci_fix stage did not return a valid CiFixOutput payload.",
                                            &issue_budget,
                                            &failed_checks,
                                        )
                                        .await;
                                }
                            }
                        };

                        match ci_fix_out.status {
                            CiFixStatus::Unfixable => {
                                let detail = ci_fix_out
                                    .blocking_reason
                                    .as_deref()
                                    .unwrap_or("ci_fix reported status=unfixable.");
                                let _ = worktree.cleanup();
                                drop(post_run);
                                return self
                                    .escalate_pr_with_checks(
                                        issue.number,
                                        &live_detail.pr,
                                        Stage::CiFix,
                                        "ci_fix_unfixable",
                                        detail,
                                        &issue_budget,
                                        &failed_checks,
                                    )
                                    .await;
                            }
                            CiFixStatus::TransientFlake => {
                                // Defense in depth: confirm worktree HEAD still equals the failing
                                // PR SHA before authorizing a no-commit flake rerun.
                                let post_ci_fix_sha =
                                    self.ports.git.current_head_sha(worktree.path())?;
                                if !post_ci_fix_sha.eq_ignore_ascii_case(&current_head_sha) {
                                    let _ = worktree.cleanup();
                                    drop(post_run);
                                    return self
                                        .escalate_pr_with_checks(
                                            issue.number,
                                            &live_detail.pr,
                                            Stage::CiFix,
                                            "worktree_head_mismatch",
                                            &format!(
                                                "ci_fix reported transient_flake, but local worktree HEAD `{post_ci_fix_sha}` does not match failing PR #{pr_number} HEAD `{current_head_sha}`."
                                            ),
                                            &issue_budget,
                                            &failed_checks,
                                        )
                                        .await;
                                }
                                // No push or attempt marker: recheck the remote head and CI
                                // through the bounded watch before spending a flake rerun.
                                pending_rerun = Some(PendingCiRerun {
                                    head_sha: current_head_sha,
                                    checks: ci_summary.failed_checks,
                                    reason: CiRerunReason::Flake {
                                        label: "transient CI flake (reported by ci_fix)",
                                        root_cause: ci_fix_out.root_cause,
                                    },
                                });
                                continue;
                            }
                            CiFixStatus::Fixed => {}
                        }

                        // Run pre-push `checks.local_command` gate before pushing.
                        drop(post_run);
                        let local = match self
                            .run_local_check_gate(
                                &issue,
                                Some(pr_number),
                                worktree.path(),
                                &pr_branch,
                                worktree.base_sha(),
                                Stage::CiFix,
                                &issue_comment_entries,
                                &agents_guide,
                                &adr_index,
                                &relevant_adrs,
                                &mut issue_budget,
                            )
                            .await?
                        {
                            LocalGateOutcome::Passed {
                                last_gate_result, ..
                            } => last_gate_result,
                            LocalGateOutcome::Cancelled => {
                                let _ = worktree.cleanup();
                                return Ok(CycleOutcome::Shutdown);
                            }
                            LocalGateOutcome::Escalated {
                                stage,
                                reason_code,
                                detail,
                            } => {
                                let _ = worktree.cleanup();
                                return self
                                    .escalate_pr_with_checks(
                                        issue.number,
                                        &live_detail.pr,
                                        stage,
                                        &reason_code,
                                        &detail,
                                        &issue_budget,
                                        &failed_checks,
                                    )
                                    .await;
                            }
                        };

                        let mut push = self.stage_phase(&ci_corr, "push");
                        let new_head_sha = self.ports.git.current_head_sha(worktree.path())?;
                        if new_head_sha.eq_ignore_ascii_case(&from_sha) {
                            let _ = worktree.cleanup();
                            drop(push);
                            return self.escalate_pr_with_checks(
                                issue.number,
                                &live_detail.pr,
                                Stage::CiFix,
                                "ci_fix_no_commit",
                                "ci_fix reported fixed but HEAD did not advance after local checks.",
                                &issue_budget,
                                &failed_checks,
                            ).await;
                        }
                        // Validate and format the attempt marker before pushing so a marker
                        // formatting failure escalates cleanly without pushing unrecorded commits.
                        let delta_credits = (issue_budget.spent() - credits_before).max(0.0);
                        let marker = AttemptMarker {
                            v: 1,
                            attempt_type: AttemptType::CiFix,
                            count: next_attempt,
                            head: new_head_sha.clone(),
                            from: Some(from_sha),
                            agent: Some(self.ctx.agent_login.clone()),
                            at: Some(self.ports.runtime.now_utc()),
                            credits: (delta_credits > 0.0).then_some(delta_credits),
                        };
                        ci_corr.head_sha = Some(new_head_sha.clone());
                        push.corr.head_sha.clone_from(&ci_corr.head_sha);
                        let marker_line = match self.format_attempt_marker_or_log(&marker, &ci_corr)
                        {
                            Ok(line) => line,
                            Err(detail) => {
                                let _ = worktree.cleanup();
                                drop(push);
                                return self
                                    .escalate_pr_with_checks(
                                        issue.number,
                                        &live_detail.pr,
                                        Stage::CiFix,
                                        ATTEMPT_MARKER_FORMAT_FAILED_REASON,
                                        &detail,
                                        &issue_budget,
                                        &failed_checks,
                                    )
                                    .await;
                            }
                        };

                        // ADR 0003 crash-safety ordering: push BEFORE posting attempt marker.
                        if let Err(detail) = self
                            .check_adr_publication(worktree.path(), Some(pr_number))
                            .await
                        {
                            let _ = worktree.cleanup();
                            drop(push);
                            return self
                                .escalate_pr_with_checks(
                                    issue.number,
                                    &live_detail.pr,
                                    Stage::CiFix,
                                    "adr_allocation",
                                    &detail,
                                    &issue_budget,
                                    &failed_checks,
                                )
                                .await;
                        }
                        let Some(current) =
                            self.live_rework_head(&live_detail.pr, issue.number).await?
                        else {
                            return Ok(CycleOutcome::Idle);
                        };
                        live_detail = current;
                        let push_token = self.resolve_git_push_token().await?;
                        self.change_draft_state(
                            &mut live_detail.pr,
                            DraftChange::Stage5Rework,
                            &ci_corr,
                        )
                        .await?;
                        if let Err(err) = self.ports.git.push_branch(
                            worktree.path(),
                            &pr_branch,
                            push_token.as_ref(),
                        ) {
                            let _ = worktree.cleanup();
                            drop(push);
                            return self
                                .escalate_pr_with_checks(
                                    issue.number,
                                    &live_detail.pr,
                                    Stage::CiFix,
                                    "git_push_failed",
                                    &err.to_string(),
                                    &issue_budget,
                                    &failed_checks,
                                )
                                .await;
                        }

                        let checks = self
                            .publish_stage5_checks(
                                &ci_corr,
                                worktree.path(),
                                &issue,
                                &live_detail.pr,
                                local.as_ref(),
                            )
                            .await?;
                        self.apply_pr_metadata(
                            &mut live_detail.pr,
                            None,
                            None,
                            checks.validation(),
                        )
                        .await?;

                        let fix_comment =
                            self.redact(&format_ci_fix_comment(&ci_fix_out, &marker_line));
                        self.ports
                            .github
                            .comment_issue(&self.ctx.repo, pr_number, &fix_comment)
                            .await?;
                        if let PushChecks::Failed { detail, published } = checks {
                            let _ = worktree.cleanup();
                            drop(push);
                            live_detail.pr.head_sha = new_head_sha;
                            return self
                                .escalate_pr_with_checks(
                                    issue.number,
                                    &live_detail.pr,
                                    Stage::CiFix,
                                    "check_run_publish_failed",
                                    &detail,
                                    &issue_budget,
                                    &published,
                                )
                                .await;
                        }
                        drop(push);
                        let _convergence = self.stage_phase(&ci_corr, "convergence");
                        if let Some(outcome) = self
                            .after_rework(
                                issue.number,
                                &live_detail.pr,
                                &new_head_sha,
                                &ci_corr,
                                false,
                            )
                            .await?
                        {
                            let _ = worktree.cleanup();
                            return Ok(outcome);
                        }
                        continue;
                    }
                    CiFailureClass::InheritedFromMain => {
                        let failing_names: Vec<String> =
                            inherited_checks.iter().map(|c| c.name.clone()).collect();
                        let diag = self.redact(&format_ci_inherited_from_main_comment(
                            &failing_names,
                            &self.ctx.default_branch,
                        ));
                        self.ports
                            .github
                            .comment_issue(&self.ctx.repo, pr_number, &diag)
                            .await?;

                        // Wait cleanly while `main` is red (without invoking ci_fix or consuming ci_fix_attempts).
                        drop(setup);
                        let wait_start = self.ports.runtime.now_utc();
                        let timeout = Duration::from_secs(self.config.polling.ci_timeout_seconds);
                        let poll_interval =
                            Duration::from_secs(self.config.polling.ci_poll_interval_seconds);
                        let timeout_ms = i64::try_from(timeout.as_millis()).unwrap_or(i64::MAX);
                        let mut main_recovered = false;
                        let mut slept = false;
                        let mut recovery_checks = Vec::new();
                        let mut last_poll_error: Option<String> = None;

                        loop {
                            let elapsed_ms = self
                                .ports
                                .runtime
                                .now_utc()
                                .signed_duration_since(wait_start)
                                .num_milliseconds();
                            if elapsed_ms >= timeout_ms {
                                break;
                            }
                            if self.ports.runtime.sleep_or_shutdown(poll_interval).await {
                                return Ok(CycleOutcome::Shutdown);
                            }
                            slept = true;
                            match self.get_ci_checks(&self.ctx.default_branch).await {
                                Ok(refreshed_main) => {
                                    last_poll_error = None;
                                    recovery_checks = refreshed_main;
                                    if has_main_baseline_recovered_for_checks(
                                        &inherited_checks,
                                        &recovery_checks,
                                    ) {
                                        main_recovered = true;
                                        break;
                                    }
                                }
                                Err(err) => {
                                    last_poll_error = Some(err.to_string());
                                }
                            }
                        }

                        if slept {
                            // Unrelated failures do not prevent recovery of the inherited checks.
                            recovery_checks.retain(|check| {
                                inherited_checks
                                    .iter()
                                    .any(|failed| check.same_check_as(failed))
                            });
                            self.emit_main_baseline_ci_run_completed(
                                &ci_corr,
                                wait_start,
                                self.ports.runtime.now_utc(),
                                &summarize_check_runs(&recovery_checks),
                                !main_recovered,
                            );
                        }

                        if main_recovered {
                            // Re-enter through the uncached PR read and bounded CI watch. A push
                            // or manual retry during the baseline wait supersedes the old snapshot.
                            pending_rerun = Some(PendingCiRerun {
                                head_sha: current_head_sha,
                                reason: CiRerunReason::Inherited {
                                    targets: inherited_checks.into_iter().cloned().collect(),
                                },
                                checks: ci_summary.failed_checks,
                            });
                            continue;
                        }

                        let recovery = self.stage_phase(&ci_corr, "convergence");
                        let Some(refreshed) = refresh_after_ci().await? else {
                            return Ok(CycleOutcome::Idle);
                        };
                        if head_changed(&refreshed) {
                            replacement_after_watch = Some(refreshed);
                            continue;
                        }
                        let detail = match last_poll_error {
                            Some(err) => format!(
                                "Required check(s) {} did not confirm recovery on `{}` before timeout (last check-runs API error: {err}); escalated without consuming ci_fix_attempts.",
                                failing_names.join(", "),
                                self.ctx.default_branch
                            ),
                            None => format!(
                                "Required check(s) {} remained red on `{}`; escalated without consuming ci_fix_attempts.",
                                failing_names.join(", "),
                                self.ctx.default_branch
                            ),
                        };
                        drop(recovery);
                        return self
                            .escalate_pr_with_checks(
                                issue.number,
                                &refreshed.pr,
                                Stage::CiFix,
                                "ci_inherited_from_main",
                                &detail,
                                &issue_budget,
                                &failed_checks,
                            )
                            .await;
                    }
                    CiFailureClass::InfraFlake => {
                        pending_rerun = Some(PendingCiRerun {
                            head_sha: current_head_sha,
                            checks: ci_summary.failed_checks,
                            reason: CiRerunReason::Flake {
                                label: "infrastructure flakes",
                                root_cause: None,
                            },
                        });
                        continue;
                    }
                    CiFailureClass::Unknown => {
                        let failing_names: Vec<String> = ci_summary
                            .failed_checks
                            .iter()
                            .map(|c| format!("{} ({:?})", c.name, c.conclusion))
                            .collect();
                        let detail = match main_baseline_error {
                            Some(err) => format!(
                                "CI failure attribution returned `unknown` because querying `{}` check runs failed until timeout ({err}) for: {}. Refusing to auto-merge.",
                                self.ctx.default_branch,
                                failing_names.join(", ")
                            ),
                            None => format!(
                                "CI failure attribution returned `unknown` (missing or inconclusive `{}` baseline) for: {}. Refusing to auto-merge.",
                                self.ctx.default_branch,
                                failing_names.join(", ")
                            ),
                        };
                        drop(setup);
                        return self
                            .escalate_pr_with_checks(
                                issue.number,
                                &live_detail.pr,
                                Stage::CiFix,
                                "ci_failure_unknown",
                                &detail,
                                &issue_budget,
                                &failed_checks,
                            )
                            .await;
                    }
                }
            }

            // ---------- Sub-phase 5c: Check mergeability and sync the default branch ----------
            let mut conv_corr = self.pr_corr(Some(issue.number), pr_number, None);
            conv_corr.head_sha = Some(current_head_sha.clone());
            let mut convergence = self.stage_phase(&conv_corr, "convergence");
            // Clean PRs go through Stage 6's live guard; unknown mergeability is polled below.
            // Refresh before Stage 5 itself can requeue or sync after a green watch.
            let stage6_base_sync_required = base_sync_required_heads.contains(&current_head_sha);
            if awaiting_review
                || ci_status == Some(CiCheckStatus::NotRequired)
                || is_pr_github_behind_or_conflicted(&live_detail)
                || stage6_base_sync_required
            {
                let Some(refreshed) = refresh_after_ci().await? else {
                    return Ok(CycleOutcome::Idle);
                };
                if head_changed(&refreshed) {
                    replacement_after_watch = Some(refreshed);
                    continue;
                }
                live_detail = refreshed;
            }
            // Re-fetch mergeability if GitHub is still computing it asynchronously.
            let mut merge_detail = live_detail;
            for _ in 0..MAX_MERGEABILITY_RETRIES {
                if !is_pr_mergeability_unknown(&merge_detail) {
                    break;
                }
                if convergence.sleep_or_shutdown(Duration::from_secs(2)).await {
                    return Ok(CycleOutcome::Shutdown);
                }
                let Some(refreshed) = refresh_after_ci().await? else {
                    return Ok(CycleOutcome::Idle);
                };
                merge_detail = refreshed;
                if head_changed(&merge_detail) {
                    break;
                }
            }

            if head_changed(&merge_detail) {
                replacement_after_watch = Some(merge_detail);
                continue;
            }

            let pr_author = merge_detail
                .pr
                .author
                .as_deref()
                .map_or("", str::trim)
                .to_string();
            if pr_author.is_empty() {
                drop(convergence);
                return self
                    .escalate_pr_to_human(
                        issue.number,
                        &merge_detail.pr,
                        Stage::Feedback,
                        "missing_pr_author",
                        &format!(
                            "PR #{pr_number} has no GitHub author login; refusing to advance Stage 5 convergence without verified PR authorship."
                        ),
                        &issue_budget,
                    )
                    .await;
            }

            if !self.can_advance_owned_pr(&merge_detail.pr)
                || merge_detail.pr.head_ref != pr_branch
                || (has_needs_review
                    && !has_any_label_ci(&merge_detail.pr.labels, &[LABEL_NEEDS_REVIEW]))
            {
                return Ok(CycleOutcome::Idle);
            }
            if !needs_pre_review_sync(&merge_detail, self.config.merge.mode) {
                if early_sync {
                    continue;
                }
                if awaiting_review && !stage6_base_sync_required {
                    if !self.issue_allows_work(issue.number).await? {
                        return Ok(CycleOutcome::Idle);
                    }
                    self.queue_for_review(&mut merge_detail.pr, &conv_corr)
                        .await?;
                    return Ok(CycleOutcome::PrAwaitingReview {
                        issue_number: issue.number,
                        pr_number,
                        head_sha: current_head_sha,
                    });
                }
                if ci_status == Some(CiCheckStatus::NotRequired) && !stage6_base_sync_required {
                    drop(convergence);
                    return self.escalate_pr_to_human(
                        issue.number,
                        &merge_detail.pr,
                        Stage::CiFix,
                        "ci_not_required",
                        "reconciliation.ci is 'none'. Review does not require CI, but automated merge requires external checks. Verify and merge manually.",
                        &issue_budget,
                    ).await;
                }
            }
            let target = self
                .ports
                .git
                .stage5c_target(pr_number, &current_head_sha, &pr_branch)?;
            let requirement = if stage6_base_sync_required {
                Stage5cRequirement::DirectBaseRejected
            } else {
                Stage5cRequirement::Normal
            };
            let plan = plan_stage5c_sync(
                &merge_detail,
                &target,
                requirement,
                &self.config,
                counts.sync_attempts,
            );
            if plan == Stage5cSync::Skip && awaiting_review {
                // A direct merge race can outlive approval. There is no update
                // to make, but the replacement review evidence is still required.
                base_sync_required_heads.remove(&current_head_sha);
                continue;
            }
            let mut sync_corr = self.pr_corr(
                Some(issue.number),
                pr_number,
                Some(Stage::ConflictResolution),
            );
            sync_corr.head_sha = Some(current_head_sha.clone());
            sync_corr.base_sha = Some(target.sha.clone());
            let max_syncs = self.config.limits.max_sync_attempts;
            if plan != Stage5cSync::Skip {
                if !self.issue_allows_work(issue.number).await?
                    || self.review_in_progress(&merge_detail.pr).await?
                {
                    return Ok(CycleOutcome::Idle);
                }
                self.emit_retry_checked(
                    &sync_corr,
                    "sync_attempts",
                    counts.sync_attempts,
                    max_syncs,
                    plan == Stage5cSync::Exhausted,
                );
            }
            match plan {
                Stage5cSync::Skip if ci_status != Some(CiCheckStatus::Passed) => {
                    return Ok(CycleOutcome::Idle);
                }
                Stage5cSync::Exhausted => {
                    drop(convergence);
                    return self
                        .escalate_pr_to_human(
                            issue.number,
                            &merge_detail.pr,
                            Stage::ConflictResolution,
                            "max_sync_attempts_exceeded",
                            &format!(
                                "PR #{pr_number} reached limits.max_sync_attempts ({}/{max_syncs}).",
                                counts.sync_attempts
                            ),
                            &issue_budget,
                        )
                        .await;
                }
                Stage5cSync::ServerFirst => {
                    return Err(AgentError::UnsupportedCapability(
                        "Stage 5c server-first branch updates are not supported by this runner"
                            .into(),
                    ));
                }
                Stage5cSync::Skip if self.config.merge.mode != MergeMode::Direct => {
                    return Err(AgentError::UnsupportedCapability(
                        "Delegated merges are not supported by this runner".into(),
                    ));
                }
                Stage5cSync::Local | Stage5cSync::Skip => {}
            }

            // Local sync and Stage 6's complete changed-path evidence both need a checkout.
            let worktree = match checkout(&sync_corr) {
                Ok(wt) => wt,
                Err(err) => {
                    drop(convergence);
                    return self
                        .escalate_pr_to_human(
                            issue.number,
                            &merge_detail.pr,
                            Stage::ConflictResolution,
                            "worktree_reconstruct_failed",
                            &err.to_string(),
                            &issue_budget,
                        )
                        .await;
                }
            };
            // Before merging, HEAD still identifies the proposal even for add/add conflicts.
            let repairs = match self.adr_plan(worktree.path(), Some(pr_number)).await {
                Ok((_, repairs)) => repairs,
                Err(detail) => {
                    let _ = worktree.cleanup();
                    drop(convergence);
                    return self
                        .escalate_pr_to_human(
                            issue.number,
                            &merge_detail.pr,
                            Stage::ConflictResolution,
                            "adr_allocation",
                            &detail,
                            &issue_budget,
                        )
                        .await;
                }
            };
            if plan == Stage5cSync::Skip && repairs.is_empty() {
                let merge_race_retries = merge_race_retries_by_head
                    .get(&current_head_sha)
                    .copied()
                    .unwrap_or(0);
                drop(convergence);
                match self
                    .execute_stage6_and_stage7(Stage6Context {
                        issue,
                        merge_detail,
                        feature_worktree: worktree,
                        threads,
                        pr_comments,
                        issue_comment_entries,
                        review_rounds,
                        ci_fix_attempts: counts.ci_fix_attempts,
                        sync_attempts: counts.sync_attempts,
                        merge_race_retries,
                        max_merge_race_retries: MAX_STAGE6_MERGE_RACE_RETRIES,
                        issue_budget,
                        prev_stage,
                    })
                    .await?
                {
                    Stage6Outcome::Completed(outcome) => return Ok(outcome),
                    Stage6Outcome::RetryConvergence(retry) => {
                        let mut retry_phase = self.stage_phase(&conv_corr, "convergence");
                        merge_race_retries_by_head.insert(
                            current_head_sha.clone(),
                            merge_race_retries.saturating_add(1),
                        );
                        if retry.failure_kind == PrMergeFailureKind::BaseConflictOrOutOfDate {
                            base_sync_required_heads.insert(current_head_sha.clone());
                        }
                        issue = retry.issue;
                        issue_comment_entries = retry.issue_comment_entries;
                        issue_budget = retry.issue_budget;
                        prev_stage = retry.prev_stage;

                        if retry_phase.sleep_or_shutdown(Duration::from_secs(2)).await {
                            if let Some(wt) = retry.feature_worktree {
                                let _ = wt.cleanup();
                            }
                            return Ok(CycleOutcome::Shutdown);
                        }

                        retained = retry.feature_worktree.map(|wt| (current_head_sha, wt));
                        continue;
                    }
                }
            }

            // A competing open PR need not cause a Git conflict. Use the same bounded,
            // author-only repair path, never a background edit or an approval shortcut.
            if !repairs.is_empty() {
                let Some(current) = self
                    .live_rework_head(&merge_detail.pr, issue.number)
                    .await?
                else {
                    return Ok(CycleOutcome::Idle);
                };
                merge_detail = current;
                if counts.sync_attempts >= max_syncs {
                    let _ = worktree.cleanup();
                    drop(convergence);
                    return self
                        .escalate_pr_to_human(
                            issue.number,
                            &merge_detail.pr,
                            Stage::ConflictResolution,
                            "max_sync_attempts_exceeded",
                            "ADR collision requires repair but limits.max_sync_attempts is exhausted.",
                            &issue_budget,
                        )
                        .await;
                }
            }
            drop(convergence);
            let mut sync = self.stage_phase(&sync_corr, "setup");
            let next_sync = counts.sync_attempts.saturating_add(1);
            let from_sha = self.ports.git.current_head_sha(worktree.path())?;
            if !from_sha.eq_ignore_ascii_case(&current_head_sha) {
                let _ = worktree.cleanup();
                continue;
            }
            let credits_before = issue_budget.spent();

            let mut merged = self
                .ports
                .git
                .merge_sync_target(worktree.path(), &target.sha)?;
            if !repairs.is_empty()
                && matches!(
                    merged,
                    MergeOriginMainResult::MergedCleanly { .. }
                        | MergeOriginMainResult::AlreadyUpToDate
                )
            {
                merged = MergeOriginMainResult::Conflicts {
                    conflict_files: repairs.iter().map(|r| r.path.clone()).collect(),
                };
            }
            let conflict_output = match merged {
                MergeOriginMainResult::AlreadyUpToDate
                    if stage6_base_sync_required
                        && !is_pr_github_behind_or_conflicted(&merge_detail) =>
                {
                    // A transient merge race can leave nothing to push. Keep the per-SHA retry cap.
                    base_sync_required_heads.remove(&current_head_sha);
                    continue;
                }
                MergeOriginMainResult::AlreadyUpToDate => {
                    // Local branch already contains `origin/main` while GitHub reported dirty/behind.
                    let _ = worktree.cleanup();
                    drop(sync);
                    return self
                        .escalate_pr_to_human(
                            issue.number,
                            &merge_detail.pr,
                            Stage::ConflictResolution,
                            "merge_state_inconsistent",
                            &format!(
                                "GitHub reported mergeable={:?}, mergeable_state={:?} for PR #{pr_number}, but `origin/{}` is already an ancestor of HEAD.",
                                merge_detail.mergeable,
                                merge_detail.mergeable_state,
                                self.ctx.default_branch
                            ),
                            &issue_budget,
                        )
                        .await;
                }
                MergeOriginMainResult::MergedCleanly { .. } => None,
                MergeOriginMainResult::NonTextualConflicts => {
                    let _ = self.ports.git.abort_merge(worktree.path());
                    let _ = worktree.cleanup();
                    drop(sync);
                    return self
                        .escalate_pr_to_human(
                            issue.number,
                            &merge_detail.pr,
                            Stage::ConflictResolution,
                            "conflict_unresolvable",
                            "The default-branch merge has non-textual conflicts requiring manual resolution.",
                            &issue_budget,
                        )
                        .await;
                }
                MergeOriginMainResult::Conflicts { conflict_files } => {
                    self.emit_stage_transition(&sync_corr, prev_stage, Stage::ConflictResolution);
                    prev_stage = Some(Stage::ConflictResolution);

                    let mut guide = agents_guide.clone();
                    for repair in &repairs {
                        guide.push_str("\n\n");
                        guide.push_str(&repair.instruction());
                    }
                    let conflict_prompt_ctx = PromptContext {
                        repo: self.ctx.repo.clone(),
                        issue_number: issue.number,
                        issue_title: issue.title.clone(),
                        issue_body: issue.body.clone(),
                        issue_comments: issue_comment_entries.clone(),
                        adr_index: adr_index.clone(),
                        relevant_adrs: relevant_adrs.clone(),
                        agents_guide: guide,
                        pr_number: Some(pr_number),
                        pr_title: Some(merge_detail.pr.title.clone()),
                        pr_body: Some(merge_detail.pr.body.clone()),
                        base_branch: Some(self.ctx.default_branch.clone()),
                        head_branch: Some(pr_branch.clone()),
                        head_sha: Some(from_sha.clone()),
                        conflict_files,
                        attempt_number: Some(next_sync),
                        max_attempts: Some(max_syncs),
                        ..Default::default()
                    };
                    let rendered = self.render_prompt_with_telemetry(
                        Stage::ConflictResolution,
                        &conflict_prompt_ctx,
                        &sync_corr,
                    )?;
                    let cr_req = StageRunRequest {
                        stage: Stage::ConflictResolution.into(),
                        workdir: worktree.path().to_path_buf(),
                        base_sha: from_sha.clone(),
                        rendered_prompt: rendered,
                        correlation: sync_corr.clone(),
                        validation_ctx: OutputValidationContext::default(),
                        host_profile: self.ctx.host_profile.clone(),
                        copilot_home: self.ctx.copilot_home.clone(),
                        timeout_override: None,
                    };

                    drop(sync);
                    let attempt = self
                        .stages()
                        .attempts(&cr_req, &mut issue_budget)
                        .run()
                        .await;
                    sync = self.stage_phase(&sync_corr, "post_run");
                    let cr_out = match attempt {
                        StageAttemptOutcome::Cancelled => {
                            let _ = self.ports.git.abort_merge(worktree.path());
                            let _ = worktree.cleanup();
                            return Ok(CycleOutcome::Shutdown);
                        }
                        StageAttemptOutcome::BudgetExceeded { spent, limit } => {
                            let _ = self.ports.git.abort_merge(worktree.path());
                            let _ = worktree.cleanup();
                            drop(sync);
                            return self
                                .escalate_pr_to_human(
                                    issue.number,
                                    &merge_detail.pr,
                                    Stage::ConflictResolution,
                                    "budget_exceeded",
                                    &format!(
                                        "Cumulative issue AI credit budget reached ({spent:.2} / {limit:.2})."
                                    ),
                                    &issue_budget,
                                )
                                .await;
                        }
                        StageAttemptOutcome::Failed {
                            reason_code,
                            detail,
                        } => {
                            let _ = self.ports.git.abort_merge(worktree.path());
                            let _ = worktree.cleanup();
                            drop(sync);
                            return self
                                .escalate_pr_to_human(
                                    issue.number,
                                    &merge_detail.pr,
                                    Stage::ConflictResolution,
                                    &reason_code,
                                    &detail,
                                    &issue_budget,
                                )
                                .await;
                        }
                        StageAttemptOutcome::Completed(res) => {
                            if let Some(StageOutput::ConflictResolution(out)) =
                                res.parsed_output.map(|p| p.output)
                            {
                                out
                            } else {
                                let _ = self.ports.git.abort_merge(worktree.path());
                                let _ = worktree.cleanup();
                                drop(sync);
                                return self
                                    .escalate_pr_to_human(
                                        issue.number,
                                        &merge_detail.pr,
                                        Stage::ConflictResolution,
                                        "schema_error",
                                        "conflict_resolution did not return a valid ConflictResolutionOutput payload.",
                                        &issue_budget,
                                    )
                                    .await;
                            }
                        }
                    };

                    if cr_out.status == ConflictResolutionStatus::Unresolvable {
                        let _ = self.ports.git.abort_merge(worktree.path());
                        let detail = cr_out
                            .blocking_reason
                            .as_deref()
                            .unwrap_or("conflict_resolution reported status=unresolvable.");
                        let _ = worktree.cleanup();
                        drop(sync);
                        return self
                            .escalate_pr_to_human(
                                issue.number,
                                &merge_detail.pr,
                                Stage::ConflictResolution,
                                "conflict_unresolvable",
                                detail,
                                &issue_budget,
                            )
                            .await;
                    }
                    Some(cr_out)
                }
            };

            // Verify `origin/<default_branch>` is an ancestor of HEAD before running local checks and pushing.
            if !self
                .ports
                .git
                .is_sync_target_ancestor(worktree.path(), &target.sha)?
            {
                let _ = worktree.cleanup();
                drop(sync);
                return self
                    .escalate_pr_to_human(
                        issue.number,
                        &merge_detail.pr,
                        Stage::ConflictResolution,
                        "contract_violation",
                        &format!(
                            "Merged HEAD does not contain origin/{} as an ancestor after Stage 5c sync.",
                            self.ctx.default_branch
                        ),
                        &issue_budget,
                    )
                    .await;
            }

            // Run pre-push `checks.local_command` gate before pushing merged commit.
            drop(sync);
            let local = match self
                .run_local_check_gate(
                    &issue,
                    Some(pr_number),
                    worktree.path(),
                    &pr_branch,
                    worktree.base_sha(),
                    Stage::ConflictResolution,
                    &issue_comment_entries,
                    &agents_guide,
                    &adr_index,
                    &relevant_adrs,
                    &mut issue_budget,
                )
                .await?
            {
                LocalGateOutcome::Passed {
                    last_gate_result, ..
                } => last_gate_result,
                LocalGateOutcome::Cancelled => {
                    let _ = worktree.cleanup();
                    return Ok(CycleOutcome::Shutdown);
                }
                LocalGateOutcome::Escalated {
                    stage,
                    reason_code,
                    detail,
                } => {
                    let _ = worktree.cleanup();
                    return self
                        .escalate_pr_to_human(
                            issue.number,
                            &merge_detail.pr,
                            stage,
                            &reason_code,
                            &detail,
                            &issue_budget,
                        )
                        .await;
                }
            };

            let mut push = self.stage_phase(&sync_corr, "push");
            let new_head_sha = self.ports.git.current_head_sha(worktree.path())?;
            // Validate and format the attempt marker before pushing so a marker
            // formatting failure escalates cleanly without pushing unrecorded commits.
            let delta_credits = (issue_budget.spent() - credits_before).max(0.0);
            let marker = AttemptMarker {
                v: 1,
                attempt_type: AttemptType::Sync,
                count: next_sync,
                head: new_head_sha.clone(),
                from: Some(from_sha),
                agent: Some(self.ctx.agent_login.clone()),
                at: Some(self.ports.runtime.now_utc()),
                credits: (delta_credits > 0.0).then_some(delta_credits),
            };
            sync_corr.head_sha = Some(new_head_sha.clone());
            push.corr.head_sha.clone_from(&sync_corr.head_sha);
            let marker_line = match self.format_attempt_marker_or_log(&marker, &sync_corr) {
                Ok(line) => line,
                Err(detail) => {
                    let _ = worktree.cleanup();
                    drop(push);
                    return self
                        .escalate_pr_to_human(
                            issue.number,
                            &merge_detail.pr,
                            Stage::ConflictResolution,
                            ATTEMPT_MARKER_FORMAT_FAILED_REASON,
                            &detail,
                            &issue_budget,
                        )
                        .await;
                }
            };

            // ADR 0003 crash-safety ordering: push BEFORE posting attempt marker.
            let paths = match self
                .check_adr_publication(worktree.path(), Some(pr_number))
                .await
            {
                Ok(paths) => paths,
                Err(detail) => {
                    let _ = worktree.cleanup();
                    drop(push);
                    return self
                        .escalate_pr_to_human(
                            issue.number,
                            &merge_detail.pr,
                            Stage::ConflictResolution,
                            "adr_allocation",
                            &detail,
                            &issue_budget,
                        )
                        .await;
                }
            };
            let Some(current) = self
                .live_rework_head(&merge_detail.pr, issue.number)
                .await?
            else {
                return Ok(CycleOutcome::Idle);
            };
            if (early_sync && !needs_pre_review_sync(&current, self.config.merge.mode))
                || plan_stage5c_sync(
                    &current,
                    &target,
                    requirement,
                    &self.config,
                    counts.sync_attempts,
                ) != plan
            {
                return Ok(CycleOutcome::Idle);
            }
            merge_detail = current;
            let title = conflict_output.as_ref().and_then(|o| o.pr_title.as_deref());
            let summary = conflict_output
                .as_ref()
                .and_then(|o| o.pr_summary_bullets.as_deref());
            if !repairs.is_empty() {
                let (updated_title, updated_body) =
                    self.pr_metadata(&merge_detail.pr, title, summary);
                let diff = self.ports.git.compute_pr_diff(
                    worktree.path(),
                    &self.ctx.default_branch,
                    &new_head_sha,
                )?;
                for repair in &repairs {
                    if let Err(detail) = repair.verify(
                        &paths,
                        updated_title.as_deref().unwrap_or(&merge_detail.pr.title),
                        updated_body.as_deref().unwrap_or(&merge_detail.pr.body),
                        &diff.unified_diff,
                    ) {
                        let _ = worktree.cleanup();
                        drop(push);
                        return self
                            .escalate_pr_to_human(
                                issue.number,
                                &merge_detail.pr,
                                Stage::ConflictResolution,
                                "adr_allocation",
                                &detail,
                                &issue_budget,
                            )
                            .await;
                    }
                }
            }
            let push_token = self.resolve_git_push_token().await?;
            self.change_draft_state(&mut merge_detail.pr, DraftChange::Stage5Rework, &sync_corr)
                .await?;
            if let Err(err) =
                self.ports
                    .git
                    .push_branch(worktree.path(), &pr_branch, push_token.as_ref())
            {
                let _ = worktree.cleanup();
                drop(push);
                return self
                    .escalate_pr_to_human(
                        issue.number,
                        &merge_detail.pr,
                        Stage::ConflictResolution,
                        "git_push_failed",
                        &err.to_string(),
                        &issue_budget,
                    )
                    .await;
            }

            let checks = self
                .publish_stage5_checks(
                    &sync_corr,
                    worktree.path(),
                    &issue,
                    &merge_detail.pr,
                    local.as_ref(),
                )
                .await?;
            self.apply_pr_metadata(&mut merge_detail.pr, title, summary, checks.validation())
                .await?;

            let sync_comment = self.redact(&format_sync_comment(
                conflict_output.as_ref(),
                &self.ctx.default_branch,
                local.is_some(),
                &marker_line,
            ));
            self.ports
                .github
                .comment_issue(&self.ctx.repo, pr_number, &sync_comment)
                .await?;
            if let PushChecks::Failed { detail, published } = checks {
                let _ = worktree.cleanup();
                drop(push);
                merge_detail.pr.head_sha = new_head_sha;
                return self
                    .escalate_pr_with_checks(
                        issue.number,
                        &merge_detail.pr,
                        Stage::ConflictResolution,
                        "check_run_publish_failed",
                        &detail,
                        &issue_budget,
                        &published,
                    )
                    .await;
            }
            drop(push);
            let _convergence = self.stage_phase(&sync_corr, "convergence");
            if let Some(outcome) = self
                .after_rework(
                    issue.number,
                    &merge_detail.pr,
                    &new_head_sha,
                    &sync_corr,
                    false,
                )
                .await?
            {
                let _ = worktree.cleanup();
                return Ok(outcome);
            }
            // Otherwise loop back to Stage 5b to verify CI passes on the newly synced head!
            retained = Some((new_head_sha, worktree));
        }

        let corr = self.pr_corr(
            Some(issue.number),
            pr_number,
            Some(Stage::ConflictResolution),
        );
        let cleanup = self.stage_phase(&corr, "cleanup");
        if let Some((_, wt)) = retained {
            let _ = wt.cleanup();
        }
        drop(cleanup);
        let Some(latest) = self.linked_stage5_pr(pr_number, issue.number).await? else {
            return Ok(CycleOutcome::Idle);
        };
        self.escalate_pr_to_human(
            issue.number,
            &latest.pr,
            Stage::ConflictResolution,
            "convergence_loop_limit",
            "Stage 5 convergence loop exceeded maximum bounded iterations without converging.",
            &issue_budget,
        )
        .await
    }

    // The push is durable. Defer only enforced publication failures until the
    // normal attempt comment and any feedback dispositions have been recorded.
    async fn publish_stage5_checks(
        &self,
        corr: &CorrelationContext,
        workdir: &Path,
        issue: &AgentIssue,
        pr: &AgentPullRequest,
        local: Option<&LocalGateCommandResult>,
    ) -> Result<PushChecks, AgentError> {
        let mut published = Vec::new();
        match self
            .publish_push_checks(corr, workdir, issue, Some(pr), local, &mut published)
            .await
        {
            Ok(line) => Ok(PushChecks::Complete(line)),
            Err(AgentError::Port(AgentPortError::GitHub(detail)))
                if self.config.checks.github_check_runs.mode == GitHubCheckRunsMode::Enforce =>
            {
                let head = corr.head_sha.as_deref().expect("pushed head");
                Ok(PushChecks::Failed {
                    detail: format!("Pushed `{head}`.\n\n{detail}"),
                    published,
                })
            }
            Err(err) => Err(err),
        }
    }

    fn pr_metadata(
        &self,
        pr: &AgentPullRequest,
        title: Option<&str>,
        summary_bullets: Option<&[String]>,
    ) -> (Option<String>, Option<String>) {
        let updated_title = title
            .and_then(|s| clean_pr_title(&self.redact(s)))
            .map(|s| self.redact(&s));
        let updated_body = summary_bullets
            .and_then(|bullets| {
                let redacted: Vec<String> = bullets.iter().map(|b| self.redact(b)).collect();
                refresh_pr_body_summary(&pr.body, &redacted)
            })
            .map(|body| self.redact(&body));
        (updated_title, updated_body)
    }

    async fn apply_pr_metadata(
        &self,
        pr: &mut AgentPullRequest,
        title: Option<&str>,
        summary_bullets: Option<&[String]>,
        validation: Option<&str>,
    ) -> Result<(bool, bool), AgentError> {
        let (updated_title, mut updated_body) = self.pr_metadata(pr, title, summary_bullets);
        if let Some(line) = validation {
            updated_body = Some(refresh_pr_validation(
                updated_body.as_deref().unwrap_or(&pr.body),
                line,
            ));
        }

        let updates = (updated_title.is_some(), updated_body.is_some());
        if updates == (false, false) {
            return Ok(updates);
        }
        self.ports
            .github
            .update_pull_request(
                &self.ctx.repo,
                pr.number,
                updated_title.as_deref(),
                updated_body.as_deref(),
            )
            .await?;
        if let Some(title) = updated_title {
            pr.title = title;
        }
        if let Some(body) = updated_body {
            pr.body = body;
        }
        Ok(updates)
    }

    #[allow(clippy::too_many_arguments)]
    async fn rerun_failed_checks(
        &self,
        issue_number: u64,
        pr: &AgentPullRequest,
        failed: Vec<CheckRunInfo>,
        snapshot: &CiChecksSummary,
        reason: CiRerunReason,
        ci_corr: &CorrelationContext,
        infra_reruns_by_head: &mut BTreeMap<String, u32>,
    ) -> Result<CiRerunOutcome, AgentError> {
        let (reason_code, context, mut next_rerun) = match reason {
            CiRerunReason::Inherited { .. } => {
                let names = failed
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let context = format!(
                    "`{}` recovered for check(s) {names}",
                    self.ctx.default_branch
                );
                let missing = missing_run_id_checks(&failed);
                if !missing.is_empty() {
                    return Ok(CiRerunOutcome::Escalate {
                        reason_code: "ci_inherited_rerun_unavailable",
                        detail: format!(
                            "{context}, but no workflow run ID was available for `gh run rerun --failed` on: {}; escalated without consuming ci_fix_attempts.",
                            missing.join(", ")
                        ),
                    });
                }
                ("ci_inherited_rerun_failed", format!("{context}."), None)
            }
            CiRerunReason::Flake { label, root_cause } => {
                let context = format!("PR #{} {label}", pr.number);
                let suffix = root_cause
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map_or_default(|s| format!(" Root cause: {s}"));
                let local = infra_reruns_by_head.get(&pr.head_sha).copied().unwrap_or(0);
                let next = match self
                    .next_flake_rerun(&failed, ci_corr, local, &context, &suffix)
                    .await
                {
                    Ok(next) => next,
                    Err(escalation) => return Ok(escalation),
                };
                (
                    "ci_infra_rerun_failed",
                    format!("{context} detected.{suffix}"),
                    Some(next),
                )
            }
        };

        let github = &self.ports.github;
        let repo = &self.ctx.repo;
        let mut targets_to_watch = RerunTargets::default();
        let mut refreshed_checks = None;
        let mut runs: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for check in failed {
            if let Some(run_id) = check.run_id {
                runs.entry(run_id).or_default().push(check);
            }
        }
        while let Some((run_id, targets)) = runs.pop_first() {
            // The watch may have waited for a manual retry in another workflow.
            let Some(live) = self.linked_stage5_pr(pr.number, issue_number).await? else {
                return Ok(CiRerunOutcome::Unlinked);
            };
            if !live.pr.head_sha.eq_ignore_ascii_case(&pr.head_sha) {
                break;
            }
            let before = RerunCheckBaseline::from_check_runs(&targets);
            if let Err(err) = github.rerun_failed_workflow(repo, run_id).await {
                let refreshed = match self.linked_stage5_pr(pr.number, issue_number).await {
                    Ok(None) => return Ok(CiRerunOutcome::Unlinked),
                    Ok(Some(live)) if !live.pr.head_sha.eq_ignore_ascii_case(&pr.head_sha) => break,
                    Ok(Some(_)) => self.get_ci_checks(&pr.head_sha).await,
                    Err(error) => Err(error),
                };
                let diagnostic = match refreshed {
                    Ok(checks) => {
                        // GitHub can queue jobs in the same workflow at different times.
                        let latest = latest_check_runs_by_name(&checks);
                        let running = |id| {
                            latest
                                .iter()
                                .any(|c| c.run_id == Some(id) && !is_check_completed(c))
                        };
                        let summary = summarize_check_runs(&checks);
                        let retry_observed = running(run_id)
                            || !is_post_rerun_snapshot_stale(&before, &checks, &BTreeSet::new());
                        if retry_observed {
                            targets_to_watch.track(before);
                            // Keep refresh evidence for diagnostics, not as a fresh watch poll.
                            for check in &latest {
                                if let Some(target) = targets_to_watch.diagnostic_for(check) {
                                    target.observe(check);
                                }
                            }
                        }
                        if has_new_failure(&snapshot.failed_checks, &summary) {
                            // Start the watch with this evidence, not a potentially stale poll.
                            refreshed_checks = Some(checks);
                            break;
                        }
                        if retry_observed {
                            runs.retain(|id, targets| {
                                *targets = remaining_failed_checks(targets, &summary);
                                !targets.is_empty() && !running(*id)
                            });
                            continue;
                        }
                        err.to_string()
                    }
                    Err(refresh_err) => format!("{err}; PR recheck failed: {refresh_err}"),
                };
                return Ok(CiRerunOutcome::Escalate {
                    reason_code,
                    detail: format!(
                        "{context} Rerunning PR workflow run {run_id} failed ({diagnostic}); escalated without consuming ci_fix_attempts."
                    ),
                });
            }
            // Charge once per batch, only after GitHub accepts a rerun.
            if let Some(next) = next_rerun.take() {
                infra_reruns_by_head.insert(pr.head_sha.clone(), next);
            }
            targets_to_watch.track(before);
        }
        Ok(CiRerunOutcome::Watch(PostRerunExpectation {
            head_sha: pr.head_sha.clone(),
            targets: targets_to_watch,
            refreshed_checks,
        }))
    }

    async fn next_flake_rerun(
        &self,
        failed_checks: &[CheckRunInfo],
        ci_corr: &CorrelationContext,
        local_reruns: u32,
        context: &str,
        root_cause_suffix: &str,
    ) -> Result<u32, CiRerunOutcome> {
        let unique_runs: BTreeSet<u64> = failed_checks.iter().filter_map(|c| c.run_id).collect();
        let missing_run_id_checks = missing_run_id_checks(failed_checks);

        let mut observed_reruns = failed_checks
            .iter()
            .map(|c| c.run_attempt.saturating_sub(1))
            .max()
            .unwrap_or(0);
        let limit = self.config.limits.max_ci_infra_reruns;

        // GitHub's `/commits/{ref}/check-runs` endpoint omits Actions `run_attempt` (defaulting
        // `CheckRunInfo.run_attempt` to 1 in production). Query each failed workflow run's
        // authoritative `run_attempt` so `limits.max_ci_infra_reruns` stays enforced across restarts.
        if local_reruns.max(observed_reruns) < limit
            && !unique_runs.is_empty()
            && missing_run_id_checks.is_empty()
        {
            for &run_id in &unique_runs {
                match self
                    .ports
                    .github
                    .get_workflow_run_attempt(&self.ctx.repo, run_id)
                    .await
                {
                    Ok(attempt) => {
                        observed_reruns = observed_reruns.max(attempt.saturating_sub(1));
                    }
                    Err(err) => {
                        return Err(CiRerunOutcome::Escalate {
                            reason_code: "ci_infra_rerun_unavailable",
                            detail: format!(
                                "{context} detected, but failed to query workflow run {run_id} attempt count ({err}); refusing to rerun without verifying limits.max_ci_infra_reruns.{root_cause_suffix}"
                            ),
                        });
                    }
                }
            }
        }

        let current_reruns = local_reruns.max(observed_reruns);
        let exceeded = current_reruns >= limit;
        self.emit_retry_checked(ci_corr, "ci_infra_reruns", current_reruns, limit, exceeded);

        if !missing_run_id_checks.is_empty() || unique_runs.is_empty() {
            return Err(CiRerunOutcome::Escalate {
                reason_code: "ci_infra_rerun_unavailable",
                detail: format!(
                    "{context} detected, but no workflow run ID was available for `gh run rerun --failed` on: {}. Retrigger the external checks manually.{root_cause_suffix}",
                    missing_run_id_checks.join(", ")
                ),
            });
        }

        if exceeded {
            return Err(CiRerunOutcome::Escalate {
                reason_code: "max_ci_infra_reruns_exceeded",
                detail: format!(
                    "{context} persisted after {current_reruns}/{limit} rerun(s).{root_cause_suffix}"
                ),
            });
        }

        Ok(current_reruns.saturating_add(1))
    }

    async fn after_rework(
        &self,
        issue_number: u64,
        pr: &AgentPullRequest,
        new_head_sha: &str,
        corr: &CorrelationContext,
        needs_reapproval: bool,
    ) -> Result<Option<CycleOutcome>, AgentError> {
        let pr_number = pr.number;
        let Some(mut detail) = self
            .review_head(pr_number, new_head_sha, &pr.head_ref, issue_number, true)
            .await?
        else {
            return Ok(Some(CycleOutcome::Idle));
        };
        if !self.issue_allows_work(issue_number).await? {
            return Ok(Some(CycleOutcome::Idle));
        }
        if needs_pre_review_sync(&detail, self.config.merge.mode) {
            return Ok(None);
        }
        if !needs_reapproval && !has_any_label_ci(&detail.pr.labels, &[LABEL_NEEDS_REVIEW]) {
            let reviews = self
                .ports
                .github
                .get_pr_reviews(&self.ctx.repo, pr_number)
                .await?;
            if are_required_approvals_met(
                &self.ctx.agent_login,
                new_head_sha,
                self.config.review.required_approvals,
                detail.review_decision.as_deref(),
                &reviews,
            ) {
                return Ok(None);
            }
        }
        self.queue_for_review(&mut detail.pr, corr).await?;
        Ok(Some(CycleOutcome::PrAwaitingReview {
            issue_number,
            pr_number,
            head_sha: new_head_sha.to_string(),
        }))
    }

    fn failed_job_log(
        &self,
        check: &CheckRunInfo,
        logs_by_run_id: &BTreeMap<u64, String>,
    ) -> FailedJobLog {
        let log = if check.kind == CiCheckKind::CommitStatus && check.run_id.is_none() {
            self.redact(&format!(
                "context: {}\nstate: {}\ndescription: {}\ntarget_url: {}",
                check.name,
                check.conclusion.as_deref().unwrap_or("unknown"),
                check.description.as_deref().unwrap_or("(none)"),
                check.details_url.as_deref().unwrap_or("(none)"),
            ))
        } else if let Some(log) = check.run_id.and_then(|id| logs_by_run_id.get(&id)) {
            log.clone()
        } else {
            self.redact(&format!(
                "Check '{}' failed with conclusion {:?}.",
                check.name, check.conclusion
            ))
        };
        FailedJobLog {
            job_name: self.redact(&check.name),
            log,
        }
    }

    fn record_completed_checks(
        &self,
        corr: &CorrelationContext,
        head_sha: &str,
        checks: &[CheckRunInfo],
        seen_completed: &mut HashSet<(CiCheckKind, String, u64, u32)>,
    ) {
        // Keep every attempt, not just the latest one used for gating.
        for check in filter_external_ci_checks(checks) {
            if is_check_completed(check)
                && seen_completed.insert((
                    check.kind,
                    head_sha.to_string(),
                    check.id,
                    check.run_attempt,
                ))
            {
                self.emit_ci_check_completed(corr, check, CiBranchContext::Pr);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn watch_pr_ci_until_terminal(
        &self,
        detail: &AgentPullRequestDetail,
        issue_number: u64,
        corr: &CorrelationContext,
        seen_completed: &mut HashSet<(CiCheckKind, String, u64, u32)>,
        post_rerun: Option<PostRerunExpectation>,
        rechecking_before_rerun: bool,
        awaiting_review: bool,
    ) -> CiWatchOutcome {
        let head_sha = detail.pr.head_sha.as_str();
        let (mut targets, mut refreshed_checks) =
            post_rerun.map_or_default(|exp| (exp.targets, exp.refreshed_checks));
        let previously_seen = seen_completed.len();
        let watch_start = self
            .ci_wait_start(&detail.pr)
            .unwrap_or_else(|| self.ports.runtime.now_utc());
        let timeout = Duration::from_secs(self.config.polling.ci_timeout_seconds);
        let mut early = false;
        let mut latest_attempts: BTreeMap<_, _> = targets
            .baselines
            .iter()
            .map(|baseline| {
                (
                    (
                        baseline.workflow_run_id,
                        baseline.check_name.trim().to_ascii_lowercase(),
                    ),
                    baseline.run_attempt,
                )
            })
            .collect();
        let mut observed_non_terminal: BTreeSet<String> = BTreeSet::new();
        let mut summary = summarize_check_runs(&[]);
        let mut timeout_checks = Vec::new();

        loop {
            if self.ports.runtime.is_shutdown() {
                return CiWatchOutcome::Cancelled;
            }

            let poll = if early {
                match self.linked_stage5_pr(detail.pr.number, issue_number).await {
                    Err(err) => Err(err),
                    Ok(None) => return CiWatchOutcome::Ineligible,
                    Ok(Some(live)) if !self.can_advance_owned_pr(&live.pr) => {
                        return CiWatchOutcome::Ineligible;
                    }
                    Ok(Some(live)) if !live.pr.head_sha.eq_ignore_ascii_case(head_sha) => {
                        return CiWatchOutcome::Replaced(Box::new(live));
                    }
                    Ok(Some(_)) if self.ports.runtime.is_shutdown() => {
                        return CiWatchOutcome::Cancelled;
                    }
                    Ok(Some(_)) => self.get_ci_checks(head_sha).await,
                }
            } else if let Some(checks) = refreshed_checks.take() {
                Ok(checks)
            } else {
                self.get_ci_checks(head_sha).await
            };
            let (last_poll_error, waiting_for_rerun) = match poll {
                Ok(checks) => {
                    let now = self.ports.runtime.now_utc();
                    let latest_checks = latest_check_runs_by_name(&checks);

                    let mut stale_attempt = false;
                    timeout_checks.clear();
                    for &check in &latest_checks {
                        if check.kind == CiCheckKind::CheckRun {
                            // A refresh can lag a newer attempt already observed in this watch.
                            let name = check.name.trim().to_ascii_lowercase();
                            let attempt = latest_attempts
                                .entry((check.run_id, name.clone()))
                                .or_default();
                            if check.run_attempt < *attempt {
                                stale_attempt = true;
                                continue;
                            }
                            *attempt = check.run_attempt;
                            if !is_check_completed(check) {
                                observed_non_terminal.insert(name);
                            }
                        }
                        if let Some(target) = targets.diagnostic_for(check) {
                            target.observe(check);
                        } else if is_outstanding(check) {
                            timeout_checks.push(EscalationCheck::from(check));
                        }
                    }

                    self.record_completed_checks(corr, head_sha, &checks, seen_completed);

                    summary = self.head_ci(head_sha, &checks);
                    // GitHub may never start CI on a conflicting head. Only
                    // Stage 5c can use this result; a cleared conflict restarts CI checks.
                    if summary.status != CiCheckStatus::Unavailable
                        && needs_pre_review_sync(detail, self.config.merge.mode)
                    {
                        return CiWatchOutcome::SyncRequired;
                    }
                    let waiting_for_rerun = stale_attempt
                        || is_post_rerun_snapshot_stale(
                            &targets.baselines,
                            &checks,
                            &observed_non_terminal,
                        );
                    // Hand scheduling back to the nonblocking author queue.
                    if !waiting_for_rerun
                        && (summary.status == CiCheckStatus::NotRequired
                            || (summary.status == CiCheckStatus::Missing
                                && awaiting_review
                                && !self.ci_expired(watch_start, now)))
                    {
                        return CiWatchOutcome::Completed(summary);
                    }
                    if matches!(
                        summary.status,
                        CiCheckStatus::Passed | CiCheckStatus::Failed
                    ) && !waiting_for_rerun
                    {
                        // A pre-rerun refresh of the same failure isn't a second CI run.
                        if rechecking_before_rerun
                            && seen_completed.len() == previously_seen
                            && summary.status == CiCheckStatus::Failed
                        {
                            return CiWatchOutcome::Completed(summary);
                        }
                        if let Some(interval) = compute_pr_ci_run_interval(
                            &latest_checks,
                            &targets.baselines,
                            watch_start,
                            now,
                        ) {
                            self.emit_ci_run_completed(
                                corr,
                                CiBranchContext::Pr,
                                interval,
                                now,
                                &summary,
                                None,
                            );
                        }
                        return CiWatchOutcome::Completed(summary);
                    }
                    (None, waiting_for_rerun)
                }
                Err(err) => (Some(err.to_string()), false),
            };

            let now = self.ports.runtime.now_utc();
            let elapsed = now
                .signed_duration_since(watch_start)
                .to_std()
                .unwrap_or_default();
            if elapsed >= timeout {
                if !elapsed.is_zero() {
                    self.emit_ci_run_completed(
                        corr,
                        CiBranchContext::Pr,
                        (watch_start, now),
                        now,
                        &summary,
                        Some(true),
                    );
                }
                timeout_checks.extend(
                    targets
                        .diagnostics
                        .into_values()
                        .filter_map(|target| target.outstanding.then_some(target.check)),
                );
                return CiWatchOutcome::TimedOut {
                    elapsed_secs: elapsed.as_secs(),
                    last_poll_error,
                    waiting_for_rerun,
                    status: summary.status,
                    checks: timeout_checks,
                };
            }

            let Some(next) = self
                .wait_for_ci_poll(&detail.pr, timeout.saturating_sub(elapsed), early)
                .await
            else {
                return CiWatchOutcome::Cancelled;
            };
            early = next == Poll::Early;
        }
    }

    async fn fetch_main_ci_baseline_waiting_if_pending(
        &self,
        failed_checks: &[CheckRunInfo],
        logs_by_run_id: &BTreeMap<u64, String>,
        corr: &CorrelationContext,
    ) -> MainBaselineWatchOutcome {
        let wait_start = self.ports.runtime.now_utc();
        let timeout = Duration::from_secs(self.config.polling.ci_timeout_seconds);
        let poll_interval = Duration::from_secs(self.config.polling.ci_poll_interval_seconds);
        // Allow up to 2 poll intervals (capped at ci_timeout_seconds) for post-merge
        // GitHub Actions scheduling lag when `get_check_runs` temporarily returns `Ok([])`.
        let empty_grace_window = poll_interval.saturating_mul(2).min(timeout);
        let timeout_ms = i64::try_from(timeout.as_millis()).unwrap_or(i64::MAX);
        let empty_grace_ms = i64::try_from(empty_grace_window.as_millis()).unwrap_or(i64::MAX);
        let has_non_infra = has_non_infra_ci_failures(failed_checks, logs_by_run_id);
        let mut empty_wait_start: Option<DateTime<Utc>> = None;
        let mut slept = false;

        loop {
            if self.ports.runtime.is_shutdown() {
                return MainBaselineWatchOutcome::Cancelled;
            }

            match self.get_ci_checks(&self.ctx.default_branch).await {
                Ok(main_checks) => {
                    let now = self.ports.runtime.now_utc();
                    let elapsed_ms = now.signed_duration_since(wait_start).num_milliseconds();

                    if filter_external_ci_checks(&main_checks).is_empty() {
                        if !has_non_infra {
                            return MainBaselineWatchOutcome::Ready {
                                checks: main_checks,
                                baseline_error: None,
                            };
                        }
                        let empty_origin = *empty_wait_start.get_or_insert(now);
                        let empty_elapsed_ms =
                            now.signed_duration_since(empty_origin).num_milliseconds();
                        if empty_elapsed_ms >= empty_grace_ms || elapsed_ms >= timeout_ms {
                            if slept {
                                let summary = summarize_check_runs(&main_checks);
                                self.emit_main_baseline_ci_run_completed(
                                    corr, wait_start, now, &summary, true,
                                );
                            }
                            return MainBaselineWatchOutcome::Ready {
                                checks: main_checks,
                                baseline_error: None,
                            };
                        }
                    } else {
                        empty_wait_start = None;
                        let still_pending = has_pending_main_baseline_for_failures(
                            failed_checks,
                            &main_checks,
                            logs_by_run_id,
                        );
                        if !still_pending || elapsed_ms >= timeout_ms {
                            if slept {
                                let summary = summarize_main_baseline_checks(
                                    failed_checks,
                                    logs_by_run_id,
                                    &main_checks,
                                );
                                self.emit_main_baseline_ci_run_completed(
                                    corr,
                                    wait_start,
                                    now,
                                    &summary,
                                    still_pending,
                                );
                            }
                            return MainBaselineWatchOutcome::Ready {
                                checks: main_checks,
                                baseline_error: None,
                            };
                        }
                    }
                }
                Err(err) => {
                    if !has_non_infra {
                        return MainBaselineWatchOutcome::Ready {
                            checks: Vec::new(),
                            baseline_error: None,
                        };
                    }
                    let now = self.ports.runtime.now_utc();
                    let elapsed_ms = now.signed_duration_since(wait_start).num_milliseconds();
                    if elapsed_ms >= timeout_ms {
                        if slept {
                            let summary = summarize_check_runs(&[]);
                            self.emit_main_baseline_ci_run_completed(
                                corr, wait_start, now, &summary, true,
                            );
                        }
                        return MainBaselineWatchOutcome::Ready {
                            checks: Vec::new(),
                            baseline_error: Some(err.to_string()),
                        };
                    }
                }
            }

            if self.ports.runtime.sleep_or_shutdown(poll_interval).await {
                return MainBaselineWatchOutcome::Cancelled;
            }
            slept = true;
        }
    }

    fn emit_main_baseline_ci_run_completed(
        &self,
        corr: &CorrelationContext,
        wait_start: DateTime<Utc>,
        now: DateTime<Utc>,
        summary: &CiChecksSummary,
        timed_out: bool,
    ) {
        if now.signed_duration_since(wait_start).num_milliseconds() > 0 {
            self.emit_ci_run_completed(
                corr,
                CiBranchContext::MainBaseline,
                (wait_start, now),
                now,
                summary,
                Some(timed_out),
            );
        }
    }

    fn emit_ci_run_completed(
        &self,
        corr: &CorrelationContext,
        branch_context: CiBranchContext,
        (ci_start, ci_end): (DateTime<Utc>, DateTime<Utc>),
        now: DateTime<Utc>,
        summary: &CiChecksSummary,
        timed_out: Option<bool>,
    ) {
        let wait_ms =
            u64::try_from(ci_end.signed_duration_since(ci_start).num_milliseconds()).unwrap_or(0);
        let outcome = if timed_out == Some(true) {
            CiRunOutcome::Failed
        } else {
            CiRunOutcome::from(summary)
        };

        let level = if outcome == CiRunOutcome::Passed {
            LogLevel::Info
        } else {
            LogLevel::Warn
        };

        let mut fields = Map::new();
        fields.insert("branch_context".to_string(), json!(branch_context));
        fields.insert(
            event_fields::CI_STARTED_AT.to_string(),
            json!(ci_start.to_rfc3339_opts(SecondsFormat::Millis, true)),
        );
        fields.insert(
            event_fields::CI_COMPLETED_AT.to_string(),
            json!(ci_end.to_rfc3339_opts(SecondsFormat::Millis, true)),
        );
        fields.insert("outcome".to_string(), json!(outcome));
        if let Some(timed_out) = timed_out {
            fields.insert("timed_out".to_string(), json!(timed_out));
        }
        fields.insert(event_fields::WAIT_MS.to_string(), json!(wait_ms));
        fields.insert("check_count".to_string(), json!(summary.total_checks));
        fields.insert(
            "failed_count".to_string(),
            json!(summary.failed_checks.len()),
        );
        self.ports.telemetry.emit(LogRecord::new(
            level,
            events::CI_RUN_COMPLETED,
            corr,
            now,
            fields,
        ));

        let mut labels = BTreeMap::new();
        labels.insert("repo".to_string(), corr.repo.clone());
        labels.insert("agent".to_string(), corr.agent.clone());
        labels.insert(
            "branch_context".to_string(),
            branch_context.as_str().to_string(),
        );
        labels.insert("outcome".to_string(), outcome.as_str().to_string());
        #[allow(clippy::cast_precision_loss)]
        self.ports.metrics.record(MetricRecord::histogram(
            METRIC_CI_WAIT_MS,
            wait_ms as f64,
            labels,
            now,
        ));
    }

    fn emit_ci_check_completed(
        &self,
        corr: &CorrelationContext,
        check: &CheckRunInfo,
        branch_context: CiBranchContext,
    ) {
        let now = self.ports.runtime.now_utc();
        let duration_ms = check_run_duration_ms(check);
        let conclusion = check.conclusion.as_deref().unwrap_or("unknown");
        let level = if matches!(
            conclusion.to_ascii_lowercase().as_str(),
            "success" | "neutral" | "skipped"
        ) {
            LogLevel::Info
        } else {
            LogLevel::Warn
        };

        let mut fields = Map::new();
        fields.insert("workflow_name".to_string(), json!(check.workflow_name));
        let check_name = self.redact(&check.name);
        fields.insert("check_name".to_string(), json!(check_name));
        fields.insert("check_kind".to_string(), json!(check.kind));
        fields.insert("check_run_id".to_string(), json!(check.id));
        fields.insert("branch_context".to_string(), json!(branch_context));
        fields.insert("run_attempt".to_string(), json!(check.run_attempt));
        fields.insert("runner_label".to_string(), json!(check.runner_label));
        fields.insert("conclusion".to_string(), json!(conclusion));
        fields.insert("duration_ms".to_string(), json!(duration_ms));
        self.ports.telemetry.emit(LogRecord::new(
            level,
            events::CI_CHECK_COMPLETED,
            corr,
            now,
            fields,
        ));

        if let Some(ms) = duration_ms {
            let mut labels = BTreeMap::new();
            labels.insert("repo".to_string(), corr.repo.clone());
            labels.insert("agent".to_string(), corr.agent.clone());
            labels.insert("check_name".to_string(), check_name);
            labels.insert(
                "branch_context".to_string(),
                branch_context.as_str().to_string(),
            );
            labels.insert("conclusion".to_string(), conclusion.to_string());
            #[allow(clippy::cast_precision_loss)]
            self.ports.metrics.record(MetricRecord::histogram(
                METRIC_CI_CHECK_DURATION_MS,
                ms as f64,
                labels,
                now,
            ));
        }
    }

    /// Executes full Stage 5 or 6 Human Escalation per ADR 0002:
    /// posts diagnostic summary on both PR and issue, removes `needs-review`, applies `needs-human`
    /// on both PR and issue, unassigns `@me`, assigns resolved human owner on the issue, clears
    /// Backlog `Owner` (`Needs human`), and emits `escalation.triggered`.
    pub(crate) async fn escalate_pr_to_human(
        &self,
        issue_number: u64,
        pr: &AgentPullRequest,
        stage: impl Into<StageId>,
        reason_code: &str,
        detail: &str,
        issue_budget: &IssueCreditBudget,
    ) -> Result<CycleOutcome, AgentError> {
        self.escalate_pr_with_checks(
            issue_number,
            pr,
            stage,
            reason_code,
            detail,
            issue_budget,
            &[],
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn escalate_pr_with_checks(
        &self,
        issue_number: u64,
        pr: &AgentPullRequest,
        stage: impl Into<StageId>,
        reason_code: &str,
        detail: &str,
        issue_budget: &IssueCreditBudget,
        checks: &[EscalationCheck],
    ) -> Result<CycleOutcome, AgentError> {
        let pr_number = pr.number;
        let stage = stage.into();
        let mut corr = self.pr_corr(Some(issue_number), pr_number, None);
        corr.stage = Some(stage.clone());
        corr.head_sha = Some(self.redact(&pr.head_sha));
        let escalation = self.stage_phase(&corr, "escalation");
        let comment = self.redact(&format_escalation_comment(
            reason_code,
            stage,
            detail,
            0,
            issue_budget.spent(),
            issue_budget.limit(),
        ));

        // Post diagnostic summary on BOTH PR and linked issue.
        let pr_diagnostic = self
            .post_diagnostic_comment(DiagnosticTarget::Pr(pr_number), &comment)
            .await?;
        let issue_diagnostic = self
            .post_diagnostic_comment(DiagnosticTarget::Issue(issue_number), &comment)
            .await?;

        // Clear `needs-review` on PR and apply `needs-human` on both PR and issue.
        let _ = self
            .ports
            .github
            .remove_issue_label(&self.ctx.repo, pr_number, LABEL_NEEDS_REVIEW)
            .await;
        self.apply_pr_hold(pr, &corr, HoldKind::Author).await?;

        let human = self.resolve_human_owner(issue_number).await?;

        if !self.is_bot_actor() {
            self.ports
                .github
                .remove_issue_assignees(
                    &self.ctx.repo,
                    issue_number,
                    std::slice::from_ref(&self.ctx.agent_login),
                )
                .await?;
            let _ = self
                .ports
                .github
                .remove_issue_assignees(
                    &self.ctx.repo,
                    pr_number,
                    std::slice::from_ref(&self.ctx.agent_login),
                )
                .await;
        }
        if let Some(assignee) = &human.assignee {
            self.ports
                .github
                .add_issue_assignees(&self.ctx.repo, issue_number, std::slice::from_ref(assignee))
                .await?;
        }

        self.request_human_review(
            &corr,
            pr,
            HumanReviewRequest::Escalation {
                reviewer: human.assignee.as_deref(),
            },
        )
        .await;

        let backlog_mutation =
            BacklogMutation::escalate_needs_human(issue_number, &self.ctx.agent_login);
        drop(escalation);
        let _ = self
            .ports
            .backlog
            .apply_mutation(
                &self.ctx.repo,
                &self.ctx.backlog_target,
                &self.config,
                &backlog_mutation,
                &corr,
            )
            .await?;

        self.emit_escalation_triggered(
            &corr,
            LABEL_NEEDS_HUMAN,
            reason_code,
            human.assignee.as_deref(),
            pr_diagnostic.or(issue_diagnostic),
            checks,
        );

        Ok(CycleOutcome::Escalated {
            issue_number,
            reason_code: reason_code.to_string(),
        })
    }
}

enum CiRerunReason {
    Inherited {
        targets: Vec<CheckRunInfo>,
    },
    Flake {
        label: &'static str,
        root_cause: Option<String>,
    },
}

struct PendingCiRerun {
    head_sha: String,
    checks: Vec<CheckRunInfo>,
    reason: CiRerunReason,
}

fn same_failed_attempt(old: &CheckRunInfo, check: &CheckRunInfo) -> bool {
    old.same_check_as(check)
        && old.run_id == check.run_id
        && old.id == check.id
        && old.run_attempt == check.run_attempt
}

// Attribution is aggregate: even one new failure can change the action for the whole batch.
fn has_new_failure(prior: &[CheckRunInfo], current: &CiChecksSummary) -> bool {
    current
        .failed_checks
        .iter()
        .any(|check| !prior.iter().any(|old| same_failed_attempt(old, check)))
}

fn remaining_failed_checks(prior: &[CheckRunInfo], current: &CiChecksSummary) -> Vec<CheckRunInfo> {
    current
        .failed_checks
        .iter()
        .filter(|check| prior.iter().any(|old| same_failed_attempt(old, check)))
        .cloned()
        .collect()
}

struct PostRerunExpectation {
    head_sha: String,
    targets: RerunTargets,
    refreshed_checks: Option<Vec<CheckRunInfo>>,
}

#[derive(Default)]
struct RerunTargets {
    // Gating uses the original failures even as diagnostics advance across snapshots.
    baselines: Vec<RerunCheckBaseline>,
    diagnostics: BTreeMap<(CiCheckKind, String), RerunDiagnostic>,
}

impl RerunTargets {
    fn track(&mut self, baselines: Vec<RerunCheckBaseline>) {
        for baseline in baselines {
            let key = (
                baseline.check_kind,
                baseline.check_name.trim().to_ascii_lowercase(),
            );
            self.diagnostics
                .insert(key, RerunDiagnostic::from(&baseline));
            self.baselines.push(baseline);
        }
    }

    fn diagnostic_for(&mut self, check: &CheckRunInfo) -> Option<&mut RerunDiagnostic> {
        if self.diagnostics.is_empty() {
            return None;
        }
        self.diagnostics
            .get_mut(&(check.kind, check.name.trim().to_ascii_lowercase()))
    }
}

fn is_outstanding(check: &CheckRunInfo) -> bool {
    !is_check_completed(check) || is_check_failing_conclusion(check.conclusion.as_deref())
}

struct RerunDiagnostic {
    check: EscalationCheck,
    attempt: u32,
    outstanding: bool,
}

impl From<&RerunCheckBaseline> for RerunDiagnostic {
    fn from(baseline: &RerunCheckBaseline) -> Self {
        Self {
            check: EscalationCheck {
                check_kind: baseline.check_kind,
                check_id: baseline.check_run_id,
                workflow_run_id: baseline.workflow_run_id,
            },
            attempt: baseline.run_attempt,
            outstanding: true,
        }
    }
}

impl RerunDiagnostic {
    fn observe(&mut self, check: &CheckRunInfo) {
        if (check.run_attempt, check.id) < (self.attempt, self.check.check_id) {
            return;
        }
        self.attempt = check.run_attempt;
        self.check.check_id = check.id;
        self.check.workflow_run_id = check.run_id.or(self.check.workflow_run_id);
        self.outstanding = is_outstanding(check);
    }
}

enum CiWatchOutcome {
    Replaced(Box<AgentPullRequestDetail>),
    Ineligible,
    SyncRequired,
    Completed(fabrica_core::convergence::CiChecksSummary),
    Cancelled,
    TimedOut {
        elapsed_secs: u64,
        last_poll_error: Option<String>,
        waiting_for_rerun: bool,
        status: CiCheckStatus,
        checks: Vec<EscalationCheck>,
    },
}

enum MainBaselineWatchOutcome {
    Ready {
        checks: Vec<CheckRunInfo>,
        baseline_error: Option<String>,
    },
    Cancelled,
}

fn missing_run_id_checks(checks: &[CheckRunInfo]) -> Vec<String> {
    checks
        .iter()
        .filter(|check| check.run_id.is_none())
        .map(|check| match (check.kind, &check.details_url) {
            (CiCheckKind::CommitStatus, Some(url)) => format!("{} ({url})", check.name),
            _ => check.name.clone(),
        })
        .collect()
}

/// Summarizes the default-branch baseline checks relevant to non-infra failing PR checks,
/// falling back to all `main_checks` when none of the failing PR check names exist on the
/// default branch.
fn summarize_main_baseline_checks(
    failed_checks: &[CheckRunInfo],
    logs_by_run_id: &BTreeMap<u64, String>,
    main_checks: &[CheckRunInfo],
) -> CiChecksSummary {
    let non_infra_failed: Vec<&CheckRunInfo> = failed_checks
        .iter()
        .filter(|fc| {
            let log_opt = fc
                .run_id
                .and_then(|id| logs_by_run_id.get(&id).map(String::as_str));
            classify_ci_failure(fc, &[], log_opt).classification != CiFailureClass::InfraFlake
        })
        .collect();
    let relevant: Vec<CheckRunInfo> = latest_check_runs_by_name(main_checks)
        .into_iter()
        .filter(|mc| non_infra_failed.iter().any(|fc| mc.same_check_as(fc)))
        .cloned()
        .collect();
    if relevant.is_empty() {
        summarize_check_runs(main_checks)
    } else {
        summarize_check_runs(&relevant)
    }
}

/// Computes `(ci_started_at, ci_completed_at)` for a terminal PR CI snapshot from
/// deduplicated latest checks, or `None` if only Commit Statuses finished at or before
/// the watch started. When watching a post-rerun attempt (`post_rerun_baselines`
/// non-empty), timestamps are scoped to the rerun target checks and guarded against unchanged
/// timestamps predating `watch_start`.
fn compute_pr_ci_run_interval(
    latest_checks: &[&CheckRunInfo],
    post_rerun_baselines: &[RerunCheckBaseline],
    watch_start: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let scoped_checks: Vec<&CheckRunInfo> = if post_rerun_baselines.is_empty() {
        latest_checks.to_vec()
    } else {
        let rerun_names: BTreeSet<String> = post_rerun_baselines
            .iter()
            .map(|b| b.check_name.trim().to_ascii_lowercase())
            .collect();
        latest_checks
            .iter()
            .copied()
            .filter(|c| {
                c.kind == CiCheckKind::CheckRun
                    && rerun_names.contains(&c.name.trim().to_ascii_lowercase())
            })
            .collect()
    };

    // A terminal Commit Status is a new object, not the start of its execution.
    let earliest_start = scoped_checks
        .iter()
        .filter(|c| c.kind == CiCheckKind::CheckRun)
        .filter_map(|c| c.started_at)
        .min();
    let latest_completed = scoped_checks.iter().filter_map(|c| c.completed_at).max();

    if post_rerun_baselines.is_empty() {
        if latest_completed.is_some_and(|end| end <= watch_start)
            && scoped_checks
                .iter()
                .all(|c| c.kind == CiCheckKind::CommitStatus)
        {
            return None;
        }
        // Bound ci_end to latest_completed when available and not ahead of now so
        // already-terminal PR checks never inflate wait_ms across prior idle time.
        let ci_end = latest_completed.map_or(now, |lc| lc.min(now));
        let ci_start = earliest_start.unwrap_or(watch_start).min(ci_end);
        Some((ci_start, ci_end))
    } else {
        // Guard post-rerun intervals against unchanged timestamps predating watch_start.
        let ci_end = latest_completed
            .filter(|&lc| lc >= watch_start)
            .map_or(now, |lc| lc.min(now));
        let ci_start = earliest_start
            .filter(|&es| es >= watch_start)
            .unwrap_or(watch_start)
            .min(ci_end);
        Some((ci_start, ci_end))
    }
}
