use super::{
    AgentError, AgentIssue, AgentPortError, BacklogMutation, BacklogMutationStatus, CommentEntry,
    CycleOutcome, IssueAgentRunner, IssueCreditBudget, LABEL_NEEDS_CLARIFICATION,
    LABEL_NEEDS_HUMAN, MarkerActor, MarkerEntityType, OutputValidationContext, PromptContext,
    ReasoningStage, StageAttemptOutcome, StageOutput, StageRunRequest,
};
use fabrica_core::agent::{AgentIssueComment, WorktreeLease};
use fabrica_core::copilot::PlanningCreditError;
use fabrica_core::decomposition::{
    CritiqueVerdict, DecompositionCritiqueOutput, DecompositionOutput, DecompositionRequest,
    DecompositionVerdict, DeliverySurface, ParentDisposition, TriggerSource,
};
use fabrica_core::marker::{
    ActorUserType, KnownMarkerKind, MarkerSurface, MarkerVerificationContext, TrustedActorPolicy,
    extract_verified_markers, format_decomposition_marker,
};
use fabrica_core::output::{FindingSeverity, ReadinessOutput};
use fabrica_core::prompt::AdrSummaryEntry;
use fabrica_core::telemetry::{
    DecompositionEvent as Event, DecompositionFailure as Failure, DecompositionSkip as Skip,
    sha256_hex,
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

struct DecompositionProposal {
    id: String,
    hash: String,
    issue_hash: String,
    payload: String,
    plan: DecompositionOutput,
    critique: Option<DecompositionCritiqueOutput>,
}

enum Stop {
    Shutdown,
    Port(AgentPortError),
    Closed { completed: bool },
    Skip(Skip, String),
    Failure(Failure, String),
    Clarify(String),
}

impl From<AgentPortError> for Stop {
    fn from(error: AgentPortError) -> Self {
        Self::Port(error)
    }
}

fn fingerprint(text: &str) -> String {
    sha256_hex(text.as_bytes())[..12].to_owned()
}

fn issue_hash(issue: &AgentIssue) -> String {
    fingerprint(&format!(
        "{}\n{}",
        issue.title.trim(),
        issue.body.replace("\r\n", "\n").trim()
    ))
}

impl IssueAgentRunner {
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
        let record = event.record(
            &self.base_corr(),
            issue,
            self.ports.runtime.now_utc(),
            &self.ports.redactor.read().expect("redactor lock"),
        );
        self.ports.telemetry.emit(record);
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
        issue_budget.start_decomposition();
        let result = self
            .plan_split(issue, subsystems, trigger, seed, issue_budget)
            .await;
        self.finish_decomposition(issue.number, trigger, start, result)
            .await
            .inspect_err(|error| {
                if let AgentError::Port(error) = error {
                    self.report_backlog_error(issue.number, trigger, error);
                }
            })
    }

    async fn finish_decomposition(
        &self,
        number: u64,
        trigger: TriggerSource,
        start: chrono::DateTime<chrono::Utc>,
        result: Result<(DecompositionProposal, String), Stop>,
    ) -> Result<CycleOutcome, AgentError> {
        let mut corr = self.issue_corr(number, None);
        corr.stage = Some(ReasoningStage::Decomposition.into());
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
                    Stop::Shutdown => return Ok(CycleOutcome::Shutdown),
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

    async fn plan_split(
        &self,
        issue: &AgentIssue,
        subsystems: &[String],
        trigger: TriggerSource,
        seed: Option<&ReadinessOutput>,
        budget: &mut IssueCreditBudget,
    ) -> Result<(DecompositionProposal, String), Stop> {
        let number = issue.number;
        let repo = &self.ctx.repo;
        if trigger == TriggerSource::ManualLabel {
            let actor = self
                .ports
                .github
                .latest_label_application(repo, number, LABEL)
                .await?
                .map(|application| application.actor);
            let authorized = if let Some(actor) = actor.filter(|a| !a.is_bot) {
                let actor = MarkerActor::new(actor.login).with_user_type(ActorUserType::User);
                self.resolve_trusted_actor_policy_for_actors([actor.clone()])
                    .await
                    .is_authorized_human(&actor)
            } else {
                false
            };
            if !authorized {
                return Err(Stop::Clarify(
                    "The decomposition label requires an authorized human.".into(),
                ));
            }
        }
        let comments = self.ports.github.get_issue_comments(repo, number).await?;
        let corr = self.issue_corr(number, None);
        let (agents_guide, adr_index, relevant_adrs) =
            self.load_origin_main_guides(subsystems, &[], &corr);
        let adr_hash = self.governing_adr_hash(subsystems, &relevant_adrs)?;
        let depth = self
            .check_split_history(issue, &comments, trigger, &adr_hash)
            .await?;
        let request = DecompositionRequest {
            issue_number: number,
            trigger_source: trigger,
            delivery_surface: DeliverySurface::ParentIssueComment,
            seed_rationale: seed.and_then(|s| s.complexity_rationale.clone()),
            seed_subtasks: seed.map_or_else(Vec::new, |s| s.suggested_subtasks.clone()),
            backlog_snapshot: self
                .ports
                .backlog
                .prerequisite_edges(repo, &self.ctx.backlog_target)
                .await?,
            config: self.config.decomposition.clone(),
        };
        let mut prompt = PromptContext {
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
            base_branch: Some(self.ctx.default_branch.clone()),
            decomposition: request.config.clone(),
            backlog_snapshot: json!(request.backlog_snapshot).to_string(),
            seed_rationale: request.seed_rationale.clone().unwrap_or_default(),
            seed_subtasks: request.seed_subtasks.clone(),
            ..Default::default()
        };
        let worktree = self
            .ports
            .git
            .create_detached_readiness_worktree(&format!("decomposition-{number}"))?;
        self.emit_decomposition(
            number,
            &Event::Started {
                trigger_source: trigger,
                delivery_surface: request.delivery_surface,
                depth,
                model: self.config.resolved_model(ReasoningStage::Decomposition),
            },
        );
        let result = self
            .draft_split(
                &request,
                &mut prompt,
                &issue_hash(issue),
                &adr_hash,
                worktree.as_ref(),
                budget,
            )
            .await;
        let _ = worktree.cleanup();
        if matches!(result, Err(Stop::Shutdown)) {
            return Err(Stop::Shutdown);
        }
        let live = self.ports.github.get_issue_uncached(repo, number).await?;
        if !live.is_open() {
            return Err(Stop::Closed {
                completed: live.is_closed_completed(),
            });
        }
        let proposal = result?;
        let comment = proposal.render(trigger, depth + 1)?;
        if live.title != issue.title
            || live.body != issue.body
            || (trigger == TriggerSource::ManualLabel && !live.has_any_label(&[LABEL]))
        {
            return Err(Stop::Clarify(
                "The issue changed during planning. Please review its current scope.".into(),
            ));
        }
        Ok((proposal, self.redact(&comment)))
    }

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

    async fn planning_stage(
        &self,
        stage: ReasoningStage,
        prompt: &PromptContext,
        validation_ctx: OutputValidationContext,
        worktree: &dyn WorktreeLease,
        budget: &mut IssueCreditBudget,
    ) -> Result<(StageOutput, u64), Stop> {
        let mut correlation = self.issue_corr(prompt.issue_number, None);
        correlation.stage = Some(stage.into());
        correlation.base_sha = Some(worktree.base_sha().into());
        correlation.head_sha.clone_from(&correlation.base_sha);
        let req = StageRunRequest {
            stage,
            workdir: worktree.path().to_owned(),
            base_sha: worktree.base_sha().into(),
            rendered_prompt: self
                .render_prompt_with_telemetry(stage, prompt, &correlation)
                .map_err(|e| Stop::Failure(Failure::SchemaInvalid, e.to_string()))?,
            correlation,
            validation_ctx,
            host_profile: self.ctx.host_profile.clone(),
            copilot_home: self.ctx.copilot_home.clone(),
            timeout_override: None,
        };
        let attempt = self.run_stage_with_retries(&req, budget).await;
        let credits = budget.planning_credits(stage, self.config.decomposition.max_credits);
        match attempt {
            StageAttemptOutcome::Cancelled => Err(Stop::Shutdown),
            StageAttemptOutcome::BudgetExceeded { .. } => Err(Stop::Failure(
                Failure::CreditExceeded,
                "Issue credit budget exceeded.".into(),
            )),
            _ if credits == Err(PlanningCreditError::Exceeded) => Err(Stop::Failure(
                Failure::CreditExceeded,
                PlanningCreditError::Exceeded.to_string(),
            )),
            StageAttemptOutcome::Failed {
                reason_code,
                detail,
            } => {
                if credits.is_err()
                    && (reason_code == "credit_exceeded" || detail.starts_with("credit_exceeded:"))
                {
                    return Err(Stop::Failure(Failure::CreditExceeded, detail));
                }
                let failure = if reason_code == "timeout" {
                    Failure::Timeout
                } else if detail.contains("cycle detected") {
                    Failure::CycleDetected
                } else {
                    Failure::SchemaInvalid
                };
                Err(Stop::Failure(failure, detail))
            }
            StageAttemptOutcome::Completed(result) => result
                .parsed_output
                .map(|parsed| (parsed.output, result.duration_ms))
                .ok_or_else(|| {
                    Stop::Failure(Failure::SchemaInvalid, format!("Missing {stage} output"))
                }),
        }
    }

    async fn draft_split(
        &self,
        request: &DecompositionRequest,
        prompt: &mut PromptContext,
        issue_hash: &str,
        adr_hash: &str,
        worktree: &dyn WorktreeLease,
        budget: &mut IssueCreditBudget,
    ) -> Result<DecompositionProposal, Stop> {
        let mut round = 0;
        loop {
            let validation = OutputValidationContext {
                decomposition: Some(request.clone()),
                ..Default::default()
            };
            let (output, _) = self
                .planning_stage(
                    ReasoningStage::Decomposition,
                    prompt,
                    validation,
                    worktree,
                    budget,
                )
                .await?;
            let StageOutput::Decomposition(plan) = output else {
                return Err(Stop::Failure(
                    Failure::SchemaInvalid,
                    "Expected a decomposition plan.".into(),
                ));
            };
            match plan.verdict {
                DecompositionVerdict::AlreadyAtomic => {
                    return Err(Stop::Skip(Skip::AlreadyAtomic, plan.rationale));
                }
                DecompositionVerdict::NeedsClarification => {
                    return Err(Stop::Clarify(plan.clarification_questions.join("; ")));
                }
                DecompositionVerdict::Proposed => {}
            }
            let payload = self.redact(
                &json!({"issue_hash":issue_hash, "adr_hash":adr_hash, "plan":plan}).to_string(),
            );
            let hash = fingerprint(&payload);
            let mut proposal = DecompositionProposal {
                id: format!("dec-{}-{}", request.issue_number, &hash[..8]),
                hash,
                issue_hash: issue_hash.into(),
                payload,
                plan,
                critique: None,
            };
            if !request.config.require_critique {
                return Ok(proposal);
            }
            prompt.candidate_proposal = json!(proposal.plan).to_string();
            let validation = OutputValidationContext {
                critique_targets: proposal
                    .plan
                    .children
                    .iter()
                    .map(|c| c.local_id.clone())
                    .chain(
                        proposal
                            .plan
                            .open_design_decisions
                            .iter()
                            .map(|d| d.decision_id.clone()),
                    )
                    .collect(),
                ..Default::default()
            };
            let stage = ReasoningStage::DecompositionCritique;
            let (output, duration_ms) = self
                .planning_stage(stage, prompt, validation, worktree, budget)
                .await?;
            let StageOutput::DecompositionCritique(critique) = output else {
                return Err(Stop::Failure(
                    Failure::SchemaInvalid,
                    "Expected a decomposition critique.".into(),
                ));
            };
            let blocking = critique
                .findings
                .iter()
                .filter(|f| f.severity == FindingSeverity::Blocking)
                .count();
            self.emit_decomposition(
                request.issue_number,
                &Event::CritiqueCompleted {
                    proposal_id: &proposal.id,
                    round,
                    critique_model: self.config.resolved_model(stage),
                    verdict: critique.verdict,
                    blocking_findings: blocking,
                    non_blocking_findings: critique.findings.len() - blocking,
                    duration_ms,
                },
            );
            match critique.verdict {
                CritiqueVerdict::Approve => {
                    proposal.critique = Some(critique);
                    return Ok(proposal);
                }
                CritiqueVerdict::Revise if round < request.config.max_critique_rounds => {
                    prompt.critique_feedback = json!(critique).to_string();
                    round += 1;
                }
                verdict => {
                    let reason = if verdict == CritiqueVerdict::Reject {
                        Failure::CritiqueRejected
                    } else {
                        Failure::CritiqueUnconverged
                    };
                    let findings = critique
                        .findings
                        .iter()
                        .map(|f| &f.message)
                        .chain(&critique.missing_decisions)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Err(Stop::Failure(
                        reason,
                        format!(
                            "{} Critique: {} {findings}",
                            proposal.plan.rationale, critique.summary
                        ),
                    ));
                }
            }
        }
    }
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

impl DecompositionProposal {
    fn render(&self, trigger: TriggerSource, depth: u32) -> Result<String, Stop> {
        let id = &self.id;
        let marker = format_decomposition_marker(id, &self.hash, trigger, depth)
            .map_err(|e| Stop::Failure(Failure::SchemaInvalid, e.to_string()))?;
        let mut out = format!(
            "{marker}\nIssue fingerprint: {}\n\n## Decomposition Proposal\n\n{}\n\n{}\n\n",
            self.issue_hash,
            cell(&self.plan.summary),
            cell(&self.plan.rationale),
        );
        match self.plan.parent_disposition.expect("validated disposition") {
            ParentDisposition::ReplaceWithChildren => {
                out.push_str("Parent: `replace_with_children`\n");
            }
            ParentDisposition::RescopeParent => {
                out.push_str("Parent: `rescope_parent`\n\n");
                let blockers = if self.plan.parent_depends_on_local.is_empty() {
                    "None".to_owned()
                } else {
                    self.plan.parent_depends_on_local.join(", ")
                };
                writeln!(out, "New child prerequisites for parent: {blockers}").unwrap();
            }
        }
        out.push_str("\n| Child | Story | Subsystems | Prerequisites | Review surface | Human merge |\n|---|---|---|---|---|---|\n");
        for child in &self.plan.children {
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
        if !self.plan.downstream_prerequisite_rewrites.is_empty() {
            out.push_str("\n### Downstream prerequisites\n\n| Issue | Children | Keep parent | Rationale |\n|---|---|---|---|\n");
            for rewrite in &self.plan.downstream_prerequisite_rewrites {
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
        if !self.plan.open_design_decisions.is_empty() {
            out.push_str("\n### Open design decisions\n\n| Decision | Option | Trade-offs | Recommended |\n|---|---|---|---|\n");
            for decision in &self.plan.open_design_decisions {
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
        if let Some(critique) = &self.critique {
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
            self.payload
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
}
