use super::*;
use axum::http::{HeaderMap, StatusCode};
use fabrica_core::marker::TrustedActorPolicy;
use fabrica_core::merge_ci::VerifiedMerge;
use fabrica_core::regression::{Coverage, RegressionEvidence, RegressionUpdate};
use fabrica_core::telemetry_api::GitHubTimelineClient;

const PROOF: &str = "cccccccccccccccccccccccccccccccccccccccc";

fn delivery(start: DateTime<Utc>) -> VerifiedMerge {
    VerifiedMerge {
        key: MergeKey {
            repo: REPO.into(),
            pr_number: 7,
        },
        default_branch: "stable".into(),
        sha: SHA.into(),
        first_parent: PARENT.into(),
        merged_by: "operator".into(),
        merged_at: start,
    }
}

#[tokio::test]
async fn regressions_require_human_scope_and_corroboration() {
    let start = dt("2025-01-01T10:00:00Z");
    let merge = delivery(start);
    let phase = Arc::new(AtomicUsize::new(0));
    let reads = phase.clone();
    let app = Router::new()
        .route(
            "/repos/sample/widget/issues/7/comments",
            get(move |headers: HeaderMap| {
                let step = reads.load(Ordering::SeqCst);
                async move {
                    let issue = format!(
                        "http://{}/repos/sample/widget/issues/7",
                        headers["host"].to_str().unwrap()
                    );
                    let confirm = format!(
                        "/fabrica-regression confirm {REPO}#7 {SHA} INC-1 verified-fix={PROOF}"
                    );
                    let mut report = json!({"id":1,"user":{"type":"User","login":"maintainer"},
                    "issue_url":issue,"created_at":start,"updated_at":start,"body":confirm});
                    match step {
                        0 => report["user"]["login"] = json!("pool-user"),
                        1 => report["user"]["type"] = json!("Bot"),
                        2 => report["updated_at"] = json!(start + Duration::days(8)),
                        3 => report["body"] = json!(format!("Confirmed locally:\n{confirm}")),
                        4 => report["issue_url"] = json!(issue.replace("widget", "other")),
                        _ => {}
                    }
                    Json(vec![report])
                }
            }),
        )
        .route(
            "/repos/sample/widget/collaborators/{login}/permission",
            get(|| async { Json(json!({"permission":"write"})) }),
        )
        .route(
            "/repos/sample/widget/git/commits/{sha}",
            get(|| async { Json(json!({"sha":PARENT})) }),
        );
    let (client, server) = serve_timeline(app).await;
    let client = Arc::try_unwrap(client)
        .unwrap()
        .with_trusted_actor_policy(TrustedActorPolicy::new("", ["pool-user"]));
    for step in 0..=5 {
        phase.store(step, Ordering::SeqCst);
        let result = client.fetch_regressions(&merge).await;
        if step >= 4 {
            assert!(result.is_err());
        } else {
            let evidence = result.unwrap();
            assert_eq!(evidence.confirmed().count(), 0);
            assert_eq!(evidence.source_through.is_none(), matches!(step, 2 | 3));
            assert_eq!(
                evidence.covered_negative_at(start + Duration::days(7)),
                step < 2
            );
        }
    }
    server.abort();
}

