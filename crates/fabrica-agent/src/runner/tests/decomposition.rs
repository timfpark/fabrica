use super::*;
use fabrica_core::agent::IssueLinkMutation::{AddBlockedBy, AddSubIssue, RemoveBlockedBy};
use fabrica_core::config::DecompositionMode;
use fabrica_core::decomposition::{
    DecompositionInput, DecompositionOutput, DecompositionPlanner, DecompositionProposal,
    DecompositionStop, DeliverySurface, PlanningCall, PlanningExecution, PlanningSnapshot,
    TriggerSource,
};
use fabrica_core::stage::ReasoningStage;
use fabrica_core::telemetry::{DecompositionFailure, DecompositionSkip};

fn readiness() -> StageCallback {
    Box::new(|_, req, budget| {
        assert_eq!(req.stage.as_str(), "readiness");
        budget.record_spend(0.5);
        Ok(ok_stage_result(
            StageOutput::Readiness(ReadinessOutput {
                schema_version: 1,
                stage: Stage::Readiness,
                summary: "Large".into(),
                verdict: ReadinessVerdict::TooComplex,
                complexity_rationale: Some("Two separate operations".into()),
                suggested_subtasks: vec!["Support import".into(), "Support export".into()],
                questions: vec![],
                resolution_evidence: vec![],
                acceptance_criteria_checked: vec![],
                assumptions: vec![],
            }),
            0.5,
        ))
    })
}

type Reply = Box<
    dyn FnOnce(
            &PlanningSnapshot,
            &mut IssueCreditBudget,
        ) -> Result<DecompositionProposal, DecompositionStop>
        + Send,
>;

#[derive(Default)]
pub(super) struct FakePlanner(Mutex<Option<Reply>>);

impl DecompositionPlanner for FakePlanner {
    fn plan<'a>(
        &'a self,
        snapshot: &'a PlanningSnapshot,
        _: &'a mut dyn PlanningExecution,
        budget: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<DecompositionProposal, DecompositionStop>> {
        let reply = self
            .0
            .lock()
            .unwrap()
            .take()
            .expect("unexpected planning call");
        Box::pin(async move { reply(snapshot, budget) })
    }
}

fn draft(blockers: Option<&[&str]>) -> DecompositionOutput {
    let child = |id: &str| {
        json!({
            "local_id":id, "title":format!("Operation {id}"), "scope_summary":"Vertical slice",
            "acceptance_criteria":["Works"], "subsystems":["agent"],
            "estimated_review_surface":{"files_changed_band":"small","crates_or_dirs":["src"],"risk_level":"low"},
            "depends_on_local":[], "depends_on_existing":[], "requires_human_merge":false,
            "body_markdown":"Verify the operation."
        })
    };
    let mut plan = json!({
        "stage":"decomposition","schema_version":1,"summary":"Two increments","verdict":"proposed",
        "rationale":"Integrated", "parent_disposition":"replace_with_children",
        "children":[child("c1"),child("c2")],
        "open_design_decisions":[{"decision_id":"d1","question":"Which format?",
            "options":[{"id":"text","label":"Text","summary":"Plain","tradeoffs":"Long"},
                {"id":"binary","label":"Binary","summary":"Compact","tradeoffs":"Opaque"}],
            "recommended_option_id":"text","affects_children":["c1"],"blocking":true}],
        "downstream_prerequisite_rewrites":[{"downstream_issue":12,"keep_parent":false,
            "replace_parent_with_local":["c2"],"rationale":"Needs export"}]
    });
    if let Some(blockers) = blockers {
        plan["parent_disposition"] = json!("rescope_parent");
        plan["parent_depends_on_local"] = json!(blockers);
    }
    serde_json::from_value(plan).unwrap()
}

#[tokio::test]
async fn decomposition_shows_the_returned_parent_blockers_for_approval() {
    for (blockers, display) in [(&["c2"][..], "c2"), (&[][..], "None")] {
        let mut f = fixture(DecompositionMode::Manual, true, vec![]);
        f.respond(move |snapshot, _| Ok(snapshot.proposal(draft(Some(blockers)))));
        f.runner.run_once().await.unwrap();
        let state = f.github.0.lock().unwrap();
        let comment = &state.posted_comments[0].1;
        assert!(comment.contains(&format!(
            "\nNew child prerequisites for parent: {display}\n"
        )));
        let payload = comment
            .split_once("```json\n")
            .unwrap()
            .1
            .lines()
            .next()
            .unwrap();
        let payload: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert_eq!(payload["plan"]["parent_depends_on_local"], json!(blockers));
    }
}

fn approved(snapshot: &PlanningSnapshot) -> DecompositionProposal {
    let mut proposal = snapshot.proposal(draft(None));
    proposal.critique = Some(serde_json::from_value(json!({
            "schema_version":1,"stage":"decomposition_critique","summary":"Review","verdict":"approve",
            "findings":[{"severity":"non_blocking",
                "category":"scope_gap","target":"c2","message":"Include integration tests"}],
            "missing_decisions":[]
        })).unwrap());
    proposal
}

struct Fixture {
    runner: IssueAgentRunner,
    github: Arc<FakeGitHub>,
    backlog: Arc<FakeBacklog>,
    git: Arc<FakeGitWorkspace>,
    telemetry: Arc<RecordingTelemetry>,
}

impl Fixture {
    fn respond(
        &mut self,
        reply: impl FnOnce(
            &PlanningSnapshot,
            &mut IssueCreditBudget,
        ) -> Result<DecompositionProposal, DecompositionStop>
        + Send
        + 'static,
    ) {
        self.runner.ports.decomposition_planner =
            Arc::new(FakePlanner(Mutex::new(Some(Box::new(reply)))));
    }

    async fn plan(&self, manual: bool) -> Result<DecompositionProposal, DecompositionStop> {
        let issue = self.github.0.lock().unwrap().issues[&11].clone();
        let (trigger_source, delivery_surface) = if manual {
            (
                TriggerSource::ManualLabel,
                DeliverySurface::ParentIssueComment,
            )
        } else {
            (
                TriggerSource::ProactiveGrooming,
                DeliverySurface::GroomingProposalBundle,
            )
        };
        let input = DecompositionInput {
            issue: &issue,
            subsystems: &["agent".into()],
            trigger_source,
            delivery_surface,
            seed: None,
        };
        let mut budget = IssueCreditBudget::new(None, 0.0);
        let result = self
            .runner
            .decomposition_planner()
            .plan(input, &mut budget)
            .await;
        let state = self.github.0.lock().unwrap();
        assert_eq!(state.posted_comments, []);
        assert!(state.added_labels.is_empty() && state.removed_labels.is_empty());
        assert_eq!(state.issues[&11].assignees, issue.assignees);
        assert_eq!(state.issues[&11].labels, issue.labels);
        assert!(state.created_prs.is_empty() && state.published.is_empty());
        assert!(self.backlog.recorded_mutations.lock().unwrap().is_empty());
        assert!(self.git.pushed_branches.lock().unwrap().is_empty());
        assert_eq!(self.git.live_worktree_count(), 0);
        assert!(
            !self
                .telemetry
                .events()
                .iter()
                .any(|e| e.event == events::DECOMPOSITION_PROPOSED)
        );
        result
    }

    fn show_handoff_row(&self, owned: bool) {
        *self.backlog.labeled_items.lock().unwrap() = vec![self.handoff_row(owned)];
    }

    fn handoff_row(&self, owned: bool) -> LabeledBacklogItem {
        let issue = &self.github.0.lock().unwrap().issues[&11];
        LabeledBacklogItem {
            row: fabrica_core::backlog::ValidBacklogRow {
                issue_number: 11,
                work_item: issue.title.clone(),
                subsystems: vec!["agent".into()],
                owner: owned.then(|| self.runner.ctx.agent_login.clone()),
                outcome: if owned {
                    "In progress"
                } else {
                    "Decomposition proposed; awaiting human approval"
                }
                .into(),
                prerequisites: vec![],
            },
            labels: issue.labels.clone(),
        }
    }
}

fn fixture(mode: DecompositionMode, manual: bool, stages: Vec<StageCallback>) -> Fixture {
    let mut config = FabricaConfig::default();
    config.decomposition.mode = mode;
    let labels: &[&str] = if manual {
        &["needs-decomposition"]
    } else {
        &[]
    };
    let mut state = FakeGitHubState {
        label_actor: Some(Actor::human("maintainer-alice")),
        label_applied_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 59, 0).unwrap()),
        human_owner: Some("maintainer-alice".into()),
        ..Default::default()
    };
    state
        .write_permission_users
        .insert("maintainer-alice".into());
    state.issues.insert(11, base_issue(11, &[], labels));
    let github = FakeGitHub::new(state);
    let backlog = FakeBacklog::new(
        BacklogScanSnapshot {
            eligible_items: vec![EligibleBacklogItem {
                issue_number: 11,
                subsystems: vec!["agent".into()],
            }],
            ..Default::default()
        },
        vec![],
    );
    let git = FakeGitWorkspace::new();
    *git.remote_branch.lock().unwrap() = Ok(Some("a".repeat(40)));
    let telemetry = RecordingTelemetry::new();
    let runner = make_runner_with_default_branch(
        config,
        "trunk",
        github.clone(),
        backlog.clone(),
        git.clone(),
        FakeStageRunner::new(stages),
        FakeLocalChecks::new(vec![]),
        FakeRuntime::ticking(),
        telemetry.clone(),
    );
    Fixture {
        runner,
        github,
        backlog,
        git,
        telemetry,
    }
}

