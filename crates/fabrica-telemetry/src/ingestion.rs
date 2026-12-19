use crate::baselines::project_execution_baseline;
use crate::fleet::{FleetChanges, project_fleet_events};
use crate::stream::TelemetryEventHub;
use fabrica_core::TELEMETRY_SCHEMA_VERSION;
use fabrica_core::escalations::affects_escalations;
use fabrica_core::secret::SecretRedactor;
use fabrica_core::telemetry::{
    DEFAULT_WORKFLOW, LogRecord, MetricRecord, WorkflowId, events, redact_log_record,
    redact_metric_record,
};
use fabrica_core::telemetry_api::{
    AgentIssueRole, ExecutionBaselineRecord, IngestEventsRequest, IngestMetricsRequest,
    IngestResponse, IssueParticipantRecord, StoredTelemetryEvent, TelemetryStore,
    TelemetryStoreError, TopologyEventUnit, UnitTopologyProjection, WorkflowUnitAttributionInput,
    attribute_workflow_unit, derive_issue_participant,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex as AsyncMutex;

pub(crate) fn workflow_run_projection(
    repo: &str,
    workflow: &WorkflowId,
    id: &str,
    history: Vec<StoredTelemetryEvent>,
) -> UnitTopologyProjection {
    attribute_workflow_unit(&WorkflowUnitAttributionInput {
        repo: repo.to_owned(),
        workflow: workflow.clone(),
        unit_key: id.to_owned(),
        issue_number: None,
        merged_at: None,
        closed_at: None,
        as_of: None,
        runner_events: history.into_iter().map(|event| event.record).collect(),
        github_events: Vec::new(),
    })
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RejectionReason {
    Deserialization,
    UnsupportedSchemaVersion,
    EmptyRequiredField,
    NonFiniteValue,
    PayloadTooLarge,
    StoreRejected,
}

/// Only fixed reason codes and counts cross the boundary into server diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct RejectionCounts(BTreeMap<RejectionReason, usize>);

impl RejectionCounts {
    pub(crate) fn add(&mut self, reason: RejectionReason, count: usize) {
        if count != 0 {
            let total = self.0.entry(reason).or_default();
            *total = total.saturating_add(count);
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        for (reason, count) in other.0 {
            self.add(reason, count);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn total(&self) -> usize {
        self.0.values().copied().fold(0, usize::saturating_add)
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum ProjectionKey {
    Agent(String, String),
    WorkflowRun(String, WorkflowId, String),
}
type ProjectionLockMap = StdMutex<HashMap<ProjectionKey, Arc<AsyncMutex<()>>>>;

/// Prunes the projection lock on drop when no other task holds a reference.
struct ProjectionLockEntryGuard<'a> {
    locks: &'a ProjectionLockMap,
    key: ProjectionKey,
    lock: Arc<AsyncMutex<()>>,
}

impl Drop for ProjectionLockEntryGuard<'_> {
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
    projection_locks: Arc<ProjectionLockMap>,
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
            projection_locks: Arc::new(StdMutex::new(HashMap::new())),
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
    /// transactional adapters such as SQLite and PostgreSQL do), those three projections
    /// are skipped and `updated_fleet_states` identifies which committed snapshots to publish.
    /// Fleet notification failures after successful projection do not change the ingest result.
    /// Workflow-run topology is always rebuilt from persisted history, including on duplicate
    /// retries after a failed read or replacement.
    ///
    /// For non-transactional stores (`projections_applied = false`), if fleet, participant
    /// or baseline projection fails, the affected `event_id`s are retained in a bounded
    /// process-local FIFO set (capped at [`MAX_PENDING_PROJECTION_IDS`]) so retrying
    /// `ingest_events` against the same instance re-runs projection even when the store
    /// reports them as duplicates. For recovery across process restarts or multi-replica
    /// deployments, callers should rely on durable replay through [`Self::reproject_events`]
    /// or adapter-level atomic event+projection transactions.
    pub async fn ingest_events(
        &self,
        request: IngestEventsRequest,
    ) -> Result<IngestResponse, TelemetryStoreError> {
        self.ingest_events_counted(request, &mut RejectionCounts::default())
            .await
    }

    pub(crate) async fn ingest_events_counted(
        &self,
        request: IngestEventsRequest,
        rejected: &mut RejectionCounts,
    ) -> Result<IngestResponse, TelemetryStoreError> {
        let mut valid: Vec<LogRecord> = Vec::with_capacity(request.events.len());
        let mut seen_ids: HashSet<String> = HashSet::with_capacity(request.events.len());
        let mut in_batch_duplicates: usize = 0;

        for record in request.events {
            let scrubbed = match self.validate_and_scrub_event(&record) {
                Ok(record) => record,
                Err(reason) => {
                    rejected.add(reason, 1);
                    continue;
                }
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
                rejected: rejected.total(),
            });
        }

        let mut changes = FleetChanges::default();
        if self.event_hub.is_some() {
            for record in valid.iter().filter(|r| affects_escalations(&r.event)) {
                changes.watch(self.store.as_ref(), &record.repo).await?;
            }
        }
        let stored = self.store.ingest_events(&valid).await?;
        rejected.add(RejectionReason::StoreRejected, stored.response.rejected);

        if let Some(ref hub) = self.event_hub
            && !stored.accepted_event_seqs.is_empty()
        {
            let record_by_id: HashMap<&str, &LogRecord> = valid
                .iter()
                .map(|record| (record.event_id.as_str(), record))
                .collect();
            for (event_id, seq) in &stored.accepted_event_seqs {
                if let Some(&record) = record_by_id.get(event_id.as_str()) {
                    if affects_escalations(&record.event) {
                        changes.advance(&record.repo, *seq);
                    }
                    hub.publish_telemetry_event(StoredTelemetryEvent {
                        seq: *seq,
                        record: record.clone(),
                    });
                }
            }
        }

        if stored.projections_applied {
            for (updated, max_seq) in &stored.updated_fleet_states {
                changes.heartbeat(updated, *max_seq);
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
                    .project_accepted_events(&records_to_project, &seq_by_id, &mut changes)
                    .await
                {
                    self.requeue_projection_ids(to_project_ids);
                    return Err(err);
                }
            }
        }

        if let Some(hub) = &self.event_hub {
            changes.publish(self.store.as_ref(), hub).await;
        }
        self.project_workflow_runs(&valid).await?;
        Ok(IngestResponse {
            accepted: stored.response.accepted,
            duplicates: stored
                .response
                .duplicates
                .saturating_add(in_batch_duplicates),
            rejected: rejected.total(),
        })
    }

    /// Re-runs fleet, participant, execution-baseline and workflow-run projections for
    /// already-stored events (for example, to recover after a crash between
    /// [`TelemetryStore::ingest_events`] and projection).
    pub async fn reproject_events(&self, records: &[LogRecord]) -> Result<(), TelemetryStoreError> {
        if records.is_empty() {
            return Ok(());
        }
        let refs: Vec<&LogRecord> = records.iter().collect();
        let empty_seqs = HashMap::new();
        let mut changes = FleetChanges::default();
        self.project_accepted_events(&refs, &empty_seqs, &mut changes)
            .await?;
        if let Some(hub) = &self.event_hub {
            changes.publish(self.store.as_ref(), hub).await;
        }
        self.project_workflow_runs(records).await?;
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

    /// Serialize each read-modify-write projection within this service instance.
    /// Across replicas fleet updates rely on the store's monotonic `last_seen_at` rule.
    fn acquire_projection_lock(&self, key: ProjectionKey) -> ProjectionLockEntryGuard<'_> {
        let mut locks = self
            .projection_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lock = Arc::clone(
            locks
                .entry(key.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        );
        ProjectionLockEntryGuard {
            locks: &self.projection_locks,
            key,
            lock,
        }
    }

    async fn project_workflow_runs(
        &self,
        records: &[LogRecord],
    ) -> Result<(), TelemetryStoreError> {
        let runs: BTreeSet<_> = records
            .iter()
            .filter(|record| record.workflow.as_str() != DEFAULT_WORKFLOW)
            .filter_map(|record| {
                let id = TopologyEventUnit::from_record(record)?.workflow_run_id()?;
                Some((record.repo.as_str(), &record.workflow, id))
            })
            .collect();

        for (repo, workflow, id) in runs {
            let entry = self.acquire_projection_lock(ProjectionKey::WorkflowRun(
                repo.to_owned(),
                workflow.clone(),
                id.to_owned(),
            ));
            let _guard = entry.lock.lock().await;
            let history = self
                .store
                .get_workflow_run_events(repo, workflow, id)
                .await?;
            // A duplicate event ID can be resubmitted with a different, unpersisted key.
            if history.is_empty() {
                continue;
            }
            let projection = workflow_run_projection(repo, workflow, id, history);
            self.store
                .replace_unit_topology_projection(&projection, None)
                .await?;
        }
        Ok(())
    }

    async fn project_accepted_events(
        &self,
        accepted_records: &[&LogRecord],
        seq_by_id: &HashMap<&str, i64>,
        changes: &mut FleetChanges,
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
            let lock_entry = self
                .acquire_projection_lock(ProjectionKey::Agent(repo.to_owned(), agent.to_owned()));
            let _guard = lock_entry.lock.lock().await;
            let existing = self.store.get_fleet_state(repo, agent).await?;
            if let Some(updated) = project_fleet_events(existing.as_ref(), &mut records) {
                self.store.upsert_fleet_state(&updated).await?;
                changes.heartbeat(&updated, max_seq);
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
        self.ingest_metrics_counted(request, &mut RejectionCounts::default())
            .await
    }

    pub(crate) async fn ingest_metrics_counted(
        &self,
        request: IngestMetricsRequest,
        rejected: &mut RejectionCounts,
    ) -> Result<IngestResponse, TelemetryStoreError> {
        let mut valid: Vec<MetricRecord> = Vec::with_capacity(request.metrics.len());
        let mut seen_ids: HashSet<String> = HashSet::with_capacity(request.metrics.len());
        let mut in_batch_duplicates: usize = 0;

        for metric in request.metrics {
            let scrubbed = match self.validate_and_scrub_metric(&metric) {
                Ok(metric) => metric,
                Err(reason) => {
                    rejected.add(reason, 1);
                    continue;
                }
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
                rejected: rejected.total(),
            });
        }

        let stored = self.store.ingest_metrics(&valid).await?;
        rejected.add(RejectionReason::StoreRejected, stored.rejected);
        Ok(IngestResponse {
            accepted: stored.accepted,
            duplicates: stored.duplicates.saturating_add(in_batch_duplicates),
            rejected: rejected.total(),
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
        self.ingest_ndjson_counted(ndjson, &mut RejectionCounts::default())
            .await
    }

    pub(crate) async fn ingest_ndjson_counted(
        &self,
        ndjson: &str,
        rejected: &mut RejectionCounts,
    ) -> Result<IngestResponse, TelemetryStoreError> {
        let max_raw_line_bytes = self
            .max_event_bytes
            .saturating_mul(NDJSON_PREPARSE_LIMIT_MULTIPLIER);
        let mut parsed = Vec::new();

        for line in ndjson.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.len() > max_raw_line_bytes {
                rejected.add(RejectionReason::PayloadTooLarge, 1);
                continue;
            }
            match serde_json::from_str::<LogRecord>(trimmed) {
                Ok(record) => parsed.push(record),
                Err(_) => rejected.add(RejectionReason::Deserialization, 1),
            }
        }

        self.ingest_events_counted(IngestEventsRequest { events: parsed }, rejected)
            .await
    }

    fn validate_payload_size(&self, record: &impl Serialize) -> Result<(), RejectionReason> {
        let bytes = serde_json::to_vec(record).map_err(|_| RejectionReason::Deserialization)?;
        if bytes.len() > self.max_event_bytes {
            return Err(RejectionReason::PayloadTooLarge);
        }
        Ok(())
    }

    fn validate_and_scrub_event(&self, record: &LogRecord) -> Result<LogRecord, RejectionReason> {
        if record.telemetry_schema_version != TELEMETRY_SCHEMA_VERSION {
            return Err(RejectionReason::UnsupportedSchemaVersion);
        }
        if record.event_id.trim().is_empty() || record.event.trim().is_empty() {
            return Err(RejectionReason::EmptyRequiredField);
        }
        self.validate_payload_size(record)?;
        let scrubbed = redact_log_record(record, &self.redactor);
        self.validate_payload_size(&scrubbed)?;
        Ok(scrubbed)
    }

    fn validate_and_scrub_metric(
        &self,
        metric: &MetricRecord,
    ) -> Result<MetricRecord, RejectionReason> {
        if metric.telemetry_schema_version != TELEMETRY_SCHEMA_VERSION {
            return Err(RejectionReason::UnsupportedSchemaVersion);
        }
        if metric.event_id.trim().is_empty() || metric.name.trim().is_empty() {
            return Err(RejectionReason::EmptyRequiredField);
        }
        if !metric.value.is_finite() {
            return Err(RejectionReason::NonFiniteValue);
        }
        self.validate_payload_size(metric)?;
        let scrubbed = redact_metric_record(metric, &self.redactor);
        self.validate_payload_size(&scrubbed)?;
        Ok(scrubbed)
    }
}

#[cfg(test)]
mod tests;
