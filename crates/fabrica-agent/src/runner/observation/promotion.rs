use super::{IssueAgentRunner, Outcome, SWEEP, Sweep, Worker};
use crate::draft;
use fabrica_core::agent::{
    AgentPullRequest, DraftEventKind, DraftTransitionOutcome, PromotionSnapshot,
    TIER1_EXCLUDED_LABELS, has_any_label_ci,
};
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::config::{LogLevel, ReconciliationMode};
use fabrica_core::convergence::{
    CheckRunInfo, CiCheckKind, CiReadMode, is_draft_promotion_candidate,
    is_pr_mergeability_unknown, latest_check_runs_by_name, needs_pre_review_sync, review_ci_ready,
    summarize_head_ci,
};
use fabrica_core::diagnostics::is_bot_login;
use fabrica_core::marker::{MarkerEntityType, TraceVerificationContext, verify_trace_anchor};
use fabrica_core::telemetry::{
    CorrelationContext, LogRecord, build_marker_rejected_record, events,
};
use serde_json::{Map, json};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

impl IssueAgentRunner {
    // Tier 1c runs between workers and can use the ordinary paginated CI reader.
    pub(crate) async fn promote_queued_draft(
        &self,
        pr: &AgentPullRequest,
        corr: &CorrelationContext,
    ) {
        let Some((supervisor, revision)) = self
            .observer
            .as_ref()
            .and_then(|s| Some((s, s.revision.clone()?)))
        else {
            self.ports.telemetry.emit(LogRecord::new(
                LogLevel::Warn,
                events::RECONCILIATION_RESULT,
                corr,
                self.ports.runtime.now_utc(),
                Map::from_iter([
                    ("reason".into(), json!("policy_unavailable")),
                    ("mode".into(), json!("enabled")),
                ]),
            ));
            return;
        };
        let worker = self.observation_worker(supervisor, revision, None, None);
        let start = Instant::now();
        let mut sweep = Sweep {
            worker: &worker,
            start,
            requests: 0,
            ci: None,
            foreground: Some(self),
            settling: false,
        };
        let (action, reason) = sweep
            .promote(pr, corr)
            .await
            .unwrap_or_else(|e| ("defer", e));
        sweep.emit(corr, action, reason, start, start, 0);
    }
}

impl Worker {
    fn validate(
        &self,
        snapshot: &PromotionSnapshot,
        checks: &[CheckRunInfo],
        expected: &AgentPullRequest,
        corr: &CorrelationContext,
        draft: bool,
    ) -> Outcome<()> {
        let detail = &snapshot.detail;
        let pr = &detail.pr;
        let issue = corr.issue_number.ok_or("missing_issue")?;
        let summary = summarize_head_ci(
            checks,
            &self.reconciliation,
            self.observed
                .lock()
                .expect("CI observations poisoned")
                .entry(expected.head_sha.clone())
                .or_default(),
        );
        if !review_ci_ready(&summary, true) {
            return Err("ci_changed");
        }
        if pr.number != expected.number
            || pr.node_id != expected.node_id
            || pr.head_ref != expected.head_ref
            || pr.head_ref.is_empty()
            || pr.head_sha != expected.head_sha
            || !is_valid_sha40(&pr.head_sha)
            || pr.is_fork
            || pr.is_draft != draft
            || pr.body != expected.body
            || snapshot.default_branch != self.branch
            || !is_valid_sha40(&snapshot.base_sha)
            || !pr.is_authored_by(&self.base.agent)
            || !pr.state.eq_ignore_ascii_case("open")
            || pr.base_ref != self.branch
            || has_any_label_ci(&pr.labels, TIER1_EXCLUDED_LABELS)
            || !has_any_label_ci(&pr.labels, &[fabrica_core::agent::LABEL_NEEDS_REVIEW])
        {
            return Err("stale_pr");
        }
        if detail.mergeable != Some(true)
            || is_pr_mergeability_unknown(detail)
            || needs_pre_review_sync(detail, self.merge_mode)
        {
            return Err("mergeability");
        }
        if snapshot.delivery_pending
            || snapshot.blocking_review
            || detail.review_decision.as_deref() == Some("CHANGES_REQUESTED")
        {
            return Err("delivery_or_review_pending");
        }
        if pr.closing_issues.as_deref() != Some(&[issue])
            || self.linkage(pr) != Some(issue)
            || !snapshot.issue_open
            || has_any_label_ci(&snapshot.issue_labels, TIER1_EXCLUDED_LABELS)
        {
            return Err("issue_ineligible");
        }
        let owned = if is_bot_login(&self.base.agent) {
            snapshot.assignees.is_empty()
                && snapshot
                    .backlog_owner
                    .as_deref()
                    .is_some_and(|owner| owner.eq_ignore_ascii_case(&self.base.agent))
        } else {
            matches!(snapshot.assignees.as_slice(), [owner] if owner.eq_ignore_ascii_case(&self.base.agent))
        };
        if !owned {
            return Err("ownership_changed");
        }
        let author = pr.author_marker_actor();
        let trace = verify_trace_anchor(
            &pr.body,
            &TraceVerificationContext {
                repo: &self.base.repo,
                backlog_issue: self.backlog,
                closing_issues: pr.closing_issues.as_deref(),
                is_fork: pr.is_fork,
                pr_author: &author,
            },
            &self.policy,
        );
        for rejection in &trace.rejections {
            let redactor = self.redactor.read().expect("redactor lock");
            let event = rejection.to_telemetry_event(
                MarkerEntityType::Pr,
                Some(pr.number),
                None,
                pr.author.as_deref(),
                &redactor,
            );
            self.telemetry.emit(build_marker_rejected_record(
                corr,
                self.clock.now_utc(),
                &event,
                &redactor,
            ));
        }
        if !trace.rejections.is_empty() || trace.anchor.is_none_or(|a| a.issue != issue) {
            return Err("unverified_trace");
        }
        Ok(())
    }

