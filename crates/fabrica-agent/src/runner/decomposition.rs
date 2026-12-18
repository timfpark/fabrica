pub(super) use super::planning::fingerprint;
use super::planning::{PlanningSnapshot, SplitPlanner, emit};
use super::{
    AgentError, AgentIssue, AgentPortError, BacklogMutation, BacklogMutationStatus, CommentEntry,
    CycleOutcome, IssueAgentRunner, IssueCreditBudget, LABEL_NEEDS_CLARIFICATION,
    LABEL_NEEDS_HUMAN, MarkerActor, MarkerEntityType, PromptContext, ReasoningStage,
};
use fabrica_core::agent::{AgentIssueComment, LabelApplication};
use fabrica_core::config::DecompositionMode;
use fabrica_core::copilot::BoxFuture;
use fabrica_core::decomposition::{
    DecompositionInput, DecompositionOutput, DecompositionPlanner, DecompositionProposal,
    DecompositionRequest, DecompositionStop as Stop, DecompositionVerdict, DeliverySurface,
    ParentDisposition, TriggerSource,
};
use fabrica_core::marker::{
    ActorUserType, KnownMarkerKind, MarkerSurface, MarkerVerificationContext, TrustedActorPolicy,
    extract_verified_markers, format_decomposition_marker,
};
use fabrica_core::output::{ReadinessOutput, ReadinessVerdict};
use fabrica_core::prompt::AdrSummaryEntry;
use fabrica_core::telemetry::{
    DecompositionEvent as Event, DecompositionFailure as Failure, DecompositionSkip as Skip,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt::Write as _;

mod commands;
mod materialize;

pub(super) const LABEL: &str = "needs-decomposition";
const AWAITING_APPROVAL: &str = "Decomposition proposed; awaiting human approval";
const PROPOSAL_PAYLOAD: &str = "<details><summary>Full proposal</summary>";

struct PendingProposal<'a> {
    comment: &'a AgentIssueComment,
    hash: String,
    trigger: TriggerSource,
}

impl PendingProposal<'_> {
    fn matches_issue(&self, current: &str) -> bool {
        self.comment
            .body
            .lines()
            .nth(1)
            .and_then(|line| line.strip_prefix("Issue fingerprint: "))
            .is_none_or(|hash| hash == current)
    }
}

#[derive(Default)]
struct SplitHistory<'a> {
    open: BTreeMap<String, PendingProposal<'a>>,
    count: usize,
    last_decline: Option<(String, String)>,
}

fn comment_actor(comment: &AgentIssueComment) -> MarkerActor {
    let mut actor = MarkerActor::new(&comment.author);
    actor.user_type = comment.author_user_type;
    actor
}

fn issue_actor(issue: &AgentIssue) -> MarkerActor {
    let mut author = MarkerActor::new(issue.author.as_ref().map_or("", |a| a.login.as_str()));
    author.user_type = issue.author_user_type;
    author
}

fn issue_hash(issue: &AgentIssue) -> String {
    fingerprint(&format!(
        "{}\n{}",
        issue.title.trim(),
        issue.body.replace("\r\n", "\n").trim()
    ))
}

