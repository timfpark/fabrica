use fabrica_core::telemetry::{event_fields, events};
use fabrica_core::telemetry_api::{
    LocksHealthResponse, TelemetryStore, TelemetryStoreError, TimeRangeQuery,
    compute_duration_distribution,
};
use serde_json::Value;
use std::sync::Arc;

const LOCK_HEALTH_EVENT_NAMES: &[&str] = &[
    events::LOCK_ACQUIRED,
    events::LOCK_CONTENTION,
    events::LOCK_RELEASED,
    events::LOCK_STALE_DELETED,
    events::LOCK_ACQUIRE_EXHAUSTED,
    events::BACKLOG_CONFLICT_RETRYING,
];

/// Read-only analytical query service for `GET /v1/locks/health` per ADR 0007 Section 6
/// and ADR 0008 Views 3 and 5.
///
/// `contention_rate` is defined as `contention_events / (acquisitions + contention_events)`
/// (bounded in `[0.0, 1.0]`, and `0.0` when there are no lock acquisition or contention events).
#[derive(Clone)]
pub struct LocksHealthQueryService<S: TelemetryStore + ?Sized> {
    store: Arc<S>,
}

impl<S: TelemetryStore + ?Sized> LocksHealthQueryService<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self { store }
    }

    /// Computes backlog lock acquisition, contention, staleness, exhaustion, conflict-retry,
    /// and wait/hold duration distributions across one or all repositories over an optional
    /// `[from, to]` inclusive time window.
    pub async fn get_locks_health(
        &self,
        query: &TimeRangeQuery,
    ) -> Result<LocksHealthResponse, TelemetryStoreError> {
        if let (Some(from), Some(to)) = (query.from, query.to)
            && from > to
        {
            return Err(TelemetryStoreError::Validation(
                "`from` must not be later than `to`".to_string(),
            ));
        }

        let effective_query = TimeRangeQuery {
            repo: query
                .repo
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
            agent: None,
            from: query.from,
            to: query.to,
        };

        let raw_events = self
            .store
            .list_events_by_names(LOCK_HEALTH_EVENT_NAMES, &effective_query)
            .await?;

        let mut acquisitions: u64 = 0;
        let mut contention_events: u64 = 0;
        let mut stale_locks_deleted: u64 = 0;
        let mut acquire_exhausted_count: u64 = 0;
        let mut conflict_retries: u64 = 0;
        let mut wait_samples_ms: Vec<u64> = Vec::new();
        let mut hold_samples_ms: Vec<u64> = Vec::new();

        for stored in &raw_events {
            let rec = &stored.record;
            match rec.event.as_str() {
                events::LOCK_ACQUIRED => {
                    acquisitions = acquisitions.saturating_add(1);
                    if let Some(wait_ms) = rec
                        .fields
                        .get(event_fields::WAIT_MS)
                        .or_else(|| rec.fields.get("lock_wait_ms"))
                        .and_then(Value::as_u64)
                    {
                        wait_samples_ms.push(wait_ms);
                    }
                }
                events::LOCK_CONTENTION => {
                    contention_events = contention_events.saturating_add(1);
                }
                events::LOCK_RELEASED => {
                    if let Some(hold_ms) = rec
                        .fields
                        .get("hold_ms")
                        .or_else(|| rec.fields.get("lock_hold_ms"))
                        .and_then(Value::as_u64)
                    {
                        hold_samples_ms.push(hold_ms);
                    }
                }
                events::LOCK_STALE_DELETED => {
                    stale_locks_deleted = stale_locks_deleted.saturating_add(1);
                }
                events::LOCK_ACQUIRE_EXHAUSTED => {
                    acquire_exhausted_count = acquire_exhausted_count.saturating_add(1);
                }
                events::BACKLOG_CONFLICT_RETRYING => {
                    conflict_retries = conflict_retries.saturating_add(1);
                }
                _ => {}
            }
        }

        let total_attempts = acquisitions.saturating_add(contention_events);
        #[allow(clippy::cast_precision_loss)]
        let contention_rate = if total_attempts > 0 {
            (contention_events as f64) / (total_attempts as f64)
        } else {
            0.0
        };

        Ok(LocksHealthResponse {
            acquisitions,
            contention_events,
            contention_rate,
            stale_locks_deleted,
            acquire_exhausted_count,
            conflict_retries,
            lock_wait_ms: compute_duration_distribution(&wait_samples_ms),
            lock_hold_ms: compute_duration_distribution(&hold_samples_ms),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{InMemoryTelemetryStore, dt};
    use chrono::{DateTime, Utc};
    use fabrica_core::config::LogLevel;
    use fabrica_core::telemetry::{CorrelationContext, LogRecord};
    use serde_json::{Map, json};

    fn make_lock_event(
        event_id: &str,
        repo: &str,
        event: &str,
        ts: DateTime<Utc>,
        fields: Map<String, Value>,
    ) -> LogRecord {
        let corr = CorrelationContext {
            agent: "octo-agent-alejandro[bot]".to_string(),
            repo: repo.to_string(),
            run_id: "run-1".to_string(),
            ..Default::default()
        };
        let mut rec = LogRecord::new(LogLevel::Info, event, &corr, ts, fields);
        rec.event_id = event_id.to_string();
        rec
    }

    #[tokio::test]
    async fn empty_window_returns_zeroed_lock_health() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = LocksHealthQueryService::new(store);

        let health = service
            .get_locks_health(&TimeRangeQuery::default())
            .await
            .unwrap();

        assert_eq!(health.acquisitions, 0);
        assert_eq!(health.contention_events, 0);
        assert!((health.contention_rate - 0.0).abs() < f64::EPSILON);
        assert_eq!(health.stale_locks_deleted, 0);
        assert_eq!(health.acquire_exhausted_count, 0);
        assert_eq!(health.conflict_retries, 0);
        assert_eq!(health.lock_wait_ms.count, 0);
        assert!(health.lock_wait_ms.p50_ms.is_none());
        assert_eq!(health.lock_hold_ms.count, 0);
        assert!(health.lock_hold_ms.p50_ms.is_none());
    }

    #[tokio::test]
    async fn rejects_inverted_time_range() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = LocksHealthQueryService::new(store);

        let err = service
            .get_locks_health(&TimeRangeQuery {
                from: Some(dt("2026-12-12T12:00:00Z")),
                to: Some(dt("2026-12-12T10:00:00Z")),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(err, TelemetryStoreError::Validation(_)));
    }

    #[tokio::test]
    async fn aggregates_single_repo_all_repo_and_window_filtered_lock_health() {
        let store = Arc::new(InMemoryTelemetryStore::new());

        let mut acq1 = Map::new();
        acq1.insert("wait_ms".to_string(), json!(0));
        let mut rel1 = Map::new();
        rel1.insert("hold_ms".to_string(), json!(1_200));

        let mut acq2 = Map::new();
        acq2.insert("wait_ms".to_string(), json!(450));
        let mut rel2 = Map::new();
        rel2.insert("hold_ms".to_string(), json!(2_400));

        let mut acq3 = Map::new();
        acq3.insert("wait_ms".to_string(), json!(1_500));
        let mut rel3 = Map::new();
        rel3.insert("hold_ms".to_string(), json!(3_000));

        store
            .ingest_events(&[
                // Repo A inside window
                make_lock_event(
                    "l-1",
                    "octo/alpha",
                    events::LOCK_ACQUIRED,
                    dt("2026-12-12T10:00:00Z"),
                    acq1,
                ),
                make_lock_event(
                    "l-2",
                    "octo/alpha",
                    events::LOCK_RELEASED,
                    dt("2026-12-12T10:00:02Z"),
                    rel1,
                ),
                make_lock_event(
                    "l-3",
                    "octo/alpha",
                    events::LOCK_CONTENTION,
                    dt("2026-12-12T10:05:00Z"),
                    Map::new(),
                ),
                make_lock_event(
                    "l-4",
                    "octo/alpha",
                    events::LOCK_ACQUIRED,
                    dt("2026-12-12T10:05:01Z"),
                    acq2,
                ),
                make_lock_event(
                    "l-5",
                    "octo/alpha",
                    events::BACKLOG_CONFLICT_RETRYING,
                    dt("2026-12-12T10:05:02Z"),
                    Map::new(),
                ),
                make_lock_event(
                    "l-6",
                    "octo/alpha",
                    events::LOCK_RELEASED,
                    dt("2026-12-12T10:05:03Z"),
                    rel2,
                ),
                // Repo B inside window
                make_lock_event(
                    "l-7",
                    "octo/beta",
                    events::LOCK_CONTENTION,
                    dt("2026-12-12T10:10:00Z"),
                    Map::new(),
                ),
                make_lock_event(
                    "l-8",
                    "octo/beta",
                    events::LOCK_STALE_DELETED,
                    dt("2026-12-12T10:10:01Z"),
                    Map::new(),
                ),
                make_lock_event(
                    "l-9",
                    "octo/beta",
                    events::LOCK_ACQUIRED,
                    dt("2026-12-12T10:10:02Z"),
                    acq3,
                ),
                make_lock_event(
                    "l-10",
                    "octo/beta",
                    events::LOCK_RELEASED,
                    dt("2026-12-12T10:10:05Z"),
                    rel3,
                ),
                make_lock_event(
                    "l-11",
                    "octo/beta",
                    events::LOCK_ACQUIRE_EXHAUSTED,
                    dt("2026-12-12T10:20:00Z"),
                    Map::new(),
                ),
                // Repo A outside window (earlier day)
                make_lock_event(
                    "l-old",
                    "octo/alpha",
                    events::LOCK_CONTENTION,
                    dt("2026-12-10T08:00:00Z"),
                    Map::new(),
                ),
            ])
            .await
            .unwrap();

        let service = LocksHealthQueryService::new(store);

        // 1. All repos within window
        let all = service
            .get_locks_health(&TimeRangeQuery {
                from: Some(dt("2026-12-12T09:00:00Z")),
                to: Some(dt("2026-12-12T11:00:00Z")),
                ..Default::default()
            })
            .await
            .unwrap();

        assert_eq!(all.acquisitions, 3);
        assert_eq!(all.contention_events, 2);
        // 2 / (3 + 2) = 0.4
        assert!((all.contention_rate - 0.4).abs() < 1e-9);
        assert_eq!(all.stale_locks_deleted, 1);
        assert_eq!(all.acquire_exhausted_count, 1);
        assert_eq!(all.conflict_retries, 1);
        assert_eq!(all.lock_wait_ms.count, 3);
        assert_eq!(all.lock_wait_ms.p50_ms, Some(450.0));
        assert_eq!(all.lock_wait_ms.p90_ms, Some(1_500.0));
        assert_eq!(all.lock_hold_ms.count, 3);
        assert_eq!(all.lock_hold_ms.p50_ms, Some(2_400.0));
        assert_eq!(all.lock_hold_ms.mean_ms, Some(2_200.0));

        // 2. Single repo (octo/alpha) within window
        let alpha = service
            .get_locks_health(&TimeRangeQuery {
                repo: Some("octo/alpha".to_string()),
                from: Some(dt("2026-12-12T09:00:00Z")),
                to: Some(dt("2026-12-12T11:00:00Z")),
                ..Default::default()
            })
            .await
            .unwrap();

        assert_eq!(alpha.acquisitions, 2);
        assert_eq!(alpha.contention_events, 1);
        // 1 / (2 + 1)
        assert!((alpha.contention_rate - (1.0 / 3.0)).abs() < 1e-9);
        assert_eq!(alpha.stale_locks_deleted, 0);
        assert_eq!(alpha.acquire_exhausted_count, 0);
        assert_eq!(alpha.conflict_retries, 1);
        assert_eq!(alpha.lock_wait_ms.count, 2);
        assert_eq!(alpha.lock_wait_ms.mean_ms, Some(225.0));
    }

    #[tokio::test]
    async fn contention_without_acquisitions_yields_rate_one() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        store
            .ingest_events(&[
                make_lock_event(
                    "c-1",
                    "octo/alpha",
                    events::LOCK_CONTENTION,
                    dt("2026-12-12T10:00:00Z"),
                    Map::new(),
                ),
                make_lock_event(
                    "c-2",
                    "octo/alpha",
                    events::LOCK_ACQUIRE_EXHAUSTED,
                    dt("2026-12-12T10:00:05Z"),
                    Map::new(),
                ),
            ])
            .await
            .unwrap();

        let service = LocksHealthQueryService::new(store);
        let health = service
            .get_locks_health(&TimeRangeQuery::default())
            .await
            .unwrap();
        assert_eq!(health.acquisitions, 0);
        assert_eq!(health.contention_events, 1);
        assert!((health.contention_rate - 1.0).abs() < f64::EPSILON);
        assert_eq!(health.acquire_exhausted_count, 1);
    }
}
