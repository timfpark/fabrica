use crate::runner::{IssueAgentRunner, LocalCheckError};
use fabrica_core::agent::{AgentPullRequest, LocalGateCommandResult, WorktreeLease};
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::completion::evaluate_human_merge_gate;
use fabrica_core::config::LogLevel;
use fabrica_core::convergence::{
    LineSuggestion, PrReview, PrReviewThread, apply_line_suggestions,
    extract_github_suggestion_blocks,
};
use fabrica_core::marker::{
    KnownMarkerKind, MarkerActor, MarkerEntityType, MarkerSurface, MarkerVerificationContext,
    extract_verified_markers, is_trusted_peer_agent,
};
use fabrica_core::output::{
    DispositionAction, FeedbackDisposition, FeedbackOutput, FeedbackStatus,
};
use fabrica_core::stage::Stage;
use fabrica_core::telemetry::{
    CacheState, CorrelationContext, LogRecord, events, fields_from_serialize,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub(super) struct SuggestionPlan<'a> {
    command: &'a str,
    files: BTreeMap<&'a str, String>,
}

pub(super) struct AppliedSuggestions {
    pub head: String,
    pub local: LocalGateCommandResult,
}

impl AppliedSuggestions {
    pub fn feedback(&self, threads: &[PrReviewThread]) -> FeedbackOutput {
        FeedbackOutput {
            schema_version: 1,
            stage: Stage::Feedback,
            summary: format!(
                "Applied {} peer suggestion(s) in `{}`. Local checks passed.",
                threads.len(),
                self.head
            ),
            status: FeedbackStatus::Addressed,
            dispositions: threads
                .iter()
                .map(|thread| FeedbackDisposition {
                    thread_id: thread.id.clone(),
                    action: DispositionAction::Implemented,
                    rationale: "Applied the verified suggestion and passed local checks.".into(),
                    commit_sha: Some(self.head.clone()),
                })
                .collect(),
            commits_created: true,
            pr_title: None,
            pr_summary_bullets: None,
            blocking_reason: None,
        }
    }
}

