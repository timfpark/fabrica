use crate::migrations::run_migrations;
use crate::projection::{
    extract_execution_baseline, extract_issue_participant, project_fleet_events,
    runner_state_as_str,
};
use crate::query::{
    AGENT_FLEET_STATE_SELECT, EventsCursor, ISSUE_LIFECYCLE_SELECT,
    build_get_issue_lifecycles_batch_query, build_list_agent_events_query,
    build_list_events_after_seq_query, build_list_events_by_names_query,
    build_list_events_for_work_items_query, build_list_fleet_agents_query,
    build_list_issue_lifecycles_query, build_list_issue_participants_query,
    build_list_merged_issue_throughput_records_query, build_query_execution_baselines_query,
    decode_events_cursor, issue_role_as_str, issue_status_as_str, log_level_as_str,
    metric_kind_as_str, normalize_page_limit, row_to_execution_baseline, row_to_fleet_state,
    row_to_github_timeline_event, row_to_issue_lifecycle, row_to_issue_participant,
    row_to_merged_issue_throughput_record, row_to_stored_event, u32_to_i32, u64_to_i64,
};
use crate::topology;
use crate::watermark::acquire_ingest_seq_lock;
use chrono::{DateTime, Utc};
use fabrica_core::TELEMETRY_SCHEMA_VERSION;
use fabrica_core::merge_ci::{MERGE_CI_BATCH, MergeCi, MergeCiUpdate, MergeKey, VerifiedMerge};
use fabrica_core::quality::{QualityContributor, QualityEvidence};
use fabrica_core::regression::{REGRESSION_BATCH, RegressionEvidence, RegressionUpdate};
use fabrica_core::reversal::{REVERSAL_BATCH, ReversalEvidence, ReversalUpdate};
use fabrica_core::secret::SecretRedactor;
use fabrica_core::stage::StageId;
use fabrica_core::telemetry::{LogRecord, MetricRecord, WorkflowId, events};
use fabrica_core::telemetry_api::{
    AgentFleetStateRecord, AgentIssueRole, BaselineSourceFilter, BoxFuture, EventWorkItemFilter,
    EventsPageResponse, ExecutionBaselineRecord, GitHubSweepCheckpoint, GitHubTimelineBatch,
    GitHubTimelineTarget, IngestEventsOutcome, IngestResponse, IssueLifecycleKey,
    IssueLifecycleMap, IssueLifecycleSummary, IssueParticipantRecord, IssuesListResponse,
    IssuesQuery, LegacyIssuesCursor, MergedIssueThroughputRecord, ObservedWorkflow,
    PaginationQuery, StoredGitHubTimelineEvent, StoredTelemetryEvent, TelemetryStore,
    TelemetryStoreError, TimeRangeQuery, TimelineRepairKey, TopologyBackfillUnit,
    TopologyEventUnit, TopologyProjectionPage, TopologyQuery, TopologyWrite,
    UnitTopologyProjection,
};
use fabrica_core::webhook::{
    MAX_PENDING_WEBHOOKS, PendingWebhook, WebhookDelivery, WebhookDeliveryKey, WebhookInsert,
};
use serde_json::Value;
use sqlx_core::{
    executor::Executor, query::query, row::Row, transaction::Transaction, types::Json,
};
use sqlx_postgres::{PgConnectOptions, PgPool, PgPoolOptions, Postgres};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

const MAX_WORK_ITEMS_PER_BATCH: usize = 200;
const SCHEDULE_REPAIR: &str =
    "INSERT INTO github_timeline_repairs (repo, entity_type, entity_number)
    VALUES ($1, $2, $3) ON CONFLICT DO NOTHING";

/// Configuration for [`PostgresTelemetryStore`].
#[derive(Clone)]
pub struct PostgresStoreConfig {
    /// PostgreSQL connection URL (`postgres://...` or `postgresql://...`).
    pub database_url: String,
    /// Maximum number of pooled connections (default `16`).
    pub max_connections: u32,
    /// Connection acquisition timeout (default `10s`).
    pub acquire_timeout: Duration,
    /// Whether to run embedded forward-only migrations during [`PostgresTelemetryStore::connect`].
    pub run_migrations: bool,
}

impl fmt::Debug for PostgresStoreConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut redactor = SecretRedactor::new();
        redactor.register_url_credentials(&self.database_url);
        f.debug_struct("PostgresStoreConfig")
            .field("database_url", &redactor.redact(&self.database_url))
            .field("max_connections", &self.max_connections)
            .field("acquire_timeout", &self.acquire_timeout)
            .field("run_migrations", &self.run_migrations)
            .finish()
    }
}

impl PostgresStoreConfig {
    pub fn new(database_url: impl Into<String>) -> Self {
        Self {
            database_url: database_url.into(),
            max_connections: 16,
            acquire_timeout: Duration::from_secs(10),
            run_migrations: true,
        }
    }

    #[must_use]
    pub const fn with_max_connections(mut self, max_connections: u32) -> Self {
        self.max_connections = max_connections;
        self
    }

    #[must_use]
    pub const fn with_acquire_timeout(mut self, acquire_timeout: Duration) -> Self {
        self.acquire_timeout = acquire_timeout;
        self
    }

    #[must_use]
    pub const fn with_run_migrations(mut self, run_migrations: bool) -> Self {
        self.run_migrations = run_migrations;
        self
    }
}

/// PostgreSQL 16+ implementation of [`fabrica_core::TelemetryStore`] using pure-Rust TLS (`rustls`).
#[derive(Debug, Clone)]
pub struct PostgresTelemetryStore {
    pool: PgPool,
}

impl PostgresTelemetryStore {
    /// Connects to PostgreSQL using pure-Rust TLS (`rustls`), optionally runs embedded
    /// forward-only migrations, and returns a ready [`PostgresTelemetryStore`].
    pub async fn connect(config: PostgresStoreConfig) -> Result<Self, TelemetryStoreError> {
        let mut redactor = SecretRedactor::new();
        redactor.register_url_credentials(&config.database_url);

        let connect_options = PgConnectOptions::from_str(&config.database_url).map_err(|e| {
            TelemetryStoreError::Connection(format!(
                "invalid PostgreSQL connection URL: {}",
                redactor.redact(&e.to_string())
            ))
        })?;

        let pool = PgPoolOptions::new()
            .max_connections(config.max_connections.max(1))
            .acquire_timeout(config.acquire_timeout)
            .connect_with(connect_options)
            .await
            .map_err(|e| {
                TelemetryStoreError::Connection(format!(
                    "failed to connect to PostgreSQL: {}",
                    redactor.redact(&e.to_string())
                ))
            })?;

        let store = Self { pool };
        if config.run_migrations {
            store.migrate().await?;
        }
        Ok(store)
    }

    /// Wraps an already-constructed [`PgPool`] (for custom pool tuning or isolated test schemas).
    pub const fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Runs all pending embedded forward-only migrations and returns the active schema version.
    pub async fn migrate(&self) -> Result<u32, TelemetryStoreError> {
        run_migrations(&self.pool).await
    }

    /// Returns a reference to the underlying [`PgPool`].
    pub const fn pool(&self) -> &PgPool {
        &self.pool
    }
}

async fn upsert_fleet_state_exec<'e, E>(
    executor: E,
    state: &AgentFleetStateRecord,
) -> Result<(), TelemetryStoreError>
where
    E: Executor<'e, Database = Postgres>,
{
    let host_profile_json = serde_json::to_value(&state.host_profile).map_err(|e| {
        TelemetryStoreError::Validation(format!("failed to serialize host_profile: {e}"))
    })?;
    let revision_json = state
        .revision
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|e| {
            TelemetryStoreError::Validation(format!("failed to serialize revision: {e}"))
        })?;
    let issue_number = state
        .issue_number
        .map(|n| u64_to_i64(n, "issue_number"))
        .transpose()?;
    let pr_number = state
        .pr_number
        .map(|n| u64_to_i64(n, "pr_number"))
        .transpose()?;
    let active_issue_count = u32_to_i32(state.active_issue_count, "active_issue_count")?;
    let polling_interval_seconds =
        u64_to_i64(state.polling_interval_seconds, "polling_interval_seconds")?;
    let heartbeat_interval_seconds = u64_to_i64(
        state.heartbeat_interval_seconds,
        "heartbeat_interval_seconds",
    )?;
    let max_active_backlog_items = state
        .max_active_backlog_items
        .map(|n| u32_to_i32(n, "max_active_backlog_items"))
        .transpose()?;

    sqlx_core::query::query(
        "INSERT INTO agent_fleet_state (
            repo, agent, run_id, runner_version, host_profile_json, reported_state,
            workflow, stage, stage_started_at, issue_number, issue_trace_id, pr_number, model,
            active_issue_count, polling_interval_seconds, heartbeat_interval_seconds,
            max_active_backlog_items, last_error, last_seen_at, stopped_at, revision_json
         ) VALUES (
            $1, $2, $3, $4, $5, $6,
            $7, $8, $9, $10, $11, $12, $13,
            $14, $15, $16,
            $17, $18, $19, $20, $21
         )
         ON CONFLICT (repo, agent) DO UPDATE SET
            run_id = EXCLUDED.run_id,
            runner_version = EXCLUDED.runner_version,
            revision_json = EXCLUDED.revision_json,
            host_profile_json = EXCLUDED.host_profile_json,
            reported_state = EXCLUDED.reported_state,
            workflow = EXCLUDED.workflow,
            stage = EXCLUDED.stage,
            stage_started_at = EXCLUDED.stage_started_at,
            issue_number = EXCLUDED.issue_number,
            issue_trace_id = EXCLUDED.issue_trace_id,
            pr_number = EXCLUDED.pr_number,
            model = EXCLUDED.model,
            active_issue_count = EXCLUDED.active_issue_count,
            polling_interval_seconds = EXCLUDED.polling_interval_seconds,
            heartbeat_interval_seconds = EXCLUDED.heartbeat_interval_seconds,
            max_active_backlog_items = EXCLUDED.max_active_backlog_items,
            last_error = EXCLUDED.last_error,
            last_seen_at = EXCLUDED.last_seen_at,
            stopped_at = EXCLUDED.stopped_at
         WHERE EXCLUDED.last_seen_at >= agent_fleet_state.last_seen_at",
    )
    .bind(&state.repo)
    .bind(&state.agent)
    .bind(&state.run_id)
    .bind(&state.runner_version)
    .bind(host_profile_json)
    .bind(runner_state_as_str(state.reported_state))
    .bind(state.workflow.as_str())
    .bind(state.stage.as_ref().map(StageId::as_str))
    .bind(state.stage_started_at)
    .bind(issue_number)
    .bind(&state.issue_trace_id)
    .bind(pr_number)
    .bind(&state.model)
    .bind(active_issue_count)
    .bind(polling_interval_seconds)
    .bind(heartbeat_interval_seconds)
    .bind(max_active_backlog_items)
    .bind(&state.last_error)
    .bind(state.last_seen_at)
    .bind(state.stopped_at)
    .bind(revision_json)
    .execute(executor)
    .await
    .map_err(|e| TelemetryStoreError::Query(format!("failed to upsert agent_fleet_state: {e}")))?;

    Ok(())
}

