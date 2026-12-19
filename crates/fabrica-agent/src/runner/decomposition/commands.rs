use super::{
    AWAITING_APPROVAL, AgentIssue, AgentPortError, CycleOutcome, DecompositionOutput,
    DecompositionVerdict, Event, IssueAgentRunner, LABEL, LABEL_NEEDS_CLARIFICATION,
    LABEL_NEEDS_HUMAN, MarkerEntityType, MarkerSurface, PROPOSAL_PAYLOAD, PendingProposal,
    ReasoningStage, SplitHistory, TriggerSource, comment_actor, fingerprint, issue_hash,
    materialize::ApprovedSplit, verify_release,
};
use crate::runner::CycleError;
use fabrica_core::agent::{LabeledBacklogItem, has_any_label_ci};
use fabrica_core::backlog::{OUTCOME_IN_PROGRESS, ValidBacklogRow};
use fabrica_core::decomposition::{SplitAction, parse_split_commands};
use fabrica_core::marker::{
    MarkerRejection, MarkerRejectionReason, TrustTier, format_decomposition_declined_marker,
};

impl PendingProposal<'_> {
    fn plan(&self, id: &str, current: &str) -> Option<DecompositionOutput> {
        let mut lines = self.comment.body.lines();
        lines.find(|line| *line == PROPOSAL_PAYLOAD)?;
        if !lines.next()?.is_empty() || lines.next()? != "```json" {
            return None;
        }
        let payload = lines.next()?;
        if lines.next()? != "```"
            || fingerprint(payload) != self.hash
            || !id.ends_with(&self.hash[..8])
        {
            return None;
        }
        let mut json: serde_json::Value = serde_json::from_str(payload).ok()?;
        if json.get("issue_hash")? != current {
            return None;
        }
        let plan: DecompositionOutput =
            serde_json::from_value(json.get_mut("plan")?.take()).ok()?;
        (plan.verdict == DecompositionVerdict::Proposed).then_some(plan)
    }
}

impl IssueAgentRunner {
    // A failure between posting and labeling leaves the original Tier 1 claim intact.
    pub(in crate::runner) async fn resume_owned_split(
        &self,
        issue: &AgentIssue,
    ) -> Result<Option<CycleOutcome>, CycleError> {
        if !issue.is_open()
            || issue.is_pull_request
            || issue.has_any_label(&[LABEL_NEEDS_CLARIFICATION, LABEL_NEEDS_HUMAN])
            || issue
                .assignees
                .iter()
                .any(|login| !login.eq_ignore_ascii_case(&self.ctx.agent_login))
        {
            return Ok(None);
        }
        let comments = self
            .ports
            .github
            .get_issue_comments(&self.ctx.repo, issue.number)
            .await
            .map_err(CycleError::read)?;
        if !comments
            .iter()
            .any(|c| c.body.contains("fabrica:decomposition"))
        {
            return Ok(None);
        }
        let policy = self
            .resolve_trusted_actor_policy_for_actors(
                comments
                    .iter()
                    .filter(|c| c.body.contains("fabrica:decomposition"))
                    .map(comment_actor),
            )
            .await;
        let history = self.split_history(issue.number, &comments, &policy);
        Ok(self.recover_handoff(issue, &history, true).await?)
    }

    pub(in crate::runner) async fn poll_splits(
        &mut self,
    ) -> Result<Option<CycleOutcome>, CycleError> {
        let items = self
            .ports
            .backlog
            .list_labeled_backlog_items(
                &self.ctx.repo,
                &self.ctx.backlog_target,
                LABEL_NEEDS_CLARIFICATION,
            )
            .await
            .map_err(CycleError::read)?;
        self.observed_split_approvals
            .retain(|number, _| items.iter().any(|item| item.row.issue_number == *number));
        for item in items {
            if self.pending.issues.contains(&item.row.issue_number) {
                continue;
            }
            if self.ports.runtime.is_shutdown() {
                return Ok(Some(CycleOutcome::Shutdown));
            }
            // At most one handoff or materialization per cycle.
            if let Some(outcome) = self.poll_split(&item).await? {
                return Ok(Some(outcome));
            }
        }
        Ok(None)
    }

