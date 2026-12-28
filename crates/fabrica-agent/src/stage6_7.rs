mod recovered;

use crate::draft::DraftChange;
use crate::review_requests::HumanReviewRequest;
use crate::runner::paired_hold::HoldKind;
use crate::runner::{AgentError, CycleOutcome, IssueAgentRunner};
use crate::stage_runtime::StageAttemptOutcome;
use chrono::{DateTime, SecondsFormat, Utc};
use fabrica_core::agent::{
    AgentIssue, AgentPortError, AgentPullRequest, BacklogMutationStatus, LABEL_NEEDS_HUMAN,
    LABEL_NEEDS_REVIEW, LABEL_NEEDS_TRIAGE, StageRunRequest, WorktreeLease,
    extract_subsystems_from_issue_body, has_any_label_ci,
};
use fabrica_core::attempt::PrConversationComment;
use fabrica_core::backlog::{
    BacklogMutation, LiveIssueState, PrerequisiteStateEvaluation, evaluate_live_prerequisite_state,
};
use fabrica_core::completion::{
    HumanMergeGateDecision, LifecycleTimestamps, PrMergeFailureKind, classify_pr_merge_failure,
    compute_lifecycle_durations, evaluate_human_merge_gate, find_authorized_human_merge_approver,
    format_followup_issue_body, format_human_merge_handoff_comment,
    format_stage6_backlog_fallback_note, format_stage7_validation_failure_note,
    human_merge_approval_candidates, is_missing_workflows_permission_error,
    non_negative_duration_ms, prior_handoff, resolve_first_claimed_at_with_trace,
    touches_github_workflows,
};
use fabrica_core::config::{GitHubCheckRunsMode, LogLevel};
use fabrica_core::convergence::{
    AgentPullRequestDetail, CiCheckKind, CiCheckStatus, CiReadMode, PrDiffSnapshot, PrReview,
    PrReviewThread, are_required_approvals_met, build_stage7_followup_review_entries,
    count_distinct_peer_approvals, has_active_changes_requested, is_check_completed,
    is_check_passing_conclusion, is_pr_mergeability_unknown, latest_check_runs_by_name,
    needs_pre_review_sync,
};
use fabrica_core::copilot::IssueCreditBudget;
use fabrica_core::delivery::{DeliveryIssue, DeliveryMerge, DeliveryPr, NativeFields};
use fabrica_core::marker::HoldPurpose;
use fabrica_core::output::{OpenWorkCheck, OutputValidationContext, StageOutput};
use fabrica_core::prompt::{CommentEntry, PromptContext, PromptError};
use fabrica_core::stage::{Stage, StageId};
use fabrica_core::telemetry::{
    CorrelationContext, LogRecord, METRIC_ISSUE_CYCLE_TIME_MS, METRIC_ISSUE_LEAD_TIME_MS,
    METRIC_PR_MERGED_COUNT, MetricRecord, completion_event_id, events,
};
use serde_json::{Map, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub(crate) struct Stage6Context {
    pub issue: AgentIssue,
    pub merge_detail: AgentPullRequestDetail,
    pub feature_worktree: Box<dyn WorktreeLease>,
    pub threads: Vec<PrReviewThread>,
    pub pr_comments: Vec<PrConversationComment>,
    pub issue_comment_entries: Vec<CommentEntry>,
    pub review_rounds: u32,
    pub ci_fix_attempts: u32,
    pub sync_attempts: u32,
    pub merge_race_retries: u32,
    pub max_merge_race_retries: u32,
    pub issue_budget: IssueCreditBudget,
    pub prev_stage: Option<Stage>,
}

pub(crate) struct Stage6RetryState {
    pub issue: AgentIssue,
    pub feature_worktree: Option<Box<dyn WorktreeLease>>,
    pub failure_kind: PrMergeFailureKind,
    pub issue_comment_entries: Vec<CommentEntry>,
    pub issue_budget: IssueCreditBudget,
    pub prev_stage: Option<Stage>,
}

pub(crate) enum Stage6Outcome {
    Completed(CycleOutcome),
    RetryConvergence(Box<Stage6RetryState>),
}

/// Stage 6 evidence for follow-up, not a terminal delivery checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCompletion {
    pub repo: String,
    pub pr: u64,
    pub issue: u64,
    pub issue_trace_id: String,
    pub head_sha: String,
    pub sha: String,
    pub at: DateTime<Utc>,
    pub backlog_updated: bool,
}

impl VerifiedCompletion {
    pub(crate) fn new(
        live: &DeliveryPr,
        merged: &DeliveryMerge,
        issue: u64,
        backlog_updated: bool,
    ) -> Self {
        Self {
            repo: live.repo.clone(),
            pr: live.pr.number,
            issue,
            issue_trace_id: fabrica_core::telemetry::compute_issue_trace_id(&live.repo, issue),
            head_sha: live.pr.head_sha.clone(),
            sha: merged.sha.clone(),
            at: merged.at,
            backlog_updated,
        }
    }
}

pub(crate) struct CompletionContext<'a> {
    pub issue: u64,
    pub first_claimed_at: Option<DateTime<Utc>>,
    pub pr_opened_at: Option<DateTime<Utc>>,
    pub approver: Option<&'a str>,
    pub intent_at: Option<DateTime<Utc>>,
    pub base_sha: &'a str,
}

struct MergeEvidence {
    reviews: Vec<PrReview>,
    checks: BTreeSet<(CiCheckKind, String)>,
    gate: HumanMergeGateDecision,
    approver: Option<String>,
}

enum Stage6a {
    Stop(CycleOutcome),
    Checked(MergeEvidence, Box<(AgentIssue, AgentPullRequestDetail)>),
}

struct FollowupReport {
    proposal_count: Option<usize>,
    filed_numbers: Vec<u64>,
}

impl FollowupReport {
    const SKIPPED: Self = Self {
        proposal_count: None,
        filed_numbers: Vec::new(),
    };

    fn filing_outcome(&self) -> &'static str {
        match self.proposal_count {
            None if !self.filed_numbers.is_empty() => "partial",
            None => "not_attempted",
            Some(0) => "not_needed",
            Some(_) if self.filed_numbers.is_empty() => "failed",
            Some(count) if self.filed_numbers.len() < count => "partial",
            Some(_) => "filed",
        }
    }
}

