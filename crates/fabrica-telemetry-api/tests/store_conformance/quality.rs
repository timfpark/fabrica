use super::*;
use fabrica_core::merge_ci::{
    CiJob, CiOutcome, CiRun, MergeCi, MergeCiUpdate, MergeKey, VerifiedMerge,
};
use fabrica_core::regression::{Decision, RegressionEvidence, RegressionUpdate, Report};
use fabrica_core::reversal::{History, Reversal, ReversalEvidence, ReversalUpdate};
use fabrica_telemetry::kpis::quality::{QualityQuery, QualitySamples, QualitySignal};

const REPO: &str = "sample/alpha";

#[tokio::test]
async fn quality_uses_original_merge_cohorts_and_independent_coverage() {
    let expected = exercise(Arc::new(InMemoryTelemetryStore::default())).await;
    assert_eq!(
        exercise(Arc::new(SqliteTelemetryStore::open_in_memory().unwrap())).await,
        expected
    );
    if let Some(env) = IsolatedPostgresSchema::empty(1).await {
        init_postgres_schema(env.store.pool(), 21).await;
        env.store.migrate().await.unwrap();
        assert_eq!(exercise(Arc::new(env.store.clone())).await, expected);
        env.teardown().await;
    }
}

async fn seed(store: &dyn TelemetryStore, repo: &str, n: u64, at: DateTime<Utc>) {
    let mut lc = make_lifecycle(repo, n, IssueLifecycleStatus::Merged, Some("writer"), at);
    lc.merged_by = Some("human".into());
    lc.handoff_at = lc.pr_opened_at;
    store.upsert_issue_lifecycle(&lc).await.unwrap();
    let mut event = make_event(
        &format!("{repo}-{n}"),
        events::COPILOT_INVOKED,
        repo,
        "writer",
        at - Duration::hours(1),
        Some(n),
        Some(Stage::Implementation),
    );
    event.fields.insert(
        "model".into(),
        json!(if n == 2 { "first" } else { "other" }),
    );
    let mut repeat = event.clone();
    repeat.event_id.push_str("-retry");
    repeat.ts += Duration::minutes(1);
    repeat.fields.insert("model".into(), json!("retry"));
    let mut reconciled = make_event(
        &format!("{repo}-human-{n}"),
        events::PR_MERGED_RECONCILED,
        repo,
        "observer",
        at,
        Some(n),
        None,
    );
    reconciled.pr_number = lc.pr_number;
    store
        .ingest_events(&[event, repeat, reconciled])
        .await
        .unwrap();
    let delivery = VerifiedMerge {
        key: MergeKey {
            repo: repo.into(),
            pr_number: n + 100,
        },
        default_branch: "stable".into(),
        sha: format!("{n:040x}"),
        first_parent: format!("{:040x}", n - 1),
        merged_by: "human".into(),
        merged_at: at,
    };
    let checked_at = at + Duration::days(7);
    let mut ci = MergeCi {
        delivery: Some(delivery.clone()),
        run: Some(CiRun {
            workflow_id: 1,
            run_id: n,
            attempt: 1,
            created_at: at,
            outcome: CiOutcome::Passed,
        }),
        jobs: vec![CiJob {
            id: 1,
            attempt: 1,
            name: "tests".into(),
            completed_at: Some(at + Duration::minutes(1)),
            outcome: CiOutcome::Passed,
        }],
        source_through: Some(checked_at),
        read_failure: None,
    };
    if matches!(n, 2 | 3) {
        ci.jobs[0].outcome = CiOutcome::Failed;
        ci.run.as_mut().unwrap().attempt = 2;
        ci.jobs.push(CiJob {
            id: 2,
            attempt: 2,
            name: "tests".into(),
            completed_at: Some(at + Duration::hours(1)),
            outcome: CiOutcome::Passed,
        });
    }
    store
        .record_merge_ci(MergeCiUpdate {
            key: delivery.key.clone(),
            checked_at,
            next_check: None,
            evidence: ci,
        })
        .await
        .unwrap();
    let mut reports = vec![];
    let mut history = History {
        source_through: Some(checked_at),
        ..Default::default()
    };
    if n == 2 {
        for comment_id in [5, 6] {
            reports.push(Report {
                comment_id,
                actor: "maintainer".into(),
                at: at + Duration::days(2),
                incident: "INC".into(),
                decision: Decision::Reproducer("d".repeat(40)),
            });
        }
        history.observe(
            &delivery,
            Reversal {
                sha: "e".repeat(40),
                first_parent: "c".repeat(40),
                pr_number: 500,
                landed_at: at + Duration::days(1),
            },
        );
    }
    store
        .record_regressions(RegressionUpdate {
            checked_at,
            next_check: checked_at + Duration::weeks(1),
            evidence: RegressionEvidence {
                delivery: delivery.clone(),
                reports,
                source_through: Some(checked_at),
            },
        })
        .await
        .unwrap();
    store
        .record_reversals(ReversalUpdate {
            checked_at,
            next_check: None,
            evidence: ReversalEvidence {
                delivery: delivery.clone(),
                history,
                pending: None,
                read_failed: false,
            },
        })
        .await
        .unwrap();
}

