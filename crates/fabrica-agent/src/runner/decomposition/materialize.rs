use super::{
    AgentIssue, AgentPortError, BacklogMutation, BacklogMutationStatus, CycleOutcome,
    DecompositionOutput, DecompositionRequest, DeliverySurface, Event, Failure, IssueAgentRunner,
    KnownMarkerKind, LABEL, LABEL_NEEDS_CLARIFICATION, MarkerEntityType, MarkerSurface,
    MarkerVerificationContext, ParentDisposition, ReasoningStage, TriggerSource,
    TrustedActorPolicy, cell, extract_verified_markers, issue_actor,
};
use chrono::{DateTime, Utc};
use fabrica_core::agent::{IssueLinkMutation, LABEL_REQUIRE_HUMAN_MERGE};
use fabrica_core::backlog::{
    DependencySource, NewBacklogRow, OUTCOME_BLOCKED_ON_PREREQUISITES,
    OUTCOME_READY_FOR_IMPLEMENTATION, ParentDisposition as BacklogDisposition,
};
use fabrica_core::decomposition::ChildStory;
use fabrica_core::marker::{
    CANONICAL_MARKER_VERSION, extract_markers, format_kv_marker, format_lineage_marker,
};
use std::collections::BTreeMap;
use std::fmt::Write as _;

pub(super) struct ApprovedSplit<'a> {
    pub id: &'a str,
    pub posted: DateTime<Utc>,
    pub trigger: TriggerSource,
    pub plan: DecompositionOutput,
    pub choices: BTreeMap<String, String>,
}

impl ApprovedSplit<'_> {
    fn disposition(&self) -> ParentDisposition {
        self.plan.parent_disposition.expect("validated disposition")
    }

    fn decisions(&self) -> String {
        let mut text = String::from("## Decided design choices\n");
        if self.choices.is_empty() {
            text.push_str("\nNone.\n");
        }
        for decision in &self.plan.open_design_decisions {
            let selected = &self.choices[&decision.decision_id];
            let option = decision
                .options
                .iter()
                .find(|o| o.id == *selected)
                .expect("validated choice");
            writeln!(
                text,
                "\n- {}: {} = {} ({}): {}",
                decision.decision_id,
                cell(&decision.question),
                cell(selected),
                cell(&option.label),
                cell(&option.summary)
            )
            .unwrap();
        }
        text
    }

    fn completion_note(
        &self,
        numbers: &BTreeMap<&str, u64>,
        decisions: &str,
        rewritten: &[u64],
    ) -> String {
        let mut note = format!("## Applied split `{}`\n\n", self.id);
        match self.disposition() {
            ParentDisposition::ReplaceWithChildren => {
                note.push_str("This issue is superseded by the following children:\n\n");
            }
            ParentDisposition::RescopeParent => {
                writeln!(note, "Narrowed scope: {}\n\nThe following work now belongs to the children, not this issue:\n",
                    cell(&self.plan.rationale)).unwrap();
            }
        }
        for child in &self.plan.children {
            writeln!(
                note,
                "- #{}: {}",
                numbers[child.local_id.as_str()],
                cell(&child.scope_summary)
            )
            .unwrap();
        }
        writeln!(
            note,
            "\n{decisions}\nRewritten downstream issues: {}.",
            issue_refs(rewritten)
        )
        .unwrap();
        note
    }
}

fn child_body(
    child: &ChildStory,
    parent: u64,
    key: &str,
    lineage: &str,
    decisions: &str,
) -> Result<String, AgentPortError> {
    let marker = format_kv_marker("idempotency", CANONICAL_MARKER_VERSION, &[("key", key)])
        .map_err(|e| AgentPortError::Backlog(e.to_string()))?;
    let body = format!(
        "{}\n\n{decisions}\nParent: #{parent}\n\n{marker}\n{lineage}",
        child.body_markdown.trim_end()
    );
    // An unterminated fence or injected control marker must not hide or
    // change the recovery key on the next attempt.
    let parsed = extract_markers(&body, MarkerSurface::IssueBody);
    if !matches!(&parsed.markers[..], [id, ancestry]
        if id.known_kind == KnownMarkerKind::Idempotency && id.field("key") == Some(key)
            && ancestry.known_kind == KnownMarkerKind::Lineage)
    {
        return Err(AgentPortError::Backlog(format!(
            "Invalid marker footer for {}",
            child.local_id
        )));
    }
    Ok(body)
}

