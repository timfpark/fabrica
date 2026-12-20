use crate::convert::format_ts;
use chrono::Utc;
use fabrica_core::telemetry_api::TelemetryStoreError;
use rusqlite::{Connection, params};

/// A forward-only embedded SQLite schema migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Ordered list of forward-only SQLite migrations embedded into the binary.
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

/// Ensures `schema_migrations` exists and applies all pending embedded migrations in order.
/// Returns the number of newly applied migrations.
pub fn run_migrations(conn: &mut Connection) -> Result<usize, TelemetryStoreError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            applied_at TEXT NOT NULL
        );",
    )
    .map_err(|err| {
        TelemetryStoreError::Migration(format!("failed creating schema_migrations table: {err}"))
    })?;

    let current = current_schema_version(conn)?;
    let mut applied_count = 0usize;

    for migration in MIGRATIONS {
        if migration.version <= current {
            continue;
        }
        let tx = conn.transaction().map_err(|err| {
            TelemetryStoreError::Migration(format!(
                "failed starting transaction for migration {}: {err}",
                migration.name
            ))
        })?;

        tx.execute_batch(migration.sql).map_err(|err| {
            TelemetryStoreError::Migration(format!(
                "failed executing migration {}: {err}",
                migration.name
            ))
        })?;

        // Applying 0008 in this run already uses the corrected replay order.
        if migration.version == 8 || (migration.version == 10 && current >= 8) {
            crate::escalations::backfill(&tx)?;
        }
        if migration.version == 17 {
            crate::active::backfill(&tx)?;
        }
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
            params![i64::from(migration.version), format_ts(Utc::now())],
        )
        .map_err(|err| {
            TelemetryStoreError::Migration(format!(
                "failed recording migration {}: {err}",
                migration.name
            ))
        })?;

        tx.commit().map_err(|err| {
            TelemetryStoreError::Migration(format!(
                "failed committing migration {}: {err}",
                migration.name
            ))
        })?;

        applied_count += 1;
    }

    Ok(applied_count)
}

/// Reads the highest applied migration version from `schema_migrations` (or `0` if none).
pub fn current_schema_version(conn: &Connection) -> Result<u32, TelemetryStoreError> {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
            [],
            |row| row.get(0),
        )
        .map_err(|err| {
            TelemetryStoreError::Query(format!("failed checking schema_migrations table: {err}"))
        })?;

    if !exists {
        return Ok(0);
    }

    let version: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )
        .map_err(|err| {
            TelemetryStoreError::Query(format!("failed reading schema_migrations version: {err}"))
        })?;

    u32::try_from(version).map_err(|_| {
        TelemetryStoreError::Query(format!("invalid negative schema version: {version}"))
    })
}