impl IssueAgentRunner {
    pub fn decomposition_planner(&self) -> impl DecompositionPlanner + '_ {
        PlanningRuntime(self)
    }

    fn governing_adr_hash(
        &self,
        subsystems: &[String],
        relevant_adrs: &[AdrSummaryEntry],
    ) -> Result<String, AgentPortError> {
        let blobs = self.ports.git.origin_adr_blobs()?;
        let governing: Vec<_> = blobs
            .iter()
            .filter(|(path, _)| {
                if subsystems.is_empty() {
                    *path == "docs/adrs/README.md"
                } else {
                    relevant_adrs
                        .iter()
                        .any(|entry| entry.matches_scope && entry.path == **path)
                }
            })
            .collect();
        Ok(fingerprint(&json!(governing).to_string()))
    }

    fn emit_decomposition(&self, issue: u64, event: &Event<'_>) {
        emit(&self.stages(), &self.base_corr(), issue, event);
    }

    fn report_backlog_error(&self, number: u64, trigger: TriggerSource, error: &AgentPortError) {
        if matches!(error, AgentPortError::Backlog(_)) {
            self.emit_decomposition(
                number,
                &Event::Failed {
                    trigger_source: trigger,
                    reason_code: Failure::BacklogError,
                    details: &error.to_string(),
                },
            );
        }
    }

    pub(super) async fn decompose_issue(
        &self,
        issue: &AgentIssue,
        subsystems: &[String],
        seed: Option<&ReadinessOutput>,
        issue_budget: &mut IssueCreditBudget,
    ) -> Result<CycleOutcome, AgentError> {
        let trigger = if seed.is_some() {
            TriggerSource::Stage2TooComplex
        } else {
            TriggerSource::ManualLabel
        };
        let start = self.ports.runtime.now_utc();
        let input = DecompositionInput {
            issue,
            subsystems,
            trigger_source: trigger,
            delivery_surface: DeliverySurface::ParentIssueComment,
            seed,
        };
        let result = self.decomposition_planner().plan(input, issue_budget).await;
        self.finish_decomposition(issue, trigger, start, result)
            .await
            .inspect_err(|error| {
                if let AgentError::Port(error) = error {
                    self.report_backlog_error(issue.number, trigger, error);
                }
            })
    }

    async fn finish_decomposition(
        &self,
        issue: &AgentIssue,
        trigger: TriggerSource,
        start: chrono::DateTime<chrono::Utc>,
        result: Result<DecompositionProposal, Stop>,
    ) -> Result<CycleOutcome, AgentError> {
        let number = issue.number;
        let mut corr = self.issue_corr(number, None);
        corr.stage = Some(ReasoningStage::Decomposition.into());
        let result = result.and_then(|proposal| {
            let comment = render_parent_comment(&proposal)?;
            Ok((proposal, comment))
        });
        let (proposal, comment, label, mutation) = match result {
            Ok((proposal, comment)) => (
                Some(proposal),
                Some(comment),
                LABEL_NEEDS_CLARIFICATION,
                self.proposal_release(number),
            ),
            Err(stop) => {
                let human = matches!(stop, Stop::Skip(Skip::MaxProposalsReached, _));
                let open = matches!(stop, Stop::Skip(Skip::AlreadyProposed, _));
                let detail = match stop {
                    Stop::Skip(reason_code, detail) => {
                        self.emit_decomposition(
                            number,
                            &Event::Skipped {
                                trigger_source: trigger,
                                reason_code,
                            },
                        );
                        detail
                    }
                    Stop::Failure(reason_code, detail) => {
                        self.emit_decomposition(
                            number,
                            &Event::Failed {
                                trigger_source: trigger,
                                reason_code,
                                details: &detail,
                            },
                        );
                        detail
                    }
                    Stop::Clarify(detail) => detail,
                    Stop::Cancelled => return Ok(CycleOutcome::Shutdown),
                    Stop::Stale => return Ok(CycleOutcome::Idle),
                    Stop::Port(error) => return Err(error.into()),
                    Stop::Closed { completed } => {
                        self.release_closed_parent(number, completed, &corr).await?;
                        return Ok(CycleOutcome::Idle);
                    }
                };
                let comment = (!open).then(|| {
                    self.redact(&format!(
                        "## Decomposition needs human review\n\n{}",
                        cell(&detail)
                    ))
                });
                let (label, mutation) = if human {
                    (
                        LABEL_NEEDS_HUMAN,
                        BacklogMutation::escalate_needs_human(number, &self.ctx.agent_login),
                    )
                } else if open {
                    (LABEL_NEEDS_CLARIFICATION, self.proposal_release(number))
                } else {
                    (
                        LABEL_NEEDS_CLARIFICATION,
                        BacklogMutation::release_needs_clarification(number, &self.ctx.agent_login),
                    )
                };
                (None, comment, label, mutation)
            }
        };
        let live = self
            .ports
            .github
            .get_issue_uncached(&self.ctx.repo, number)
            .await?;
        if !live.is_open() {
            self.release_closed_parent(number, live.is_closed_completed(), &corr)
                .await?;
            return Ok(CycleOutcome::Idle);
        }
        if !self.owns_split(&live).await?
            || live.title != issue.title
            || live.body != issue.body
            || (trigger == TriggerSource::ManualLabel && !live.has_any_label(&[LABEL]))
        {
            return Ok(CycleOutcome::Idle);
        }
        if self.ports.runtime.is_shutdown() {
            return Ok(CycleOutcome::Shutdown);
        }
        let status = self
            .handoff_issue(
                &corr,
                label,
                "decomposition",
                comment.as_deref(),
                &mutation,
                None,
            )
            .await?;
        verify_release(&status)?;
        if trigger == TriggerSource::ManualLabel {
            self.ports
                .github
                .remove_issue_label(&self.ctx.repo, number, LABEL)
                .await?;
        }
        let Some(proposal) = proposal else {
            return Ok(CycleOutcome::Escalated {
                issue_number: number,
                reason_code: "decomposition".into(),
            });
        };
        Ok(self.proposed_outcome(number, trigger, start, proposal.id, &proposal.plan))
    }

    async fn owns_split(&self, issue: &AgentIssue) -> Result<bool, AgentPortError> {
        if issue.is_pull_request
            || issue.has_any_label(&[LABEL_NEEDS_HUMAN, LABEL_NEEDS_CLARIFICATION])
        {
            return Ok(false);
        }
        let agent = &self.ctx.agent_login;
        if !self.is_bot_actor() {
            return Ok(issue.assignees.len() == 1 && issue.has_assignee(agent));
        }
        Ok(issue.assignees.is_empty()
            && self
                .ports
                .backlog
                .list_owned_backlog_issues(&self.ctx.repo, &self.ctx.backlog_target, agent)
                .await?
                .iter()
                .any(|item| item.issue_number == issue.number))
    }

    fn proposed_outcome(
        &self,
        number: u64,
        trigger: TriggerSource,
        start: chrono::DateTime<chrono::Utc>,
        id: String,
        plan: &DecompositionOutput,
    ) -> CycleOutcome {
        self.emit_decomposition(
            number,
            &Event::Proposed {
                proposal_id: &id,
                trigger_source: trigger,
                delivery_surface: DeliverySurface::ParentIssueComment,
                child_count: plan.children.len(),
                open_decision_count: plan.open_design_decisions.len(),
                parent_disposition: plan.parent_disposition.expect("validated disposition"),
                duration_ms: (self.ports.runtime.now_utc() - start)
                    .num_milliseconds()
                    .unsigned_abs(),
            },
        );
        CycleOutcome::DecompositionProposed {
            issue_number: number,
            proposal_id: id,
        }
    }

    async fn release_closed_parent(
        &self,
        issue_number: u64,
        completed: bool,
        corr: &super::CorrelationContext,
    ) -> Result<(), AgentPortError> {
        self.unassign_self_from_issue_if_user(issue_number).await;
        let mutation = if completed {
            BacklogMutation::reconcile_complete(issue_number)
        } else {
            BacklogMutation::Release {
                issue_number,
                agent: self.ctx.agent_login.clone(),
                outcome: "Closed without completion".into(),
            }
        };
        let status = self
            .ports
            .backlog
            .apply_mutation(
                &self.ctx.repo,
                &self.ctx.backlog_target,
                &self.config,
                &mutation,
                corr,
            )
            .await?;
        verify_release(&status)
    }

    fn proposal_release(&self, issue_number: u64) -> BacklogMutation {
        BacklogMutation::Release {
            issue_number,
            agent: self.ctx.agent_login.clone(),
            outcome: AWAITING_APPROVAL.into(),
        }
    }

    async fn authorized_application(&self, number: u64) -> Result<Option<LabelApplication>, Stop> {
        let application = self
            .ports
            .github
            .latest_label_application(&self.ctx.repo, number, LABEL)
            .await?;
        let Some(application) = application.filter(|a| !a.actor.is_bot) else {
            return Ok(None);
        };
        let actor = MarkerActor::new(&application.actor.login).with_user_type(ActorUserType::User);
        // The per-poll permission cache may predate a long draft and critique.
        let policy = self.config.trusted_actor_policy(&self.ctx.agent_login);
        if policy.is_in_trusted_pool(&actor.login)
            || !self
                .ports
                .github
                .user_has_write_permission(&self.ctx.repo, &actor.login)
                .await?
        {
            return Ok(None);
        }
        let policy = policy.with_write_authorized_logins([&actor.login]);
        Ok(policy.is_authorized_human(&actor).then_some(application))
    }
}

