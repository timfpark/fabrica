//! Foreground observation only. A held PR is never dispatched from this path.
use super::{IssueAgentRunner, paired_hold::held_issue};
use fabrica_core::agent::{
    AgentPortError, AgentPullRequest, BacklogMutationStatus, HandoffGuard, LABEL_NEEDS_REVIEW,
    extract_pr_linked_issues_without_trace, has_any_label_ci,
};
use fabrica_core::attempt::{PrConversationComment, is_valid_sha40};
use fabrica_core::backlog::{
    BacklogMutation, outcome_ready_for_human_merge, outcome_stale_handoff, parse_backlog_document,
};
use fabrica_core::completion::handoff_summary;
use fabrica_core::config::{LogLevel, MergeMode};
use fabrica_core::convergence::{
    AgentPullRequestDetail, AuthoredPrHold, are_required_approvals_met, authored_pr_hold,
};
use fabrica_core::copilot::BoxFuture;
use fabrica_core::marker::{HoldPurpose, PairedHold};
use fabrica_core::telemetry::{CorrelationContext, LogRecord};
use serde_json::{Map, json};

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Conflict,
    Behind,
    Clean,
}

fn state(detail: &AgentPullRequestDetail) -> Option<State> {
    let status = detail
        .mergeable_state
        .as_deref()?
        .trim()
        .to_ascii_lowercase();
    match (detail.mergeable?, status.as_str()) {
        (false, "dirty" | "conflicting") => Some(State::Conflict),
        (true, "behind") => Some(State::Behind),
        (true, "clean" | "has_hooks" | "blocked") => Some(State::Clean),
        _ => None,
    }
}

struct Handoff<'a> {
    runner: &'a IssueAgentRunner,
    detail: &'a AgentPullRequestDetail,
    issue: u64,
    corr: &'a CorrelationContext,
    state: State,
    pair: PairedHold<'a>,
    purpose: HoldPurpose,
}

impl Handoff<'_> {
    fn title(&self) -> String {
        format!(
            "## Human merge blocked: PR #{} at `{}` (hold {}/{})",
            self.pair.pr, self.pair.head, self.pair.pr_event, self.pair.issue_event
        )
    }

    fn notice(&self) -> String {
        let reason = match self.state {
            State::Conflict => "conflicts with",
            State::Behind => "requires an update from",
            State::Clean => unreachable!("no notification for a clean handoff"),
        };
        let action = if self.purpose == HoldPurpose::ManualOnly {
            "Manual merge only: coordinate repair with the repository owner. Paired release is disabled."
        } else {
            "To authorize Stage 5c repair, a non-author human outside the pool with write access should check both holds and remove only `needs-human` on this PR. The author will verify the paired issue hold before resuming."
        };
        format!(
            "{}\n\nThis head {reason} `{}` (`{}`). Do not approve the obsolete head. {action}\n\nKeep `require-human-merge` and all reviews. Require fresh CI, peer review and human approval on the new head before merge.",
            self.title(),
            self.detail.pr.base_ref,
            self.detail.base_sha
        )
    }

    async fn confirm(&self, notifying: bool) -> Result<bool, AgentPortError> {
        let runner = self.runner;
        let gh = &runner.ports.github;
        let repo = &runner.ctx.repo;
        let pr = &self.detail.pr;
        let comments = gh.get_pr_conversation_comments(repo, pr.number).await?;
        if notifying
            && comments.iter().any(|c| {
                c.author_login.eq_ignore_ascii_case(self.pair.agent)
                    && c.body.lines().next() == Some(self.title().as_str())
            })
        {
            return Ok(false);
        }
        if runner
            .handoff_receipt(pr, self.issue, &comments, self.corr)
            .await?
            != Some((self.pair, self.purpose))
        {
            return Ok(false);
        }
        for other in gh.list_open_prs(repo).await? {
            if other.number != pr.number
                && extract_pr_linked_issues_without_trace(&other, repo).contains(&self.issue)
            {
                return Ok(false);
            }
        }
        if self.state == State::Clean {
            let reviews = gh.get_pr_reviews(repo, pr.number).await?;
            if !are_required_approvals_met(
                self.pair.agent,
                self.detail.head_pusher.as_deref(),
                self.pair.head,
                runner.config.review.required_approvals,
                self.detail.review_decision.as_deref(),
                &reviews,
            ) || runner
                .passing_merge_checks(self.pair.head)
                .await?
                .is_empty()
            {
                return Ok(false);
            }
        }
        let issue = gh.get_issue_uncached(repo, self.issue).await?;
        let live = gh.get_pr_uncached(repo, pr.number).await?;
        Ok(held_issue(&issue, self.issue)
            && live.pr == *pr
            && live.base_sha == self.detail.base_sha
            && live.review_decision == self.detail.review_decision
            && live.head_pusher == self.detail.head_pusher
            && state(&live) == Some(self.state))
    }
}

