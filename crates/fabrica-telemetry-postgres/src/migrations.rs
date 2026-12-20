use fabrica_core::telemetry_api::TelemetryStoreError;
use sqlx_core::{executor::Executor, row::Row};
use sqlx_postgres::PgPool;

/// Transaction-scoped PostgreSQL advisory lock key serializing schema migrations
/// across concurrent API replicas during startup (`"fabrmig1"` in ASCII).
pub const MIGRATION_ADVISORY_LOCK_KEY: i64 = 0x6661_6272_6d69_6731_i64;

/// A single forward-only embedded SQL migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Ordered forward-only PostgreSQL 16+ schema migrations.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "0001_init",
        sql: include_str!("../migrations/0001_init.sql"),
    },
    Migration {
        version: 2,
        name: "0002_workflow",
        sql: include_str!("../migrations/0002_workflow.sql"),
    },
    Migration {
        version: 3,
        name: "0003_conwip_cap",
        sql: include_str!("../migrations/0003_conwip_cap.sql"),
    },
    Migration {
        version: 4,
        name: "0004_phase_rework_subtotals",
        sql: include_str!("../migrations/0004_phase_rework_subtotals.sql"),
    },
    Migration {
        version: 5,
        name: "0005_issue_lifecycle_recency_indexes",
        sql: include_str!("../migrations/0005_issue_lifecycle_recency_indexes.sql"),
    },
    Migration {
        version: 6,
        name: "0006_topology_projections",
        sql: include_str!("../migrations/0006_topology_projections.sql"),
    },
    Migration {
        version: 7,
        name: "0007_remove_ci_run_main_baseline",
        sql: include_str!("../migrations/0007_remove_ci_run_main_baseline.sql"),
    },
    Migration {
        version: 8,
        name: "0008_fleet_escalations",
        sql: include_str!("../migrations/0008_fleet_escalations.sql"),
    },
    Migration {
        version: 9,
        name: "0009_work_item_event_indexes",
        sql: include_str!("../migrations/0009_work_item_event_indexes.sql"),
    },
    Migration {
        version: 10,
        name: "0010_refresh_fleet_escalations",
        sql: include_str!("../migrations/0010_refresh_fleet_escalations.sql"),
    },
    Migration {
        version: 11,
        name: "0011_github_webhook_deliveries",
        sql: include_str!("../migrations/0011_github_webhook_deliveries.sql"),
    },
    Migration {
        version: 12,
        name: "0012_provisional_timeline",
        sql: include_str!("../migrations/0012_provisional_timeline.sql"),
    },
    Migration {
        version: 13,
        name: "0013_timeline_repairs",
        sql: include_str!("../migrations/0013_timeline_repairs.sql"),
    },
    Migration {
        version: 14,
        name: "0014_github_sweeps",
        sql: include_str!("../migrations/0014_github_sweeps.sql"),
    },
    Migration {
        version: 15,
        name: "0015_runner_revision",
        sql: include_str!("../migrations/0015_runner_revision.sql"),
    },
    Migration {
        version: 16,
        name: "0016_merge_ci",
        sql: include_str!("../migrations/0016_merge_ci.sql"),
    },
    Migration {
        version: 17,
        name: "0017_active_throughput",
        sql: include_str!("../migrations/0017_active_throughput.sql"),
    },
    Migration {
        version: 18,
        name: "0018_delivery_cost",
        sql: include_str!("../migrations/0018_delivery_cost.sql"),
    },
    Migration {
        version: 19,
        name: "0019_rework_backfill",
        sql: include_str!("../migrations/0019_rework_backfill.sql"),
    },
    Migration {
        version: 20,
        name: "0020_regressions",
        sql: include_str!("../migrations/0020_regressions.sql"),
    },
    Migration {
        version: 21,
        name: "0021_reversals",
        sql: include_str!("../migrations/0021_reversals.sql"),
    },
    Migration {
        version: 22,
        name: "0022_quality",
        sql: include_str!("../migrations/0022_quality.sql"),
    },
];

/// Highest embedded migration version.
pub const LATEST_SCHEMA_VERSION: u32 = 22;

/// Splits a PostgreSQL migration script into individual non-empty SQL statements,
/// ignoring line comments (`-- ...`) and respecting single-quoted string literals.
pub fn split_sql_statements(sql: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut chars = sql.chars().peekable();
    let mut in_single_quote = false;
    let mut in_line_comment = false;

    while let Some(ch) = chars.next() {
        if in_line_comment {
            if ch == '\n' {
                in_line_comment = false;
                current.push(ch);
            }
            continue;
        }

        if in_single_quote {
            current.push(ch);
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    if let Some(escaped) = chars.next() {
                        current.push(escaped);
                    }
                } else {
                    in_single_quote = false;
                }
            }
            continue;
        }

        if ch == '-' && chars.peek() == Some(&'-') {
            chars.next();
            in_line_comment = true;
            continue;
        }

        if ch == '\'' {
            in_single_quote = true;
            current.push(ch);
            continue;
        }

        if ch == ';' {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                statements.push(trimmed.to_string());
            }
            current.clear();
            continue;
        }

        current.push(ch);
    }

    let trailing = current.trim();
    if !trailing.is_empty() {
        statements.push(trailing.to_string());
    }

    statements
}