async fn get_fleet_state_for_update_tx(
    tx: &mut Transaction<'_, Postgres>,
    repo: &str,
    agent: &str,
) -> Result<Option<AgentFleetStateRecord>, TelemetryStoreError> {
    let sql = format!("{AGENT_FLEET_STATE_SELECT} WHERE repo = $1 AND agent = $2 FOR UPDATE");
    let row = sqlx_core::query::query(&sql)
        .bind(repo)
        .bind(agent)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| {
            TelemetryStoreError::Query(format!("failed to read agent_fleet_state for update: {e}"))
        })?;
    row.as_ref().map(row_to_fleet_state).transpose()
}

#[derive(Default)]
struct FleetBatchGroup<'a> {
    records: Vec<&'a LogRecord>,
    max_seq: Option<i64>,
}

async fn project_fleet_batch_tx(
    tx: &mut Transaction<'_, Postgres>,
    records: &[(&LogRecord, i64)],
) -> Result<Vec<(AgentFleetStateRecord, Option<i64>)>, TelemetryStoreError> {
    if records.is_empty() {
        return Ok(Vec::new());
    }

    let mut by_key: BTreeMap<(&str, &str), FleetBatchGroup<'_>> = BTreeMap::new();
    for &(record, seq) in records {
        if record.repo.trim().is_empty() || record.agent.trim().is_empty() {
            continue;
        }
        let entry = by_key
            .entry((record.repo.as_str(), record.agent.as_str()))
            .or_default();
        entry.records.push(record);
        entry.max_seq = Some(entry.max_seq.map_or(seq, |prev| prev.max(seq)));
    }

    let mut updated_states = Vec::new();
    for ((repo, agent), mut group) in by_key {
        let existing = get_fleet_state_for_update_tx(tx, repo, agent).await?;
        if let Some(updated) = project_fleet_events(existing.as_ref(), &mut group.records) {
            upsert_fleet_state_exec(&mut **tx, &updated).await?;
            updated_states.push((updated, group.max_seq));
        }
    }

    Ok(updated_states)
}

async fn upsert_participant_tx(
    tx: &mut Transaction<'_, Postgres>,
    participant: &IssueParticipantRecord,
) -> Result<(), TelemetryStoreError> {
    let issue_number = u64_to_i64(participant.issue_number, "issue_number")?;
    sqlx_core::query::query(
        "INSERT INTO issue_participants (
            repo, issue_number, issue_trace_id, agent, role, first_seen_at, last_seen_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (repo, issue_number, agent, role) DO UPDATE SET
            issue_trace_id = EXCLUDED.issue_trace_id,
            first_seen_at = LEAST(issue_participants.first_seen_at, EXCLUDED.first_seen_at),
            last_seen_at = GREATEST(issue_participants.last_seen_at, EXCLUDED.last_seen_at)",
    )
    .bind(&participant.repo)
    .bind(issue_number)
    .bind(&participant.issue_trace_id)
    .bind(&participant.agent)
    .bind(issue_role_as_str(participant.role))
    .bind(participant.first_seen_at)
    .bind(participant.last_seen_at)
    .execute(&mut **tx)
    .await
    .map_err(|e| TelemetryStoreError::Query(format!("failed to upsert issue_participants: {e}")))?;

    Ok(())
}

async fn insert_baseline_tx(
    tx: &mut Transaction<'_, Postgres>,
    baseline: &ExecutionBaselineRecord,
) -> Result<bool, TelemetryStoreError> {
    let duration_ms = u64_to_i64(baseline.duration_ms, "duration_ms")?;
    let result = sqlx_core::query::query(
        "INSERT INTO execution_baselines (
            event_id, repo, agent, source, category, command_fingerprint, check_name,
            cache_state, host_profile_hash, runner_label, branch_context,
            base_sha, head_sha, merge_commit_sha, duration_ms, exit_code, conclusion, ts
         ) VALUES (
            $1, $2, $3, $4, $5, $6, $7,
            $8, $9, $10, $11,
            $12, $13, $14, $15, $16, $17, $18
         )
         ON CONFLICT (event_id) DO NOTHING",
    )
    .bind(&baseline.event_id)
    .bind(&baseline.repo)
    .bind(&baseline.agent)
    .bind(&baseline.source)
    .bind(&baseline.category)
    .bind(&baseline.command_fingerprint)
    .bind(&baseline.check_name)
    .bind(&baseline.cache_state)
    .bind(&baseline.host_profile_hash)
    .bind(&baseline.runner_label)
    .bind(&baseline.branch_context)
    .bind(&baseline.base_sha)
    .bind(&baseline.head_sha)
    .bind(&baseline.merge_commit_sha)
    .bind(duration_ms)
    .bind(baseline.exit_code)
    .bind(&baseline.conclusion)
    .bind(baseline.ts)
    .execute(&mut **tx)
    .await
    .map_err(|e| {
        TelemetryStoreError::Query(format!("failed to insert execution_baselines: {e}"))
    })?;

    Ok(result.rows_affected() > 0)
}

pub(crate) async fn upsert_lifecycle(
    tx: &mut Transaction<'_, Postgres>,
    summary: &IssueLifecycleSummary,
) -> Result<(), TelemetryStoreError> {
    let issue_number = u64_to_i64(summary.issue_number, "issue_number")?;
    let pr_number = summary
        .pr_number
        .map(|n| u64_to_i64(n, "pr_number"))
        .transpose()?;
    let lead_time_ms = summary
        .lead_time_ms
        .map(|n| u64_to_i64(n, "lead_time_ms"))
        .transpose()?;
    let cycle_time_ms = summary
        .cycle_time_ms
        .map(|n| u64_to_i64(n, "cycle_time_ms"))
        .transpose()?;

    sqlx_core::query::query(
        "INSERT INTO workflow_units (repo, workflow, unit_key, issue_number, latest_activity, completed)
         VALUES ($1, $2, $3, $4, $5, $6 IN ('merged', 'closed'))
         ON CONFLICT (repo, workflow, unit_key) DO UPDATE SET issue_number = excluded.issue_number,
            latest_activity = excluded.latest_activity, completed = excluded.completed",
    )
    .bind(&summary.repo)
    .bind(summary.workflow.as_str())
    .bind(&summary.issue_trace_id)
    .bind(issue_number)
    .bind(summary.effective_recency_at())
    .bind(issue_status_as_str(summary.status))
    .execute(&mut **tx)
    .await
    .map_err(topology::db_error)?;
    sqlx_core::query::query(
        "INSERT INTO issue_lifecycles (
            repo, issue_number, issue_trace_id, status, owner_agent, pr_number,
            issue_created_at, triage_completed_at, first_claimed_at, pr_opened_at,
            handoff_at, merged_at, closed_at, merged_by,
            lead_time_ms, cycle_time_ms,
            pre_claim_triage_wait_ms, pre_claim_backlog_wait_ms,
            active_agent_execution_ms, remote_ci_wait_ms,
            peer_review_queue_wait_ms, human_wait_ms, unattributed_gap_ms,
            rework_ms, rework_active_agent_execution_ms, rework_remote_ci_wait_ms,
            rework_peer_review_queue_wait_ms, rework_rounds, review_rounds,
            escalation_count, total_ai_credits, total_input_tokens,
            total_output_tokens, updated_at, workflow, has_runner_telemetry,
            pre_claim_human_wait_ms, first_pass_ms, backward_loop_ms, intra_phase_loop_ms,
            backward_loop_cycles, intra_phase_loop_cycles, loop_summary_json, rework_unavailable
         ) VALUES (
            $1, $2, $3, $4, $5, $6,
            $7, $8, $9, $10,
            $11, $12, $13, $14,
            $15, $16,
            $17, $18,
            $19, $20,
            $21, $22, $23,
            $24, $25, $26, $27,
            $28, $29, $30,
            $31, $32, $33, $34, $35, $36, $37, $38, $39, $40, $41, $42, $43, $44
         )
         ON CONFLICT (repo, issue_number) DO UPDATE SET
            issue_trace_id = EXCLUDED.issue_trace_id,
            status = EXCLUDED.status,
            owner_agent = EXCLUDED.owner_agent,
            pr_number = EXCLUDED.pr_number,
            issue_created_at = EXCLUDED.issue_created_at,
            triage_completed_at = EXCLUDED.triage_completed_at,
            first_claimed_at = EXCLUDED.first_claimed_at,
            pr_opened_at = EXCLUDED.pr_opened_at,
            handoff_at = EXCLUDED.handoff_at,
            merged_at = EXCLUDED.merged_at,
            closed_at = EXCLUDED.closed_at,
            merged_by = EXCLUDED.merged_by,
            lead_time_ms = EXCLUDED.lead_time_ms,
            cycle_time_ms = EXCLUDED.cycle_time_ms,
            pre_claim_triage_wait_ms = EXCLUDED.pre_claim_triage_wait_ms,
            pre_claim_backlog_wait_ms = EXCLUDED.pre_claim_backlog_wait_ms,
            active_agent_execution_ms = EXCLUDED.active_agent_execution_ms,
            remote_ci_wait_ms = EXCLUDED.remote_ci_wait_ms,
            peer_review_queue_wait_ms = EXCLUDED.peer_review_queue_wait_ms,
            human_wait_ms = EXCLUDED.human_wait_ms,
            unattributed_gap_ms = EXCLUDED.unattributed_gap_ms,
            rework_ms = EXCLUDED.rework_ms,
            rework_active_agent_execution_ms = EXCLUDED.rework_active_agent_execution_ms,
            rework_remote_ci_wait_ms = EXCLUDED.rework_remote_ci_wait_ms,
            rework_peer_review_queue_wait_ms = EXCLUDED.rework_peer_review_queue_wait_ms,
            rework_rounds = EXCLUDED.rework_rounds,
            review_rounds = EXCLUDED.review_rounds,
            escalation_count = EXCLUDED.escalation_count,
            total_ai_credits = EXCLUDED.total_ai_credits,
            total_input_tokens = EXCLUDED.total_input_tokens,
            total_output_tokens = EXCLUDED.total_output_tokens,
            updated_at = EXCLUDED.updated_at,
            workflow = EXCLUDED.workflow,
            has_runner_telemetry = EXCLUDED.has_runner_telemetry,
            pre_claim_human_wait_ms = EXCLUDED.pre_claim_human_wait_ms,
            first_pass_ms = EXCLUDED.first_pass_ms,
            backward_loop_ms = EXCLUDED.backward_loop_ms,
            intra_phase_loop_ms = EXCLUDED.intra_phase_loop_ms,
            backward_loop_cycles = EXCLUDED.backward_loop_cycles,
            intra_phase_loop_cycles = EXCLUDED.intra_phase_loop_cycles,
            loop_summary_json = EXCLUDED.loop_summary_json,
            rework_unavailable = EXCLUDED.rework_unavailable",
    )
    .bind(&summary.repo)
    .bind(issue_number)
    .bind(&summary.issue_trace_id)
    .bind(issue_status_as_str(summary.status))
    .bind(&summary.owner_agent)
    .bind(pr_number)
    .bind(summary.issue_created_at)
    .bind(summary.triage_completed_at)
    .bind(summary.first_claimed_at)
    .bind(summary.pr_opened_at)
    .bind(summary.handoff_at)
    .bind(summary.merged_at)
    .bind(summary.closed_at)
    .bind(&summary.merged_by)
    .bind(lead_time_ms)
    .bind(cycle_time_ms)
    .bind(u64_to_i64(
        summary.pre_claim_triage_wait_ms,
        "pre_claim_triage_wait_ms",
    )?)
    .bind(u64_to_i64(
        summary.pre_claim_backlog_wait_ms,
        "pre_claim_backlog_wait_ms",
    )?)
    .bind(u64_to_i64(
        summary.active_agent_execution_ms,
        "active_agent_execution_ms",
    )?)
    .bind(u64_to_i64(summary.remote_ci_wait_ms, "remote_ci_wait_ms")?)
    .bind(u64_to_i64(
        summary.peer_review_queue_wait_ms,
        "peer_review_queue_wait_ms",
    )?)
    .bind(u64_to_i64(summary.human_wait_ms, "human_wait_ms")?)
    .bind(u64_to_i64(
        summary.unattributed_gap_ms,
        "unattributed_gap_ms",
    )?)
    .bind(u64_to_i64(summary.rework_ms, "rework_ms")?)
    .bind(u64_to_i64(
        summary.rework_active_agent_execution_ms,
        "rework_active_agent_execution_ms",
    )?)
    .bind(u64_to_i64(
        summary.rework_remote_ci_wait_ms,
        "rework_remote_ci_wait_ms",
    )?)
    .bind(u64_to_i64(
        summary.rework_peer_review_queue_wait_ms,
        "rework_peer_review_queue_wait_ms",
    )?)
    .bind(u32_to_i32(summary.rework_rounds, "rework_rounds")?)
    .bind(u32_to_i32(summary.review_rounds, "review_rounds")?)
    .bind(u32_to_i32(summary.escalation_count, "escalation_count")?)
    .bind(summary.total_ai_credits)
    .bind(u64_to_i64(
        summary.total_input_tokens,
        "total_input_tokens",
    )?)
    .bind(u64_to_i64(
        summary.total_output_tokens,
        "total_output_tokens",
    )?)
    .bind(summary.updated_at)
    .bind(summary.workflow.as_str())
    .bind(summary.has_runner_telemetry)
    .bind(u64_to_i64(
        summary.pre_claim_human_wait_ms,
        "pre_claim_human_wait_ms",
    )?)
    .bind(u64_to_i64(summary.first_pass_ms, "first_pass_ms")?)
    .bind(u64_to_i64(summary.backward_loop_ms, "backward_loop_ms")?)
    .bind(u64_to_i64(
        summary.intra_phase_loop_ms,
        "intra_phase_loop_ms",
    )?)
    .bind(u32_to_i32(
        summary.backward_loop_cycles,
        "backward_loop_cycles",
    )?)
    .bind(u32_to_i32(
        summary.intra_phase_loop_cycles,
        "intra_phase_loop_cycles",
    )?)
    .bind(
        serde_json::to_string(&summary.loop_breakdown)
            .map_err(|e| TelemetryStoreError::Validation(format!("invalid loop breakdown: {e}")))?,
    )
    .bind(summary.rework_unavailable)
    .execute(&mut **tx)
    .await
    .map_err(|e| TelemetryStoreError::Query(format!("failed to upsert issue_lifecycles: {e}")))?;

    if let Some(key) = MergeKey::from_lifecycle(summary) {
        enqueue_merge_ci(tx, &key).await?;
    }
    crate::escalations::refresh(tx, &summary.repo, Some(issue_number), None).await
}