/// Delivery's read-only adapter owns evidence collection, revalidation and the lease.
struct PlanningRuntime<'a>(&'a IssueAgentRunner);

struct Prepared {
    snapshot: PlanningSnapshot,
    comments: Vec<AgentIssueComment>,
    application: Option<LabelApplication>,
}

impl DecompositionPlanner for PlanningRuntime<'_> {
    fn plan<'a>(
        &'a self,
        input: DecompositionInput<'a>,
        budget: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<DecompositionProposal, Stop>> {
        Box::pin(async move {
            let mut prepared = self.prepare(input, budget).await?;
            let runner = self.0;
            budget.start_decomposition();
            let planner = SplitPlanner {
                stages: runner.stages(),
                correlation: runner.issue_corr(input.issue.number, None),
                host_profile: &runner.ctx.host_profile,
                copilot_home: runner.ctx.copilot_home.as_deref(),
                overrides: &|stage| runner.prompt_overrides(stage),
            };
            let result = planner.draft_split(&mut prepared.snapshot, budget).await;
            let verified = if matches!(result, Err(Stop::Cancelled)) {
                Err(Stop::Cancelled)
            } else {
                self.verify(input, &prepared).await
            };
            let _ = prepared.snapshot.worktree.cleanup();
            if runner.ports.runtime.is_shutdown() {
                return Err(Stop::Cancelled);
            }
            verified?;
            result
        })
    }
}

