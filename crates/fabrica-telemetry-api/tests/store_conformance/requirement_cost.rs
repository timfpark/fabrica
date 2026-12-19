use super::*;
use fabrica_core::delivery_cost::DeliveryCostQuery;
use fabrica_core::requirement_cost::RequirementCostQuery;
use fabrica_core::stage::ReasoningStage;

const REPO: &str = "sample/requirements";

fn scope() -> RequirementCostQuery {
    let from = dt("2026-05-01T00:00:00Z");
    RequirementCostQuery {
        scope: DeliveryCostQuery {
            repo: Some(REPO.into()),
            author: None,
            from,
            to: from + Duration::days(1),
        },
        verified_unsplit: BTreeSet::new(),
        native_parents: BTreeSet::new(),
    }
}

fn call(n: u64, stage: ReasoningStage, credits: Option<u32>) -> LogRecord {
    let id = format!("cost-{n}-{stage}");
    let mut e = make_event(
        &id,
        events::COPILOT_COMPLETED,
        REPO,
        "worker",
        scope().scope.from - Duration::days(3),
        Some(n),
        None,
    );
    e.stage = Some(stage.into());
    e.copilot_session_id = Some(id);
    e.fields.insert("ai_credits".into(), json!(credits));
    e
}

async fn deliver(store: &dyn TelemetryStore, n: u64, days: i64, credits: Option<u32>) {
    let merge = scope().scope.from + Duration::days(days);
    let mut lc = make_lifecycle(REPO, n, IssueLifecycleStatus::Merged, Some("worker"), merge);
    lc.has_runner_telemetry = true;
    store.upsert_issue_lifecycle(&lc).await.unwrap();
    let mut e = call(n, Stage::Implementation.into(), credits);
    e.pr_number = lc.pr_number;
    store.ingest_events(&[e]).await.unwrap();
}

async fn split(store: &dyn TelemetryStore, parent: u64, children: &[u64], disposition: &str) {
    let plan = call(parent, ReasoningStage::Decomposition, Some(3));
    let critique = call(parent, ReasoningStage::DecompositionCritique, Some(1));
    let mut records = vec![plan.clone(), critique];
    let id = format!("dec-{parent}-1234abcd");
    for (name, offset, fields) in [
        (events::DECOMPOSITION_STARTED, -1, json!({})),
        (
            events::DECOMPOSITION_CRITIQUE_COMPLETED,
            1,
            json!({"round":0}),
        ),
        (
            events::DECOMPOSITION_PROPOSED,
            2,
            json!({"child_count":children.len(),"parent_disposition":disposition}),
        ),
        (
            events::DECOMPOSITION_APPROVED,
            3,
            json!({"approver":"maintainer"}),
        ),
        (
            events::DECOMPOSITION_MATERIALIZED,
            4,
            json!({"child_issues":children,"parent_disposition":disposition,"rewritten_downstream_issues":[90]}),
        ),
    ] {
        let mut e = make_event(
            &format!("{parent}-{name}"),
            name,
            REPO,
            "worker",
            plan.ts + Duration::minutes(offset),
            Some(parent),
            None,
        );
        e.fields.clone_from(fields.as_object().unwrap());
        e.fields.insert("proposal_id".into(), json!(id));
        records.push(e);
    }
    let mut replay = plan.clone();
    replay.event_id.push_str("-replay");
    records.push(replay);
    let mut receipt = records
        .iter()
        .find(|e| e.event == events::DECOMPOSITION_MATERIALIZED)
        .unwrap()
        .clone();
    receipt.event_id.push_str("-replay");
    records.push(receipt);
    let mut preview = plan;
    preview.event_id.push_str("-preview");
    preview.copilot_session_id = Some(preview.event_id.clone());
    preview.ts -= Duration::hours(1);
    records.push(preview);
    store.ingest_events(&records).await.unwrap();
    store.ingest_events(&records).await.unwrap();
}

#[tokio::test]
async fn requirement_cost_store_conformance() {
    exercise(&InMemoryTelemetryStore::default()).await;
    exercise(&SqliteTelemetryStore::open_in_memory().unwrap()).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        exercise(&env.store).await;
        env.teardown().await;
    }
}

