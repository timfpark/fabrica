mod dismissal;

use self::dismissal::SubstituteApproval;
use crate::review_requests::HumanReviewRequest;
use crate::runner::paired_hold::HoldKind;
use crate::runner::{
    ATTEMPT_MARKER_FORMAT_FAILED_REASON, AgentError, CycleOutcome, IssueAgentRunner,
};
use crate::stage_runtime::StageAttemptOutcome;
use fabrica_core::agent::{
    AgentPortError, AgentPullRequest, LABEL_NEEDS_HUMAN, LABEL_NEEDS_REVIEW, OwnershipVerification,
    StageRunRequest, extract_subsystems_from_issue_body, format_escalation_comment,
    verify_sole_ownership,
};
use fabrica_core::attempt::{AttemptMarker, AttemptType, PrConversationComment};
use fabrica_core::check_run::CheckConclusion;
use fabrica_core::config::{GitHubCheckRunsMode, LogLevel};
use fabrica_core::convergence::{
    AgentPullRequestDetail, DiffLineMap, PeerReviewRoutingDecision, PrReview, PrReviewThread,
    ReviewClaimMarker, ReviewClaimState, ReviewSubmissionOutcome, ReviewTarget,
    ValidatedReviewSuggestion, active_changes_requested_reviews, active_pr_assignment_since,
    build_review_submission_with_suggestions, build_review_targets,
    build_stage4_review_context_entries, evaluate_peer_review_routing,
    evaluate_post_approval_needs_review, find_timed_out_pr_assignees,
    format_review_escalation_comment, format_review_failure_comment, is_current_peer_pr_candidate,
    needs_pre_review_sync, parse_diff_commentable_lines,
};
use fabrica_core::copilot::IssueCreditBudget;
use fabrica_core::output::{
    FindingSeverity, OutputValidationContext, ReviewOutput, ReviewVerdict, ReviewVerificationScope,
    StageOutput,
};
use fabrica_core::prompt::{CommentEntry, PromptContext};
use fabrica_core::stage::Stage;
use fabrica_core::telemetry::{
    CorrelationContext, DiagnosticTarget, EscalationCheck, LogRecord, METRIC_REVIEW_FINDINGS_COUNT,
    MetricRecord, compute_issue_trace_id, event_fields, events,
};
use serde_json::{Map, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::ops::ControlFlow;
use std::path::{Component, Path};
use std::time::Duration;

#[derive(Default)]
struct ReviewProgress {
    submitted: bool,
    has_marker: Option<bool>,
    check: Option<EscalationCheck>,
}

enum ReviewRun {
    Attempt(StageAttemptOutcome),
    Stale(CycleOutcome),
}

#[derive(PartialEq, Eq)]
struct ReviewHistory {
    reviews: Vec<PrReview>,
    threads: Vec<PrReviewThread>,
    targets: Vec<ReviewTarget>,
}

struct LiveReview {
    claim_age: Duration,
    comments: Vec<PrConversationComment>,
    decision: Option<String>,
    head_pusher: Option<String>,
}

fn review_file_slice(root: &Path, relative: &str, start: u32, end: u32) -> Option<String> {
    if start == 0 || end < start {
        return None;
    }
    let mut path = root.to_owned();
    for component in Path::new(relative).components() {
        let Component::Normal(name) = component else {
            return None;
        };
        path.push(name);
        if path.symlink_metadata().ok()?.is_symlink() {
            return None;
        }
    }
    if !path.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut lines = BufReader::new(file).lines();
    let mut slice = Vec::new();
    for number in 1..=end {
        let line = lines.next()?.ok()?;
        if number >= start {
            slice.push(line);
        }
    }
    Some(slice.join("\n"))
}

impl IssueAgentRunner {
    async fn review_history(&self, pr: &AgentPullRequest) -> Result<ReviewHistory, AgentError> {
        let github = &self.ports.github;
        let repo = &self.ctx.repo;
        let author = pr.author.as_deref().unwrap_or_default();
        let policy = self.config.trusted_actor_policy(&self.ctx.agent_login);
        let reviews = github.get_pr_reviews(repo, pr.number).await?;
        let threads = github.get_pr_review_threads(repo, pr.number).await?;
        let active: Vec<_> = active_changes_requested_reviews(author, &reviews)
            .into_iter()
            .filter(|r| !policy.is_self(&r.author) && policy.is_in_trusted_pool(&r.author))
            .collect();
        let targets = if active.is_empty() {
            Vec::new()
        } else {
            if author.trim().is_empty()
                || policy.is_self(author)
                || !policy.trusted_logins().contains(policy.self_login())
            {
                return Err(AgentError::Prompt(
                    "Verification requires an independent peer.".into(),
                ));
            }
            let sources = github.get_pr_review_comments(repo, pr.number).await?;
            build_review_targets(&active, &threads, &sources, &pr.head_sha)
                .map_err(|reason| AgentError::Prompt(reason.into()))?
        };
        Ok(ReviewHistory {
            reviews,
            threads,
            targets,
        })
    }

    pub(crate) fn pr_corr(
        &self,
        issue_number: Option<u64>,
        pr_number: u64,
        stage: Option<Stage>,
    ) -> CorrelationContext {
        CorrelationContext {
            agent: self.ctx.agent_login.clone(),
            repo: self.ctx.repo.clone(),
            run_id: self.ctx.run_id.clone(),
            stage: stage.map(Into::into),
            issue_number,
            issue_trace_id: issue_number.map(|n| compute_issue_trace_id(&self.ctx.repo, n)),
            pr_number: Some(pr_number),
            ..Default::default()
        }
    }

    /// Executes Stage 4 (Peer Code Review) per ADRs 0002 & 0003:
    /// - Detached temporary worktree at exact PR `headRefOid`
    /// - Fresh read-only Copilot CLI `review` session with `--no-custom-instructions` and
    ///   trusted `origin/main` `scoped_guides`
    /// - Recheck queue eligibility, ownership and head before each attempt, renewal, failure and submission, plus CI before submission
    /// - `commit_id`-pinned Reviews API submission with deterministic out-of-diff & HTTP 422 folding
    /// - Immediate holds for unrenderable verification; bounded retries for other review failures
    pub(crate) async fn execute_stage4_peer_review(
        &self,
        pr: AgentPullRequest,
    ) -> Result<CycleOutcome, AgentError> {
        let linked_issue_number = self.resolve_pr_issue_number(&pr, Some(Stage::Review)).await;
        let mut corr = self.pr_corr(linked_issue_number, pr.number, Some(Stage::Review));
        corr.head_sha = Some(pr.head_sha.clone());
        self.emit_stage_transition(&corr, None, Stage::Review);
        let mut progress = ReviewProgress::default();
        let outcome = match self
            .publish_peer_review(&corr, &pr, None, "Peer review in progress.")
            .await
        {
            Ok(check) => {
                progress.check = check;
                self.review_claimed_pr(&pr, &corr, &mut progress).await
            }
            Err(err) => {
                self.handle_peer_check_failure(
                    &pr,
                    &corr,
                    err,
                    &format!("Peer review did not start on `{}`.", pr.head_sha),
                    0.0,
                    &[],
                )
                .await
            }
        };
        if !progress.submitted {
            // Hold the claim through any needs-human escalation so another peer cannot reclaim it.
            let release = self.release_stage4_claim(&pr, &progress).await;
            // Even a failed start may have created the run before the response was lost.
            self.publish_peer_review(
                &corr,
                &pr,
                Some(CheckConclusion::Cancelled),
                "Review aborted before submission.",
            )
            .await?;
            release?;
        }
        outcome
    }

    async fn release_stage4_claim(
        &self,
        pr: &AgentPullRequest,
        progress: &ReviewProgress,
    ) -> Result<(), AgentError> {
        if let Some(has_marker) = progress.has_marker {
            self.release_known_review_claim(pr, has_marker).await;
            Ok(())
        } else {
            self.release_peer_review_claim(pr).await
        }
    }

    async fn review_claim_age(
        &self,
        pr: &AgentPullRequest,
        comments: &[PrConversationComment],
        progress: &mut ReviewProgress,
    ) -> Result<Option<Duration>, AgentError> {
        let timeout = Duration::from_secs(self.config.polling.review_claim_timeout_seconds);
        let timeline = if pr.assignees.is_empty() {
            Vec::new()
        } else {
            self.ports
                .github
                .get_issue_assignment_timeline(&self.ctx.repo, pr.number)
                .await?
        };
        let now = self.ports.runtime.now_utc();
        let claims = self
            .active_review_claims_verified(pr, comments, now, timeout, Some(Stage::Review))
            .await;
        let me = &self.ctx.agent_login;
        progress.has_marker = Some(
            self.is_bot_actor()
                || progress.has_marker == Some(true)
                || claims
                    .iter()
                    .any(|claim| claim.agent.eq_ignore_ascii_case(me)),
        );
        let winner = claims.first();
        if winner.is_some_and(|claim| !claim.agent.eq_ignore_ascii_case(me)) {
            return Ok(None);
        }
        let since = if self.is_bot_actor() {
            if find_timed_out_pr_assignees(&pr.assignees, &timeline, now, timeout).is_none() {
                return Ok(None);
            }
            winner.map(|claim| claim.renewed_at)
        } else {
            if verify_sole_ownership(me, &pr.assignees, &timeline)
                != OwnershipVerification::SoleOwner
            {
                return Ok(None);
            }
            if progress.has_marker == Some(true) {
                winner.map(|claim| claim.renewed_at)
            } else {
                // As in Tier 2, a missing assignment timestamp does not prove expiry.
                Some(active_pr_assignment_since(me, &timeline).unwrap_or(now))
            }
        };
        Ok(since
            .map(|at| now.signed_duration_since(at).to_std().unwrap_or_default())
            .filter(|age| *age < timeout))
    }

    fn review_queue_matches(&self, pr: &AgentPullRequest, detail: &AgentPullRequestDetail) -> bool {
        let live = &detail.pr;
        !needs_pre_review_sync(detail, self.config.merge.mode)
            && is_current_peer_pr_candidate(live, &self.ctx.agent_login, &pr.head_sha)
            && live.number == pr.number
            && live.author == pr.author
            && live.base_ref == pr.base_ref
    }

    async fn remove_needs_review_if_current(
        &self,
        pr: &AgentPullRequest,
    ) -> Result<bool, AgentError> {
        // The claim has been released. Only the reviewed queue may be cleared.
        let github = &self.ports.github;
        let detail = github.get_pr_uncached(&self.ctx.repo, pr.number).await?;
        if !self.review_queue_matches(pr, &detail) {
            return Ok(false);
        }
        github
            .remove_issue_label(&self.ctx.repo, pr.number, LABEL_NEEDS_REVIEW)
            .await?;
        Ok(true)
    }

    async fn check_review_freshness(
        &self,
        pr: &AgentPullRequest,
        check_ci: bool,
        progress: &mut ReviewProgress,
    ) -> Result<ControlFlow<CycleOutcome, LiveReview>, AgentError> {
        let detail = self
            .ports
            .github
            .get_pr_uncached(&self.ctx.repo, pr.number)
            .await?;
        if self.review_queue_matches(pr, &detail)
            && (!check_ci || self.peer_review_checks(&pr.head_sha).await?.is_some())
        {
            let comments = self
                .ports
                .github
                .get_pr_conversation_comments(&self.ctx.repo, pr.number)
                .await?;
            if let Some(claim_age) = self
                .review_claim_age(&detail.pr, &comments, progress)
                .await?
            {
                return Ok(ControlFlow::Continue(LiveReview {
                    claim_age,
                    comments,
                    decision: detail.review_decision,
                    head_pusher: detail.head_pusher,
                }));
            }
        }
        Ok(ControlFlow::Break(CycleOutcome::PeerReviewDiscardedStale {
            pr_number: pr.number,
            reviewed_head_sha: pr.head_sha.clone(),
            live_head_sha: detail.pr.head_sha,
        }))
    }

    async fn post_review_renewal(
        &self,
        pr: &AgentPullRequest,
        corr: &CorrelationContext,
        progress: &mut ReviewProgress,
    ) -> Result<(), AgentError> {
        let marker = ReviewClaimMarker {
            agent: self.ctx.agent_login.clone(),
            sha: pr.head_sha.clone(),
            state: ReviewClaimState::Claimed,
        };
        let body = self
            .format_review_claim_marker_or_log(&marker, corr)
            .map_err(AgentPortError::GitHub)?;
        progress.has_marker = Some(true);
        self.ports
            .github
            .comment_issue(&self.ctx.repo, pr.number, &body)
            .await?;
        Ok(())
    }

    async fn run_claimed_review(
        &self,
        pr: &AgentPullRequest,
        req: &StageRunRequest,
        budget: &mut IssueCreditBudget,
        progress: &mut ReviewProgress,
    ) -> Result<ReviewRun, AgentError> {
        let half = Duration::from_secs(self.config.polling.review_claim_timeout_seconds) / 2;
        // One live check covers both launch and any renewal already due after setup.
        let age = match self.check_review_freshness(pr, true, progress).await? {
            ControlFlow::Break(stale) => return Ok(ReviewRun::Stale(stale)),
            ControlFlow::Continue(live) => live.claim_age,
        };
        let mut delay = half.saturating_sub(age);
        if delay.is_zero() {
            self.post_review_renewal(pr, &req.correlation, progress)
                .await?;
            delay = half;
        }

        let mut attempts = self.stages().attempts(req, budget);
        let mut renewal_timer = std::pin::pin!(tokio::time::sleep(delay));
        loop {
            // Keep the same renewal deadline across attempts and backoff. Join
            // both futures so neither a subprocess nor a claim write is dropped.
            let (done, mut finished) = tokio::sync::oneshot::channel();
            let (attempt, renewal) = tokio::join!(
                async {
                    let result = attempts.attempt().await;
                    let _ = done.send(());
                    result
                },
                async {
                    loop {
                        tokio::select! {
                            biased;
                            _ = &mut finished => break Ok::<_, AgentError>(None),
                            () = &mut renewal_timer => {}
                        }
                        if let ControlFlow::Break(stale) =
                            self.check_review_freshness(pr, false, progress).await?
                        {
                            break Ok(Some(stale));
                        }
                        self.post_review_renewal(pr, &req.correlation, progress)
                            .await?;
                        renewal_timer.set(tokio::time::sleep(half));
                    }
                }
            );
            if let Some(stale) = renewal? {
                return Ok(ReviewRun::Stale(stale));
            }
            attempts = match attempt {
                ControlFlow::Break(outcome) => return Ok(ReviewRun::Attempt(outcome)),
                ControlFlow::Continue(next) => next,
            };
            if let ControlFlow::Break(stale) =
                self.check_review_freshness(pr, true, progress).await?
            {
                return Ok(ReviewRun::Stale(stale));
            }
        }
    }

    async fn review_claimed_pr(
        &self,
        pr: &AgentPullRequest,
        corr: &CorrelationContext,
        progress: &mut ReviewProgress,
    ) -> Result<CycleOutcome, AgentError> {
        let linked_issue_number = corr.issue_number;
        let reviewed_head_sha = pr.head_sha.clone();
        let pr_author = pr.author.clone().unwrap_or_default();
        let setup = self.stage_phase(corr, "setup");

        let mut issue_budget =
            IssueCreditBudget::new(self.config.limits.max_credits_per_issue, 0.0);

        // 1. Check out exact PR `headRefOid` into a clean detached temporary review worktree.
        let review_wt = match self.ports.git.create_detached_review_worktree(
            pr.number,
            &reviewed_head_sha,
            &pr.head_ref,
        ) {
            Ok(wt) => wt,
            Err(err) => {
                return self
                    .handle_stage4_terminal_failure(
                        pr,
                        corr,
                        progress,
                        "worktree_setup_failed",
                        &err.to_string(),
                        None,
                    )
                    .await;
            }
        };

        // 2. Compute PR diff, diff stat, changed files, and unified diff line map.
        let diff_snapshot =
            match self
                .ports
                .git
                .compute_pr_diff(review_wt.path(), &pr.base_ref, &reviewed_head_sha)
            {
                Ok(snap) => snap,
                Err(err) => {
                    let _ = review_wt.cleanup();
                    return self
                        .handle_stage4_terminal_failure(
                            pr,
                            corr,
                            progress,
                            "pr_diff_failed",
                            &err.to_string(),
                            None,
                        )
                        .await;
                }
            };
        let diff_map = parse_diff_commentable_lines(&diff_snapshot.unified_diff);

        // 3. Load linked issue context (best-effort) and trusted `origin/main` guides + `scoped_guides`.
        let (issue_title, issue_body, issue_comments, subsystems) =
            if let Some(issue_num) = linked_issue_number {
                match self
                    .ports
                    .github
                    .get_issue_uncached(&self.ctx.repo, issue_num)
                    .await
                {
                    Ok(issue) => {
                        let comments = self
                            .ports
                            .github
                            .get_issue_comments(&self.ctx.repo, issue_num)
                            .await
                            .unwrap_or_default();
                        let entries = comments.iter().map(CommentEntry::from).collect();
                        let subs = extract_subsystems_from_issue_body(&issue.body);
                        (issue.title, issue.body, entries, subs)
                    }
                    Err(_) => (pr.title.clone(), pr.body.clone(), Vec::new(), Vec::new()),
                }
            } else {
                (pr.title.clone(), pr.body.clone(), Vec::new(), Vec::new())
            };

        let (agents_guide, adr_index, relevant_adrs) =
            self.load_origin_main_guides(&subsystems, &diff_snapshot.changed_files, corr);
        let scoped_guide_sources = self
            .ports
            .git
            .load_scoped_guides(&diff_snapshot.changed_files)
            .ok();
        let history = match self.review_history(pr).await {
            Ok(history) => history,
            Err(err) => {
                let _ = review_wt.cleanup();
                if let AgentError::Prompt(reason) = err {
                    return self
                        .hold_unrenderable_verification(pr, corr, progress, &reason)
                        .await;
                }
                return Err(err);
            }
        };
        let prior_comments = if history.targets.is_empty() {
            self.ports
                .github
                .get_pr_conversation_comments(&self.ctx.repo, pr.number)
                .await
                .map_err(AgentError::from)
        } else {
            match self.check_review_freshness(pr, true, progress).await {
                Ok(ControlFlow::Continue(live)) => {
                    // The claim may have raced another peer's approval after Tier 2 discovery.
                    if evaluate_peer_review_routing(
                        &self.config.trusted_actor_policy(&self.ctx.agent_login),
                        &pr_author,
                        live.head_pusher.as_deref(),
                        &reviewed_head_sha,
                        self.config.review.required_approvals,
                        &history.reviews,
                    )
                    .decision
                        != PeerReviewRoutingDecision::Proceed
                    {
                        let _ = review_wt.cleanup();
                        return Ok(CycleOutcome::PeerReviewDiscardedStale {
                            pr_number: pr.number,
                            reviewed_head_sha,
                            live_head_sha: pr.head_sha.clone(),
                        });
                    }
                    Ok(live.comments)
                }
                Ok(ControlFlow::Break(stale)) => {
                    let _ = review_wt.cleanup();
                    return Ok(stale);
                }
                Err(err) => Err(err),
            }
        };
        let prior_comments = match prior_comments {
            Ok(comments) => comments,
            Err(err) => {
                let _ = review_wt.cleanup();
                return Err(err);
            }
        };
        let (_, comment_policy) = self
            .evaluate_pr_attempt_counts_with_policy(
                pr.number,
                &pr_author,
                &reviewed_head_sha,
                &prior_comments,
                &[],
                corr,
            )
            .await;
        let review_thread_entries = build_stage4_review_context_entries(
            &pr_author,
            &history.threads,
            &history.reviews,
            &prior_comments,
            &comment_policy,
        );

        let prompt_ctx = PromptContext {
            repo: self.ctx.repo.clone(),
            issue_number: linked_issue_number.unwrap_or(pr.number),
            issue_title,
            issue_body,
            issue_comments,
            adr_index,
            relevant_adrs,
            agents_guide,
            pr_number: Some(pr.number),
            pr_title: Some(pr.title.clone()),
            pr_body: Some(pr.body.clone()),
            pr_diff: Some(diff_snapshot.unified_diff.clone()),
            pr_diff_stat: Some(diff_snapshot.diff_stat.clone()),
            changed_files: diff_snapshot.changed_files.clone(),
            base_branch: Some(pr.base_ref.clone()),
            head_branch: Some(pr.head_ref.clone()),
            head_sha: Some(reviewed_head_sha.clone()),
            scoped_guide_sources,
            review_threads: review_thread_entries,
            review_targets: history.targets.clone(),
            ..Default::default()
        };

        let rendered_prompt =
            match self.render_prompt_with_telemetry(Stage::Review, &prompt_ctx, corr) {
                Ok(p) => p,
                Err(err) => {
                    let _ = review_wt.cleanup();
                    if !history.targets.is_empty() {
                        return self
                            .hold_unrenderable_verification(pr, corr, progress, &err.to_string())
                            .await;
                    }
                    return self
                        .handle_stage4_terminal_failure(
                            pr,
                            corr,
                            progress,
                            "prompt_render_failed",
                            &err.to_string(),
                            None,
                        )
                        .await;
                }
            };

        let req = StageRunRequest {
            stage: Stage::Review.into(),
            workdir: review_wt.path().to_path_buf(),
            base_sha: reviewed_head_sha.clone(),
            rendered_prompt,
            correlation: corr.clone(),
            validation_ctx: OutputValidationContext {
                review: (!history.targets.is_empty()).then(|| ReviewVerificationScope {
                    repo: self.ctx.repo.clone(),
                    pr_number: pr.number,
                    head_sha: reviewed_head_sha.clone(),
                    targets: history.targets.clone(),
                    diff: diff_map.clone(),
                }),
                ..Default::default()
            },
            host_profile: self.ctx.host_profile.clone(),
            copilot_home: self.ctx.copilot_home.clone(),
            timeout_override: None,
        };

        drop(setup);
        let stage_attempt = self
            .run_claimed_review(pr, &req, &mut issue_budget, progress)
            .await;
        let post_run = self.stage_phase(corr, "post_run");
        let mut suggestions = BTreeMap::new();
        if let Ok(ReviewRun::Attempt(StageAttemptOutcome::Completed(result))) = &stage_attempt
            && let Some(StageOutput::Review(review)) =
                result.parsed_output.as_ref().map(|p| &p.output)
        {
            suggestions = self.validate_review_suggestions(
                review,
                &diff_map,
                review_wt.path(),
                &reviewed_head_sha,
                corr,
            );
        }
        let _ = review_wt.cleanup();
        let stage_attempt = match stage_attempt? {
            ReviewRun::Attempt(attempt) => attempt,
            ReviewRun::Stale(outcome) => return Ok(outcome),
        };

        let stage_credits = (issue_budget.spent() > 0.0).then_some(issue_budget.spent());

        let review_output: ReviewOutput = match stage_attempt {
            StageAttemptOutcome::Cancelled => return Ok(CycleOutcome::Shutdown),
            StageAttemptOutcome::BudgetExceeded { spent, limit } => {
                return self
                    .handle_stage4_terminal_failure(
                        pr,
                        corr,
                        progress,
                        "budget_exceeded",
                        &format!(
                            "Cumulative issue AI credit budget reached during Stage 4 review ({spent:.2} / {limit:.2})."
                        ),
                        stage_credits,
                    )
                    .await;
            }
            StageAttemptOutcome::Failed {
                reason_code,
                detail,
            } => {
                return self
                    .handle_stage4_terminal_failure(
                        pr,
                        corr,
                        progress,
                        &reason_code,
                        &detail,
                        stage_credits,
                    )
                    .await;
            }
            // The format-only repair pass does not receive the source evidence.
            StageAttemptOutcome::Completed(res) if res.repaired && !history.targets.is_empty() => {
                return self
                    .handle_stage4_terminal_failure(
                        pr,
                        corr,
                        progress,
                        "schema_error",
                        "A repair pass cannot supply prior finding verification.",
                        stage_credits,
                    )
                    .await;
            }
            StageAttemptOutcome::Completed(res) => match res.parsed_output.map(|p| p.output) {
                Some(StageOutput::Review(out)) => out,
                _ => {
                    return self
                        .handle_stage4_terminal_failure(
                            pr,
                            corr,
                            progress,
                            "schema_error",
                            "Review stage did not return a valid ReviewOutput payload.",
                            stage_credits,
                        )
                        .await;
                }
            },
        };

        if let Err(reason) = review_output.validate_verification(req.validation_ctx.review.as_ref())
        {
            return self
                .handle_stage4_terminal_failure(
                    pr,
                    corr,
                    progress,
                    "schema_error",
                    reason,
                    stage_credits,
                )
                .await;
        }

        // 4. Recheck freshness before each commit-pinned submission, including the 422 retry.
        let mut inline_error = None;
        let (review_id, submitted_body, submitted_comments, submitted_head_pusher) = loop {
            let mut request = build_review_submission_with_suggestions(
                &review_output,
                &reviewed_head_sha,
                Some(&diff_map),
                inline_error.is_some(),
                &suggestions,
            );
            request.body = self.redact(&request.body);
            for comment in &mut request.comments {
                comment.body = self.redact(&comment.body);
            }
            let history_changed = if self.config.agents.trusted_logins.is_empty() {
                false
            } else {
                match self.review_history(pr).await {
                    Ok(live) => {
                        (!history.targets.is_empty() || !live.targets.is_empty()) && live != history
                    }
                    Err(AgentError::Prompt(_)) => true,
                    Err(err) => return Err(err),
                }
            };
            let live = match self.check_review_freshness(pr, true, progress).await? {
                ControlFlow::Break(stale) => return Ok(stale),
                ControlFlow::Continue(live) => live,
            };
            if history_changed
                || (!history.targets.is_empty()
                    && build_stage4_review_context_entries(
                        &pr_author,
                        &history.threads,
                        &history.reviews,
                        &live.comments,
                        &comment_policy,
                    ) != prompt_ctx.review_threads)
            {
                return Ok(CycleOutcome::PeerReviewDiscardedStale {
                    pr_number: pr.number,
                    reviewed_head_sha: reviewed_head_sha.clone(),
                    live_head_sha: pr.head_sha.clone(),
                });
            }
            match self
                .ports
                .github
                .submit_pr_review(&self.ctx.repo, pr.number, &request)
                .await?
            {
                ReviewSubmissionOutcome::Submitted { review_id } => {
                    break (review_id, request.body, live.comments, live.head_pusher);
                }
                ReviewSubmissionOutcome::UnprocessableEntity { message } => {
                    if let Some(first) = inline_error {
                        let detail = format!(
                            "GitHub Reviews API rejected both inline ({first}) and folded ({message}) review payloads."
                        );
                        return self
                            .handle_stage4_terminal_failure(
                                pr,
                                corr,
                                progress,
                                "review_submit_422",
                                &detail,
                                stage_credits,
                            )
                            .await;
                    }
                    inline_error = Some(message);
                }
            }
        };

        // 5. Record the submitted review before publishing its Check Run.
        progress.submitted = true;
        let blocking_count = review_output
            .findings
            .iter()
            .filter(|f| f.severity == FindingSeverity::Blocking)
            .count();
        let non_blocking_count = review_output
            .findings
            .iter()
            .filter(|f| f.severity == FindingSeverity::NonBlocking)
            .count();
        let verdict_str = review_output.verdict.as_str();
        let model = self.config.resolved_model(Stage::Review).to_string();
        let conclusion = match review_output.verdict {
            ReviewVerdict::Approve => CheckConclusion::Success,
            ReviewVerdict::RequestChanges => CheckConclusion::Failure,
        };
        let summary = format!(
            "[{verdict_str}](https://github.com/{}/pull/{}#pullrequestreview-{review_id}) by `{model}`: {blocking_count} blocking, {non_blocking_count} non-blocking findings.",
            self.ctx.repo, pr.number
        );

        // Keep exclusive ownership through all targeted writes and the final queue decision.
        let substitution =
            if review_output.verdict == ReviewVerdict::Approve && !history.targets.is_empty() {
                Some(
                    self.reconcile_substitute_approval(
                        pr,
                        corr,
                        progress,
                        SubstituteApproval {
                            id: review_id,
                            body: submitted_body,
                            comments: submitted_comments,
                            history,
                        },
                    )
                    .await,
                )
            } else {
                None
            };
        self.release_stage4_claim(pr, progress).await?;
        // The review is already on GitHub. Finish its bookkeeping before escalating a failed check.
        let publication = self
            .publish_peer_review(corr, pr, Some(conclusion), &summary)
            .await;

        // Keep known approval counts even if queue cleanup fails after submission.
        let required_approvals = self.config.review.required_approvals;
        let (approvals_count, cleanup) = match review_output.verdict {
            ReviewVerdict::RequestChanges => {
                (Some(0), self.remove_needs_review_if_current(pr).await)
            }
            ReviewVerdict::Approve if let Some(result) = substitution => match result {
                Ok((count, removed)) => (Some(count), Ok(removed)),
                Err(err) => (None, Err(err)),
            },
            ReviewVerdict::Approve => match self
                .ports
                .github
                .get_pr_reviews(&self.ctx.repo, pr.number)
                .await
            {
                Ok(reviews) => {
                    let (count, met) = evaluate_post_approval_needs_review(
                        &self.config.trusted_actor_policy(&self.ctx.agent_login),
                        &pr_author,
                        submitted_head_pusher.as_deref(),
                        &reviewed_head_sha,
                        required_approvals,
                        &reviews,
                    );
                    let removal = if met {
                        self.remove_needs_review_if_current(pr).await
                    } else {
                        Ok(false)
                    };
                    (Some(count), removal)
                }
                Err(err) => (None, Err(err.into())),
            },
        };

        // 8. Emit `review.submitted` event and `fabrica.review.findings.count` metric.
        let now = post_run.finish();

        let mut fields = Map::new();
        fields.insert(event_fields::VERDICT.to_string(), json!(verdict_str));
        fields.insert("blocking_count".to_string(), json!(blocking_count));
        fields.insert("non_blocking_count".to_string(), json!(non_blocking_count));
        fields.insert("model".to_string(), json!(model));
        fields.insert("required_approvals".to_string(), json!(required_approvals));
        fields.insert("approvals_count".to_string(), json!(approvals_count));
        self.ports.telemetry.emit(LogRecord::new(
            LogLevel::Info,
            events::REVIEW_SUBMITTED,
            corr,
            now,
            fields,
        ));

        for (severity, count) in [
            ("blocking", blocking_count),
            ("non_blocking", non_blocking_count),
        ] {
            if count > 0 {
                let mut labels = BTreeMap::new();
                labels.insert("repo".to_string(), corr.repo.clone());
                labels.insert("agent".to_string(), corr.agent.clone());
                labels.insert("severity".to_string(), severity.to_string());
                labels.insert("verdict".to_string(), verdict_str.to_string());
                #[allow(clippy::cast_precision_loss)]
                self.ports.metrics.record(MetricRecord::counter(
                    METRIC_REVIEW_FINDINGS_COUNT,
                    count as f64,
                    labels,
                    now,
                ));
            }
        }

        match publication {
            Ok(_) => Ok(CycleOutcome::PeerReviewSubmitted {
                pr_number: pr.number,
                verdict: review_output.verdict,
                needs_review_removed: cleanup?,
            }),
            Err(err) => {
                if let Err(error) = cleanup {
                    self.ports.telemetry.emit(LogRecord::new(
                        LogLevel::Warn,
                        "review.queue_cleanup_failed",
                        corr,
                        now,
                        Map::from_iter([("error".into(), json!(self.redact(&error.to_string())))]),
                    ));
                }
                self.handle_peer_check_failure(
                    pr,
                    corr,
                    err,
                    &format!("Submitted review {review_id} on `{reviewed_head_sha}`."),
                    issue_budget.spent(),
                    progress.check.as_slice(),
                )
                .await
            }
        }
    }

    async fn handle_peer_check_failure(
        &self,
        pr: &AgentPullRequest,
        corr: &CorrelationContext,
        err: AgentError,
        review_status: &str,
        credits_spent: f64,
        checks: &[EscalationCheck],
    ) -> Result<CycleOutcome, AgentError> {
        let detail = match err {
            AgentError::Port(AgentPortError::GitHub(detail))
                if self.config.checks.github_check_runs.mode == GitHubCheckRunsMode::Enforce =>
            {
                detail
            }
            other => return Err(other),
        };
        let reason = "check_run_publish_failed";
        self.apply_pr_hold(pr, corr, HoldKind::Peer).await?;
        let comment = format_escalation_comment(
            reason,
            Stage::Review,
            &format!("{review_status}\n\n{detail}"),
            0,
            credits_spent,
            self.config.limits.max_credits_per_issue,
        );
        self.notify_peer_review_escalation(pr, corr, reason, &comment, checks)
            .await?;
        Ok(CycleOutcome::PeerReviewFailed {
            pr_number: pr.number,
            escalated: true,
            reason_code: reason.into(),
        })
    }

    fn validate_review_suggestions(
        &self,
        review: &ReviewOutput,
        diff: &DiffLineMap,
        worktree: &Path,
        head: &str,
        corr: &CorrelationContext,
    ) -> BTreeMap<usize, ValidatedReviewSuggestion> {
        let mut suggestions = BTreeMap::new();
        for (index, finding) in review.findings.iter().enumerate() {
            let Some(code) = &finding.suggested_code else {
                continue;
            };
            let end = finding.end_line.unwrap_or(finding.line);
            let result = diff.suggestion_path(finding).and_then(|path| {
                let original = review_file_slice(worktree, &path, finding.line, end)
                    .ok_or("file_line_out_of_bounds")?;
                let redactor = self
                    .ports
                    .redactor
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                ValidatedReviewSuggestion::validate(
                    head,
                    finding.line,
                    end,
                    &original,
                    code,
                    &redactor,
                )
            });
            match result {
                Ok(suggestion) => {
                    suggestions.insert(index, suggestion);
                }
                Err(reason) => {
                    let mut fields = Map::new();
                    fields.insert("path".into(), json!(self.redact(&finding.path)));
                    fields.insert("line".into(), json!(finding.line));
                    fields.insert("end_line".into(), json!(end));
                    fields.insert("reason_code".into(), json!(reason));
                    self.ports.telemetry.emit(LogRecord::new(
                        LogLevel::Warn,
                        events::REVIEW_SUGGESTION_REJECTED,
                        corr,
                        self.ports.runtime.now_utc(),
                        fields,
                    ));
                }
            }
        }
        suggestions
    }

    async fn hold_unrenderable_verification(
        &self,
        pr: &AgentPullRequest,
        corr: &CorrelationContext,
        progress: &mut ReviewProgress,
        detail: &str,
    ) -> Result<CycleOutcome, AgentError> {
        if let ControlFlow::Break(stale) = self.check_review_freshness(pr, false, progress).await? {
            return Ok(stale);
        }
        let reason = "review_verification_unrenderable";
        let comment = format!(
            "## Peer review paused (`{reason}`)\n\n\
             No review was run on `{}`. {detail}\n\n\
             Check the complete review history and built-in template. Split the change or \
             adjust the indicated `prompts.budgets` limit on the trusted default branch. \
             After correcting the input or policy, confirm CI on the latest head, restore \
             `{LABEL_NEEDS_REVIEW}` on the Ready PR and have an authorized human clear \
             `{LABEL_NEEDS_HUMAN}` on the PR. If the issue stays paused, verify its hold \
             independently before clearing it.",
            pr.head_sha
        );
        self.pause_peer_review(pr, corr, reason, &comment, progress.check.as_slice())
            .await?;
        Ok(CycleOutcome::PeerReviewFailed {
            pr_number: pr.number,
            escalated: true,
            reason_code: reason.into(),
        })
    }

    async fn handle_stage4_terminal_failure(
        &self,
        pr: &AgentPullRequest,
        corr: &CorrelationContext,
        progress: &mut ReviewProgress,
        reason_code: &str,
        detail: &str,
        credits: Option<f64>,
    ) -> Result<CycleOutcome, AgentError> {
        let comments = match self.check_review_freshness(pr, false, progress).await? {
            ControlFlow::Break(stale) => return Ok(stale),
            ControlFlow::Continue(live) => live.comments,
        };
        let checks = progress.check.as_slice();
        let head_sha = pr.head_sha.as_str();
        let pr_author = pr.author.as_deref().unwrap_or("");
        let unlabels = self
            .ports
            .github
            .get_needs_human_unlabel_events(&self.ctx.repo, pr.number)
            .await
            .unwrap_or_default();
        let counts = self
            .evaluate_pr_attempt_counts_verified(
                pr.number, pr_author, head_sha, &comments, &unlabels, corr,
            )
            .await;
        let next_failures = counts.review_failures.saturating_add(1);
        let limit = self.config.limits.max_review_failures;
        let now = self.ports.runtime.now_utc();

        let marker = AttemptMarker {
            v: 1,
            attempt_type: AttemptType::ReviewFailure,
            count: next_failures,
            head: head_sha.to_string(),
            from: None,
            agent: Some(self.ctx.agent_login.clone()),
            at: Some(now),
            credits,
        };
        let marker_line = match self.format_attempt_marker_or_log(&marker, corr) {
            Ok(line) => line,
            Err(marker_err_detail) => {
                self.apply_pr_hold(pr, corr, HoldKind::Peer).await?;
                let _ = self
                    .ports
                    .github
                    .remove_issue_label(&self.ctx.repo, pr.number, LABEL_NEEDS_REVIEW)
                    .await;

                let esc_detail = if detail.trim().is_empty() {
                    format!("{marker_err_detail}\n\nOriginal Stage 4 failure: `{reason_code}`.")
                } else {
                    format!(
                        "{marker_err_detail}\n\nOriginal Stage 4 failure (`{reason_code}`): {}",
                        detail.trim()
                    )
                };
                let esc_comment = self.redact(&format_escalation_comment(
                    ATTEMPT_MARKER_FORMAT_FAILED_REASON,
                    Stage::Review,
                    &esc_detail,
                    0,
                    credits.unwrap_or(0.0),
                    self.config.limits.max_credits_per_issue,
                ));
                let diagnostic = self
                    .post_diagnostic_comment(DiagnosticTarget::Pr(pr.number), &esc_comment)
                    .await?;

                self.emit_escalation_triggered(
                    corr,
                    LABEL_NEEDS_HUMAN,
                    ATTEMPT_MARKER_FORMAT_FAILED_REASON,
                    None,
                    diagnostic,
                    checks,
                );

                return Ok(CycleOutcome::PeerReviewFailed {
                    pr_number: pr.number,
                    escalated: true,
                    reason_code: ATTEMPT_MARKER_FORMAT_FAILED_REASON.to_string(),
                });
            }
        };
        let failure_comment = self.redact(&format_review_failure_comment(
            reason_code,
            detail,
            &marker_line,
        ));
        self.ports
            .github
            .comment_issue(&self.ctx.repo, pr.number, &failure_comment)
            .await?;

        let exceeded = next_failures >= limit;
        self.emit_retry_checked(corr, "review_failures", next_failures, limit, exceeded);

        if exceeded {
            self.pause_peer_review(
                pr,
                corr,
                "max_review_failures_exceeded",
                &format_review_escalation_comment(next_failures, limit, head_sha, detail),
                checks,
            )
            .await?;
        }

        Ok(CycleOutcome::PeerReviewFailed {
            pr_number: pr.number,
            escalated: exceeded,
            reason_code: reason_code.to_string(),
        })
    }

    async fn pause_peer_review(
        &self,
        pr: &AgentPullRequest,
        corr: &CorrelationContext,
        reason: &str,
        comment: &str,
        checks: &[EscalationCheck],
    ) -> Result<(), AgentError> {
        self.apply_pr_hold(pr, corr, HoldKind::Peer).await?;
        self.ports
            .github
            .remove_issue_label(&self.ctx.repo, pr.number, LABEL_NEEDS_REVIEW)
            .await?;
        self.notify_peer_review_escalation(pr, corr, reason, comment, checks)
            .await
    }

    async fn notify_peer_review_escalation(
        &self,
        pr: &AgentPullRequest,
        corr: &CorrelationContext,
        reason: &str,
        comment: &str,
        checks: &[EscalationCheck],
    ) -> Result<(), AgentError> {
        let diagnostic = self
            .post_diagnostic_comment(DiagnosticTarget::Pr(pr.number), &self.redact(comment))
            .await?;
        if let Some(issue_number) = corr.issue_number {
            self.request_human_review(
                corr,
                pr,
                HumanReviewRequest::PeerEscalation { issue_number },
            )
            .await;
        }
        self.emit_escalation_triggered(corr, LABEL_NEEDS_HUMAN, reason, None, diagnostic, checks);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_slice_requires_in_tree_regular_file_and_complete_range() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("review");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("lib"), "first\r\nsecond\r\nthird").unwrap();
        std::fs::write(dir.path().join("outside"), "outside").unwrap();
        assert_eq!(
            review_file_slice(&root, "lib", 2, 3).unwrap(),
            "second\nthird"
        );
        assert!(review_file_slice(&root, "lib", 3, 4).is_none());
        assert!(review_file_slice(&root, "../outside", 1, 1).is_none());
        assert!(review_file_slice(&root, root.join("lib").to_str().unwrap(), 1, 1).is_none());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("../outside", root.join("link")).unwrap();
            std::os::unix::fs::symlink("..", root.join("parent")).unwrap();
            assert!(review_file_slice(&root, "link", 1, 1).is_none());
            assert!(review_file_slice(&root, "parent/outside", 1, 1).is_none());
        }
    }
}