async fn exercise(store: Arc<dyn TelemetryStore>) -> serde_json::Value {
    let start = dt("2024-02-29T23:00:00Z");
    let now = start + Duration::days(10);
    for n in 1..=20 {
        seed(
            store.as_ref(),
            REPO,
            n,
            start + Duration::minutes(i64::try_from(n).unwrap() * 5),
        )
        .await;
    }
    seed(
        store.as_ref(),
        "sample/beta",
        2,
        start + Duration::minutes(10),
    )
    .await;
    let kpis = KpisQueryService::new(store.clone());
    let mut query = QualityQuery {
        repo: Some(REPO.into()),
        agent: Some("WRITER".into()),
        from: Some(start),
        to: Some(start + Duration::days(7)),
        rolling: Some("7d".into()),
        limit: Some(2),
        ..Default::default()
    };
    let result = kpis.quality(&query, now).await.unwrap();
    let snapshot = json!(result);
    let summary = result.summary.unwrap();
    assert_eq!(summary.sample_size, 20);
    assert_eq!(summary.ci_failure.per_100, Some(10.0));
    assert_eq!(summary.ci_inherited, 1);
    assert_eq!(summary.ci_new, 1);
    assert_eq!(summary.ci_recovered, 2);
    assert_eq!(summary.confirmed_regression.per_100, Some(5.0));
    assert_eq!(summary.seven_day_revert.per_100, Some(5.0));
    assert_eq!(result.buckets[0].sample.seven_day_revert.affected, 1);
    assert_eq!(result.buckets[1].sample.seven_day_revert.per_100, Some(0.0));
    assert!(result.buckets[0].rolling.is_none());
    assert_eq!(
        result
            .buckets
            .last()
            .unwrap()
            .rolling
            .as_ref()
            .unwrap()
            .ci_failure
            .per_100,
        Some(10.0)
    );
    assert_eq!(result.contributors.len(), 2);
    let hit = &result.contributors[1];
    assert_eq!(hit.issue_number, Some(2));
    assert_eq!(hit.confirmation_id, Some(6));
    assert_eq!(hit.reversal_pr, Some(500));
    assert_eq!(hit.run_id, Some(2));
    query.cursor = result.next_cursor;
    assert_eq!(
        kpis.quality(&query, now).await.unwrap().contributors[0].pr_number,
        103
    );
    query.model = Some("first".into());
    assert!(kpis.quality(&query, now).await.is_err());
    query.cursor = None;
    let first = kpis.quality(&query, now).await.unwrap().summary.unwrap();
    assert_eq!(first.sample_size, 1);
    assert_eq!(first.ci_new, 1);
    query.model = None;
    query.signal = Some(QualitySignal::SevenDayRevert);
    query.samples = Some(QualitySamples::Affected);
    query.sample_to = Some(start + Duration::hours(1));
    let page = kpis.quality(&query, now).await.unwrap();
    assert_eq!(page.contributors.len(), 1);
    assert_eq!(page.contributors[0].pr_number, 102);
    assert_eq!(page.summary.unwrap().sample_size, 20);
    query.signal = None;
    query.samples = None;
    query.sample_to = None;
    let pending = kpis
        .quality(&query, start + Duration::days(3))
        .await
        .unwrap()
        .summary
        .unwrap();
    assert_eq!(pending.seven_day_revert.pending_hits, 1);
    assert_eq!(pending.seven_day_revert.per_100, None);
    assert_eq!(pending.ci_failure.per_100, Some(10.0));
    let key = MergeKey {
        repo: REPO.into(),
        pr_number: 102,
    };
    let mut evidence = store.regressions(&key).await.unwrap().unwrap();
    evidence.reports.push(Report {
        comment_id: 7,
        actor: "maintainer".into(),
        at: now,
        incident: "INC".into(),
        decision: Decision::Withdraw,
    });
    store
        .record_regressions(RegressionUpdate {
            checked_at: now,
            next_check: now + Duration::days(7),
            evidence,
        })
        .await
        .unwrap();
    let corrected = kpis.quality(&query, now).await.unwrap();
    assert_ne!(corrected.revision, result.revision);
    assert_eq!(
        corrected.summary.unwrap().confirmed_regression.per_100,
        Some(0.0)
    );
    for n in 21..=25 {
        seed(store.as_ref(), REPO, n, start + Duration::days(7)).await;
    }
    assert_eq!(
        kpis.quality(&query, now)
            .await
            .unwrap()
            .summary
            .unwrap()
            .sample_size,
        20
    );
    query.to = Some(now);
    let mixed = kpis.quality(&query, now).await.unwrap().summary.unwrap();
    assert_eq!(mixed.ci_failure.measured, 25);
    assert_eq!(mixed.seven_day_revert.measured, 20);
    assert_eq!(mixed.seven_day_revert.pending, 5);
    query.from = Some(start + Duration::days(7));
    let adjacent = kpis.quality(&query, now).await.unwrap().summary.unwrap();
    assert_eq!(adjacent.sample_size, 5);
    assert_eq!(adjacent.seven_day_revert.per_100, None);
    assert_eq!(adjacent.ci_failure.per_100, Some(0.0));
    let mature = kpis
        .quality(&query, start + Duration::days(14))
        .await
        .unwrap()
        .summary
        .unwrap();
    assert_eq!(mature.seven_day_revert.measured, 5);
    assert_eq!(mature.seven_day_revert.per_100, Some(0.0));
    gaps_and_corrections(store, &query, start + Duration::days(15)).await;
    snapshot
}