#[tokio::test]
async fn planning_attempts_preserve_workflow_checkout_and_budget_across_retries() {
    use crate::runner::planning::PlanningAttempts;
    use crate::stage_runtime::StageRuntime;
    use fabrica_core::decomposition::DecompositionRequest;
    use fabrica_core::telemetry::WorkflowId;

    let clock = FakeRuntime::new();
    let telemetry = RecordingTelemetry::new();
    let git = FakeGitWorkspace::new();
    let worktree = git.create_detached_readiness_worktree("preview").unwrap();
    let mut config = FabricaConfig::default();
    config.decomposition.mode = DecompositionMode::Auto;
    config.decomposition.max_credits = Some(2.5);
    let request = DecompositionRequest {
        issue_number: 11,
        trigger_source: TriggerSource::ProactiveGrooming,
        delivery_surface: DeliverySurface::GroomingProposalBundle,
        seed_rationale: None,
        seed_subtasks: vec![],
        backlog_snapshot: BTreeMap::from([(12, vec![11])]),
        config: config.decomposition.clone(),
    };
    let mut prompt = PromptContext {
        repo: "example/repo".into(),
        issue_number: 11,
        base_branch: Some("trunk".into()),
        backlog_snapshot: json!(request.backlog_snapshot).to_string(),
        decomposition: request.config.clone(),
        ..Default::default()
    };
    let stages = FakeStageRunner::new(vec![
        Box::new(|_, req, budget| {
            budget.record_invocation(req.stage, Some(0.5));
            Ok(stage_result(StageOutcome::TransientError, 0.5))
        }),
        Box::new(|cfg, req, budget| {
            assert_eq!(
                budget.planning_credits(req.stage, cfg.decomposition.max_credits),
                Ok(Some(1.5))
            );
            assert_eq!(
                req.correlation.workflow.as_ref().unwrap().as_str(),
                "preview"
            );
            assert_eq!(req.correlation.base_sha.as_ref().unwrap(), &req.base_sha);
            budget.record_invocation(req.stage, Some(0.5));
            Ok(stage_result(StageOutcome::Timeout, 0.5))
        }),
        Box::new(|_, req, budget| {
            assert!(req.rendered_prompt.contains("origin/trunk"));
            assert_eq!(
                req.validation_ctx
                    .decomposition
                    .as_ref()
                    .unwrap()
                    .backlog_snapshot[&12],
                [11]
            );
            budget.record_invocation(req.stage, Some(0.25));
            budget.record_invocation(req.stage, Some(0.25));
            let mut result = ok_stage_result(StageOutput::Decomposition(draft(None)), 0.5);
            result.repaired = true;
            Ok(result)
        }),
        Box::new(|_, req, budget| {
            assert_eq!(req.stage, ReasoningStage::DecompositionCritique);
            assert!(req.rendered_prompt.contains("Operation c2"));
            assert!(req.validation_ctx.critique_targets.contains("c2"));
            budget.record_invocation(req.stage, Some(0.5));
            Ok(stage_result(StageOutcome::Timeout, 0.5))
        }),
    ]);
    let redactor = RwLock::new(SecretRedactor::new());
    let mut execution = PlanningAttempts {
        worktree: worktree.as_ref(),
        stages: StageRuntime {
            config: &config,
            runner: stages.as_ref(),
            clock: clock.as_ref(),
            telemetry: telemetry.as_ref(),
            redactor: &redactor,
            transient_retry_base_delay: Duration::from_secs(2),
        },
        correlation: CorrelationContext {
            workflow: Some(WorkflowId::new("preview").unwrap()),
            repo: "example/repo".into(),
            run_id: "preview-run".into(),
            issue_number: Some(11),
            ..Default::default()
        },
        host_profile: &HostProfile {
            os: "linux".into(),
            arch: "x86_64".into(),
            cpu_count: 2,
            containerized: true,
        },
        copilot_home: None,
        overrides: &|_| PromptOverrides::default(),
    };
    let mut budget = IssueCreditBudget::new(Some(4.0), 1.0);
    budget.record_invocation(ReasoningStage::Decomposition, Some(0.5));
    let (output, _) = execution
        .run(PlanningCall::Draft(&request), &prompt, &mut budget)
        .await
        .unwrap();
    prompt.candidate_proposal = json!(output).to_string();
    let targets = BTreeSet::from(["c2".into()]);
    assert!(matches!(
        execution
            .run(PlanningCall::Critique(&targets), &prompt, &mut budget)
            .await,
        Err(DecompositionStop::Failure(
            DecompositionFailure::CreditExceeded,
            _
        ))
    ));
    assert_eq!(
        budget.planning_credits(
            ReasoningStage::Decomposition,
            config.decomposition.max_credits
        ),
        Err(fabrica_core::copilot::PlanningCreditError::Exhausted)
    );
    assert_eq!(
        budget.planning_credits(ReasoningStage::Decomposition, None),
        Ok(Some(0.5))
    );
    assert_eq!(*clock.sleeps.lock().unwrap(), [Duration::from_secs(2)]);
    assert_eq!(stages.invoked_stages.lock().unwrap().len(), 4);
    assert_eq!(git.live_worktree_count(), 1);
    worktree.cleanup().unwrap();
    assert_eq!(git.live_worktree_count(), 0);
    let records = telemetry.events();
    assert!(records.iter().all(|e| e.workflow.as_str() == "preview"
        && e.run_id == "preview-run"
        && e.issue_number == Some(11)));
    assert_eq!(
        records.iter().map(|e| e.event.as_str()).collect::<Vec<_>>(),
        [events::PROMPT_RENDERED, events::PROMPT_RENDERED]
    );
}

#[tokio::test]
async fn decomposition_preview_returns_only_the_planner_result_without_writes() {
    for manual in [true, false] {
        let mut f = fixture(DecompositionMode::Auto, manual, vec![]);
        f.respond(|snapshot, _| Ok(approved(snapshot)));
        let proposal = f.plan(manual).await.unwrap();
        assert_eq!(proposal.base_sha, "a".repeat(40));
        assert_eq!(proposal.issue_number, 11);
        assert_eq!(
            proposal.trigger_source == TriggerSource::ManualLabel,
            manual
        );
        assert_eq!(
            proposal.delivery_surface == DeliverySurface::ParentIssueComment,
            manual
        );
        f.respond(|_, _| Err(DecompositionStop::Cancelled));
        assert!(matches!(
            f.plan(manual).await,
            Err(DecompositionStop::Cancelled)
        ));
        f.respond(|_, _| {
            Err(DecompositionStop::Failure(
                DecompositionFailure::CritiqueRejected,
                "Rejected".into(),
            ))
        });
        assert!(matches!(
            f.plan(manual).await,
            Err(DecompositionStop::Failure(
                DecompositionFailure::CritiqueRejected,
                _
            ))
        ));
    }
    let f = fixture(DecompositionMode::Off, false, vec![]);
    assert!(matches!(
        f.plan(false).await,
        Err(DecompositionStop::Skip(DecompositionSkip::Disabled, _))
    ));
}

#[tokio::test]
async fn decomposition_discards_changed_evidence_before_preview_or_delivery() {
    for change in ["scope", "base", "application", "permission", "owner"] {
        let delivery = !matches!(change, "scope" | "base");
        let mut f = fixture(DecompositionMode::Auto, delivery, vec![]);
        let github = f.github.clone();
        let git = f.git.clone();
        f.respond(move |snapshot, _| {
            let mut state = github.0.lock().unwrap();
            match change {
                "scope" => state
                    .issues
                    .get_mut(&11)
                    .unwrap()
                    .body
                    .push_str("New scope"),
                "base" => *git.remote_branch.lock().unwrap() = Ok(Some("b".repeat(40))),
                "application" => state.label_actor = Some(Actor::bot("other[bot]")),
                "permission" => state.write_permission_users.clear(),
                "owner" => {
                    state.issues.get_mut(&11).unwrap().assignees = vec!["maintainer-bob".into()];
                }
                _ => unreachable!(),
            }
            Ok(approved(snapshot))
        });
        if delivery {
            assert_eq!(f.runner.run_once().await.unwrap(), CycleOutcome::Idle);
            let state = f.github.0.lock().unwrap();
            assert!(state.posted_comments.is_empty() && state.removed_labels.is_empty());
            assert_eq!(
                *f.backlog.recorded_mutations.lock().unwrap(),
                [BacklogMutation::claim(11, "agent-alpha")]
            );
        } else {
            assert!(matches!(f.plan(false).await, Err(DecompositionStop::Stale)));
        }
    }
}