impl PlanningRuntime<'_> {
    async fn prepare(
        &self,
        input: DecompositionInput<'_>,
        budget: &IssueCreditBudget,
    ) -> Result<Prepared, Stop> {
        let runner = self.0;
        let DecompositionInput {
            issue,
            subsystems,
            trigger_source: trigger,
            delivery_surface,
            seed,
        } = input;
        let number = issue.number;
        let repo = &runner.ctx.repo;
        let config = &runner.config.decomposition;
        if runner.ports.runtime.is_shutdown() {
            return Err(Stop::Cancelled);
        }
        if config.mode == DecompositionMode::Off
            || (trigger == TriggerSource::Stage2TooComplex
                && config.mode != DecompositionMode::Auto)
        {
            return Err(Stop::Skip(
                Skip::Disabled,
                "Decomposition is disabled for this trigger.".into(),
            ));
        }
        config
            .validate()
            .map_err(|e| Stop::Failure(Failure::SchemaInvalid, e.to_string()))?;
        if let Some(cap) = runner.config.limits.max_credits_per_issue
            && !budget.limit().is_some_and(|limit| limit <= cap)
        {
            return Err(Stop::Failure(
                Failure::CreditExceeded,
                "Missing or excessive issue credit allowance.".into(),
            ));
        }
        let application = match (trigger, delivery_surface, seed) {
            (TriggerSource::ManualLabel, DeliverySurface::ParentIssueComment, None) => {
                if !issue.has_any_label(&[LABEL]) {
                    return Err(Stop::Stale);
                }
                Some(
                    runner
                        .authorized_application(number)
                        .await?
                        .ok_or_else(|| {
                            Stop::Clarify(
                                "The decomposition label requires an authorized human.".into(),
                            )
                        })?,
                )
            }
            (TriggerSource::Stage2TooComplex, DeliverySurface::ParentIssueComment, Some(seed))
                if seed.verdict == ReadinessVerdict::TooComplex =>
            {
                fabrica_core::output::validate_readiness(seed)
                    .map_err(|e| Stop::Failure(Failure::SchemaInvalid, e.to_string()))?;
                None
            }
            (TriggerSource::ProactiveGrooming, DeliverySurface::GroomingProposalBundle, None) => {
                None
            }
            _ => {
                return Err(Stop::Failure(
                    Failure::SchemaInvalid,
                    "Invalid decomposition trigger, surface or seed.".into(),
                ));
            }
        };
        let live = runner.ports.github.get_issue_uncached(repo, number).await?;
        check_issue(issue, &live, trigger)?;
        let comments = runner.ports.github.get_issue_comments(repo, number).await?;
        // Creating the detached checkout refreshes origin; read its guides only afterward.
        let worktree = runner
            .ports
            .git
            .create_detached_readiness_worktree(&format!("decomposition-{number}"))?;
        let corr = runner.issue_corr(number, None);
        let (agents_guide, adr_index, relevant_adrs) =
            runner.load_origin_main_guides(subsystems, &[], &corr);
        let adr_hash = runner.governing_adr_hash(subsystems, &relevant_adrs)?;
        let depth = runner
            .check_split_history(issue, &comments, trigger, &adr_hash)
            .await?;
        let request = DecompositionRequest {
            issue_number: number,
            trigger_source: trigger,
            delivery_surface,
            seed_rationale: seed.and_then(|s| s.complexity_rationale.clone()),
            seed_subtasks: seed.map_or_else(Vec::new, |s| s.suggested_subtasks.clone()),
            backlog_snapshot: runner
                .ports
                .backlog
                .prerequisite_edges(repo, &runner.ctx.backlog_target)
                .await?,
            config: config.clone(),
        };
        let prompt = PromptContext {
            repo: repo.clone(),
            issue_number: number,
            issue_title: issue.title.clone(),
            issue_body: issue.body.clone(),
            issue_comments: comments
                .iter()
                .map(|c| CommentEntry {
                    id: c.id.clone(),
                    resolved: false,
                    body: format!("@{}: {}", c.author, c.body),
                })
                .collect(),
            agents_guide,
            adr_index,
            relevant_adrs,
            base_branch: Some(runner.ctx.default_branch.clone()),
            decomposition: request.config.clone(),
            backlog_snapshot: json!(request.backlog_snapshot).to_string(),
            seed_rationale: request.seed_rationale.clone().unwrap_or_default(),
            seed_subtasks: request.seed_subtasks.clone(),
            ..Default::default()
        };
        Ok(Prepared {
            snapshot: PlanningSnapshot {
                request,
                prompt,
                issue_hash: issue_hash(issue),
                adr_hash,
                depth,
                worktree,
            },
            comments,
            application,
        })
    }

    async fn verify(&self, input: DecompositionInput<'_>, prepared: &Prepared) -> Result<(), Stop> {
        let runner = self.0;
        let issue = input.issue;
        let number = issue.number;
        let repo = &runner.ctx.repo;
        let trigger = input.trigger_source;
        let snapshot = &prepared.snapshot;
        if runner.ports.runtime.is_shutdown() {
            return Err(Stop::Cancelled);
        }
        let live = runner.ports.github.get_issue_uncached(repo, number).await?;
        check_issue(issue, &live, trigger)?;
        let comments = runner.ports.github.get_issue_comments(repo, number).await?;
        if comments != prepared.comments {
            return Err(Stop::Stale);
        }
        match runner
            .check_split_history(&live, &comments, trigger, &snapshot.adr_hash)
            .await
        {
            Ok(depth) if depth == snapshot.depth => {}
            Ok(_) | Err(Stop::Skip(..)) => return Err(Stop::Stale),
            Err(stop) => return Err(stop),
        }
        if runner
            .ports
            .backlog
            .prerequisite_edges(repo, &runner.ctx.backlog_target)
            .await?
            != snapshot.request.backlog_snapshot
            || runner
                .ports
                .git
                .remote_branch_sha(&runner.ctx.default_branch)?
                .as_deref()
                != Some(snapshot.worktree.base_sha())
            || runner.governing_adr_hash(input.subsystems, &snapshot.prompt.relevant_adrs)?
                != snapshot.adr_hash
            || (trigger == TriggerSource::ManualLabel
                && runner.authorized_application(number).await? != prepared.application)
        {
            return Err(Stop::Stale);
        }
        Ok(())
    }
}

