use crate::query::{row_to_github_timeline_event, row_to_issue_lifecycle, row_to_stored_event};
use fabrica_core::activity_spend::{ActivitySpendQuery, ActivitySpendSnapshot, SpendEvidence};
use fabrica_core::delivery_cost::MAX_COST_ROWS;
use fabrica_core::telemetry_api::TelemetryStoreError;
use sqlx_core::{query::query, row::Row, types::Json};
use sqlx_postgres::PgPool;

fn error(e: impl std::fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("PostgreSQL activity spend: {e}"))
}

pub(crate) async fn read(
    pool: &PgPool,
    scope: &ActivitySpendQuery,
) -> Result<ActivitySpendSnapshot, TelemetryStoreError> {
    scope.validate()?;
    let mut tx = pool.begin().await.map_err(error)?;
    query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(error)?;
    let watermark = query("SELECT COALESCE(MAX(seq), 0) FROM telemetry_events")
        .fetch_one(&mut *tx)
        .await
        .map_err(error)?
        .try_get(0)
        .map_err(error)?;
    let rows = query(
        "SELECT * FROM telemetry_events WHERE event = 'copilot.completed'
         AND workflow = 'feature_delivery' AND ts >= $1 AND ts < $2
         AND ($3::text IS NULL OR repo = $3) AND ($4::text IS NULL OR agent = $4) LIMIT $5",
    )
    .bind(scope.from)
    .bind(scope.to)
    .bind(&scope.repo)
    .bind(&scope.agent)
    .bind(i64::try_from(MAX_COST_ROWS + 1).map_err(error)?)
    .fetch_all(&mut *tx)
    .await
    .map_err(error)?;
    let mut calls = Vec::with_capacity(rows.len());
    for row in rows {
        calls.push(row_to_stored_event(&row)?.record);
    }
    let mut evidence = SpendEvidence::new(calls);
    if evidence.remaining() == 0 {
        tx.commit().await.map_err(error)?;
        return Ok(evidence.finish(scope.clone(), watermark));
    }
    let keys = Json(serde_json::to_value(evidence.lifecycle_keys()).map_err(error)?);
    for (index, column, ty) in [
        (1, "issue_number", "bigint"),
        (2, "issue_trace_id", "text"),
        (3, "pr_number", "bigint"),
    ] {
        let rows = query(&format!(
            "SELECT l.*, EXISTS (
                SELECT 1 FROM telemetry_events e WHERE e.repo = l.repo AND e.issue_number = l.issue_number
                AND e.event = 'decomposition.materialized' AND e.workflow = 'feature_delivery'
                AND e.fields_json ->> 'parent_disposition' = 'replace_with_children'
             ) AS replaced
             FROM jsonb_array_elements($1::jsonb) k JOIN issue_lifecycles l
             ON l.workflow = 'feature_delivery' AND l.repo = k.value ->> 0
             AND l.{column} = (k.value ->> {index})::{ty} LIMIT $2"
        )).bind(&keys).bind(i64::try_from(evidence.lifecycle_limit()).map_err(error)?)
            .fetch_all(&mut *tx).await.map_err(error)?;
        for row in rows {
            evidence.add_lifecycle(
                row_to_issue_lifecycle(&row)?,
                row.try_get("replaced").map_err(error)?,
            );
        }
    }
    let threads = Json(serde_json::to_value(evidence.threads()).map_err(error)?);
    let rows = query(
        "SELECT k.value ->> 0, (k.value ->> 2)::bigint, COALESCE(m.ci_at, s.merged_at)
         FROM jsonb_array_elements($1::jsonb) k
         LEFT JOIN merge_ci m ON m.repo = k.value ->> 0 AND m.pr_number = (k.value ->> 2)::bigint
         LEFT JOIN delivery_snapshots s ON s.repo = k.value ->> 0 AND s.pr_number = (k.value ->> 2)::bigint
         WHERE k.value ->> 1 = 'pr' AND COALESCE(m.ci_at, s.merged_at) IS NOT NULL LIMIT $2"
    ).bind(&threads).bind(i64::try_from(evidence.remaining()).map_err(error)?)
        .fetch_all(&mut *tx).await.map_err(error)?;
    for row in rows {
        let pr = row.try_get::<i64, _>(1).map_err(error)?;
        evidence.add_merge(
            row.try_get(0).map_err(error)?,
            u64::try_from(pr).map_err(error)?,
            row.try_get(2).map_err(error)?,
        );
    }
    let rows = query(
        "SELECT g.* FROM jsonb_array_elements($1::jsonb) k JOIN github_timeline_events g
         ON g.repo = k.value ->> 0 AND g.entity_type = k.value ->> 1 AND g.entity_number = (k.value ->> 2)::bigint
         WHERE g.event_type IN ('closed', 'reopened', 'merged') LIMIT $2"
    ).bind(&threads).bind(i64::try_from(evidence.remaining()).map_err(error)?)
        .fetch_all(&mut *tx).await.map_err(error)?;
    for row in rows {
        evidence.add_transition(&row_to_github_timeline_event(&row)?);
    }
    tx.commit().await.map_err(error)?;
    Ok(evidence.finish(scope.clone(), watermark))
}