#[tokio::test]
async fn stale_decomposition_polls_share_issue_credits_but_not_the_run_limit() {
    struct RevisingPlanner;

    impl DecompositionPlanner for RevisingPlanner {
        fn plan<'a>(
            &'a self,
            snapshot: &'a PlanningSnapshot,
            execution: &'a mut dyn PlanningExecution,
            budget: &'a mut IssueCreditBudget,
        ) -> BoxFuture<'a, Result<DecompositionProposal, DecompositionStop>> {
            Box::pin(async move {
                let targets = BTreeSet::from(["c2".into()]);
                let mut prompt = snapshot.prompt.clone();
                for _ in 0..2 {
                    execution
                        .run(PlanningCall::Draft(&snapshot.request), &prompt, budget)
                        .await?;
                    prompt.candidate_proposal = json!(draft(None)).to_string();
                    execution
                        .run(PlanningCall::Critique(&targets), &prompt, budget)
                        .await?;
                }
                Ok(approved(snapshot))
            })
        }
    }

    let mut f = fixture(DecompositionMode::Auto, false, vec![]);
    f.runner.config.limits.max_credits_per_issue = Some(3.0);
    f.runner.config.decomposition.max_credits = Some(1.0);
    f.runner.ports.decomposition_planner = Arc::new(RevisingPlanner);
    let mut calls = Vec::new();
    for poll in 0..2 {
        calls.push(readiness());
        for step in 0..4 {
            let github = f.github.clone();
            calls.push(Box::new(move |_, req, budget| {
                if step == 3 {
                    github
                        .0
                        .lock()
                        .unwrap()
                        .comments
                        .insert(11, vec![comment(format!("Changed during poll {poll}"))]);
                }
                budget.record_invocation(req.stage, Some(0.25));
                Ok(ok_stage_result(
                    StageOutput::Decomposition(draft(None)),
                    0.25,
                ))
            }));
        }
    }
    let stages = FakeStageRunner::new(calls);
    f.runner.ports.stage_runner = stages.clone();
    for _ in 0..2 {
        assert_eq!(f.runner.run_once().await.unwrap(), CycleOutcome::Idle);
        assert_eq!(f.github.0.lock().unwrap().posted_comments, []);
    }
    assert_eq!(
        f.runner.run_once().await.unwrap(),
        CycleOutcome::Escalated {
            issue_number: 11,
            reason_code: "budget_exceeded".into(),
        }
    );
    assert_eq!(stages.invoked_stages.lock().unwrap().len(), 10);
    let events = f.telemetry.events();
    let stop = events
        .iter()
        .find(|e| e.event == events::BUDGET_EXCEEDED)
        .unwrap();
    assert_eq!(stop.fields["credits_used"], 3.0);
    assert!(
        !events
            .iter()
            .any(|e| e.event == events::DECOMPOSITION_PROPOSED)
    );
}