async fn exercise(store: &dyn TelemetryStore) {
    requirement_cost_gaps(store).await;
    let mut query = scope();
    split(store, 1, &[2, 3, 4, 5, 6], "replace_with_children").await;
    let closed = make_lifecycle(
        REPO,
        1,
        IssueLifecycleStatus::Closed,
        None,
        query.scope.from - Duration::days(2),
    );
    store.upsert_issue_lifecycle(&closed).await.unwrap();
    query.native_parents.insert((REPO.into(), 2, 1));
    for n in 2..=5 {
        deliver(store, n, -1, Some(25)).await;
    }
    let mut april = query.clone();
    april.scope.to = query.scope.from;
    april.scope.from -= Duration::days(1);
    let totals = store
        .requirement_costs(&april)
        .await
        .unwrap()
        .totals
        .unwrap();
    assert_eq!((totals.completed, totals.pending.len()), (0, 1));
    assert_eq!(totals.credits_per_requirement(), None);

    deliver(store, 6, 0, Some(25)).await;
    let totals = store
        .requirement_costs(&query)
        .await
        .unwrap()
        .totals
        .unwrap();
    assert_eq!((totals.completed, totals.measured), (1, 1));
    assert_eq!(totals.completed_at[&(REPO.into(), 1)], query.scope.from);
    assert_eq!((totals.required_members, totals.measured_members), (5, 5));
    assert_eq!(totals.credits_per_requirement(), Some(129.0));
    assert_eq!(
        store
            .requirement_costs(&april)
            .await
            .unwrap()
            .totals
            .unwrap()
            .completed,
        0
    );

    split(store, 10, &[11, 12], "rescope_parent").await;
    split(store, 11, &[13, 14], "replace_with_children").await;
    for n in [12, 13, 14] {
        deliver(store, n, -1, Some(2)).await;
    }
    let totals = store
        .requirement_costs(&query)
        .await
        .unwrap()
        .totals
        .unwrap();
    assert!(totals.pending.contains(&(REPO.into(), 10)));
    deliver(store, 10, 0, Some(4)).await;
    deliver(store, 90, 0, Some(3)).await;
    query.verified_unsplit.insert((REPO.into(), 90));
    let totals = store
        .requirement_costs(&query)
        .await
        .unwrap()
        .totals
        .unwrap();
    assert_eq!((totals.completed, totals.measured), (3, 3));
    assert_eq!(totals.credits_per_requirement(), Some(50.0));

    let missing = call(13, Stage::Review.into(), None);
    store.ingest_events(&[missing]).await.unwrap();
    let totals = store
        .requirement_costs(&query)
        .await
        .unwrap()
        .totals
        .unwrap();
    assert_eq!((totals.completed, totals.measured), (3, 2));
    assert_eq!(totals.coverage(), Some(2.0 / 3.0));
    assert_eq!(totals.credits_per_requirement(), Some(66.0));
    assert_eq!((totals.required_members, totals.measured_members), (10, 9));
    assert_eq!(totals.partial_credits, 18.0);

    let mut conflict = call(1, ReasoningStage::DecompositionCritique, Some(4));
    conflict.event_id.push_str("-conflict");
    store.ingest_events(&[conflict]).await.unwrap();
    let totals = store
        .requirement_costs(&query)
        .await
        .unwrap()
        .totals
        .unwrap();
    assert_eq!(
        (totals.completed, totals.measured, totals.missing_planning),
        (3, 1, 1)
    );
    assert_eq!(totals.conflicted_invocations, 1);

    query.native_parents.insert((REPO.into(), 3, 10));
    let totals = store
        .requirement_costs(&query)
        .await
        .unwrap()
        .totals
        .unwrap();
    assert_eq!(totals.credits_per_requirement(), Some(3.0));
    assert!(totals.ambiguous.contains(&(REPO.into(), 1)));
    assert!(totals.ambiguous.contains(&(REPO.into(), 10)));
    query.scope.author = Some("worker".into());
    assert!(matches!(
        store.requirement_costs(&query).await,
        Err(TelemetryStoreError::Validation(_))
    ));
}

