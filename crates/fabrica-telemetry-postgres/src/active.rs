use crate::query::{i64_to_u64, row_to_stored_event};
use fabrica_core::active_throughput::{ActiveEvidence, ActiveScope, Completion, Execution};
use fabrica_core::telemetry::LogRecord;
use fabrica_core::telemetry_api::{MAX_TOPOLOGY_UNITS, TelemetryStoreError};
use sqlx_core::{query::query, row::Row, transaction::Transaction};
use sqlx_postgres::{PgPool, Postgres};

fn error(e: impl std::fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("PostgreSQL active throughput: {e}"))
}

pub(crate) async fn project(
    tx: &mut Transaction<'_, Postgres>,
    seq: i64,
    record: &LogRecord,
) -> Result<(), TelemetryStoreError> {
    if let Some(x) = Execution::project(record) {
        query(
            "INSERT INTO delivery_execution (seq, repo, agent, start_ms, end_ms, reviewer)
            VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(seq)
        .bind(x.repo)
        .bind(x.agent)
        .bind(x.start_ms)
        .bind(x.end_ms)
        .bind(x.reviewer)
        .execute(&mut **tx)
        .await
        .map_err(error)?;
    }
    Ok(())
}

pub(crate) async fn backfill(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<(), TelemetryStoreError> {
    let mut after = 0_i64;
    loop {
        let rows = query("SELECT * FROM telemetry_events WHERE workflow = 'feature_delivery'
            AND event IN ('stage.completed','copilot.invoked','copilot.completed','command.completed')
            AND seq > $1 ORDER BY seq LIMIT 500").bind(after).fetch_all(&mut **tx).await.map_err(error)?;
        if rows.is_empty() {
            return Ok(());
        }
        for row in rows {
            let event = row_to_stored_event(&row)?;
            project(tx, event.seq, &event.record).await?;
            after = event.seq;
        }
    }
}

pub(crate) async fn read(
    pool: &PgPool,
    scope: &ActiveScope,
) -> Result<ActiveEvidence, TelemetryStoreError> {
    let mut tx = pool.begin().await.map_err(error)?;
    query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(error)?;
    let mut result = ActiveEvidence::default();
    let limit = i64::try_from(MAX_TOPOLOGY_UNITS + 1).map_err(error)?;
    let rows = query(
        "SELECT * FROM delivery_completions
        WHERE (merged_at IS NULL OR (merged_at >= $1 AND merged_at < $2))
        AND ($3::text IS NULL OR repo = $3) AND ($4::text IS NULL OR author = $4) LIMIT $5",
    )
    .bind(scope.from)
    .bind(scope.to)
    .bind(&scope.repo)
    .bind(&scope.agent)
    .bind(limit)
    .fetch_all(&mut *tx)
    .await
    .map_err(error)?;
    for row in rows {
        result.merges.push(Completion {
            repo: row.try_get("repo").map_err(error)?,
            pr_number: i64_to_u64(row.try_get("pr_number").map_err(error)?, "pr_number")?,
            issue_number: row
                .try_get::<Option<i64>, _>("issue_number")
                .map_err(error)?
                .map(|v| i64_to_u64(v, "issue_number"))
                .transpose()?,
            owner: row.try_get("author").map_err(error)?,
            merged_at: row.try_get("merged_at").map_err(error)?,
            actor: row.try_get("actor").map_err(error)?,
            sha: row.try_get("sha").map_err(error)?,
            runner: row.try_get("runner").map_err(error)?,
            untracked: row.try_get("untracked").map_err(error)?,
        });
    }
    let rows = query(
        "SELECT * FROM delivery_activity
        WHERE end_ms >= $1 AND COALESCE(start_ms, end_ms) < $2
        AND ($3::text IS NULL OR repo = $3) AND ($4::text IS NULL OR agent = $4) LIMIT $5",
    )
    .bind(scope.from.timestamp_millis())
    .bind(scope.to.timestamp_millis())
    .bind(&scope.repo)
    .bind(&scope.agent)
    .bind(limit - i64::try_from(result.merges.len()).map_err(error)?)
    .fetch_all(&mut *tx)
    .await
    .map_err(error)?;
    for row in rows {
        result.activity.push(
            Execution {
                repo: row.try_get("repo").map_err(error)?,
                agent: row.try_get("agent").map_err(error)?,
                issue_number: row
                    .try_get::<Option<i64>, _>("issue_number")
                    .map_err(error)?
                    .map(|v| i64_to_u64(v, "issue_number"))
                    .transpose()?,
                pr_number: row
                    .try_get::<Option<i64>, _>("pr_number")
                    .map_err(error)?
                    .map(|v| i64_to_u64(v, "pr_number"))
                    .transpose()?,
                reviewer: row.try_get("reviewer").map_err(error)?,
                start_ms: row.try_get("start_ms").map_err(error)?,
                end_ms: row.try_get("end_ms").map_err(error)?,
            }
            .before_merge(row.try_get("terminal").map_err(error)?),
        );
    }
    tx.commit().await.map_err(error)?;
    Ok(result)
}
