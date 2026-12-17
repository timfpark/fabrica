use super::{
    AgentPortError, DecompositionOutput, DecompositionVerdict, Event, IssueAgentRunner,
    LABEL_NEEDS_CLARIFICATION, MarkerEntityType, MarkerSurface, PROPOSAL_PAYLOAD, PendingProposal,
    comment_actor, fingerprint, issue_hash,
};
use fabrica_core::agent::EligibleBacklogItem;
use fabrica_core::decomposition::{SplitAction, parse_split_commands};
use fabrica_core::marker::{
    MarkerRejection, MarkerRejectionReason, TrustTier, format_decomposition_declined_marker,
};
use std::collections::BTreeMap;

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
    pub(in crate::runner) async fn poll_split_commands(&mut self) -> Result<(), AgentPortError> {
        let items = self
            .ports
            .backlog
            .list_labeled_backlog_items(
                &self.ctx.repo,
                &self.ctx.backlog_target,
                LABEL_NEEDS_CLARIFICATION,
            )
            .await?;
        let mut pending = BTreeMap::new();
        for item in items {
            if self.ports.runtime.is_shutdown() {
                return Ok(());
            }
            if let Some(approval) = self.check_split_commands(&item).await? {
                pending.insert(item.issue_number, approval);
            }
        }
        self.observed_split_approvals = pending;
        Ok(())
    }

    async fn check_split_commands(
        &self,
        item: &EligibleBacklogItem,
    ) -> Result<Option<String>, AgentPortError> {
        let number = item.issue_number;
        let repo = &self.ctx.repo;
        let comments = self.ports.github.get_issue_comments(repo, number).await?;
        let commands: Vec<_> = comments
            .iter()
            .filter(|c| c.body.contains("/fabrica"))
            .filter_map(|c| {
                let parsed = parse_split_commands(&c.body);
                (!parsed.is_empty()).then_some((c, parsed))
            })
            .collect();
        if commands.is_empty() {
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
        let issue = self.ports.github.get_issue_uncached(repo, number).await?;
        if !issue.is_open()
            || issue.is_pull_request
            || !issue.has_any_label(&[LABEL_NEEDS_CLARIFICATION])
        {
            return Ok(None);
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
                    self.record_decline(item, &current, id, &actor.login)
                        .await?;
                    return Ok(None);
                }
                SplitAction::Approve { overrides } => {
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
                            }
                            return Ok(Some(key));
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

    async fn record_decline(
        &self,
        item: &EligibleBacklogItem,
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