/// Runs all pending embedded forward-only migrations inside a transaction guarded by
/// [`MIGRATION_ADVISORY_LOCK_KEY`] and returns the active schema version.
pub async fn run_migrations(pool: &PgPool) -> Result<u32, TelemetryStoreError> {
    let mut tx = pool.begin().await.map_err(|e| {
        TelemetryStoreError::Migration(format!("failed to begin migration tx: {e}"))
    })?;

    sqlx_core::query::query("SELECT pg_advisory_xact_lock($1)")
        .bind(MIGRATION_ADVISORY_LOCK_KEY)
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            TelemetryStoreError::Migration(format!(
                "failed to acquire migration advisory lock: {e}"
            ))
        })?;

    tx.execute(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )",
    )
    .await
    .map_err(|e| {
        TelemetryStoreError::Migration(format!("failed to ensure schema_migrations table: {e}"))
    })?;

    let applied_rows =
        sqlx_core::query::query("SELECT version FROM schema_migrations ORDER BY version ASC")
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| {
                TelemetryStoreError::Migration(format!("failed to read applied migrations: {e}"))
            })?;

    let mut max_applied: u32 = 0;
    for row in applied_rows {
        let v: i32 = row.try_get("version").map_err(|e| {
            TelemetryStoreError::Migration(format!("invalid schema_migrations.version: {e}"))
        })?;
        let v_u32 = u32::try_from(v).map_err(|_| {
            TelemetryStoreError::Migration(format!("negative schema migration version: {v}"))
        })?;
        max_applied = max_applied.max(v_u32);
    }

    let had_fleet_escalations = max_applied >= 8;
    for migration in MIGRATIONS {
        if migration.version <= max_applied {
            continue;
        }

        for stmt in split_sql_statements(migration.sql) {
            tx.execute(stmt.as_str()).await.map_err(|e| {
                TelemetryStoreError::Migration(format!(
                    "migration {} (v{}) failed: {e}",
                    migration.name, migration.version
                ))
            })?;
        }

        // Applying 0008 in this run already uses the corrected replay order.
        if migration.version == 8 || (migration.version == 10 && had_fleet_escalations) {
            crate::escalations::backfill(&mut tx).await?;
        }
        if migration.version == 17 {
            crate::active::backfill(&mut tx).await?;
        }
        let version_i32 = i32::try_from(migration.version).map_err(|_| {
            TelemetryStoreError::Migration(format!(
                "migration version {} overflows i32",
                migration.version
            ))
        })?;

        sqlx_core::query::query(
            "INSERT INTO schema_migrations (version, applied_at) VALUES ($1, NOW())
             ON CONFLICT (version) DO NOTHING",
        )
        .bind(version_i32)
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            TelemetryStoreError::Migration(format!(
                "failed to record migration v{}: {e}",
                migration.version
            ))
        })?;

        max_applied = migration.version;
    }

    tx.commit().await.map_err(|e| {
        TelemetryStoreError::Migration(format!("failed to commit migration tx: {e}"))
    })?;

    Ok(max_applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_strictly_ascending_and_match_latest_version() {
        assert_ne!(MIGRATIONS, []);
        let mut prev = 0u32;
        for m in MIGRATIONS {
            assert!(
                m.version > prev,
                "migration versions must be strictly ascending"
            );
            assert_ne!(m.name, "");
            assert_ne!(m.sql.trim(), "");
            prev = m.version;
        }
        assert_eq!(prev, LATEST_SCHEMA_VERSION);
    }

    #[test]
    fn init_migration_defines_all_phase1_tables_and_required_indexes() {
        let init_sql = MIGRATIONS[0].sql;
        let statements = split_sql_statements(init_sql);
        assert!(
            statements.len() >= 20,
            "expected all Phase 1 tables and indexes in 0001_init.sql"
        );

        let required_tables = [
            "CREATE TABLE IF NOT EXISTS schema_migrations",
            "CREATE TABLE IF NOT EXISTS telemetry_events",
            "CREATE TABLE IF NOT EXISTS telemetry_metrics",
            "CREATE TABLE IF NOT EXISTS agent_fleet_state",
            "CREATE TABLE IF NOT EXISTS github_timeline_events",
            "CREATE TABLE IF NOT EXISTS issue_lifecycles",
            "CREATE TABLE IF NOT EXISTS issue_participants",
            "CREATE TABLE IF NOT EXISTS execution_baselines",
        ];
        for table in required_tables {
            assert!(
                init_sql.contains(table),
                "0001_init.sql missing required table DDL: {table}"
            );
        }

        let required_indexes = [
            "ON telemetry_events (repo, issue_trace_id, ts)",
            "ON telemetry_events (repo, agent, ts)",
            "ON telemetry_events (agent, ts)",
            "ON telemetry_events (event, ts)",
            "ON telemetry_events (repo, head_sha)",
            "ON telemetry_events (repo, merge_commit_sha)",
            "ON agent_fleet_state (agent, last_seen_at DESC)",
            "ON issue_participants (agent, last_seen_at DESC)",
            "ON issue_participants (repo, issue_number)",
        ];
        for index in required_indexes {
            assert!(
                init_sql.contains(index),
                "0001_init.sql missing required index DDL: {index}"
            );
        }

        // Verify PostgreSQL 16+ commit-safe seq column and role check constraint
        assert!(init_sql.contains("seq BIGINT GENERATED ALWAYS AS IDENTITY NOT NULL UNIQUE"));
        assert!(init_sql.contains("CHECK (role IN ('author', 'reviewer'))"));
    }

    #[test]
    fn work_item_migration_indexes_event_keys_by_repo_and_time() {
        let migration = MIGRATIONS.iter().find(|m| m.version == 9).expect("v9");
        let statements = split_sql_statements(migration.sql);
        for key in ["pr_number", "issue_number"] {
            let columns = format!("ON telemetry_events (repo, {key}, ts)");
            assert!(
                statements.iter().any(|sql| sql.contains(&columns)),
                "{columns}"
            );
        }
    }

    #[test]
    fn split_sql_statements_handles_comments_and_quoted_semicolons() {
        let sample = "
            -- leading comment with ; semicolon
            CREATE TABLE foo (a TEXT DEFAULT 'a;b''c');
            -- trailing comment
            CREATE INDEX idx_foo ON foo (a);
        ";
        let stmts = split_sql_statements(sample);
        assert_eq!(stmts.len(), 2);
        assert_eq!(stmts[0], "CREATE TABLE foo (a TEXT DEFAULT 'a;b''c')");
        assert_eq!(stmts[1], "CREATE INDEX idx_foo ON foo (a)");
    }

    #[test]
    fn migration_0004_defines_option_a_phase_rework_subtotal_columns() {
        let m4 = MIGRATIONS
            .iter()
            .find(|m| m.version == 4)
            .expect("migration v4 present");
        assert_eq!(m4.name, "0004_phase_rework_subtotals");
        let stmts = split_sql_statements(m4.sql);
        assert_eq!(stmts.len(), 3);
        for col in [
            "rework_active_agent_execution_ms BIGINT NOT NULL DEFAULT 0",
            "rework_remote_ci_wait_ms BIGINT NOT NULL DEFAULT 0",
            "rework_peer_review_queue_wait_ms BIGINT NOT NULL DEFAULT 0",
        ] {
            assert!(
                m4.sql.contains(col),
                "0004_phase_rework_subtotals.sql missing column DDL: {col}"
            );
        }
    }

    #[test]
    fn migration_0005_defines_coalesce_recency_expression_indexes() {
        let m5 = MIGRATIONS
            .iter()
            .find(|m| m.version == 5)
            .expect("migration v5 present");
        assert_eq!(m5.name, "0005_issue_lifecycle_recency_indexes");
        let stmts = split_sql_statements(m5.sql);
        assert_eq!(stmts.len(), 4);
        for index_ddl in [
            "CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_recency",
            "ON issue_lifecycles ((COALESCE(merged_at, closed_at, updated_at)) DESC, repo ASC, issue_number DESC)",
            "CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_status_recency",
            "ON issue_lifecycles (status, (COALESCE(merged_at, closed_at, updated_at)) DESC, repo ASC, issue_number DESC)",
            "CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_repo_status_recency",
            "ON issue_lifecycles (repo, status, (COALESCE(merged_at, closed_at, updated_at)) DESC, issue_number DESC)",
            "CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_repo_recency",
            "ON issue_lifecycles (repo, (COALESCE(merged_at, closed_at, updated_at)) DESC, issue_number DESC)",
        ] {
            assert!(
                m5.sql.contains(index_ddl),
                "0005_issue_lifecycle_recency_indexes.sql missing index DDL: {index_ddl}"
            );
        }
    }
}