async fn gaps_and_corrections(
    store: Arc<dyn TelemetryStore>,
    query: &QualityQuery,
    now: DateTime<Utc>,
) {
    let key = MergeKey {
        repo: REPO.into(),
        pr_number: 121,
    };
    let mut ci = store.merge_ci(&key).await.unwrap().unwrap();
    ci.source_through = query.from;
    let change = |evidence, checked_at| {
        store.record_merge_ci(MergeCiUpdate {
            key: key.clone(),
            checked_at,
            next_check: None,
            evidence,
        })
    };
    change(ci.clone(), now).await.unwrap();
    let mut reversal = store.reversals(&key).await.unwrap().unwrap();
    reversal.read_failed = true;
    store
        .record_reversals(ReversalUpdate {
            checked_at: now,
            next_check: None,
            evidence: reversal,
        })
        .await
        .unwrap();
    let kpis = KpisQueryService::new(store.clone());
    let sample = kpis.quality(query, now).await.unwrap().summary.unwrap();
    assert_eq!(sample.ci_failure.stale, 1);
    assert_eq!(sample.ci_failure.coverage, Some(0.8));
    assert_eq!(sample.seven_day_revert.incomplete, 1);
    assert_eq!(sample.seven_day_revert.measured, 4);
    assert_eq!(sample.confirmed_regression.measured, 5);
    ci.delivery.as_mut().unwrap().sha = "a".repeat(40);
    ci.run = None;
    let later = now + Duration::hours(1);
    change(ci.clone(), later).await.unwrap();
    let isolated = QualityQuery {
        from: query.from,
        to: query.to,
        repo: query.repo.clone(),
        signal: Some(QualitySignal::CiFailure),
        samples: Some(QualitySamples::Exclusions),
        ..Default::default()
    };
    let result = kpis.quality(&isolated, later).await.unwrap();
    assert_eq!(result.contributors.len(), 1);
    assert_eq!(result.contributors[0].pr_number, 121);
    let corrected = result.summary.unwrap();
    assert_eq!(corrected.ci_failure.unknown, 1);
    assert_eq!(corrected.confirmed_regression.unknown, 1);
    assert_eq!(corrected.seven_day_revert.unknown, 1);
    ci.delivery.as_mut().unwrap().sha = format!("{:040x}", 22);
    let shared_at = later + Duration::hours(1);
    change(ci, shared_at).await.unwrap();
    let shared = kpis
        .quality(query, shared_at)
        .await
        .unwrap()
        .summary
        .unwrap();
    assert_eq!(shared.ci_shared_sha, 2);
    assert_eq!(shared.ci_failure.measured, 3);
    assert_eq!(shared.seven_day_revert.measured, 4);
}

#[tokio::test]
async fn quality_upgrade_distinguishes_absent_coverage_and_withholds_overflow() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("quality.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        init_sqlite_schema(&conn, 21);
        conn.execute_batch(
            "INSERT INTO merge_ci(repo, pr_number) VALUES ('sample/one', 1);
            INSERT INTO delivery_snapshots(repo, pr_number, merged_at) VALUES
            ('sample/one', 1, '2024-01-01T00:00:00.000000000Z');
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 10001)
            INSERT INTO merge_ci(repo, pr_number) SELECT 'sample/many', i FROM n;",
        )
        .unwrap();
    }
    let kpis = KpisQueryService::new(Arc::new(SqliteTelemetryStore::open(&path).unwrap()));
    let now = dt("2024-01-10T00:00:00Z");
    let mut query = QualityQuery {
        window: Some("30d".into()),
        repo: Some("sample/one".into()),
        ..Default::default()
    };
    let sample = kpis.quality(&query, now).await.unwrap().summary.unwrap();
    assert_eq!(sample.ci_failure.eligible, 1);
    assert_eq!(sample.ci_failure.coverage, Some(0.0));
    assert_eq!(sample.ci_failure.per_100, None);
    query.repo = None;
    let overflow = kpis.quality(&query, now).await.unwrap();
    assert!(overflow.truncated);
    assert_eq!(overflow.evaluated, 10_000);
    assert!(
        overflow.summary.is_none()
            && overflow.buckets.is_empty()
            && overflow.contributors.is_empty()
    );
}
