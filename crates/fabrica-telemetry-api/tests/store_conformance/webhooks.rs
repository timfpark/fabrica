use super::{
    InMemoryTelemetryStore, IsolatedPostgresSchema, PostgresTelemetryStore, SqliteTelemetryStore,
    TelemetryStore, dt, init_postgres_schema, init_sqlite_schema,
};
use chrono::Duration;
use fabrica_core::webhook::{WebhookDelivery, WebhookDeliveryKey, WebhookInsert};
use fabrica_telemetry::webhook::normalize_webhook;
use serde_json::{Value, json};
use sqlx_core::{column::Column, executor::Executor, row::Row};
use sqlx_postgres::PgPoolOptions;
use uuid::Uuid;

fn delivery() -> WebhookDelivery {
    let body = json!({
        "installation":{"id":21}, "repository":{"id":31,"full_name":"sample/widget"},
        "action":"labeled", "sender":{"login":"sender"}, "label":{"name":"ready"},
        "issue":{"number":5,"updated_at":"2026-12-17T01:02:03Z","body":"PRIVATE_TEXT"},
        "signature":"PRIVATE_SIGNATURE","headers":{"authorization":"PRIVATE_HEADER"}
    });
    WebhookDelivery {
        key: WebhookDeliveryKey {
            app_id: 7.try_into().unwrap(),
            delivery_id: Uuid::new_v4(),
        },
        received_at: dt("2026-12-17T01:02:04.123456Z"),
        receipt: normalize_webhook("issues", &serde_json::to_vec(&body).unwrap())
            .unwrap()
            .unwrap(),
    }
}

async fn lifecycle(store: &dyn TelemetryStore, other: &dyn TelemetryStore) {
    use WebhookInsert::{Duplicate, Inserted};

    let original = delivery();
    let key = original.key;
    let at = original.received_at;
    let attempt = at + Duration::seconds(1);
    let retry = attempt + Duration::minutes(1);
    let done = retry + Duration::seconds(1);
    assert_eq!(store.oldest_pending_webhook().await.unwrap(), None);
    let (a, b) = tokio::join!(
        store.insert_webhook(original.clone()),
        other.insert_webhook(original.clone())
    );
    assert!(matches!(
        (a.unwrap(), b.unwrap()),
        (Inserted, Duplicate) | (Duplicate, Inserted)
    ));
    let rows = store.pending_webhooks(at, 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].delivery, original);
    assert_eq!(rows[0].attempts, 0);
    assert_eq!(rows[0].last_attempt_at, None);
    let mut second = original.clone();
    second.key.app_id = 8.try_into().unwrap();
    second.received_at = attempt;
    assert_eq!(
        store.insert_webhook(second.clone()).await.unwrap(),
        Inserted
    );
    let page = store.pending_webhooks(at, 1).await.unwrap();
    assert_eq!(page, rows);
    assert_eq!(store.pending_webhooks(at, 0).await.unwrap(), []);

    store.record_webhook_attempt(key, attempt).await.unwrap();
    assert!(store.record_webhook_attempt(key, attempt).await.is_err());
    let mut duplicate = original.clone();
    duplicate.received_at = retry;
    duplicate.receipt.facts.clear();
    assert_eq!(
        other.insert_webhook(duplicate.clone()).await.unwrap(),
        Duplicate
    );
    let eligible = store.pending_webhooks(attempt, 10).await.unwrap();
    assert_eq!(eligible.len(), 1);
    assert_eq!(eligible[0].delivery, second);
    assert_eq!(store.oldest_pending_webhook().await.unwrap(), Some(at));
    let rows = store.pending_webhooks(retry, 10).await.unwrap();
    assert_eq!(rows[0].delivery, original);
    assert_eq!(rows[0].attempts, 1);
    assert_eq!(rows[0].last_attempt_at, Some(attempt));
    store.record_webhook_attempt(key, retry).await.unwrap();
    assert!(store.complete_webhook(key, attempt, done).await.is_err());
    assert_eq!(
        store.pending_webhooks(done, 10).await.unwrap()[0].attempts,
        2
    );
    store.complete_webhook(key, retry, done).await.unwrap();
    assert!(store.record_webhook_attempt(key, done).await.is_err());
    assert_eq!(store.expire_webhooks(done).await.unwrap(), 0);
    assert_eq!(
        other.insert_webhook(duplicate.clone()).await.unwrap(),
        Duplicate
    );
    assert_eq!(store.oldest_pending_webhook().await.unwrap(), Some(attempt));
    assert_eq!(
        store
            .expire_webhooks(done + Duration::microseconds(1))
            .await
            .unwrap(),
        1
    );
    assert_eq!(store.pending_webhooks(done, 10).await.unwrap(), eligible);
    assert_eq!(store.insert_webhook(duplicate).await.unwrap(), Inserted);
}

#[tokio::test]
async fn webhook_conformance() {
    struct Forward(InMemoryTelemetryStore);
    impl TelemetryStore for Forward {
        fabrica_core::delegate_telemetry_store!(self => self.0);
    }
    let memory = Forward(InMemoryTelemetryStore::default());
    lifecycle(&memory, &memory).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fresh.db");
    let sqlite = SqliteTelemetryStore::open(&path).unwrap();
    let other = SqliteTelemetryStore::open(&path).unwrap();
    lifecycle(&sqlite, &other).await;
    if let Some(env) = IsolatedPostgresSchema::setup().await {
        lifecycle(&env.store, &env.store).await;
        env.teardown().await;
    }
}

