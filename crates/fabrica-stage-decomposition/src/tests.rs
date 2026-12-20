use super::*;
use fabrica_core::config::{DecompositionConfig, DecompositionMode};
use fabrica_core::decomposition::{DecompositionRequest, DeliverySurface, TriggerSource};
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry::redact_json_value;
use std::collections::VecDeque;

fn snapshot() -> PlanningSnapshot {
    let request = DecompositionRequest {
        issue_number: 11,
        trigger_source: TriggerSource::ProactiveGrooming,
        delivery_surface: DeliverySurface::GroomingProposalBundle,
        seed_rationale: None,
        seed_subtasks: vec![],
        backlog_snapshot: [(11, vec![]), (12, vec![11])].into(),
        config: DecompositionConfig {
            mode: DecompositionMode::Auto,
            ..Default::default()
        },
    };
    PlanningSnapshot {
        prompt: PromptContext {
            issue_number: 11,
            backlog_snapshot: json!(request.backlog_snapshot).to_string(),
            decomposition: request.config.clone(),
            ..Default::default()
        },
        request,
        issue_hash: "issue".into(),
        adr_hash: "adrs".into(),
        base_sha: "a".repeat(40),
        depth: 0,
        draft_model: "gpt-5".into(),
        critique_model: "claude-sonnet-4".into(),
    }
}

fn draft(blocker: &str) -> StageOutput {
    let child = |id: &str| {
        json!({
            "local_id":id, "title":format!("Operation {id}"), "scope_summary":"Vertical slice",
            "acceptance_criteria":["Works"], "subsystems":["agent"],
            "estimated_review_surface":{"files_changed_band":"small","crates_or_dirs":["src"],"risk_level":"low"},
            "depends_on_local":[], "depends_on_existing":[], "requires_human_merge":false,
            "body_markdown":"Verify the operation."
        })
    };
    StageOutput::Decomposition(serde_json::from_value(json!({
        "stage":"decomposition","schema_version":1,"summary":"Two increments","verdict":"proposed",
        "rationale":"Integrated","parent_disposition":"rescope_parent",
        "parent_depends_on_local":[blocker],"children":[child("c1"),child("c2")],
        "downstream_prerequisite_rewrites":[{"downstream_issue":12,"keep_parent":true,
            "replace_parent_with_local":["c2"],"rationale":"Needs export"}]
    })).unwrap())
}

fn critique(verdict: &str, target: &str) -> StageOutput {
    StageOutput::DecompositionCritique(serde_json::from_value(json!({
        "schema_version":1,"stage":"decomposition_critique","summary":"Review","verdict":verdict,
        "findings":[{"severity":if verdict=="approve" {"non_blocking"} else {"blocking"},
            "category":"scope_gap","target":target,"message":"Include integration tests"}],
        "missing_decisions":[]
    })).unwrap())
}

#[derive(Default)]
struct Execution {
    outputs: VecDeque<Result<StageOutput, Stop>>,
    calls: Vec<(String, String)>,
    rounds: Vec<u32>,
}

impl PlanningExecution for Execution {
    fn run<'a>(
        &'a mut self,
        call: PlanningCall<'a>,
        prompt: &'a PromptContext,
        budget: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<(StageOutput, u64), Stop>> {
        Box::pin(async move {
            match call {
                PlanningCall::Draft(request) => assert_eq!(request.backlog_snapshot[&12], [11]),
                PlanningCall::Critique(targets) => assert!(targets.contains("c2")),
            }
            self.calls.push((
                prompt.candidate_proposal.clone(),
                prompt.critique_feedback.clone(),
            ));
            budget.record_invocation(call.stage(), Some(0.5));
            Ok((self.outputs.pop_front().expect("unexpected attempt")?, 25))
        })
    }

    fn redact(&self, value: &serde_json::Value) -> serde_json::Value {
        let mut redactor = SecretRedactor::new();
        redactor.register_str("Integrated");
        redact_json_value(value, &redactor)
    }

    fn emit(&mut self, event: &Event<'_>) {
        if let Event::CritiqueCompleted {
            round, duration_ms, ..
        } = event
        {
            assert_eq!(*duration_ms, 25);
            self.rounds.push(*round);
        }
    }
}