impl IssueAgentRunner {
    /// Build every replacement in memory before touching any file.
    pub(super) fn plan_peer_suggestions<'a>(
        &'a self,
        workdir: &Path,
        pr: &AgentPullRequest,
        threads: &'a [PrReviewThread],
        reviews: &[&PrReview],
        corr: &CorrelationContext,
    ) -> Result<SuggestionPlan<'a>, &'static str> {
        if !self.config.review.auto_apply_peer_suggestions {
            return Err("disabled_by_config");
        }
        let command = self
            .config
            .checks
            .local_command
            .as_deref()
            .filter(|cmd| !cmd.trim().is_empty())
            .ok_or("local_check_unconfigured")?;
        if threads.is_empty() {
            return Err("no_inline_threads");
        }
        let author = pr.author.as_deref().ok_or("missing_pr_author")?;
        let policy = self.config.trusted_actor_policy(&self.ctx.agent_login);
        let mut grouped = BTreeMap::new();
        for thread in threads {
            let [comment] = thread.comments.as_slice() else {
                return Err("not_single_root_comment");
            };
            let actor = MarkerActor::new(&comment.author);
            let ctx = MarkerVerificationContext::for_pr_review_comment(
                &actor,
                author,
                &pr.head_sha,
                thread,
                comment.commit_id.as_deref(),
            );
            let verified = extract_verified_markers(
                &comment.body,
                MarkerSurface::PrReviewComment,
                &ctx,
                &policy,
            );
            self.emit_marker_rejections(
                corr,
                MarkerEntityType::Pr,
                Some(pr.number),
                Some(&comment.id),
                Some(&comment.author),
                &verified.rejections,
            );
            if !verified.rejections.is_empty()
                || !matches!(verified.markers.as_slice(), [m] if m.known_kind == KnownMarkerKind::Suggestion)
            {
                return Err("missing_or_invalid_suggestion_marker");
            }
            let path = thread.path.as_deref().ok_or("missing_path")?;
            let end = thread.line.ok_or("missing_line")?;
            let block = extract_github_suggestion_blocks(&comment.body)
                .pop()
                .ok_or("missing_suggestion")?;
            grouped.entry(path).or_insert_with(Vec::new).push((
                thread.start_line.unwrap_or(end),
                end,
                block.code,
            ));
        }
        for review in reviews {
            if !is_trusted_peer_agent(
                &MarkerActor::new(&review.author),
                author,
                policy.self_login(),
                policy.trusted_logins(),
            ) {
                return Err("untrusted_review_author");
            }
            if review
                .body
                .lines()
                .any(|line| line.trim_start().starts_with("## Findings"))
            {
                return Err("folded_findings");
            }
        }
        let paths: Vec<_> = grouped.keys().map(|p| (*p).to_owned()).collect();
        if evaluate_human_merge_gate(&paths, &self.config.merge.require_human_paths, &[], &[])
            .requires_human_merge
        {
            return Err("reserved_path");
        }
        if !self
            .ports
            .git
            .current_head_sha(workdir)
            .is_ok_and(|head| head.eq_ignore_ascii_case(&pr.head_sha))
        {
            return Err("worktree_head_mismatch");
        }
        if !self
            .ports
            .git
            .is_working_tree_clean(workdir)
            .map_err(|_| "worktree_status_failed")?
        {
            return Err("worktree_not_clean");
        }
        let root = workdir.canonicalize().map_err(|_| "invalid_worktree")?;
        let mut files = BTreeMap::new();
        for (path, replacements) in grouped {
            let file = root.join(path);
            // Reject aliases as well as escaping symlinks: an alias could bypass the
            // reserved-path gate or split overlapping edits across two groups.
            if Path::new(path).is_absolute()
                || path.contains('\\')
                || path
                    .split('/')
                    .any(|p| matches!(p, "" | "." | "..") || p.eq_ignore_ascii_case(".git"))
                || !file.canonicalize().is_ok_and(|canonical| canonical == file)
                || !file.is_file()
            {
                return Err("invalid_path");
            }
            let original = fs::read_to_string(&file).map_err(|_| "file_read_failed")?;
            let edits: Vec<_> = replacements
                .iter()
                .map(|(start, end, code)| LineSuggestion {
                    start_line: *start,
                    end_line: *end,
                    replacement: code,
                })
                .collect();
            let updated = apply_line_suggestions(&original, &edits)
                .map_err(|_| "invalid_line_suggestions")?;
            if updated == original {
                return Err("noop_replacement");
            }
            files.insert(path, updated);
        }
        Ok(SuggestionPlan { command, files })
    }

    pub(super) async fn apply_peer_suggestions(
        &self,
        plan: SuggestionPlan<'_>,
        worktree: &dyn WorktreeLease,
        pr: &AgentPullRequest,
        corr: &CorrelationContext,
    ) -> Result<AppliedSuggestions, LocalCheckError> {
        let dir = worktree.path();
        for (path, content) in &plan.files {
            fs::write(dir.join(path), content)
                .map_err(|e| LocalCheckError::Failed("apply_failed", e.to_string()))?;
        }
        let mut gate_corr = corr.clone();
        gate_corr.base_sha = Some(worktree.base_sha().to_owned());
        let local = self
            .check_local_head(
                dir,
                plan.command,
                &pr.head_sha,
                &mut gate_corr,
                CacheState::Cold,
                &mut 0,
            )
            .await?;
        if !local.passed {
            return Err(LocalCheckError::Failed(
                "local_check_failed",
                format!("exit={:?}, timed_out={}", local.exit_code, local.timed_out),
            ));
        }
        let _post_run = self.stage_phase(corr, "post_run");
        for (path, content) in &plan.files {
            if !fs::read_to_string(dir.join(path)).is_ok_and(|actual| actual == *content) {
                return Err(LocalCheckError::Failed(
                    "local_check_modified_files",
                    "Suggested content changed during verification.".into(),
                ));
            }
        }
        let paths: Vec<_> = plan.files.keys().copied().collect();
        let message = format!(
            "fix(review): apply peer review suggestion(s) on PR #{}",
            pr.number
        );
        self.ports
            .git
            .commit_tracked_paths(dir, &paths, &message)
            .map_err(|e| LocalCheckError::Failed("commit_failed", e.to_string()))?;
        let head = self.verify_suggestion_commit(worktree, &pr.head_sha)?;
        Ok(AppliedSuggestions { head, local })
    }

    fn verify_suggestion_commit(
        &self,
        worktree: &dyn WorktreeLease,
        prior_head: &str,
    ) -> Result<String, LocalCheckError> {
        let git = &self.ports.git;
        let head = git
            .current_head_sha(worktree.path())
            .map_err(|e| LocalCheckError::Failed("commit_failed", e.to_string()))?;
        if !is_valid_sha40(&head)
            || head.eq_ignore_ascii_case(prior_head)
            || !git
                .is_working_tree_clean(worktree.path())
                .map_err(|e| LocalCheckError::Failed("commit_failed", e.to_string()))?
        {
            return Err(LocalCheckError::Failed(
                "commit_failed",
                "Expected a new commit and clean worktree.".into(),
            ));
        }
        Ok(head)
    }

    pub(super) fn restore_feedback_worktree(
        &self,
        worktree: Box<dyn WorktreeLease>,
        branch: &str,
        expected: &str,
        corr: &CorrelationContext,
    ) -> Result<Box<dyn WorktreeLease>, (&'static str, String)> {
        let git = &self.ports.git;
        worktree
            .cleanup()
            .map_err(|e| ("worktree_reconstruct_failed", e.to_string()))?;
        let fresh = git
            .reconstruct_remote_pr_worktree(branch)
            .map_err(|e| ("worktree_reconstruct_failed", e.to_string()))?;
        self.emit_reaped_worktrees(
            corr,
            "reconstruct_remote_pr_worktree",
            fresh.reaped_worktrees(),
        );
        let failure = match git.current_head_sha(fresh.path()) {
            Err(e) => ("worktree_head_mismatch", e.to_string()),
            Ok(head) if !head.eq_ignore_ascii_case(expected) => (
                "worktree_head_mismatch",
                format!("Expected {expected}, found {head}."),
            ),
            Ok(_) => match git.is_working_tree_clean(fresh.path()) {
                Ok(true) => return Ok(fresh),
                Ok(false) => (
                    "worktree_dirty_after_reset",
                    "Recreated feedback worktree is not clean.".into(),
                ),
                Err(e) => ("worktree_dirty_after_reset", e.to_string()),
            },
        };
        let _ = fresh.cleanup();
        Err(failure)
    }

    pub(super) fn emit_suggestion_fallback(
        &self,
        corr: &CorrelationContext,
        reason: &str,
        details: &str,
    ) {
        self.ports.telemetry.emit(LogRecord::new(
            LogLevel::Info,
            events::FEEDBACK_SUGGESTIONS_FAST_PATH_FALLBACK,
            corr,
            self.ports.runtime.now_utc(),
            fields_from_serialize(&json!({"reason_code":reason, "details": self.redact(details)})),
        ));
    }
}
