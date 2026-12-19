//! ADR 0030: only the foreground author may release an exact pair of label events.
use super::IssueAgentRunner;
use fabrica_core::agent::{
    AgentIssue, AgentPortError, AgentPullRequest, LABEL_NEEDS_CLARIFICATION, LABEL_NEEDS_HUMAN,
    NeedsHumanEvent, extract_pr_linked_issues_without_trace, pr_body_links_issue_authoritatively,
};
use fabrica_core::attempt::{NeedsHumanUnlabelEvent, PrConversationComment};
use fabrica_core::config::LogLevel;
use fabrica_core::marker::{
    HoldPurpose, KnownMarkerKind, MarkerEntityType, MarkerSurface, MarkerVerificationContext,
    PairedHold, extract_verified_markers,
};
use fabrica_core::telemetry::{CorrelationContext, LogRecord};
use serde_json::{Map, json};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HoldKind {
    Peer,
    Author,
    HumanMerge,
    ManualMerge,
}

#[derive(Debug, thiserror::Error)]
enum HoldError {
    #[error("{0}")]
    Evidence(&'static str),
    #[error(transparent)]
    GitHub(#[from] AgentPortError),
}
use HoldError::Evidence;

impl IssueAgentRunner {
    fn hold_event(&self, corr: &CorrelationContext, action: &str, error: Option<&HoldError>) {
        let mut fields = Map::new();
        fields.insert("action".into(), json!(action));
        let level = if let Some(err) = error {
            fields.insert("reason".into(), json!(self.redact(&err.to_string())));
            LogLevel::Warn
        } else {
            LogLevel::Info
        };
        self.ports.telemetry.emit(LogRecord::new(
            level,
            "issue.paired_hold",
            corr,
            self.ports.runtime.now_utc(),
            fields,
        ));
    }

    pub(crate) fn unique_link(&self, pr: &AgentPullRequest, issue: u64) -> bool {
        let linked = extract_pr_linked_issues_without_trace(pr, &self.ctx.repo);
        !pr.is_fork
            && pr.base_ref == self.ctx.default_branch
            && self.ctx.backlog_target.issue_number() != Some(issue)
            && linked.len() == 1
            && linked.contains(&issue)
            && pr.closing_issues.as_deref().map_or_else(
                || pr_body_links_issue_authoritatively(&pr.body, &self.ctx.repo, issue, None),
                |issues| issues == [issue],
            )
    }

    pub(super) async fn histories(
        &self,
        pr: u64,
        issue: u64,
    ) -> Result<[Vec<NeedsHumanEvent>; 2], AgentPortError> {
        let gh = &self.ports.github;
        Ok([
            gh.needs_human_history(&self.ctx.repo, pr).await?,
            gh.needs_human_history(&self.ctx.repo, issue).await?,
        ])
    }

    pub(crate) async fn apply_pr_hold(
        &self,
        pr: &AgentPullRequest,
        corr: &CorrelationContext,
        kind: HoldKind,
    ) -> Result<(), AgentPortError> {
        let repo = &self.ctx.repo;
        let gh = &self.ports.github;
        let labels = [LABEL_NEEDS_HUMAN.to_string()];
        // Evidence is best-effort. Never let a receipt failure prevent an escalation.
        let before = match corr.issue_number {
            Some(issue) if self.unique_link(pr, issue) => {
                Some(self.histories(pr.number, issue).await)
            }
            _ => None,
        };
        gh.add_issue_labels(repo, pr.number, &labels).await?;
        let Some(issue) = corr.issue_number else {
            return Ok(());
        };
        if let Err(err) = gh.add_issue_labels(repo, issue, &labels).await {
            if kind != HoldKind::Peer {
                return Err(err);
            }
            let mut fields = Map::new();
            fields.insert("label".into(), json!(LABEL_NEEDS_HUMAN));
            fields.insert("error".into(), json!(self.redact(&err.to_string())));
            self.ports.telemetry.emit(LogRecord::new(
                LogLevel::Warn,
                "review.issue_label_failed",
                corr,
                self.ports.runtime.now_utc(),
                fields,
            ));
            return Ok(());
        }
        let purpose = match kind {
            HoldKind::ManualMerge => HoldPurpose::ManualOnly,
            HoldKind::HumanMerge => HoldPurpose::HumanMerge,
            HoldKind::Peer | HoldKind::Author => HoldPurpose::Escalation,
        };
        let result = match before {
            Some(Ok(history)) => self.record_pair(pr, issue, &history, purpose).await,
            Some(Err(err)) => Err(err.into()),
            None => Err(Evidence("ambiguous_link")),
        };
        if let Err(err) = result {
            self.hold_event(corr, "not_recorded", Some(&err));
        }
        Ok(())
    }

    async fn record_pair(
        &self,
        pr: &AgentPullRequest,
        issue: u64,
        before: &[Vec<NeedsHumanEvent>; 2],
        purpose: HoldPurpose,
    ) -> Result<(), HoldError> {
        let after = self.histories(pr.number, issue).await?;
        let mut ids = [0; 2];
        for (i, history) in after.iter().enumerate() {
            let Some((event, prior)) = history.split_last() else {
                return Err(Evidence("missing_label_event"));
            };
            if prior != before[i]
                || !event.applied
                || !event
                    .actor
                    .login
                    .eq_ignore_ascii_case(&self.ctx.agent_login)
            {
                return Err(Evidence("preexisting_or_changed_hold"));
            }
            ids[i] = event.id;
        }
        let receipt = PairedHold {
            pr: pr.number,
            issue,
            head: &pr.head_sha,
            pr_event: ids[0],
            issue_event: ids[1],
            agent: &self.ctx.agent_login,
        }
        .comment_for(purpose)
        .map_err(|_| Evidence("invalid_receipt"))?;
        self.ports
            .github
            .comment_issue(&self.ctx.repo, pr.number, &receipt)
            .await?;
        Ok(())
    }

    pub(super) async fn reconcile_linked_hold(
        &self,
        pr: &AgentPullRequest,
        issue: u64,
        open_prs: &[AgentPullRequest],
    ) -> Result<Option<AgentIssue>, AgentPortError> {
        let target = self
            .ports
            .github
            .get_issue_uncached(&self.ctx.repo, issue)
            .await?;
        if !target.has_any_label(&[LABEL_NEEDS_HUMAN]) {
            return Ok(Self::can_advance_linked_issue(&target, issue).then_some(target));
        }
        let mut corr = self.pr_corr(Some(issue), pr.number, None);
        corr.head_sha = Some(self.redact(&pr.head_sha));
        let result = if held_issue(&target, issue) && self.unique_link(pr, issue) {
            self.release_linked_hold(pr, issue, open_prs, &corr).await
        } else {
            Err(Evidence("ineligible_issue_or_link"))
        };
        match result {
            Ok(updated) => {
                self.hold_event(&corr, "released", None);
                Ok(Some(updated))
            }
            Err(err) => {
                self.hold_event(&corr, "held", Some(&err));
                Ok(None)
            }
        }
    }

    async fn release_linked_hold(
        &self,
        pr: &AgentPullRequest,
        issue: u64,
        open_prs: &[AgentPullRequest],
        corr: &CorrelationContext,
    ) -> Result<AgentIssue, HoldError> {
        let gh = &self.ports.github;
        let repo = &self.ctx.repo;
        for other in open_prs.iter().filter(|other| other.number != pr.number) {
            if self.pr_links_issue_verified(other, issue, None).await {
                return Err(Evidence("multiple_linked_prs"));
            }
        }
        let history = self.histories(pr.number, issue).await?;
        let [.., applied, release] = history[0].as_slice() else {
            return Err(Evidence("missing_pr_release"));
        };
        let Some(hold) = history[1].last() else {
            return Err(Evidence("missing_issue_hold"));
        };
        if !applied.applied
            || release.applied
            || !hold.applied
            || !hold.actor.login.eq_ignore_ascii_case(&applied.actor.login)
            || hold.created_at < applied.created_at
            || release.created_at <= hold.created_at
        {
            return Err(Evidence("unmatched_label_events"));
        }
        let policy = self.config.trusted_actor_policy(&self.ctx.agent_login);
        let pair = PairedHold {
            pr: pr.number,
            issue,
            head: &pr.head_sha,
            pr_event: applied.id,
            issue_event: hold.id,
            agent: &hold.actor.login,
        };
        let comments = gh.get_pr_conversation_comments(repo, pr.number).await?;
        let receipt = self.verified_pair(
            pair,
            &comments,
            hold.created_at,
            Some(release.created_at),
            corr,
        );
        if !matches!(
            receipt,
            Some(HoldPurpose::Escalation | HoldPurpose::HumanMerge)
        ) {
            return Err(Evidence("missing_or_ambiguous_receipt"));
        }
        let reset = NeedsHumanUnlabelEvent {
            label: LABEL_NEEDS_HUMAN.into(),
            actor_login: release.actor.login.clone(),
            actor_has_write_permission: gh
                .user_has_write_permission(repo, &release.actor.login)
                .await?,
            created_at: release.created_at,
        };
        if release.actor.is_bot || !reset.is_authorized_reset(&self.ctx.agent_login, &policy) {
            return Err(Evidence("unauthorized_release"));
        }
        let live = gh.get_pr_uncached(repo, pr.number).await?.pr;
        if live.number != pr.number
            || live.head_sha != pr.head_sha
            || live.head_ref != pr.head_ref
            || !self.can_advance_owned_pr(&live)
            || !self.unique_link(&live, issue)
            || !self.pr_links_issue_verified(&live, issue, None).await
            || !held_issue(&gh.get_issue_uncached(repo, issue).await?, issue)
            || history != self.histories(pr.number, issue).await?
        {
            return Err(Evidence("state_changed"));
        }
        gh.remove_issue_label(repo, issue, LABEL_NEEDS_HUMAN)
            .await?;
        let updated = gh.get_issue_uncached(repo, issue).await?;
        if !Self::can_advance_linked_issue(&updated, issue)
            || updated.has_any_label(&[LABEL_NEEDS_CLARIFICATION])
        {
            return Err(Evidence("release_not_confirmed"));
        }
        Ok(updated)
    }

    pub(super) fn verified_pair(
        &self,
        pair: PairedHold<'_>,
        comments: &[PrConversationComment],
        applied: chrono::DateTime<chrono::Utc>,
        released: Option<chrono::DateTime<chrono::Utc>>,
        corr: &CorrelationContext,
    ) -> Option<HoldPurpose> {
        let policy = self.config.trusted_actor_policy(&self.ctx.agent_login);
        let mut purpose = None;
        for comment in comments {
            if !comment.body.contains("fabrica:paired-hold") {
                continue;
            }
            let actor = comment.to_marker_actor();
            let mut ctx =
                MarkerVerificationContext::for_pr_comment(&actor, &self.ctx.agent_login, pair.head);
            ctx.paired_hold = Some(pair);
            let result =
                extract_verified_markers(&comment.body, MarkerSurface::PrComment, &ctx, &policy);
            self.emit_marker_rejections(
                corr,
                MarkerEntityType::Pr,
                Some(pair.pr),
                Some(&comment.id),
                Some(&comment.author_login),
                &result.rejections,
            );
            if comment.created_at >= applied
                && released.is_none_or(|end| comment.created_at < end)
                && result
                    .markers
                    .iter()
                    .any(|m| m.known_kind == KnownMarkerKind::PairedHold)
            {
                if purpose.is_some() {
                    return None;
                }
                purpose = pair.purpose(&comment.body);
            }
        }
        purpose
    }
}

pub(super) fn held_issue(issue: &AgentIssue, number: u64) -> bool {
    issue.number == number
        && issue.is_open()
        && !issue.is_pull_request
        && issue.has_any_label(&[LABEL_NEEDS_HUMAN])
        && !issue.has_any_label(&[LABEL_NEEDS_CLARIFICATION])
}