fn issue_key_columns(
    keys: &BTreeSet<IssueLifecycleKey>,
) -> Result<(Vec<String>, Vec<i64>), TelemetryStoreError> {
    let mut repos = Vec::with_capacity(keys.len());
    let mut numbers = Vec::with_capacity(keys.len());
    for (repo, number) in keys {
        repos.push(repo.clone());
        numbers.push(u64_to_i64(*number, "issue_number")?);
    }
    Ok((repos, numbers))
}

fn webhook_error(err: impl fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("PostgreSQL webhook delivery: {err}"))
}

fn merge_ci_error(err: impl fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("merge CI: {err}"))
}

async fn enqueue_merge_ci(
    tx: &mut Transaction<'_, Postgres>,
    key: &MergeKey,
) -> Result<(), TelemetryStoreError> {
    query("INSERT INTO merge_ci (repo, pr_number) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(&key.repo)
        .bind(u64_to_i64(key.pr_number, "pr_number")?)
        .execute(&mut **tx)
        .await
        .map_err(merge_ci_error)?;
    Ok(())
}

impl TelemetryStore for PostgresTelemetryStore {
    fn backend_name(&self) -> &'static str {
        "postgres"
    }

    fn schema_version(&self) -> BoxFuture<'_, Result<u32, TelemetryStoreError>> {
        Box::pin(async move {
            let row = sqlx_core::query::query(
                "SELECT COALESCE(MAX(version), 0) AS version FROM schema_migrations",
            )
            .fetch_one(&self.pool)
            .await
            .map_err(|e| {
                TelemetryStoreError::Query(format!("failed to query schema_version: {e}"))
            })?;
            let version: i32 = row.try_get("version").map_err(|e| {
                TelemetryStoreError::Query(format!("failed to decode schema_version: {e}"))
            })?;
            u32::try_from(version).map_err(|_| {
                TelemetryStoreError::Query(format!("negative schema_version: {version}"))
            })
        })
    }

    fn active_evidence<'a>(
        &'a self,
        scope: &'a fabrica_core::active_throughput::ActiveScope,
    ) -> BoxFuture<'a, Result<fabrica_core::active_throughput::ActiveEvidence, TelemetryStoreError>>
    {
        Box::pin(crate::active::read(&self.pool, scope))
    }

    fn quality_evidence<'a>(
        &'a self,
        scope: &'a fabrica_core::active_throughput::ActiveScope,
        model: Option<&'a str>,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<QualityContributor>, TelemetryStoreError>> {
        Box::pin(async move {
            let limit = i64::try_from(fabrica_core::telemetry_api::MAX_TOPOLOGY_UNITS + 1)
                .map_err(merge_ci_error)?;
            query(
                "SELECT * FROM quality_deliveries
                 WHERE (merged_at IS NULL OR (merged_at >= $1 AND merged_at < $2))
                   AND ($3::text IS NULL OR repo = $3) AND ($4::text IS NULL OR author = $4)
                   AND ($5::text IS NULL OR model = $5) LIMIT $6",
            )
            .bind(scope.from)
            .bind(scope.to)
            .bind(&scope.repo)
            .bind(&scope.agent)
            .bind(model)
            .bind(limit)
            .try_map(move |row| {
                let number = |v: i64| {
                    u64::try_from(v).map_err(|e| sqlx_core::error::Error::Decode(Box::new(e)))
                };
                let delivery = QualityEvidence {
                    key: MergeKey {
                        repo: row.try_get("repo")?,
                        pr_number: number(row.try_get("pr_number")?)?,
                    },
                    issue_number: row
                        .try_get::<Option<i64>, _>("issue_number")?
                        .map(number)
                        .transpose()?,
                    author: row.try_get("author")?,
                    model: row.try_get("model")?,
                    untracked: row.try_get("untracked")?,
                    merged_at: row.try_get("merged_at")?,
                    sha: row.try_get("sha")?,
                    shared_sha: row.try_get("shared_sha")?,
                    ci: row
                        .try_get::<Option<Json<MergeCi>>, _>("evidence")?
                        .map(|v| v.0),
                    parent: row
                        .try_get::<Option<Json<MergeCi>>, _>("parent")?
                        .map(|v| v.0),
                    regression: row
                        .try_get::<Option<Json<RegressionEvidence>>, _>("regression_evidence")?
                        .map(|v| v.0),
                    reversal: row
                        .try_get::<Option<Json<ReversalEvidence>>, _>("reversal_evidence")?
                        .map(|v| v.0),
                };
                Ok(delivery.observe(now))
            })
            .fetch_all(&self.pool)
            .await
            .map_err(merge_ci_error)
        })
    }

    fn due_merge_ci<'a>(
        &'a self,
        repos: &'a [String],
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<MergeKey>, TelemetryStoreError>> {
        Box::pin(async move {
            let rows = query(
                "SELECT repo, pr_number FROM merge_ci WHERE next_check <= $1
                 AND (cardinality($2::text[]) = 0 OR repo = ANY($2))
                 ORDER BY next_check, pr_number DESC, repo LIMIT $3",
            )
            .bind(now)
            .bind(repos)
            .bind(i64::from(MERGE_CI_BATCH))
            .fetch_all(&self.pool)
            .await
            .map_err(merge_ci_error)?;
            rows.iter()
                .map(|row| {
                    Ok(MergeKey {
                        repo: row.try_get("repo").map_err(merge_ci_error)?,
                        pr_number: crate::query::i64_to_u64(
                            row.try_get("pr_number").map_err(merge_ci_error)?,
                            "pr_number",
                        )?,
                    })
                })
                .collect()
        })
    }

    fn record_merge_ci(
        &self,
        update: MergeCiUpdate,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            query(
                "UPDATE merge_ci SET checked_at = $3, next_check = $4, evidence = $5, ci_at = $6,
                   reversal_evidence = CASE WHEN evidence -> 'delivery' = $5::jsonb -> 'delivery' THEN reversal_evidence END,
                   reversal_checked_at = CASE WHEN evidence -> 'delivery' = $5::jsonb -> 'delivery' THEN reversal_checked_at END,
                   reversal_next_check = CASE WHEN evidence -> 'delivery' = $5::jsonb -> 'delivery'
                     THEN reversal_next_check ELSE 'epoch' END,
                   regression_evidence = CASE WHEN evidence -> 'delivery' = $5::jsonb -> 'delivery' THEN regression_evidence END,
                   regression_checked_at = CASE WHEN evidence -> 'delivery' = $5::jsonb -> 'delivery' THEN regression_checked_at END,
                   regression_next_check = CASE WHEN evidence -> 'delivery' = $5::jsonb -> 'delivery'
                     THEN regression_next_check ELSE 'epoch' END
                   WHERE repo = $1 AND pr_number = $2 AND (checked_at IS NULL OR checked_at < $3)",
            )
            .bind(update.key.repo)
            .bind(u64_to_i64(update.key.pr_number, "pr_number")?)
            .bind(update.checked_at)
            .bind(update.next_check)
            .bind(Json(&update.evidence))
            .bind(update.evidence.delivery.as_ref().map(|m| m.merged_at))
            .execute(&self.pool)
            .await
            .map_err(merge_ci_error)?;
            Ok(())
        })
    }

    fn merge_ci<'a>(
        &'a self,
        key: &'a MergeKey,
    ) -> BoxFuture<'a, Result<Option<MergeCi>, TelemetryStoreError>> {
        Box::pin(async move {
            let row = query("SELECT evidence FROM merge_ci WHERE repo = $1 AND pr_number = $2 AND evidence IS NOT NULL")
                .bind(&key.repo).bind(u64_to_i64(key.pr_number, "pr_number")?)
                .fetch_optional(&self.pool).await.map_err(merge_ci_error)?;
            row.map(|r| r.try_get::<Json<MergeCi>, _>("evidence").map(|v| v.0))
                .transpose()
                .map_err(merge_ci_error)
        })
    }

    fn due_regressions<'a>(
        &'a self,
        repos: &'a [String],
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<VerifiedMerge>, TelemetryStoreError>> {
        Box::pin(async move {
            query(
                "SELECT evidence -> 'delivery' FROM merge_ci
                 WHERE ci_at IS NOT NULL AND regression_next_check <= $1
                 AND (cardinality($2::text[]) = 0 OR repo = ANY($2))
                 ORDER BY regression_next_check, pr_number DESC, repo LIMIT $3",
            )
            .bind(now)
            .bind(repos)
            .bind(i64::from(REGRESSION_BATCH))
            .fetch_all(&self.pool)
            .await
            .map_err(merge_ci_error)?
            .iter()
            .map(|row| {
                row.try_get::<Json<VerifiedMerge>, _>(0)
                    .map(|v| v.0)
                    .map_err(merge_ci_error)
            })
            .collect()
        })
    }

    fn record_regressions(
        &self,
        update: RegressionUpdate,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let key = &update.evidence.delivery.key;
            query(
                "UPDATE merge_ci SET regression_checked_at = $3, regression_next_check = $4, regression_evidence = $5
                 WHERE repo = $1 AND pr_number = $2 AND evidence -> 'delivery' = $5::jsonb -> 'delivery'
                 AND (regression_checked_at IS NULL OR regression_checked_at < $3)",
            )
            .bind(&key.repo)
            .bind(u64_to_i64(key.pr_number, "pr_number")?)
            .bind(update.checked_at)
            .bind(update.next_check)
            .bind(Json(&update.evidence))
            .execute(&self.pool).await.map_err(merge_ci_error)?;
            Ok(())
        })
    }

    fn regressions<'a>(
        &'a self,
        key: &'a MergeKey,
    ) -> BoxFuture<'a, Result<Option<RegressionEvidence>, TelemetryStoreError>> {
        Box::pin(async move {
            let row = query("SELECT regression_evidence FROM merge_ci WHERE repo = $1 AND pr_number = $2 AND regression_evidence IS NOT NULL")
                .bind(&key.repo).bind(u64_to_i64(key.pr_number, "pr_number")?)
                .fetch_optional(&self.pool).await.map_err(merge_ci_error)?;
            row.map(|r| r.try_get::<Json<RegressionEvidence>, _>(0).map(|v| v.0))
                .transpose()
                .map_err(merge_ci_error)
        })
    }

    fn due_reversals<'a>(
        &'a self,
        repos: &'a [String],
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<VerifiedMerge>, TelemetryStoreError>> {
        Box::pin(async move {
            query(
                "SELECT evidence -> 'delivery' FROM merge_ci
                 WHERE ci_at IS NOT NULL AND reversal_next_check <= $1
                 AND (cardinality($2::text[]) = 0 OR repo = ANY($2))
                 ORDER BY reversal_next_check, pr_number DESC, repo LIMIT $3",
            )
            .bind(now)
            .bind(repos)
            .bind(i64::from(REVERSAL_BATCH))
            .fetch_all(&self.pool)
            .await
            .map_err(merge_ci_error)?
            .iter()
            .map(|row| {
                row.try_get::<Json<VerifiedMerge>, _>(0)
                    .map(|v| v.0)
                    .map_err(merge_ci_error)
            })
            .collect()
        })
    }

    fn record_reversals(
        &self,
        update: ReversalUpdate,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let key = &update.evidence.delivery.key;
            query(
                "UPDATE merge_ci SET reversal_checked_at = $3, reversal_next_check = $4, reversal_evidence = $5
                 WHERE repo = $1 AND pr_number = $2 AND evidence -> 'delivery' = $5::jsonb -> 'delivery'
                 AND (reversal_checked_at IS NULL OR reversal_checked_at < $3)",
            )
            .bind(&key.repo)
            .bind(u64_to_i64(key.pr_number, "pr_number")?)
            .bind(update.checked_at)
            .bind(update.next_check)
            .bind(Json(&update.evidence))
            .execute(&self.pool).await.map_err(merge_ci_error)?;
            Ok(())
        })
    }

    fn reversals<'a>(
        &'a self,
        key: &'a MergeKey,
    ) -> BoxFuture<'a, Result<Option<ReversalEvidence>, TelemetryStoreError>> {
        Box::pin(async move {
            let row = query("SELECT reversal_evidence FROM merge_ci WHERE repo = $1 AND pr_number = $2 AND reversal_evidence IS NOT NULL")
                .bind(&key.repo).bind(u64_to_i64(key.pr_number, "pr_number")?)
                .fetch_optional(&self.pool).await.map_err(merge_ci_error)?;
            row.map(|r| r.try_get::<Json<ReversalEvidence>, _>(0).map(|v| v.0))
                .transpose()
                .map_err(merge_ci_error)
        })
    }

    fn ingest_events<'a>(
        &'a self,
        events: &'a [LogRecord],
    ) -> BoxFuture<'a, Result<IngestEventsOutcome, TelemetryStoreError>> {
        Box::pin(async move {
            if events.is_empty() {
                return Ok(IngestEventsOutcome {
                    projections_applied: true,
                    ..IngestEventsOutcome::default()
                });
            }

            let mut tx = self.pool.begin().await.map_err(|e| {
                TelemetryStoreError::Query(format!("failed to begin ingest_events tx: {e}"))
            })?;

            acquire_ingest_seq_lock(&mut tx).await?;
            for repo in events
                .iter()
                .filter(|e| fabrica_core::escalations::affects_escalations(&e.event))
                .map(|e| &e.repo)
                .collect::<BTreeSet<_>>()
            {
                crate::escalations::lock(&mut tx, repo).await?;
            }

            let mut response = IngestResponse::default();
            let mut accepted_event_ids = Vec::new();
            let mut accepted_event_seqs = Vec::new();
            let mut fleet_records: Vec<(&LogRecord, i64)> = Vec::new();

            for record in events {
                if record.event_id.trim().is_empty()
                    || record.event.trim().is_empty()
                    || record.telemetry_schema_version != TELEMETRY_SCHEMA_VERSION
                {
                    response.rejected += 1;
                    continue;
                }

                let schema_ver =
                    u32_to_i32(record.telemetry_schema_version, "telemetry_schema_version")?;
                let issue_number = record
                    .issue_number
                    .map(|n| u64_to_i64(n, "issue_number"))
                    .transpose()?;
                let pr_number = record
                    .pr_number
                    .map(|n| u64_to_i64(n, "pr_number"))
                    .transpose()?;
                let fields_json = Value::Object(record.fields.clone());
                let unit = TopologyEventUnit::from_record(record);

                let inserted = sqlx_core::query::query(
                    "INSERT INTO telemetry_events (
                        event_id, telemetry_schema_version, ts, level, event, agent, repo,
                        run_id, workflow, stage, issue_number, issue_trace_id, pr_number,
                        base_sha, head_sha, merge_commit_sha, copilot_session_id, fields_json, workflow_run_id
                     ) VALUES (
                        $1, $2, $3, $4, $5, $6, $7,
                        $8, $9, $10, $11, $12, $13,
                        $14, $15, $16, $17, $18, $19
                     )
                     ON CONFLICT (event_id) DO NOTHING
                     RETURNING seq",
                )
                .bind(&record.event_id)
                .bind(schema_ver)
                .bind(record.ts)
                .bind(log_level_as_str(record.level))
                .bind(&record.event)
                .bind(&record.agent)
                .bind(&record.repo)
                .bind(&record.run_id)
                .bind(record.workflow.as_str())
                .bind(record.stage.as_ref().map(StageId::as_str))
                .bind(issue_number)
                .bind(&record.issue_trace_id)
                .bind(pr_number)
                .bind(&record.base_sha)
                .bind(&record.head_sha)
                .bind(&record.merge_commit_sha)
                .bind(&record.copilot_session_id)
                .bind(fields_json)
                .bind(unit.and_then(TopologyEventUnit::workflow_run_id))
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| {
                    TelemetryStoreError::Query(format!("failed to insert telemetry_events: {e}"))
                })?;

                let Some(row) = inserted else {
                    response.duplicates += 1;
                    continue;
                };

                let seq: i64 = row.try_get("seq").map_err(|e| {
                    TelemetryStoreError::Query(format!("failed reading telemetry_events.seq: {e}"))
                })?;

                response.accepted += 1;
                accepted_event_ids.push(record.event_id.clone());
                accepted_event_seqs.push((record.event_id.clone(), seq));
                crate::active::project(&mut tx, seq, record).await?;
                if let Some(key) = MergeKey::from_record(record) {
                    enqueue_merge_ci(&mut tx, &key).await?;
                }
                if fabrica_core::escalations::affects_escalations(&record.event) {
                    crate::escalations::on_event(&mut tx, record, issue_number, pr_number).await?;
                }
                if let Some(unit) = unit {
                    topology::index_event(&mut tx, record, unit).await?;
                }

                if matches!(
                    record.event.as_str(),
                    events::RUNNER_HEARTBEAT | events::RUNNER_STOPPED
                ) && !record.repo.trim().is_empty()
                    && !record.agent.trim().is_empty()
                {
                    fleet_records.push((record, seq));
                }
                if let Some(participant) = extract_issue_participant(record) {
                    upsert_participant_tx(&mut tx, &participant).await?;
                }
                if let Some(baseline) = extract_execution_baseline(record) {
                    insert_baseline_tx(&mut tx, &baseline).await?;
                }
            }

            let updated_fleet_states = project_fleet_batch_tx(&mut tx, &fleet_records).await?;

            tx.commit().await.map_err(|e| {
                TelemetryStoreError::Query(format!("failed to commit ingest_events tx: {e}"))
            })?;

            Ok(IngestEventsOutcome {
                response,
                accepted_event_ids,
                accepted_event_seqs,
                projections_applied: true,
                updated_fleet_states,
            })
        })
    }

    fn ingest_metrics<'a>(
        &'a self,
        metrics: &'a [MetricRecord],
    ) -> BoxFuture<'a, Result<IngestResponse, TelemetryStoreError>> {
        Box::pin(async move {
            if metrics.is_empty() {
                return Ok(IngestResponse::default());
            }

            let mut tx = self.pool.begin().await.map_err(|e| {
                TelemetryStoreError::Query(format!("failed to begin ingest_metrics tx: {e}"))
            })?;

            let mut response = IngestResponse::default();

            for metric in metrics {
                if metric.event_id.trim().is_empty()
                    || metric.name.trim().is_empty()
                    || !metric.value.is_finite()
                    || metric.telemetry_schema_version != TELEMETRY_SCHEMA_VERSION
                {
                    response.rejected += 1;
                    continue;
                }

                let schema_ver =
                    u32_to_i32(metric.telemetry_schema_version, "telemetry_schema_version")?;
                let repo = metric.labels.get("repo").map_or("", String::as_str);
                let agent = metric.labels.get("agent").map_or("", String::as_str);
                let labels_json = serde_json::to_value(&metric.labels).map_err(|e| {
                    TelemetryStoreError::Validation(format!(
                        "failed to serialize metric labels: {e}"
                    ))
                })?;

                let result = sqlx_core::query::query(
                    "INSERT INTO telemetry_metrics (
                        metric_id, telemetry_schema_version, name, kind, value, ts,
                        repo, agent, labels_json
                     ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                     ON CONFLICT (metric_id) DO NOTHING",
                )
                .bind(&metric.event_id)
                .bind(schema_ver)
                .bind(&metric.name)
                .bind(metric_kind_as_str(metric.kind))
                .bind(metric.value)
                .bind(metric.ts)
                .bind(repo)
                .bind(agent)
                .bind(labels_json)
                .execute(&mut *tx)
                .await
                .map_err(|e| {
                    TelemetryStoreError::Query(format!("failed to insert telemetry_metrics: {e}"))
                })?;

                if result.rows_affected() == 0 {
                    response.duplicates += 1;
                } else {
                    response.accepted += 1;
                }
            }

            tx.commit().await.map_err(|e| {
                TelemetryStoreError::Query(format!("failed to commit ingest_metrics tx: {e}"))
            })?;

            Ok(response)
        })
    }

    fn insert_webhook(
        &self,
        delivery: WebhookDelivery,
    ) -> BoxFuture<'_, Result<WebhookInsert, TelemetryStoreError>> {
        Box::pin(async move {
            let result = query(
                "INSERT INTO github_webhook_deliveries (app_id, delivery_id, received_at, receipt_json)
                 VALUES ($1, $2::text::uuid, $3, $4) ON CONFLICT (app_id, delivery_id) DO NOTHING",
            )
            .bind(delivery.key.app_id.to_string())
            .bind(delivery.key.delivery_id.to_string())
            .bind(delivery.received_at)
            .bind(Json(delivery.receipt))
            .execute(&self.pool).await.map_err(webhook_error)?;
            Ok(if result.rows_affected() == 1 {
                WebhookInsert::Inserted
            } else {
                WebhookInsert::Duplicate
            })
        })
    }

    fn pending_webhooks(
        &self,
        retry_before: DateTime<Utc>,
        limit: u32,
    ) -> BoxFuture<'_, Result<Vec<PendingWebhook>, TelemetryStoreError>> {
        Box::pin(async move {
            let rows = query(
                "SELECT app_id, delivery_id::text AS delivery_uuid, received_at, receipt_json, attempts, last_attempt_at
                 FROM github_webhook_deliveries WHERE completed_at IS NULL
                   AND (last_attempt_at IS NULL OR last_attempt_at < $1)
                 ORDER BY received_at, length(app_id), app_id, delivery_id LIMIT $2",
            )
            .bind(retry_before)
            .bind(i64::from(limit.min(MAX_PENDING_WEBHOOKS)))
            .fetch_all(&self.pool).await.map_err(webhook_error)?;
            rows.iter()
                .map(|row| {
                    let key = WebhookDeliveryKey {
                        app_id: row
                            .try_get::<&str, _>("app_id")
                            .map_err(webhook_error)?
                            .parse()
                            .map_err(webhook_error)?,
                        delivery_id: row
                            .try_get::<&str, _>("delivery_uuid")
                            .map_err(webhook_error)?
                            .parse()
                            .map_err(webhook_error)?,
                    };
                    let Json(receipt) = row
                        .try_get("receipt_json")
                        .map_err(|_| webhook_error("invalid normalized receipt"))?;
                    Ok(PendingWebhook {
                        delivery: WebhookDelivery {
                            key,
                            received_at: row.try_get("received_at").map_err(webhook_error)?,
                            receipt,
                        },
                        attempts: u32::try_from(
                            row.try_get::<i64, _>("attempts").map_err(webhook_error)?,
                        )
                        .map_err(webhook_error)?,
                        last_attempt_at: row.try_get("last_attempt_at").map_err(webhook_error)?,
                    })
                })
                .collect()
        })
    }

    fn checkpoint_github_sweep<'a>(
        &'a self,
        repo: &'a str,
        checkpoint: GitHubSweepCheckpoint,
    ) -> BoxFuture<'a, Result<GitHubSweepCheckpoint, TelemetryStoreError>> {
        Box::pin(async move {
            let error = |e| TelemetryStoreError::Query(format!("GitHub sweep checkpoint: {e}"));
            let row = query(
                "INSERT INTO github_sweeps (repo, since_at, last_synced_at) VALUES ($1, $2, $3)
                 ON CONFLICT (repo) DO UPDATE SET
                   since_at = CASE WHEN excluded.last_synced_at > COALESCE(github_sweeps.last_synced_at, '-infinity')
                                   THEN excluded.since_at ELSE github_sweeps.since_at END,
                   last_synced_at = GREATEST(excluded.last_synced_at, github_sweeps.last_synced_at)
                 RETURNING since_at, last_synced_at",
            )
            .bind(repo)
            .bind(checkpoint.since)
            .bind(checkpoint.last_synced_at)
            .fetch_one(&self.pool)
            .await
            .map_err(error)?;
            Ok(GitHubSweepCheckpoint {
                since: row.try_get("since_at").map_err(error)?,
                last_synced_at: row.try_get("last_synced_at").map_err(error)?,
            })
        })
    }

    fn oldest_pending_webhook(
        &self,
    ) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, TelemetryStoreError>> {
        Box::pin(async move {
            query(
                "SELECT MIN(received_at) FROM github_webhook_deliveries WHERE completed_at IS NULL",
            )
            .fetch_one(&self.pool)
            .await
            .map_err(webhook_error)?
            .try_get(0)
            .map_err(webhook_error)
        })
    }

    fn record_webhook_attempt(
        &self,
        key: WebhookDeliveryKey,
        attempted_at: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let result = query(
                "UPDATE github_webhook_deliveries SET attempts = attempts + 1, last_attempt_at = $3
                 WHERE app_id = $1 AND delivery_id = $2::text::uuid AND completed_at IS NULL
                   AND (last_attempt_at IS NULL OR last_attempt_at < $3)",
            )
            .bind(key.app_id.to_string())
            .bind(key.delivery_id.to_string())
            .bind(attempted_at)
            .execute(&self.pool)
            .await
            .map_err(webhook_error)?;
            if result.rows_affected() != 1 {
                return Err(webhook_error("attempt not recorded"));
            }
            Ok(())
        })
    }

    fn complete_webhook(
        &self,
        key: WebhookDeliveryKey,
        attempted_at: DateTime<Utc>,
        completed_at: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let result = query(
                "UPDATE github_webhook_deliveries SET completed_at = $4, receipt_json = NULL
                 WHERE app_id = $1 AND delivery_id = $2::text::uuid AND last_attempt_at = $3 AND completed_at IS NULL",
            )
            .bind(key.app_id.to_string())
            .bind(key.delivery_id.to_string())
            .bind(attempted_at)
            .bind(completed_at)
            .execute(&self.pool).await.map_err(webhook_error)?;
            if result.rows_affected() != 1 {
                return Err(webhook_error("attempt no longer pending"));
            }
            Ok(())
        })
    }

    fn expire_webhooks(
        &self,
        completed_before: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<usize, TelemetryStoreError>> {
        Box::pin(async move {
            let result = query("DELETE FROM github_webhook_deliveries WHERE completed_at < $1")
                .bind(completed_before)
                .execute(&self.pool)
                .await
                .map_err(webhook_error)?;
            usize::try_from(result.rows_affected()).map_err(webhook_error)
        })
    }

    fn pending_timeline_repairs<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BTreeSet<GitHubTimelineTarget>, TelemetryStoreError>> {
        Box::pin(async move {
            let rows = query(
                "SELECT DISTINCT entity_type, entity_number FROM github_timeline_events
                 WHERE repo = $1 AND provisional",
            )
            .bind(repo)
            .fetch_all(&self.pool)
            .await
            .map_err(webhook_error)?;
            rows.iter()
                .map(|row| {
                    let kind = row.try_get("entity_type").map_err(webhook_error)?;
                    let number = row.try_get("entity_number").map_err(webhook_error)?;
                    GitHubTimelineTarget::from_entity(
                        kind,
                        crate::query::i64_to_u64(number, "entity_number")?,
                    )
                })
                .collect()
        })
    }

    fn timeline_repair_batch(
        &self,
        after: Option<TimelineRepairKey>,
        limit: u32,
    ) -> BoxFuture<'_, Result<Vec<TimelineRepairKey>, TelemetryStoreError>> {
        Box::pin(async move {
            let (repo, target) = after.unwrap_or((String::new(), GitHubTimelineTarget::Issue(0)));
            let rows = query(
                "SELECT repo, entity_type, entity_number FROM github_timeline_repairs
                 WHERE (repo, entity_type, entity_number) > ($1, $2, $3)
                 ORDER BY repo, entity_type, entity_number LIMIT $4",
            )
            .bind(repo)
            .bind(target.entity_type())
            .bind(u64_to_i64(target.number(), "entity_number")?)
            .bind(i64::from(limit.min(MAX_PENDING_WEBHOOKS)))
            .fetch_all(&self.pool)
            .await
            .map_err(webhook_error)?;
            rows.iter()
                .map(|row| {
                    let repo = row.try_get("repo").map_err(webhook_error)?;
                    let kind = row.try_get("entity_type").map_err(webhook_error)?;
                    let number = row.try_get("entity_number").map_err(webhook_error)?;
                    let n = crate::query::i64_to_u64(number, "entity_number")?;
                    Ok((repo, GitHubTimelineTarget::from_entity(kind, n)?))
                })
                .collect()
        })
    }

    fn set_timeline_repair<'a>(
        &'a self,
        repo: &'a str,
        target: GitHubTimelineTarget,
        pending: bool,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let sql = if pending {
                SCHEDULE_REPAIR
            } else {
                "DELETE FROM github_timeline_repairs WHERE repo = $1 AND entity_type = $2 AND entity_number = $3"
            };
            query(sql)
                .bind(repo)
                .bind(target.entity_type())
                .bind(u64_to_i64(target.number(), "entity_number")?)
                .execute(&self.pool)
                .await
                .map_err(webhook_error)?;
            Ok(())
        })
    }

    fn apply_github_timeline(
        &self,
        batch: GitHubTimelineBatch,
    ) -> BoxFuture<'_, Result<usize, TelemetryStoreError>> {
        Box::pin(async move {
            let events = &batch.events;
            let coverage = batch.replacement_coverage()?;
            if events.is_empty() && coverage.is_none() {
                return Ok(0);
            }

            let mut tx = self.pool.begin().await.map_err(|e| {
                TelemetryStoreError::Query(format!(
                    "failed to begin upsert_github_timeline_events tx: {e}"
                ))
            })?;

            for repo in events
                .iter()
                .map(|e| &e.repo)
                .chain(coverage.map(|c| &c.repo))
                .collect::<BTreeSet<_>>()
            {
                crate::escalations::lock(&mut tx, repo).await?;
            }
            let mut affected = BTreeSet::new();
            if let Some(coverage) = coverage {
                let number = u64_to_i64(coverage.target.number(), "entity_number")?;
                let removed = query(
                    "DELETE FROM github_timeline_events
                     WHERE repo = $1 AND entity_type = $2 AND entity_number = $3
                       AND provisional AND occurred_at < $4",
                )
                .bind(&coverage.repo)
                .bind(coverage.target.entity_type())
                .bind(number)
                .bind(coverage.before)
                .execute(&mut *tx)
                .await
                .map_err(webhook_error)?;
                if removed.rows_affected() > 0 {
                    affected.insert((&coverage.repo, number, None));
                }
            }
            for ev in events {
                let entity_number = u64_to_i64(ev.entity_number, "entity_number")?;
                let pr_number = ev
                    .pr_number
                    .map(|n| u64_to_i64(n, "pr_number"))
                    .transpose()?;

                if let Some(link) = batch.legacy_links.get(&ev.github_event_id) {
                    let source = u64_to_i64(link.source_pr, "pr_number")?;
                    let removed = sqlx_core::query::query(
                        "DELETE FROM github_timeline_events
                         WHERE repo = $1 AND entity_type = $2 AND entity_number = $3
                           AND github_event_id = $4 AND event_type = 'connected'
                           AND occurred_at = $5 AND actor IS NOT DISTINCT FROM $6 AND pr_number = $7
                           AND label_name IS NOT DISTINCT FROM $8
                           AND merge_commit_sha IS NOT DISTINCT FROM $9
                           AND state_reason IS NOT DISTINCT FROM $10",
                    )
                    .bind(&ev.repo)
                    .bind(&ev.entity_type)
                    .bind(entity_number)
                    .bind(&link.github_event_id)
                    .bind(ev.occurred_at)
                    .bind(&ev.actor)
                    .bind(source)
                    .bind(&ev.label_name)
                    .bind(&ev.merge_commit_sha)
                    .bind(&ev.state_reason)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| {
                        TelemetryStoreError::Query(format!(
                            "failed retiring legacy timeline connection: {e}"
                        ))
                    })?;
                    if removed.rows_affected() > 0 {
                        affected.insert((&ev.repo, entity_number, Some(source)));
                    }
                }

                sqlx_core::query::query(
                    "INSERT INTO github_timeline_events (
                        repo, entity_type, entity_number, github_event_id, event_type,
                        actor, label_name, pr_number, merge_commit_sha, state_reason, occurred_at, provisional
                     ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
                     ON CONFLICT (repo, entity_type, entity_number, github_event_id) DO UPDATE SET
                        event_type = EXCLUDED.event_type,
                        actor = EXCLUDED.actor,
                        label_name = EXCLUDED.label_name,
                        pr_number = EXCLUDED.pr_number,
                        merge_commit_sha = EXCLUDED.merge_commit_sha,
                        state_reason = EXCLUDED.state_reason,
                        occurred_at = EXCLUDED.occurred_at,
                        provisional = EXCLUDED.provisional",
                )
                .bind(&ev.repo)
                .bind(&ev.entity_type)
                .bind(entity_number)
                .bind(&ev.github_event_id)
                .bind(&ev.event_type)
                .bind(&ev.actor)
                .bind(&ev.label_name)
                .bind(pr_number)
                .bind(&ev.merge_commit_sha)
                .bind(&ev.state_reason)
                .bind(ev.occurred_at)
                .bind(ev.is_provisional())
                .execute(&mut *tx)
                .await
                .map_err(|e| {
                    TelemetryStoreError::Query(format!(
                        "failed to upsert github_timeline_events: {e}"
                    ))
                })?;
                if fabrica_core::active_throughput::snapshot_pr(ev).is_some() {
                    query(
                        "INSERT INTO delivery_snapshots (repo, pr_number, merged_at, actor, sha)
                        VALUES ($1, $2, $3, $4, $5) ON CONFLICT (repo, pr_number) DO UPDATE SET
                        merged_at = excluded.merged_at, actor = excluded.actor, sha = excluded.sha",
                    )
                    .bind(&ev.repo)
                    .bind(pr_number)
                    .bind(ev.occurred_at)
                    .bind(&ev.actor)
                    .bind(&ev.merge_commit_sha)
                    .execute(&mut *tx)
                    .await
                    .map_err(merge_ci_error)?;
                }
                if ev.is_provisional() {
                    query(SCHEDULE_REPAIR)
                        .bind(&ev.repo)
                        .bind(&ev.entity_type)
                        .bind(entity_number)
                        .execute(&mut *tx)
                        .await
                        .map_err(webhook_error)?;
                }
                affected.insert((&ev.repo, entity_number, pr_number));
            }
            for (repo, number, pr) in affected {
                crate::escalations::refresh(&mut tx, repo, Some(number), pr).await?;
            }

            tx.commit().await.map_err(|e| {
                TelemetryStoreError::Query(format!(
                    "failed to commit upsert_github_timeline_events tx: {e}"
                ))
            })?;

            Ok(events.len())
        })
    }

    fn get_fleet_state<'a>(
        &'a self,
        repo: &'a str,
        agent: &'a str,
    ) -> BoxFuture<'a, Result<Option<AgentFleetStateRecord>, TelemetryStoreError>> {
        Box::pin(async move {
            let sql = format!("{AGENT_FLEET_STATE_SELECT} WHERE repo = $1 AND agent = $2");
            let row = sqlx_core::query::query(&sql)
                .bind(repo)
                .bind(agent)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| {
                    TelemetryStoreError::Query(format!("failed to get_fleet_state: {e}"))
                })?;

            row.as_ref().map(row_to_fleet_state).transpose()
        })
    }

    fn upsert_fleet_state<'a>(
        &'a self,
        state: &'a AgentFleetStateRecord,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
        Box::pin(async move { upsert_fleet_state_exec(&self.pool, state).await })
    }

    fn list_fleet_escalations<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<fabrica_core::escalations::FleetEscalations, TelemetryStoreError>>
    {
        Box::pin(crate::escalations::list(&self.pool, repo, agent))
    }

    fn page_fleet_escalations(
        &self,
        query: fabrica_core::escalations::FleetEscalationQuery,
    ) -> BoxFuture<'_, Result<fabrica_core::escalations::FleetEscalationPage, TelemetryStoreError>>
    {
        Box::pin(crate::escalations::page(&self.pool, query))
    }

    fn list_fleet_agents<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<AgentFleetStateRecord>, TelemetryStoreError>> {
        Box::pin(async move {
            let mut qb = build_list_fleet_agents_query(repo, agent);
            let rows = qb.build().fetch_all(&self.pool).await.map_err(|e| {
                TelemetryStoreError::Query(format!("failed to list_fleet_agents: {e}"))
            })?;
            rows.iter().map(row_to_fleet_state).collect()
        })
    }

    fn latest_event_seq(&self) -> BoxFuture<'_, Result<i64, TelemetryStoreError>> {
        Box::pin(async move {
            let row = sqlx_core::query::query(
                "SELECT COALESCE(MAX(seq), 0)::BIGINT AS latest_seq FROM telemetry_events",
            )
            .fetch_one(&self.pool)
            .await
            .map_err(|e| {
                TelemetryStoreError::Query(format!("failed to query latest_event_seq: {e}"))
            })?;
            row.try_get::<i64, _>("latest_seq").map_err(|e| {
                TelemetryStoreError::Query(format!("failed to decode latest_event_seq: {e}"))
            })
        })
    }

    fn list_events_after_seq<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
        after_seq: i64,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            if limit == 0 {
                return Ok(Vec::new());
            }
            let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
            let mut qb = build_list_events_after_seq_query(repo, agent, after_seq, limit_i64);
            let rows = qb.build().fetch_all(&self.pool).await.map_err(|e| {
                TelemetryStoreError::Query(format!("failed to list_events_after_seq: {e}"))
            })?;
            rows.iter().map(row_to_stored_event).collect()
        })
    }

    fn list_agent_events<'a>(
        &'a self,
        query: &'a TimeRangeQuery,
        pagination: &'a PaginationQuery,
    ) -> BoxFuture<'a, Result<EventsPageResponse, TelemetryStoreError>> {
        Box::pin(async move {
            let limit = normalize_page_limit(pagination.limit);
            let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
            let cursor = decode_events_cursor(pagination)?;

            let mut qb = build_list_agent_events_query(query, cursor.as_ref(), fetch_limit);
            let rows = qb.build().fetch_all(&self.pool).await.map_err(|e| {
                TelemetryStoreError::Query(format!("failed to list_agent_events: {e}"))
            })?;

            let mut events: Vec<StoredTelemetryEvent> = rows
                .iter()
                .map(row_to_stored_event)
                .collect::<Result<_, _>>()?;
            let has_more = events.len() > limit;
            if has_more {
                events.truncate(limit);
            }
            let next_cursor = if has_more {
                events.last().map(|last| {
                    EventsCursor {
                        ts: last.record.ts,
                        seq: last.seq,
                    }
                    .encode()
                })
            } else {
                None
            };

            Ok(EventsPageResponse {
                events,
                next_cursor,
            })
        })
    }

    fn get_issue_events<'a>(
        &'a self,
        repo: &'a str,
        issue_trace_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            let rows = sqlx_core::query::query(
                "SELECT seq, event_id, telemetry_schema_version, ts, level, event, agent, repo, \
                 run_id, workflow, stage, issue_number, issue_trace_id, pr_number, base_sha, head_sha, \
                 merge_commit_sha, copilot_session_id, fields_json \
                 FROM telemetry_events \
                 WHERE repo = $1 AND issue_trace_id = $2 \
                 ORDER BY ts ASC, seq ASC",
            )
            .bind(repo)
            .bind(issue_trace_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| TelemetryStoreError::Query(format!("failed to get_issue_events: {e}")))?;

            rows.iter().map(row_to_stored_event).collect()
        })
    }

    fn get_workflow_run_events<'a>(
        &'a self,
        repo: &'a str,
        workflow: &'a WorkflowId,
        workflow_run_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            let sql = format!(
                "{} WHERE repo = $1 AND workflow = $2 AND workflow_run_id = $3 ORDER BY ts, seq",
                crate::query::TELEMETRY_EVENT_SELECT
            );
            let rows = sqlx_core::query::query(&sql)
                .bind(repo)
                .bind(workflow.as_str())
                .bind(workflow_run_id)
                .fetch_all(&self.pool)
                .await
                .map_err(topology::db_error)?;
            rows.iter().map(row_to_stored_event).collect()
        })
    }

    fn write_unit_topology_projection<'a>(
        &'a self,
        projection: &'a UnitTopologyProjection,
        lifecycle: Option<&'a IssueLifecycleSummary>,
        mode: TopologyWrite,
    ) -> BoxFuture<'a, Result<bool, TelemetryStoreError>> {
        Box::pin(topology::replace(&self.pool, projection, lifecycle, mode))
    }

    fn list_observed_workflows<'a>(
        &'a self,
        range: &'a TimeRangeQuery,
    ) -> BoxFuture<'a, Result<Vec<ObservedWorkflow>, TelemetryStoreError>> {
        Box::pin(topology::observed(&self.pool, range))
    }

    fn query_topology_projections<'a>(
        &'a self,
        query: &'a TopologyQuery,
        unit_limit: usize,
    ) -> BoxFuture<'a, Result<TopologyProjectionPage, TelemetryStoreError>> {
        Box::pin(topology::page(&self.pool, query, unit_limit))
    }

    fn topology_backfill_batch<'a>(
        &'a self,
        repos: &'a [String],
        after: Option<&'a TopologyBackfillUnit>,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<TopologyBackfillUnit>, TelemetryStoreError>> {
        Box::pin(topology::backfill(&self.pool, repos, after, limit))
    }

    fn get_issue_github_timeline<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Vec<StoredGitHubTimelineEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            let issue_num_i64 = u64_to_i64(issue_number, "issue_number")?;
            let rows = sqlx_core::query::query(
                "SELECT repo, entity_type, entity_number, github_event_id, event_type, \
                 actor, label_name, pr_number, merge_commit_sha, state_reason, occurred_at \
                 FROM github_timeline_events \
                 WHERE repo = $1 AND ( \
                     (entity_type = 'issue' AND entity_number = $2) OR \
                     (entity_type = 'pr' AND github_event_id != 'snapshot:pr:' || entity_number || ':merged' \
                      AND entity_number = ( \
                         SELECT pr_number FROM issue_lifecycles WHERE repo = $1 AND issue_number = $2 \
                     )) \
                 ) \
                 ORDER BY occurred_at ASC, github_event_id COLLATE \"C\" ASC, \
                          entity_type COLLATE \"C\" ASC, entity_number ASC",
            )
            .bind(repo)
            .bind(issue_num_i64)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| {
                TelemetryStoreError::Query(format!("failed to get_issue_github_timeline: {e}"))
            })?;

            rows.iter().map(row_to_github_timeline_event).collect()
        })
    }

    fn list_pr_issue_candidates<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
    ) -> BoxFuture<'a, Result<BTreeSet<u64>, TelemetryStoreError>> {
        Box::pin(async move {
            let rows = query(
                "SELECT issue_number FROM telemetry_events
                 WHERE repo = $1 AND pr_number = $2 AND issue_number > 0
                 UNION
                 SELECT entity_number FROM github_timeline_events
                 WHERE repo = $1 AND pr_number = $2 AND entity_type = 'issue'
                   AND lower(event_type) = 'connected' AND entity_number != $2",
            )
            .bind(repo)
            .bind(u64_to_i64(pr, "pr_number")?)
            .fetch_all(&self.pool)
            .await
            .map_err(webhook_error)?;
            rows.iter()
                .map(|row| {
                    let number = row.try_get("issue_number").map_err(webhook_error)?;
                    crate::query::i64_to_u64(number, "issue_number")
                })
                .collect()
        })
    }

    fn list_github_work_events<'a>(
        &'a self,
        repo: &'a str,
        numbers: &'a [u64],
    ) -> BoxFuture<'a, Result<Vec<StoredGitHubTimelineEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            if numbers.is_empty() {
                return Ok(Vec::new());
            }
            let numbers = numbers
                .iter()
                .map(|&n| u64_to_i64(n, "entity_number"))
                .collect::<Result<Vec<_>, _>>()?;
            let rows = sqlx_core::query::query(
                "SELECT repo, entity_type, entity_number, github_event_id, event_type,
                        actor, label_name, pr_number, merge_commit_sha, state_reason, occurred_at
                 FROM github_timeline_events
                 WHERE repo = $1 AND entity_type IN ('issue', 'pr')
                   AND event_type IN ('labeled', 'unlabeled', 'closed', 'reopened', 'merged', 'reviewed')
                   AND (entity_number = ANY($2) OR (event_type = 'merged' AND pr_number = ANY($2)))",
            )
            .bind(repo)
            .bind(numbers)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| TelemetryStoreError::Query(format!("failed to list_github_work_events: {e}")))?;
            rows.iter().map(row_to_github_timeline_event).collect()
        })
    }

    fn list_issue_lifecycles_scoped<'a>(
        &'a self,
        query: &'a IssuesQuery,
        pagination: &'a PaginationQuery,
        keys: Option<&'a BTreeSet<IssueLifecycleKey>>,
    ) -> BoxFuture<'a, Result<IssuesListResponse, TelemetryStoreError>> {
        Box::pin(async move {
            let limit = normalize_page_limit(pagination.limit);
            let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
            let cursor = query.decode_cursor(pagination, LegacyIssuesCursor::Base64Json)?;

            let key_columns = keys.map(issue_key_columns).transpose()?;
            let mut qb =
                build_list_issue_lifecycles_query(query, cursor.as_ref(), fetch_limit, key_columns);
            let rows = qb.build().fetch_all(&self.pool).await.map_err(|e| {
                TelemetryStoreError::Query(format!("failed to list_issue_lifecycles: {e}"))
            })?;

            let issues: Vec<IssueLifecycleSummary> = rows
                .iter()
                .map(row_to_issue_lifecycle)
                .collect::<Result<_, _>>()?;
            query.finish_page(issues, limit)
        })
    }

    fn activity_spend<'a>(
        &'a self,
        query: &'a fabrica_core::activity_spend::ActivitySpendQuery,
    ) -> BoxFuture<
        'a,
        Result<fabrica_core::activity_spend::ActivitySpendSnapshot, TelemetryStoreError>,
    > {
        Box::pin(crate::activity_spend::read(&self.pool, query))
    }

    fn delivery_costs<'a>(
        &'a self,
        query: &'a fabrica_core::delivery_cost::DeliveryCostQuery,
    ) -> BoxFuture<'a, Result<fabrica_core::delivery_cost::DeliveryCostSnapshot, TelemetryStoreError>>
    {
        Box::pin(crate::delivery_cost::read(&self.pool, query))
    }

    fn requirement_costs<'a>(
        &'a self,
        query: &'a fabrica_core::requirement_cost::RequirementCostQuery,
    ) -> BoxFuture<
        'a,
        Result<fabrica_core::requirement_cost::RequirementCostSnapshot, TelemetryStoreError>,
    > {
        Box::pin(crate::delivery_cost::requirements(&self.pool, query))
    }

    fn list_merged_issue_throughput_records<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
        workflow: Option<&'a WorkflowId>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<MergedIssueThroughputRecord>, TelemetryStoreError>> {
        Box::pin(async move {
            if from > to {
                return Err(TelemetryStoreError::Validation(
                    "`from` must not be later than `to`".to_string(),
                ));
            }
            let mut qb =
                build_list_merged_issue_throughput_records_query(repo, agent, workflow, from, to);
            let rows = qb.build().fetch_all(&self.pool).await.map_err(|e| {
                TelemetryStoreError::Query(format!(
                    "failed to list_merged_issue_throughput_records: {e}"
                ))
            })?;
            rows.iter()
                .map(row_to_merged_issue_throughput_record)
                .collect()
        })
    }

    fn upsert_issue_lifecycle<'a>(
        &'a self,
        summary: &'a IssueLifecycleSummary,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
        Box::pin(async move {
            let mut tx = self.pool.begin().await.map_err(topology::db_error)?;
            crate::escalations::lock(&mut tx, &summary.repo).await?;
            upsert_lifecycle(&mut tx, summary).await?;
            tx.commit().await.map_err(topology::db_error)
        })
    }

    fn upsert_issue_participants<'a>(
        &'a self,
        participants: &'a [IssueParticipantRecord],
    ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
        Box::pin(async move {
            if participants.is_empty() {
                return Ok(0);
            }

            let mut tx = self.pool.begin().await.map_err(|e| {
                TelemetryStoreError::Query(format!(
                    "failed to begin upsert_issue_participants tx: {e}"
                ))
            })?;

            let mut upserted = 0usize;
            for participant in participants {
                upsert_participant_tx(&mut tx, participant).await?;
                upserted += 1;
            }

            tx.commit().await.map_err(|e| {
                TelemetryStoreError::Query(format!(
                    "failed to commit upsert_issue_participants tx: {e}"
                ))
            })?;

            Ok(upserted)
        })
    }

    fn list_issue_participants<'a>(
        &'a self,
        query: &'a TimeRangeQuery,
        role: Option<AgentIssueRole>,
    ) -> BoxFuture<'a, Result<Vec<IssueParticipantRecord>, TelemetryStoreError>> {
        Box::pin(async move {
            let mut qb = build_list_issue_participants_query(query, role);
            let rows = qb.build().fetch_all(&self.pool).await.map_err(|e| {
                TelemetryStoreError::Query(format!("failed to list_issue_participants: {e}"))
            })?;
            rows.iter().map(row_to_issue_participant).collect()
        })
    }

    fn list_issue_authors_for_keys<'a>(
        &'a self,
        keys: &'a BTreeSet<IssueLifecycleKey>,
    ) -> BoxFuture<'a, Result<Vec<IssueParticipantRecord>, TelemetryStoreError>> {
        Box::pin(async move {
            if keys.is_empty() {
                return Ok(Vec::new());
            }
            let (repos, numbers) = issue_key_columns(keys)?;
            let rows = sqlx_core::query::query(
                "SELECT repo, issue_number, issue_trace_id, agent, role, first_seen_at, last_seen_at
                 FROM issue_participants WHERE role = 'author' AND (repo, issue_number) IN
                 (SELECT * FROM UNNEST($1::text[], $2::bigint[]))",
            )
            .bind(repos)
            .bind(numbers)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| TelemetryStoreError::Query(format!("failed to list_issue_authors_for_keys: {e}")))?;
            rows.iter().map(row_to_issue_participant).collect()
        })
    }

    fn insert_execution_baselines<'a>(
        &'a self,
        baselines: &'a [ExecutionBaselineRecord],
    ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
        Box::pin(async move {
            if baselines.is_empty() {
                return Ok(0);
            }

            let mut tx = self.pool.begin().await.map_err(|e| {
                TelemetryStoreError::Query(format!(
                    "failed to begin insert_execution_baselines tx: {e}"
                ))
            })?;

            let mut inserted = 0usize;
            for baseline in baselines {
                if baseline.event_id.trim().is_empty() {
                    return Err(TelemetryStoreError::Validation(
                        "execution baseline event_id must not be empty".to_string(),
                    ));
                }
                if insert_baseline_tx(&mut tx, baseline).await? {
                    inserted += 1;
                }
            }

            tx.commit().await.map_err(|e| {
                TelemetryStoreError::Query(format!(
                    "failed to commit insert_execution_baselines tx: {e}"
                ))
            })?;

            Ok(inserted)
        })
    }

    fn query_execution_baselines<'a>(
        &'a self,
        source: Option<BaselineSourceFilter<'a>>,
        query: &'a TimeRangeQuery,
    ) -> BoxFuture<'a, Result<Vec<ExecutionBaselineRecord>, TelemetryStoreError>> {
        Box::pin(async move {
            let mut qb = build_query_execution_baselines_query(source, query);
            let rows = qb.build().fetch_all(&self.pool).await.map_err(|e| {
                TelemetryStoreError::Query(format!("failed to query_execution_baselines: {e}"))
            })?;
            rows.iter().map(row_to_execution_baseline).collect()
        })
    }

    fn list_events_by_names<'a>(
        &'a self,
        event_names: &'a [&'a str],
        query: &'a TimeRangeQuery,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            if event_names.is_empty() {
                return Ok(Vec::new());
            }
            let mut qb = build_list_events_by_names_query(event_names, query);
            let rows = qb.build().fetch_all(&self.pool).await.map_err(|e| {
                TelemetryStoreError::Query(format!("failed to list_events_by_names: {e}"))
            })?;
            rows.iter().map(row_to_stored_event).collect()
        })
    }

    fn list_events_for_work_items<'a>(
        &'a self,
        event_names: &'a [&'a str],
        work_items: &'a [EventWorkItemFilter],
        to: Option<DateTime<Utc>>,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        Box::pin(async move {
            if event_names.is_empty() || work_items.is_empty() {
                return Ok(Vec::new());
            }
            let deduped: Vec<EventWorkItemFilter> = work_items
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let chunks: Vec<&[EventWorkItemFilter]> =
                deduped.chunks(MAX_WORK_ITEMS_PER_BATCH).collect();
            let multi_chunk = chunks.len() > 1;
            let mut seen_seqs: HashSet<i64> = HashSet::new();
            let mut out = Vec::new();

            for chunk in chunks {
                let mut qb = build_list_events_for_work_items_query(event_names, chunk, to)?;
                let rows = qb.build().fetch_all(&self.pool).await.map_err(|e| {
                    TelemetryStoreError::Query(format!("failed to list_events_for_work_items: {e}"))
                })?;
                for row in &rows {
                    let ev = row_to_stored_event(row)?;
                    if !multi_chunk || seen_seqs.insert(ev.seq) {
                        out.push(ev);
                    }
                }
            }

            if multi_chunk {
                out.sort_by_key(|ev| (ev.record.ts, ev.seq));
            }
            Ok(out)
        })
    }

    fn get_issue_lifecycle<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Option<IssueLifecycleSummary>, TelemetryStoreError>> {
        Box::pin(async move {
            let issue_num_i64 = u64_to_i64(issue_number, "issue_number")?;
            let sql = format!(
                "{} WHERE repo = $1 AND issue_number = $2",
                ISSUE_LIFECYCLE_SELECT.as_str()
            );
            let row = sqlx_core::query::query(&sql)
                .bind(repo)
                .bind(issue_num_i64)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| {
                    TelemetryStoreError::Query(format!("failed to get_issue_lifecycle: {e}"))
                })?;

            row.as_ref().map(row_to_issue_lifecycle).transpose()
        })
    }

    fn get_issue_lifecycles_batch<'a>(
        &'a self,
        keys: &'a [IssueLifecycleKey],
    ) -> BoxFuture<'a, Result<IssueLifecycleMap, TelemetryStoreError>> {
        Box::pin(async move {
            if keys.is_empty() {
                return Ok(BTreeMap::new());
            }
            let deduped: Vec<(String, u64)> = keys
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            for (_, issue_number) in &deduped {
                let _ = u64_to_i64(*issue_number, "issue_number")?;
            }
            let mut out: BTreeMap<(String, u64), IssueLifecycleSummary> = BTreeMap::new();

            for chunk in deduped.chunks(MAX_WORK_ITEMS_PER_BATCH) {
                let mut qb = build_get_issue_lifecycles_batch_query(chunk)?;
                let rows = qb.build().fetch_all(&self.pool).await.map_err(|e| {
                    TelemetryStoreError::Query(format!("failed to get_issue_lifecycles_batch: {e}"))
                })?;
                for row in &rows {
                    let summary = row_to_issue_lifecycle(row)?;
                    out.insert((summary.repo.clone(), summary.issue_number), summary);
                }
            }

            Ok(out)
        })
    }

    fn delete_issue_lifecycle<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<bool, TelemetryStoreError>> {
        Box::pin(async move {
            let issue_num_i64 = u64_to_i64(issue_number, "issue_number")?;
            let mut tx = self.pool.begin().await.map_err(|e| {
                TelemetryStoreError::Query(format!(
                    "failed to begin delete_issue_lifecycle tx: {e}"
                ))
            })?;

            crate::escalations::lock(&mut tx, repo).await?;
            sqlx_core::query::query(
                "DELETE FROM workflow_units WHERE repo = $1 AND issue_number = $2",
            )
            .bind(repo)
            .bind(issue_num_i64)
            .execute(&mut *tx)
            .await
            .map_err(topology::db_error)?;
            let lifecycle_result = sqlx_core::query::query(
                "DELETE FROM issue_lifecycles WHERE repo = $1 AND issue_number = $2",
            )
            .bind(repo)
            .bind(issue_num_i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                TelemetryStoreError::Query(format!(
                    "failed to delete issue_lifecycles in delete_issue_lifecycle: {e}"
                ))
            })?;

            if lifecycle_result.rows_affected() > 0 {
                crate::escalations::refresh(&mut tx, repo, Some(issue_num_i64), None).await?;
            }
            let participant_result = sqlx_core::query::query(
                "DELETE FROM issue_participants WHERE repo = $1 AND issue_number = $2",
            )
            .bind(repo)
            .bind(issue_num_i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                TelemetryStoreError::Query(format!(
                    "failed to delete issue_participants in delete_issue_lifecycle: {e}"
                ))
            })?;

            tx.commit().await.map_err(|e| {
                TelemetryStoreError::Query(format!(
                    "failed to commit delete_issue_lifecycle tx: {e}"
                ))
            })?;

            Ok(lifecycle_result.rows_affected() > 0 || participant_result.rows_affected() > 0)
        })
    }

    fn list_known_repos(&self) -> BoxFuture<'_, Result<Vec<String>, TelemetryStoreError>> {
        Box::pin(async move {
            let rows = sqlx_core::query::query(
                "SELECT repo FROM ( \
                    SELECT DISTINCT repo FROM agent_fleet_state WHERE BTRIM(repo) <> '' \
                    UNION \
                    SELECT DISTINCT repo FROM issue_lifecycles WHERE BTRIM(repo) <> '' \
                    UNION \
                    SELECT DISTINCT repo FROM telemetry_events WHERE BTRIM(repo) <> '' \
                 ) AS known_repos \
                 ORDER BY repo COLLATE \"C\" ASC",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(|e| TelemetryStoreError::Query(format!("failed to list_known_repos: {e}")))?;

            rows.iter()
                .map(|row| {
                    row.try_get::<String, _>("repo").map_err(|e| {
                        TelemetryStoreError::Query(format!(
                            "failed to decode repo in list_known_repos: {e}"
                        ))
                    })
                })
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_store_config_debug_redacts_password() {
        let secret = "pg-debug-secret-4242";
        let config = PostgresStoreConfig::new(format!(
            "postgres://admin:{secret}@db.example.internal:5432/telemetry"
        ));
        let formatted = format!("{config:?}");
        assert!(
            !formatted.contains(secret),
            "PostgresStoreConfig Debug leaked password: {formatted}"
        );
        assert!(
            formatted.contains("postgres://admin:[REDACTED]@db.example.internal:5432/telemetry")
        );
    }

    #[tokio::test]
    async fn postgres_connect_invalid_url_redacts_password() {
        let secret = "pg-connect-secret-8181";
        let config = PostgresStoreConfig::new(format!(
            "postgres://admin:{secret}@db.example.internal:notaport/telemetry"
        ));
        let err = PostgresTelemetryStore::connect(config)
            .await
            .expect_err("malformed port should fail");
        let msg = err.to_string();
        assert!(
            !msg.contains(secret),
            "PostgresTelemetryStore::connect leaked password: {msg}"
        );
    }
}