fn resolve(ids: &[String], numbers: &BTreeMap<&str, u64>) -> Result<Vec<u64>, AgentPortError> {
    ids.iter()
        .map(|id| {
            numbers.get(id.as_str()).copied().ok_or_else(|| {
                AgentPortError::Backlog(format!("Unresolved decomposition child {id}"))
            })
        })
        .collect()
}

fn outcome(blocked: bool) -> String {
    if blocked {
        OUTCOME_BLOCKED_ON_PREREQUISITES
    } else {
        OUTCOME_READY_FOR_IMPLEMENTATION
    }
    .into()
}

fn issue_refs(issues: &[u64]) -> String {
    if issues.is_empty() {
        return "None".into();
    }
    issues
        .iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl IssueAgentRunner {
    pub(super) async fn materialize_decomposition(
        &self,
        parent: &AgentIssue,
        split: &ApprovedSplit<'_>,
    ) -> Result<CycleOutcome, AgentPortError> {
        let started = self.ports.runtime.now_utc();
        let number = parent.number;
        let repo = &self.ctx.repo;
        let target = &self.ctx.backlog_target;
        let request = DecompositionRequest {
            issue_number: number,
            trigger_source: split.trigger,
            delivery_surface: DeliverySurface::ParentIssueComment,
            seed_rationale: None,
            seed_subtasks: vec![],
            backlog_snapshot: self.ports.backlog.prerequisite_edges(repo, target).await?,
            config: self.config.decomposition.clone(),
        };
        let parent_deps = request
            .backlog_snapshot
            .get(&number)
            .ok_or_else(|| AgentPortError::Backlog(format!("Missing parent #{number}")))?;
        let ordered = split
            .plan
            .ordered_children(&request)
            .map_err(AgentPortError::Backlog)?;
        let (depth, root) = self.split_ancestry(parent).await?;
        if depth >= request.config.max_depth {
            return Err(AgentPortError::Backlog(
                "Maximum decomposition depth reached".into(),
            ));
        }
        let lineage = format_lineage_marker(number, root, depth + 1)
            .map_err(|e| AgentPortError::Backlog(e.to_string()))?;
        let decisions = split.decisions();
        let candidates = self
            .ports
            .github
            .list_decomposition_candidates(repo, split.posted)
            .await?;
        let mut numbers = BTreeMap::new();
        let mut children = Vec::new();
        let types = &self.config.backlog.issue_types;
        let issue_type = parent
            .issue_type
            .as_deref()
            .filter(|_| types.enabled && types.inherit_on_decompose);
        let mut database_ids = BTreeMap::new();
        if let Some(id) = parent.database_id {
            database_ids.insert(number, id);
        }
        for child in ordered {
            let key = format!("decompose:{number}:{}:{}", split.id, child.local_id);
            let mut prerequisites = child.depends_on_existing.clone();
            prerequisites.extend(resolve(&child.depends_on_local, &numbers)?);
            let (issue_number, database_id) = if let Some(existing) =
                self.recover_child(number, split.trigger, &key, &candidates)
            {
                (existing.number, existing.database_id)
            } else {
                let body = child_body(child, number, &key, &lineage, &decisions)?;
                let labels: Vec<_> = child
                    .requires_human_merge
                    .then(|| LABEL_REQUIRE_HUMAN_MERGE.to_owned())
                    .into_iter()
                    .collect();
                let created = self
                    .ports
                    .github
                    .create_decomposition_child(repo, &child.title, &body, &labels, issue_type)
                    .await?;
                (created.number, created.database_id)
            };
            if let Some(id) = database_id {
                database_ids.insert(issue_number, id);
            }
            numbers.insert(child.local_id.as_str(), issue_number);
            children.push(NewBacklogRow {
                issue_number,
                title: child.title.clone(),
                subsystems: child.subsystems.clone(),
                outcome: outcome(!prerequisites.is_empty()),
                prerequisites,
            });
        }
        let disposition = split.disposition();
        let mut downstream = BTreeMap::new();
        for rewrite in &split.plan.downstream_prerequisite_rewrites {
            let mut refs: Vec<_> = rewrite.keep_parent.then_some(number).into_iter().collect();
            refs.extend(resolve(&rewrite.replace_parent_with_local, &numbers)?);
            downstream.insert(rewrite.downstream_issue, refs);
        }
        let child_issues: Vec<_> = children.iter().map(|c| c.issue_number).collect();
        let rewritten: Vec<_> = downstream.keys().copied().collect();
        let backlog_disposition = match disposition {
            ParentDisposition::ReplaceWithChildren => BacklogDisposition::ReplaceWithChildren,
            ParentDisposition::RescopeParent => {
                let child_prerequisites = resolve(&split.plan.parent_depends_on_local, &numbers)?;
                BacklogDisposition::RescopeParent {
                    outcome: outcome(!parent_deps.is_empty() || !child_prerequisites.is_empty()),
                    child_prerequisites,
                }
            }
        };
        // Keep the approval discoverable until all idempotent links have succeeded.
        self.write_split_links(
            number,
            &children,
            &backlog_disposition,
            &downstream,
            database_ids,
        )
        .await?;
        let mutation = BacklogMutation::Decompose {
            issue_number: number,
            agent: self.ctx.agent_login.clone(),
            children,
            disposition: backlog_disposition,
            downstream,
        };
        let mut corr = self.issue_corr(number, None);
        corr.stage = Some(ReasoningStage::Decomposition.into());
        let status = self
            .ports
            .backlog
            .apply_mutation(repo, target, &self.config, &mutation, &corr)
            .await?;
        if !matches!(status, BacklogMutationStatus::Updated { .. }) {
            return Err(AgentPortError::Backlog(format!(
                "Decomposition aborted: {status:?}"
            )));
        }

        let note = split.completion_note(&numbers, &decisions, &rewritten);
        self.finalize_parent(parent, disposition, &note).await?;
        self.emit_decomposition(
            number,
            &Event::Materialized {
                proposal_id: split.id,
                child_issues: &child_issues,
                rewritten_downstream_issues: &rewritten,
                parent_disposition: disposition,
                duration_ms: (self.ports.runtime.now_utc() - started)
                    .num_milliseconds()
                    .unsigned_abs(),
            },
        );
        Ok(CycleOutcome::DecompositionMaterialized {
            issue_number: number,
            proposal_id: split.id.into(),
        })
    }

    async fn write_split_links(
        &self,
        parent: u64,
        children: &[NewBacklogRow],
        disposition: &BacklogDisposition,
        downstream: &BTreeMap<u64, Vec<u64>>,
        mut database_ids: BTreeMap<u64, u64>,
    ) -> Result<(), AgentPortError> {
        let repo = &self.ctx.repo;
        let github = &self.ports.github;
        if self.config.decomposition.native_sub_issues {
            for child in children {
                let child_id = self
                    .split_database_id(child.issue_number, &mut database_ids)
                    .await?;
                github
                    .apply_issue_link(repo, IssueLinkMutation::AddSubIssue { parent, child_id })
                    .await?;
            }
        }
        if self.config.backlog.dependency_source == DependencySource::Table {
            return Ok(());
        }

        // Never drop a downstream guard before every replacement is in place.
        for (&issue, blockers) in downstream {
            self.add_split_blockers(issue, blockers, &mut database_ids)
                .await?;
        }
        // A rescoped parent may now depend on a child that depends on this downstream issue.
        for (&issue, blockers) in downstream {
            if !blockers.contains(&parent) {
                let blocker_id = self.split_database_id(parent, &mut database_ids).await?;
                github
                    .apply_issue_link(
                        repo,
                        IssueLinkMutation::RemoveBlockedBy { issue, blocker_id },
                    )
                    .await?;
            }
        }
        for child in children {
            self.add_split_blockers(child.issue_number, &child.prerequisites, &mut database_ids)
                .await?;
        }
        if let BacklogDisposition::RescopeParent {
            child_prerequisites,
            ..
        } = disposition
        {
            self.add_split_blockers(parent, child_prerequisites, &mut database_ids)
                .await?;
        }
        Ok(())
    }

    async fn add_split_blockers(
        &self,
        issue: u64,
        blockers: &[u64],
        database_ids: &mut BTreeMap<u64, u64>,
    ) -> Result<(), AgentPortError> {
        for &blocker in blockers {
            let blocker_id = self.split_database_id(blocker, database_ids).await?;
            self.ports
                .github
                .apply_issue_link(
                    &self.ctx.repo,
                    IssueLinkMutation::AddBlockedBy { issue, blocker_id },
                )
                .await?;
        }
        Ok(())
    }

    async fn split_database_id(
        &self,
        number: u64,
        ids: &mut BTreeMap<u64, u64>,
    ) -> Result<u64, AgentPortError> {
        if let Some(&id) = ids.get(&number).filter(|&&id| id != 0) {
            return Ok(id);
        }
        let issue = self
            .ports
            .github
            .get_issue_uncached(&self.ctx.repo, number)
            .await?;
        let id = issue
            .database_id
            .filter(|&id| id != 0 && issue.number == number && !issue.is_pull_request)
            .ok_or_else(|| {
                AgentPortError::GitHub(format!("Missing issue database ID for #{number}"))
            })?;
        ids.insert(number, id);
        Ok(id)
    }

    async fn finalize_parent(
        &self,
        parent: &AgentIssue,
        disposition: ParentDisposition,
        note: &str,
    ) -> Result<(), AgentPortError> {
        let repo = &self.ctx.repo;
        let number = parent.number;
        let github = &self.ports.github;
        github.comment_issue(repo, number, note).await?;
        for label in [LABEL, LABEL_NEEDS_CLARIFICATION] {
            if parent.has_any_label(&[label]) {
                github.remove_issue_label(repo, number, label).await?;
            }
        }
        if disposition == ParentDisposition::ReplaceWithChildren {
            let policy = self.config.trusted_actor_policy(&self.ctx.agent_login);
            let agents: Vec<_> = parent
                .assignees
                .iter()
                .filter(|a| policy.is_in_trusted_pool(a))
                .cloned()
                .collect();
            if !agents.is_empty() {
                github.remove_issue_assignees(repo, number, &agents).await?;
            }
            github.close_superseded_issue(repo, number).await?;
        }
        Ok(())
    }

    fn recover_child<'a>(
        &self,
        parent: u64,
        trigger: TriggerSource,
        key: &str,
        candidates: &'a [AgentIssue],
    ) -> Option<&'a AgentIssue> {
        // The normal Tier 1 pool is deliberately too broad for child reuse.
        let own = TrustedActorPolicy::new(&self.ctx.agent_login, [] as [&str; 0]);
        let mut found = None;
        for issue in candidates
            .iter()
            .filter(|i| !i.is_pull_request && i.body.contains(key))
        {
            let surface = MarkerSurface::IssueBody;
            if !extract_markers(&issue.body, surface)
                .markers
                .iter()
                .any(|m| {
                    m.known_kind == KnownMarkerKind::Idempotency && m.field("key") == Some(key)
                })
            {
                continue;
            }
            let actor = issue_actor(issue);
            let verified = extract_verified_markers(
                &issue.body,
                surface,
                &MarkerVerificationContext::for_issue_body(&actor, issue.number)
                    .with_expected_idempotency_key(key),
                &own,
            );
            self.emit_marker_rejections(
                &self.issue_corr(parent, None),
                MarkerEntityType::Issue,
                Some(issue.number),
                None,
                Some(&actor.login),
                &verified.rejections,
            );
            if verified
                .markers
                .iter()
                .any(|m| m.known_kind == KnownMarkerKind::Idempotency)
            {
                if found.is_none_or(|previous: &AgentIssue| issue.number < previous.number) {
                    found = Some(issue);
                }
            } else {
                self.emit_decomposition(
                    parent,
                    &Event::Failed {
                        trigger_source: trigger,
                        reason_code: Failure::IdempotencyMarkerUntrusted,
                        details: &format!(
                            "Ignoring untrusted idempotency marker on issue #{}",
                            issue.number
                        ),
                    },
                );
            }
        }
        found
    }
}