impl IssueAgentRunner {
    async fn check_split_history(
        &self,
        issue: &AgentIssue,
        comments: &[AgentIssueComment],
        trigger: TriggerSource,
        adr_hash: &str,
    ) -> Result<u32, Stop> {
        let number = issue.number;
        let policy = self
            .resolve_trusted_actor_policy_for_actors(
                comments
                    .iter()
                    .filter(|c| c.body.contains("fabrica:decomposition"))
                    .map(comment_actor),
            )
            .await;
        let (depth, _) = self.split_ancestry(issue).await?;
        if depth >= self.config.decomposition.max_depth {
            return Err(Stop::Skip(
                Skip::MaxDepthExceeded,
                "Maximum decomposition depth reached.".into(),
            ));
        }
        let history = self.split_history(number, comments, &policy);
        let current = issue_hash(issue);
        if history.open.values().any(|p| p.matches_issue(&current)) {
            return Err(Stop::Skip(Skip::AlreadyProposed, String::new()));
        }
        if history.count >= self.config.decomposition.max_proposals_per_issue as usize {
            return Err(Stop::Skip(
                Skip::MaxProposalsReached,
                "Maximum proposals reached. Please split this issue manually.".into(),
            ));
        }
        if trigger != TriggerSource::ManualLabel
            && history
                .last_decline
                .is_some_and(|(parent, adrs)| parent == current && adrs == adr_hash)
        {
            return Err(Stop::Skip(
                Skip::PreviouslyDeclined,
                "A split was declined for this issue and ADR revision.".into(),
            ));
        }
        Ok(depth)
    }

