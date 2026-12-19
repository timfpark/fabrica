use super::*;
use axum::routing::post;
use fabrica_core::merge_ci::VerifiedMerge;
use fabrica_core::reversal::{Coverage, ReversalUpdate};

const REVERT: &str = "cccccccccccccccccccccccccccccccccccccccc";
const REDO: &str = "dddddddddddddddddddddddddddddddddddddddd";
const AGAIN: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

fn delivery() -> VerifiedMerge {
    VerifiedMerge {
        key: MergeKey {
            repo: REPO.into(),
            pr_number: 7,
        },
        default_branch: "stable".into(),
        sha: SHA.into(),
        first_parent: PARENT.into(),
        merged_by: "operator".into(),
        merged_at: dt("2025-01-05T23:00:00Z"),
    }
}

fn history(phase: Arc<AtomicUsize>) -> Router {
    let reads = phase.clone();
    let tree_phase = phase.clone();
    Router::new()
        .route("/graphql", post(move |Json(request): Json<serde_json::Value>| {
            let step = reads.load(Ordering::SeqCst);
            async move {
                let commit = |sha: &str, parent: &str, before: &str, after: &str| json!({
                    "oid":sha,"tree":{"oid":after},"parents":{"nodes":[{"oid":parent,"tree":{"oid":before}}]},
                    "additions":1,"deletions":1,"messageHeadline":"Revert #7","messageBody":"mentions #7"
                });
                let original = commit(SHA, PARENT, PARENT, SHA);
                let mut nodes = vec![commit(AGAIN, REDO, SHA, PARENT),
                    commit(REDO, REVERT, PARENT, SHA),commit(REVERT, SHA, SHA, PARENT),original.clone()];
                if step == 0 {
                    nodes = vec![original.clone()];
                } else if step == 2 {
                    nodes.remove(1);
                } else if step == 5 {
                    nodes = vec![commit(REVERT, SHA, SHA, REDO), original.clone()];
                } else if step == 6 {
                    if request["variables"]["cursor"] == REDO {
                        nodes.remove(0);
                    } else {
                        nodes.truncate(1);
                    }
                } else if step >= 9 {
                    nodes = vec![commit(REVERT, REDO, REDO, REVERT),
                        commit(REDO, SHA, SHA, REDO), original.clone()];
                    nodes[0]["messageBody"] = json!(format!("This reverts commit {SHA}."));
                }
                let page = json!({"oid":nodes[0]["oid"],"history":{
                    "pageInfo":{"hasNextPage":step == 6 && nodes.len() == 1},"nodes":nodes}});
                let target = if request["variables"]["resume"] == true {json!({"oid":AGAIN})} else {page.clone()};
                Json(json!({"data":{"repository":{
                    "nameWithOwner":if step == 7 {"sample/other"} else {REPO},
                    "defaultBranchRef":{"name":if step == 8 {"main"} else {"stable"},"target":target},
                    "original":original,"resume":page
                }}}))
            }
        }))
        .route("/repos/sample/widget/commits/{sha}/pulls", get(move |Path(sha):Path<String>| {
            let step = phase.load(Ordering::SeqCst);
            async move {
                let day = if step == 3 { 7 } else { 6 };
                Json(json!([{"number":if sha == AGAIN {10} else {8},
                    "state":if step == 4 {"open"} else {"closed"},
                    "merged_at":delivery().merged_at + Duration::days(day) + Duration::hours(i64::from(sha == AGAIN)),
                    "merge_commit_sha":sha,"base":{"ref":"stable","repo":{"full_name":REPO}}}]))
            }
        }))
        .route("/repos/sample/widget/git/trees/{sha}", get(move |Path(sha):Path<String>| {
            let step = tree_phase.load(Ordering::SeqCst);
            async move {
            if step >= 9 {
                let blob = match sha.as_str() {
                    PARENT => PARENT,
                    REVERT if step != 10 => PARENT,
                    _ => SHA,
                };
                let extra = match sha.as_str() {
                    REVERT if step == 10 => AGAIN,
                    REVERT | REDO => REDO,
                    _ => SHA,
                };
                return Json(json!({"sha":sha,"truncated":step == 11,"tree":[
                    {"path":"file","type":"blob","mode":"100644","sha":blob},
                    {"path":"unrelated","type":"blob","mode":"100644","sha":extra}
                ]}));
            }
            Json(json!({"sha":sha,"truncated":false,"tree":[
                {"path":"file","type":"blob","mode":"100644","sha":if sha == REDO {PARENT} else {&sha}},
                {"path":"second","type":"blob","mode":"100644","sha":if sha == REDO {SHA} else {&sha}}
            ]}))
            }
        }))
}

#[tokio::test]
async fn reversals_reconcile_late_history_and_reapplication() {
    exercise_reversals(Arc::new(InMemoryTelemetryStore::default())).await;
    exercise_reversals(Arc::new(SqliteTelemetryStore::open_in_memory().unwrap())).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        exercise_reversals(Arc::new(env.store.clone())).await;
        env.teardown().await;
    }
}