    async fn poll_split(
        &mut self,
        item: &LabeledBacklogItem,
    ) -> Result<Option<CycleOutcome>, CycleError> {
        let row = &item.row;
        let number = row.issue_number;
        let repo = &self.ctx.repo;
        let comments = self
            .ports
            .github
            .get_issue_comments(repo, number)
            .await
            .map_err(CycleError::read)?;
        let commands: Vec<_> = comments
            .iter()
            .filter(|c| c.body.contains("/fabrica"))
            .filter_map(|c| {
                let parsed = parse_split_commands(&c.body);
                (!parsed.is_empty()).then_some((c, parsed))
            })
            .collect();
        let owned = row.outcome == OUTCOME_IN_PROGRESS
            && row
                .owner
                .as_deref()
                .is_some_and(|owner| owner.eq_ignore_ascii_case(&self.ctx.agent_login));
        let released = row.owner.is_none() && row.outcome == AWAITING_APPROVAL;
        let recover = owned || (released && has_any_label_ci(&item.labels, &[LABEL]));
        if commands.is_empty() && !recover {
            return Ok(None);
        }
        let policy = self
            .resolve_trusted_actor_policy_for_actors(
                comments
                    .iter()
                    .filter(|c| c.body.contains("fabrica:decomposition"))
                    .map(comment_actor)
                    .chain(commands.iter().map(|(c, _)| comment_actor(c))),
            )
            .await;
        let history = self.split_history(number, &comments, &policy);
        if history.open.is_empty() {
            return Ok(None);
        }
        let issue = self
            .ports
            .github
            .get_issue_uncached(repo, number)
            .await
            .map_err(CycleError::read)?;
        if !issue.is_open()
            || issue.is_pull_request
            || !issue.has_any_label(&[LABEL_NEEDS_CLARIFICATION])
        {
            return Ok(None);
        }
        if recover
            && !issue.has_any_label(&[LABEL_NEEDS_HUMAN])
            && let Some(outcome) = self.recover_handoff(&issue, &history, owned).await?
        {
            return Ok(Some(outcome));
        }
        let current = issue_hash(&issue);
        for (comment, parsed) in commands {
            let command = parsed[0];
            let actor = comment_actor(comment);
            let reject = |reason_code, details: &str| {
                self.emit_marker_rejections(
                    &self.issue_corr(number, None),
                    MarkerEntityType::Issue,
                    Some(number),
                    Some(&comment.id),
                    Some(&actor.login),
                    &[MarkerRejection {
                        marker_kind: match command.action {
                            SplitAction::Approve { .. } => "approve-split",
                            SplitAction::Decline { .. } => "decline-split",
                        }
                        .into(),
                        trust_tier: TrustTier::AuthorizedHuman,
                        surface: MarkerSurface::IssueComment,
                        reason_code,
                        details: details.into(),
                        span: command.span,
                    }],
                );
            };
            if let Err(reason) = policy.verify_authorized_human(&actor) {
                reject(
                    reason,
                    "Split commands require a human collaborator with write permission.",
                );
                continue;
            }
            if parsed.len() != 1 {
                reject(
                    MarkerRejectionReason::DuplicateMarker,
                    "Expected one split command per comment.",
                );
                continue;
            }
            let id = command.proposal_id;
            let Some(proposal) = history.open.get(id).filter(|p| {
                p.matches_issue(&current)
                    && p.comment
                        .created_at
                        .zip(comment.created_at)
                        .is_some_and(|(posted, sent)| posted < sent)
            }) else {
                reject(
                    MarkerRejectionReason::ScopeMismatch,
                    "Split command must follow an active proposal on this issue.",
                );
                continue;
            };
            match command.action {
                SplitAction::Decline { .. } => {
                    self.record_decline(row, &current, id, &actor.login).await?;
                    return Ok(None);
                }
                SplitAction::Approve { overrides } => {
                    // Only the proposing identity can recover its own children. Other
                    // pool runners must not race it with a second set of issues.
                    if !released
                        || issue.has_any_label(&[LABEL_NEEDS_HUMAN])
                        || !policy.is_self(&proposal.comment.author)
                        || proposal.trigger == TriggerSource::ProactiveGrooming
                    {
                        return Ok(None);
                    }
                    let Some(plan) = proposal.plan(id, &current) else {
                        reject(
                            MarkerRejectionReason::ScopeMismatch,
                            "Proposal payload does not match the marker and current issue.",
                        );
                        continue;
                    };
                    let key = fingerprint(&format!("{}:{}", comment.id, comment.body));
                    match plan.resolve_decisions(overrides) {
                        Ok(choices) => {
                            if self.observed_split_approvals.get(&number) != Some(&key) {
                                self.emit_decomposition(
                                    number,
                                    &Event::Approved {
                                        proposal_id: id,
                                        approver: &actor.login,
                                        decision_overrides: &choices,
                                    },
                                );
                                self.observed_split_approvals.insert(number, key);
                            }
                            let split = ApprovedSplit {
                                id,
                                posted: proposal
                                    .comment
                                    .created_at
                                    .expect("checked proposal timestamp"),
                                trigger: proposal.trigger,
                                plan,
                                choices,
                            };
                            let outcome = self
                                .materialize_decomposition(&issue, &split)
                                .await
                                .inspect_err(|error| {
                                    self.report_backlog_error(number, split.trigger, error);
                                })?;
                            self.observed_split_approvals.remove(&number);
                            return Ok(Some(outcome));
                        }
                        Err(error) => {
                            reject(
                                MarkerRejectionReason::MalformedSyntax,
                                "Invalid split decision overrides.",
                            );
                            let reply = format!(
                                "Invalid approval for `{id}` (command `{key}`). {error} Please retry `/fabrica approve-split {id}` with the listed options or omit overrides for recommended defaults."
                            );
                            if !comments.iter().any(|c| {
                                c.body == reply && policy.is_trusted_runner(&comment_actor(c))
                            }) {
                                self.ports
                                    .github
                                    .comment_issue(repo, number, &reply)
                                    .await?;
                            }
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    async fn recover_handoff(
        &self,
        issue: &AgentIssue,
        history: &SplitHistory<'_>,
        owned: bool,
    ) -> Result<Option<CycleOutcome>, AgentPortError> {
        let repo = &self.ctx.repo;
        let number = issue.number;
        let github = &self.ports.github;
        let agent = &self.ctx.agent_login;
        let current = issue_hash(issue);
        let Some((id, proposal, plan)) = history.open.iter().find_map(|(id, proposal)| {
            if !proposal.comment.author.eq_ignore_ascii_case(agent)
                || !proposal.matches_issue(&current)
                || proposal.trigger == TriggerSource::ProactiveGrooming
            {
                return None;
            }
            let plan = proposal.plan(id, &current)?;
            plan.parent_disposition?;
            Some((id, proposal, plan))
        }) else {
            return Ok(None);
        };
        let start = self.ports.runtime.now_utc();
        if owned {
            if !issue.has_any_label(&[LABEL_NEEDS_CLARIFICATION]) {
                let rows = self
                    .ports
                    .backlog
                    .list_owned_backlog_issues(repo, &self.ctx.backlog_target, agent)
                    .await?;
                if !rows.iter().any(|row| row.issue_number == number) {
                    return Ok(None);
                }
                github
                    .add_issue_labels(repo, number, &[LABEL_NEEDS_CLARIFICATION.into()])
                    .await?;
            }
            self.transfer_issue_assignment(number, Some(issue)).await?;
            let mut corr = self.issue_corr(number, None);
            corr.stage = Some(ReasoningStage::Decomposition.into());
            self.ports
                .backlog
                .apply_mutation(
                    repo,
                    &self.ctx.backlog_target,
                    &self.config,
                    &self.proposal_release(number),
                    &corr,
                )
                .await
                .and_then(|status| verify_release(&status))
                .inspect_err(|error| self.report_backlog_error(number, proposal.trigger, error))?;
        }

        // A new request on the same issue must survive cleanup of the previous one.
        if proposal.trigger == TriggerSource::ManualLabel
            && issue.has_any_label(&[LABEL])
            && github
                .latest_label_application(repo, number, LABEL)
                .await?
                .and_then(|application| application.created_at)
                .zip(proposal.comment.created_at)
                .is_some_and(|(applied, posted)| applied <= posted)
        {
            github.remove_issue_label(repo, number, LABEL).await?;
        } else if !owned {
            return Ok(None);
        }
        Ok(Some(self.proposed_outcome(
            number,
            proposal.trigger,
            start,
            id.clone(),
            &plan,
        )))
    }

    async fn record_decline(
        &self,
        item: &ValidBacklogRow,
        issue_hash: &str,
        proposal_id: &str,
        decliner: &str,
    ) -> Result<(), AgentPortError> {
        let corr = self.issue_corr(item.issue_number, None);
        let (_, _, relevant) = self.load_origin_main_guides(&item.subsystems, &[], &corr);
        let adr_hash = self.governing_adr_hash(&item.subsystems, &relevant)?;
        let marker = format_decomposition_declined_marker(
            proposal_id,
            issue_hash,
            &adr_hash,
            decliner,
            self.ports.runtime.now_utc(),
        )
        .map_err(|e| AgentPortError::GitHub(e.to_string()))?;
        self.ports
            .github
            .comment_issue(&self.ctx.repo, item.issue_number, &marker)
            .await?;
        self.emit_decomposition(
            item.issue_number,
            &Event::Declined {
                proposal_id,
                decliner,
                issue_hash,
                adr_hash: &adr_hash,
            },
        );
        Ok(())
    }
}
