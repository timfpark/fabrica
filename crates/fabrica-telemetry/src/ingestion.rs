use crate::baselines::project_execution_baseline;
use crate::fleet::project_fleet_events;
use crate::stream::TelemetryEventHub;
use chrono::Utc;
use fabrica_core::TELEMETRY_SCHEMA_VERSION;
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry::{
    LogRecord, MetricRecord, events, redact_log_record, redact_metric_record,
};
use fabrica_core::telemetry_api::{
    AgentIssueRole, ExecutionBaselineRecord, FleetAgentView, IngestEventsRequest,
    IngestMetricsRequest, IngestResponse, IssueParticipantRecord, StoredTelemetryEvent,
    TelemetryStore, TelemetryStoreError, derive_issue_participant,
};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex as AsyncMutex;

/// Maximum serialized UTF-8 byte length permitted for a single ingested event or metric
/// payload per ADR 0007 Section 1 (64 KiB).
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 64 * 1024;

/// Maximum number of failed-projection `event_id`s retained in process memory for
/// same-instance retry recovery before oldest entries are evicted.
pub const MAX_PENDING_PROJECTION_IDS: usize = 10_000;

/// Multiplier applied to `max_event_bytes` for the cheap pre-parse NDJSON line-length guard.
///
/// Allows lines with insignificant JSON whitespace or verbose escaping whose normalized
/// serialized [`LogRecord`] still fits within `max_event_bytes` to reach deserialization,
/// while rejecting pathologically huge lines before invoking `serde_json`. Exact payload
/// enforcement happens on the serialized [`LogRecord`] inside `validate_and_scrub_event`.
const NDJSON_PREPARSE_LIMIT_MULTIPLIER: usize = 2;

type AgentKey = (String, String);
type AgentLockMap = StdMutex<HashMap<AgentKey, Arc<AsyncMutex<()>>>>;

/// RAII handle to a per-`(repo, agent)` projection lock entry that prunes the entry from
/// [`AgentLockMap`] on drop when no other task holds a reference.
struct AgentLockEntryGuard<'a> {
    locks: &'a AgentLockMap,
    key: AgentKey,
    lock: Arc<AsyncMutex<()>>,
}

impl Drop for AgentLockEntryGuard<'_> {
    fn drop(&mut self) {
        let mut locks = self
            .locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = locks.get(&self.key)
            && Arc::ptr_eq(existing, &self.lock)
            && Arc::strong_count(existing) == 2
        {
            locks.remove(&self.key);
        }
    }
}

/// FIFO-bounded set of pending projection `event_id`s so abandoned retries cannot grow
/// process memory without bound.
struct BoundedPendingIds {
    capacity: usize,
    next_seq: u64,
    entries: HashMap<String, u64>,
    order: VecDeque<(String, u64)>,
}

impl BoundedPendingIds {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            next_seq: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, id: String) {
        if self.capacity == 0 || self.entries.contains_key(&id) {
            return;
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.entries.insert(id.clone(), seq);
        self.order.push_back((id, seq));

        while self.entries.len() > self.capacity {
            let Some((oldest, oldest_seq)) = self.order.pop_front() else {
                break;
            };
            if self.entries.get(&oldest).copied() == Some(oldest_seq) {
                self.entries.remove(&oldest);
            }
        }
        self.compact_if_needed();
    }

    fn extend(&mut self, ids: impl IntoIterator<Item = String>) {
        for id in ids {
            self.insert(id);
        }
    }

    fn remove(&mut self, id: &str) -> bool {
        let removed = self.entries.remove(id).is_some();
        if self.entries.is_empty() {
            self.order.clear();
        } else {
            self.compact_if_needed();
        }
        removed
    }

    fn compact_if_needed(&mut self) {
        let threshold = self.capacity.saturating_mul(4).max(64);
        if self.order.len() > threshold {
            self.order
                .retain(|(id, seq)| self.entries.get(id).copied() == Some(*seq));
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn contains(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }
}

/// Storage-agnostic telemetry ingestion service enforcing schema version validation,
/// 64 KiB payload bounds, defensive pattern-based secret scrubbing, and idempotent
/// duplicate handling against [`TelemetryStore`].
#[derive(Clone)]
pub struct TelemetryIngestionService<S: TelemetryStore + ?Sized> {
    store: Arc<S>,
    redactor: SecretRedactor,
    max_event_bytes: usize,
    pending_projection_ids: Arc<StdMutex<BoundedPendingIds>>,
    agent_locks: Arc<AgentLockMap>,
    event_hub: Option<TelemetryEventHub>,
}

impl<S: TelemetryStore + ?Sized> TelemetryIngestionService<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self {
            store,
            redactor: SecretRedactor::new(),
            max_event_bytes: MAX_EVENT_PAYLOAD_BYTES,
            pending_projection_ids: Arc::new(StdMutex::new(BoundedPendingIds::new(
                MAX_PENDING_PROJECTION_IDS,
            ))),
            agent_locks: Arc::new(StdMutex::new(HashMap::new())),
            event_hub: None,
        }
    }

    #[must_use]
    pub fn with_redactor(mut self, redactor: SecretRedactor) -> Self {
        self.redactor = redactor;
        self
    }

    /// Attaches a live [`TelemetryEventHub`] so newly accepted events and updated fleet
    /// snapshots are broadcast to SSE subscribers without coupling ingestion to HTTP.
    #[must_use]
    pub fn with_event_hub(mut self, hub: TelemetryEventHub) -> Self {
        self.event_hub = Some(hub);
        self
    }

    /// Tightens the per-event and per-metric serialized UTF-8 payload limit.
    ///
    /// Values above [`MAX_EVENT_PAYLOAD_BYTES`] (64 KiB per ADR 0007 Section 1) are clamped
    /// to [`MAX_EVENT_PAYLOAD_BYTES`] so callers cannot weaken the specification bound.
    #[must_use]
    pub fn with_max_event_bytes(mut self, max_event_bytes: usize) -> Self {
        self.max_event_bytes = max_event_bytes.min(MAX_EVENT_PAYLOAD_BYTES);
        self
    }

    pub fn store(&self) -> &Arc<S> {
        &self.store
    }

    /// Validates, defensively scrubs, deduplicates within-batch, and persists a batch of
    /// [`LogRecord`] events via [`TelemetryStore::ingest_events`], then publishes live SSE
    /// notifications and updates live fleet state, `issue_participants`, and execution
    /// baseline projections for newly accepted events.
    ///
    /// When the underlying [`TelemetryStore`] sets `projections_applied = true` (as atomic
    /// transactional adapters such as SQLite and PostgreSQL do), post-ingest re-projection
    /// is skipped and SSE `fleet.updated` notifications are published directly from
    /// `updated_fleet_states`.
    ///
    /// For non-transactional stores (`projections_applied = false`), if projection fails
    /// after raw events are persisted, the affected `event_id`s are retained in a bounded
    /// process-local FIFO set (capped at [`MAX_PENDING_PROJECTION_IDS`]) so retrying
    /// `ingest_events` against the same instance re-runs projection even when the store
    /// reports them as duplicates. For recovery across process restarts or multi-replica
    /// deployments, callers should rely on durable replay through [`Self::reproject_events`]
    /// or adapter-level atomic event+projection transactions.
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

