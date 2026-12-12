/// Transaction-scoped PostgreSQL advisory lock key serializing `telemetry_events.seq`
/// assignment across concurrent ingestion transactions (`"fabrseq1"` in ASCII).
pub const INGEST_SEQ_ADVISORY_LOCK_KEY: i64 = 0x6661_6272_7365_7131_i64;

/// Commit-safe `seq` watermark strategy preventing SSE `Last-Event-ID` consumers from
/// permanently skipping events when concurrent PostgreSQL transactions commit out of
/// sequence order (ADR 0007 Section 1 & Section 6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SeqWatermarkStrategy {
    /// Acquires `pg_advisory_xact_lock(INGEST_SEQ_ADVISORY_LOCK_KEY)` inside every
    /// `ingest_events` transaction before inserting into `telemetry_events`, guaranteeing
    /// that `seq` assignment order strictly matches transaction commit order with zero
    /// head-of-line blocking from unrelated transactions.
    #[default]
    AdvisoryLock,
    /// Allows lock-free concurrent ingestion and gates `list_events_after_seq` reads with
    /// `ingest_xid < pg_snapshot_xmin(pg_current_snapshot())` so rows from transactions
    /// at or above the oldest active transaction horizon are held back until all earlier
    /// transactions have committed or rolled back.
    SnapshotXmin,
}

impl SeqWatermarkStrategy {
    /// Returns `true` if `ingest_events` should acquire [`INGEST_SEQ_ADVISORY_LOCK_KEY`].
    pub const fn uses_ingest_advisory_lock(self) -> bool {
        matches!(self, Self::AdvisoryLock)
    }

    /// Returns the optional SQL `AND ...` predicate appended to `list_events_after_seq`
    /// queries to enforce commit-horizon visibility.
    pub const fn read_visibility_predicate(self) -> Option<&'static str> {
        match self {
            Self::AdvisoryLock => None,
            Self::SnapshotXmin => Some("ingest_xid < pg_snapshot_xmin(pg_current_snapshot())"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watermark_strategies_expose_expected_guards() {
        assert_eq!(
            SeqWatermarkStrategy::default(),
            SeqWatermarkStrategy::AdvisoryLock
        );
        assert!(SeqWatermarkStrategy::AdvisoryLock.uses_ingest_advisory_lock());
        assert_eq!(
            SeqWatermarkStrategy::AdvisoryLock.read_visibility_predicate(),
            None
        );

        assert!(!SeqWatermarkStrategy::SnapshotXmin.uses_ingest_advisory_lock());
        assert_eq!(
            SeqWatermarkStrategy::SnapshotXmin.read_visibility_predicate(),
            Some("ingest_xid < pg_snapshot_xmin(pg_current_snapshot())")
        );
    }
}