#[tokio::test]
async fn regressions_missing_proof_does_not_block_appended_confirmation() {
    const MISSING: &str = "dddddddddddddddddddddddddddddddddddddddd";
    let start = dt("2025-01-01T10:00:00Z");
    let missing_reads = Arc::new(AtomicUsize::new(0));
    let reads = missing_reads.clone();
    let app = Router::new()
        .route("/repos/sample/widget/issues/7/comments", get(move |headers: HeaderMap| async move {
            let issue = format!("http://{}/repos/sample/widget/issues/7", headers["host"].to_str().unwrap());
            let confirm = |id, proof: &str| json!({
                "id":id, "user":{"type":"User","login":"maintainer"},
                "issue_url":issue, "created_at":start, "updated_at":start,
                "body":format!("/fabrica-regression confirm {REPO}#7 {SHA} INC-1 reproducer={proof}")
            });
            Json(vec![confirm(1, MISSING), confirm(2, MISSING), confirm(3, PROOF)])
        }))
        .route("/repos/sample/widget/collaborators/{login}/permission",
            get(|| async { Json(json!({"permission":"write"})) }))
        .route("/repos/sample/widget/git/commits/{sha}",
            get(move |Path(sha): Path<String>| {
                let reads = reads.clone();
                async move {
                    if sha == MISSING {
                        reads.fetch_add(1, Ordering::SeqCst);
                        return Err(StatusCode::NOT_FOUND);
                    }
                    Ok(Json(json!({"sha":PROOF})))
                }
            }));
    let (client, server) = serve_timeline(app).await;
    let evidence = client.fetch_regressions(&delivery(start)).await.unwrap();
    assert_eq!(missing_reads.load(Ordering::SeqCst), 1);
    assert_eq!(evidence.source_through, None);
    assert_eq!(evidence.reports.len(), 1);
    assert_eq!(evidence.confirmed().next().unwrap().comment_id, 3);
    server.abort();
}

#[tokio::test]
async fn regressions_backfill_replay_and_corrections() {
    exercise_regressions(Arc::new(InMemoryTelemetryStore::default())).await;
    exercise_regressions(Arc::new(SqliteTelemetryStore::open_in_memory().unwrap())).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        exercise_regressions(Arc::new(env.store.clone())).await;
        env.teardown().await;
    }
}

async fn exercise_regressions(store: Arc<dyn TelemetryStore>) {
    let start = dt("2025-01-01T10:00:00Z");
    let end = start + Duration::days(7);
    let key = MergeKey {
        repo: REPO.into(),
        pr_number: 7,
    };
    let mut record = make_event("merged", events::PR_MERGED, REPO, "bot", start, None, None);
    record.pr_number = Some(7);
    store.ingest_events(&[record]).await.unwrap();
    assert_eq!(store.due_regressions(&[], end).await.unwrap(), []);
    let phase = Arc::new(AtomicUsize::new(0));
    let reads = phase.clone();
    let app = fixture(phase.clone(), start)
        .route("/repos/sample/widget/issues/7/comments", get(move |headers: HeaderMap| {
            let step = reads.load(Ordering::SeqCst);
            async move {
                if step == 2 {
                    return Err(StatusCode::TOO_MANY_REQUESTS);
                }
                let comment = |id, login: &str, body: String, at: DateTime<Utc>| {
                    json!({"id":id,"user":{"type":"User","login":login},"body":body,
                        "issue_url":format!("http://{}/repos/sample/widget/issues/7", headers["host"].to_str().unwrap()),
                        "created_at":at,"updated_at":at})
                };
                let confirm = format!("/fabrica-regression confirm {REPO}#7 {SHA} INC-9 reproducer={PROOF}");
                let mut comments = vec![
                    comment(1, "reader", confirm.clone(), start),
                    comment(2, "operator", format!("> {confirm}"), start),
                    comment(3, "operator", confirm.clone(), end),
                ];
                if step > 0 {
                    comments.push(comment(4, "operator", confirm.clone(), start));
                    comments.push(comment(5, "operator", confirm, end - Duration::seconds(1)));
                }
                if step >= 3 {
                    comments.push(comment(6, "operator",
                        format!("/fabrica-regression withdraw {REPO}#7 {SHA} INC-9"),
                        end + Duration::days(20)));
                }
                Ok(Json(comments))
            }
        }))
        .route("/repos/sample/widget/collaborators/{login}/permission",
            get(|Path(login): Path<String>| async move {
                Json(json!({"permission":if login == "operator" {"maintain"} else {"read"}}))
            }));
    let (client, server) = serve_timeline(app).await;
    let worker =
        GitHubTimelineReconciler::new(store.clone(), client, ReconcilerConfig::for_repos([REPO]));
    worker.reconcile_merge_ci(end).await.unwrap();
    assert_eq!(
        store
            .due_regressions(&["other/repo".into()], end)
            .await
            .unwrap(),
        []
    );
    worker.reconcile_regressions(end).await.unwrap();
    let negative = store.regressions(&key).await.unwrap().unwrap();
    assert_eq!(
        negative.coverage_at(end - Duration::seconds(1)),
        Coverage::Immature
    );
    assert_eq!(negative.coverage_at(end), Coverage::Covered);
    assert!(negative.covered_negative_at(end));
    assert!(!negative.covered_negative_at(end - Duration::seconds(1)));
    assert_eq!(store.due_regressions(&[], end).await.unwrap(), []);

    phase.store(1, Ordering::SeqCst);
    worker
        .reconcile_regressions(end + Duration::days(7))
        .await
        .unwrap();
    let positive = store.regressions(&key).await.unwrap().unwrap();
    assert_eq!(positive.delivery.merged_at, start);
    assert_eq!(positive.confirmed().count(), 1);
    assert!(!positive.covered_negative_at(end));
    assert_eq!(positive.confirmed().next().unwrap().actor, "operator");
    phase.store(2, Ordering::SeqCst);
    worker
        .reconcile_regressions(end + Duration::days(14))
        .await
        .unwrap();
    let gap = store.regressions(&key).await.unwrap().unwrap();
    assert_eq!(gap.coverage_at(end), Coverage::Missing);
    assert_eq!(gap.confirmed().count(), 1);

    phase.store(3, Ordering::SeqCst);
    worker
        .reconcile_regressions(end + Duration::days(40))
        .await
        .unwrap();
    store
        .record_regressions(RegressionUpdate {
            checked_at: end,
            next_check: end,
            evidence: positive,
        })
        .await
        .unwrap();
    let fixed = store.regressions(&key).await.unwrap().unwrap();
    assert_eq!(fixed.confirmed().count(), 0);
    assert_eq!(fixed.withdrawn().next().unwrap().comment_id, 6);
    assert_eq!(fixed.coverage_at(end), Coverage::Covered);
    assert!(fixed.covered_negative_at(end));
    assert_eq!(fixed.delivery, negative.delivery);
    store
        .record_merge_ci(MergeCiUpdate {
            key: key.clone(),
            checked_at: end + Duration::days(41),
            next_check: None,
            evidence: MergeCi::default(),
        })
        .await
        .unwrap();
    assert!(store.regressions(&key).await.unwrap().is_none());
    server.abort();
}