async fn exercise_reversals(store: Arc<dyn TelemetryStore>) {
    let merge = delivery();
    let key = &merge.key;
    let start = merge.merged_at;
    let end = start + Duration::days(7);
    let mut event = make_event("merge", events::PR_MERGED, REPO, "bot", start, None, None);
    event.pr_number = Some(7);
    let mut other = event.clone();
    other.event_id = "other".into();
    other.repo = "sample/other".into();
    store
        .ingest_events(&[event.clone(), event, other])
        .await
        .unwrap();
    assert_eq!(store.due_reversals(&[], end).await.unwrap(), []);
    store
        .record_merge_ci(MergeCiUpdate {
            key: key.clone(),
            checked_at: start,
            next_check: None,
            evidence: MergeCi {
                delivery: Some(merge.clone()),
                ..MergeCi::default()
            },
        })
        .await
        .unwrap();
    assert_eq!(
        store
            .due_reversals(&["sample/other".into()], end)
            .await
            .unwrap(),
        []
    );
    let phase = Arc::new(AtomicUsize::new(0));
    let (client, server) = serve_timeline(history(phase.clone())).await;
    let worker =
        GitHubTimelineReconciler::new(store.clone(), client, ReconcilerConfig::for_repos([REPO]));
    worker.reconcile_reversals(end).await.unwrap();
    let empty = store.reversals(key).await.unwrap().unwrap();
    assert_eq!(
        empty.coverage_at(end - Duration::seconds(1)),
        Coverage::Immature
    );
    assert!(empty.covered_negative_at(end));
    assert_eq!(store.due_reversals(&[], end).await.unwrap(), []);
    for step in 1..=11 {
        phase.store(step, Ordering::SeqCst);
        let now = end + Duration::days(8 * i64::try_from(step).unwrap());
        worker.reconcile_reversals(now).await.unwrap();
        let evidence = store.reversals(key).await.unwrap().unwrap();
        assert_eq!(evidence.delivery, merge);
        match step {
            1 | 6 | 9 => {
                if step == 6 {
                    assert!(evidence.pending.is_some());
                    worker
                        .reconcile_reversals(now + Duration::minutes(5))
                        .await
                        .unwrap();
                }
                let positive = store.reversals(key).await.unwrap().unwrap();
                let hit = positive.hit().unwrap();
                assert_eq!(hit.sha, REVERT);
                assert_eq!(hit.landed_at, start + Duration::days(6));
                assert_eq!(positive.coverage_at(end), Coverage::Covered);
                assert!(!positive.covered_negative_at(end));
                store
                    .record_reversals(ReversalUpdate {
                        checked_at: end,
                        next_check: end,
                        evidence: empty.clone(),
                    })
                    .await
                    .unwrap();
                assert_eq!(store.reversals(key).await.unwrap().unwrap(), positive);
            }
            3 => {
                assert!(evidence.covered_negative_at(end));
                assert_eq!(evidence.history.later.unwrap().landed_at, end);
            }
            4 | 5 => {
                assert!(evidence.hit().is_none());
                assert!(evidence.history.unresolved.is_some());
                assert!(!evidence.covered_negative_at(end));
            }
            10 => assert!(evidence.covered_negative_at(end)),
            _ => {
                assert!(evidence.read_failed);
                assert_eq!(evidence.coverage_at(end), Coverage::Missing);
            }
        }
    }
    assert!(store.regressions(key).await.unwrap().is_none());
    assert!(
        store
            .reversals(&MergeKey {
                repo: "sample/other".into(),
                pr_number: 7
            })
            .await
            .unwrap()
            .is_none()
    );
    store
        .record_merge_ci(MergeCiUpdate {
            key: key.clone(),
            checked_at: end,
            next_check: None,
            evidence: MergeCi::default(),
        })
        .await
        .unwrap();
    assert!(store.reversals(key).await.unwrap().is_none());
    server.abort();
}

#[tokio::test]
async fn reversals_upgrade_and_resume_retired_delivery() {
    let merge = delivery();
    let end = merge.merged_at + Duration::days(7);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reversals.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        init_sqlite_schema(&conn, 20);
        let ci = MergeCi {
            delivery: Some(merge.clone()),
            ..MergeCi::default()
        };
        conn.execute("INSERT INTO merge_ci(repo,pr_number,ci_at,evidence,next_check) VALUES (?1,7,?2,?3,NULL)",
            rusqlite::params![REPO, merge.merged_at.to_rfc3339(), serde_json::to_string(&ci).unwrap()]).unwrap();
    }
    let (client, server) = serve_timeline(history(Arc::new(AtomicUsize::new(6)))).await;
    for i in 0..2 {
        let store = Arc::new(SqliteTelemetryStore::open(&path).unwrap());
        assert_eq!(store.due_merge_ci(&[], end).await.unwrap(), []);
        let now = end + Duration::minutes(i * 5);
        assert_eq!(
            store.due_reversals(&[], now).await.unwrap(),
            std::slice::from_ref(&merge)
        );
        let worker = GitHubTimelineReconciler::new(
            store.clone(),
            client.clone(),
            ReconcilerConfig::for_repos([REPO]),
        );
        worker.reconcile_reversals(now).await.unwrap();
        let evidence = store.reversals(&merge.key).await.unwrap().unwrap();
        assert_eq!(evidence.hit().is_some(), i == 1);
        assert!(!evidence.covered_negative_at(end));
    }
    server.abort();
}
