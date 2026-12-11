use crate::baselines::project_execution_baseline;
use crate::fleet::project_fleet_event;
use fabrica_core::TELEMETRY_SCHEMA_VERSION;
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry::{
    LogRecord, MetricRecord, events, redact_log_record, redact_metric_record,
};
use fabrica_core::telemetry_api::{
    ExecutionBaselineRecord, IngestEventsRequest, IngestMetricsRequest, IngestResponse,
    TelemetryStore, TelemetryStoreError,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex as AsyncMutex;

/// Maximum serialized UTF-8 byte length permitted for a single ingested event or metric
/// payload per ADR 0007 Section 1 (64 KiB).
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 64 * 1024;

type AgentKey = (String, String);
type AgentLockMap = StdMutex<HashMap<AgentKey, Arc<AsyncMutex<()>>>>;

/// Storage-agnostic telemetry ingestion service enforcing schema version validation,
/// 64 KiB payload bounds, defensive pattern-based secret scrubbing, and idempotent
/// duplicate handling against [`TelemetryStore`].
#[derive(Clone)]
pub struct TelemetryIngestionService<S: TelemetryStore + ?Sized> {
    store: Arc<S>,
    redactor: SecretRedactor,
    max_event_bytes: usize,
    pending_projection_ids: Arc<StdMutex<HashSet<String>>>,
    agent_locks: Arc<AgentLockMap>,
}

impl<S: TelemetryStore + ?Sized> TelemetryIngestionService<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self {
            store,
            redactor: SecretRedactor::new(),
            max_event_bytes: MAX_EVENT_PAYLOAD_BYTES,
            pending_projection_ids: Arc::new(StdMutex::new(HashSet::new())),
            agent_locks: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    #[must_use]
    pub fn with_redactor(mut self, redactor: SecretRedactor) -> Self {
        self.redactor = redactor;
        self
    }

    #[must_use]
    pub fn with_max_event_bytes(mut self, max_event_bytes: usize) -> Self {
        self.max_event_bytes = max_event_bytes;
        self
    }

    pub fn store(&self) -> &Arc<S> {
        &self.store
    }

    /// Validates, defensively scrubs, deduplicates within-batch, and persists a batch of
    /// [`LogRecord`] events via [`TelemetryStore::ingest_events`], then updates live fleet
    /// state and execution baseline projections for newly accepted events.
    ///
    /// If projection fails after raw events are persisted, the affected `event_id`s are
    /// retained in memory so retrying `ingest_events` with the same batch re-runs projection
    /// even when the store reports them as duplicates. For recovery across process restarts,
    /// callers may replay stored records through [`Self::reproject_events`], or concrete
    /// storage adapters may persist events and projections atomically in one transaction.
    pub async fn ingest_events(
        &self,
        request: IngestEventsRequest,
    ) -> Result<IngestResponse, TelemetryStoreError> {
        let mut valid: Vec<LogRecord> = Vec::with_capacity(request.events.len());
        let mut seen_ids: HashSet<String> = HashSet::with_capacity(request.events.len());
        let mut in_batch_duplicates: usize = 0;
        let mut rejected: usize = 0;

        for record in request.events {
            let Some(scrubbed) = self.validate_and_scrub_event(&record) else {
                rejected += 1;
                continue;
            };
            if !seen_ids.insert(scrubbed.event_id.clone()) {
                in_batch_duplicates += 1;
                continue;
            }
            valid.push(scrubbed);
        }

        if valid.is_empty() {
            return Ok(IngestResponse {
                accepted: 0,
                duplicates: in_batch_duplicates,
                rejected,
            });
        }

        let stored = self.store.ingest_events(&valid).await?;

        let to_project_ids = self.claim_projection_ids(&stored.accepted_event_ids, &valid);

        if !to_project_ids.is_empty() {
            let records_to_project: Vec<&LogRecord> = valid
                .iter()
                .filter(|record| to_project_ids.contains(&record.event_id))
                .collect();

            if let Err(err) = self.project_accepted_events(&records_to_project).await {
                self.requeue_projection_ids(to_project_ids);
                return Err(err);
            }
        }

        Ok(IngestResponse {
            accepted: stored.response.accepted,
            duplicates: stored
                .response
                .duplicates
                .saturating_add(in_batch_duplicates),
            rejected: stored.response.rejected.saturating_add(rejected),
        })
    }

    /// Re-runs fleet-state and execution-baseline projections for already-stored events
    /// (for example, to recover after a crash between [`TelemetryStore::ingest_events`] and
    /// projection).
    pub async fn reproject_events(&self, records: &[LogRecord]) -> Result<(), TelemetryStoreError> {
        if records.is_empty() {
            return Ok(());
        }
        let refs: Vec<&LogRecord> = records.iter().collect();
        self.project_accepted_events(&refs).await?;
        let mut pending = self
            .pending_projection_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for record in records {
            pending.remove(&record.event_id);
        }
        Ok(())
    }

    fn claim_projection_ids(
        &self,
        accepted_event_ids: &[String],
        valid: &[LogRecord],
    ) -> HashSet<String> {
        let mut pending = self
            .pending_projection_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut ids: HashSet<String> = accepted_event_ids.iter().cloned().collect();
        for record in valid {
            if pending.remove(&record.event_id) {
                ids.insert(record.event_id.clone());
            }
        }
        ids
    }

    fn requeue_projection_ids(&self, ids: HashSet<String>) {
        let mut pending = self
            .pending_projection_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.extend(ids);
    }

    fn agent_lock(&self, repo: &str, agent: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self
            .agent_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(
            locks
                .entry((repo.to_string(), agent.to_string()))
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    async fn project_accepted_events(
        &self,
        accepted_records: &[&LogRecord],
    ) -> Result<(), TelemetryStoreError> {
        let mut fleet_batches: BTreeMap<(&str, &str), Vec<&LogRecord>> = BTreeMap::new();
        let mut baselines: Vec<ExecutionBaselineRecord> = Vec::new();

        for &record in accepted_records {
            if matches!(
                record.event.as_str(),
                events::RUNNER_HEARTBEAT | events::RUNNER_STOPPED
            ) && !record.repo.trim().is_empty()
                && !record.agent.trim().is_empty()
            {
                fleet_batches
                    .entry((record.repo.as_str(), record.agent.as_str()))
                    .or_default()
                    .push(record);
            }

            if let Some(baseline) = project_execution_baseline(record) {
                baselines.push(baseline);
            }
        }

        for ((repo, agent), records) in fleet_batches {
            let lock = self.agent_lock(repo, agent);
            let _guard = lock.lock().await;
            let mut current = self.store.get_fleet_state(repo, agent).await?;
            let mut changed = false;
            for record in records {
                if let Some(updated) = project_fleet_event(current.as_ref(), record) {
                    current = Some(updated);
                    changed = true;
                }
            }
            if changed && let Some(updated) = current {
                self.store.upsert_fleet_state(&updated).await?;
            }
        }

        if !baselines.is_empty() {
            self.store.insert_execution_baselines(&baselines).await?;
        }

        Ok(())
    }

    /// Validates, defensively scrubs, deduplicates within-batch, and persists a batch of
    /// [`MetricRecord`] samples via [`TelemetryStore::ingest_metrics`].
    pub async fn ingest_metrics(
        &self,
        request: IngestMetricsRequest,
    ) -> Result<IngestResponse, TelemetryStoreError> {
        let mut valid: Vec<MetricRecord> = Vec::with_capacity(request.metrics.len());
        let mut seen_ids: HashSet<String> = HashSet::with_capacity(request.metrics.len());
        let mut in_batch_duplicates: usize = 0;
        let mut rejected: usize = 0;

        for metric in request.metrics {
            let Some(scrubbed) = self.validate_and_scrub_metric(&metric) else {
                rejected += 1;
                continue;
            };
            if !seen_ids.insert(scrubbed.event_id.clone()) {
                in_batch_duplicates += 1;
                continue;
            }
            valid.push(scrubbed);
        }

        if valid.is_empty() {
            return Ok(IngestResponse {
                accepted: 0,
                duplicates: in_batch_duplicates,
                rejected,
            });
        }

        let stored = self.store.ingest_metrics(&valid).await?;
        Ok(IngestResponse {
            accepted: stored.accepted,
            duplicates: stored.duplicates.saturating_add(in_batch_duplicates),
            rejected: stored.rejected.saturating_add(rejected),
        })
    }

    /// Parses and ingests a raw newline-delimited JSON (`stderr` NDJSON) stream, rejecting
    /// oversized or malformed lines individually without aborting valid records.
    pub async fn ingest_ndjson(&self, ndjson: &str) -> Result<IngestResponse, TelemetryStoreError> {
        let mut parsed = Vec::new();
        let mut line_rejected: usize = 0;

        for line in ndjson.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.len() > self.max_event_bytes {
                line_rejected += 1;
                continue;
            }
            match serde_json::from_str::<LogRecord>(trimmed) {
                Ok(record) => parsed.push(record),
                Err(_) => line_rejected += 1,
            }
        }

        let mut response = self
            .ingest_events(IngestEventsRequest { events: parsed })
            .await?;
        response.rejected = response.rejected.saturating_add(line_rejected);
        Ok(response)
    }

    fn validate_and_scrub_event(&self, record: &LogRecord) -> Option<LogRecord> {
        if record.telemetry_schema_version != TELEMETRY_SCHEMA_VERSION {
            return None;
        }
        if record.event_id.trim().is_empty() || record.event.trim().is_empty() {
            return None;
        }
        let raw_len = serde_json::to_vec(record).ok()?.len();
        if raw_len > self.max_event_bytes {
            return None;
        }
        let scrubbed = redact_log_record(record, &self.redactor);
        let scrubbed_len = serde_json::to_vec(&scrubbed).ok()?.len();
        if scrubbed_len > self.max_event_bytes {
            return None;
        }
        Some(scrubbed)
    }

    fn validate_and_scrub_metric(&self, metric: &MetricRecord) -> Option<MetricRecord> {
        if metric.telemetry_schema_version != TELEMETRY_SCHEMA_VERSION {
            return None;
        }
        if metric.event_id.trim().is_empty() || metric.name.trim().is_empty() {
            return None;
        }
        if !metric.value.is_finite() {
            return None;
        }
        let raw_len = serde_json::to_vec(metric).ok()?.len();
        if raw_len > self.max_event_bytes {
            return None;
        }
        let scrubbed = redact_metric_record(metric, &self.redactor);
        let scrubbed_len = serde_json::to_vec(&scrubbed).ok()?.len();
        if scrubbed_len > self.max_event_bytes {
            return None;
        }
        Some(scrubbed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{InMemoryTelemetryStore, dt, sample_log_record, sample_metric};
    use fabrica_core::secret::{REDACTED, SecretString};
    use fabrica_core::telemetry::events;
    use serde_json::{Map, json};
    use std::collections::BTreeMap;

    #[tokio::test]
    async fn ingests_events_idempotently_across_and_within_batches() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = TelemetryIngestionService::new(store.clone());

        let first = sample_log_record("evt-1", events::WORK_CLAIMED, dt("2026-12-11T12:00:00Z"));
        let dup_in_batch = first.clone();
        let second = sample_log_record("evt-2", events::PR_OPENED, dt("2026-12-11T12:01:00Z"));

        let res1 = service
            .ingest_events(IngestEventsRequest {
                events: vec![first.clone(), dup_in_batch, second],
            })
            .await
            .unwrap();
        assert_eq!(
            res1,
            IngestResponse {
                accepted: 2,
                duplicates: 1,
                rejected: 0,
            }
        );

        let res2 = service
            .ingest_events(IngestEventsRequest {
                events: vec![first],
            })
            .await
            .unwrap();
        assert_eq!(
            res2,
            IngestResponse {
                accepted: 0,
                duplicates: 1,
                rejected: 0,
            }
        );

        let stored = store.stored_events();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].record.event_id, "evt-1");
        assert_eq!(stored[1].record.event_id, "evt-2");
    }

    #[tokio::test]
    async fn enforces_schema_version_and_64kib_event_payload_bounds() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = TelemetryIngestionService::new(store.clone());

        let mut wrong_version =
            sample_log_record("evt-v2", events::WORK_CLAIMED, dt("2026-12-11T12:00:00Z"));
        wrong_version.telemetry_schema_version = 2;

        let mut empty_id = sample_log_record("", events::WORK_CLAIMED, dt("2026-12-11T12:00:00Z"));
        empty_id.event_id = "   ".to_string();

        let mut oversized =
            sample_log_record("evt-big", events::WORK_CLAIMED, dt("2026-12-11T12:00:00Z"));
        oversized.fields.insert(
            "blob".to_string(),
            json!("x".repeat(MAX_EVENT_PAYLOAD_BYTES)),
        );

        let valid = sample_log_record("evt-ok", events::WORK_CLAIMED, dt("2026-12-11T12:00:00Z"));

        let res = service
            .ingest_events(IngestEventsRequest {
                events: vec![wrong_version, empty_id, oversized, valid],
            })
            .await
            .unwrap();
        assert_eq!(
            res,
            IngestResponse {
                accepted: 1,
                duplicates: 0,
                rejected: 3,
            }
        );
        assert_eq!(store.stored_events().len(), 1);
        assert_eq!(store.stored_events()[0].record.event_id, "evt-ok");
    }

    #[tokio::test]
    async fn scrubs_pattern_and_registered_secrets_before_persisting_events_and_metrics() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let mut redactor = SecretRedactor::new();
        redactor.register(&SecretString::new("custom-secret-value-999"));
        let service = TelemetryIngestionService::new(store.clone()).with_redactor(redactor);

        let mut rec = sample_log_record(
            "evt-secret",
            events::WORK_CLAIMED,
            dt("2026-12-11T12:00:00Z"),
        );
        let mut fields = Map::new();
        fields.insert(
            "message".to_string(),
            json!(
                "leaked ghp_1234567890abcdef and Authorization: Bearer tok_secret_xyz and custom-secret-value-999"
            ),
        );
        rec.fields = fields;

        let res = service
            .ingest_events(IngestEventsRequest { events: vec![rec] })
            .await
            .unwrap();
        assert_eq!(res.accepted, 1);

        let stored = store.stored_events();
        let msg = stored[0].record.fields["message"].as_str().unwrap();
        assert!(!msg.contains("ghp_1234567890abcdef"));
        assert!(!msg.contains("tok_secret_xyz"));
        assert!(!msg.contains("custom-secret-value-999"));
        assert!(msg.contains(REDACTED));

        let mut labels = BTreeMap::new();
        labels.insert("repo".to_string(), "octo/demo".to_string());
        labels.insert(
            "detail".to_string(),
            "token github_pat_abcdefghijklm".to_string(),
        );
        let metric = sample_metric("met-secret", 42.0, labels, dt("2026-12-11T12:00:00Z"));
        let mres = service
            .ingest_metrics(IngestMetricsRequest {
                metrics: vec![metric],
            })
            .await
            .unwrap();
        assert_eq!(mres.accepted, 1);
        let stored_metrics = store.stored_metrics();
        assert!(!stored_metrics[0].labels["detail"].contains("github_pat_abcdefghijklm"));
        assert!(stored_metrics[0].labels["detail"].contains(REDACTED));
    }

    #[tokio::test]
    async fn ingests_metrics_with_idempotency_and_validation() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = TelemetryIngestionService::new(store.clone());

        let m1 = sample_metric("met-1", 12.5, BTreeMap::new(), dt("2026-12-11T12:00:00Z"));
        let m1_dup = m1.clone();
        let mut m_bad_ver =
            sample_metric("met-v2", 1.0, BTreeMap::new(), dt("2026-12-11T12:00:00Z"));
        m_bad_ver.telemetry_schema_version = 99;
        let m_nan = sample_metric(
            "met-nan",
            f64::NAN,
            BTreeMap::new(),
            dt("2026-12-11T12:00:00Z"),
        );

        let res = service
            .ingest_metrics(IngestMetricsRequest {
                metrics: vec![m1.clone(), m1_dup, m_bad_ver, m_nan],
            })
            .await
            .unwrap();
        assert_eq!(
            res,
            IngestResponse {
                accepted: 1,
                duplicates: 1,
                rejected: 2,
            }
        );

        let res_again = service
            .ingest_metrics(IngestMetricsRequest { metrics: vec![m1] })
            .await
            .unwrap();
        assert_eq!(
            res_again,
            IngestResponse {
                accepted: 0,
                duplicates: 1,
                rejected: 0,
            }
        );
    }

    #[tokio::test]
    async fn ingests_ndjson_with_malformed_oversized_and_duplicate_lines() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = TelemetryIngestionService::new(store.clone());

        let rec1 = sample_log_record("nd-1", events::WORK_CLAIMED, dt("2026-12-11T12:00:00Z"));
        let rec2 = sample_log_record("nd-2", events::PR_OPENED, dt("2026-12-11T12:01:00Z"));
        let line1 = serde_json::to_string(&rec1).unwrap();
        let line2 = serde_json::to_string(&rec2).unwrap();
        let oversized_line = format!("{{\"pad\":\"{}\"}}", "a".repeat(MAX_EVENT_PAYLOAD_BYTES));

        let ndjson =
            format!("\n{line1}\nnot valid json\n{oversized_line}\n{line1}\n{line2}\n   \n");

        let res = service.ingest_ndjson(&ndjson).await.unwrap();
        assert_eq!(
            res,
            IngestResponse {
                accepted: 2,
                duplicates: 1,
                rejected: 2,
            }
        );
        assert_eq!(store.stored_events().len(), 2);
    }

    #[tokio::test]
    async fn projects_only_newly_accepted_events_so_duplicates_do_not_double_count_baselines() {
        use crate::baselines::{
            BaselineProjectorService, CommandBaselineFilter, DEFAULT_MAX_RECENT_SAMPLES,
        };
        use crate::test_support::sample_command_event;
        use fabrica_core::telemetry::HostProfile;
        use fabrica_core::telemetry_api::TimeRangeQuery;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = TelemetryIngestionService::new(store.clone());
        let baselines = BaselineProjectorService::new(store);

        let host = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        };
        let cmd = sample_command_event(
            "cmd-idemp-1",
            "octo/demo",
            "cmd:dup123",
            "warm",
            &host,
            "pr",
            1_500,
            0,
            dt("2026-12-11T12:00:00Z"),
        );

        let r1 = service
            .ingest_events(IngestEventsRequest {
                events: vec![cmd.clone()],
            })
            .await
            .unwrap();
        assert_eq!(r1.accepted, 1);

        let r2 = service
            .ingest_events(IngestEventsRequest { events: vec![cmd] })
            .await
            .unwrap();
        assert_eq!(r2.accepted, 0);
        assert_eq!(r2.duplicates, 1);

        let resp = baselines
            .query_command_baselines(
                &TimeRangeQuery {
                    repo: Some("octo/demo".to_string()),
                    from: None,
                    to: None,
                },
                &CommandBaselineFilter {
                    command_fingerprint: Some("cmd:dup123".to_string()),
                    ..Default::default()
                },
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(resp.groups.len(), 1);
        assert_eq!(resp.groups[0].distribution.count, 1);
    }

    struct FaultyProjectionStore {
        inner: InMemoryTelemetryStore,
        fail_next_upsert: std::sync::atomic::AtomicBool,
        /// When true, `upsert_fleet_state` yields before writing and bypasses monotonic
        /// overwrite checks to test service-level per-agent serialization.
        yield_and_overwrite_fleet: bool,
    }

    impl FaultyProjectionStore {
        fn failing_once() -> Self {
            Self {
                inner: InMemoryTelemetryStore::new(),
                fail_next_upsert: std::sync::atomic::AtomicBool::new(true),
                yield_and_overwrite_fleet: false,
            }
        }

        fn yielding_unprotected() -> Self {
            Self {
                inner: InMemoryTelemetryStore::new(),
                fail_next_upsert: std::sync::atomic::AtomicBool::new(false),
                yield_and_overwrite_fleet: true,
            }
        }
    }

    impl TelemetryStore for FaultyProjectionStore {
        fn backend_name(&self) -> &'static str {
            self.inner.backend_name()
        }

        fn schema_version(
            &self,
        ) -> fabrica_core::telemetry_api::BoxFuture<'_, Result<u32, TelemetryStoreError>> {
            self.inner.schema_version()
        }

        fn ingest_events<'a>(
            &'a self,
            events: &'a [LogRecord],
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::IngestEventsOutcome, TelemetryStoreError>,
        > {
            self.inner.ingest_events(events)
        }

        fn ingest_metrics<'a>(
            &'a self,
            metrics: &'a [MetricRecord],
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<IngestResponse, TelemetryStoreError>>
        {
            self.inner.ingest_metrics(metrics)
        }

        fn upsert_github_timeline_events<'a>(
            &'a self,
            events: &'a [fabrica_core::telemetry_api::StoredGitHubTimelineEvent],
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<usize, TelemetryStoreError>>
        {
            self.inner.upsert_github_timeline_events(events)
        }

        fn get_fleet_state<'a>(
            &'a self,
            repo: &'a str,
            agent: &'a str,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Option<fabrica_core::telemetry_api::AgentFleetStateRecord>, TelemetryStoreError>,
        > {
            Box::pin(async move {
                let state = self.inner.get_fleet_state(repo, agent).await?;
                if self.yield_and_overwrite_fleet {
                    tokio::task::yield_now().await;
                }
                Ok(state)
            })
        }

        fn upsert_fleet_state<'a>(
            &'a self,
            state: &'a fabrica_core::telemetry_api::AgentFleetStateRecord,
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<(), TelemetryStoreError>> {
            Box::pin(async move {
                if self
                    .fail_next_upsert
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(TelemetryStoreError::Query(
                        "transient fleet projection failure".to_string(),
                    ));
                }
                if self.yield_and_overwrite_fleet {
                    tokio::task::yield_now().await;
                    self.inner.overwrite_fleet_state_unchecked(state);
                    return Ok(());
                }
                self.inner.upsert_fleet_state(state).await
            })
        }

        fn list_fleet_agents<'a>(
            &'a self,
            repo: Option<&'a str>,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::AgentFleetStateRecord>, TelemetryStoreError>,
        > {
            self.inner.list_fleet_agents(repo)
        }

        fn list_events_after_seq<'a>(
            &'a self,
            repo: Option<&'a str>,
            after_seq: i64,
            limit: usize,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::StoredTelemetryEvent>, TelemetryStoreError>,
        > {
            self.inner.list_events_after_seq(repo, after_seq, limit)
        }

        fn get_issue_events<'a>(
            &'a self,
            repo: &'a str,
            issue_trace_id: &'a str,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::StoredTelemetryEvent>, TelemetryStoreError>,
        > {
            self.inner.get_issue_events(repo, issue_trace_id)
        }

        fn get_issue_github_timeline<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<
                Vec<fabrica_core::telemetry_api::StoredGitHubTimelineEvent>,
                TelemetryStoreError,
            >,
        > {
            self.inner.get_issue_github_timeline(repo, issue_number)
        }

        fn list_issue_lifecycles<'a>(
            &'a self,
            query: &'a fabrica_core::telemetry_api::TimeRangeQuery,
            pagination: &'a fabrica_core::telemetry_api::PaginationQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::IssuesListResponse, TelemetryStoreError>,
        > {
            self.inner.list_issue_lifecycles(query, pagination)
        }

        fn upsert_issue_lifecycle<'a>(
            &'a self,
            summary: &'a fabrica_core::telemetry_api::IssueLifecycleSummary,
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<(), TelemetryStoreError>> {
            self.inner.upsert_issue_lifecycle(summary)
        }

        fn insert_execution_baselines<'a>(
            &'a self,
            baselines: &'a [ExecutionBaselineRecord],
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<usize, TelemetryStoreError>>
        {
            self.inner.insert_execution_baselines(baselines)
        }

        fn query_execution_baselines<'a>(
            &'a self,
            source: Option<&'a str>,
            query: &'a fabrica_core::telemetry_api::TimeRangeQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<ExecutionBaselineRecord>, TelemetryStoreError>,
        > {
            self.inner.query_execution_baselines(source, query)
        }
    }

    #[tokio::test]
    async fn retries_projection_after_transient_failure_without_double_counting() {
        use crate::baselines::{
            BaselineProjectorService, CommandBaselineFilter, DEFAULT_MAX_RECENT_SAMPLES,
        };
        use crate::test_support::{sample_command_event, sample_heartbeat_event};
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::{HostProfile, RunnerState};
        use fabrica_core::telemetry_api::TimeRangeQuery;

        let store = Arc::new(FaultyProjectionStore::failing_once());
        let service = TelemetryIngestionService::new(store.clone());
        let baselines = BaselineProjectorService::new(store.clone());

        let hb = sample_heartbeat_event(
            "hb-retry-1",
            "octo/demo",
            "agent-a",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(dt("2026-12-11T12:00:00Z")),
            30,
            dt("2026-12-11T12:00:10Z"),
        );
        let host = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        };
        let cmd = sample_command_event(
            "cmd-retry-1",
            "octo/demo",
            "cmd:retry123",
            "warm",
            &host,
            "pr",
            1_200,
            0,
            dt("2026-12-11T12:00:10Z"),
        );

        let err = service
            .ingest_events(IngestEventsRequest {
                events: vec![hb.clone(), cmd.clone()],
            })
            .await
            .unwrap_err();
        assert!(matches!(err, TelemetryStoreError::Query(_)));
        assert!(
            store
                .get_fleet_state("octo/demo", "agent-a")
                .await
                .unwrap()
                .is_none()
        );

        // Retry with the same batch: events are duplicates in the store, yet projections run.
        let retry_res = service
            .ingest_events(IngestEventsRequest {
                events: vec![hb.clone(), cmd.clone()],
            })
            .await
            .unwrap();
        assert_eq!(retry_res.accepted, 0);
        assert_eq!(retry_res.duplicates, 2);

        let fleet = store
            .get_fleet_state("octo/demo", "agent-a")
            .await
            .unwrap()
            .expect("fleet state projected on retry");
        assert_eq!(fleet.last_seen_at, dt("2026-12-11T12:00:10Z"));

        // A third duplicate call must not double-count baselines.
        let dup_res = service
            .ingest_events(IngestEventsRequest {
                events: vec![hb, cmd],
            })
            .await
            .unwrap();
        assert_eq!(dup_res.duplicates, 2);

        let resp = baselines
            .query_command_baselines(
                &TimeRangeQuery {
                    repo: Some("octo/demo".to_string()),
                    from: None,
                    to: None,
                },
                &CommandBaselineFilter {
                    command_fingerprint: Some("cmd:retry123".to_string()),
                    ..Default::default()
                },
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(resp.groups.len(), 1);
        assert_eq!(resp.groups[0].distribution.count, 1);
    }

    #[tokio::test]
    async fn reproject_events_recovers_projections_across_service_restart() {
        use crate::test_support::sample_heartbeat_event;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;

        let store = Arc::new(FaultyProjectionStore::failing_once());
        let first_service = TelemetryIngestionService::new(store.clone());

        let hb = sample_heartbeat_event(
            "hb-crash-1",
            "octo/demo",
            "agent-b",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(dt("2026-12-11T12:00:00Z")),
            30,
            dt("2026-12-11T12:05:00Z"),
        );

        assert!(
            first_service
                .ingest_events(IngestEventsRequest { events: vec![hb] })
                .await
                .is_err()
        );

        // Simulate a fresh service instance recovering from persisted events.
        let restarted_service = TelemetryIngestionService::new(store.clone());
        let stored = store
            .list_events_after_seq(Some("octo/demo"), 0, 100)
            .await
            .unwrap();
        let records: Vec<LogRecord> = stored.into_iter().map(|e| e.record).collect();
        restarted_service.reproject_events(&records).await.unwrap();

        let fleet = store
            .get_fleet_state("octo/demo", "agent-b")
            .await
            .unwrap()
            .expect("fleet state recovered via reproject_events");
        assert_eq!(fleet.last_seen_at, dt("2026-12-11T12:05:00Z"));
    }

    #[tokio::test]
    async fn concurrent_ingest_for_same_agent_preserves_newest_fleet_snapshot() {
        use crate::test_support::sample_heartbeat_event;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;

        let store = Arc::new(FaultyProjectionStore::yielding_unprotected());
        let service = TelemetryIngestionService::new(store.clone());

        let older = sample_heartbeat_event(
            "hb-conc-old",
            "octo/demo",
            "agent-c",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(dt("2026-12-11T12:00:00Z")),
            30,
            dt("2026-12-11T12:00:10Z"),
        );
        let newer = sample_heartbeat_event(
            "hb-conc-new",
            "octo/demo",
            "agent-c",
            "run-1",
            RunnerState::Idle,
            None,
            None,
            30,
            dt("2026-12-11T12:01:00Z"),
        );

        let (r1, r2) = tokio::join!(
            service.ingest_events(IngestEventsRequest {
                events: vec![older],
            }),
            service.ingest_events(IngestEventsRequest {
                events: vec![newer],
            }),
        );
        r1.unwrap();
        r2.unwrap();

        let fleet = store
            .get_fleet_state("octo/demo", "agent-c")
            .await
            .unwrap()
            .expect("fleet state present");
        assert_eq!(fleet.last_seen_at, dt("2026-12-11T12:01:00Z"));
        assert_eq!(fleet.reported_state, RunnerState::Idle);
    }

    #[tokio::test]
    async fn in_memory_store_upsert_fleet_state_rejects_older_last_seen_at() {
        use crate::fleet::project_fleet_event;
        use crate::test_support::sample_heartbeat_event;
        use fabrica_core::telemetry::RunnerState;

        let store = InMemoryTelemetryStore::new();
        let newer_hb = sample_heartbeat_event(
            "hb-mono-new",
            "octo/demo",
            "agent-d",
            "run-2",
            RunnerState::Idle,
            None,
            None,
            30,
            dt("2026-12-11T12:10:00Z"),
        );
        let older_hb = sample_heartbeat_event(
            "hb-mono-old",
            "octo/demo",
            "agent-d",
            "run-1",
            RunnerState::Active,
            None,
            None,
            30,
            dt("2026-12-11T12:05:00Z"),
        );

        let newer_state = project_fleet_event(None, &newer_hb).unwrap();
        let older_state = project_fleet_event(None, &older_hb).unwrap();

        store.upsert_fleet_state(&newer_state).await.unwrap();
        store.upsert_fleet_state(&older_state).await.unwrap();

        let persisted = store
            .get_fleet_state("octo/demo", "agent-d")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.last_seen_at, dt("2026-12-11T12:10:00Z"));
        assert_eq!(persisted.run_id, "run-2");
    }
}