    async fn split_ancestry(&self, issue: &AgentIssue) -> Result<(u32, u64), AgentPortError> {
        let number = issue.number;
        let author = issue_actor(issue);
        let policy = self
            .resolve_trusted_actor_policy_for_actors(
                issue
                    .body
                    .contains("fabrica:lineage")
                    .then(|| author.clone()),
            )
            .await;
        let body = extract_verified_markers(
            &issue.body,
            MarkerSurface::IssueBody,
            &MarkerVerificationContext::for_issue_body(&author, number),
            &policy,
        );
        self.emit_marker_rejections(
            &self.issue_corr(number, None),
            MarkerEntityType::Issue,
            Some(number),
            None,
            Some(&author.login),
            &body.rejections,
        );
        let native = self
            .ports
            .github
            .get_parent_chain(&self.ctx.repo, number)
            .await?;
        let mut depth = u32::try_from(native.len()).unwrap_or(u32::MAX);
        let mut root = native.last().copied().unwrap_or(number);
        for marker in body
            .markers
            .iter()
            .filter(|m| m.known_kind == KnownMarkerKind::Lineage)
        {
            let lineage = marker
                .field("depth")
                .expect("verified depth")
                .parse()
                .unwrap_or(u32::MAX);
            if lineage >= depth {
                depth = lineage;
                root = marker.field("root").expect("verified root")[1..]
                    .parse()
                    .expect("verified issue number");
            }
        }
        Ok((depth, root))
    }

