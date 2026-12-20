use fabrica_core::telemetry_api::TelemetryStoreError;
use sqlx_core::transaction::Transaction;
use sqlx_postgres::Postgres;

/// Transaction-scoped PostgreSQL advisory lock key serializing `telemetry_events.seq`
/// assignment across concurrent ingestion transactions (`"fabrseq1"` in ASCII).
///
/// Acquiring this lock inside every `ingest_events` transaction before inserting into
/// `telemetry_events` holds the lock until transaction commit or rollback, guaranteeing
/// that `seq` assignment order strictly matches commit visibility order. This prevents
/// SSE `Last-Event-ID` consumers from permanently skipping events across concurrent or
/// multi-row ingestion transactions (ADR 0007 Section 1 & Section 6).
pub const INGEST_SEQ_ADVISORY_LOCK_KEY: i64 = 0x6661_6272_7365_7131_i64;

/// Acquires the transaction-scoped [`INGEST_SEQ_ADVISORY_LOCK_KEY`] advisory lock on `tx`
/// so `telemetry_events.seq` values are assigned in strict commit order.
pub async fn acquire_ingest_seq_lock(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<(), TelemetryStoreError> {
    sqlx_core::query::query("SELECT pg_advisory_xact_lock($1)")
        .bind(INGEST_SEQ_ADVISORY_LOCK_KEY)
        .execute(&mut **tx)
        .await
        .map_err(|e| {
            TelemetryStoreError::Query(format!("failed to acquire ingest seq advisory lock: {e}"))
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::MIGRATION_ADVISORY_LOCK_KEY;

    #[test]
    fn ingest_seq_advisory_lock_key_is_distinct_from_migration_lock_key() {
        assert_eq!(
            INGEST_SEQ_ADVISORY_LOCK_KEY.to_be_bytes(),
            *b"fabrseq1",
            "advisory lock key should encode recognizable ASCII tag"
        );
        assert_ne!(INGEST_SEQ_ADVISORY_LOCK_KEY, MIGRATION_ADVISORY_LOCK_KEY);
    }
}