#[tokio::test]
async fn stale_manual_decomposition_cannot_retry_with_unknown_issue_usage() {
    let mut f = fixture(DecompositionMode::Manual, true, vec![]);
    f.runner.config.limits.max_credits_per_issue = Some(4.0);
    let github = f.github.clone();
    f.respond(move |snapshot, budget| {
        budget.record_invocation(ReasoningStage::Decomposition, None);
        github
            .0
            .lock()
            .unwrap()
            .comments
            .insert(11, vec![comment("Changed".into())]);
        Ok(approved(snapshot))
    });
    assert_eq!(f.runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(f.github.0.lock().unwrap().posted_comments, []);
    assert!(matches!(
        f.runner.run_once().await.unwrap(),
        CycleOutcome::Escalated { .. }
    ));
    assert_reason(&f, events::DECOMPOSITION_FAILED, "credit_exceeded");
    let state = f.github.0.lock().unwrap();
    assert_eq!(state.posted_comments.len(), 1);
    assert!(state.posted_comments[0].1.contains("usage unavailable"));
    assert!(!state.posted_comments[0].1.contains("fabrica:decomposition"));
}

#[tokio::test]
async fn decomposition_triggers_handoff_a_single_injected_proposal() {
    for (mode, manual) in [
        (DecompositionMode::Auto, false),
        (DecompositionMode::Manual, true),
        (DecompositionMode::Auto, true),
    ] {
        let mut f = fixture(
            mode,
            manual,
            if manual { vec![] } else { vec![readiness()] },
        );
        f.runner.config.limits.max_credits_per_issue = Some(12.0);
        f.respond(move |snapshot, budget| {
            assert_eq!(budget.limit(), Some(12.0));
            assert_eq!(budget.spent(), if manual { 0.0 } else { 0.5 });
            assert_eq!(snapshot.request.backlog_snapshot[&12], [11]);
            assert_eq!(
                snapshot.request.trigger_source,
                if manual {
                    TriggerSource::ManualLabel
                } else {
                    TriggerSource::Stage2TooComplex
                }
            );
            assert_eq!(
                snapshot.request.seed_rationale.as_deref(),
                (!manual).then_some("Two separate operations")
            );
            assert_eq!(
                snapshot
                    .prompt
                    .seed_subtasks
                    .contains(&"Support export".into()),
                !manual
            );
            Ok(approved(snapshot))
        });
        f.runner.run_once().await.unwrap();
        let state = f.github.0.lock().unwrap();
        let issue = &state.issues[&11];
        assert_eq!(issue.assignees, ["maintainer-alice"]);
        assert_eq!(issue.labels, [LABEL_NEEDS_CLARIFICATION]);
        assert_eq!(state.created_issues, []);
        assert_eq!(state.links, []);
        assert_eq!(state.posted_comments.len(), 1);
        let comment = &state.posted_comments[0].1;
        for text in [
            "<!-- fabrica:decomposition v=1 id=dec-11-",
            "state=proposed depth=1",
            "Integrated",
            "Include integration tests",
            "Needs export",
            "/fabrica approve-split dec-11-",
            "/fabrica decline-split dec-11-",
        ] {
            assert!(comment.contains(text), "{comment}");
        }
        let mutations = f.backlog.recorded_mutations.lock().unwrap();
        assert!(
            !mutations
                .iter()
                .any(|m| matches!(m, BacklogMutation::Decompose { .. }))
        );
        assert_eq!(
            mutations.last(),
            Some(&BacklogMutation::Release {
                issue_number: 11,
                agent: "agent-alpha".into(),
                outcome: "Decomposition proposed; awaiting human approval".into()
            })
        );
        assert_eq!(f.git.live_worktree_count(), 0);
        assert!(f.git.pushed_branches.lock().unwrap().is_empty());
        let events = f.telemetry.events();
        let handoff = events
            .iter()
            .find(|e| e.event == events::ESCALATION_TRIGGERED)
            .unwrap();
        assert_eq!(handoff.stage, Some(ReasoningStage::Decomposition.into()));
        assert_eq!(
            events
                .iter()
                .filter(|e| e.event.starts_with("decomposition."))
                .map(|e| e.event.as_str())
                .collect::<Vec<_>>(),
            ["decomposition.proposed"]
        );
    }
}

#[tokio::test]
async fn decomposition_read_error_keeps_the_claim_and_label_for_retry() {
    let mut f = fixture(DecompositionMode::Manual, true, vec![]);
    f.respond(|snapshot, _| Ok(snapshot.proposal(draft(None))));
    f.runner.config.decomposition.require_critique = false;
    f.github.0.lock().unwrap().label_actor_error =
        Some(AgentPortError::GitHub("timeline unavailable".into()));
    assert!(matches!(
        f.runner.run_once().await,
        Err(AgentError::Port(AgentPortError::GitHub(_)))
    ));
    {
        let state = f.github.0.lock().unwrap();
        assert_eq!(state.issues[&11].assignees, ["agent-alpha"]);
        assert_eq!(state.issues[&11].labels, ["needs-decomposition"]);
        assert_eq!(state.posted_comments, []);
    }
    assert_eq!(
        *f.backlog.recorded_mutations.lock().unwrap(),
        [BacklogMutation::claim(11, "agent-alpha")]
    );
    assert!(!f.telemetry.events().iter().any(|e| matches!(
        e.event.as_str(),
        events::DECOMPOSITION_FAILED | events::ESCALATION_TRIGGERED
    )));
    assert!(matches!(
        f.runner.run_once().await.unwrap(),
        CycleOutcome::DecompositionProposed { .. }
    ));
}

#[tokio::test]
async fn decomposition_cleanup_failure_preserves_shutdown_and_proposal() {
    for cancelled in [true, false] {
        let mut f = fixture(DecompositionMode::Manual, true, vec![]);
        f.respond(move |snapshot, _| {
            if cancelled {
                Err(DecompositionStop::Cancelled)
            } else {
                Ok(snapshot.proposal(draft(None)))
            }
        });
        f.runner.config.decomposition.require_critique = false;
        f.git.fail_detached_cleanup.store(true, Ordering::SeqCst);
        let outcome = f.runner.run_once().await.unwrap();
        if cancelled {
            assert_eq!(outcome, CycleOutcome::Shutdown);
            assert_eq!(f.github.0.lock().unwrap().posted_comments, []);
        } else {
            assert!(matches!(
                outcome,
                CycleOutcome::DecompositionProposed { .. }
            ));
        }
        assert!(
            !f.telemetry
                .events()
                .iter()
                .any(|e| e.event == events::DECOMPOSITION_FAILED)
        );
    }
}

#[tokio::test]
async fn decomposition_only_reports_backlog_failures_for_backlog_mutations() {
    for backlog_error in [true, false] {
        let f = interrupted_handoff(true, false, backlog_error).await;
        if backlog_error {
            assert_reason(&f, events::DECOMPOSITION_FAILED, "backlog_error");
        } else {
            assert!(
                !f.telemetry
                    .events()
                    .iter()
                    .any(|e| e.event == events::DECOMPOSITION_FAILED)
            );
        }
    }
}

async fn interrupted_handoff(manual: bool, bot: bool, backlog_error: bool) -> Fixture {
    let mode = if manual {
        DecompositionMode::Manual
    } else {
        DecompositionMode::Auto
    };
    let mut f = fixture(mode, manual, vec![]);
    f.runner.config.decomposition.require_critique = false;
    let mut stages = Vec::new();
    if !manual {
        stages.push(readiness());
    }
    if bot {
        f.runner.ctx.agent_login = "agent-alpha[bot]".into();
        let row = f.handoff_row(true);
        let backlog = f.backlog.clone();
        f.respond(move |snapshot, _| {
            // The fake records the claim but does not materialize its owner cell.
            backlog.labeled_items.lock().unwrap().push(row.clone());
            Ok(snapshot.proposal(draft(None)))
        });
    } else {
        f.respond(|snapshot, _| Ok(snapshot.proposal(draft(None))));
    }
    f.runner.ports.stage_runner = FakeStageRunner::new(stages);
    if backlog_error {
        f.backlog.mutation_statuses.lock().unwrap().extend([
            BacklogMutationStatus::Updated {
                verify_retries: 0,
                no_op: false,
            },
            BacklogMutationStatus::AcquireExhaustedNotedOnIssue,
        ]);
    } else {
        f.github
            .0
            .lock()
            .unwrap()
            .remove_label_error
            .insert(11, "unavailable".into());
    }
    assert!(matches!(
        f.runner.run_once().await,
        Err(AgentError::Port(_))
    ));
    {
        let mut state = f.github.0.lock().unwrap();
        state.remove_label_error.clear();
        let mut proposal = comment(state.posted_comments[0].1.clone());
        proposal.author.clone_from(&f.runner.ctx.agent_login);
        proposal.created_at = Some(Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap());
        state.comments.insert(11, vec![proposal]);
        assert_eq!(state.issues[&11].assignees, ["maintainer-alice"]);
        assert!(state.issues[&11].has_any_label(&[LABEL_NEEDS_CLARIFICATION]));
    }
    f.show_handoff_row(backlog_error);
    f
}

#[tokio::test]
async fn decomposition_resumes_auto_proposal_before_readiness_if_clarification_label_failed() {
    let mut f = fixture(DecompositionMode::Auto, false, vec![readiness()]);
    f.respond(|snapshot, _| Ok(snapshot.proposal(draft(None))));
    f.runner.config.decomposition.require_critique = false;
    f.github
        .0
        .lock()
        .unwrap()
        .add_label_error
        .insert(11, "unavailable".into());
    assert!(matches!(
        f.runner.run_once().await,
        Err(AgentError::Port(AgentPortError::GitHub(_)))
    ));
    {
        let mut state = f.github.0.lock().unwrap();
        state.add_label_error.clear();
        let proposal = comment(state.posted_comments[0].1.clone());
        state.comments.insert(11, vec![proposal]);
    }
    f.show_handoff_row(true);
    assert!(matches!(
        f.runner.run_once().await.unwrap(),
        CycleOutcome::DecompositionProposed { .. }
    ));
    let state = f.github.0.lock().unwrap();
    assert_eq!(state.issues[&11].assignees, ["maintainer-alice"]);
    assert_eq!(state.issues[&11].labels, [LABEL_NEEDS_CLARIFICATION]);
    assert_eq!(state.posted_comments.len(), 1);
}

#[tokio::test]
async fn decomposition_resumes_only_unfinished_handoff_steps_across_polls() {
    for (manual, bot, backlog_error) in [
        (true, false, true),
        (false, true, true),
        (true, true, false),
    ] {
        let mut f = interrupted_handoff(manual, bot, backlog_error).await;
        let CycleOutcome::DecompositionProposed { proposal_id, .. } =
            f.runner.run_once().await.unwrap()
        else {
            panic!("expected the published proposal to be recovered");
        };
        f.show_handoff_row(false);
        assert_eq!(f.runner.run_once().await.unwrap(), CycleOutcome::Idle);
        let state = f.github.0.lock().unwrap();
        assert_eq!(state.posted_comments.len(), 1);
        assert!(
            state.posted_comments[0]
                .1
                .contains(&format!("id={proposal_id} "))
        );
        assert_eq!(state.issues[&11].assignees, ["maintainer-alice"]);
        assert_eq!(state.issues[&11].labels, [LABEL_NEEDS_CLARIFICATION]);
        assert_eq!(state.removed_labels.len(), usize::from(manual));
        let mutations = f.backlog.recorded_mutations.lock().unwrap();
        assert_eq!(mutations.len(), 2 + usize::from(backlog_error));
        assert_eq!(
            mutations.last(),
            Some(&BacklogMutation::Release {
                issue_number: 11,
                agent: f.runner.ctx.agent_login.clone(),
                outcome: "Decomposition proposed; awaiting human approval".into(),
            })
        );
        assert_eq!(
            f.telemetry
                .events()
                .iter()
                .filter(|e| e.event == events::DECOMPOSITION_PROPOSED)
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn decomposition_recovery_preserves_superseding_changes() {
    for change in [
        "owner",
        "outcome",
        "scope",
        "author",
        "payload",
        "reapplied",
    ] {
        let mut f = interrupted_handoff(true, false, change != "reapplied").await;
        {
            let mut state = f.github.0.lock().unwrap();
            let row = &mut f.backlog.labeled_items.lock().unwrap()[0].row;
            match change {
                "owner" => row.owner = Some("maintainer-bob".into()),
                "outcome" => row.outcome = "Review manually".into(),
                "scope" => state
                    .issues
                    .get_mut(&11)
                    .unwrap()
                    .body
                    .push_str("New scope"),
                "author" => state.comments.get_mut(&11).unwrap()[0].author = "outsider[bot]".into(),
                "payload" => {
                    let body = &mut state.comments.get_mut(&11).unwrap()[0].body;
                    *body = body.replace("binary", "edited");
                }
                "reapplied" => {
                    state.label_applied_at =
                        Some(Utc.with_ymd_and_hms(2026, 12, 10, 15, 1, 0).unwrap());
                }
                _ => unreachable!(),
            }
        }
        assert_eq!(f.runner.run_once().await.unwrap(), CycleOutcome::Idle);
        let state = f.github.0.lock().unwrap();
        assert_eq!(state.posted_comments.len(), 1);
        assert_eq!(state.removed_labels, []);
        assert_eq!(f.backlog.recorded_mutations.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn decomposition_recovery_keeps_a_new_assignee_and_waits_for_verified_release() {
    let mut f = interrupted_handoff(true, true, true).await;
    f.github
        .0
        .lock()
        .unwrap()
        .issues
        .get_mut(&11)
        .unwrap()
        .assignees = vec!["maintainer-bob".into()];
    f.backlog
        .mutation_statuses
        .lock()
        .unwrap()
        .push_back(BacklogMutationStatus::AcquireExhaustedNotedOnIssue);
    assert!(matches!(
        f.runner.run_once().await,
        Err(AgentError::Port(AgentPortError::Backlog(_)))
    ));
    assert_eq!(f.github.0.lock().unwrap().removed_labels, []);
    assert_reason(&f, events::DECOMPOSITION_FAILED, "backlog_error");
    assert!(matches!(
        f.runner.run_once().await.unwrap(),
        CycleOutcome::DecompositionProposed { .. }
    ));
    let state = f.github.0.lock().unwrap();
    assert_eq!(state.issues[&11].assignees, ["maintainer-bob"]);
    assert_eq!(state.issues[&11].labels, [LABEL_NEEDS_CLARIFICATION]);
    assert_eq!(state.posted_comments.len(), 1);
}

#[tokio::test]
async fn decomposition_releases_closed_parents_without_a_human_handoff() {
    for (reason, verdict) in [
        ("completed", "approve"),
        ("not_planned", "approve"),
        ("completed", "reject"),
    ] {
        let mut f = fixture(DecompositionMode::Manual, true, vec![]);
        let github = f.github.clone();
        f.respond(move |snapshot, _| {
            let mut state = github.0.lock().unwrap();
            let issue = state.issues.get_mut(&11).unwrap();
            issue.state = "closed".into();
            issue.state_reason = Some(reason.into());
            if verdict == "reject" {
                Err(DecompositionStop::Failure(
                    DecompositionFailure::CritiqueRejected,
                    "Rejected".into(),
                ))
            } else {
                Ok(approved(snapshot))
            }
        });
        assert_eq!(f.runner.run_once().await.unwrap(), CycleOutcome::Idle);
        let state = f.github.0.lock().unwrap();
        assert_eq!(state.posted_comments, []);
        assert_eq!(state.issues[&11].assignees, [] as [String; 0]);
        assert_eq!(state.issues[&11].labels, ["needs-decomposition"]);
        assert!(!f.telemetry.events().iter().any(|e| matches!(
            e.event.as_str(),
            events::DECOMPOSITION_PROPOSED | events::ESCALATION_TRIGGERED
        )));
        let mutations = f.backlog.recorded_mutations.lock().unwrap();
        let release = mutations.last().unwrap();
        if reason == "completed" {
            assert_eq!(release, &BacklogMutation::reconcile_complete(11));
        } else {
            assert!(
                matches!(release, BacklogMutation::Release { issue_number: 11, agent, outcome }
                if agent == "agent-alpha" && outcome != "Needs clarification")
            );
        }
    }
}

#[tokio::test]
async fn decomposition_off_ignores_label_and_keeps_readiness_bounce() {
    let mut f = fixture(DecompositionMode::Off, true, vec![readiness()]);
    f.runner.run_once().await.unwrap();
    assert_eq!(
        f.backlog.recorded_mutations.lock().unwrap().last(),
        Some(&BacklogMutation::release_too_complex(11, "agent-alpha"))
    );
    assert!(f.github.0.lock().unwrap().issues[&11].has_any_label(&["needs-decomposition"]));
    assert!(
        !f.telemetry
            .events()
            .iter()
            .any(|e| e.event.starts_with("decomposition."))
    );
}

fn comment(body: String) -> AgentIssueComment {
    AgentIssueComment {
        id: "33".into(),
        author: "agent-alpha".into(),
        author_user_type: None,
        created_at: None,
        body,
    }
}

async fn pending_split() -> (Fixture, String) {
    pending_plan(draft(None)).await
}

async fn pending_plan(plan: DecompositionOutput) -> (Fixture, String) {
    let mut f = fixture(DecompositionMode::Manual, true, vec![]);
    f.respond(move |snapshot, _| Ok(snapshot.proposal(plan)));
    f.runner.config.decomposition.require_critique = false;
    let CycleOutcome::DecompositionProposed { proposal_id, .. } =
        f.runner.run_once().await.unwrap()
    else {
        panic!("expected proposal");
    };
    {
        let mut state = f.github.0.lock().unwrap();
        let mut proposal = comment(state.posted_comments.pop().unwrap().1);
        proposal.created_at = Some(Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap());
        state.comments.insert(11, vec![proposal]);
        state.permission_checks.clear();
    }
    f.backlog.recorded_mutations.lock().unwrap().clear();
    f.show_handoff_row(false);
    (f, proposal_id)
}

fn command(text: &str, author: &str) -> AgentIssueComment {
    AgentIssueComment {
        id: "34".into(),
        author: author.into(),
        author_user_type: Some(fabrica_core::marker::ActorUserType::User),
        created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 15, 1, 0).unwrap()),
        body: format!("/fabrica {text}"),
    }
}

fn send_command(f: &Fixture, text: &str) {
    let mut state = f.github.0.lock().unwrap();
    let history = state.comments.get_mut(&11).unwrap();
    let mut sent = command(text, "maintainer-alice");
    sent.id = (33 + history.len()).to_string();
    history.push(sent);
}

#[tokio::test]
async fn early_split_poll_defers_parent_read_failure_but_not_materialization_failure() {
    let (mut f, id) = pending_split().await;
    send_command(&f, &format!("approve-split {id}"));
    let issue = f.github.0.lock().unwrap().issues.remove(&11).unwrap();
    assert_eq!(
        f.runner.run_cycle(Poll::Early).await.unwrap(),
        CycleOutcome::Idle
    );
    assert!(f.backlog.recorded_mutations.lock().unwrap().is_empty());

    f.github.0.lock().unwrap().issues.insert(11, issue);
    f.backlog
        .mutation_statuses
        .lock()
        .unwrap()
        .push_back(BacklogMutationStatus::AbortedRowNotFound { issue_number: 11 });
    assert!(f.runner.run_cycle(Poll::Early).await.is_err());
    assert_eq!(f.backlog.recorded_mutations.lock().unwrap().len(), 1);
    assert_eq!(
        f.telemetry
            .events()
            .iter()
            .filter(|e| e.event == "wakeup.discovery_failed")
            .count(),
        1
    );
}

#[tokio::test]
async fn split_decline_persists_current_hashes_and_only_emits_once() {
    let (mut f, id) = pending_split().await;
    send_command(&f, &format!("decline-split {id} not needed"));
    f.runner.run_once().await.unwrap();
    {
        let mut state = f.github.0.lock().unwrap();
        assert_eq!(state.permission_checks, ["maintainer-alice"]);
        assert_eq!(state.posted_comments.len(), 1);
        let marker = state.posted_comments[0].1.clone();
        let events = f.telemetry.events();
        let event = events
            .iter()
            .find(|e| e.event == events::DECOMPOSITION_DECLINED)
            .unwrap();
        assert_eq!(event.issue_number, Some(11));
        assert_eq!(event.fields["decliner"], "maintainer-alice");
        assert_eq!(event.fields["proposal_id"], id);
        let issue = &state.issues[&11];
        let issue_hash = fabrica_core::telemetry::sha256_hex(
            format!("{}\n{}", issue.title, issue.body.trim()).as_bytes(),
        );
        let adr_hash = fabrica_core::telemetry::sha256_hex(
            json!([["docs/adrs/0002-life.md", "a".repeat(40)]])
                .to_string()
                .as_bytes(),
        );
        assert_eq!(event.fields["issue_hash"], &issue_hash[..12]);
        assert_eq!(event.fields["adr_hash"], &adr_hash[..12]);
        assert!(marker.starts_with(&format!(
            "<!-- fabrica:decomposition-declined v=1 proposal={id} issue_hash={} adr_hash={} by=maintainer-alice at=",
            &issue_hash[..12], &adr_hash[..12]
        )));
        state.comments.get_mut(&11).unwrap().push(comment(marker));
    }
    f.runner.run_once().await.unwrap();
    assert_eq!(f.github.0.lock().unwrap().posted_comments.len(), 1);
    assert_eq!(
        f.telemetry
            .events()
            .iter()
            .filter(|e| e.event == events::DECOMPOSITION_DECLINED)
            .count(),
        1
    );
    assert!(f.backlog.recorded_mutations.lock().unwrap().is_empty());
}

#[tokio::test]
async fn split_commands_require_a_live_human_and_a_prior_trusted_proposal() {
    let (mut f, id) = pending_split().await;
    {
        let mut state = f.github.0.lock().unwrap();
        state.write_permission_users.insert("writer[bot]".into());
        let history = state.comments.get_mut(&11).unwrap();
        let decline = format!("decline-split {id}");
        let mut premature = command(&decline, "maintainer-alice");
        premature.created_at = history[0].created_at;
        history.extend([
            premature,
            command(&decline, "reader"),
            command(&decline, "writer[bot]"),
            command(&decline, "agent-alpha"),
            command(&format!("approve-split {id} d1=invalid"), "reader"),
        ]);
    }
    f.runner.run_once().await.unwrap();
    for reason in ["bot_not_allowed", "untrusted_author", "scope_mismatch"] {
        assert!(
            f.telemetry
                .events()
                .iter()
                .any(|e| e.event == "marker.rejected"
                    && e.level == LogLevel::Warn
                    && e.fields["reason_code"] == reason)
        );
    }
    {
        let mut state = f.github.0.lock().unwrap();
        assert_eq!(state.posted_comments, []);
        let history = state.comments.get_mut(&11).unwrap();
        history[0].author = "untrusted[bot]".into();
    }
    send_command(&f, &format!("decline-split {id}"));
    f.runner.run_once().await.unwrap();
    assert_eq!(f.github.0.lock().unwrap().posted_comments, []);
    assert!(f.backlog.recorded_mutations.lock().unwrap().is_empty());
}

#[tokio::test]
async fn split_approval_validates_the_posted_options_before_accepting_a_correction() {
    let (mut f, id) = pending_split().await;
    send_command(&f, &format!("approve-split {id} d1=bogus"));
    f.runner.run_once().await.unwrap();
    {
        let mut state = f.github.0.lock().unwrap();
        assert_eq!(state.posted_comments.len(), 1);
        let reply = state.posted_comments[0].1.clone();
        assert!(reply.contains("d1") && reply.contains("option") && reply.contains(&id));
        state.comments.get_mut(&11).unwrap().push(comment(reply));
    }
    f.runner.run_once().await.unwrap();
    assert!(
        !f.telemetry
            .events()
            .iter()
            .any(|e| e.event == events::DECOMPOSITION_APPROVED)
    );
    send_command(&f, &format!("approve-split {id} d1=binary"));
    f.runner.run_once().await.unwrap();
    f.runner.run_once().await.unwrap();
    let events = f.telemetry.events();
    let approvals: Vec<_> = events
        .iter()
        .filter(|e| e.event == events::DECOMPOSITION_APPROVED)
        .collect();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].fields["decision_overrides"]["d1"], "binary");
    let state = f.github.0.lock().unwrap();
    assert_eq!(state.posted_comments.len(), 2);
    assert!(state.posted_comments[1].1.contains("Binary"));
    assert!(state.created_issues[0].2.contains("Compact"));
    assert_eq!(f.backlog.recorded_mutations.lock().unwrap().len(), 1);
}

fn dependent_children(blockers: Option<&[&str]>) -> DecompositionOutput {
    let mut plan = draft(blockers);
    plan.children[0].depends_on_local = vec!["c2".into()];
    plan.children[1].requires_human_merge = true;
    plan.downstream_prerequisite_rewrites[0].keep_parent = blockers.is_some();
    plan
}

const TABLE: &str = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|---|---|---|---|---|
|11|#11 Original|agent||Decomposition proposed; awaiting human approval|None|
|12|#12 Consumer|agent||Blocked on prerequisites|#11, #17|
";

#[tokio::test]
async fn split_materializes_in_dependency_order_and_replaces_parent_atomically() {
    let (mut f, id) = pending_plan(dependent_children(None)).await;
    f.runner.config.backlog.issue_types.enabled = true;
    f.github
        .0
        .lock()
        .unwrap()
        .issues
        .get_mut(&11)
        .unwrap()
        .issue_type = Some("Feature".into());
    send_command(&f, &format!("approve-split {id}"));
    f.runner.run_once().await.unwrap();
    let state = f.github.0.lock().unwrap();
    assert_eq!(state.created_issues.len(), 2);
    assert_eq!(
        state.child_types,
        [Some("Feature".into()), Some("Feature".into())]
    );
    assert_eq!(
        state.links,
        [
            AddSubIssue {
                parent: 11,
                child_id: 1500
            },
            AddSubIssue {
                parent: 11,
                child_id: 1501
            },
            AddBlockedBy {
                issue: 12,
                blocker_id: 1500
            },
            RemoveBlockedBy {
                issue: 12,
                blocker_id: 1011
            },
            AddBlockedBy {
                issue: 501,
                blocker_id: 1500
            },
        ]
    );
    let (number, title, body, labels, assignees) = &state.created_issues[0];
    assert_eq!((*number, title.as_str()), (500, "Operation c2"));
    assert_eq!(labels, &[LABEL_REQUIRE_HUMAN_MERGE]);
    assert_eq!(assignees, &Vec::<String>::new());
    assert!(body.contains("Parent: #11"));
    assert!(body.contains(&format!(
        "<!-- fabrica:idempotency v=1 key=decompose:11:{id}:c2 -->"
    )));
    assert!(body.contains("<!-- fabrica:lineage v=1 parent=#11 root=#11 depth=1 -->"));
    let (_, title, body, labels, _) = &state.created_issues[1];
    assert_eq!(title, "Operation c1");
    assert!(body.contains("## Decided design choices") && body.contains("Plain"));
    assert_eq!(labels, &Vec::<String>::new());
    let mutations = f.backlog.recorded_mutations.lock().unwrap();
    assert_eq!(mutations.len(), 1);
    let patch = fabrica_core::backlog::patch_backlog_body(TABLE, None, &mutations[0]).unwrap();
    assert!(!patch.body.contains("#11 Original"));
    assert!(patch.body.contains("#500, #17"));
    assert!(patch.body.contains("Blocked on prerequisites | #500 |"));
    let parent = &state.issues[&11];
    assert!(!parent.is_open());
    assert_eq!(parent.state_reason.as_deref(), Some("not_planned"));
    assert_eq!(parent.labels, Vec::<String>::new());
    let note = &state.posted_comments[0].1;
    for text in ["#500", "#501", "Plain", "#12", "superseded"] {
        assert!(note.contains(text), "{note}");
    }
    let events = f.telemetry.events();
    let event = events
        .iter()
        .find(|e| e.event == events::DECOMPOSITION_MATERIALIZED)
        .unwrap();
    assert_eq!(event.issue_number, Some(11));
    assert_eq!(event.fields["child_issues"], json!([500, 501]));
    assert_eq!(event.fields["rewritten_downstream_issues"], json!([12]));
}

#[tokio::test]
async fn split_rescopes_only_approved_blockers_on_retry_after_backlog_failure() {
    for (source, ids, expected) in [
        (DependencySource::Merged, &["c1"][..], vec![501]),
        (DependencySource::Merged, &[][..], vec![]),
        (DependencySource::Native, &["c1", "c2"][..], vec![501, 500]),
        (DependencySource::Table, &["c2"][..], vec![500]),
    ] {
        let (mut f, id) = pending_plan(dependent_children(Some(ids))).await;
        f.runner.config.backlog.dependency_source = source;
        send_command(&f, &format!("approve-split {id}"));
        f.backlog
            .mutation_statuses
            .lock()
            .unwrap()
            .push_back(BacklogMutationStatus::AbortedRowNotFound { issue_number: 11 });
        assert!(f.runner.run_once().await.is_err());
        {
            let mut state = f.github.0.lock().unwrap();
            assert_eq!(state.posted_comments, []);
            assert!(state.issues[&11].has_any_label(&[LABEL_NEEDS_CLARIFICATION]));
            for (n, _, body, _, _) in state.created_issues.clone() {
                let mut child = base_issue(n, &[], &[]);
                child.author = Some(Actor::human("Agent-Alpha"));
                child.body = body;
                state.issues.insert(n, child);
            }
        }
        assert!(
            !f.telemetry
                .events()
                .iter()
                .any(|e| e.event == events::DECOMPOSITION_MATERIALIZED)
        );
        f.runner.run_once().await.unwrap();
        let mutations = f.backlog.recorded_mutations.lock().unwrap();
        assert_eq!(mutations.len(), 2);
        assert_eq!(mutations[0], mutations[1]);
        let BacklogMutation::Decompose {
            disposition:
                fabrica_core::backlog::ParentDisposition::RescopeParent {
                    child_prerequisites,
                    ..
                },
            ..
        } = &mutations[1]
        else {
            panic!("expected rescope")
        };
        assert_eq!(*child_prerequisites, expected);
        let patch = fabrica_core::backlog::patch_backlog_body(TABLE, None, &mutations[1]).unwrap();
        assert!(patch.body.contains("#11 Original"));
        assert!(patch.body.contains("#11, #500, #17"));
        let state = f.github.0.lock().unwrap();
        assert_eq!(state.created_issues.len(), 2);
        let mut links = vec![
            AddSubIssue {
                parent: 11,
                child_id: 1500,
            },
            AddSubIssue {
                parent: 11,
                child_id: 1501,
            },
        ];
        if source != DependencySource::Table {
            links.push(AddBlockedBy {
                issue: 12,
                blocker_id: 1011,
            });
            links.push(AddBlockedBy {
                issue: 12,
                blocker_id: 1500,
            });
            links.push(AddBlockedBy {
                issue: 501,
                blocker_id: 1500,
            });
            links.extend(expected.iter().map(|n| AddBlockedBy {
                issue: 11,
                blocker_id: 1000 + n,
            }));
        }
        assert_eq!(state.links, links.repeat(2));
        assert!(state.issues[&11].is_open());
        assert_eq!(state.issues[&11].labels, Vec::<String>::new());
        assert!(state.posted_comments[0].1.contains("Narrowed scope"));
    }
}

fn rescope_with_existing_blocker(blocker: u64) -> DecompositionOutput {
    let mut plan = draft(Some(&["c1"]));
    plan.children[0].depends_on_existing = vec![blocker];
    plan
}

#[tokio::test]
async fn split_keeps_independent_child_separate_from_explicit_parent_dependencies() {
    let (mut f, id) = pending_plan(rescope_with_existing_blocker(17)).await;
    f.runner.config.backlog.dependency_source = DependencySource::Native;
    f.runner.config.decomposition.native_sub_issues = false;
    f.runner.config.backlog.issue_types.enabled = true;
    f.runner.config.backlog.issue_types.inherit_on_decompose = false;
    {
        let mut state = f.github.0.lock().unwrap();
        state.issues.get_mut(&11).unwrap().issue_type = Some("Feature".into());
        state.issues.insert(17, base_issue(17, &[], &[]));
    }
    send_command(&f, &format!("approve-split {id}"));
    f.runner.run_once().await.unwrap();
    let state = f.github.0.lock().unwrap();
    assert_eq!(state.child_types, [None, None]);
    assert_eq!(
        state.links,
        [
            AddBlockedBy {
                issue: 12,
                blocker_id: 1501
            },
            RemoveBlockedBy {
                issue: 12,
                blocker_id: 1011
            },
            AddBlockedBy {
                issue: 500,
                blocker_id: 1017
            },
            AddBlockedBy {
                issue: 11,
                blocker_id: 1500
            },
        ]
    );
}

#[tokio::test]
async fn split_drops_downstream_parent_before_adding_dependencies_that_would_form_a_cycle() {
    let (mut f, id) = pending_plan(rescope_with_existing_blocker(12)).await;
    f.runner.config.backlog.dependency_source = DependencySource::Merged;
    f.runner.config.decomposition.native_sub_issues = false;
    f.github
        .0
        .lock()
        .unwrap()
        .issues
        .insert(12, base_issue(12, &[], &[]));
    send_command(&f, &format!("approve-split {id}"));
    f.runner.run_once().await.unwrap();
    let state = f.github.0.lock().unwrap();
    assert!(state.issues[&11].is_open());
    assert_eq!(
        state.links,
        [
            AddBlockedBy {
                issue: 12,
                blocker_id: 1501
            },
            RemoveBlockedBy {
                issue: 12,
                blocker_id: 1011
            },
            AddBlockedBy {
                issue: 500,
                blocker_id: 1012
            },
            AddBlockedBy {
                issue: 11,
                blocker_id: 1500
            },
        ]
    );
}

#[tokio::test]
async fn split_uses_table_fallback_without_disabling_sub_issues() {
    let (mut f, id) = pending_plan(dependent_children(None)).await;
    f.runner
        .work_graph_capabilities
        .as_mut()
        .unwrap()
        .blocked_by = false;
    send_command(&f, &format!("approve-split {id}"));
    f.runner.run_once().await.unwrap();
    let state = f.github.0.lock().unwrap();
    assert_eq!(state.links.len(), 2);
    assert!(
        state
            .links
            .iter()
            .all(|link| matches!(link, AddSubIssue { .. }))
    );
    assert_eq!(
        state.issues[&11].state_reason.as_deref(),
        Some("not_planned")
    );
    let mutations = f.backlog.recorded_mutations.lock().unwrap();
    let patch = fabrica_core::backlog::patch_backlog_body(TABLE, None, &mutations[0]).unwrap();
    assert!(patch.body.contains("#500, #17"));
}

#[tokio::test]
async fn split_does_not_remove_parent_or_publish_rows_after_failed_replacement_link() {
    let (mut f, id) = pending_split().await;
    f.github.0.lock().unwrap().fail_link = Some(AddBlockedBy {
        issue: 12,
        blocker_id: 1501,
    });
    send_command(&f, &format!("approve-split {id}"));
    assert!(f.runner.run_once().await.is_err());
    let state = f.github.0.lock().unwrap();
    assert!(
        !state
            .links
            .iter()
            .any(|link| matches!(link, RemoveBlockedBy { .. }))
    );
    assert!(state.issues[&11].is_open());
    assert!(f.backlog.recorded_mutations.lock().unwrap().is_empty());
}

#[tokio::test]
async fn split_rejects_unknown_parent_blocker_before_any_write() {
    use fabrica_core::decomposition::fingerprint;

    let (mut f, original_id) = pending_plan(dependent_children(Some(&["c1"]))).await;
    // Model a hash-consistent stored proposal that the current planner would reject.
    let id = {
        let mut state = f.github.0.lock().unwrap();
        let body = &mut state.comments.get_mut(&11).unwrap()[0].body;
        let payload = body
            .split_once("```json\n")
            .unwrap()
            .1
            .lines()
            .next()
            .unwrap();
        let mut stored: serde_json::Value = serde_json::from_str(payload).unwrap();
        stored["plan"]["parent_depends_on_local"] = json!(["c9"]);
        let updated = stored.to_string();
        let hash = fingerprint(&updated);
        let id = format!("dec-11-{}", &hash[..8]);
        *body = body
            .replace(&original_id, &id)
            .replace(&fingerprint(payload), &hash)
            .replace(payload, &updated);
        id
    };
    send_command(&f, &format!("approve-split {id}"));
    let error = f.runner.run_once().await.unwrap_err();
    assert!(
        matches!(error, AgentError::Port(AgentPortError::Backlog(ref detail))
        if detail.contains("unknown local"))
    );
    assert_eq!(f.github.0.lock().unwrap().created_issues, []);
    assert!(f.backlog.recorded_mutations.lock().unwrap().is_empty());
}

#[tokio::test]
async fn split_ignores_fenced_keys_and_warns_on_spoofed_children() {
    let (mut f, id) = pending_split().await;
    send_command(&f, &format!("approve-split {id}"));
    let key = format!("<!-- fabrica:idempotency v=1 key=decompose:11:{id}:c1 -->");
    let lineage = "<!-- fabrica:lineage v=1 parent=#11 root=#11 depth=1 -->";
    for (n, author, body) in [
        (20, "maintainer-alice", format!("{key}\n{lineage}")),
        (21, "agent-alpha", format!("{key}\n~~~\n{lineage}\n~~~")),
        (
            22,
            "agent-alpha",
            format!("{key}\n{}", lineage.replace("#11", "#99")),
        ),
        (23, "agent-alpha", format!("```\n{key}\n```\n{lineage}")),
    ] {
        let mut candidate = base_issue(n, &[], &[]);
        candidate.author = Some(Actor::human(author));
        candidate.body = body;
        f.github.0.lock().unwrap().issues.insert(n, candidate);
    }
    f.runner.run_once().await.unwrap();
    assert_eq!(f.github.0.lock().unwrap().created_issues.len(), 2);
    let events = f.telemetry.events();
    let anomalies: Vec<_> = events
        .iter()
        .filter(|e| {
            e.event == events::DECOMPOSITION_FAILED
                && e.level == LogLevel::Warn
                && e.fields["reason_code"] == "idempotency_marker_untrusted"
        })
        .collect();
    assert_eq!(anomalies.len(), 3);
    for n in 20..=22 {
        assert!(anomalies.iter().any(|e| {
            e.fields["details"]
                .as_str()
                .unwrap()
                .contains(&format!("#{n}"))
        }));
    }
}

#[tokio::test]
async fn split_only_the_proposing_bot_recovers_its_partial_split() {
    let (mut f, id) = pending_plan(dependent_children(Some(&["c2"]))).await;
    f.runner.config.agents.trusted_logins = vec!["alpha[bot]".into(), "peer[bot]".into()];
    send_command(&f, &format!("approve-split {id}"));
    {
        let mut state = f.github.0.lock().unwrap();
        state.comments.get_mut(&11).unwrap()[0].author = "alpha[bot]".into();
        for (n, login, local_id) in [(41, "alpha[bot]", "c2"), (42, "peer[bot]", "c1")] {
            let mut child = base_issue(n, &[], &[]);
            child.author = Some(Actor::bot(login));
            child.author_user_type = Some(fabrica_core::marker::ActorUserType::Bot);
            child.body = format!(
                "<!-- fabrica:idempotency v=1 key=decompose:11:{id}:{local_id} -->\n<!-- fabrica:lineage v=1 parent=#11 root=#11 depth=1 -->"
            );
            state.issues.insert(n, child);
        }
    }
    assert_eq!(f.runner.run_once().await.unwrap(), CycleOutcome::Idle);
    assert_eq!(f.github.0.lock().unwrap().created_issues, []);
    f.runner.ctx.agent_login = "alpha[bot]".into();
    f.runner.run_once().await.unwrap();
    let state = f.github.0.lock().unwrap();
    assert_eq!(state.created_issues.len(), 1);
    assert_eq!(state.created_issues[0].1, "Operation c1");
    let mutations = f.backlog.recorded_mutations.lock().unwrap();
    let BacklogMutation::Decompose {
        disposition:
            fabrica_core::backlog::ParentDisposition::RescopeParent {
                child_prerequisites,
                ..
            },
        children,
        ..
    } = &mutations[0]
    else {
        panic!("expected rescope")
    };
    assert_eq!(child_prerequisites, &[41]);
    assert_eq!(children[1].prerequisites, [41]);
    assert!(
        f.telemetry
            .events()
            .iter()
            .any(|e| e.event == events::DECOMPOSITION_FAILED
                && e.fields["reason_code"] == "idempotency_marker_untrusted"
                && e.fields["details"].as_str().unwrap().contains("#42"))
    );
}

#[tokio::test]
async fn split_commands_ignore_changed_payloads_and_issues_no_longer_awaiting_review() {
    let (mut f, id) = pending_split().await;
    send_command(&f, &format!("approve-split {id} d1=edited"));
    {
        let mut state = f.github.0.lock().unwrap();
        let proposal = &mut state.comments.get_mut(&11).unwrap()[0];
        proposal.body = proposal.body.replace("binary", "edited");
    }
    f.runner.run_once().await.unwrap();
    assert!(
        !f.telemetry
            .events()
            .iter()
            .any(|e| e.event == events::DECOMPOSITION_APPROVED)
    );
    send_command(&f, &format!("decline-split {id}"));
    f.github
        .0
        .lock()
        .unwrap()
        .issues
        .get_mut(&11)
        .unwrap()
        .labels
        .clear();
    f.runner.run_once().await.unwrap();
    assert_eq!(f.github.0.lock().unwrap().posted_comments, []);
}

fn assert_reason(f: &Fixture, event: &str, reason: &str) {
    let records = f.telemetry.events();
    let record = records.iter().find(|r| r.event == event).unwrap();
    assert_eq!(record.issue_number, Some(11));
    assert_eq!(record.fields["reason_code"], reason);
    assert!(record.issue_trace_id.is_some());
    assert!(
        !records
            .iter()
            .any(|r| r.event == events::DECOMPOSITION_PROPOSED)
    );
}

#[tokio::test]
async fn decomposition_honors_lineage_native_depth_and_label_authorization_before_drafting() {
    use std::fmt::Write as _;
    for (limit, native, lineage) in [
        (1, vec![2], 0),
        (1, vec![], 1),
        (2, vec![2, 1], 0),
        (2, vec![2, 1], 1),
        (2, vec![2], 2),
    ] {
        let mut f = fixture(DecompositionMode::Manual, true, vec![]);
        f.runner.config.decomposition.max_depth = limit;
        f.github.0.lock().unwrap().parents = native;
        if lineage > 0 {
            let mut state = f.github.0.lock().unwrap();
            let issue = state.issues.get_mut(&11).unwrap();
            issue.author = Some(Actor::human("agent-alpha"));
            write!(
                issue.body,
                "\n<!-- fabrica:lineage v=1 parent=#2 root=#2 depth={lineage} -->"
            )
            .unwrap();
        }
        f.runner.run_once().await.unwrap();
        assert_reason(&f, events::DECOMPOSITION_SKIPPED, "max_depth_exceeded");
    }
    let mut f = fixture(DecompositionMode::Manual, true, vec![]);
    f.github.0.lock().unwrap().label_actor = Some(Actor::bot("other[bot]"));
    f.runner.run_once().await.unwrap();
    assert!(
        f.github.0.lock().unwrap().posted_comments[0]
            .1
            .contains("authorized human")
    );
}

#[tokio::test]
async fn decomposition_binds_declines_to_trusted_proposals_issue_and_governing_blobs() {
    use fabrica_core::telemetry::sha256_hex;
    let proposal = comment("<!-- fabrica:decomposition v=1 id=dec-11-abcde123 hash=abcde1234567 trigger=manual_label state=proposed depth=1 -->".into());
    let issue = base_issue(11, &[], &[]);
    let issue_hash = sha256_hex(format!("{}\n{}", issue.title, issue.body.trim()).as_bytes());
    let adr_hash = sha256_hex(
        json!([["docs/adrs/0002-life.md", "a".repeat(40)]])
            .to_string()
            .as_bytes(),
    );
    let decline = comment(format!(
        "<!-- fabrica:decomposition-declined v=1 proposal=dec-11-abcde123 issue_hash={} adr_hash={} by=alice at=2026-01-02T03:04:05Z -->",
        &issue_hash[..12],
        &adr_hash[..12]
    ));
    for (history, cap, reason) in [
        (vec![proposal.clone()], 2, "already_proposed"),
        (
            vec![proposal.clone(), decline.clone()],
            2,
            "previously_declined",
        ),
        (
            vec![proposal.clone(), decline.clone()],
            1,
            "max_proposals_reached",
        ),
    ] {
        let mut f = fixture(DecompositionMode::Auto, false, vec![readiness()]);
        f.runner.config.decomposition.max_proposals_per_issue = cap;
        f.github.0.lock().unwrap().comments.insert(11, history);
        f.runner.run_once().await.unwrap();
        assert_reason(&f, events::DECOMPOSITION_SKIPPED, reason);
        if cap == 1 {
            assert!(f.github.0.lock().unwrap().issues[&11].has_any_label(&[LABEL_NEEDS_HUMAN]));
        }
    }
    for manual in [false, true] {
        let mut calls = vec![];
        if !manual {
            calls.insert(0, readiness());
        }
        let mut f = fixture(DecompositionMode::Auto, manual, calls);
        f.respond(|snapshot, _| Ok(snapshot.proposal(draft(None))));
        f.runner.config.decomposition.require_critique = false;
        {
            let mut state = f.github.0.lock().unwrap();
            if !manual {
                state
                    .issues
                    .get_mut(&11)
                    .unwrap()
                    .body
                    .push_str("Changed scope");
            }
            let mut forged = proposal.clone();
            forged.author = "outsider[bot]".into();
            state
                .comments
                .insert(11, vec![proposal.clone(), decline.clone(), forged]);
        }
        assert!(matches!(
            f.runner.run_once().await.unwrap(),
            CycleOutcome::DecompositionProposed { .. }
        ));
        assert!(
            f.telemetry
                .events()
                .iter()
                .any(|r| r.event == "marker.rejected")
        );
    }
}

#[tokio::test]
async fn decomposition_credit_stops_block_new_calls_but_preserve_completed_drafts() {
    use crate::runner::planning::PlanningAttempts;
    use StageOutcome::{Success, Timeout};
    use fabrica_core::decomposition::DecompositionRequest;
    for (outcome, primary, repair, run_limit, issue_limit, reason) in [
        (Success, 0.5, None, Some(5.0), None, "usage unavailable"),
        (Timeout, 0.5, None, Some(5.0), None, "usage unavailable"),
        (Success, 0.7, Some(0.1), Some(0.8), None, "exhausted"),
        (Success, 0.1, Some(0.2), Some(0.3), None, "exhausted"),
        (Success, 0.1, Some(0.2), None, Some(0.3), "exhausted"),
        (Timeout, 0.7, Some(0.1), None, Some(0.8), "exhausted"),
    ] {
        let mut f = fixture(
            DecompositionMode::Manual,
            true,
            vec![Box::new(move |_, req, budget| {
                let mut result = ok_stage_result(StageOutput::Decomposition(draft(None)), primary);
                budget.record_invocation(req.stage, Some(primary));
                budget.record_invocation(req.stage, repair);
                result.outcome = outcome;
                result.repaired = outcome.is_success();
                Ok(result)
            })],
        );
        f.runner.config.decomposition.max_credits = run_limit;
        let worktree = f.git.create_detached_readiness_worktree("preview").unwrap();
        let mut execution = PlanningAttempts {
            stages: f.runner.stages(),
            worktree: worktree.as_ref(),
            correlation: f.runner.issue_corr(11, None),
            host_profile: &f.runner.ctx.host_profile,
            copilot_home: None,
            overrides: &|_| PromptOverrides::default(),
        };
        let request = DecompositionRequest {
            issue_number: 11,
            trigger_source: TriggerSource::ManualLabel,
            delivery_surface: DeliverySurface::ParentIssueComment,
            seed_rationale: None,
            seed_subtasks: vec![],
            backlog_snapshot: BTreeMap::new(),
            config: f.runner.config.decomposition.clone(),
        };
        let mut prompt = PromptContext::default();
        let mut budget = IssueCreditBudget::new(issue_limit, 0.0);
        let result = execution
            .run(PlanningCall::Draft(&request), &prompt, &mut budget)
            .await;
        let error = if outcome.is_success() {
            prompt.candidate_proposal = json!(result.unwrap().0).to_string();
            execution
                .run(
                    PlanningCall::Critique(&BTreeSet::new()),
                    &prompt,
                    &mut budget,
                )
                .await
                .unwrap_err()
        } else {
            result.unwrap_err()
        };
        assert!(
            matches!(error, DecompositionStop::Failure(DecompositionFailure::CreditExceeded, ref detail) if detail.contains(reason)),
            "{error:?}"
        );
        worktree.cleanup().unwrap();
    }
}

#[tokio::test]
async fn decomposition_never_delivers_unapproved_or_over_budget_splits() {
    for (failure, reason) in [
        (DecompositionFailure::CritiqueRejected, "critique_rejected"),
        (
            DecompositionFailure::CritiqueUnconverged,
            "critique_unconverged",
        ),
        (DecompositionFailure::CreditExceeded, "credit_exceeded"),
    ] {
        let mut f = fixture(DecompositionMode::Auto, false, vec![readiness()]);
        f.respond(move |_, _| {
            Err(DecompositionStop::Failure(
                failure,
                "Planning stopped".into(),
            ))
        });
        f.runner.run_once().await.unwrap();
        assert_reason(&f, events::DECOMPOSITION_FAILED, reason);
        let state = f.github.0.lock().unwrap();
        assert_eq!(state.posted_comments.len(), 1);
        assert!(state.posted_comments[0].1.contains("Planning stopped"));
        assert!(
            !state.posted_comments[0]
                .1
                .contains("/fabrica approve-split")
        );
        assert!(
            !state.posted_comments[0]
                .1
                .contains("<!-- fabrica:decomposition")
        );
        assert_eq!(f.git.live_worktree_count(), 0);
    }
}