async fn requirement_cost_gaps(store: &dyn TelemetryStore) {
    let repo = "sample/requirement-gaps";
    let mut query = scope();
    query.scope.repo = Some(repo.into());
    let at = query.scope.from;
    let untracked = make_lifecycle(repo, 1, IssueLifecycleStatus::Merged, None, at);
    let empty = UnitTopologyProjection {
        repo: repo.into(),
        workflow: untracked.workflow.clone(),
        unit_key: untracked.issue_trace_id.clone(),
        issue_number: Some(1),
        has_runner_telemetry: false,
        stage_executions: Vec::new(),
        transitions: Vec::new(),
        loop_cycles: Vec::new(),
    };
    store
        .replace_unit_topology_projection(&empty, Some(&untracked))
        .await
        .unwrap();
    let backfilling = make_lifecycle(repo, 2, IssueLifecycleStatus::Merged, None, at);
    store.upsert_issue_lifecycle(&backfilling).await.unwrap();
    let mut tracked = make_lifecycle(repo, 3, IssueLifecycleStatus::Merged, None, at);
    tracked.has_runner_telemetry = true;
    store.upsert_issue_lifecycle(&tracked).await.unwrap();

    query.verified_unsplit = (1..=3).map(|n| (repo.into(), n)).collect();
    let totals = store
        .requirement_costs(&query)
        .await
        .unwrap()
        .totals
        .unwrap();
    assert_eq!((totals.required_members, totals.measured_members), (3, 0));
    assert_eq!(
        (totals.untracked, totals.backfilling, totals.no_invocations),
        (1, 1, 1)
    );
    assert_eq!((totals.completed, totals.measured), (3, 0));
    assert_eq!(totals.unpriced, query.verified_unsplit);
}

#[tokio::test]
async fn requirement_cost_does_not_infer_roots_or_cross_repository_boundaries() {
    let store = SqliteTelemetryStore::open_in_memory().unwrap();
    let mut query = scope();
    deliver(&store, 1, 0, Some(5)).await;
    deliver(&store, 2, 0, Some(7)).await;
    let mut rejection = make_event(
        "rejection",
        events::MARKER_REJECTED,
        REPO,
        "worker",
        query.scope.from,
        Some(2),
        None,
    );
    rejection
        .fields
        .insert("marker_kind".into(), json!("lineage"));
    store.ingest_events(&[rejection]).await.unwrap();
    query.verified_unsplit.insert((REPO.into(), 2));
    let other = "sample/other";
    let mut lc = make_lifecycle(
        other,
        1,
        IssueLifecycleStatus::Merged,
        None,
        query.scope.from,
    );
    lc.has_runner_telemetry = true;
    store.upsert_issue_lifecycle(&lc).await.unwrap();
    let mut zero = make_event(
        "other",
        events::COPILOT_COMPLETED,
        other,
        "worker",
        query.scope.from,
        Some(1),
        Some(Stage::Implementation),
    );
    zero.fields.insert("ai_credits".into(), json!(0));
    store.ingest_events(&[zero]).await.unwrap();
    query.verified_unsplit.insert((other.into(), 1));
    let totals = store
        .requirement_costs(&query)
        .await
        .unwrap()
        .totals
        .unwrap();
    assert_eq!(totals.credits_per_requirement(), None);
    assert_eq!(totals.ambiguous.len(), 2);
    query.scope.repo = None;
    let totals = store
        .requirement_costs(&query)
        .await
        .unwrap()
        .totals
        .unwrap();
    assert_eq!(totals.credits_per_requirement(), Some(0.0));
    assert_eq!(totals.completed, 1);
}

#[tokio::test]
async fn requirement_cost_bounds_expanded_members_even_without_deliveries() {
    use fabrica_core::telemetry_api::MAX_TOPOLOGY_UNITS;
    let store = InMemoryTelemetryStore::default();
    let mut query = scope();
    for n in 1..=u64::try_from(MAX_TOPOLOGY_UNITS).unwrap() {
        query.native_parents.insert((REPO.into(), n + 1, n));
    }
    let snapshot = store.requirement_costs(&query).await.unwrap();
    assert_eq!(snapshot.expanded_issues, MAX_TOPOLOGY_UNITS + 1);
    assert!(snapshot.totals.is_none());
}