    fn split_history<'a>(
        &self,
        number: u64,
        comments: &'a [AgentIssueComment],
        policy: &TrustedActorPolicy,
    ) -> SplitHistory<'a> {
        let corr = self.issue_corr(number, None);
        let mut ids = Vec::new();
        let mut history = SplitHistory::default();
        for comment in comments {
            let actor = comment_actor(comment);
            let verified = extract_verified_markers(
                &comment.body,
                MarkerSurface::IssueComment,
                &MarkerVerificationContext::for_issue_comment(&actor, number)
                    .with_trusted_proposal_ids(&ids),
                policy,
            );
            self.emit_marker_rejections(
                &corr,
                MarkerEntityType::Issue,
                Some(number),
                Some(&comment.id),
                Some(&actor.login),
                &verified.rejections,
            );
            for marker in verified.markers {
                match marker.known_kind {
                    KnownMarkerKind::Decomposition => {
                        let id = marker.field("id").expect("verified proposal").to_owned();
                        ids.push(id.clone());
                        history.open.insert(
                            id,
                            PendingProposal {
                                comment,
                                hash: marker.field("hash").expect("verified hash").to_owned(),
                                trigger: match marker.field("trigger") {
                                    Some("manual_label") => TriggerSource::ManualLabel,
                                    Some("stage2_too_complex") => TriggerSource::Stage2TooComplex,
                                    Some("proactive_grooming") => TriggerSource::ProactiveGrooming,
                                    _ => unreachable!("verified trigger"),
                                },
                            },
                        );
                    }
                    KnownMarkerKind::DecompositionDeclined => {
                        history
                            .open
                            .remove(marker.field("proposal").expect("verified decline"));
                        history.last_decline = Some((
                            marker
                                .field("issue_hash")
                                .expect("verified issue hash")
                                .into(),
                            marker.field("adr_hash").expect("verified ADR hash").into(),
                        ));
                    }
                    _ => {}
                }
            }
        }
        history.count = ids.len();
        history
    }
}

fn check_issue(issue: &AgentIssue, live: &AgentIssue, trigger: TriggerSource) -> Result<(), Stop> {
    if !live.is_open() {
        return Err(Stop::Closed {
            completed: live.is_closed_completed(),
        });
    }
    if live.is_pull_request
        || !issue.is_open()
        || live.number != issue.number
        || live.title != issue.title
        || live.body != issue.body
        || live.author != issue.author
        || live.author_user_type != issue.author_user_type
        || (trigger == TriggerSource::ManualLabel && !live.has_any_label(&[LABEL]))
    {
        return Err(Stop::Stale);
    }
    Ok(())
}

fn verify_release(status: &BacklogMutationStatus) -> Result<(), AgentPortError> {
    match status {
        BacklogMutationStatus::Updated { .. } => Ok(()),
        _ => Err(AgentPortError::Backlog(format!(
            "Decomposition release aborted: {status:?}"
        ))),
    }
}

fn cell(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('|', "&#124;")
        .replace(['\n', '\r'], " ")
}

