use super::*;
use fabrica_core::merge_ci::{MergeCi, MergeCiUpdate, MergeKey, VerifiedMerge};
use fabrica_core::telemetry_api::ThroughputQuery;
use fabrica_telemetry::kpis::active::{
    ActiveBucketUnit, ActiveContributor, ActiveSamples, ActiveThroughputQuery,
};

#[tokio::test]
async fn active_throughput_separates_merge_and_execution_clocks() {
    exercise(Arc::new(InMemoryTelemetryStore::default())).await;
    exercise(Arc::new(SqliteTelemetryStore::open_in_memory().unwrap())).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        exercise(Arc::new(env.store.clone())).await;
        env.teardown().await;
    }
}

async fn exercise(store: Arc<dyn TelemetryStore>) {
    let a = "sample/alpha";
    let b = "sample/beta";
    let author = "writer[bot]";
    let at = dt("2024-03-01T00:00:00Z");
    let start = at - Duration::hours(1);
    let end = at + Duration::hours(1);
    for (repo, issue, pr, actor) in [
        (a, 1, 11, Some(author)),
        (a, 2, 11, Some(author)),
        (b, 1, 11, Some("github-merge-queue[bot]")),
        (a, 3, 13, Some("maintainer")),
        (a, 4, 14, None),
        (a, 5, 15, None),
    ] {
        let mut lc = make_lifecycle(repo, issue, IssueLifecycleStatus::Merged, Some(author), at);
        lc.pr_number = Some(pr);
        lc.handoff_at = (pr == 11).then_some(start);
        lc.merged_by = actor.map(str::to_owned);
        lc.has_runner_telemetry = true;
        if pr == 15 {
            lc.merged_at = None;
        } else {
            store
                .upsert_github_timeline_events(&[StoredGitHubTimelineEvent {
                    repo: repo.into(),
                    entity_type: "issue".into(),
                    entity_number: issue,
                    github_event_id: format!("snapshot:pr:{pr}:merged"),
                    event_type: "merged".into(),
                    actor: lc.merged_by.clone(),
                    label_name: None,
                    pr_number: Some(pr),
                    merge_commit_sha: Some("a".repeat(40)),
                    state_reason: None,
                    occurred_at: at,
                }])
                .await
                .unwrap();
        }
        store.upsert_issue_lifecycle(&lc).await.unwrap();
    }
    let span = |id, repo, agent, issue, stage, offset, minutes| {
        let mut e = make_event(
            id,
            events::COPILOT_COMPLETED,
            repo,
            agent,
            at + Duration::minutes(offset),
            Some(issue),
            Some(stage),
        );
        e.fields
            .insert("duration_ms".into(), json!(minutes * 60_000));
        e
    };
    let mut rows = vec![
        span("a", a, author, 8, Stage::Implementation, 30, 120),
        span("overlap", b, author, 9, Stage::Implementation, 15, 30),
        span("review", b, "peer", 10, Stage::Review, 75, 45),
        span("late", a, author, 1, Stage::Implementation, 60, 30),
        span("cleanup", b, "peer", 10, Stage::Followup, 30, 60),
    ];
    let mut nested = rows[1].clone();
    nested.event_id = "nested".into();
    nested.event = events::COMMAND_COMPLETED.into();
    nested.fields.insert("source".into(), json!("runner_gate"));
    rows.push(nested);
    store.ingest_events(&rows).await.unwrap();
    store.ingest_events(&rows).await.unwrap();
    let kpis = KpisQueryService::new(store.clone());
    let mut query = ActiveThroughputQuery {
        from: Some(start),
        to: Some(end),
        ..Default::default()
    };
    let series = kpis.active_throughput(&query, end).await.unwrap();
    let total = series.summary.unwrap();
    assert_eq!(total.autonomous_merged_prs, 2);
    assert_eq!(total.human_merged_prs, 1);
    assert_eq!(total.unknown_merger, 1);
    assert_eq!(series.unverified_merge_time, Some(1));
    assert_eq!(total.active_agent_hours, 2.0);
    assert_eq!(total.active_agents, 2);
    assert_eq!(total.prs_per_active_agent_hour, Some(1.0));
    assert_eq!(
        series.buckets[0].sample.prs_per_active_agent_hour,
        Some(0.0)
    );
    assert_eq!(series.buckets[1].sample.autonomous_merged_prs, 2);
    assert!(series.buckets.iter().all(|b| b.is_partial));
    query.agent = Some("peer".into());
    let peer = kpis
        .active_throughput(&query, end)
        .await
        .unwrap()
        .summary
        .unwrap();
    assert_eq!(peer.active_agent_hours, 0.5);
    assert_eq!(peer.prs_per_active_agent_hour, Some(0.0));
    query.agent = None;
    query.repo = Some(a.into());
    let scoped = kpis
        .active_throughput(&query, end)
        .await
        .unwrap()
        .summary
        .unwrap();
    assert_eq!(scoped.active_agent_hours, 1.5);
    assert_eq!(scoped.autonomous_merged_prs, 1);
    let legacy = kpis
        .get_kpis_throughput(
            &ThroughputQuery {
                repo: Some(a.into()),
                from: Some(start),
                to: Some(end),
                ..Default::default()
            },
            end,
        )
        .await
        .unwrap();
    assert_eq!(legacy.total_human_merged_prs, 3);
    assert_eq!(legacy.total_autonomous_merged_prs, 2);

    let mut gap = span("missing", a, author, 8, Stage::Feedback, 1, 10);
    gap.fields.remove("duration_ms");
    store.ingest_events(&[gap]).await.unwrap();
    let partial = kpis
        .active_throughput(&query, end)
        .await
        .unwrap()
        .summary
        .unwrap();
    assert_eq!(partial.missing_intervals, 1);
    assert_eq!(partial.prs_per_active_agent_hour, None);

    let mut invoked = span("interrupted", b, "peer", 10, Stage::Review, 2, 1);
    invoked.event = events::COPILOT_INVOKED.into();
    invoked.copilot_session_id = Some("session-b".into());
    query.repo = Some(b.into());
    store
        .ingest_events(std::slice::from_ref(&invoked))
        .await
        .unwrap();
    let partial = kpis
        .active_throughput(&query, end)
        .await
        .unwrap()
        .summary
        .unwrap();
    assert_eq!(partial.missing_intervals, 1);
    assert_eq!(partial.prs_per_active_agent_hour, None);
    invoked.event_id = "recovered".into();
    invoked.event = events::COPILOT_COMPLETED.into();
    invoked.ts += Duration::minutes(1);
    store.ingest_events(&[invoked]).await.unwrap();
    assert_eq!(
        kpis.active_throughput(&query, end)
            .await
            .unwrap()
            .summary
            .unwrap()
            .missing_intervals,
        0
    );
}

