use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use fabrica_core::telemetry_api::IssuesSortMode;

fn encoded(value: &serde_json::Value) -> String {
    URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).unwrap())
}

async fn traverse(store: &dyn TelemetryStore, legacy: String) -> Vec<String> {
    use IssueLifecycleStatus::{Closed, Merged, Open};

    let a = "test/alpha";
    let b = "test/beta";
    let tie = dt("2026-12-01T12:00:00.123456Z");
    let older = tie - Duration::microseconds(1);
    let newer = tie + Duration::microseconds(1);
    for (repo, number, status, at, reviewer) in [
        (a, 3, Closed, tie, "peer"),
        (a, 9, Merged, tie, "peer"),
        (b, 9, Closed, tie, "peer"),
        (a, 11, Merged, older, "peer"),
        (a, 12, Closed, newer, "peer"),
        (a, 13, Merged, older - Duration::seconds(1), "peer"),
        (a, 14, Open, tie, "peer"),
        (a, 15, Closed, tie, "other"),
    ] {
        let mut row = make_lifecycle(repo, number, status, Some("peer"), at);
        if status != Open {
            row.closed_at = Some(if status == Merged { newer } else { at });
            row.updated_at = newer + Duration::hours(1);
        }
        store.upsert_issue_lifecycle(&row).await.unwrap();
        store
            .upsert_issue_participants(&[IssueParticipantRecord {
                repo: repo.into(),
                issue_number: number,
                issue_trace_id: row.issue_trace_id,
                agent: reviewer.into(),
                role: AgentIssueRole::Reviewer,
                first_seen_at: at,
                last_seen_at: at,
            }])
            .await
            .unwrap();
    }
    let mut query = IssuesQuery {
        range: TimeRangeQuery {
            repo: None,
            agent: Some("peer".into()),
            from: Some(older),
            to: Some(tie),
        },
        statuses: vec![Closed, Merged],
        role: Some(AgentRoleFilter::Reviewer),
        ..Default::default()
    };
    let mut cursors = Vec::new();
    for (scope, start, expected) in [
        (None, None, vec![(a, 9), (a, 3), (b, 9), (a, 11)]),
        (Some(a), None, vec![(a, 9), (a, 3), (a, 11)]),
        (None, Some(legacy.clone()), vec![(a, 3), (b, 9), (a, 11)]),
    ] {
        query.range.repo = scope.map(str::to_owned);
        let mut pagination = PaginationQuery {
            limit: Some(1),
            cursor: start,
        };
        for (index, &(repo, number)) in expected.iter().enumerate() {
            let page = store
                .list_issue_lifecycles(&query, &pagination)
                .await
                .unwrap();
            assert_eq!(page.issues.len(), 1);
            let row = &page.issues[0];
            assert_eq!((row.repo.as_str(), row.issue_number), (repo, number));
            assert_eq!(page.next_cursor.is_some(), index + 1 < expected.len());
            if let Some(cursor) = &page.next_cursor {
                let bytes = URL_SAFE_NO_PAD.decode(cursor).unwrap();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                    json!({"version": 1, "sort": "updated_desc", "primary": tie,
                           "repo": repo, "issue_number": number})
                );
                cursors.push(cursor.clone());
            }
            pagination.cursor = page.next_cursor;
        }
    }

    let valid: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(&cursors[0]).unwrap()).unwrap();
    query.range.repo = Some(a.into());
    let mut invalid = vec![
        String::new(),
        "not-base64!".into(),
        format!("{}||9", tie.to_rfc3339()),
    ];
    for (field, value) in [
        ("version", json!(2)),
        ("sort", json!("unknown")),
        ("sort", json!("cycle_time_desc")),
        ("primary", json!(12)),
        ("repo", json!("")),
        ("repo", json!(b)),
        ("issue_number", json!(0)),
        ("issue_number", json!(u64::MAX)),
    ] {
        let mut bad = valid.clone();
        bad[field] = value;
        invalid.push(encoded(&bad));
    }
    let mut disguised = json!({"updated_at": tie, "repo": a, "issue_number": 9});
    disguised["version"] = json!(2);
    invalid.push(encoded(&disguised));
    for cursor in invalid {
        let pagination = PaginationQuery {
            cursor: Some(cursor),
            limit: Some(1),
        };
        assert!(
            matches!(
                store.list_issue_lifecycles(&query, &pagination).await,
                Err(TelemetryStoreError::Validation(_))
            ),
            "{pagination:?}"
        );
    }
    query.range.repo = None;
    query.sort = IssuesSortMode::LeadTimeDesc;
    for cursor in [None, Some(legacy), Some(cursors[0].clone())] {
        let pagination = PaginationQuery {
            cursor,
            limit: Some(1),
        };
        assert!(matches!(
            store.list_issue_lifecycles(&query, &pagination).await,
            Err(TelemetryStoreError::Validation(_))
        ));
    }
    cursors
}

#[tokio::test]
async fn lifecycle_cursor_preserves_nanoseconds_in_memory_and_sqlite() {
    let memory = InMemoryTelemetryStore::default();
    let sqlite = SqliteTelemetryStore::open_in_memory().unwrap();
    let at = dt("2026-12-01T12:00:00.123456789Z");
    let query: IssuesQuery = serde_json::from_value(json!({})).unwrap();
    let mut page = PaginationQuery {
        limit: Some(1),
        cursor: None,
    };
    for store in [&memory as &dyn TelemetryStore, &sqlite] {
        for (number, time) in [(1, at), (2, at - Duration::nanoseconds(1))] {
            let row = make_lifecycle("test/nanos", number, IssueLifecycleStatus::Open, None, time);
            store.upsert_issue_lifecycle(&row).await.unwrap();
        }
    }
    page.cursor = memory
        .list_issue_lifecycles(&query, &page)
        .await
        .unwrap()
        .next_cursor;
    let last = sqlite.list_issue_lifecycles(&query, &page).await.unwrap();
    assert_eq!(last.issues[0].issue_number, 2);
    assert!(last.next_cursor.is_none());
}

#[tokio::test]
async fn lifecycle_cursor_store_conformance() {
    let memory = InMemoryTelemetryStore::default();
    let expected = traverse(
        &memory,
        "2026-12-01T12:00:00.123456+00:00|test/alpha|9".into(),
    )
    .await;
    let sqlite = SqliteTelemetryStore::open_in_memory().unwrap();
    assert_eq!(
        traverse(
            &sqlite,
            "2026-12-01T12:00:00.123456000Z|test/alpha|9".into()
        )
        .await,
        expected
    );
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        let legacy = encoded(&json!({
            "updated_at": "2026-12-01T12:00:00.123456Z", "repo": "test/alpha", "issue_number": 9
        }));
        assert_eq!(traverse(&env.store, legacy).await, expected);
        env.teardown().await;
    }
}