        if let Some(ref hub) = self.event_hub
            && !stored.accepted_event_seqs.is_empty()
        {
            let record_by_id: HashMap<&str, &LogRecord> = valid
                .iter()
                .map(|record| (record.event_id.as_str(), record))
                .collect();
            for (event_id, seq) in &stored.accepted_event_seqs {
                if let Some(&record) = record_by_id.get(event_id.as_str()) {
                    hub.publish_telemetry_event(StoredTelemetryEvent {
                        seq: *seq,
                        record: record.clone(),
                    });
                }
            }
        }

        if stored.projections_applied {
            if let Some(ref hub) = self.event_hub
                && !stored.updated_fleet_states.is_empty()
            {
                let now = Utc::now();
                for (updated, max_seq) in &stored.updated_fleet_states {
                    hub.publish_fleet_updated(*max_seq, FleetAgentView::from_state(updated, now));
                }
            }
        } else {
            let seq_by_id: HashMap<&str, i64> = stored
                .accepted_event_seqs
                .iter()
                .map(|(id, seq)| (id.as_str(), *seq))
                .collect();

            let to_project_ids = self.claim_projection_ids(&stored.accepted_event_ids, &valid);

            if !to_project_ids.is_empty() {
                let records_to_project: Vec<&LogRecord> = valid
                    .iter()
                    .filter(|record| to_project_ids.contains(&record.event_id))
                    .collect();

                if let Err(err) = self
                    .project_accepted_events(&records_to_project, &seq_by_id)
                    .await
                {
                    self.requeue_projection_ids(to_project_ids);
                    return Err(err);
                }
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

    /// Re-runs fleet-state, `issue_participants`, and execution-baseline projections for
    /// already-stored events (for example, to recover after a crash between
    /// [`TelemetryStore::ingest_events`] and projection).
    pub async fn reproject_events(&self, records: &[LogRecord]) -> Result<(), TelemetryStoreError> {
        if records.is_empty() {
            return Ok(());
        }
        let refs: Vec<&LogRecord> = records.iter().collect();
        let empty_seqs = HashMap::new();
        self.project_accepted_events(&refs, &empty_seqs).await?;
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

    /// Acquires a per-`(repo, agent)` lock handle to serialize read-modify-write fleet
    /// projection within this service instance.
    ///
    /// Note that this lock is process-local only; across multiple API replicas (for example,
    /// multi-host PostgreSQL deployments), [`TelemetryStore::upsert_fleet_state`]'s monotonic
    /// `last_seen_at` rule is what prevents an older snapshot from overwriting a newer one.
    /// Idle entries are removed automatically when the returned guard is dropped.
    fn acquire_agent_lock_entry(&self, repo: &str, agent: &str) -> AgentLockEntryGuard<'_> {
        let key = (repo.to_string(), agent.to_string());
        let mut locks = self
            .agent_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lock = Arc::clone(
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        );
        AgentLockEntryGuard {
            locks: &self.agent_locks,
            key,
            lock,
        }
    }

    async fn project_accepted_events(
        &self,
        accepted_records: &[&LogRecord],
        seq_by_id: &HashMap<&str, i64>,
    ) -> Result<(), TelemetryStoreError> {
        let mut fleet_batches: BTreeMap<(&str, &str), Vec<&LogRecord>> = BTreeMap::new();
        let mut baselines: Vec<ExecutionBaselineRecord> = Vec::new();
        let mut participant_map: BTreeMap<
            (String, u64, String, AgentIssueRole),
            IssueParticipantRecord,
        > = BTreeMap::new();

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

            if let Some(participant) = derive_issue_participant(record) {
                let key = (
                    participant.repo.clone(),
                    participant.issue_number,
                    participant.agent.clone(),
                    participant.role,
                );
                match participant_map.get_mut(&key) {
                    Some(existing) => {
                        if participant.first_seen_at < existing.first_seen_at {
                            existing.first_seen_at = participant.first_seen_at;
                        }
                        if participant.last_seen_at > existing.last_seen_at {
                            existing.last_seen_at = participant.last_seen_at;
                        }
                        if !participant.issue_trace_id.trim().is_empty() {
                            existing.issue_trace_id = participant.issue_trace_id;
                        }
                    }
                    None => {
                        participant_map.insert(key, participant);
                    }
                }
            }
        }

        for ((repo, agent), mut records) in fleet_batches {
            let max_seq = records
                .iter()
                .filter_map(|r| seq_by_id.get(r.event_id.as_str()).copied())
                .max();
            let lock_entry = self.acquire_agent_lock_entry(repo, agent);
            let _guard = lock_entry.lock.lock().await;
            let existing = self.store.get_fleet_state(repo, agent).await?;
            if let Some(updated) = project_fleet_events(existing.as_ref(), &mut records) {
                self.store.upsert_fleet_state(&updated).await?;
                if let Some(ref hub) = self.event_hub {
                    hub.publish_fleet_updated(
                        max_seq,
                        FleetAgentView::from_state(&updated, Utc::now()),
                    );
                }
            }
        }

        if !baselines.is_empty() {
            self.store.insert_execution_baselines(&baselines).await?;
        }

        if !participant_map.is_empty() {
            let participants: Vec<IssueParticipantRecord> = participant_map.into_values().collect();
            self.store.upsert_issue_participants(&participants).await?;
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
    ///
    /// Applies a cheap pre-parse line-length guard at `2x` the configured `max_event_bytes`
    /// so pathologically huge lines are dropped before JSON parsing while lines padded with
    /// insignificant whitespace or escaping can still be normalized and validated against the
    /// exact serialized `max_event_bytes` limit.
    pub async fn ingest_ndjson(&self, ndjson: &str) -> Result<IngestResponse, TelemetryStoreError> {
        let max_raw_line_bytes = self
            .max_event_bytes
            .saturating_mul(NDJSON_PREPARSE_LIMIT_MULTIPLIER);
        let mut parsed = Vec::new();
        let mut line_rejected: usize = 0;

        for line in ndjson.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.len() > max_raw_line_bytes {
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
                    ..Default::default()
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
            agent: Option<&'a str>,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::AgentFleetStateRecord>, TelemetryStoreError>,
        > {
            self.inner.list_fleet_agents(repo, agent)
        }

        fn latest_event_seq(
            &self,
        ) -> fabrica_core::telemetry_api::BoxFuture<'_, Result<i64, TelemetryStoreError>> {
            self.inner.latest_event_seq()
        }

        fn list_events_after_seq<'a>(
            &'a self,
            repo: Option<&'a str>,
            agent: Option<&'a str>,
            after_seq: i64,
            limit: usize,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::StoredTelemetryEvent>, TelemetryStoreError>,
        > {
            self.inner
                .list_events_after_seq(repo, agent, after_seq, limit)
        }

        fn list_agent_events<'a>(
            &'a self,
            query: &'a fabrica_core::telemetry_api::TimeRangeQuery,
            pagination: &'a fabrica_core::telemetry_api::PaginationQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::EventsPageResponse, TelemetryStoreError>,
        > {
            self.inner.list_agent_events(query, pagination)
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
            query: &'a fabrica_core::telemetry_api::IssuesQuery,
            pagination: &'a fabrica_core::telemetry_api::PaginationQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::IssuesListResponse, TelemetryStoreError>,
        > {
            self.inner.list_issue_lifecycles(query, pagination)
        }

        fn list_merged_issue_throughput_records<'a>(
            &'a self,
            repo: Option<&'a str>,
            agent: Option<&'a str>,
            workflow: Option<&'a fabrica_core::telemetry::WorkflowId>,
            from: chrono::DateTime<chrono::Utc>,
            to: chrono::DateTime<chrono::Utc>,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<
                Vec<fabrica_core::telemetry_api::MergedIssueThroughputRecord>,
                TelemetryStoreError,
            >,
        > {
            self.inner
                .list_merged_issue_throughput_records(repo, agent, workflow, from, to)
        }

        fn upsert_issue_lifecycle<'a>(
            &'a self,
            summary: &'a fabrica_core::telemetry_api::IssueLifecycleSummary,
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<(), TelemetryStoreError>> {
            self.inner.upsert_issue_lifecycle(summary)
        }

        fn delete_issue_lifecycle<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<bool, TelemetryStoreError>> {
            self.inner.delete_issue_lifecycle(repo, issue_number)
        }

        fn upsert_issue_participants<'a>(
            &'a self,
            participants: &'a [IssueParticipantRecord],
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<usize, TelemetryStoreError>>
        {
            self.inner.upsert_issue_participants(participants)
        }

        fn list_issue_participants<'a>(
            &'a self,
            query: &'a fabrica_core::telemetry_api::TimeRangeQuery,
            role: Option<AgentIssueRole>,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<IssueParticipantRecord>, TelemetryStoreError>,
        > {
            self.inner.list_issue_participants(query, role)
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
            source: Option<fabrica_core::telemetry_api::BaselineSourceFilter<'a>>,
            query: &'a fabrica_core::telemetry_api::TimeRangeQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<ExecutionBaselineRecord>, TelemetryStoreError>,
        > {
            self.inner.query_execution_baselines(source, query)
        }

        fn list_events_by_names<'a>(
            &'a self,
            event_names: &'a [&'a str],
            query: &'a fabrica_core::telemetry_api::TimeRangeQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::StoredTelemetryEvent>, TelemetryStoreError>,
        > {
            self.inner.list_events_by_names(event_names, query)
        }

        fn list_events_for_work_items<'a>(
            &'a self,
            event_names: &'a [&'a str],
            work_items: &'a [fabrica_core::telemetry_api::EventWorkItemFilter],
            to: Option<chrono::DateTime<chrono::Utc>>,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::StoredTelemetryEvent>, TelemetryStoreError>,
        > {
            self.inner
                .list_events_for_work_items(event_names, work_items, to)
        }

        fn get_issue_lifecycle<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Option<fabrica_core::telemetry_api::IssueLifecycleSummary>, TelemetryStoreError>,
        > {
            self.inner.get_issue_lifecycle(repo, issue_number)
        }

        fn get_issue_lifecycles_batch<'a>(
            &'a self,
            keys: &'a [fabrica_core::telemetry_api::IssueLifecycleKey],
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::IssueLifecycleMap, TelemetryStoreError>,
        > {
            self.inner.get_issue_lifecycles_batch(keys)
        }

        fn list_known_repos(
            &self,
        ) -> fabrica_core::telemetry_api::BoxFuture<'_, Result<Vec<String>, TelemetryStoreError>>
        {
            self.inner.list_known_repos()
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
                    ..Default::default()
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
            .list_events_after_seq(Some("octo/demo"), None, 0, 100)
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

    #[tokio::test]
    async fn reproject_events_is_idempotent_for_execution_baselines() {
        use crate::baselines::{
            BaselineProjectorService, CiBaselineFilter, CommandBaselineFilter,
            DEFAULT_MAX_RECENT_SAMPLES, project_execution_baseline,
        };
        use crate::test_support::{sample_ci_check_event, sample_command_event};
        use fabrica_core::telemetry::HostProfile;
        use fabrica_core::telemetry_api::TimeRangeQuery;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = TelemetryIngestionService::new(store.clone());
        let baselines = BaselineProjectorService::new(store.clone());

        let host = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        };
        let cmd = sample_command_event(
            "cmd-reproj-1",
            "octo/demo",
            "cmd:reproj",
            "warm",
            &host,
            "pr",
            2_500,
            0,
            dt("2026-12-11T12:00:00Z"),
        );
        let ci = sample_ci_check_event(
            "ci-reproj-1",
            "octo/demo",
            "rust-test",
            "ubuntu-latest",
            "pr",
            "success",
            15_000,
            dt("2026-12-11T12:01:00Z"),
        );

        let res = service
            .ingest_events(IngestEventsRequest {
                events: vec![cmd.clone(), ci.clone()],
            })
            .await
            .unwrap();
        assert_eq!(res.accepted, 2);

        // Replay all stored events from seq 0 (crash-recovery path).
        let stored = store
            .list_events_after_seq(Some("octo/demo"), None, 0, 100)
            .await
            .unwrap();
        let records: Vec<LogRecord> = stored.into_iter().map(|e| e.record).collect();
        service.reproject_events(&records).await.unwrap();

        // Direct duplicate insert also reports 0 newly inserted rows.
        let projected_cmd = project_execution_baseline(&cmd).unwrap();
        assert_eq!(projected_cmd.event_id, "cmd-reproj-1");
        let inserted = store
            .insert_execution_baselines(&[projected_cmd])
            .await
            .unwrap();
        assert_eq!(inserted, 0);

        let range = TimeRangeQuery {
            repo: Some("octo/demo".to_string()),
            ..Default::default()
        };
        let cmd_resp = baselines
            .query_command_baselines(
                &range,
                &CommandBaselineFilter {
                    command_fingerprint: Some("cmd:reproj".to_string()),
                    ..Default::default()
                },
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(cmd_resp.groups.len(), 1);
        assert_eq!(cmd_resp.groups[0].distribution.count, 1);

        let ci_resp = baselines
            .query_ci_baselines(
                &range,
                &CiBaselineFilter::default(),
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(ci_resp.groups.len(), 1);
        assert_eq!(ci_resp.groups[0].distribution.count, 1);
    }

    #[tokio::test]
    async fn with_max_event_bytes_clamps_above_64kib_and_allows_tightening() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let clamped = TelemetryIngestionService::new(store.clone())
            .with_max_event_bytes(MAX_EVENT_PAYLOAD_BYTES * 2);

        let mut oversized = sample_log_record(
            "evt-over-64k",
            events::WORK_CLAIMED,
            dt("2026-12-11T12:00:00Z"),
        );
        oversized.fields.insert(
            "blob".to_string(),
            json!("x".repeat(MAX_EVENT_PAYLOAD_BYTES)),
        );

        let res = clamped
            .ingest_events(IngestEventsRequest {
                events: vec![oversized],
            })
            .await
            .unwrap();
        assert_eq!(res.accepted, 0);
        assert_eq!(res.rejected, 1);

        let tightened = TelemetryIngestionService::new(store).with_max_event_bytes(128);
        let normal = sample_log_record(
            "evt-over-128",
            events::WORK_CLAIMED,
            dt("2026-12-11T12:00:00Z"),
        );
        let res_tight = tightened
            .ingest_events(IngestEventsRequest {
                events: vec![normal],
            })
            .await
            .unwrap();
        assert_eq!(res_tight.accepted, 0);
        assert_eq!(res_tight.rejected, 1);
    }

    #[test]
    fn bounded_pending_ids_enforces_capacity_and_evicts_oldest() {
        let mut pending = BoundedPendingIds::new(2);
        pending.insert("e1".to_string());
        pending.insert("e2".to_string());
        assert_eq!(pending.len(), 2);

        // Inserting a third evicts the oldest ("e1").
        pending.insert("e3".to_string());
        assert_eq!(pending.len(), 2);
        assert!(!pending.contains("e1"));
        assert!(pending.contains("e2"));
        assert!(pending.contains("e3"));

        // Removing and reinserting an ID does not let stale queue entries evict the new copy.
        assert!(pending.remove("e2"));
        pending.insert("e2".to_string());
        pending.insert("e4".to_string());
        assert_eq!(pending.len(), 2);
        assert!(!pending.contains("e3"));
        assert!(pending.contains("e2"));
        assert!(pending.contains("e4"));
    }

    #[tokio::test]
    async fn agent_locks_prunes_idle_entries_after_projection_and_on_error() {
        use crate::test_support::sample_heartbeat_event;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;

        let store = Arc::new(FaultyProjectionStore::failing_once());
        let service = TelemetryIngestionService::new(store);

        let hb1 = sample_heartbeat_event(
            "hb-prune-1",
            "octo/demo",
            "agent-ephemeral",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(dt("2026-12-11T12:00:00Z")),
            30,
            dt("2026-12-11T12:00:10Z"),
        );

        // First call fails during upsert_fleet_state; guard must still prune the idle entry.
        assert!(
            service
                .ingest_events(IngestEventsRequest {
                    events: vec![hb1.clone()],
                })
                .await
                .is_err()
        );
        assert!(service.agent_locks.lock().unwrap().is_empty());

        // Second call succeeds; entry is pruned once projection finishes.
        service
            .ingest_events(IngestEventsRequest { events: vec![hb1] })
            .await
            .unwrap();
        assert!(service.agent_locks.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ingest_ndjson_allows_whitespace_padded_line_within_serialized_limit_and_rejects_oversized()
     {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let rec = sample_log_record("nd-pad", events::WORK_CLAIMED, dt("2026-12-11T12:00:00Z"));
        let compact = serde_json::to_string(&rec).unwrap();
        let limit = compact.len() + 16;

        // Add insignificant whitespace inside the JSON object so raw length exceeds `limit`
        // (but stays under 2x `limit`) while the re-serialized LogRecord fits within `limit`.
        let padded = compact.replacen('{', &format!("{{{}", " ".repeat(64)), 1);
        assert!(padded.len() > limit);
        assert!(padded.len() <= limit * NDJSON_PREPARSE_LIMIT_MULTIPLIER);

        // A valid LogRecord whose normalized serialized form exceeds `limit` (but is < 2x `limit`).
        let mut over_serialized =
            sample_log_record("nd-over", events::WORK_CLAIMED, dt("2026-12-11T12:00:01Z"));
        over_serialized
            .fields
            .insert("blob".to_string(), json!("x".repeat(64)));
        let over_serialized_line = serde_json::to_string(&over_serialized).unwrap();
        assert!(over_serialized_line.len() > limit);
        assert!(over_serialized_line.len() <= limit * NDJSON_PREPARSE_LIMIT_MULTIPLIER);

        // A line exceeding the 2x pre-parse guard.
        let huge_line = format!(
            "{{\"pad\":\"{}\"}}",
            "a".repeat(limit * NDJSON_PREPARSE_LIMIT_MULTIPLIER)
        );

        let service = TelemetryIngestionService::new(store.clone()).with_max_event_bytes(limit);
        let ndjson = format!("{padded}\n{over_serialized_line}\n{huge_line}\n");
        let res = service.ingest_ndjson(&ndjson).await.unwrap();
        assert_eq!(
            res,
            IngestResponse {
                accepted: 1,
                duplicates: 0,
                rejected: 2,
            }
        );
        assert_eq!(store.stored_events().len(), 1);
        assert_eq!(store.stored_events()[0].record.event_id, "nd-pad");
    }

    #[tokio::test]
    async fn projects_issue_participants_for_author_reviewer_and_idempotent_reprojection() {
        use crate::test_support::sample_heartbeat_event;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::{RunnerState, compute_issue_trace_id};
        use fabrica_core::telemetry_api::TimeRangeQuery;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = TelemetryIngestionService::new(store.clone());

        let mut author_claim = sample_log_record(
            "p-author-1",
            events::WORK_CLAIMED,
            dt("2026-12-11T10:00:00Z"),
        );
        author_claim.agent = "agent-author[bot]".to_string();
        author_claim.stage = Some(Stage::Implementation.into());
        author_claim.issue_number = Some(44);
        author_claim.issue_trace_id = None;

        let mut author_pr =
            sample_log_record("p-author-2", events::PR_OPENED, dt("2026-12-11T10:30:00Z"));
        author_pr.agent = "agent-author[bot]".to_string();
        author_pr.stage = Some(Stage::Implementation.into());
        author_pr.issue_number = Some(44);

        let mut reviewer_claim =
            sample_log_record("p-rev-1", events::WORK_CLAIMED, dt("2026-12-11T11:00:00Z"));
        reviewer_claim.agent = "agent-reviewer[bot]".to_string();
        reviewer_claim.stage = None;
        reviewer_claim.issue_number = Some(44);
        reviewer_claim
            .fields
            .insert("target_type".to_string(), json!("pr"));

        let mut reviewer_submit = sample_log_record(
            "p-rev-2",
            events::REVIEW_SUBMITTED,
            dt("2026-12-11T11:15:00Z"),
        );
        reviewer_submit.agent = "agent-reviewer[bot]".to_string();
        reviewer_submit.stage = Some(Stage::Review.into());
        reviewer_submit.issue_number = Some(44);

        // Non-work events must not produce participant rows.
        let mut hb = sample_heartbeat_event(
            "p-hb-1",
            "octo/demo",
            "agent-author[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            None,
            30,
            dt("2026-12-11T10:05:00Z"),
        );
        hb.issue_number = Some(44);

        let mut lock_ev = sample_log_record(
            "p-lock-1",
            events::LOCK_ACQUIRED,
            dt("2026-12-11T10:01:00Z"),
        );
        lock_ev.agent = "agent-other[bot]".to_string();
        lock_ev.issue_number = Some(44);

        let batch = vec![
            author_pr.clone(),
            author_claim.clone(),
            reviewer_submit.clone(),
            reviewer_claim.clone(),
            hb,
            lock_ev,
        ];

        let res = service
            .ingest_events(IngestEventsRequest {
                events: batch.clone(),
            })
            .await
            .unwrap();
        assert_eq!(res.accepted, 6);

        let all = store
            .list_issue_participants(&TimeRangeQuery::default(), None)
            .await
            .unwrap();
        assert_eq!(all.len(), 2);

        let authors = store
            .list_issue_participants(&TimeRangeQuery::default(), Some(AgentIssueRole::Author))
            .await
            .unwrap();
        assert_eq!(authors.len(), 1);
        assert_eq!(authors[0].agent, "agent-author[bot]");
        assert_eq!(authors[0].issue_number, 44);
        assert_eq!(
            authors[0].issue_trace_id,
            compute_issue_trace_id("octo/demo", 44)
        );
        assert_eq!(authors[0].first_seen_at, dt("2026-12-11T10:00:00Z"));
        assert_eq!(authors[0].last_seen_at, dt("2026-12-11T10:30:00Z"));

        let reviewers = store
            .list_issue_participants(&TimeRangeQuery::default(), Some(AgentIssueRole::Reviewer))
            .await
            .unwrap();
        assert_eq!(reviewers.len(), 1);
        assert_eq!(reviewers[0].agent, "agent-reviewer[bot]");
        assert_eq!(reviewers[0].first_seen_at, dt("2026-12-11T11:00:00Z"));
        assert_eq!(reviewers[0].last_seen_at, dt("2026-12-11T11:15:00Z"));

        // Duplicate ingestion and explicit reprojection must remain idempotent.
        let dup_res = service
            .ingest_events(IngestEventsRequest {
                events: batch.clone(),
            })
            .await
            .unwrap();
        assert_eq!(dup_res.accepted, 0);
        assert_eq!(dup_res.duplicates, 6);

        service.reproject_events(&batch).await.unwrap();

        let after_reproject = store
            .list_issue_participants(&TimeRangeQuery::default(), None)
            .await
            .unwrap();
        assert_eq!(after_reproject, all);
    }

    #[tokio::test]
    async fn exercises_updated_telemetry_store_agent_and_issue_query_methods() {
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::compute_issue_trace_id;
        use fabrica_core::telemetry_api::{
            AgentRoleFilter, IssueLifecycleStatus, IssueLifecycleSummary, IssuesQuery,
            PaginationQuery, TimeRangeQuery,
        };

        let store = Arc::new(InMemoryTelemetryStore::new());
        let service = TelemetryIngestionService::new(store.clone());

        let mut alpha_claim =
            sample_log_record("q-1", events::WORK_CLAIMED, dt("2026-12-11T09:00:00Z"));
        alpha_claim.repo = "octo/repo-a".to_string();
        alpha_claim.agent = "agent-a[bot]".to_string();
        alpha_claim.issue_number = Some(10);
        alpha_claim.stage = Some(Stage::Implementation.into());

        let mut alpha_pr = sample_log_record("q-2", events::PR_OPENED, dt("2026-12-11T09:30:00Z"));
        alpha_pr.repo = "octo/repo-a".to_string();
        alpha_pr.agent = "agent-a[bot]".to_string();
        alpha_pr.issue_number = Some(10);
        alpha_pr.stage = Some(Stage::Implementation.into());

        let mut beta_review =
            sample_log_record("q-3", events::REVIEW_SUBMITTED, dt("2026-12-11T10:00:00Z"));
        beta_review.repo = "octo/repo-a".to_string();
        beta_review.agent = "agent-b[bot]".to_string();
        beta_review.issue_number = Some(10);
        beta_review.stage = Some(Stage::Review.into());

        let mut beta_claim =
            sample_log_record("q-4", events::WORK_CLAIMED, dt("2026-12-11T11:00:00Z"));
        beta_claim.repo = "octo/repo-b".to_string();
        beta_claim.agent = "agent-b[bot]".to_string();
        beta_claim.issue_number = Some(20);
        beta_claim.stage = Some(Stage::Implementation.into());

        service
            .ingest_events(IngestEventsRequest {
                events: vec![alpha_claim, alpha_pr, beta_review, beta_claim],
            })
            .await
            .unwrap();

        // list_events_after_seq filters by repo and agent.
        let b_events = store
            .list_events_after_seq(None, Some("agent-b[bot]"), 0, 10)
            .await
            .unwrap();
        assert_eq!(b_events.len(), 2);
        assert_eq!(b_events[0].record.event_id, "q-3");
        assert_eq!(b_events[1].record.event_id, "q-4");

        let repo_a_agent_b = store
            .list_events_after_seq(Some("octo/repo-a"), Some("agent-b[bot]"), 0, 10)
            .await
            .unwrap();
        assert_eq!(repo_a_agent_b.len(), 1);
        assert_eq!(repo_a_agent_b[0].record.event_id, "q-3");

        // list_agent_events supports time-range filtering and cursor pagination.
        let page1 = store
            .list_agent_events(
                &TimeRangeQuery {
                    agent: Some("agent-a[bot]".to_string()),
                    ..Default::default()
                },
                &PaginationQuery {
                    limit: Some(1),
                    cursor: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(page1.events.len(), 1);
        assert_eq!(page1.events[0].record.event_id, "q-1");
        assert!(page1.next_cursor.is_some());

        let page2 = store
            .list_agent_events(
                &TimeRangeQuery {
                    agent: Some("agent-a[bot]".to_string()),
                    ..Default::default()
                },
                &PaginationQuery {
                    limit: Some(1),
                    cursor: page1.next_cursor,
                },
            )
            .await
            .unwrap();
        assert_eq!(page2.events.len(), 1);
        assert_eq!(page2.events[0].record.event_id, "q-2");
        assert!(page2.next_cursor.is_none());

        // list_issue_lifecycles(&IssuesQuery) filters by agent + role + status.
        store
            .upsert_issue_lifecycle(&IssueLifecycleSummary {
                repo: "octo/repo-a".to_string(),
                issue_number: 10,
                issue_trace_id: compute_issue_trace_id("octo/repo-a", 10),
                status: IssueLifecycleStatus::InProgress,
                owner_agent: Some("agent-a[bot]".to_string()),
                pr_number: Some(101),
                issue_created_at: Some(dt("2026-12-11T08:00:00Z")),
                triage_completed_at: None,
                first_claimed_at: Some(dt("2026-12-11T09:00:00Z")),
                pr_opened_at: Some(dt("2026-12-11T09:30:00Z")),
                handoff_at: None,
                merged_at: None,
                closed_at: None,
                merged_by: None,
                lead_time_ms: None,
                cycle_time_ms: None,
                pre_claim_triage_wait_ms: 0,
                pre_claim_backlog_wait_ms: 0,
                active_agent_execution_ms: 0,
                remote_ci_wait_ms: 0,
                peer_review_queue_wait_ms: 0,
                human_wait_ms: 0,
                unattributed_gap_ms: 0,
                rework_ms: 0,
                rework_active_agent_execution_ms: 0,
                rework_remote_ci_wait_ms: 0,
                rework_peer_review_queue_wait_ms: 0,
                rework_rounds: 0,
                review_rounds: 1,
                escalation_count: 0,
                total_ai_credits: 0.0,
                total_input_tokens: 0,
                total_output_tokens: 0,
                updated_at: dt("2026-12-11T10:00:00Z"),
            })
            .await
            .unwrap();
        store
            .upsert_issue_lifecycle(&IssueLifecycleSummary {
                repo: "octo/repo-b".to_string(),
                issue_number: 20,
                issue_trace_id: compute_issue_trace_id("octo/repo-b", 20),
                status: IssueLifecycleStatus::Merged,
                owner_agent: Some("agent-b[bot]".to_string()),
                pr_number: Some(201),
                issue_created_at: Some(dt("2026-12-11T10:30:00Z")),
                triage_completed_at: None,
                first_claimed_at: Some(dt("2026-12-11T11:00:00Z")),
                pr_opened_at: None,
                handoff_at: None,
                merged_at: Some(dt("2026-12-11T12:00:00Z")),
                closed_at: Some(dt("2026-12-11T12:00:00Z")),
                merged_by: Some("agent-b[bot]".to_string()),
                lead_time_ms: None,
                cycle_time_ms: None,
                pre_claim_triage_wait_ms: 0,
                pre_claim_backlog_wait_ms: 0,
                active_agent_execution_ms: 0,
                remote_ci_wait_ms: 0,
                peer_review_queue_wait_ms: 0,
                human_wait_ms: 0,
                unattributed_gap_ms: 0,
                rework_ms: 0,
                rework_active_agent_execution_ms: 0,
                rework_remote_ci_wait_ms: 0,
                rework_peer_review_queue_wait_ms: 0,
                rework_rounds: 0,
                review_rounds: 0,
                escalation_count: 0,
                total_ai_credits: 0.0,
                total_input_tokens: 0,
                total_output_tokens: 0,
                updated_at: dt("2026-12-11T12:00:00Z"),
            })
            .await
            .unwrap();

        let b_any = store
            .list_issue_lifecycles(
                &IssuesQuery {
                    range: TimeRangeQuery {
                        agent: Some("agent-b[bot]".to_string()),
                        ..Default::default()
                    },
                    statuses: Vec::new(),
                    role: Some(AgentRoleFilter::Any),
                },
                &PaginationQuery::default(),
            )
            .await
            .unwrap();
        assert_eq!(b_any.issues.len(), 2);

        let b_reviewer = store
            .list_issue_lifecycles(
                &IssuesQuery {
                    range: TimeRangeQuery {
                        agent: Some("agent-b[bot]".to_string()),
                        ..Default::default()
                    },
                    statuses: Vec::new(),
                    role: Some(AgentRoleFilter::Reviewer),
                },
                &PaginationQuery::default(),
            )
            .await
            .unwrap();
        assert_eq!(b_reviewer.issues.len(), 1);
        assert_eq!(b_reviewer.issues[0].issue_number, 10);

        let b_author_merged = store
            .list_issue_lifecycles(
                &IssuesQuery {
                    range: TimeRangeQuery {
                        agent: Some("agent-b[bot]".to_string()),
                        ..Default::default()
                    },
                    statuses: vec![IssueLifecycleStatus::Merged],
                    role: Some(AgentRoleFilter::Author),
                },
                &PaginationQuery::default(),
            )
            .await
            .unwrap();
        assert_eq!(b_author_merged.issues.len(), 1);
        assert_eq!(b_author_merged.issues[0].issue_number, 20);
    }

    #[derive(Default)]
    struct AtomicFleetBatchGroup<'b> {
        records: Vec<&'b LogRecord>,
        max_seq: Option<i64>,
    }

    struct AtomicProjectionCountingStore {
        inner: InMemoryTelemetryStore,
        tx_lock: AsyncMutex<()>,
        get_fleet_state_calls: std::sync::atomic::AtomicUsize,
        upsert_fleet_state_calls: std::sync::atomic::AtomicUsize,
        insert_execution_baselines_calls: std::sync::atomic::AtomicUsize,
        upsert_issue_participants_calls: std::sync::atomic::AtomicUsize,
    }

    impl AtomicProjectionCountingStore {
        fn new() -> Self {
            Self {
                inner: InMemoryTelemetryStore::new(),
                tx_lock: AsyncMutex::new(()),
                get_fleet_state_calls: std::sync::atomic::AtomicUsize::new(0),
                upsert_fleet_state_calls: std::sync::atomic::AtomicUsize::new(0),
                insert_execution_baselines_calls: std::sync::atomic::AtomicUsize::new(0),
                upsert_issue_participants_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn counts(&self) -> (usize, usize, usize, usize) {
            use std::sync::atomic::Ordering::SeqCst;
            (
                self.get_fleet_state_calls.load(SeqCst),
                self.upsert_fleet_state_calls.load(SeqCst),
                self.insert_execution_baselines_calls.load(SeqCst),
                self.upsert_issue_participants_calls.load(SeqCst),
            )
        }
    }

    impl TelemetryStore for AtomicProjectionCountingStore {
        fn backend_name(&self) -> &'static str {
            "atomic-in-memory"
        }

        fn schema_version(
            &self,
        ) -> fabrica_core::telemetry_api::BoxFuture<'_, Result<u32, TelemetryStoreError>> {
            self.inner.schema_version()
        }

        fn ingest_events<'a>(
            &'a self,
            records: &'a [LogRecord],
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::IngestEventsOutcome, TelemetryStoreError>,
        > {
            Box::pin(async move {
                let _tx = self.tx_lock.lock().await;
                let mut outcome = self.inner.ingest_events(records).await?;
                let seq_by_id: HashMap<&str, i64> = outcome
                    .accepted_event_seqs
                    .iter()
                    .map(|(id, seq)| (id.as_str(), *seq))
                    .collect();

                let mut fleet_batches: BTreeMap<(&str, &str), AtomicFleetBatchGroup<'_>> =
                    BTreeMap::new();
                let mut baselines = Vec::new();
                let mut participants = Vec::new();

                for record in records {
                    let Some(&seq) = seq_by_id.get(record.event_id.as_str()) else {
                        continue;
                    };
                    if matches!(
                        record.event.as_str(),
                        events::RUNNER_HEARTBEAT | events::RUNNER_STOPPED
                    ) && !record.repo.trim().is_empty()
                        && !record.agent.trim().is_empty()
                    {
                        let entry = fleet_batches
                            .entry((record.repo.as_str(), record.agent.as_str()))
                            .or_default();
                        entry.records.push(record);
                        entry.max_seq = Some(entry.max_seq.map_or(seq, |prev| prev.max(seq)));
                    }
                    if let Some(baseline) = project_execution_baseline(record) {
                        baselines.push(baseline);
                    }
                    if let Some(participant) = derive_issue_participant(record) {
                        participants.push(participant);
                    }
                }

                let mut updated_fleet_states = Vec::new();
                for ((repo, agent), mut group) in fleet_batches {
                    let existing = self.inner.get_fleet_state(repo, agent).await?;
                    if let Some(updated) =
                        project_fleet_events(existing.as_ref(), &mut group.records)
                    {
                        self.inner.upsert_fleet_state(&updated).await?;
                        updated_fleet_states.push((updated, group.max_seq));
                    }
                }
                if !baselines.is_empty() {
                    self.inner.insert_execution_baselines(&baselines).await?;
                }
                if !participants.is_empty() {
                    self.inner.upsert_issue_participants(&participants).await?;
                }

                outcome.projections_applied = true;
                outcome.updated_fleet_states = updated_fleet_states;
                Ok(outcome)
            })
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
            self.get_fleet_state_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.get_fleet_state(repo, agent)
        }

        fn upsert_fleet_state<'a>(
            &'a self,
            state: &'a fabrica_core::telemetry_api::AgentFleetStateRecord,
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<(), TelemetryStoreError>> {
            self.upsert_fleet_state_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.upsert_fleet_state(state)
        }

        fn list_fleet_agents<'a>(
            &'a self,
            repo: Option<&'a str>,
            agent: Option<&'a str>,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::AgentFleetStateRecord>, TelemetryStoreError>,
        > {
            self.inner.list_fleet_agents(repo, agent)
        }

        fn latest_event_seq(
            &self,
        ) -> fabrica_core::telemetry_api::BoxFuture<'_, Result<i64, TelemetryStoreError>> {
            self.inner.latest_event_seq()
        }

        fn list_events_after_seq<'a>(
            &'a self,
            repo: Option<&'a str>,
            agent: Option<&'a str>,
            after_seq: i64,
            limit: usize,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::StoredTelemetryEvent>, TelemetryStoreError>,
        > {
            self.inner
                .list_events_after_seq(repo, agent, after_seq, limit)
        }

        fn list_agent_events<'a>(
            &'a self,
            query: &'a fabrica_core::telemetry_api::TimeRangeQuery,
            pagination: &'a fabrica_core::telemetry_api::PaginationQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::EventsPageResponse, TelemetryStoreError>,
        > {
            self.inner.list_agent_events(query, pagination)
        }

        fn list_events_by_names<'a>(
            &'a self,
            event_names: &'a [&'a str],
            query: &'a fabrica_core::telemetry_api::TimeRangeQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::StoredTelemetryEvent>, TelemetryStoreError>,
        > {
            self.inner.list_events_by_names(event_names, query)
        }

        fn list_events_for_work_items<'a>(
            &'a self,
            event_names: &'a [&'a str],
            work_items: &'a [fabrica_core::telemetry_api::EventWorkItemFilter],
            to: Option<chrono::DateTime<chrono::Utc>>,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<fabrica_core::telemetry_api::StoredTelemetryEvent>, TelemetryStoreError>,
        > {
            self.inner
                .list_events_for_work_items(event_names, work_items, to)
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

        fn get_issue_lifecycle<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Option<fabrica_core::telemetry_api::IssueLifecycleSummary>, TelemetryStoreError>,
        > {
            self.inner.get_issue_lifecycle(repo, issue_number)
        }

        fn get_issue_lifecycles_batch<'a>(
            &'a self,
            keys: &'a [fabrica_core::telemetry_api::IssueLifecycleKey],
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::IssueLifecycleMap, TelemetryStoreError>,
        > {
            self.inner.get_issue_lifecycles_batch(keys)
        }

        fn list_issue_lifecycles<'a>(
            &'a self,
            query: &'a fabrica_core::telemetry_api::IssuesQuery,
            pagination: &'a fabrica_core::telemetry_api::PaginationQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<fabrica_core::telemetry_api::IssuesListResponse, TelemetryStoreError>,
        > {
            self.inner.list_issue_lifecycles(query, pagination)
        }

        fn list_merged_issue_throughput_records<'a>(
            &'a self,
            repo: Option<&'a str>,
            agent: Option<&'a str>,
            workflow: Option<&'a fabrica_core::telemetry::WorkflowId>,
            from: chrono::DateTime<chrono::Utc>,
            to: chrono::DateTime<chrono::Utc>,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<
                Vec<fabrica_core::telemetry_api::MergedIssueThroughputRecord>,
                TelemetryStoreError,
            >,
        > {
            self.inner
                .list_merged_issue_throughput_records(repo, agent, workflow, from, to)
        }

        fn list_known_repos(
            &self,
        ) -> fabrica_core::telemetry_api::BoxFuture<'_, Result<Vec<String>, TelemetryStoreError>>
        {
            self.inner.list_known_repos()
        }

        fn upsert_issue_lifecycle<'a>(
            &'a self,
            summary: &'a fabrica_core::telemetry_api::IssueLifecycleSummary,
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<(), TelemetryStoreError>> {
            self.inner.upsert_issue_lifecycle(summary)
        }

        fn delete_issue_lifecycle<'a>(
            &'a self,
            repo: &'a str,
            issue_number: u64,
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<bool, TelemetryStoreError>> {
            self.inner.delete_issue_lifecycle(repo, issue_number)
        }

        fn upsert_issue_participants<'a>(
            &'a self,
            participants: &'a [IssueParticipantRecord],
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<usize, TelemetryStoreError>>
        {
            self.upsert_issue_participants_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.upsert_issue_participants(participants)
        }

        fn list_issue_participants<'a>(
            &'a self,
            query: &'a fabrica_core::telemetry_api::TimeRangeQuery,
            role: Option<AgentIssueRole>,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<IssueParticipantRecord>, TelemetryStoreError>,
        > {
            self.inner.list_issue_participants(query, role)
        }

        fn insert_execution_baselines<'a>(
            &'a self,
            baselines: &'a [ExecutionBaselineRecord],
        ) -> fabrica_core::telemetry_api::BoxFuture<'a, Result<usize, TelemetryStoreError>>
        {
            self.insert_execution_baselines_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.insert_execution_baselines(baselines)
        }

        fn query_execution_baselines<'a>(
            &'a self,
            source: Option<fabrica_core::telemetry_api::BaselineSourceFilter<'a>>,
            query: &'a fabrica_core::telemetry_api::TimeRangeQuery,
        ) -> fabrica_core::telemetry_api::BoxFuture<
            'a,
            Result<Vec<ExecutionBaselineRecord>, TelemetryStoreError>,
        > {
            self.inner.query_execution_baselines(source, query)
        }
    }

    #[tokio::test]
    async fn skips_post_ingest_reprojection_and_publishes_sse_fleet_updated_for_atomic_store() {
        use crate::stream::StreamNotification;
        use crate::test_support::{sample_command_event, sample_heartbeat_event};
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::{HostProfile, RunnerState};

        let store = Arc::new(AtomicProjectionCountingStore::new());
        let hub = TelemetryEventHub::new();
        let mut rx = hub.subscribe();
        let service = TelemetryIngestionService::new(store.clone()).with_event_hub(hub);

        let hb1 = sample_heartbeat_event(
            "atomic-hb-1",
            "octo/demo",
            "agent-atomic[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(dt("2026-12-11T12:00:00Z")),
            30,
            dt("2026-12-11T12:00:10Z"),
        );
        let hb2 = sample_heartbeat_event(
            "atomic-hb-2",
            "octo/demo",
            "agent-atomic[bot]",
            "run-1",
            RunnerState::Idle,
            None,
            None,
            30,
            dt("2026-12-11T12:00:40Z"),
        );
        let host = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        };
        let cmd = sample_command_event(
            "atomic-cmd-1",
            "octo/demo",
            "cmd:atomic",
            "warm",
            &host,
            "pr",
            1_100,
            0,
            dt("2026-12-11T12:00:20Z"),
        );
        let mut claim = sample_log_record(
            "atomic-claim-1",
            events::WORK_CLAIMED,
            dt("2026-12-11T12:00:05Z"),
        );
        claim.agent = "agent-atomic[bot]".to_string();
        claim.issue_number = Some(346);
        claim.stage = Some(Stage::Implementation.into());

        let batch = vec![hb1, cmd, claim, hb2];
        let resp = service
            .ingest_events(IngestEventsRequest {
                events: batch.clone(),
            })
            .await
            .unwrap();
        assert_eq!(resp.accepted, 4);

        // Zero post-ingest projection DB calls when store reports projections_applied == true.
        assert_eq!(store.counts(), (0, 0, 0, 0));

        // 4 telemetry.event notifications + 1 fleet.updated carrying max_seq = 4 (hb2).
        let mut fleet_updates = Vec::new();
        let mut telemetry_count = 0usize;
        while let Ok(notif) = rx.try_recv() {
            match notif {
                StreamNotification::TelemetryEvent(_) => telemetry_count += 1,
                StreamNotification::FleetUpdated { seq, view } => {
                    fleet_updates.push((seq, view));
                }
                StreamNotification::LifecycleUpdated { .. } => {}
            }
        }
        assert_eq!(telemetry_count, 4);
        assert_eq!(fleet_updates.len(), 1);
        assert_eq!(fleet_updates[0].0, Some(4));
        assert_eq!(fleet_updates[0].1.agent, "agent-atomic[bot]");
        assert_eq!(fleet_updates[0].1.stage, None);
        assert_eq!(fleet_updates[0].1.active_issue_count, 0);
        assert_eq!(fleet_updates[0].1.last_seen_at, dt("2026-12-11T12:00:40Z"));

        // Stale out-of-order heartbeat that does not advance fleet state emits no fleet.updated.
        let stale_hb = sample_heartbeat_event(
            "atomic-hb-stale",
            "octo/demo",
            "agent-atomic[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(dt("2026-12-11T12:00:00Z")),
            30,
            dt("2026-12-11T12:00:05Z"),
        );
        service
            .ingest_events(IngestEventsRequest {
                events: vec![stale_hb],
            })
            .await
            .unwrap();
        assert_eq!(store.counts(), (0, 0, 0, 0));

        let mut stale_fleet_updates = 0usize;
        while let Ok(notif) = rx.try_recv() {
            if matches!(notif, StreamNotification::FleetUpdated { .. }) {
                stale_fleet_updates += 1;
            }
        }
        assert_eq!(stale_fleet_updates, 0);

        // Explicit crash-recovery reproject_events still runs all three projection paths.
        service.reproject_events(&batch).await.unwrap();
        let (get_calls, upsert_calls, baseline_calls, participant_calls) = store.counts();
        assert_eq!(get_calls, 1);
        assert_eq!(upsert_calls, 1);
        assert_eq!(baseline_calls, 1);
        assert_eq!(participant_calls, 1);
    }

    #[tokio::test]
    async fn atomic_store_interleaved_same_timestamp_heartbeat_and_stop_never_resurrects() {
        use crate::test_support::sample_heartbeat_event;
        use fabrica_core::config::LogLevel;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::{
            CorrelationContext, RunnerState, RunnerStopReason, RunnerStoppedFields,
            fields_from_serialize,
        };

        let store = Arc::new(AtomicProjectionCountingStore::new());
        // Separate service instances do not share process-local agent_locks (simulating
        // multi-replica PostgreSQL deployments or concurrent requests).
        let svc_a = TelemetryIngestionService::new(store.clone());
        let svc_b = TelemetryIngestionService::new(store.clone());

        let ts = dt("2026-12-11T12:30:00Z");
        let hb_run1 = sample_heartbeat_event(
            "race-hb-run1",
            "octo/demo",
            "agent-race[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(ts),
            30,
            ts,
        );
        let mut stop_run1 = LogRecord::new(
            LogLevel::Info,
            events::RUNNER_STOPPED,
            &CorrelationContext {
                agent: "agent-race[bot]".to_string(),
                repo: "octo/demo".to_string(),
                run_id: "run-1".to_string(),
                ..Default::default()
            },
            ts,
            fields_from_serialize(&RunnerStoppedFields {
                reason: RunnerStopReason::Signal,
                exit_code: 0,
                uptime_ms: 60_000,
            }),
        );
        stop_run1.event_id = "race-stop-run1".to_string();

        let (r1, r2) = tokio::join!(
            svc_a.ingest_events(IngestEventsRequest {
                events: vec![hb_run1],
            }),
            svc_b.ingest_events(IngestEventsRequest {
                events: vec![stop_run1],
            }),
        );
        r1.unwrap();
        r2.unwrap();

        assert_eq!(store.counts(), (0, 0, 0, 0));
        let persisted = store
            .inner
            .get_fleet_state("octo/demo", "agent-race[bot]")
            .await
            .unwrap()
            .expect("fleet state present");
        assert_eq!(persisted.stopped_at, Some(ts));
        assert_eq!(persisted.active_issue_count, 0);

        // Same-timestamp higher run_id tie-break across two replicas.
        let hb_lower = sample_heartbeat_event(
            "race-tie-run1",
            "octo/demo",
            "agent-tie[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(ts),
            30,
            ts,
        );
        let hb_higher = sample_heartbeat_event(
            "race-tie-run2",
            "octo/demo",
            "agent-tie[bot]",
            "run-2",
            RunnerState::Idle,
            None,
            None,
            30,
            ts,
        );
        let (t1, t2) = tokio::join!(
            svc_a.ingest_events(IngestEventsRequest {
                events: vec![hb_lower],
            }),
            svc_b.ingest_events(IngestEventsRequest {
                events: vec![hb_higher],
            }),
        );
        t1.unwrap();
        t2.unwrap();

        assert_eq!(store.counts(), (0, 0, 0, 0));
        let tie_state = store
            .inner
            .get_fleet_state("octo/demo", "agent-tie[bot]")
            .await
            .unwrap()
            .expect("tie fleet state present");
        assert_eq!(tie_state.run_id, "run-2");
        assert_eq!(tie_state.reported_state, RunnerState::Idle);
    }

    #[tokio::test]
    async fn non_transactional_store_publishes_sse_fleet_updated_with_max_seq() {
        use crate::stream::StreamNotification;
        use crate::test_support::sample_heartbeat_event;
        use fabrica_core::stage::Stage;
        use fabrica_core::telemetry::RunnerState;

        let store = Arc::new(InMemoryTelemetryStore::new());
        let hub = TelemetryEventHub::new();
        let mut rx = hub.subscribe();
        let service = TelemetryIngestionService::new(store).with_event_hub(hub);

        let hb1 = sample_heartbeat_event(
            "mem-hb-1",
            "octo/demo",
            "agent-mem[bot]",
            "run-1",
            RunnerState::Active,
            Some(Stage::Implementation),
            Some(dt("2026-12-11T12:00:00Z")),
            30,
            dt("2026-12-11T12:00:10Z"),
        );
        let hb2 = sample_heartbeat_event(
            "mem-hb-2",
            "octo/demo",
            "agent-mem[bot]",
            "run-1",
            RunnerState::Idle,
            None,
            None,
            30,
            dt("2026-12-11T12:00:20Z"),
        );

        service
            .ingest_events(IngestEventsRequest {
                events: vec![hb1, hb2],
            })
            .await
            .unwrap();

        let mut fleet_updates = Vec::new();
        while let Ok(notif) = rx.try_recv() {
            if let StreamNotification::FleetUpdated { seq, view } = notif {
                fleet_updates.push((seq, view));
            }
        }
        assert_eq!(fleet_updates.len(), 1);
        assert_eq!(fleet_updates[0].0, Some(2));
        assert_eq!(fleet_updates[0].1.stage, None);
        assert_eq!(fleet_updates[0].1.active_issue_count, 0);
        assert_eq!(fleet_updates[0].1.last_seen_at, dt("2026-12-11T12:00:20Z"));
    }
}