#[tokio::test]
async fn revises_the_reviewed_candidate_and_hashes_only_the_redacted_final_plan() {
    let mut execution = Execution {
        outputs: [
            draft("c1"),
            critique("revise", "c2"),
            draft("c2"),
            critique("approve", "c2"),
        ]
        .map(Ok)
        .into(),
        ..Default::default()
    };
    let mut budget = IssueCreditBudget::new(Some(3.0), 1.0);
    let mut input = snapshot();
    let proposal = SplitPlanner
        .plan(&input, &mut execution, &mut budget)
        .await
        .unwrap();
    assert_eq!(execution.rounds, [0, 1]);
    assert_eq!(budget.spent(), 3.0);
    assert_eq!(execution.calls[0].0, "");
    assert!(
        execution.calls[1]
            .0
            .contains(r#""parent_depends_on_local":["c1"]"#)
    );
    assert_eq!(execution.calls[1].0, execution.calls[2].0);
    assert!(execution.calls[2].1.contains("Include integration tests"));
    assert!(
        execution.calls[3]
            .0
            .contains(r#""parent_depends_on_local":["c2"]"#)
    );
    assert_eq!(proposal.plan.parent_depends_on_local, ["c2"]);
    assert_eq!(proposal.plan.rationale, "[REDACTED]");
    assert!(!proposal.payload.contains("Integrated"));
    assert_eq!(proposal.critique.unwrap().verdict, CritiqueVerdict::Approve);
    assert_eq!(proposal.base_sha, input.base_sha);
    assert_eq!(proposal.id, format!("dec-11-{}", &proposal.hash[..8]));
    input.request.trigger_source = TriggerSource::ManualLabel;
    input.request.delivery_surface = DeliverySurface::ParentIssueComment;
    input.request.config.require_critique = false;
    execution.outputs.push_back(Ok(draft("c2")));
    let direct = SplitPlanner
        .plan(
            &input,
            &mut execution,
            &mut IssueCreditBudget::new(None, 0.0),
        )
        .await
        .unwrap();
    assert_eq!(direct.id, proposal.id);
    assert_eq!(direct.payload, proposal.payload);
    assert!(direct.critique.is_none());
}

#[tokio::test]
async fn invalid_plans_and_unapproved_critiques_cannot_return_a_proposal() {
    for (outputs, expected) in [
        (vec![draft("c9")], Failure::SchemaInvalid),
        (
            vec![draft("c1"), critique("approve", "c9")],
            Failure::SchemaInvalid,
        ),
        (
            vec![draft("c1"), critique("reject", "c2")],
            Failure::CritiqueRejected,
        ),
        (
            vec![draft("c1"), critique("revise", "c2")],
            Failure::CritiqueUnconverged,
        ),
    ] {
        let mut input = snapshot();
        input.request.config.max_critique_rounds = 0;
        let mut execution = Execution {
            outputs: outputs.into_iter().map(Ok).collect(),
            ..Default::default()
        };
        let result = SplitPlanner
            .plan(
                &input,
                &mut execution,
                &mut IssueCreditBudget::new(None, 0.0),
            )
            .await;
        let Err(Stop::Failure(reason, _)) = result else {
            panic!("{result:?}")
        };
        assert_eq!(json!(reason), json!(expected));
    }
}

#[tokio::test]
async fn disabled_triggers_and_spent_issue_allowances_never_start_a_draft() {
    let mut input = snapshot();
    let mut execution = Execution::default();
    let mut budget = IssueCreditBudget::new(Some(1.0), 1.0);
    input.request.config.mode = DecompositionMode::Off;
    assert!(matches!(
        SplitPlanner.plan(&input, &mut execution, &mut budget).await,
        Err(Stop::Skip(Skip::Disabled, _))
    ));
    input.request.config.mode = DecompositionMode::Manual;
    input.request.trigger_source = TriggerSource::Stage2TooComplex;
    assert!(matches!(
        SplitPlanner.plan(&input, &mut execution, &mut budget).await,
        Err(Stop::Skip(Skip::Disabled, _))
    ));
    input.request.config.mode = DecompositionMode::Auto;
    assert!(matches!(
        SplitPlanner.plan(&input, &mut execution, &mut budget).await,
        Err(Stop::Failure(Failure::CreditExceeded, _))
    ));
    assert_eq!(execution.calls, []);
}

#[tokio::test]
async fn cancellation_or_exhaustion_stops_before_another_call() {
    for cancelled in [true, false] {
        let mut input = snapshot();
        input.request.config.max_credits = Some(1.0);
        let mut execution = Execution {
            outputs: [
                Ok(draft("c1")),
                if cancelled {
                    Err(Stop::Cancelled)
                } else {
                    Ok(critique("revise", "c2"))
                },
            ]
            .into(),
            ..Default::default()
        };
        let result = SplitPlanner
            .plan(
                &input,
                &mut execution,
                &mut IssueCreditBudget::new(None, 0.0),
            )
            .await;
        if cancelled {
            assert!(matches!(result, Err(Stop::Cancelled)));
        } else {
            assert!(matches!(
                result,
                Err(Stop::Failure(Failure::CreditExceeded, _))
            ));
        }
        assert_eq!(execution.calls.len(), 2);
    }
}