#[tokio::test]
async fn active_throughput_upgrade_preserves_boundaries_and_github_only_gaps() {
    const OLD: &str = r#"
        INSERT INTO telemetry_events (event_id, telemetry_schema_version, ts, level, event, agent,
            repo, run_id, stage, fields_json) VALUES
            ('old',1,'2024-02-01T10:00:00Z','info','stage.completed','writer','example/widget','r','implementation',
             '{"started_at":"2024-02-01T09:30:00Z","completed_at":"2024-02-01T10:00:00Z","phase":"setup"}'),
            ('wait',1,'2024-02-01T11:00:00Z','info','ci.run.completed','writer','example/widget','r','implementation',
             '{"duration_ms":3600000}');
        INSERT INTO merge_ci (repo,pr_number) VALUES ('example/widget', 8);
        INSERT INTO github_timeline_events (repo,entity_type,entity_number,github_event_id,event_type,actor,pr_number,occurred_at)
            VALUES ('example/widget','pr',8,'snapshot:pr:8:merged','merged','maintainer',8,'2024-02-01T11:00:00.000000000Z');
    "#;
    async fn check(store: Arc<dyn TelemetryStore>) {
        let kpis = KpisQueryService::new(store);
        let end = dt("2024-02-01T12:00:00Z");
        let query = ActiveThroughputQuery {
            from: Some(end - Duration::hours(3)),
            to: Some(end),
            ..Default::default()
        };
        let result = kpis
            .active_throughput(&query, end)
            .await
            .unwrap()
            .summary
            .unwrap();
        assert_eq!(result.active_agent_hours, 0.5);
        assert_eq!(result.untracked_merges, 1);
        assert_eq!(result.prs_per_active_agent_hour, None);
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("activity.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        init_sqlite_schema(&conn, 16);
        conn.execute_batch(OLD).unwrap();
    }
    check(Arc::new(SqliteTelemetryStore::open(&path).unwrap())).await;
    if let Some(env) = IsolatedPostgresSchema::empty(1).await {
        init_postgres_schema(env.store.pool(), 16).await;
        env.store.pool().execute(OLD).await.unwrap();
        env.store.migrate().await.unwrap();
        check(Arc::new(env.store.clone())).await;
        env.teardown().await;
    }
}

#[tokio::test]
async fn active_throughput_weights_rolling_hours_and_pins_drill_down() {
    let store = Arc::new(SqliteTelemetryStore::open_in_memory().unwrap());
    let kpis = KpisQueryService::new(store.clone());
    let start = dt("2024-02-01T00:00:00Z");
    let end = start + Duration::weeks(1);
    let mut query = ActiveThroughputQuery {
        from: Some(start),
        to: Some(end),
        rolling: Some("7d".into()),
        samples: Some(ActiveSamples::Merges),
        limit: Some(1),
        ..Default::default()
    };
    for (i, agent) in ["writer", "second"].iter().enumerate() {
        let repo = format!("example/{agent}");
        for n in 1..=2 {
            let at = start + Duration::days(n - 1);
            let issue = u64::try_from(n).unwrap();
            let key = MergeKey {
                repo: repo.clone(),
                pr_number: issue + 100,
            };
            let mut lc =
                make_lifecycle(&repo, issue, IssueLifecycleStatus::Merged, Some(agent), at);
            lc.handoff_at = Some(start - Duration::days(1));
            lc.has_runner_telemetry = true;
            store.upsert_issue_lifecycle(&lc).await.unwrap();
            let mut merged = make_event(
                &format!("merge-{agent}-{n}"),
                events::PR_MERGED,
                &repo,
                agent,
                at,
                Some(issue),
                None,
            );
            merged.pr_number = lc.pr_number;
            merged.merge_commit_sha = Some("a".repeat(40));
            let mut work = make_event(
                &format!("work-{agent}-{n}"),
                events::COMMAND_COMPLETED,
                &repo,
                agent,
                at + Duration::hours(4),
                Some(77),
                Some(Stage::CiFix),
            );
            work.fields
                .insert("duration_ms".into(), json!((2 * n - 1) * 3_600_000));
            work.fields.insert("source".into(), json!("runner_gate"));
            store.ingest_events(&[merged, work]).await.unwrap();
            store
                .record_merge_ci(MergeCiUpdate {
                    key: key.clone(),
                    checked_at: end,
                    next_check: None,
                    evidence: MergeCi {
                        delivery: Some(VerifiedMerge {
                            key,
                            default_branch: "main".into(),
                            sha: "a".repeat(40),
                            first_parent: "b".repeat(40),
                            merged_by: (*agent).into(),
                            merged_at: at,
                        }),
                        ..Default::default()
                    },
                })
                .await
                .unwrap();
        }
        let result = kpis.active_throughput(&query, end).await.unwrap();
        let summary = result.summary.unwrap();
        assert_eq!(summary.active_agents, i + 1);
        assert_eq!(summary.prs_per_active_agent_hour, Some(0.5));
        assert!(result.buckets[5].rolling.is_none());
        assert_eq!(result.buckets[6].sample.prs_per_active_agent_hour, None);
        assert_eq!(
            result.buckets[6]
                .rolling
                .as_ref()
                .unwrap()
                .prs_per_active_agent_hour,
            Some(0.5)
        );
    }
    query.sample_to = Some(start + Duration::days(1));
    let first = kpis.active_throughput(&query, end).await.unwrap();
    query.cursor = Some(first.next_cursor.unwrap());
    let second = kpis.active_throughput(&query, end).await.unwrap();
    assert!(second.next_cursor.is_none());
    assert!(
        matches!(&second.contributors[..], [ActiveContributor::Merge {repo,..}] if repo == "example/writer")
    );
    query.agent = Some("writer".into());
    assert!(kpis.active_throughput(&query, end).await.is_err());
    query.cursor = None;
    query.sample_to = None;
    query.to = Some(dt("2024-03-02T00:00:00Z"));
    query.bucket = Some(ActiveBucketUnit::Month);
    let months = kpis.active_throughput(&query, end).await.unwrap();
    assert_eq!(months.buckets.len(), 2);
    assert_eq!(months.buckets[0].sample.to, dt("2024-03-01T00:00:00Z"));
    assert!(!months.buckets[0].is_partial);
    assert!(months.buckets[1].is_partial);
}

#[tokio::test]
async fn active_throughput_withholds_truncated_results() {
    let store = Arc::new(SqliteTelemetryStore::open_in_memory().unwrap());
    let at = dt("2024-01-01T12:00:00Z");
    let records: Vec<_> = (0..=fabrica_core::telemetry_api::MAX_TOPOLOGY_UNITS)
        .map(|i| {
            let mut e = make_event(
                &format!("work-{i}"),
                events::COPILOT_COMPLETED,
                "sample/widget",
                "writer",
                at,
                None,
                Some(Stage::Implementation),
            );
            e.fields.insert("duration_ms".into(), json!(1));
            e
        })
        .collect();
    store.ingest_events(&records).await.unwrap();
    let result = KpisQueryService::new(store)
        .active_throughput(&ActiveThroughputQuery::default(), at + Duration::minutes(1))
        .await
        .unwrap();
    assert!(result.truncated);
    assert_eq!(result.evaluated, 10_000);
    assert!(result.summary.is_none() && result.buckets.is_empty());
}
