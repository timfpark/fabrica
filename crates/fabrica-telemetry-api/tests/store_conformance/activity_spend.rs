use super::*;
use fabrica_core::activity_spend::{ActivitySpendQuery, SpendClass};

#[tokio::test]
async fn activity_spend_reclassifies_without_moving_or_duplicating_charges() {
    exercise(Arc::new(InMemoryTelemetryStore::default())).await;
    exercise(Arc::new(SqliteTelemetryStore::open_in_memory().unwrap())).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        exercise(Arc::new(env.store.clone())).await;
        env.teardown().await;
    }
}

#[allow(clippy::float_cmp)] // Exact integer charges.
async fn exercise(store: Arc<dyn TelemetryStore>) {
    use IssueLifecycleStatus::{AwaitingHumanMerge, Closed, Escalated, InProgress, Merged};
    use SpendClass::{Abandoned, Delivered, Pending, PostMerge, Unknown, Unsuccessful};

    let repo = "sample/one";
    let other = "sample/two";
    let from = dt("2026-04-01T00:00:00Z");
    let to = from + Duration::days(1);
    let query = ActivitySpendQuery {
        repo: Some(repo.into()),
        agent: None,
        model: None,
        from,
        to,
    };
    let close = |number, kind: &str, reason: Option<&str>| StoredGitHubTimelineEvent {
        repo: repo.into(),
        entity_type: kind.into(),
        entity_number: number,
        github_event_id: format!("close-{number}"),
        event_type: "closed".into(),
        occurred_at: to,
        state_reason: reason.map(str::to_owned),
        actor: None,
        pr_number: (kind == "pr").then_some(number),
        label_name: None,
        merge_commit_sha: None,
    };
    store
        .upsert_github_timeline_events(&[
            close(2, "issue", Some("not_planned")),
            close(3, "issue", Some("not_planned")),
            close(104, "pr", None),
        ])
        .await
        .unwrap();
    let mut records = Vec::new();
    for (n, status) in [
        (1, InProgress),
        (2, Closed),
        (3, Closed),
        (4, Closed),
        (5, AwaitingHumanMerge),
        (6, Escalated),
        (7, Merged),
        (8, Closed),
    ] {
        let mut lc = make_lifecycle(repo, n, status, Some("writer"), from);
        lc.closed_at = (status == Closed).then_some(to);
        if matches!(n, 2 | 3) {
            lc.pr_number = None;
        }
        store.upsert_issue_lifecycle(&lc).await.unwrap();
        let mut call = make_event(
            &format!("call-{n}"),
            events::COPILOT_COMPLETED,
            repo,
            "writer",
            from,
            Some(n),
            Some(Stage::Implementation),
        );
        call.copilot_session_id = Some(call.event_id.clone());
        call.fields.insert("ai_credits".into(), json!(n));
        if n == 1 {
            call.fields.insert("outcome".into(), json!("failed"));
        }
        if n == 4 {
            call.pr_number = lc.pr_number;
            call.fields.insert("outcome".into(), json!("cancelled"));
        }
        records.push(call);
    }
    let mut split = make_event(
        "split",
        events::DECOMPOSITION_MATERIALIZED,
        repo,
        "planner",
        to,
        Some(3),
        None,
    );
    split
        .fields
        .insert("parent_disposition".into(), json!("replace_with_children"));
    let mut follow = make_event(
        "follow",
        events::COPILOT_COMPLETED,
        repo,
        "peer",
        from + Duration::seconds(1),
        None,
        Some(Stage::Followup),
    );
    follow.pr_number = Some(107);
    follow.fields.insert("credits".into(), json!(9));
    follow.fields.insert("model".into(), json!("small"));
    let mut replay = records[0].clone();
    replay.event_id = "replay".into();
    let mut isolated = replay.clone();
    isolated.event_id = "isolated".into();
    isolated.repo = other.into();
    isolated.issue_trace_id = Some(compute_issue_trace_id(other, 1));
    store
        .upsert_issue_lifecycle(&make_lifecycle(other, 1, Merged, None, from))
        .await
        .unwrap();
    let mut missing = make_event(
        "missing",
        events::COPILOT_COMPLETED,
        repo,
        "peer",
        from,
        Some(5),
        Some(Stage::Review),
    );
    let mut zero = missing.clone();
    zero.event_id = "zero".into();
    zero.fields.insert("ai_credits".into(), json!(0));
    missing.fields.insert("ai_credits".into(), json!(-1));
    let mut outside = follow.clone();
    outside.ts = to;
    outside.event_id = "outside".into();
    let mut unrelated = follow.clone();
    unrelated.workflow = WorkflowId::new("other").unwrap();
    unrelated.event_id = "other-workflow".into();
    records.extend([
        replay, isolated, split, follow, missing, zero, outside, unrelated,
    ]);
    store.ingest_events(&records).await.unwrap();
    store.ingest_events(&records).await.unwrap();
    let snapshot = store.activity_spend(&query).await.unwrap();
    let totals = snapshot.totals.unwrap();
    assert_eq!(
        (totals.period.invocations, totals.period.missing_usage),
        (11, 1)
    );
    assert_eq!(totals.period.measured_credits, 45.0);
    assert_eq!(totals.recorded.measured_credits, 46.0);
    for (class, credits) in [
        (Unsuccessful, 1.0),
        (Abandoned, 6.0),
        (Unknown, 11.0),
        (Pending, 11.0),
        (Delivered, 7.0),
        (PostMerge, 9.0),
    ] {
        assert_eq!(
            totals.classes[&class].measured_credits, credits,
            "{class:?}"
        );
    }
    assert_eq!(totals.classes[&Pending].missing_usage, 1);
    assert_eq!(totals.classes[&Pending].invocations, 4);
    assert_eq!(totals.share(PostMerge), Some(0.2));
    assert_eq!(
        totals
            .groups
            .values()
            .map(|g| g.measured_credits)
            .sum::<f64>(),
        45.0
    );

    let all = ActivitySpendQuery {
        repo: None,
        ..query.clone()
    };
    let totals = store.activity_spend(&all).await.unwrap().totals.unwrap();
    assert_eq!(totals.period.measured_credits, 46.0);
    assert_eq!(totals.classes[&Delivered].measured_credits, 8.0);
    let writer = ActivitySpendQuery {
        agent: Some("writer".into()),
        ..query.clone()
    };
    let summary = KpisQueryService::new(store.clone())
        .get_kpis_summary(
            &TimeRangeQuery {
                repo: writer.repo.clone(),
                agent: writer.agent.clone(),
                from: Some(from),
                to: Some(to - Duration::microseconds(1)),
            },
            to,
        )
        .await
        .unwrap();
    let totals = store.activity_spend(&writer).await.unwrap().totals.unwrap();
    assert_eq!(totals.recorded.measured_credits, summary.total_ai_credits);
    assert_eq!(
        totals
            .classes
            .values()
            .map(|v| v.measured_credits)
            .sum::<f64>(),
        summary.total_ai_credits - 1.0
    );
    let peer = ActivitySpendQuery {
        agent: Some("peer".into()),
        model: Some("small".into()),
        ..query.clone()
    };
    let totals = store.activity_spend(&peer).await.unwrap().totals.unwrap();
    assert_eq!(totals.period.invocations, 1);
    assert_eq!(
        totals.groups.keys().next().unwrap().stage,
        Some(Stage::Followup.into())
    );

    for n in [1, 5] {
        store
            .upsert_issue_lifecycle(&make_lifecycle(
                repo,
                n,
                Merged,
                None,
                to + Duration::days(2),
            ))
            .await
            .unwrap();
    }
    let totals = store.activity_spend(&query).await.unwrap().totals.unwrap();
    assert_eq!(totals.classes[&Unsuccessful].invocations, 0);
    assert_eq!(totals.classes[&Delivered].measured_credits, 13.0);
    assert_eq!(totals.classes[&Delivered].missing_usage, 1);
    assert_eq!(totals.period.measured_credits, 45.0);

    let mut reopened = close(104, "pr", None);
    reopened.event_type = "reopened".into();
    reopened.github_event_id = "reopen-104".into();
    reopened.occurred_at = to + Duration::hours(1);
    store
        .upsert_github_timeline_events(&[reopened])
        .await
        .unwrap();
    let mut conflict = records[0].clone();
    conflict.event_id = "conflict".into();
    conflict.fields.insert("ai_credits".into(), json!(10));
    store.ingest_events(&[conflict]).await.unwrap();
    let totals = store.activity_spend(&query).await.unwrap().totals.unwrap();
    assert_eq!(totals.conflicted_invocations, 1);
    assert_eq!(totals.period.measured_credits, 44.0);
    assert_eq!(totals.classes[&Unknown].missing_usage, 1);
    assert_eq!(totals.classes[&Abandoned].measured_credits, 2.0);
    assert_eq!(totals.classes[&Unsuccessful].measured_credits, 4.0);
    let invalid = ActivitySpendQuery {
        to: from + Duration::days(91),
        ..query
    };
    assert!(matches!(
        store.activity_spend(&invalid).await,
        Err(TelemetryStoreError::Validation(_))
    ));
}

#[tokio::test]
async fn activity_spend_withholds_totals_on_link_overflow() {
    use fabrica_core::telemetry_api::MAX_TOPOLOGY_UNITS;

    let store = InMemoryTelemetryStore::default();
    let from = dt("2026-04-01T00:00:00Z");
    let calls: Vec<_> = (1..=u64::try_from(MAX_TOPOLOGY_UNITS + 1).unwrap())
        .map(|n| {
            make_event(
                &n.to_string(),
                events::COPILOT_COMPLETED,
                "sample/large",
                "writer",
                from,
                Some(n),
                None,
            )
        })
        .collect();
    store.ingest_events(&calls).await.unwrap();
    let result = store
        .activity_spend(&ActivitySpendQuery {
            repo: None,
            agent: None,
            model: None,
            from,
            to: from + Duration::days(1),
        })
        .await
        .unwrap();
    assert_eq!(result.units, MAX_TOPOLOGY_UNITS + 1);
    assert!(result.totals.is_none());
}