impl IssueAgentRunner {
    /// Resolves the first non-author human outside the agent pool with write permission whose
    /// latest decisive PR review is `APPROVED` pinned to `head_sha`.
    async fn resolve_authorized_human_merge_approver(
        &self,
        pr_author: &str,
        head_sha: &str,
        reviews: &[PrReview],
    ) -> Result<Option<String>, AgentError> {
        let policy = self.config.trusted_actor_policy(&self.ctx.agent_login);
        let candidates = human_merge_approval_candidates(pr_author, head_sha, reviews, &policy);
        if candidates.is_empty() {
            return Ok(None);
        }

        let mut perm_cache: HashMap<String, bool> = HashMap::new();
        let mut write_authorized: BTreeSet<String> = BTreeSet::new();
        for candidate in &candidates {
            let key = candidate.to_ascii_lowercase();
            let has_write = if let Some(&cached) = perm_cache.get(&key) {
                cached
            } else {
                let allowed = self
                    .ports
                    .github
                    .user_has_write_permission(&self.ctx.repo, candidate)
                    .await?;
                perm_cache.insert(key, allowed);
                allowed
            };
            if has_write {
                write_authorized.insert(candidate.clone());
                break;
            }
        }

        Ok(find_authorized_human_merge_approver(
            pr_author,
            head_sha,
            reviews,
            &write_authorized,
            &policy,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn handoff_for_human_merge(
        &self,
        issue_number: u64,
        pr: &AgentPullRequest,
        head_pusher: Option<&str>,
        base_sha: &str,
        reviews: &[PrReview],
        total_checks: usize,
        first_claimed_at: Option<chrono::DateTime<chrono::Utc>>,
        gate_decision: HumanMergeGateDecision,
        feature_worktree: Box<dyn WorktreeLease>,
        manual_merge_only_reason: Option<&str>,
    ) -> Result<Stage6Outcome, AgentError> {
        let pr_number = pr.number;
        let head_sha = pr.head_sha.as_str();
        let pr_author = pr.author.as_deref().unwrap_or("").trim();
        let mut handoff_corr = self.pr_corr(Some(issue_number), pr_number, None);
        handoff_corr.base_sha = Some(base_sha.to_string());
        handoff_corr.head_sha = Some(head_sha.to_string());
        handoff_corr.stage = Some(StageId::merge());
        let handoff = self.stage_phase(&handoff_corr, "human_handoff");

        let human = self.resolve_human_owner(issue_number).await?;

        let approvals_count =
            count_distinct_peer_approvals(pr_author, head_pusher, head_sha, reviews).len();
        let handoff_comment = self.redact(&format_human_merge_handoff_comment(
            issue_number,
            pr_number,
            head_sha,
            &gate_decision,
            approvals_count,
            self.config.review.required_approvals,
            total_checks,
            human.assignee.as_deref(),
            manual_merge_only_reason,
        ));

        self.ports
            .github
            .comment_issue(&self.ctx.repo, pr_number, &handoff_comment)
            .await?;
        let _ = self
            .ports
            .github
            .comment_issue(&self.ctx.repo, issue_number, &handoff_comment)
            .await;

        // Remove `needs-review` if present and apply `needs-human` on both PR and linked issue.
        let _ = self
            .ports
            .github
            .remove_issue_label(&self.ctx.repo, pr_number, LABEL_NEEDS_REVIEW)
            .await;
        let kind = if manual_merge_only_reason.is_some() {
            HoldKind::ManualMerge
        } else {
            HoldKind::HumanMerge
        };
        self.apply_pr_hold(pr, &handoff_corr, kind).await?;

        // Unassign `@me` (when user actor) and assign the resolved human owner on the linked issue.
        self.unassign_self_from_issue_if_user(issue_number).await;
        if let Some(assignee) = &human.assignee {
            self.ports
                .github
                .add_issue_assignees(&self.ctx.repo, issue_number, std::slice::from_ref(assignee))
                .await?;
        }

        self.request_human_review(
            &handoff_corr,
            pr,
            HumanReviewRequest::Handoff {
                reviewer: human.assignee.as_deref(),
                manual_merge_reviews: manual_merge_only_reason.map(|_| reviews),
            },
        )
        .await;

        // Update Backlog under lock: clear Owner, set Outcome to `Ready for human merge: PR #<pr>`.
        let release_mutation =
            BacklogMutation::handoff_human_merge(issue_number, &self.ctx.agent_login, pr_number);
        // Lock acquisition and verification can sleep inside the backlog port.
        drop(handoff);
        handoff_corr.stage = None;
        let _ = self
            .ports
            .backlog
            .apply_mutation(
                &self.ctx.repo,
                &self.ctx.backlog_target,
                &self.config,
                &release_mutation,
                &handoff_corr,
            )
            .await?;

        let now = self.ports.runtime.now_utc();
        let claim_to_handoff_ms = non_negative_duration_ms(first_claimed_at, Some(now));

        let mut fields = Map::new();
        fields.insert(
            "matched_paths".to_string(),
            json!(gate_decision.matched_paths),
        );
        fields.insert(
            "has_label".to_string(),
            json!(gate_decision.has_require_human_merge_label),
        );
        fields.insert("assigned_to".to_string(), json!(human.assignee));
        fields.insert(
            "claim_to_handoff_ms".to_string(),
            json!(claim_to_handoff_ms),
        );
        if let Some(reason) = manual_merge_only_reason {
            fields.insert("workflow_permission_fallback".to_string(), json!(true));
            fields.insert("manual_merge_reason".to_string(), json!(reason));
        }
        self.ports.telemetry.emit(LogRecord::new(
            LogLevel::Info,
            events::PR_HANDOFF_HUMAN_MERGE,
            &handoff_corr,
            now,
            fields,
        ));

        // Clean up local worktree and local feature branch before returning to Stage 1.
        let _ = feature_worktree.cleanup();

        Ok(Stage6Outcome::Completed(
            CycleOutcome::HandedOffForHumanMerge {
                issue_number,
                pr_number,
                matched_paths: gate_decision.matched_paths,
                has_label: gate_decision.has_require_human_merge_label,
                assigned_to: human.assignee,
            },
        ))
    }

    /// Reuse only the pinned Git paths; every mutable input comes from GitHub again.
    async fn read_stage6a(
        &self,
        expected: &AgentPullRequest,
        issue_number: u64,
        paths: &[String],
        prior: Option<HoldPurpose>,
        previous: Option<&MergeEvidence>,
        queue_missing_reviews: bool,
    ) -> Result<Stage6a, AgentError> {
        let pr_number = expected.number;
        let github = &self.ports.github;
        let repo = &self.ctx.repo;
        let detail = github.get_pr_uncached(repo, pr_number).await?;
        let pr = &detail.pr;
        let awaiting_review = || {
            Stage6a::Stop(CycleOutcome::PrAwaitingReview {
                issue_number,
                pr_number,
                head_sha: pr.head_sha.clone(),
            })
        };
        if !self.can_advance_owned_pr(pr)
            || pr.number != pr_number
            || pr.head_sha.is_empty()
            || !pr.head_sha.eq_ignore_ascii_case(&expected.head_sha)
            || pr.head_ref != expected.head_ref
            || pr.base_ref != expected.base_ref
            || (pr.is_draft && (previous.is_some() || !expected.is_draft))
            || !self.pr_links_issue_verified(pr, issue_number, None).await
        {
            return Ok(awaiting_review());
        }
        let issue = github.get_issue_uncached(repo, issue_number).await?;
        if !Self::can_advance_linked_issue(&issue, issue_number) {
            return Ok(Stage6a::Stop(CycleOutcome::Idle));
        }
        if needs_pre_review_sync(&detail, self.config.merge.mode)
            || (prior.is_some() && is_pr_mergeability_unknown(&detail))
        {
            return Ok(Stage6a::Stop(CycleOutcome::Idle));
        }
        if has_any_label_ci(&pr.labels, &[LABEL_NEEDS_REVIEW]) {
            return Ok(awaiting_review());
        }
        let reviews = github.get_pr_reviews(repo, pr_number).await?;
        let author = &self.ctx.agent_login;
        if !are_required_approvals_met(
            author,
            detail.head_pusher.as_deref(),
            &pr.head_sha,
            self.config.review.required_approvals,
            detail.review_decision.as_deref(),
            &reviews,
        ) {
            // Leave new change requests actionable for Stage 5a, not the peer queue.
            if has_active_changes_requested(author, &reviews) {
                return Ok(Stage6a::Stop(CycleOutcome::Idle));
            }
            if queue_missing_reviews {
                github
                    .add_issue_labels(repo, pr_number, &[LABEL_NEEDS_REVIEW.into()])
                    .await?;
            }
            return Ok(awaiting_review());
        }
        let checks = self.passing_merge_checks(&pr.head_sha).await?;
        // Without a review label Tier 1c resumes the CI watch on the next cycle.
        if checks.is_empty() || previous.is_some_and(|prior| !prior.checks.is_subset(&checks)) {
            return Ok(Stage6a::Stop(CycleOutcome::Idle));
        }
        let mut gate = evaluate_human_merge_gate(
            paths,
            &self.config.merge.require_human_paths,
            &pr.labels,
            &issue.labels,
        );
        gate.requires_human_merge |= prior.is_some();
        let approver = if gate.requires_human_merge {
            self.resolve_authorized_human_merge_approver(author, &pr.head_sha, &reviews)
                .await?
        } else {
            None
        };
        Ok(Stage6a::Checked(
            MergeEvidence {
                reviews,
                checks,
                gate,
                approver,
            },
            Box::new((issue, detail)),
        ))
    }

    /// Recheck the same merge gates without publishing labels or changing Draft state.
    pub(crate) async fn pending_merge_eligible(
        &self,
        pr: &AgentPullRequest,
        issue: u64,
        comments: &[PrConversationComment],
    ) -> Result<bool, AgentError> {
        let prior = prior_handoff(comments, &self.ctx.agent_login, issue, pr.number);
        if pr.is_draft || !self.can_advance_owned_pr(pr) || prior == Some(HoldPurpose::ManualOnly) {
            return Ok(false);
        }
        let tree = self.ports.git.create_detached_review_worktree(
            pr.number,
            &pr.head_sha,
            &pr.head_ref,
        )?;
        let diff =
            self.ports
                .git
                .compute_pr_diff(tree.path(), &self.ctx.default_branch, &pr.head_sha)?;
        tree.cleanup()?;
        let paths = &diff.changed_files;
        if paths.is_empty()
            || paths.iter().any(|path| path.trim().is_empty())
            || touches_github_workflows(paths)
        {
            return Ok(false);
        }
        let Stage6a::Checked(evidence, live) = self
            .read_stage6a(pr, issue, paths, prior, None, false)
            .await?
        else {
            return Ok(false);
        };
        Ok(
            (!evidence.gate.requires_human_merge || evidence.approver.is_some())
                && self
                    .verify_pr_trace_anchor(&live.1.pr, None)
                    .await
                    .is_some_and(|trace| trace.issue == issue),
        )
    }

    pub(crate) async fn passing_merge_checks(
        &self,
        head: &str,
    ) -> Result<BTreeSet<(CiCheckKind, String)>, AgentPortError> {
        let runs = self.read_ci_checks(head, CiReadMode::Uncached).await?;
        let mut checks = BTreeSet::new();
        if self.head_ci(head, &runs).status != CiCheckStatus::Passed {
            return Ok(checks);
        }
        for check in latest_check_runs_by_name(&runs) {
            if check.name.trim().is_empty()
                || !is_check_completed(check)
                || !is_check_passing_conclusion(check.conclusion.as_deref())
            {
                return Ok(BTreeSet::new());
            }
            checks.insert((check.kind, check.name.trim().to_ascii_lowercase()));
        }
        Ok(checks)
    }

    /// Executes Stage 6 and, after a confirmed merge, Stage 7.
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn execute_stage6_and_stage7(
        &self,
        mut s6: Stage6Context,
    ) -> Result<Stage6Outcome, AgentError> {
        let pr_number = s6.merge_detail.pr.number;
        let head_sha = s6.merge_detail.pr.head_sha.clone();
        let base_sha = s6.feature_worktree.base_sha().to_string();
        let mut merge_corr = self.pr_corr(Some(s6.issue.number), pr_number, None);
        merge_corr.base_sha = Some(base_sha.clone());
        merge_corr.head_sha = Some(head_sha.clone());
        merge_corr.stage = Some(StageId::merge());
        let eligibility = self.stage_phase(&merge_corr, "eligibility");
        let diff_snapshot = self.ports.git.compute_pr_diff(
            s6.feature_worktree.path(),
            &self.ctx.default_branch,
            &head_sha,
        )?;
        let paths = &diff_snapshot.changed_files;
        if paths.is_empty() || paths.iter().any(|path| path.trim().is_empty()) {
            let _ = s6.feature_worktree.cleanup();
            return Err(AgentPortError::Git("Missing PR changed-path evidence".into()).into());
        }
        let prior = prior_handoff(
            &s6.pr_comments,
            &self.ctx.agent_login,
            s6.issue.number,
            pr_number,
        );
        let workflows = touches_github_workflows(paths) || prior == Some(HoldPurpose::ManualOnly);
        let mut evidence = match self
            .read_stage6a(
                &s6.merge_detail.pr,
                s6.issue.number,
                paths,
                prior,
                None,
                true,
            )
            .await?
        {
            Stage6a::Stop(outcome) => {
                let _ = s6.feature_worktree.cleanup();
                return Ok(Stage6Outcome::Completed(outcome));
            }
            Stage6a::Checked(evidence, live) => {
                (s6.issue, s6.merge_detail) = *live;
                evidence
            }
        };
        let issue_timeline = self
            .ports
            .github
            .get_issue_assignment_timeline(&self.ctx.repo, s6.issue.number)
            .await
            .unwrap_or_default();
        let verified_trace = self.verify_pr_trace_anchor(&s6.merge_detail.pr, None).await;
        let first_claimed_at = resolve_first_claimed_at_with_trace(
            &issue_timeline,
            verified_trace.as_ref(),
            s6.merge_detail.created_at,
        );

        self.change_draft_state(
            &mut s6.merge_detail.pr,
            DraftChange::Stage6Entry,
            &merge_corr,
        )
        .await?;
        let live_pr = &s6.merge_detail.pr;
        if live_pr.is_draft {
            let _ = s6.feature_worktree.cleanup();
            drop(eligibility);
            return self
                .escalate_pr_to_human(
                    s6.issue.number,
                    live_pr,
                    StageId::merge(),
                    "pr_still_draft",
                    &format!(
                        "PR #{pr_number} is still a Draft PR and could not be marked Ready for review before Stage 6 handoff or merge."
                    ),
                    &s6.issue_budget,
                )
                .await
                .map(Stage6Outcome::Completed);
        }
        let publish_gate = async |evidence: &MergeEvidence, manual_merge| match self
            .publish_human_gate(
                &merge_corr,
                &evidence.gate,
                evidence.approver.as_deref(),
                manual_merge,
            )
            .await
        {
            Ok(_) => Ok(None),
            Err(AgentError::Port(AgentPortError::GitHub(detail)))
                if self.config.checks.github_check_runs.mode == GitHubCheckRunsMode::Enforce =>
            {
                Ok(Some(detail))
            }
            Err(err) => Err(err),
        };
        loop {
            if let Some(detail) =
                publish_gate(&evidence, workflows && evidence.approver.is_some()).await?
            {
                let _ = s6.feature_worktree.cleanup();
                drop(eligibility);
                return self
                    .escalate_pr_to_human(
                        s6.issue.number,
                        &s6.merge_detail.pr,
                        StageId::merge(),
                        "check_run_publish_failed",
                        &format!(
                            "Stopped before merging PR #{pr_number} at `{head_sha}`.\n\n{detail}"
                        ),
                        &s6.issue_budget,
                    )
                    .await
                    .map(Stage6Outcome::Completed);
            }
            if workflows || (evidence.gate.requires_human_merge && evidence.approver.is_none()) {
                drop(eligibility);
                return self
                    .handoff_for_human_merge(
                        s6.issue.number,
                        &s6.merge_detail.pr,
                        s6.merge_detail.head_pusher.as_deref(),
                        &base_sha,
                        &evidence.reviews,
                        evidence.checks.len(),
                        first_claimed_at,
                        evidence.gate,
                        s6.feature_worktree,
                        workflows.then_some(
                            "PR modifies `.github/workflows/**`, which requires manual merge \
                             because GitHub App tokens without `workflows: write` cannot merge \
                             workflow file changes.",
                        ),
                    )
                    .await;
            }
            let refreshed = match self
                .read_stage6a(
                    &s6.merge_detail.pr,
                    s6.issue.number,
                    paths,
                    prior,
                    Some(&evidence),
                    true,
                )
                .await?
            {
                Stage6a::Stop(outcome) => {
                    let _ = s6.feature_worktree.cleanup();
                    return Ok(Stage6Outcome::Completed(outcome));
                }
                Stage6a::Checked(snapshot, live) => {
                    (s6.issue, s6.merge_detail) = *live;
                    snapshot
                }
            };
            let unchanged =
                refreshed.gate == evidence.gate && refreshed.approver == evidence.approver;
            evidence = refreshed;
            if unchanged {
                break;
            }
            if evidence.approver.is_some() || !evidence.gate.requires_human_merge {
                let _ = s6.feature_worktree.cleanup();
                return Ok(Stage6Outcome::Completed(CycleOutcome::Idle));
            }
            // A new gate or revoked permission needs an updated check and handoff.
        }
        drop(eligibility);
        let live_issue = s6.issue;
        let live_pr = &s6.merge_detail.pr;

        // ---------- Stage 6b: Merge PR, Confirm Issue Closed, Update Backlog ----------
        if let Err(err) = self.guard_delivery_dispatch(live_pr).await {
            let _ = s6.feature_worktree.cleanup();
            return Err(err);
        }
        let merge = self.stage_phase(&merge_corr, "merge");
        let merge_result = self
            .ports
            .github
            .merge_pull_request(
                &self.ctx.repo,
                pr_number,
                self.config.merge.strategy,
                &head_sha,
            )
            .await;
        merge.finish();
        // A lost PUT response is not permission to resubmit. Use the same single
        // uncached GitHub read as a successful submission, never the response Date.
        let snapshot = match &merge_result {
            Ok(_) | Err(AgentPortError::AmbiguousMerge(_)) => Some(
                self.ports
                    .github
                    .delivery_pr(&self.ctx.repo, pr_number, NativeFields::None)
                    .await,
            ),
            Err(_) => None,
        };
        let confirmed = if let Some(Ok(live)) = &snapshot
            && self.own_delivery(live, pr_number)
            && live_pr
                .node_id
                .as_ref()
                .is_none_or(|id| live.pr.node_id.as_ref() == Some(id))
            && live.pr.head_ref == live_pr.head_ref
            && live.pr.state.eq_ignore_ascii_case("merged")
            && let Some(merged) = live.merge_for(&self.ctx.default_branch, &head_sha)
            && fabrica_core::attempt::is_valid_sha40(&merged.sha)
        {
            Some((live, merged))
        } else {
            None
        };
        let merge_commit_sha = match (merge_result, confirmed) {
            (Ok(res), _) => res.merge_commit_sha,
            (Err(AgentPortError::AmbiguousMerge(_)), Some((_, merged))) => merged.sha.clone(),
            (Err(AgentPortError::GitHub(detail)), _)
                if is_missing_workflows_permission_error(&detail) =>
            {
                let mut reason = String::from(
                    "GitHub rejected automated merge due to missing `workflows` \
                     permission on the agent token; manual merge is required.",
                );
                if evidence.approver.is_some()
                    && let Some(detail) = publish_gate(&evidence, true).await?
                {
                    reason
                        .push_str("\n- **Check Run update failed** (`check_run_publish_failed`): ");
                    reason.push_str(&detail);
                }
                return self
                    .handoff_for_human_merge(
                        live_issue.number,
                        live_pr,
                        s6.merge_detail.head_pusher.as_deref(),
                        &base_sha,
                        &evidence.reviews,
                        evidence.checks.len(),
                        first_claimed_at,
                        evidence.gate,
                        s6.feature_worktree,
                        Some(&reason),
                    )
                    .await;
            }
            (Err(err), _) => {
                let failure_kind = match &err {
                    AgentPortError::GitHub(detail) => classify_pr_merge_failure(detail),
                    _ => PrMergeFailureKind::Permanent,
                };
                if failure_kind != PrMergeFailureKind::Permanent {
                    let exceeded = s6.merge_race_retries >= s6.max_merge_race_retries;
                    let mut retry_corr = self.pr_corr(
                        Some(live_issue.number),
                        pr_number,
                        Some(Stage::ConflictResolution),
                    );
                    retry_corr.head_sha = Some(head_sha.clone());
                    self.emit_retry_checked(
                        &retry_corr,
                        "stage6_merge_race",
                        s6.merge_race_retries,
                        s6.max_merge_race_retries,
                        exceeded,
                    );
                    if !exceeded {
                        let feature_worktree = match failure_kind {
                            PrMergeFailureKind::BaseConflictOrOutOfDate => {
                                Some(s6.feature_worktree)
                            }
                            PrMergeFailureKind::HeadBranchModified => {
                                let _ = s6.feature_worktree.cleanup();
                                None
                            }
                            PrMergeFailureKind::Permanent => unreachable!(),
                        };
                        return Ok(Stage6Outcome::RetryConvergence(Box::new(
                            Stage6RetryState {
                                issue: live_issue,
                                feature_worktree,
                                failure_kind,
                                issue_comment_entries: s6.issue_comment_entries,
                                issue_budget: s6.issue_budget,
                                prev_stage: s6.prev_stage,
                            },
                        )));
                    }
                }
                let _ = s6.feature_worktree.cleanup();
                let detail = match snapshot {
                    Some(Err(read_err)) => format!(
                        "Could not confirm the merge of PR #{pr_number} at `{head_sha}`: {err}. GitHub verification failed: {read_err}"
                    ),
                    Some(Ok(_)) => format!(
                        "GitHub did not confirm the merge of PR #{pr_number} at `{head_sha}` after: {err}"
                    ),
                    None => format!("Failed to merge PR #{pr_number}: {err}"),
                };
                return self
                    .escalate_pr_to_human(
                        live_issue.number,
                        live_pr,
                        StageId::merge(),
                        "pr_merge_failed",
                        &detail,
                        &s6.issue_budget,
                    )
                    .await
                    .map(Stage6Outcome::Completed);
            }
        };

        let completion = if let Some((live, merged)) = confirmed
            && merged.sha == merge_commit_sha
        {
            self.complete_merge(
                live,
                merged,
                CompletionContext {
                    issue: live_issue.number,
                    first_claimed_at,
                    pr_opened_at: s6.merge_detail.created_at,
                    approver: evidence.approver.as_deref(),
                    intent_at: None,
                    base_sha: &base_sha,
                },
            )
            .await
        } else {
            self.hold_completion(live_pr, live_issue.number, "merge_unverified")
                .await
        };
        let mut s7_corr = merge_corr;
        s7_corr.stage = Some(Stage::Followup.into());
        s7_corr.merge_commit_sha = Some(merge_commit_sha);
        let cleanup = self.stage_phase(&s7_corr, "cleanup");
        let _ = s6.feature_worktree.cleanup();
        drop(cleanup);
        let Some(verified) = completion? else {
            return Ok(Stage6Outcome::Completed(CycleOutcome::Escalated {
                issue_number: live_issue.number,
                reason_code: "completion_unverified".into(),
            }));
        };

        // ---------- Stage 7: Follow-up Discovery and Cleanup (ADRs 0002 & 0003) ----------
        self.emit_stage_transition(&s7_corr, s6.prev_stage, Stage::Followup);

        let followup = self
            .execute_stage7_followup(
                &live_issue,
                &verified,
                &s6.merge_detail.pr.title,
                diff_snapshot,
                &s6.issue_comment_entries,
                &evidence.reviews,
                &s6.threads,
                &s6.pr_comments,
                &mut s6.issue_budget,
                &s7_corr,
                false,
            )
            .await;

        let timestamps = LifecycleTimestamps {
            issue_created_at: live_issue.created_at,
            first_claimed_at,
            pr_opened_at: s6.merge_detail.created_at,
            ..Default::default()
        };
        let fields = Map::from_iter([
            ("review_rounds".into(), json!(s6.review_rounds)),
            ("ci_fix_attempts".into(), json!(s6.ci_fix_attempts)),
            ("sync_attempts".into(), json!(s6.sync_attempts)),
            ("total_ai_credits".into(), json!(s6.issue_budget.spent())),
        ]);
        self.emit_completion(&s7_corr, &verified, timestamps, &followup, fields)
            .await;
        Ok(Stage6Outcome::Completed(
            CycleOutcome::PrMergedAndCompleted {
                issue_number: verified.issue,
                pr_number: verified.pr,
                merge_commit_sha: verified.sha,
                backlog_updated: verified.backlog_updated,
                followup_issues_filed: followup.filed_numbers.len(),
            },
        ))
    }

    async fn hold_completion(
        &self,
        pr: &AgentPullRequest,
        issue: u64,
        reason: &str,
    ) -> Result<Option<VerifiedCompletion>, AgentError> {
        if !has_any_label_ci(&pr.labels, &[LABEL_NEEDS_HUMAN]) {
            let detail = format!(
                "Stage 6 stopped after submission (`{reason}`). Verify the merge, closing reference and issue disposition before resuming. Do not resubmit the merge."
            );
            if self.unique_link(pr, issue) {
                self.escalate_pr_to_human(
                    issue,
                    pr,
                    StageId::merge(),
                    reason,
                    &detail,
                    &IssueCreditBudget::new(self.config.limits.max_credits_per_issue, 0.0),
                )
                .await?;
            } else {
                self.ports
                    .github
                    .comment_issue(&self.ctx.repo, pr.number, &detail)
                    .await?;
                self.apply_pr_hold(pr, &self.pr_corr(None, pr.number, None), HoldKind::Author)
                    .await?;
            }
        }
        Ok(None)
    }

    async fn cleanup_merged_branch(
        &self,
        pr: &AgentPullRequest,
        issue: u64,
    ) -> Result<bool, AgentError> {
        if !self.config.merge.delete_branch
            || pr.head_ref == self.ctx.default_branch
            || fabrica_core::worktree::parse_issue_number_from_branch(&pr.head_ref) != Some(issue)
        {
            return Ok(false);
        }
        let git = &self.ports.git;
        let Some(tip) = git.remote_branch_sha(&pr.head_ref)? else {
            return Ok(true);
        };
        if tip != pr.head_sha
            || self
                .ports
                .github
                .list_open_prs(&self.ctx.repo)
                .await?
                .iter()
                .any(|other| {
                    other.number != pr.number && !other.is_fork && other.head_ref == pr.head_ref
                })
        {
            return Ok(false);
        }
        match git.delete_remote_branch(&pr.head_ref, &pr.head_sha) {
            Ok(()) => Ok(true),
            Err(err) => match git.remote_branch_sha(&pr.head_ref)? {
                None => Ok(true),
                Some(tip) if tip != pr.head_sha => Ok(false),
                Some(_) => Err(err.into()),
            },
        }
    }

    pub(crate) async fn complete_merge(
        &self,
        live: &DeliveryPr,
        merged: &DeliveryMerge,
        ctx: CompletionContext<'_>,
    ) -> Result<Option<VerifiedCompletion>, AgentError> {
        let pr = &live.pr;
        let pr_number = pr.number;
        let issue = ctx.issue;
        if !self.unique_link(pr, issue) {
            return self
                .hold_completion(pr, issue, "completion_link_unverified")
                .await;
        }
        let merged_at = merged.at;
        let mut merge_corr = self.pr_corr(Some(issue), pr_number, None);
        merge_corr.head_sha = Some(pr.head_sha.clone());
        merge_corr.base_sha = Some(ctx.base_sha.into());
        merge_corr.merge_commit_sha = Some(merged.sha.clone());
        let claim_to_merge_ms = non_negative_duration_ms(ctx.first_claimed_at, Some(merged_at));
        let pr_open_to_merge_ms = non_negative_duration_ms(ctx.pr_opened_at, Some(merged_at));
        let branch_deleted = match self.cleanup_merged_branch(pr, issue).await {
            Ok(deleted) => deleted,
            // Pending recovery can retry before publishing the replay-stable merge event.
            Err(err) if ctx.intent_at.is_some() => return Err(err),
            Err(err) => {
                self.ports.telemetry.emit(LogRecord::new(
                    LogLevel::Warn,
                    events::PR_BRANCH_CLEANUP_FAILED,
                    &merge_corr,
                    self.ports.runtime.now_utc(),
                    Map::from_iter([("error".into(), json!(self.redact(&err.to_string())))]),
                ));
                false
            }
        };

        let mut merged_fields = Map::new();
        merged_fields.insert("strategy".to_string(), json!(self.config.merge.strategy));
        merged_fields.insert("branch_deleted".to_string(), json!(branch_deleted));
        merged_fields.insert("claim_to_merge_ms".to_string(), json!(claim_to_merge_ms));
        merged_fields.insert(
            "pr_open_to_merge_ms".to_string(),
            json!(pr_open_to_merge_ms),
        );
        if let Some(approver) = ctx.approver {
            merged_fields.insert("human_merge_approver".to_string(), json!(approver));
        }
        let mut event = LogRecord::new(
            LogLevel::Info,
            events::PR_MERGED,
            &merge_corr,
            merged_at,
            merged_fields,
        );
        let event_id = |name| completion_event_id(&self.ctx.repo, pr_number, &merged.sha, name);
        event.event_id = event_id(events::PR_MERGED);
        self.ports.telemetry.emit(event);

        let mut merge_metric_labels = BTreeMap::new();
        merge_metric_labels.insert("repo".to_string(), self.ctx.repo.clone());
        merge_metric_labels.insert("agent".to_string(), self.ctx.agent_login.clone());
        merge_metric_labels.insert(
            "strategy".to_string(),
            match self.config.merge.strategy {
                fabrica_core::config::MergeStrategy::Squash => "squash",
                fabrica_core::config::MergeStrategy::Merge => "merge",
                fabrica_core::config::MergeStrategy::Rebase => "rebase",
            }
            .to_string(),
        );
        let mut count =
            MetricRecord::counter(METRIC_PR_MERGED_COUNT, 1.0, merge_metric_labels, merged_at);
        count.event_id = event_id(METRIC_PR_MERGED_COUNT);
        self.ports.metrics.record(count);

        let mut s7_corr = merge_corr.clone();
        s7_corr.stage = Some(Stage::Followup.into());
        let backlog_phase = self.stage_phase(&s7_corr, "backlog_update");

        let repo = &self.ctx.repo;
        match self
            .confirm_delivery_issue(live, issue, merged_at, ctx.intent_at)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                return self
                    .hold_completion(pr, issue, "issue_disposition_conflict")
                    .await;
            }
            Err(err) if ctx.intent_at.is_some() => return Err(err.into()),
            Err(_) => {
                return self
                    .hold_completion(pr, issue, "issue_disposition_unverified")
                    .await;
            }
        }

        // Acquire `refs/fabrica/locks/backlog`, remove completed row, unblock dependent prerequisites,
        // verify persistence (with ADR 0004's 10s final retry + diagnostic fallback), release lock.
        let complete_mutation = BacklogMutation::complete(issue);
        drop(backlog_phase);
        let mutation_result = self
            .ports
            .backlog
            .apply_mutation(
                &self.ctx.repo,
                &self.ctx.backlog_target,
                &self.config,
                &complete_mutation,
                &merge_corr,
            )
            .await;
        let backlog_updated = match mutation_result {
            Ok(BacklogMutationStatus::Updated { .. }) => true,
            Ok(
                BacklogMutationStatus::AcquireExhaustedNotedOnIssue
                | BacklogMutationStatus::VerificationFailedNotedOnIssue { .. },
            ) => {
                // BacklogCoordinator already posted the diagnostic note on the closed issue.
                false
            }
            Ok(other) => {
                let note = self.redact(&format_stage6_backlog_fallback_note(
                    pr_number,
                    &format!("backlog mutation status: {other:?}"),
                ));
                let _ = self.ports.github.comment_issue(repo, issue, &note).await;
                false
            }
            Err(err) => {
                let note = self.redact(&format_stage6_backlog_fallback_note(
                    pr_number,
                    &err.to_string(),
                ));
                let _ = self.ports.github.comment_issue(repo, issue, &note).await;
                false
            }
        };

        Ok(Some(VerifiedCompletion::new(
            live,
            merged,
            issue,
            backlog_updated,
        )))
    }

    async fn confirm_delivery_issue(
        &self,
        live: &DeliveryPr,
        issue: u64,
        merged_at: DateTime<Utc>,
        intent_at: Option<DateTime<Utc>>,
    ) -> Result<bool, AgentPortError> {
        let gh = &self.ports.github;
        let repo = &self.ctx.repo;
        let linked = gh.get_issue_uncached(repo, issue).await?;
        if linked.number != issue
            || linked.is_pull_request
            || (!linked.is_open() && !linked.is_closed_completed())
        {
            return Ok(false);
        }
        if linked.is_open() {
            // Branch cleanup and ancestry checks can take time. Recheck linkage immediately
            // before reading the reopen timeline and deciding whether to close explicitly.
            let fresh = gh
                .delivery_pr(repo, live.pr.number, NativeFields::None)
                .await?;
            if !self.own_delivery(&fresh, live.pr.number)
                || fresh.pr.node_id != live.pr.node_id
                || fresh.pr.head_sha != live.pr.head_sha
                || fresh.merged != live.merged
                || !fresh.pr.state.eq_ignore_ascii_case("merged")
                || !self.unique_link(&fresh.pr, issue)
                || (intent_at.is_some()
                    && self
                        .verify_pr_trace_anchor(&fresh.pr, None)
                        .await
                        .is_none_or(|trace| trace.issue != issue))
                || linked.has_any_label(&[LABEL_NEEDS_HUMAN])
                || has_any_label_ci(&fresh.pr.labels, &[LABEL_NEEDS_HUMAN])
            {
                return Ok(false);
            }
        }
        let reopened = |state: &DeliveryIssue| {
            state
                .last_reopen
                .as_ref()
                .is_some_and(|e| e.at >= intent_at.unwrap_or(merged_at))
        };
        let mut disposition = gh.delivery_issue(repo, issue).await?;
        if disposition.state == LiveIssueState::Open && linked.is_open() && !reopened(&disposition)
        {
            let close = gh.close_issue(repo, issue).await;
            disposition = gh.delivery_issue(repo, issue).await?;
            if disposition.state == LiveIssueState::Open {
                close?;
            }
        }
        if reopened(&disposition)
            || evaluate_live_prerequisite_state(&disposition.state)
                != PrerequisiteStateEvaluation::Satisfied
        {
            return Ok(false);
        }
        if linked.has_any_label(&[LABEL_NEEDS_HUMAN]) && intent_at.is_none() {
            let _ = gh.remove_issue_label(repo, issue, LABEL_NEEDS_HUMAN).await;
        }
        Ok(true)
    }

    async fn emit_completion(
        &self,
        s7_corr: &CorrelationContext,
        verified: &VerifiedCompletion,
        mut timestamps: LifecycleTimestamps,
        followup: &FollowupReport,
        mut completed_fields: Map<String, serde_json::Value>,
    ) {
        let completion = self.stage_phase(s7_corr, "completion");
        timestamps.triaged_at = self
            .ports
            .github
            .get_issue_triage_timestamp(&verified.repo, verified.issue)
            .await
            .ok()
            .flatten();
        let completed_at = completion.finish();
        timestamps.merged_at = Some(verified.at);
        timestamps.completed_at = Some(completed_at);
        let durations = compute_lifecycle_durations(&timestamps);
        let stage7_outcome = if followup.proposal_count.is_some() {
            "completed"
        } else {
            "completed_followup_skipped"
        };
        completed_fields.insert("outcome".to_string(), json!(stage7_outcome));
        completed_fields.insert("lead_time_ms".to_string(), json!(durations.lead_time_ms));
        completed_fields.insert(
            "triage_to_merge_ms".to_string(),
            json!(durations.triage_to_merge_ms),
        );
        completed_fields.insert("cycle_time_ms".to_string(), json!(durations.cycle_time_ms));
        completed_fields.insert("end_to_end_ms".to_string(), json!(durations.end_to_end_ms));
        completed_fields.insert(
            "followup_proposals".to_string(),
            json!(followup.proposal_count),
        );
        completed_fields.insert(
            "followup_filing_outcome".to_string(),
            json!(followup.filing_outcome()),
        );
        completed_fields.insert(
            "followup_issues_filed".to_string(),
            json!(followup.filed_numbers.len()),
        );
        completed_fields.insert(
            "followup_issue_numbers".to_string(),
            json!(followup.filed_numbers),
        );
        completed_fields.insert(
            "issue_created_at".to_string(),
            json!(
                timestamps
                    .issue_created_at
                    .map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
            ),
        );
        completed_fields.insert(
            "triaged_at".to_string(),
            json!(
                timestamps
                    .triaged_at
                    .map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
            ),
        );
        completed_fields.insert(
            "first_claimed_at".to_string(),
            json!(
                timestamps
                    .first_claimed_at
                    .map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
            ),
        );
        completed_fields.insert(
            "pr_opened_at".to_string(),
            json!(
                timestamps
                    .pr_opened_at
                    .map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
            ),
        );
        completed_fields.insert(
            "merged_at".to_string(),
            json!(verified.at.to_rfc3339_opts(SecondsFormat::Secs, true)),
        );
        completed_fields.insert(
            "completed_at".to_string(),
            json!(completed_at.to_rfc3339_opts(SecondsFormat::Secs, true)),
        );
        let mut event = LogRecord::new(
            LogLevel::Info,
            events::ISSUE_COMPLETED,
            s7_corr,
            completed_at,
            completed_fields,
        );
        event.event_id = completion_event_id(
            &verified.repo,
            verified.pr,
            &verified.sha,
            events::ISSUE_COMPLETED,
        );
        self.ports.telemetry.emit(event);

        for (name, duration) in [
            (METRIC_ISSUE_LEAD_TIME_MS, durations.lead_time_ms),
            (METRIC_ISSUE_CYCLE_TIME_MS, durations.cycle_time_ms),
        ] {
            let Some(ms) = duration else { continue };
            let mut labels = BTreeMap::new();
            labels.insert("repo".to_string(), self.ctx.repo.clone());
            labels.insert("agent".to_string(), self.ctx.agent_login.clone());
            #[allow(clippy::cast_precision_loss)]
            let mut metric = MetricRecord::histogram(name, ms as f64, labels, completed_at);
            metric.event_id = completion_event_id(&verified.repo, verified.pr, &verified.sha, name);
            self.ports.metrics.record(metric);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_stage7_followup(
        &self,
        issue: &AgentIssue,
        verified: &VerifiedCompletion,
        pr_title: &str,
        diff: PrDiffSnapshot,
        issue_comment_entries: &[CommentEntry],
        reviews: &[PrReview],
        threads: &[PrReviewThread],
        pr_comments: &[PrConversationComment],
        issue_budget: &mut IssueCreditBudget,
        s7_corr: &CorrelationContext,
        delegated: bool,
    ) -> FollowupReport {
        if self.ports.runtime.is_shutdown() {
            return FollowupReport::SKIPPED;
        }

        let pr_number = verified.pr;
        let setup = self.stage_phase(s7_corr, "setup");
        let lookup = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            self.ports.github.followup_open_work(&self.ctx.repo),
        )
        .await
        .unwrap_or_else(|_| {
            Err(AgentPortError::GitHub(
                "open work lookup timed out after 15s".into(),
            ))
        });
        let mut open_work = match lookup {
            Ok(work) => work,
            Err(err) => {
                self.log_stage7_error(
                    s7_corr,
                    issue.number,
                    pr_number,
                    "open_work_unavailable",
                    &format!("Skipped filing: {err}. Check GitHub access and rate limits; compare open issues and PRs manually."),
                    false,
                )
                .await;
                return FollowupReport::SKIPPED;
            }
        };
        open_work.retain(|item| {
            Some(item.number) != self.ctx.backlog_target.issue_number()
                && item.number != issue.number
                && item.number != pr_number
        });
        let prs = open_work.iter().filter(|item| item.is_pull_request).count();
        let issues = open_work.len() - prs;
        let followup_wt = match self
            .ports
            .git
            .create_detached_readiness_worktree(&format!("followup-issue-{}", issue.number))
        {
            Ok(wt) => wt,
            Err(err) => {
                self.log_stage7_error(
                    s7_corr,
                    issue.number,
                    pr_number,
                    "followup_worktree_failed",
                    &err.to_string(),
                    true,
                )
                .await;
                return FollowupReport::SKIPPED;
            }
        };

        let subsystems = extract_subsystems_from_issue_body(&issue.body);
        let (agents_guide, adr_index, relevant_adrs) =
            self.load_origin_main_guides(&subsystems, &diff.changed_files, s7_corr);

        let review_entries = build_stage7_followup_review_entries(threads, reviews, pr_comments);

        let prompt_ctx = PromptContext {
            repo: self.ctx.repo.clone(),
            issue_number: issue.number,
            issue_title: issue.title.clone(),
            issue_body: issue.body.clone(),
            issue_comments: issue_comment_entries.to_vec(),
            adr_index,
            relevant_adrs,
            agents_guide,
            pr_number: Some(pr_number),
            pr_title: Some(pr_title.to_string()),
            pr_diff: Some(diff.unified_diff),
            pr_diff_stat: Some(diff.diff_stat),
            changed_files: diff.changed_files,
            base_branch: Some(self.ctx.default_branch.clone()),
            merge_commit_sha: Some(verified.sha.clone()),
            open_work: Some(open_work),
            review_threads: review_entries,
            ..Default::default()
        };

        let cleanup = async move |wt: Box<dyn WorktreeLease>| {
            if let Err(err) = wt.cleanup() {
                self.log_stage7_error(
                    s7_corr,
                    issue.number,
                    pr_number,
                    "followup_cleanup_failed",
                    &err.to_string(),
                    false,
                )
                .await;
            }
        };
        let rendered = match self.stages().render_prompt(
            Stage::Followup.into(),
            &prompt_ctx,
            s7_corr,
            &self.prompt_overrides(Stage::Followup.into()),
        ) {
            Ok(p) => p,
            Err(err) => {
                cleanup(followup_wt).await;
                let incomplete = matches!(
                    err,
                    PromptError::OpenWorkTooLarge { .. } | PromptError::MissingOpenWork
                );
                self.log_stage7_error(
                    s7_corr,
                    issue.number,
                    pr_number,
                    if incomplete {
                        "open_work_incomplete"
                    } else {
                        "prompt_render_failed"
                    },
                    &err.to_string(),
                    !incomplete,
                )
                .await;
                return FollowupReport::SKIPPED;
            }
        };

        let req = StageRunRequest {
            stage: Stage::Followup.into(),
            workdir: followup_wt.path().to_path_buf(),
            base_sha: followup_wt.base_sha().to_string(),
            rendered_prompt: rendered,
            correlation: s7_corr.clone(),
            validation_ctx: OutputValidationContext::default(),
            host_profile: self.ctx.host_profile.clone(),
            copilot_home: self.ctx.copilot_home.clone(),
            timeout_override: None,
        };

        drop(setup);
        let attempts = self.stages().attempts(&req, issue_budget);
        let attempt = if delegated {
            attempts.run_once().await
        } else {
            attempts.run().await
        };
        let _post_run = self.stage_phase(s7_corr, "post_run");
        cleanup(followup_wt).await;
        let followup_output = match attempt {
            StageAttemptOutcome::Completed(res) => {
                if let Some(StageOutput::Followup(out)) = res.parsed_output.map(|p| p.output) {
                    out
                } else {
                    self.log_stage7_error(
                        s7_corr,
                        issue.number,
                        pr_number,
                        "schema_error",
                        "Stage 7 followup did not return a valid FollowupOutput payload.",
                        true,
                    )
                    .await;
                    return FollowupReport::SKIPPED;
                }
            }
            StageAttemptOutcome::Cancelled => return FollowupReport::SKIPPED,
            StageAttemptOutcome::BudgetExceeded { spent, limit } => {
                self.log_stage7_error(
                    s7_corr,
                    issue.number,
                    pr_number,
                    "budget_exceeded",
                    &format!("Cumulative issue credit budget reached ({spent:.2} / {limit:.2})."),
                    true,
                )
                .await;
                return FollowupReport::SKIPPED;
            }
            StageAttemptOutcome::Failed {
                reason_code,
                detail,
            } => {
                self.log_stage7_error(
                    s7_corr,
                    issue.number,
                    pr_number,
                    &reason_code,
                    &detail,
                    true,
                )
                .await;
                return FollowupReport::SKIPPED;
            }
        };

        let mut fields = Map::new();
        fields.insert("open_issues".into(), json!(issues));
        fields.insert("open_prs".into(), json!(prs));
        fields.insert(
            "summary".into(),
            json!(self.redact(&followup_output.summary)),
        );
        self.ports.telemetry.emit(LogRecord::new(
            LogLevel::Info,
            "followup.discovery",
            s7_corr,
            self.ports.runtime.now_utc(),
            fields,
        ));

        let proposals = &followup_output.proposals;
        // A repeated candidate cannot override a covered or uncertain disposition.
        let mut seen: BTreeSet<_> = proposals
            .iter()
            .filter(|p| p.open_work_check != OpenWorkCheck::Distinct)
            .map(|p| (p.title.trim(), p.body_markdown.trim()))
            .collect();
        let distinct: Vec<_> = proposals
            .iter()
            .filter(|p| seen.insert((p.title.trim(), p.body_markdown.trim())))
            .collect();
        if proposals
            .iter()
            .any(|p| p.open_work_check == OpenWorkCheck::Unverified)
        {
            self.log_stage7_error(
                s7_corr,
                issue.number,
                pr_number,
                "open_work_unverified",
                &format!(
                    "Skipped unverified proposals. Compare open issues and PRs manually. {}",
                    followup_output.summary
                ),
                false,
            )
            .await;
            if distinct.is_empty() {
                return FollowupReport::SKIPPED;
            }
        }
        let proposal_count = distinct.len();
        let mut filed_numbers = Vec::new();
        if proposal_count > 0 {
            let assignees: Vec<String> = match self.resolve_human_owner(issue.number).await {
                Ok(res) => res.assignee.into_iter().collect(),
                Err(_) => Vec::new(),
            };
            let labels = vec![LABEL_NEEDS_TRIAGE.to_string()];

            for proposal in distinct {
                let title = self.redact(proposal.title.trim());
                let body = self.redact(&format_followup_issue_body(
                    proposal,
                    issue.number,
                    pr_number,
                    &verified.sha,
                ));
                let gh = &self.ports.github;
                let create = if delegated {
                    gh.create_issue_once(&self.ctx.repo, &title, &body, &labels, &assignees)
                } else {
                    gh.create_issue(&self.ctx.repo, &title, &body, &labels, &assignees)
                };
                match create.await {
                    Ok(created) => filed_numbers.push(created.number),
                    Err(err) => {
                        self.log_stage7_error(
                            s7_corr,
                            issue.number,
                            pr_number,
                            "followup_issue_create_failed",
                            &err.to_string(),
                            false,
                        )
                        .await;
                    }
                }
            }
        }

        FollowupReport {
            proposal_count: Some(proposal_count),
            filed_numbers,
        }
    }

    async fn log_stage7_error(
        &self,
        corr: &CorrelationContext,
        issue_number: u64,
        pr_number: u64,
        reason_code: &str,
        detail: &str,
        post_note_on_issue: bool,
    ) {
        let mut fields = Map::new();
        fields.insert("reason_code".to_string(), json!(reason_code));
        fields.insert("detail".to_string(), json!(self.redact(detail)));
        self.ports.telemetry.emit(LogRecord::new(
            LogLevel::Error,
            "followup.failed",
            corr,
            self.ports.runtime.now_utc(),
            fields,
        ));

        if post_note_on_issue {
            let note = self.redact(&format_stage7_validation_failure_note(
                pr_number,
                reason_code,
                detail,
            ));
            let _ = self
                .ports
                .github
                .comment_issue(&self.ctx.repo, issue_number, &note)
                .await;
        }
    }
}