fn render_parent_comment(proposal: &DecompositionProposal) -> Result<String, Stop> {
    let id = &proposal.id;
    let plan = &proposal.plan;
    let marker = format_decomposition_marker(
        id,
        &proposal.hash,
        proposal.trigger_source,
        proposal.depth + 1,
    )
    .map_err(|e| Stop::Failure(Failure::SchemaInvalid, e.to_string()))?;
    let mut out = format!(
        "{marker}\nIssue fingerprint: {}\n\n## Decomposition Proposal\n\n{}\n\n{}\n\n",
        proposal.issue_hash,
        cell(&plan.summary),
        cell(&plan.rationale),
    );
    match plan.parent_disposition.expect("validated disposition") {
        ParentDisposition::ReplaceWithChildren => {
            out.push_str("Parent: `replace_with_children`\n");
        }
        ParentDisposition::RescopeParent => {
            out.push_str("Parent: `rescope_parent`\n\n");
            let blockers = if plan.parent_depends_on_local.is_empty() {
                "None".to_owned()
            } else {
                plan.parent_depends_on_local.join(", ")
            };
            writeln!(out, "New child prerequisites for parent: {blockers}").unwrap();
        }
    }
    out.push_str("\n| Child | Story | Subsystems | Prerequisites | Review surface | Human merge |\n|---|---|---|---|---|---|\n");
    for child in &plan.children {
        let deps = child
            .depends_on_local
            .iter()
            .cloned()
            .chain(child.depends_on_existing.iter().map(|n| format!("#{n}")))
            .collect::<Vec<_>>();
        let surface = &child.estimated_review_surface;
        writeln!(
            out,
            "| {} | **{}**: {} | {} | {} | {} files, {} risk, {} | {} |",
            child.local_id,
            cell(&child.title),
            cell(&child.scope_summary),
            cell(&child.subsystems.join(", ")),
            deps.join(", "),
            cell(&surface.files_changed_band),
            cell(&surface.risk_level),
            cell(&surface.crates_or_dirs.join(", ")),
            child.requires_human_merge
        )
        .unwrap();
    }
    if !plan.downstream_prerequisite_rewrites.is_empty() {
        out.push_str("\n### Downstream prerequisites\n\n| Issue | Children | Keep parent | Rationale |\n|---|---|---|---|\n");
        for rewrite in &plan.downstream_prerequisite_rewrites {
            writeln!(
                out,
                "| #{} | {} | {} | {} |",
                rewrite.downstream_issue,
                rewrite.replace_parent_with_local.join(", "),
                rewrite.keep_parent,
                cell(&rewrite.rationale)
            )
            .unwrap();
        }
    }
    if !plan.open_design_decisions.is_empty() {
        out.push_str("\n### Open design decisions\n\n| Decision | Option | Trade-offs | Recommended |\n|---|---|---|---|\n");
        for decision in &plan.open_design_decisions {
            for option in &decision.options {
                writeln!(
                    out,
                    "| {}: {} | {}: {} - {} | {} | {} |",
                    decision.decision_id,
                    cell(&decision.question),
                    cell(&option.id),
                    cell(&option.label),
                    cell(&option.summary),
                    cell(&option.tradeoffs),
                    option.id == decision.recommended_option_id
                )
                .unwrap();
            }
        }
    }
    if let Some(critique) = &proposal.critique {
        writeln!(
            out,
            "\n### Independent critique\n\nApproved: {}",
            cell(&critique.summary)
        )
        .unwrap();
        if !critique.findings.is_empty() {
            out.push_str("\n<details><summary>Non-blocking findings</summary>\n\n");
            for finding in &critique.findings {
                writeln!(
                    out,
                    "- {}: {}",
                    cell(&finding.target),
                    cell(&finding.message)
                )
                .unwrap();
            }
            out.push_str("\n</details>\n");
        }
    }
    // Compact JSON stays on one fenced line so child Markdown cannot inject commands or markers.
    writeln!(
        out,
        "\n{PROPOSAL_PAYLOAD}\n\n```json\n{}\n```\n\n</details>",
        proposal.payload
    )
    .unwrap();
    write!(out, "\n### Human decision\n\n- `/fabrica approve-split {id}` (recommended defaults)\n- `/fabrica approve-split {id} d1=opt_b d2=opt_a` (example overrides)\n- `/fabrica decline-split {id} [reason]`").unwrap();
    if out.len() > 65_536 {
        return Err(Stop::Failure(
            Failure::SchemaInvalid,
            "Proposal exceeds the GitHub comment limit.".into(),
        ));
    }
    Ok(out)
}