#[tokio::test]
async fn regressions_upgrade_resumes_retired_delivery_without_reopening_ci() {
    let start = dt("2025-01-01T10:00:00Z");
    let end = start + Duration::days(7);
    let merge = delivery(start);
    let ci = MergeCi {
        delivery: Some(merge.clone()),
        ..MergeCi::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("regressions.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        init_sqlite_schema(&conn, 19);
        conn.execute("INSERT INTO merge_ci(repo,pr_number,ci_at,evidence,next_check) VALUES (?1,7,?2,?3,NULL)",
            rusqlite::params![REPO, start.to_rfc3339(), serde_json::to_string(&ci).unwrap()]).unwrap();
    }
    let store = SqliteTelemetryStore::open(&path).unwrap();
    assert_eq!(
        store.due_regressions(&[], end).await.unwrap(),
        std::slice::from_ref(&merge)
    );
    let evidence = RegressionEvidence {
        delivery: merge.clone(),
        reports: Vec::new(),
        source_through: Some(end - Duration::seconds(1)),
    };
    store
        .record_regressions(RegressionUpdate {
            checked_at: end,
            next_check: end + Duration::hours(1),
            evidence,
        })
        .await
        .unwrap();
    drop(store);
    let store = SqliteTelemetryStore::open(&path).unwrap();
    assert_eq!(
        store
            .regressions(&merge.key)
            .await
            .unwrap()
            .unwrap()
            .coverage_at(end),
        Coverage::Missing
    );
    assert_eq!(store.due_merge_ci(&[], end).await.unwrap(), []);
    assert_eq!(store.due_regressions(&[], end).await.unwrap(), []);
    assert_eq!(
        store
            .due_regressions(&[], end + Duration::hours(1))
            .await
            .unwrap(),
        [merge]
    );
}