    fn intent<'a>(&self, before: &'a PromotionSnapshot) -> Option<&'a str> {
        let mut queued = false;
        let mut draft = true; // No state events and a live Draft means it opened Draft.
        for event in &before.history {
            let authored = event.actor.eq_ignore_ascii_case(&self.base.agent);
            match event.kind {
                DraftEventKind::Queued => queued = authored,
                DraftEventKind::Withdrawn => queued = false,
                DraftEventKind::Draft => draft = authored,
                DraftEventKind::Ready => draft = false,
            }
        }
        before
            .history
            .last()
            .map(|e| e.id.as_str())
            .filter(|id| !id.is_empty() && queued && draft)
    }
}

impl Sweep<'_> {
    pub(super) async fn checks(
        &mut self,
        head: &str,
        mode: CiReadMode,
    ) -> Outcome<Vec<CheckRunInfo>> {
        if let Some(runner) = self.foreground {
            return self.read(runner.read_ci_checks(head, mode)).await;
        }
        let w = self.worker;
        let repo = &w.base.repo;
        let mut checks = self
            .read(w.github.checks(repo, head, CiCheckKind::CheckRun, mode))
            .await?;
        if w.statuses {
            checks.extend(
                self.read(w.github.checks(repo, head, CiCheckKind::CommitStatus, mode))
                    .await?,
            );
        }
        Ok(checks)
    }

    async fn fence(
        &mut self,
        pr: &AgentPullRequest,
    ) -> Outcome<(PromotionSnapshot, Vec<CheckRunInfo>)> {
        let w = self.worker;
        let repo = &w.base.repo;
        let checks = self.checks(&pr.head_sha, CiReadMode::RequireComplete).await;
        let policy = if w.revision == "pinned" {
            Ok(true)
        } else {
            self.read(w.github.policy_revision(repo, &w.branch))
                .await
                .map(|revision| revision == w.revision)
        };
        let backlog = if is_bot_login(&w.base.agent) {
            Some(w.backlog.ok_or("unknown_owner")?)
        } else {
            None
        };
        let snapshot = self
            .read(w.github.promotion_snapshot(repo, pr.number, backlog))
            .await;
        if !policy? {
            return Err("policy_changed");
        }
        Ok((snapshot?, checks?))
    }

    pub(super) async fn promote(
        &mut self,
        pr: &AgentPullRequest,
        corr: &CorrelationContext,
    ) -> Outcome<(&'static str, &'static str)> {
        let w = self.worker;
        if w.reconciliation.mode != ReconciliationMode::Enabled
            || w.reconciliation.ci.is_none()
            || !w.wait
            || !w.draft
            || !draft::supported(&w.base.repo)
            || !is_draft_promotion_candidate(pr, &w.base.agent, &w.branch)
        {
            return Ok(("skip", "promotion_disabled"));
        }
        let node = pr
            .node_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .ok_or("missing_node")?;
        let (before, checks) = self.fence(pr).await?;
        if let Err(reason) = w.validate(&before, &checks, pr, corr, true) {
            return Ok(("skip", reason));
        }
        let Some(intent) = w.intent(&before) else {
            return Ok(("skip", "unverified_draft"));
        };
        let remaining = SWEEP.checked_sub(self.start.elapsed()).ok_or("timeout")?;
        let (_held, done) = watch::channel(());
        {
            let mut state = w.schedule.lock().expect("observation schedule");
            if state.writing.is_some()
                || (self.foreground.is_none()
                    && (state.draining || state.busy_pr == Some(pr.number)))
            {
                return Ok(("skip", "foreground_pr"));
            }
            if state
                .dispatched
                .get(&pr.number)
                .is_some_and(|id| id == intent)
            {
                return Ok(("skip", "already_dispatched"));
            }
            if w.clock.is_shutdown() || !draft::supported(&w.base.repo) {
                return Err("admission_closed");
            }
            // Leave room for the mutation and the complete uncached recovery fence.
            if remaining < Duration::from_secs(2)
                || (self.foreground.is_none()
                    && (self.requests + 5 > 36
                        || state.calls.len() + 5 > 1200
                        || !w.github.retry_after().is_zero()
                        || !w.github.has_promotion_budget()))
            {
                return Err("budget");
            }
            state.writing = Some((pr.number, done));
            state.dispatched.insert(pr.number, intent.into());
        }
        self.settling = true;
        let result = self
            .read(async {
                tokio::time::timeout(remaining / 2, w.github.promote(node))
                    .await
                    .map_err(|_| {
                        fabrica_core::agent::AgentPortError::GitHub("Ready timeout".into())
                    })?
            })
            .await;
        // A failed call can still have made the PR Ready. Never retry or invert it.
        let recovery = self.fence(pr).await;
        self.settling = false;
        w.schedule.lock().expect("observation schedule").writing = None;
        if let Ok(DraftTransitionOutcome::UnsupportedPlan { details }) = &result {
            let details = w.redactor.read().expect("redactor lock").redact(details);
            if let Some(warning) =
                draft::unsupported_warning(corr, w.clock.now_utc(), "mark_ready", None, &details)
            {
                w.telemetry.emit(warning);
            }
            return Ok(("skip", "draft_unsupported"));
        }
        let (after, fresh) = recovery.map_err(|reason| {
            if reason == "policy_changed" {
                reason
            } else {
                "promotion_uncertain"
            }
        })?;
        let Some((ready, history)) = after.history.split_last() else {
            return Err("promotion_uncertain");
        };
        if w.validate(&after, &fresh, pr, corr, false).is_err()
            || before.base_sha != after.base_sha
            || history != before.history
            || ready.kind != DraftEventKind::Ready
            || !ready.actor.eq_ignore_ascii_case(&w.base.agent)
            || latest_check_runs_by_name(&checks) != latest_check_runs_by_name(&fresh)
        {
            return Err("promotion_race");
        }
        if result == Ok(DraftTransitionOutcome::NoOp) {
            return Ok(("skip", "already_ready"));
        }
        let latest = latest_check_runs_by_name(&fresh);
        let green = latest
            .iter()
            .map(|c| c.completed_at)
            .collect::<Option<Vec<_>>>()
            .and_then(|times| times.into_iter().max());
        let latency = green
            .and_then(|ts| (ready.at - ts).to_std().ok())
            .map(|d| d.as_millis());
        let reason = if latest.is_empty() {
            "ci_not_required"
        } else {
            "ci_passed"
        };
        w.telemetry.emit(LogRecord::new(
            LogLevel::Info,
            events::PR_DRAFT_STATE_CHANGED,
            corr,
            w.clock.now_utc(),
            Map::from_iter([
                ("from".into(), json!("draft")),
                ("to".into(), json!("ready")),
                ("reason".into(), json!(reason)),
                ("ready_at".into(), json!(ready.at)),
                ("ci_completed_at".into(), json!(green)),
                ("ci_to_ready_ms".into(), json!(latency)),
                ("background".into(), json!(self.foreground.is_none())),
            ]),
        ));
        Ok(("promoted", reason))
    }
}