impl HandoffGuard for Handoff<'_> {
    fn revalidate(&self) -> BoxFuture<'_, Result<bool, AgentPortError>> {
        Box::pin(self.confirm(false))
    }
}

impl IssueAgentRunner {
    async fn handoff_receipt<'a>(
        &'a self,
        pr: &'a AgentPullRequest,
        issue: u64,
        comments: &[PrConversationComment],
        corr: &CorrelationContext,
    ) -> Result<Option<(PairedHold<'a>, HoldPurpose)>, AgentPortError> {
        let [prs, issues] = self.histories(pr.number, issue).await?;
        let (Some((p, prior_pr)), Some((i, prior_issue))) = (prs.split_last(), issues.split_last())
        else {
            return Ok(None);
        };
        let agent = &self.ctx.agent_login;
        if !p.applied
            || !i.applied
            || i.created_at < p.created_at
            || !p.actor.login.eq_ignore_ascii_case(agent)
            || !i.actor.login.eq_ignore_ascii_case(agent)
        {
            return Ok(None);
        }
        let pair = PairedHold {
            pr: pr.number,
            issue,
            head: &pr.head_sha,
            pr_event: p.id,
            issue_event: i.id,
            agent,
        };
        let Some(mut purpose) = self.verified_pair(pair, comments, i.created_at, None, corr) else {
            return Ok(None);
        };
        if purpose == HoldPurpose::Escalation {
            // Before ADR 0038 both uses had the same receipt. Require the preceding
            // author comment to be the exact Stage 6 summary in this label window.
            let mut authored = comments
                .iter()
                .filter(|c| c.author_login.eq_ignore_ascii_case(agent));
            let Some(summary) = authored
                .by_ref()
                .take_while(|c| pair.purpose(&c.body).is_none())
                .last()
            else {
                return Ok(None);
            };
            if summary.created_at > p.created_at
                || [prior_pr.last(), prior_issue.last()]
                    .into_iter()
                    .flatten()
                    .any(|e| e.applied || e.created_at >= summary.created_at)
                || handoff_summary(&summary.body, issue, pr.number)
                    != Some((pair.head, HoldPurpose::HumanMerge))
            {
                return Ok(None);
            }
            purpose = HoldPurpose::HumanMerge;
        }
        Ok(Some((pair, purpose)))
    }

    fn held_candidate(&self, pr: &AgentPullRequest) -> bool {
        !pr.is_fork
            && !pr.is_draft
            && !has_any_label_ci(&pr.labels, &[LABEL_NEEDS_REVIEW])
            && authored_pr_hold(pr, &self.ctx.agent_login, &self.ctx.default_branch)
                == Some(AuthoredPrHold::NeedsHuman)
    }

    pub(super) async fn observe_handoff(&mut self, open: &[AgentPullRequest]) {
        if self.config.merge.mode != MergeMode::Direct
            || self.ctx.backlog_target.issue_number().is_none()
        {
            return;
        }
        let last = self.last_handoff_probe.map_or(0, |(_, number)| number);
        let Some(pr) = open
            .iter()
            .filter(|pr| self.held_candidate(pr))
            .min_by_key(|pr| (pr.number <= last, pr.number))
        else {
            return;
        };
        let now = self.ports.runtime.now_utc();
        if self
            .last_handoff_probe
            .is_some_and(|(at, _)| now - at < chrono::Duration::minutes(1))
        {
            return;
        }
        self.last_handoff_probe = Some((now, pr.number));
        let mut corr = self.pr_corr(None, pr.number, None);
        let result = self.check_handoff(pr, &mut corr).await;
        let (level, fields) = match result {
            Ok(action) => (
                LogLevel::Info,
                Map::from_iter([("action".into(), json!(action))]),
            ),
            Err(err) => (
                LogLevel::Warn,
                Map::from_iter([
                    ("action".into(), json!("deferred")),
                    ("reason".into(), json!(self.redact(&err.to_string()))),
                ]),
            ),
        };
        self.ports.telemetry.emit(LogRecord::new(
            level,
            "pr.handoff_check",
            &corr,
            now,
            fields,
        ));
    }

    async fn check_handoff(
        &self,
        candidate: &AgentPullRequest,
        corr: &mut CorrelationContext,
    ) -> Result<&'static str, AgentPortError> {
        let repo = &self.ctx.repo;
        let gh = &self.ports.github;
        let detail = gh.get_pr_uncached(repo, candidate.number).await?;
        let pr = &detail.pr;
        let Some(issue) = extract_pr_linked_issues_without_trace(pr, repo)
            .first()
            .copied()
        else {
            return Ok("unlinked");
        };
        if !self.held_candidate(pr)
            || pr.number != candidate.number
            || pr.head_sha != candidate.head_sha
            || pr.head_ref != candidate.head_ref
            || !self.unique_link(pr, issue)
            || !is_valid_sha40(&pr.head_sha)
            || !is_valid_sha40(&detail.base_sha)
        {
            return Ok("unverified");
        }
        *corr = self.pr_corr(Some(issue), pr.number, None);
        corr.head_sha = Some(pr.head_sha.clone());
        corr.base_sha = Some(detail.base_sha.clone());
        let Some(merge_state) = state(&detail) else {
            return Ok("unknown");
        };
        let backlog = self
            .ctx
            .backlog_target
            .issue_number()
            .expect("issue backlog");
        let table = gh.get_issue_uncached(repo, backlog).await?;
        let doc = parse_backlog_document(&table.body, Some(repo))
            .map_err(|err| AgentPortError::Backlog(err.to_string()))?;
        let Some((_, _, row)) = doc.find_valid_row(issue) else {
            return Ok("unverified");
        };
        let blocked = row.outcome == outcome_stale_handoff(pr.number);
        if row.owner.is_some()
            || (!blocked && row.outcome != outcome_ready_for_human_merge(pr.number))
        {
            return Ok("unverified");
        }
        let stale = merge_state != State::Clean;
        if !stale && !blocked {
            return Ok("unchanged");
        }
        let comments = gh.get_pr_conversation_comments(repo, pr.number).await?;
        let Some((pair, purpose)) = self.handoff_receipt(pr, issue, &comments, corr).await? else {
            return Ok("unverified");
        };
        let handoff = Handoff {
            runner: self,
            detail: &detail,
            issue,
            corr,
            state: merge_state,
            pair,
            purpose,
        };
        if stale != blocked {
            let mutation = BacklogMutation::ReconcileHandoff {
                issue_number: issue,
                pr_number: pr.number,
                stale,
            };
            let result = self
                .ports
                .backlog
                .apply_handoff_mutation(
                    repo,
                    &self.ctx.backlog_target,
                    &self.config,
                    &mutation,
                    &handoff,
                    corr,
                )
                .await?;
            if !matches!(result, BacklogMutationStatus::Updated { .. }) {
                return Ok("not_updated");
            }
        }
        if stale && handoff.confirm(true).await? {
            gh.comment_issue_once(repo, pr.number, &handoff.notice())
                .await?;
            return Ok("notified");
        }
        Ok(if stale { "unchanged" } else { "recovered" })
    }
}