fn check_pending_row(columns: &[&str], value: &Value) {
    assert_eq!(
        columns,
        [
            "app_id",
            "delivery_id",
            "received_at",
            "receipt_json",
            "attempts",
            "last_attempt_at",
            "completed_at",
        ]
    );
    assert_eq!(
        *value,
        json!({
            "installation_id":21, "repository_id":31, "event":"issues", "action":"labeled",
            "wakeup":{"v":1,"repo":"sample/widget","kind":"discovery","issue":5},
            "facts":[{"occurred_at":"2026-12-17T01:02:03Z","actor":"sender",
                      "change":{"type":"labeled","name":"ready"}}],
            "requires_refresh":true
        })
    );
}

async fn check_recovery(store: &dyn TelemetryStore, item: &WebhookDelivery) {
    let attempt = item.received_at + Duration::seconds(1);
    let done = attempt + Duration::seconds(1);
    let rows = store.pending_webhooks(done, 1).await.unwrap();
    assert_eq!(rows[0].delivery, *item);
    assert_eq!(rows[0].last_attempt_at, Some(attempt));
    assert!(
        store
            .complete_webhook(item.key, attempt, done)
            .await
            .is_err()
    );
    assert_eq!(store.pending_webhooks(done, 1).await.unwrap(), rows);
}

#[tokio::test]
async fn sqlite_webhook_upgrade_rollback_restart_and_purge() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    init_sqlite_schema(&conn, 10);
    let store = SqliteTelemetryStore::open(&path).unwrap();
    let item = delivery();
    let attempt = item.received_at + Duration::seconds(1);
    conn.execute_batch(
        "CREATE TRIGGER reject_insert AFTER INSERT ON github_webhook_deliveries
        BEGIN SELECT RAISE(ROLLBACK, 'test'); END;",
    )
    .unwrap();
    assert!(store.insert_webhook(item.clone()).await.is_err());
    conn.execute_batch("DROP TRIGGER reject_insert").unwrap();
    assert_eq!(
        store.insert_webhook(item.clone()).await.unwrap(),
        WebhookInsert::Inserted
    );
    store
        .record_webhook_attempt(item.key, attempt)
        .await
        .unwrap();
    drop(store);
    drop(conn);
    let store = SqliteTelemetryStore::open(&path).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let sql = "SELECT * FROM github_webhook_deliveries";
    conn.query_row(sql, [], |row| {
        let receipt: String = row.get("receipt_json")?;
        check_pending_row(
            &row.as_ref().column_names(),
            &serde_json::from_str(&receipt).unwrap(),
        );
        Ok(())
    })
    .unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_completion AFTER UPDATE ON github_webhook_deliveries
        BEGIN SELECT RAISE(ROLLBACK, 'test'); END;",
    )
    .unwrap();
    check_recovery(&store, &item).await;
    conn.execute_batch("DROP TRIGGER reject_completion")
        .unwrap();
    store
        .complete_webhook(item.key, attempt, attempt)
        .await
        .unwrap();
    drop(store);
    let receipt: Option<String> = conn
        .query_row(sql, [], |row| row.get("receipt_json"))
        .unwrap();
    assert_eq!(receipt, None);
    let store = SqliteTelemetryStore::open(&path).unwrap();
    assert_eq!(
        store.insert_webhook(item).await.unwrap(),
        WebhookInsert::Duplicate
    );
    assert_eq!(store.oldest_pending_webhook().await.unwrap(), None);
}

#[tokio::test]
async fn postgres_webhook_upgrade_rollback_restart_and_purge() {
    let Some(mut env) = IsolatedPostgresSchema::empty(1).await else {
        return;
    };
    init_postgres_schema(env.store.pool(), 10).await;
    env.store.migrate().await.unwrap();
    let item = delivery();
    let attempt = item.received_at + Duration::seconds(1);
    let pool = env.store.pool();
    pool.execute(
        "CREATE FUNCTION reject_write() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'test'; END; $$;
        CREATE CONSTRAINT TRIGGER reject_insert AFTER INSERT ON github_webhook_deliveries
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_write()",
    )
    .await
    .unwrap();
    assert!(env.store.insert_webhook(item.clone()).await.is_err());
    pool.execute("DROP TRIGGER reject_insert ON github_webhook_deliveries")
        .await
        .unwrap();
    assert_eq!(
        env.store.insert_webhook(item.clone()).await.unwrap(),
        WebhookInsert::Inserted
    );
    env.store
        .record_webhook_attempt(item.key, attempt)
        .await
        .unwrap();
    pool.close().await;
    let opts = (*env.admin_pool.connect_options())
        .clone()
        .options([("search_path", &env.schema_name)]);
    env.store =
        PostgresTelemetryStore::from_pool(PgPoolOptions::new().connect_with(opts).await.unwrap());
    let pool = env.store.pool();
    let sql = "SELECT * FROM github_webhook_deliveries";
    let row = pool.fetch_one(sql).await.unwrap();
    check_pending_row(
        &row.columns().iter().map(Column::name).collect::<Vec<_>>(),
        &row.get("receipt_json"),
    );
    pool.execute(
        "CREATE CONSTRAINT TRIGGER reject_completion AFTER UPDATE ON github_webhook_deliveries
        DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION reject_write()",
    )
    .await
    .unwrap();
    check_recovery(&env.store, &item).await;
    pool.execute("DROP TRIGGER reject_completion ON github_webhook_deliveries")
        .await
        .unwrap();
    env.store
        .complete_webhook(item.key, attempt, attempt)
        .await
        .unwrap();
    assert_eq!(
        pool.fetch_one(sql)
            .await
            .unwrap()
            .get::<Option<Value>, _>("receipt_json"),
        None
    );
    assert_eq!(
        env.store.insert_webhook(item).await.unwrap(),
        WebhookInsert::Duplicate
    );
    assert_eq!(env.store.oldest_pending_webhook().await.unwrap(), None);
    env.teardown().await;
}
