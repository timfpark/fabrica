//! Reconcile the author's request, never submit or assume that an absent request succeeded.

use super::{AgentError, DeliveryWrite, IssueAgentRunner};
use crate::stage6_7::{CompletionContext, VerifiedCompletion};
use fabrica_core::agent::{
    LABEL_NEEDS_HUMAN, LABEL_PENDING, extract_pr_linked_issues_without_trace, has_any_label_ci,
};
use fabrica_core::attempt::{PrConversationComment, is_valid_sha40};
use fabrica_core::config::MergeMode;
use fabrica_core::copilot::IssueCreditBudget;
use fabrica_core::delivery::{
    DeliveryEvent, DeliveryEventKind, DeliveryPr, NativeFields, RequestState, Withdrawal,
};
use fabrica_core::marker::delivery::{
    DeliveryOperation, DeliveryPhase, DeliveryRecord, DeliveryTarget, discover_delivery,
};
use fabrica_core::marker::{
    CANONICAL_MARKER_VERSION, IdempotencyTarget, MarkerSurface, MarkerVerificationContext,
    extract_verified_markers, format_kv_marker,
};
use fabrica_core::stage::StageId;
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Continuation {
    Waiting,
    Completion(VerifiedCompletion),
    Closed,
    Update,
    Ejected(DeliveryEvent),
    Withdrawn,
    Human(&'static str),
}

fn inactive(live: &DeliveryPr) -> bool {
    live.auto_merge == RequestState::Absent && live.queue == RequestState::Absent
}

fn own_event(event: &DeliveryEvent, author: &str) -> bool {
    event
        .actor
        .as_ref()
        .is_some_and(|actor| actor.login.eq_ignore_ascii_case(author))
}

fn active_request(live: &DeliveryPr, record: &DeliveryRecord, author: &str) -> Option<Withdrawal> {
    let mut events = live.events.iter().filter(|e| e.at >= record.intent_at);
    let event = events.next()?;
    if !own_event(event, author) || events.next().is_some() {
        return None;
    }
    match (
        record.checkpoint.target.operation,
        &live.auto_merge,
        &live.queue,
        &event.kind,
    ) {
        (
            DeliveryOperation::AutoMerge,
            RequestState::Active(request),
            RequestState::Absent,
            DeliveryEventKind::Enabled(method),
        ) if request.enabled_at == Some(event.at)
            && request.method == *method
            && request
                .enabled_by
                .as_ref()
                .is_some_and(|a| a.login.eq_ignore_ascii_case(author)) =>
        {
            Some(Withdrawal::DisableAutoMerge)
        }
        (
            DeliveryOperation::MergeQueue,
            RequestState::Absent,
            RequestState::Active(entry),
            DeliveryEventKind::Added {
                queue_id: Some(queue),
            },
        ) if entry.queue_id.as_ref() == Some(queue)
            && entry.enqueued_at == event.at
            && entry
                .enqueuer
                .as_ref()
                .is_some_and(|a| a.login.eq_ignore_ascii_case(author))
            && record
                .checkpoint
                .queue_entry_id
                .as_ref()
                .is_none_or(|id| id == &entry.id) =>
        {
            Some(Withdrawal::Dequeue)
        }
        _ => None,
    }
}

fn removal(
    live: &DeliveryPr,
    record: &DeliveryRecord,
    author: &str,
    attempted: bool,
) -> Continuation {
    let mut events = live.events.iter().filter(|e| e.at >= record.intent_at);
    let Some(start) = events.next() else {
        return if record.checkpoint.phase == DeliveryPhase::Intent && !attempted {
            Continuation::Waiting
        } else {
            Continuation::Human("request_missing")
        };
    };
    let Some(end) = events.next() else {
        return Continuation::Human("removal_unconfirmed");
    };
    if !own_event(start, author) || events.next().is_some() {
        return Continuation::Human("request_changed");
    }
    let target = &record.checkpoint.target;
    match (target.operation, &start.kind, &end.kind) {
        (
            DeliveryOperation::AutoMerge,
            DeliveryEventKind::Enabled(_),
            DeliveryEventKind::Disabled { .. },
        ) => {}
        (
            DeliveryOperation::MergeQueue,
            DeliveryEventKind::Added { queue_id: Some(a) },
            DeliveryEventKind::Removed {
                queue_id: Some(b), ..
            },
        ) if a == b => {
            if end.actor.as_ref().is_some_and(|actor| {
                actor.is_bot() && actor.login.eq_ignore_ascii_case("github-merge-queue[bot]")
            }) {
                return Continuation::Ejected(end.clone());
            }
        }
        _ => return Continuation::Human("removal_unconfirmed"),
    }
    if attempted && own_event(end, author) {
        Continuation::Withdrawn
    } else {
        Continuation::Human("external_removal")
    }
}

impl IssueAgentRunner {
    pub(crate) fn own_delivery(&self, live: &DeliveryPr, number: u64) -> bool {
        live.repo == self.ctx.repo
            && live.pr.number == number
            && live.pr.is_authored_by(&self.ctx.agent_login)
            && !live.pr.is_fork
            && live
                .head_repo
                .as_ref()
                .is_some_and(|r| r.eq_ignore_ascii_case(&self.ctx.repo))
            && live.pr.node_id.as_ref().is_some_and(|id| !id.is_empty())
            && is_valid_sha40(&live.pr.head_sha)
            && is_valid_sha40(&live.base_sha)
    }

    async fn includes_commit(&self, tip: &str, ancestor: &str) -> Result<bool, AgentError> {
        Ok(tip == ancestor
            || self
                .ports
                .github
                .delivery_is_ancestor(&self.ctx.repo, ancestor, tip)
                .await?)
    }

    async fn confirmed_merge(
        &mut self,
        live: &DeliveryPr,
        record: &DeliveryRecord,
    ) -> Result<Continuation, AgentError> {
        let t = &record.checkpoint.target;
        if let Some(merge) = live.merge_for(&self.ctx.default_branch, &t.head_sha)
            && t.operation != DeliveryOperation::Update
            && live.pr.state.eq_ignore_ascii_case("merged")
            && inactive(live)
            && merge.at >= record.intent_at
            && is_valid_sha40(&merge.sha)
            && self.includes_commit(&merge.sha, &t.target_sha).await?
            && (live.base_sha == t.target_sha
                || self.includes_commit(&merge.sha, &live.base_sha).await?)
            // The PR retains its pre-merge base, not the current default branch tip.
            && let Some(tip) = self
                .ports
                .github
                .delivery_branch(&self.ctx.repo, &self.ctx.default_branch, &merge.sha)
                .await?
                .tip
            && self.includes_commit(&tip, &merge.sha).await?
        {
            let Some(trace) = self
                .verify_pr_trace_anchor(&live.pr, None)
                .await
                .filter(|a| a.issue == t.issue)
            else {
                return Ok(Continuation::Human("lineage_unverified"));
            };
            if !has_any_label_ci(&live.pr.labels, &[LABEL_PENDING]) {
                self.reconcile_delivery_index(t).await?;
            }
            let verified = if record.checkpoint.phase == DeliveryPhase::Followup {
                if !self.unique_link(&live.pr, t.issue) {
                    return Ok(Continuation::Human("lineage_unverified"));
                }
                // The checkpoint follows verified issue and Backlog completion.
                VerifiedCompletion::new(live, merge, t.issue, true)
            } else {
                let completion = self
                    .complete_merge(
                        live,
                        merge,
                        CompletionContext {
                            issue: t.issue,
                            first_claimed_at: Some(trace.claimed_at),
                            pr_opened_at: Some(live.created_at),
                            approver: None,
                            intent_at: Some(record.intent_at),
                            base_sha: &t.target_sha,
                        },
                    )
                    .await?;
                match completion {
                    Some(verified) if verified.backlog_updated => verified,
                    Some(_) => return Ok(Continuation::Human("backlog_unverified")),
                    None => return Ok(Continuation::Human("completion_unverified")),
                }
            };
            let launch = record.checkpoint.phase != DeliveryPhase::Followup
                && matches!(
                    self.record_delivery(&t.checkpoint(DeliveryPhase::Followup))
                        .await?,
                    DeliveryWrite::Recorded(_)
                );
            self.finish_recovered_followup(live, &verified, t, trace.claimed_at, launch)
                .await;
            let _ = self
                .record_delivery(&t.checkpoint(DeliveryPhase::Done))
                .await?;
            self.reconcile_delivery_index(t).await?;
            return Ok(Continuation::Completion(verified));
        }
        Ok(Continuation::Human("merge_unverified"))
    }

    pub(super) async fn recover_delivery(
        &mut self,
        number: u64,
        issues: &mut BTreeSet<u64>,
    ) -> Result<Option<Continuation>, AgentError> {
        let repo = &self.ctx.repo;
        let live = self
            .ports
            .github
            .delivery_pr(repo, number, NativeFields::All)
            .await?;
        let pr = &live.pr;
        let indexed = has_any_label_ci(&pr.labels, &[LABEL_PENDING]);
        let trace = self.verify_pr_trace_anchor(pr, None).await;
        if trace.is_none() && !indexed && inactive(&live) && pr.state.eq_ignore_ascii_case("open") {
            return Ok(None);
        }
        issues.extend(extract_pr_linked_issues_without_trace(pr, repo));
        if let Some(trace) = &trace {
            issues.insert(trace.issue);
        }
        if !self.own_delivery(&live, number) {
            return Ok(Some(Continuation::Human("ownership_unverified")));
        }
        let comments = self
            .ports
            .github
            .get_pr_conversation_comments(repo, number)
            .await?;
        let history = discover_delivery(
            repo,
            pr,
            trace.as_ref(),
            &comments,
            &self.config.trusted_actor_policy(&self.ctx.agent_login),
        );
        self.emit_comment_marker_rejections(
            &self.pr_corr(trace.as_ref().map(|t| t.issue), number, None),
            number,
            &history.rejections,
        );
        if history.conflict {
            return Ok(Some(Continuation::Human("conflicting_checkpoints")));
        }
        let Some(record) = history.record else {
            return Ok(
                (indexed || !inactive(&live)).then_some(Continuation::Human("intent_unverified"))
            );
        };
        let target = &record.checkpoint.target;
        if record.checkpoint.phase == DeliveryPhase::Done {
            if !inactive(&live)
                || live
                    .merge_for(&self.ctx.default_branch, &target.head_sha)
                    .is_none()
                || !self.unique_link(pr, target.issue)
            {
                return Ok(Some(Continuation::Human("cleanup_pending")));
            }
            if indexed {
                self.reconcile_delivery_index(target).await?;
            }
            return Ok(None);
        }
        if live.merged.is_some() || pr.state.eq_ignore_ascii_case("merged") {
            return self.confirmed_merge(&live, &record).await.map(Some);
        }
        if record.checkpoint.phase == DeliveryPhase::Followup {
            return Ok(Some(Continuation::Human("lineage_unverified")));
        }
        let active = active_request(&live, &record, &self.ctx.agent_login);
        let open = pr.state.eq_ignore_ascii_case("open");
        let same_revision =
            pr.head_sha == target.head_sha && pr.base_ref == self.ctx.default_branch;
        let current = if open && active.is_some() {
            // A rewrite invalidates eligibility, not the author's verified withdrawal authority.
            same_revision
                && self
                    .includes_commit(&live.base_sha, &target.target_sha)
                    .await?
        } else {
            if !self
                .includes_commit(&live.base_sha, &target.target_sha)
                .await?
                || !self.includes_commit(&pr.head_sha, &target.head_sha).await?
            {
                return Ok(Some(Continuation::Human("lineage_unverified")));
            }
            same_revision
        };
        if !inactive(&live) && active.is_none() {
            return Ok(Some(Continuation::Human("request_unverified")));
        }
        if !indexed && current {
            self.reconcile_delivery_index(target).await?;
        }
        if pr.state.eq_ignore_ascii_case("closed")
            && inactive(&live)
            && pr.base_ref == self.ctx.default_branch
        {
            self.retire_closed(&live, target).await?;
            return Ok(Some(Continuation::Closed));
        }
        if !open {
            return Ok(Some(Continuation::Human("unexpected_state")));
        }
        self.recover_open(&live, &record, &comments, active, current)
            .await
            .map(Some)
    }

    async fn recover_open(
        &mut self,
        live: &DeliveryPr,
        record: &DeliveryRecord,
        comments: &[PrConversationComment],
        active: Option<Withdrawal>,
        current: bool,
    ) -> Result<Continuation, AgentError> {
        let target = &record.checkpoint.target;
        let pr = &live.pr;
        let expired = self.ci_expired(record.intent_at, self.ports.runtime.now_utc());
        if target.operation == DeliveryOperation::Update {
            return Ok(if expired || pr.base_ref != self.ctx.default_branch {
                Continuation::Human("update_unresolved")
            } else {
                Continuation::Update
            });
        }
        let (receipt, attempted) = self.withdrawal_receipt(target, comments)?;
        let Some(action) = active else {
            let next = removal(live, record, &self.ctx.agent_login, attempted.is_some());
            return self.after_removal(live, record, next, expired).await;
        };
        if attempted.is_some() {
            return Ok(Continuation::Human("withdrawal_unconfirmed"));
        }
        let policy_matches = match action {
            Withdrawal::DisableAutoMerge => {
                self.config.merge.mode == MergeMode::AutoMerge
                    && matches!(&live.auto_merge, RequestState::Active(r) if r.method == self.config.merge.strategy)
            }
            Withdrawal::Dequeue => self.config.merge.mode == MergeMode::MergeQueue,
        };
        if !expired
            && current
            && policy_matches
            && self
                .pending_merge_eligible(pr, target.issue, comments)
                .await?
        {
            let evidence = self.read_delivery_evidence().await?;
            if let Some(previous) = &self.delivery
                && evidence
                    .check_dispatch(&self.config, previous, pr, &self.ctx.agent_login)
                    .is_ok()
            {
                return Ok(Continuation::Waiting);
            }
        }
        let outcome = self.withdraw(live, record, action, &receipt).await?;
        self.after_removal(live, record, outcome, expired).await
    }

    async fn after_removal(
        &mut self,
        live: &DeliveryPr,
        record: &DeliveryRecord,
        outcome: Continuation,
        expired: bool,
    ) -> Result<Continuation, AgentError> {
        if !expired {
            return Ok(outcome);
        }
        if outcome == Continuation::Waiting {
            return Ok(Continuation::Human("dispatch_timeout"));
        }
        if outcome != Continuation::Withdrawn {
            return Ok(outcome);
        }
        let t = &record.checkpoint.target;
        let confirmed = self
            .ports
            .github
            .delivery_pr(&t.repo, t.pr, NativeFields::All)
            .await?;
        if !self.same_delivery(live, &confirmed, t).await {
            return Ok(Continuation::Human("request_changed"));
        }
        if confirmed.merged.is_some() {
            return self.confirmed_merge(&confirmed, record).await;
        }
        if !inactive(&confirmed)
            || removal(&confirmed, record, &self.ctx.agent_login, true) != Continuation::Withdrawn
        {
            return Ok(Continuation::Human("withdrawal_unconfirmed"));
        }
        self.handoff_delivery(&confirmed, t, "delivery_timeout",
            "The pending merge exceeded its deadline. GitHub confirmed withdrawal. Inspect the PR before resuming.").await?;
        Ok(Continuation::Human("withdrawn_after_timeout"))
    }

    async fn retire_closed(
        &mut self,
        live: &DeliveryPr,
        t: &DeliveryTarget,
    ) -> Result<(), AgentError> {
        self.handoff_delivery(
            live,
            t,
            "closed_unmerged",
            "The pending PR closed without merging. Resolve the linked issue before resuming.",
        )
        .await?;
        let _ = self
            .record_delivery(&t.checkpoint(DeliveryPhase::Retired))
            .await?;
        self.reconcile_delivery_index(t).await?;
        Ok(())
    }

    async fn handoff_delivery(
        &self,
        live: &DeliveryPr,
        t: &DeliveryTarget,
        reason: &str,
        message: &str,
    ) -> Result<(), AgentError> {
        let issue = self
            .ports
            .github
            .get_issue_uncached(&self.ctx.repo, t.issue)
            .await?;
        if issue.number != t.issue || issue.is_pull_request {
            return Err(AgentError::UnsupportedCapability(
                "unverified delivery issue".into(),
            ));
        }
        if issue.is_open() && !issue.has_any_label(&[LABEL_NEEDS_HUMAN]) {
            self.escalate_pr_to_human(
                t.issue,
                &live.pr,
                StageId::merge(),
                reason,
                message,
                &IssueCreditBudget::new(self.config.limits.max_credits_per_issue, 0.0),
            )
            .await?;
        }
        Ok(())
    }

    fn withdrawal_receipt(
        &self,
        t: &DeliveryTarget,
        comments: &[PrConversationComment],
    ) -> Result<(String, Option<u64>), AgentError> {
        let op = match t.operation {
            DeliveryOperation::AutoMerge => "auto_merge",
            DeliveryOperation::MergeQueue => "merge_queue",
            DeliveryOperation::Update => {
                return Err(AgentError::UnsupportedCapability(
                    "cannot withdraw an update".into(),
                ));
            }
        };
        let key = format!(
            "withdraw:{}:{}:{}:{}:{op}",
            t.pr, t.issue, t.head_sha, t.target_sha
        );
        let line = format_kv_marker("idempotency", CANONICAL_MARKER_VERSION, &[("key", &key)])
            .map_err(|_| AgentError::UnsupportedCapability("invalid withdrawal receipt".into()))?;
        let author = &self.ctx.agent_login;
        let policy = self.config.trusted_actor_policy(author);
        let mut found = None;
        for comment in comments.iter().filter(|c| c.body == line) {
            let actor = comment.to_marker_actor();
            let ctx = MarkerVerificationContext::for_pr_comment(&actor, author, &t.head_sha)
                .with_repo(&t.repo)
                .with_entity_number(t.pr)
                .with_expected_idempotency_key(&key)
                .with_expected_idempotency_target(IdempotencyTarget::new(
                    MarkerSurface::PrComment,
                    t.pr,
                ));
            let verified = extract_verified_markers(&line, MarkerSurface::PrComment, &ctx, &policy);
            if actor.login.eq_ignore_ascii_case(author) && verified.markers.len() == 1 {
                found = Some(comment.id.parse().map_err(|_| {
                    AgentError::UnsupportedCapability("invalid withdrawal receipt ID".into())
                })?);
            }
        }
        Ok((line, found))
    }

    async fn withdraw(
        &mut self,
        live: &DeliveryPr,
        record: &DeliveryRecord,
        action: Withdrawal,
        receipt: &str,
    ) -> Result<Continuation, AgentError> {
        let t = &record.checkpoint.target;
        let gh = &self.ports.github;
        if self.redact(receipt) != receipt || self.ports.runtime.is_shutdown() {
            return Ok(Continuation::Human("withdrawal_not_recorded"));
        }
        let id = gh.record_delivery_comment(&t.repo, t.pr, receipt).await?;
        let comments = gh.get_pr_conversation_comments(&t.repo, t.pr).await?;
        if id.is_none()
            || self.withdrawal_receipt(t, &comments)?.1 != id.map(std::num::NonZeroU64::get)
        {
            return Ok(Continuation::Human("withdrawal_not_recorded"));
        }
        let before = gh.delivery_pr(&t.repo, t.pr, NativeFields::All).await?;
        if !self.same_delivery(live, &before, t).await {
            return Ok(Continuation::Human("request_changed"));
        }
        if before.merged.is_some() {
            return self.confirmed_merge(&before, record).await;
        }
        let trace = self.verify_pr_trace_anchor(&before.pr, None).await;
        let history = discover_delivery(
            &t.repo,
            &before.pr,
            trace.as_ref(),
            &comments,
            &self.config.trusted_actor_policy(&self.ctx.agent_login),
        );
        if history.record.as_ref() != Some(record)
            || before.pr.head_sha != live.pr.head_sha
            || before.pr.base_ref != live.pr.base_ref
            || before.base_sha != live.base_sha
            || before.events != live.events
            || before.queue != live.queue
            || before.auto_merge != live.auto_merge
            || !before.pr.state.eq_ignore_ascii_case("open")
            || self.ports.runtime.is_shutdown()
            || !gh.delivery_retry_after().is_zero()
        {
            return Ok(Continuation::Human("request_changed"));
        }
        let Some(node) = before.pr.node_id.as_deref() else {
            return Ok(Continuation::Human("missing_node"));
        };
        // The response (including transport failure) never establishes removal.
        let result = gh.withdraw_delivery(node, action).await;
        if !gh.delivery_retry_after().is_zero() {
            return Ok(Continuation::Human("withdrawal_unconfirmed"));
        }
        let after = gh.delivery_pr(&t.repo, t.pr, NativeFields::All).await?;
        if self.same_delivery(live, &after, t).await {
            if after.merged.is_some() {
                return self.confirmed_merge(&after, record).await;
            }
            if inactive(&after) && after.events.starts_with(&before.events) {
                return Ok(removal(&after, record, &self.ctx.agent_login, true));
            }
        }
        result?;
        Ok(Continuation::Human("withdrawal_unconfirmed"))
    }

    async fn same_delivery(
        &self,
        live: &DeliveryPr,
        other: &DeliveryPr,
        t: &DeliveryTarget,
    ) -> bool {
        self.own_delivery(other, t.pr)
            && other.pr.node_id == live.pr.node_id
            && self
                .verify_pr_trace_anchor(&other.pr, None)
                .await
                .is_some_and(|trace| trace.issue == t.issue)
    }
}
