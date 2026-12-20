use crate::convert::{
    agent_role_to_str, format_ts, i64_to_u32, i64_to_u64, lifecycle_status_to_str,
    log_level_to_str, metric_kind_to_str, opt_i64_to_u32, opt_i64_to_u64, opt_u64_to_i64,
    parse_opt_ts, parse_ts, str_to_agent_role, str_to_lifecycle_status, str_to_log_level,
    str_to_runner_state, str_to_stage, str_to_workflow, u64_to_i64,
};
use crate::migrations::{current_schema_version, run_migrations};
use crate::projections::{
    insert_baseline_tx, project_execution_baseline, project_fleet_batch, upsert_participant_tx,
};
use crate::topology;
use chrono::{DateTime, Utc};
use fabrica_core::merge_ci::{MERGE_CI_BATCH, MergeCi, MergeCiUpdate, MergeKey, VerifiedMerge};
use fabrica_core::quality::{QualityContributor, QualityEvidence};
use fabrica_core::regression::{REGRESSION_BATCH, RegressionEvidence, RegressionUpdate};
use fabrica_core::reversal::{REVERSAL_BATCH, ReversalEvidence, ReversalUpdate};
use fabrica_core::telemetry::{
    DEFAULT_WORKFLOW, HostProfile, LogRecord, MetricRecord, WorkflowId, events,
};
use fabrica_core::telemetry_api::{
    AgentFleetStateRecord, AgentIssueRole, AgentRoleFilter, BaselineSourceFilter, BoxFuture,
    CI_BASELINE_SOURCES, COMMAND_BASELINE_SOURCES, EventWorkItemFilter, EventsPageResponse,
    ExecutionBaselineRecord, GitHubSweepCheckpoint, GitHubTimelineBatch, GitHubTimelineTarget,
    IngestEventsOutcome, IngestResponse, IssueLifecycleKey, IssueLifecycleMap,
    IssueLifecycleSummary, IssueParticipantRecord, IssuesCursor, IssuesListResponse, IssuesQuery,
    LegacyIssuesCursor, MergedIssueThroughputRecord, ObservedWorkflow, PaginationQuery,
    StoredGitHubTimelineEvent, StoredTelemetryEvent, TelemetryStore, TelemetryStoreError,
    TimeRangeQuery, TimelineRepairKey, TopologyBackfillUnit, TopologyEventUnit,
    TopologyProjectionPage, TopologyQuery, TopologyWrite, UnitTopologyProjection,
    derive_issue_participant, normalize_issue_lifecycle_statuses,
};
use fabrica_core::webhook::{
    MAX_PENDING_WEBHOOKS, PendingWebhook, WebhookDelivery, WebhookDeliveryKey, WebhookInsert,
};
use rusqlite::types::{FromSql, Value as SqlValue};
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde_json::{Map, Value as JsonValue};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

const DEFAULT_PAGE_LIMIT: usize = 50;
const MAX_PAGE_LIMIT: usize = 500;
const MAX_WORK_ITEMS_PER_BATCH: usize = 200;
const SCHEDULE_REPAIR: &str =
    "INSERT INTO github_timeline_repairs (repo, entity_type, entity_number)
    VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING";

const TELEMETRY_EVENT_SELECT: &str = "SELECT seq, event_id, telemetry_schema_version, ts, level, \
    event, agent, repo, run_id, workflow, stage, issue_number, issue_trace_id, pr_number, \
    base_sha, head_sha, merge_commit_sha, copilot_session_id, fields_json \
    FROM telemetry_events";

const AGENT_FLEET_STATE_SELECT: &str = "SELECT repo, agent, run_id, runner_version, revision_json, \
    host_profile_json, reported_state, workflow, stage, stage_started_at, issue_number, \
    issue_trace_id, pr_number, model, active_issue_count, polling_interval_seconds, \
    heartbeat_interval_seconds, max_active_backlog_items, last_error, last_seen_at, stopped_at \
    FROM agent_fleet_state";

const ISSUE_LIFECYCLE_COLUMNS: &[&str] = &[
    "repo",
    "issue_number",
    "issue_trace_id",
    "status",
    "owner_agent",
    "pr_number",
    "issue_created_at",
    "triage_completed_at",
    "first_claimed_at",
    "pr_opened_at",
    "handoff_at",
    "merged_at",
    "closed_at",
    "merged_by",
    "lead_time_ms",
    "cycle_time_ms",
    "pre_claim_triage_wait_ms",
    "pre_claim_backlog_wait_ms",
    "active_agent_execution_ms",
    "remote_ci_wait_ms",
    "peer_review_queue_wait_ms",
    "human_wait_ms",
    "unattributed_gap_ms",
    "rework_ms",
    "rework_active_agent_execution_ms",
    "rework_remote_ci_wait_ms",
    "rework_peer_review_queue_wait_ms",
    "rework_rounds",
    "review_rounds",
    "escalation_count",
    "total_ai_credits",
    "total_input_tokens",
    "total_output_tokens",
    "updated_at",
    "workflow",
    "has_runner_telemetry",
    "pre_claim_human_wait_ms",
    "first_pass_ms",
    "backward_loop_ms",
    "intra_phase_loop_ms",
    "backward_loop_cycles",
    "intra_phase_loop_cycles",
    "loop_summary_json",
    "rework_unavailable",
];

static ISSUE_LIFECYCLE_SELECT: LazyLock<String> =
    LazyLock::new(|| issue_lifecycle_select_sql(None));

fn issue_lifecycle_select_sql(alias: Option<&str>) -> String {
    let mut sql = String::from("SELECT ");
    for (idx, col) in ISSUE_LIFECYCLE_COLUMNS.iter().enumerate() {
        if idx > 0 {
            sql.push_str(", ");
        }
        if let Some(table_alias) = alias {
            sql.push_str(table_alias);
            sql.push('.');
        }
        sql.push_str(col);
    }
    sql.push_str(" FROM issue_lifecycles");
    if let Some(table_alias) = alias {
        sql.push(' ');
        sql.push_str(table_alias);
    }
    sql
}

/// Configuration for opening a [`SqliteTelemetryStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteStoreConfig {
    pub path: PathBuf,
    pub auto_migrate: bool,
}

impl SqliteStoreConfig {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            auto_migrate: true,
        }
    }

    #[must_use]
    pub const fn with_auto_migrate(mut self, auto_migrate: bool) -> Self {
        self.auto_migrate = auto_migrate;
        self
    }
}

/// Active SQLite PRAGMA configuration read back from the connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlitePragmaState {
    pub journal_mode: String,
    pub synchronous: i64,
    pub busy_timeout_ms: i64,
    pub foreign_keys: bool,
}

/// SQLite (WAL) implementation of [`fabrica_core::TelemetryStore`].
#[derive(Clone)]
pub struct SqliteTelemetryStore {
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for SqliteTelemetryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteTelemetryStore")
            .field("backend", &"sqlite")
            .finish()
    }
}

impl SqliteTelemetryStore {
    /// Opens (or creates) a file-backed SQLite telemetry database with WAL pragmas
    /// and applies embedded migrations automatically.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, TelemetryStoreError> {
        Self::open_with_config(&SqliteStoreConfig::new(path.as_ref()))
    }

    /// Opens a file-backed SQLite telemetry database using explicit configuration.
    pub fn open_with_config(config: &SqliteStoreConfig) -> Result<Self, TelemetryStoreError> {
        if let Some(parent) = config.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|err| {
                TelemetryStoreError::Connection(format!(
                    "failed creating sqlite parent directory '{}': {err}",
                    parent.display()
                ))
            })?;
        }

        let mut conn = Connection::open(&config.path).map_err(|err| {
            TelemetryStoreError::Connection(format!(
                "failed opening sqlite database '{}': {err}",
                config.path.display()
            ))
        })?;

        configure_pragmas(&conn)?;

        if config.auto_migrate {
            run_migrations(&mut conn)?;
        }

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Opens an isolated in-memory SQLite telemetry database with migrations applied.
    pub fn open_in_memory() -> Result<Self, TelemetryStoreError> {
        let mut conn = Connection::open_in_memory().map_err(|err| {
            TelemetryStoreError::Connection(format!("failed opening in-memory sqlite db: {err}"))
        })?;
        configure_pragmas(&conn)?;
        run_migrations(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Explicitly runs pending embedded forward-only migrations.
    pub fn run_migrations(&self) -> Result<usize, TelemetryStoreError> {
        let mut conn = self.lock_conn()?;
        run_migrations(&mut conn)
    }

    /// Reads active PRAGMA values (`journal_mode`, `synchronous`, `busy_timeout`, `foreign_keys`).
    pub fn pragma_state(&self) -> Result<SqlitePragmaState, TelemetryStoreError> {
        let conn = self.lock_conn()?;
        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .map_err(|err| {
                TelemetryStoreError::Query(format!("failed reading journal_mode: {err}"))
            })?;
        let synchronous: i64 = conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .map_err(|err| {
                TelemetryStoreError::Query(format!("failed reading synchronous: {err}"))
            })?;
        let busy_timeout_ms: i64 = conn
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .map_err(|err| {
                TelemetryStoreError::Query(format!("failed reading busy_timeout: {err}"))
            })?;
        let foreign_keys: i64 = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .map_err(|err| {
                TelemetryStoreError::Query(format!("failed reading foreign_keys: {err}"))
            })?;

        Ok(SqlitePragmaState {
            journal_mode: journal_mode.to_ascii_lowercase(),
            synchronous,
            busy_timeout_ms,
            foreign_keys: foreign_keys != 0,
        })
    }

    fn lock_conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>, TelemetryStoreError> {
        self.conn.lock().map_err(|err| {
            TelemetryStoreError::Connection(format!("sqlite connection lock poisoned: {err}"))
        })
    }

    async fn with_conn<T, F>(&self, f: F) -> Result<T, TelemetryStoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, TelemetryStoreError> + Send + 'static,
    {
        let conn_arc = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn_arc.lock().map_err(|err| {
                TelemetryStoreError::Connection(format!("sqlite connection lock poisoned: {err}"))
            })?;
            f(&mut guard)
        })
        .await
        .map_err(|err| TelemetryStoreError::Query(format!("sqlite blocking task failed: {err}")))?
    }
}

fn configure_pragmas(conn: &Connection) -> Result<(), TelemetryStoreError> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA foreign_keys = ON;",
    )
    .map_err(|err| {
        TelemetryStoreError::Connection(format!("failed configuring sqlite PRAGMAs: {err}"))
    })
}

fn effective_page_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_PAGE_LIMIT).min(MAX_PAGE_LIMIT)
}

fn get_col<T: FromSql>(row: &Row<'_>, col: &str) -> Result<T, TelemetryStoreError> {
    row.get(col)
        .map_err(|err| TelemetryStoreError::Query(format!("failed reading {col}: {err}")))
}

pub(crate) fn decode_stored_event(
    row: &Row<'_>,
) -> Result<StoredTelemetryEvent, TelemetryStoreError> {
    let seq: i64 = get_col(row, "seq")?;
    let event_id: String = get_col(row, "event_id")?;
    let schema_ver_i64: i64 = get_col(row, "telemetry_schema_version")?;
    let ts_raw: String = get_col(row, "ts")?;
    let level_raw: String = get_col(row, "level")?;
    let event: String = get_col(row, "event")?;
    let agent: String = get_col(row, "agent")?;
    let repo: String = get_col(row, "repo")?;
    let run_id: String = get_col(row, "run_id")?;
    let workflow_raw: String = get_col(row, "workflow")?;
    let stage_raw: Option<String> = get_col(row, "stage")?;
    let issue_number_raw: Option<i64> = get_col(row, "issue_number")?;
    let issue_trace_id: Option<String> = get_col(row, "issue_trace_id")?;
    let pr_number_raw: Option<i64> = get_col(row, "pr_number")?;
    let base_sha: Option<String> = get_col(row, "base_sha")?;
    let head_sha: Option<String> = get_col(row, "head_sha")?;
    let merge_commit_sha: Option<String> = get_col(row, "merge_commit_sha")?;
    let copilot_session_id: Option<String> = get_col(row, "copilot_session_id")?;
    let fields_json: String = get_col(row, "fields_json")?;

    let fields: Map<String, JsonValue> = serde_json::from_str(&fields_json).map_err(|err| {
        TelemetryStoreError::Query(format!("invalid fields_json in telemetry_events: {err}"))
    })?;

    Ok(StoredTelemetryEvent {
        seq,
        record: LogRecord {
            telemetry_schema_version: i64_to_u32(schema_ver_i64, "telemetry_schema_version")?,
            event_id,
            ts: parse_ts(&ts_raw, "ts")?,
            level: str_to_log_level(&level_raw)?,
            event,
            agent,
            repo,
            run_id,
            workflow: str_to_workflow(&workflow_raw)?,
            stage: stage_raw.as_deref().map(str_to_stage).transpose()?,
            issue_number: opt_i64_to_u64(issue_number_raw, "issue_number")?,
            issue_trace_id,
            pr_number: opt_i64_to_u64(pr_number_raw, "pr_number")?,
            base_sha,
            head_sha,
            merge_commit_sha,
            copilot_session_id,
            fields,
        },
    })
}

fn decode_fleet_row(row: &Row<'_>) -> Result<AgentFleetStateRecord, TelemetryStoreError> {
    let repo: String = get_col(row, "repo")?;
    let agent: String = get_col(row, "agent")?;
    let run_id: String = get_col(row, "run_id")?;
    let runner_version: String = get_col(row, "runner_version")?;
    let revision_json: Option<String> = get_col(row, "revision_json")?;
    let host_profile_json: String = get_col(row, "host_profile_json")?;
    let reported_state_raw: String = get_col(row, "reported_state")?;
    let workflow_raw: String = get_col(row, "workflow")?;
    let stage_raw: Option<String> = get_col(row, "stage")?;
    let stage_started_at_raw: Option<String> = get_col(row, "stage_started_at")?;
    let issue_number_raw: Option<i64> = get_col(row, "issue_number")?;
    let issue_trace_id: Option<String> = get_col(row, "issue_trace_id")?;
    let pr_number_raw: Option<i64> = get_col(row, "pr_number")?;
    let model: Option<String> = get_col(row, "model")?;
    let active_issue_count_raw: i64 = get_col(row, "active_issue_count")?;
    let polling_raw: i64 = get_col(row, "polling_interval_seconds")?;
    let heartbeat_raw: i64 = get_col(row, "heartbeat_interval_seconds")?;
    let max_active_backlog_items_raw: Option<i64> = get_col(row, "max_active_backlog_items")?;
    let last_error: Option<String> = get_col(row, "last_error")?;
    let last_seen_raw: String = get_col(row, "last_seen_at")?;
    let stopped_at_raw: Option<String> = get_col(row, "stopped_at")?;

    let host_profile: HostProfile = serde_json::from_str(&host_profile_json).map_err(|err| {
        TelemetryStoreError::Query(format!("invalid host_profile_json in db: {err}"))
    })?;

    Ok(AgentFleetStateRecord {
        repo,
        agent,
        run_id,
        runner_version,
        revision: revision_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|err| {
                TelemetryStoreError::Query(format!("invalid revision_json in db: {err}"))
            })?,
        host_profile,
        reported_state: str_to_runner_state(&reported_state_raw)?,
        workflow: str_to_workflow(&workflow_raw)?,
        stage: stage_raw.as_deref().map(str_to_stage).transpose()?,
        stage_started_at: parse_opt_ts(stage_started_at_raw, "stage_started_at")?,
        issue_number: opt_i64_to_u64(issue_number_raw, "issue_number")?,
        issue_trace_id,
        pr_number: opt_i64_to_u64(pr_number_raw, "pr_number")?,
        model,
        active_issue_count: i64_to_u32(active_issue_count_raw, "active_issue_count")?,
        polling_interval_seconds: i64_to_u64(polling_raw, "polling_interval_seconds")?,
        heartbeat_interval_seconds: i64_to_u64(heartbeat_raw, "heartbeat_interval_seconds")?,
        max_active_backlog_items: opt_i64_to_u32(
            max_active_backlog_items_raw,
            "max_active_backlog_items",
        )?,
        last_error,
        last_seen_at: parse_ts(&last_seen_raw, "last_seen_at")?,
        stopped_at: parse_opt_ts(stopped_at_raw, "stopped_at")?,
    })
}

pub(crate) fn get_fleet_state_conn(
    conn: &Connection,
    repo: &str,
    agent: &str,
) -> Result<Option<AgentFleetStateRecord>, TelemetryStoreError> {
    let sql = format!("{AGENT_FLEET_STATE_SELECT} WHERE repo = ?1 AND agent = ?2");
    let mut stmt = conn.prepare(&sql).map_err(|err| {
        TelemetryStoreError::Query(format!("failed preparing get_fleet_state: {err}"))
    })?;
    let mut rows = stmt.query(params![repo, agent]).map_err(|err| {
        TelemetryStoreError::Query(format!("failed querying get_fleet_state: {err}"))
    })?;
    if let Some(row) = rows.next().map_err(|err| {
        TelemetryStoreError::Query(format!("failed iterating get_fleet_state: {err}"))
    })? {
        Ok(Some(decode_fleet_row(row)?))
    } else {
        Ok(None)
    }
}

pub(crate) fn upsert_fleet_state_conn(
    conn: &Connection,
    state: &AgentFleetStateRecord,
) -> Result<(), TelemetryStoreError> {
    let host_profile_json = serde_json::to_string(&state.host_profile).map_err(|err| {
        TelemetryStoreError::Validation(format!("failed serializing host_profile: {err}"))
    })?;
    let stage_str = state
        .stage
        .as_ref()
        .map(fabrica_core::stage::StageId::as_str);
    let stage_started_at = state.stage_started_at.map(format_ts);
    let issue_number = opt_u64_to_i64(state.issue_number, "issue_number")?;
    let pr_number = opt_u64_to_i64(state.pr_number, "pr_number")?;
    let polling_secs = u64_to_i64(state.polling_interval_seconds, "polling_interval_seconds")?;
    let heartbeat_secs = u64_to_i64(
        state.heartbeat_interval_seconds,
        "heartbeat_interval_seconds",
    )?;
    let last_seen_at = format_ts(state.last_seen_at);
    let stopped_at = state.stopped_at.map(format_ts);
    let revision_json = state
        .revision
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|err| {
            TelemetryStoreError::Validation(format!("failed serializing revision: {err}"))
        })?;

    conn.execute(
        "INSERT INTO agent_fleet_state (
            repo, agent, run_id, runner_version, host_profile_json, reported_state,
            workflow, stage, stage_started_at, issue_number, issue_trace_id, pr_number, model,
            active_issue_count, polling_interval_seconds, heartbeat_interval_seconds,
            max_active_backlog_items, last_error, last_seen_at, stopped_at, revision_json
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6,
            ?7, ?8, ?9, ?10, ?11, ?12, ?13,
            ?14, ?15, ?16,
            ?17, ?18, ?19, ?20, ?21
        )
        ON CONFLICT(repo, agent) DO UPDATE SET
            run_id = excluded.run_id,
            runner_version = excluded.runner_version,
            revision_json = excluded.revision_json,
            host_profile_json = excluded.host_profile_json,
            reported_state = excluded.reported_state,
            workflow = excluded.workflow,
            stage = excluded.stage,
            stage_started_at = excluded.stage_started_at,
            issue_number = excluded.issue_number,
            issue_trace_id = excluded.issue_trace_id,
            pr_number = excluded.pr_number,
            model = excluded.model,
            active_issue_count = excluded.active_issue_count,
            polling_interval_seconds = excluded.polling_interval_seconds,
            heartbeat_interval_seconds = excluded.heartbeat_interval_seconds,
            max_active_backlog_items = excluded.max_active_backlog_items,
            last_error = excluded.last_error,
            last_seen_at = excluded.last_seen_at,
            stopped_at = excluded.stopped_at
        WHERE excluded.last_seen_at >= agent_fleet_state.last_seen_at",
        params![
            state.repo,
            state.agent,
            state.run_id,
            state.runner_version,
            host_profile_json,
            state.reported_state.as_str(),
            state.workflow.as_str(),
            stage_str,
            stage_started_at,
            issue_number,
            state.issue_trace_id,
            pr_number,
            state.model,
            i64::from(state.active_issue_count),
            polling_secs,
            heartbeat_secs,
            state.max_active_backlog_items.map(i64::from),
            state.last_error,
            last_seen_at,
            stopped_at,
            revision_json,
        ],
    )
    .map_err(|err| {
        TelemetryStoreError::Query(format!("failed upserting agent_fleet_state: {err}"))
    })?;
    Ok(())
}

pub(crate) fn decode_github_timeline_row(
    row: &Row<'_>,
) -> Result<StoredGitHubTimelineEvent, TelemetryStoreError> {
    let occurred_at_raw: String = get_col(row, "occurred_at")?;
    Ok(StoredGitHubTimelineEvent {
        repo: get_col(row, "repo")?,
        entity_type: get_col(row, "entity_type")?,
        entity_number: i64_to_u64(get_col(row, "entity_number")?, "entity_number")?,
        github_event_id: get_col(row, "github_event_id")?,
        event_type: get_col(row, "event_type")?,
        actor: get_col(row, "actor")?,
        label_name: get_col(row, "label_name")?,
        pr_number: opt_i64_to_u64(get_col(row, "pr_number")?, "pr_number")?,
        merge_commit_sha: get_col(row, "merge_commit_sha")?,
        state_reason: get_col(row, "state_reason")?,
        occurred_at: parse_ts(&occurred_at_raw, "occurred_at")?,
    })
}

pub(crate) fn decode_issue_lifecycle_row(
    row: &Row<'_>,
) -> Result<IssueLifecycleSummary, TelemetryStoreError> {
    let get_u64 = |col: &str| -> Result<u64, TelemetryStoreError> {
        i64_to_u64(get_col::<i64>(row, col)?, col)
    };
    let get_opt_u64 = |col: &str| -> Result<Option<u64>, TelemetryStoreError> {
        opt_i64_to_u64(get_col::<Option<i64>>(row, col)?, col)
    };
    let get_u32 = |col: &str| -> Result<u32, TelemetryStoreError> {
        i64_to_u32(get_col::<i64>(row, col)?, col)
    };
    let get_opt_ts = |col: &str| -> Result<Option<DateTime<Utc>>, TelemetryStoreError> {
        parse_opt_ts(get_col::<Option<String>>(row, col)?, col)
    };

    let status_raw: String = get_col(row, "status")?;
    let updated_at_raw: String = get_col(row, "updated_at")?;

    Ok(IssueLifecycleSummary {
        repo: get_col(row, "repo")?,
        issue_number: get_u64("issue_number")?,
        issue_trace_id: get_col(row, "issue_trace_id")?,
        status: str_to_lifecycle_status(&status_raw)?,
        owner_agent: get_col(row, "owner_agent")?,
        pr_number: get_opt_u64("pr_number")?,
        issue_created_at: get_opt_ts("issue_created_at")?,
        triage_completed_at: get_opt_ts("triage_completed_at")?,
        first_claimed_at: get_opt_ts("first_claimed_at")?,
        pr_opened_at: get_opt_ts("pr_opened_at")?,
        handoff_at: get_opt_ts("handoff_at")?,
        merged_at: get_opt_ts("merged_at")?,
        closed_at: get_opt_ts("closed_at")?,
        merged_by: get_col(row, "merged_by")?,
        lead_time_ms: get_opt_u64("lead_time_ms")?,
        cycle_time_ms: get_opt_u64("cycle_time_ms")?,
        pre_claim_triage_wait_ms: get_u64("pre_claim_triage_wait_ms")?,
        pre_claim_backlog_wait_ms: get_u64("pre_claim_backlog_wait_ms")?,
        active_agent_execution_ms: get_u64("active_agent_execution_ms")?,
        remote_ci_wait_ms: get_u64("remote_ci_wait_ms")?,
        peer_review_queue_wait_ms: get_u64("peer_review_queue_wait_ms")?,
        human_wait_ms: get_u64("human_wait_ms")?,
        unattributed_gap_ms: get_u64("unattributed_gap_ms")?,
        rework_ms: get_u64("rework_ms")?,
        rework_unavailable: get_col(row, "rework_unavailable")?,
        rework_active_agent_execution_ms: get_u64("rework_active_agent_execution_ms")?,
        rework_remote_ci_wait_ms: get_u64("rework_remote_ci_wait_ms")?,
        rework_peer_review_queue_wait_ms: get_u64("rework_peer_review_queue_wait_ms")?,
        workflow: str_to_workflow(&get_col::<String>(row, "workflow")?)?,
        has_runner_telemetry: get_col(row, "has_runner_telemetry")?,
        pre_claim_human_wait_ms: get_u64("pre_claim_human_wait_ms")?,
        first_pass_ms: get_u64("first_pass_ms")?,
        backward_loop_ms: get_u64("backward_loop_ms")?,
        intra_phase_loop_ms: get_u64("intra_phase_loop_ms")?,
        backward_loop_cycles: get_u32("backward_loop_cycles")?,
        intra_phase_loop_cycles: get_u32("intra_phase_loop_cycles")?,
        loop_breakdown: serde_json::from_str(&get_col::<String>(row, "loop_summary_json")?)
            .map_err(|e| TelemetryStoreError::Query(format!("invalid loop_summary_json: {e}")))?,
        rework_rounds: get_u32("rework_rounds")?,
        review_rounds: get_u32("review_rounds")?,
        escalation_count: get_u32("escalation_count")?,
        total_ai_credits: get_col(row, "total_ai_credits")?,
        total_input_tokens: get_u64("total_input_tokens")?,
        total_output_tokens: get_u64("total_output_tokens")?,
        updated_at: parse_ts(&updated_at_raw, "updated_at")?,
    })
}

fn decode_participant_row(row: &Row<'_>) -> Result<IssueParticipantRecord, TelemetryStoreError> {
    let role_raw: String = get_col(row, "role")?;
    let first_seen_raw: String = get_col(row, "first_seen_at")?;
    let last_seen_raw: String = get_col(row, "last_seen_at")?;

    Ok(IssueParticipantRecord {
        repo: get_col(row, "repo")?,
        issue_number: i64_to_u64(get_col(row, "issue_number")?, "issue_number")?,
        issue_trace_id: get_col(row, "issue_trace_id")?,
        agent: get_col(row, "agent")?,
        role: str_to_agent_role(&role_raw)?,
        first_seen_at: parse_ts(&first_seen_raw, "first_seen_at")?,
        last_seen_at: parse_ts(&last_seen_raw, "last_seen_at")?,
    })
}

fn decode_baseline_row(row: &Row<'_>) -> Result<ExecutionBaselineRecord, TelemetryStoreError> {
    let duration_raw: i64 = get_col(row, "duration_ms")?;
    let exit_code_raw: Option<i64> = get_col(row, "exit_code")?;
    let exit_code = exit_code_raw
        .map(|v| {
            i32::try_from(v).map_err(|_| {
                TelemetryStoreError::Query(format!("out-of-range exit_code in db: {v}"))
            })
        })
        .transpose()?;
    let ts_raw: String = get_col(row, "ts")?;

    Ok(ExecutionBaselineRecord {
        event_id: get_col(row, "event_id")?,
        repo: get_col(row, "repo")?,
        agent: get_col(row, "agent")?,
        source: get_col(row, "source")?,
        category: get_col(row, "category")?,
        command_fingerprint: get_col(row, "command_fingerprint")?,
        check_name: get_col(row, "check_name")?,
        cache_state: get_col(row, "cache_state")?,
        host_profile_hash: get_col(row, "host_profile_hash")?,
        runner_label: get_col(row, "runner_label")?,
        branch_context: get_col(row, "branch_context")?,
        base_sha: get_col(row, "base_sha")?,
        head_sha: get_col(row, "head_sha")?,
        merge_commit_sha: get_col(row, "merge_commit_sha")?,
        duration_ms: i64_to_u64(duration_raw, "duration_ms")?,
        exit_code,
        conclusion: get_col(row, "conclusion")?,
        ts: parse_ts(&ts_raw, "ts")?,
    })
}

fn build_list_events_for_work_items_sql(
    names: &[String],
    items: &[EventWorkItemFilter],
    to: Option<&str>,
) -> Result<(String, Vec<SqlValue>), TelemetryStoreError> {
    let mut groups: BTreeMap<(&str, &str), Vec<SqlValue>> = BTreeMap::new();
    for item in items {
        let (repo, column, value) = match item {
            EventWorkItemFilter::Pr { repo, pr_number } => (
                repo,
                "pr_number",
                SqlValue::Integer(u64_to_i64(*pr_number, "pr_number")?),
            ),
            EventWorkItemFilter::IssueTrace {
                repo,
                issue_trace_id,
            } => (
                repo,
                "issue_trace_id",
                SqlValue::Text(issue_trace_id.clone()),
            ),
            EventWorkItemFilter::Issue { repo, issue_number } => (
                repo,
                "issue_number",
                SqlValue::Integer(u64_to_i64(*issue_number, "issue_number")?),
            ),
        };
        groups.entry((repo, column)).or_default().push(value);
    }

    let placeholders = |count| vec!["?"; count].join(", ");
    // SQLite's unary + keeps the text event filter out of index selection. Otherwise
    // large IN lists can make it prefer scanning (event, ts) once per batch.
    let mut sql = format!(
        "{TELEMETRY_EVENT_SELECT} WHERE +event IN ({}) AND (",
        placeholders(names.len())
    );
    let mut values = Vec::with_capacity(names.len() + groups.len() + items.len() + 1);
    values.extend(names.iter().cloned().map(SqlValue::Text));
    for (idx, ((repo, column), keys)) in groups.into_iter().enumerate() {
        if idx > 0 {
            sql.push_str(" OR ");
        }
        let _ = write!(
            sql,
            "(repo = ? AND {column} IN ({}))",
            placeholders(keys.len())
        );
        values.push(SqlValue::Text(repo.to_owned()));
        values.extend(keys);
    }
    sql.push(')');
    if let Some(end) = to {
        sql.push_str(" AND ts <= ?");
        values.push(SqlValue::Text(end.to_owned()));
    }
    sql.push_str(" ORDER BY ts ASC, seq ASC");
    Ok((sql, values))
}

/// Builds the SQL query and parameter vector for `list_issue_lifecycles`.
///
/// Extracted so unit tests can inspect the exact production query via `EXPLAIN QUERY PLAN`.
fn build_list_issue_lifecycles_sql(
    query: &IssuesQuery,
    cursor: Option<&IssuesCursor>,
    fetch_limit: i64,
    keys_json: Option<String>,
) -> (String, Vec<SqlValue>) {
    let mut sql = issue_lifecycle_select_sql(Some("l"));
    sql.push_str(" WHERE 1 = 1");
    let mut values: Vec<SqlValue> = Vec::new();

    if let Some(keys) = keys_json {
        values.push(SqlValue::Text(keys));
        sql.push_str(
            " AND (l.repo, l.issue_number) IN (
                SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]') FROM json_each(?1)
            )",
        );
    }
    if let Some(r) = query.range.repo.as_deref() {
        values.push(SqlValue::Text(r.to_owned()));
        let _ = write!(sql, " AND l.repo = ?{}", values.len());
    }
    let statuses = normalize_issue_lifecycle_statuses(&query.statuses);
    if !statuses.is_empty() {
        sql.push_str(" AND l.status IN (");
        for (idx, status) in statuses.into_iter().enumerate() {
            if idx > 0 {
                sql.push_str(", ");
            }
            values.push(SqlValue::Text(lifecycle_status_to_str(status).to_string()));
            let _ = write!(sql, "?{}", values.len());
        }
        sql.push(')');
    }
    if let Some(from) = query.range.from {
        values.push(SqlValue::Text(format_ts(from)));
        let _ = write!(
            sql,
            " AND COALESCE(l.merged_at, l.closed_at, l.updated_at) >= ?{}",
            values.len()
        );
    }
    if let Some(to) = query.range.to {
        values.push(SqlValue::Text(format_ts(to)));
        let _ = write!(
            sql,
            " AND COALESCE(l.merged_at, l.closed_at, l.updated_at) <= ?{}",
            values.len()
        );
    }
    if let Some(agent) = query.range.agent.as_deref() {
        let role_filter = query.role.unwrap_or(AgentRoleFilter::Any);
        match role_filter {
            AgentRoleFilter::Reviewer => {
                values.push(SqlValue::Text(agent.to_owned()));
                let idx = values.len();
                let _ = write!(
                    sql,
                    " AND EXISTS (
                        SELECT 1 FROM issue_participants p
                        WHERE p.repo = l.repo
                          AND p.issue_number = l.issue_number
                          AND p.agent = ?{idx}
                          AND p.role = 'reviewer'
                    )"
                );
            }
            AgentRoleFilter::Author => {
                values.push(SqlValue::Text(agent.to_owned()));
                let idx = values.len();
                let _ = write!(
                    sql,
                    " AND (
                        l.owner_agent = ?{idx}
                        OR EXISTS (
                            SELECT 1 FROM issue_participants p
                            WHERE p.repo = l.repo
                              AND p.issue_number = l.issue_number
                              AND p.agent = ?{idx}
                              AND p.role = 'author'
                        )
                    )"
                );
            }
            AgentRoleFilter::Any => {
                values.push(SqlValue::Text(agent.to_owned()));
                let idx = values.len();
                let _ = write!(
                    sql,
                    " AND (
                        l.owner_agent = ?{idx}
                        OR EXISTS (
                            SELECT 1 FROM issue_participants p
                            WHERE p.repo = l.repo
                              AND p.issue_number = l.issue_number
                              AND p.agent = ?{idx}
                        )
                    )"
                );
            }
        }
    }
    if let Some(cursor) = cursor {
        values.push(SqlValue::Text(format_ts(cursor.updated_at)));
        let ts_idx = values.len();
        values.push(SqlValue::Text(cursor.repo.clone()));
        let repo_idx = values.len();
        values.push(SqlValue::Integer(cursor.issue_number));
        let issue_idx = values.len();
        let _ = write!(
            sql,
            " AND COALESCE(l.merged_at, l.closed_at, l.updated_at) <= ?{ts_idx}
              AND (
                COALESCE(l.merged_at, l.closed_at, l.updated_at) < ?{ts_idx}
                OR (COALESCE(l.merged_at, l.closed_at, l.updated_at) = ?{ts_idx} AND l.repo > ?{repo_idx})
                OR (COALESCE(l.merged_at, l.closed_at, l.updated_at) = ?{ts_idx} AND l.repo = ?{repo_idx} AND l.issue_number < ?{issue_idx})
            )"
        );
    }

    values.push(SqlValue::Integer(fetch_limit));
    let _ = write!(
        sql,
        " ORDER BY COALESCE(l.merged_at, l.closed_at, l.updated_at) DESC, l.repo ASC, l.issue_number DESC LIMIT ?{}",
        values.len()
    );

    (sql, values)
}

/// Builds the indexed merged-issue throughput SQL query and parameter vector for
/// `list_merged_issue_throughput_records` (ADR 0018 §3.2).
///
/// Extracted so unit tests can inspect the exact production query via `EXPLAIN QUERY PLAN`.
fn build_list_merged_issue_throughput_records_sql(
    repo: Option<&str>,
    agent: Option<&str>,
    workflow: Option<&WorkflowId>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> (String, Vec<SqlValue>) {
    let mut sql = String::from(
        "SELECT l.repo, l.issue_number, l.issue_trace_id, l.pr_number,
                l.owner_agent, l.handoff_at, l.merged_by,
                COALESCE(l.merged_at, l.closed_at, l.updated_at) AS effective_merged_at
         FROM issue_lifecycles l
         WHERE l.status = 'merged'",
    );
    let mut values: Vec<SqlValue> = Vec::new();

    if let Some(r) = repo {
        values.push(SqlValue::Text(r.to_owned()));
        let _ = write!(sql, " AND l.repo = ?{}", values.len());
    }

    values.push(SqlValue::Text(format_ts(from)));
    let _ = write!(
        sql,
        " AND COALESCE(l.merged_at, l.closed_at, l.updated_at) >= ?{}",
        values.len()
    );
    values.push(SqlValue::Text(format_ts(to)));
    let _ = write!(
        sql,
        " AND COALESCE(l.merged_at, l.closed_at, l.updated_at) <= ?{}",
        values.len()
    );

    if let Some(a) = agent {
        values.push(SqlValue::Text(a.to_owned()));
        let idx = values.len();
        let _ = write!(
            sql,
            " AND (
                l.owner_agent = ?{idx}
                OR EXISTS (
                    SELECT 1 FROM issue_participants p
                    WHERE p.repo = l.repo
                      AND p.issue_number = l.issue_number
                      AND p.agent = ?{idx}
                      AND p.role = 'author'
                )
            )"
        );
    }

    if let Some(wf) = workflow {
        values.push(SqlValue::Text(wf.as_str().to_owned()));
        let wf_idx = values.len();
        if wf.as_str() == DEFAULT_WORKFLOW {
            let _ = write!(
                sql,
                " AND (
                    (l.issue_trace_id <> '' AND EXISTS (
                        SELECT 1 FROM telemetry_events e
                        WHERE e.repo = l.repo
                          AND e.issue_trace_id = l.issue_trace_id
                          AND e.workflow = ?{wf_idx}
                    ))
                    OR l.issue_trace_id = ''
                    OR NOT EXISTS (
                        SELECT 1 FROM telemetry_events e
                        WHERE e.repo = l.repo
                          AND e.issue_trace_id = l.issue_trace_id
                    )
                )"
            );
        } else {
            let _ = write!(
                sql,
                " AND l.issue_trace_id <> ''
                  AND EXISTS (
                      SELECT 1 FROM telemetry_events e
                      WHERE e.repo = l.repo
                        AND e.issue_trace_id = l.issue_trace_id
                        AND e.workflow = ?{wf_idx}
                  )"
            );
        }
    }

    sql.push_str(
        " ORDER BY COALESCE(l.merged_at, l.closed_at, l.updated_at) DESC, l.repo ASC, l.issue_number DESC",
    );

    (sql, values)
}

fn decode_merged_issue_throughput_row(
    row: &Row<'_>,
) -> Result<MergedIssueThroughputRecord, TelemetryStoreError> {
    let issue_raw: i64 = get_col(row, "issue_number")?;
    let pr_raw: Option<i64> = get_col(row, "pr_number")?;
    let handoff_raw: Option<String> = get_col(row, "handoff_at")?;
    let effective_raw: String = get_col(row, "effective_merged_at")?;

    Ok(MergedIssueThroughputRecord {
        repo: get_col(row, "repo")?,
        issue_number: i64_to_u64(issue_raw, "issue_number")?,
        issue_trace_id: get_col(row, "issue_trace_id")?,
        pr_number: opt_i64_to_u64(pr_raw, "pr_number")?,
        owner_agent: get_col(row, "owner_agent")?,
        handoff_at: parse_opt_ts(handoff_raw, "handoff_at")?,
        merged_by: get_col(row, "merged_by")?,
        effective_merged_at: parse_ts(&effective_raw, "effective_merged_at")?,
    })
}

pub(crate) fn read_lifecycle(
    conn: &Connection,
    repo: &str,
    issue_number: u64,
) -> Result<Option<IssueLifecycleSummary>, TelemetryStoreError> {
    let base = ISSUE_LIFECYCLE_SELECT.as_str();
    let sql = format!("{base} WHERE repo = ?1 AND issue_number = ?2");
    let mut stmt = conn.prepare_cached(&sql).map_err(topology::db_error)?;
    let mut rows = stmt
        .query(params![repo, u64_to_i64(issue_number, "issue_number")?])
        .map_err(topology::db_error)?;
    rows.next()
        .map_err(topology::db_error)?
        .map(decode_issue_lifecycle_row)
        .transpose()
}

pub(crate) fn upsert_lifecycle(
    conn: &rusqlite::Transaction<'_>,
    s: &IssueLifecycleSummary,
) -> Result<(), TelemetryStoreError> {
    let issue_i64 = u64_to_i64(s.issue_number, "issue_number")?;
    let pr_i64 = opt_u64_to_i64(s.pr_number, "pr_number")?;
    let lead_i64 = opt_u64_to_i64(s.lead_time_ms, "lead_time_ms")?;
    let cycle_i64 = opt_u64_to_i64(s.cycle_time_ms, "cycle_time_ms")?;

    conn.execute(
        "INSERT INTO workflow_units (repo, workflow, unit_key, issue_number, latest_activity, completed)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6 IN ('merged', 'closed'))
         ON CONFLICT (repo, workflow, unit_key) DO UPDATE SET issue_number = excluded.issue_number,
            latest_activity = excluded.latest_activity, completed = excluded.completed",
        params![
            s.repo, s.workflow.as_str(), s.issue_trace_id, issue_i64,
            format_ts(s.effective_recency_at()), lifecycle_status_to_str(s.status)
        ],
    )
    .map_err(topology::db_error)?;
    conn.execute(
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
            ?1, ?2, ?3, ?4, ?5, ?6,
            ?7, ?8, ?9, ?10,
            ?11, ?12, ?13, ?14,
            ?15, ?16,
            ?17, ?18,
            ?19, ?20,
            ?21, ?22, ?23,
            ?24, ?25, ?26, ?27,
            ?28, ?29, ?30,
            ?31, ?32, ?33, ?34, ?35, ?36, ?37, ?38, ?39, ?40, ?41, ?42, ?43, ?44
        )
        ON CONFLICT(repo, issue_number) DO UPDATE SET
            issue_trace_id = excluded.issue_trace_id,
            status = excluded.status,
            owner_agent = excluded.owner_agent,
            pr_number = excluded.pr_number,
            issue_created_at = excluded.issue_created_at,
            triage_completed_at = excluded.triage_completed_at,
            first_claimed_at = excluded.first_claimed_at,
            pr_opened_at = excluded.pr_opened_at,
            handoff_at = excluded.handoff_at,
            merged_at = excluded.merged_at,
            closed_at = excluded.closed_at,
            merged_by = excluded.merged_by,
            lead_time_ms = excluded.lead_time_ms,
            cycle_time_ms = excluded.cycle_time_ms,
            pre_claim_triage_wait_ms = excluded.pre_claim_triage_wait_ms,
            pre_claim_backlog_wait_ms = excluded.pre_claim_backlog_wait_ms,
            active_agent_execution_ms = excluded.active_agent_execution_ms,
            remote_ci_wait_ms = excluded.remote_ci_wait_ms,
            peer_review_queue_wait_ms = excluded.peer_review_queue_wait_ms,
            human_wait_ms = excluded.human_wait_ms,
            unattributed_gap_ms = excluded.unattributed_gap_ms,
            rework_ms = excluded.rework_ms,
            rework_active_agent_execution_ms = excluded.rework_active_agent_execution_ms,
            rework_remote_ci_wait_ms = excluded.rework_remote_ci_wait_ms,
            rework_peer_review_queue_wait_ms = excluded.rework_peer_review_queue_wait_ms,
            rework_rounds = excluded.rework_rounds,
            review_rounds = excluded.review_rounds,
            escalation_count = excluded.escalation_count,
            total_ai_credits = excluded.total_ai_credits,
            total_input_tokens = excluded.total_input_tokens,
            total_output_tokens = excluded.total_output_tokens,
            updated_at = excluded.updated_at,
            workflow = excluded.workflow,
            has_runner_telemetry = excluded.has_runner_telemetry,
            pre_claim_human_wait_ms = excluded.pre_claim_human_wait_ms,
            first_pass_ms = excluded.first_pass_ms,
            backward_loop_ms = excluded.backward_loop_ms,
            intra_phase_loop_ms = excluded.intra_phase_loop_ms,
            backward_loop_cycles = excluded.backward_loop_cycles,
            intra_phase_loop_cycles = excluded.intra_phase_loop_cycles,
            loop_summary_json = excluded.loop_summary_json,
            rework_unavailable = excluded.rework_unavailable",
        params![
            s.repo,
            issue_i64,
            s.issue_trace_id,
            lifecycle_status_to_str(s.status),
            s.owner_agent,
            pr_i64,
            s.issue_created_at.map(format_ts),
            s.triage_completed_at.map(format_ts),
            s.first_claimed_at.map(format_ts),
            s.pr_opened_at.map(format_ts),
            s.handoff_at.map(format_ts),
            s.merged_at.map(format_ts),
            s.closed_at.map(format_ts),
            s.merged_by,
            lead_i64,
            cycle_i64,
            u64_to_i64(s.pre_claim_triage_wait_ms, "pre_claim_triage_wait_ms")?,
            u64_to_i64(s.pre_claim_backlog_wait_ms, "pre_claim_backlog_wait_ms")?,
            u64_to_i64(s.active_agent_execution_ms, "active_agent_execution_ms")?,
            u64_to_i64(s.remote_ci_wait_ms, "remote_ci_wait_ms")?,
            u64_to_i64(s.peer_review_queue_wait_ms, "peer_review_queue_wait_ms")?,
            u64_to_i64(s.human_wait_ms, "human_wait_ms")?,
            u64_to_i64(s.unattributed_gap_ms, "unattributed_gap_ms")?,
            u64_to_i64(s.rework_ms, "rework_ms")?,
            u64_to_i64(
                s.rework_active_agent_execution_ms,
                "rework_active_agent_execution_ms"
            )?,
            u64_to_i64(s.rework_remote_ci_wait_ms, "rework_remote_ci_wait_ms")?,
            u64_to_i64(
                s.rework_peer_review_queue_wait_ms,
                "rework_peer_review_queue_wait_ms"
            )?,
            i64::from(s.rework_rounds),
            i64::from(s.review_rounds),
            i64::from(s.escalation_count),
            s.total_ai_credits,
            u64_to_i64(s.total_input_tokens, "total_input_tokens")?,
            u64_to_i64(s.total_output_tokens, "total_output_tokens")?,
            format_ts(s.updated_at),
            s.workflow.as_str(),
            s.has_runner_telemetry,
            u64_to_i64(s.pre_claim_human_wait_ms, "pre_claim_human_wait_ms")?,
            u64_to_i64(s.first_pass_ms, "first_pass_ms")?,
            u64_to_i64(s.backward_loop_ms, "backward_loop_ms")?,
            u64_to_i64(s.intra_phase_loop_ms, "intra_phase_loop_ms")?,
            s.backward_loop_cycles,
            s.intra_phase_loop_cycles,
            serde_json::to_string(&s.loop_breakdown).map_err(|e| {
                TelemetryStoreError::Validation(format!("invalid loop breakdown: {e}"))
            })?,
            s.rework_unavailable,
        ],
    )
    .map_err(|err| {
        TelemetryStoreError::Query(format!("failed upserting issue_lifecycles: {err}"))
    })?;

    if let Some(key) = MergeKey::from_lifecycle(s) {
        enqueue_merge_ci(conn, &key)?;
    }
    crate::escalations::refresh(conn, &s.repo, Some(issue_i64), None)
}

fn webhook_error(err: impl std::fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("SQLite webhook delivery: {err}"))
}

fn merge_ci_error(err: impl std::fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("merge CI: {err}"))
}

fn enqueue_merge_ci(
    tx: &rusqlite::Transaction<'_>,
    key: &MergeKey,
) -> Result<(), TelemetryStoreError> {
    tx.execute(
        "INSERT INTO merge_ci (repo, pr_number) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
        params![key.repo, key.pr_number],
    )
    .map_err(merge_ci_error)?;
    Ok(())
}

impl TelemetryStore for SqliteTelemetryStore {
    fn backend_name(&self) -> &'static str {
        "sqlite"
    }

    fn schema_version(&self) -> BoxFuture<'_, Result<u32, TelemetryStoreError>> {
        Box::pin(async move { self.with_conn(|conn| current_schema_version(conn)).await })
    }

    fn active_evidence<'a>(
        &'a self,
        scope: &'a fabrica_core::active_throughput::ActiveScope,
    ) -> BoxFuture<'a, Result<fabrica_core::active_throughput::ActiveEvidence, TelemetryStoreError>>
    {
        let scope = scope.clone();
        Box::pin(self.with_conn(move |conn| crate::active::read(conn, &scope)))
    }

    fn quality_evidence<'a>(
        &'a self,
        scope: &'a fabrica_core::active_throughput::ActiveScope,
        model: Option<&'a str>,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<QualityContributor>, TelemetryStoreError>> {
        fn evidence<T: serde::de::DeserializeOwned>(
            row: &Row<'_>,
            col: &str,
        ) -> Result<Option<T>, TelemetryStoreError> {
            get_col::<Option<String>>(row, col)?
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(merge_ci_error)
        }
        let scope = scope.clone();
        let model = model.map(str::to_owned);
        Box::pin(self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT * FROM quality_deliveries
                     WHERE (merged_at IS NULL OR (merged_at >= ?1 AND merged_at < ?2))
                       AND (?3 IS NULL OR repo = ?3) AND (?4 IS NULL OR author = ?4)
                       AND (?5 IS NULL OR model = ?5) LIMIT ?6",
                )
                .map_err(merge_ci_error)?;
            let mut rows = stmt
                .query(params![
                    format_ts(scope.from),
                    format_ts(scope.to),
                    scope.repo,
                    scope.agent,
                    model,
                    fabrica_core::telemetry_api::MAX_TOPOLOGY_UNITS + 1
                ])
                .map_err(merge_ci_error)?;
            let mut items = Vec::new();
            while let Some(row) = rows.next().map_err(merge_ci_error)? {
                let delivery = QualityEvidence {
                    key: MergeKey {
                        repo: get_col(row, "repo")?,
                        pr_number: get_col(row, "pr_number")?,
                    },
                    issue_number: get_col(row, "issue_number")?,
                    author: get_col(row, "author")?,
                    model: get_col(row, "model")?,
                    untracked: get_col(row, "untracked")?,
                    merged_at: parse_opt_ts(get_col(row, "merged_at")?, "merged_at")?,
                    sha: get_col(row, "sha")?,
                    shared_sha: get_col(row, "shared_sha")?,
                    ci: evidence(row, "evidence")?,
                    parent: evidence(row, "parent")?,
                    regression: evidence(row, "regression_evidence")?,
                    reversal: evidence(row, "reversal_evidence")?,
                };
                items.push(delivery.observe(now));
            }
            Ok(items)
        }))
    }

    fn due_merge_ci<'a>(
        &'a self,
        repos: &'a [String],
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<MergeKey>, TelemetryStoreError>> {
        let repos = serde_json::json!(repos).to_string();
        Box::pin(self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT repo, pr_number FROM merge_ci WHERE next_check <= ?1
                 AND (?2 = '[]' OR repo IN (SELECT value FROM json_each(?2)))
                 ORDER BY next_check, pr_number DESC, repo LIMIT ?3",
                )
                .map_err(merge_ci_error)?;
            stmt.query_map(params![format_ts(now), repos, MERGE_CI_BATCH], |row| {
                Ok(MergeKey {
                    repo: row.get(0)?,
                    pr_number: row.get(1)?,
                })
            })
            .map_err(merge_ci_error)?
            .collect::<Result<_, _>>()
            .map_err(merge_ci_error)
        }))
    }

    fn record_merge_ci(
        &self,
        update: MergeCiUpdate,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(self.with_conn(move |conn| {
            let evidence = serde_json::to_string(&update.evidence).map_err(merge_ci_error)?;
            conn.execute(
                "UPDATE merge_ci SET checked_at = ?3, next_check = ?4, evidence = ?5, ci_at = ?6,
                 reversal_evidence = CASE WHEN evidence -> 'delivery' = ?5 -> 'delivery' THEN reversal_evidence END,
                 reversal_checked_at = CASE WHEN evidence -> 'delivery' = ?5 -> 'delivery' THEN reversal_checked_at END,
                 reversal_next_check = CASE WHEN evidence -> 'delivery' = ?5 -> 'delivery'
                    THEN reversal_next_check ELSE '1970-01-01T00:00:00.000000000Z' END,
                 regression_evidence = CASE WHEN evidence -> 'delivery' = ?5 -> 'delivery' THEN regression_evidence END,
                 regression_checked_at = CASE WHEN evidence -> 'delivery' = ?5 -> 'delivery' THEN regression_checked_at END,
                 regression_next_check = CASE WHEN evidence -> 'delivery' = ?5 -> 'delivery'
                    THEN regression_next_check ELSE '1970-01-01T00:00:00.000000000Z' END
                 WHERE repo = ?1 AND pr_number = ?2 AND (checked_at IS NULL OR checked_at < ?3)",
                params![
                    update.key.repo,
                    update.key.pr_number,
                    format_ts(update.checked_at),
                    update.next_check.map(format_ts),
                    evidence,
                    update
                        .evidence
                        .delivery
                        .as_ref()
                        .map(|m| format_ts(m.merged_at))
                ],
            )
            .map_err(merge_ci_error)?;
            Ok(())
        }))
    }

    fn merge_ci<'a>(
        &'a self,
        key: &'a MergeKey,
    ) -> BoxFuture<'a, Result<Option<MergeCi>, TelemetryStoreError>> {
        let key = key.clone();
        Box::pin(self.with_conn(move |conn| {
            let raw: Option<String> = conn.query_row(
                "SELECT evidence FROM merge_ci WHERE repo = ?1 AND pr_number = ?2 AND evidence IS NOT NULL",
                params![key.repo, key.pr_number], |row| row.get(0)
            ).optional().map_err(merge_ci_error)?;
            raw.map(|s| serde_json::from_str(&s)).transpose().map_err(merge_ci_error)
        }))
    }

    fn due_regressions<'a>(
        &'a self,
        repos: &'a [String],
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<VerifiedMerge>, TelemetryStoreError>> {
        let repos = serde_json::json!(repos).to_string();
        Box::pin(self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT evidence -> 'delivery' FROM merge_ci
                 WHERE ci_at IS NOT NULL AND regression_next_check <= ?1
                 AND (?2 = '[]' OR repo IN (SELECT value FROM json_each(?2)))
                 ORDER BY regression_next_check, pr_number DESC, repo LIMIT ?3",
                )
                .map_err(merge_ci_error)?;
            stmt.query_map(params![format_ts(now), repos, REGRESSION_BATCH], |row| {
                row.get::<_, String>(0)
            })
            .map_err(merge_ci_error)?
            .map(|row| serde_json::from_str(&row.map_err(merge_ci_error)?).map_err(merge_ci_error))
            .collect()
        }))
    }

    fn record_regressions(
        &self,
        update: RegressionUpdate,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(self.with_conn(move |conn| {
            let key = &update.evidence.delivery.key;
            conn.execute(
                "UPDATE merge_ci SET regression_checked_at = ?3, regression_next_check = ?4, regression_evidence = ?5
                 WHERE repo = ?1 AND pr_number = ?2 AND evidence -> 'delivery' = ?5 -> 'delivery'
                 AND (regression_checked_at IS NULL OR regression_checked_at < ?3)",
                params![key.repo, key.pr_number, format_ts(update.checked_at), format_ts(update.next_check),
                    serde_json::to_string(&update.evidence).map_err(merge_ci_error)?],
            ).map_err(merge_ci_error)?;
            Ok(())
        }))
    }

    fn regressions<'a>(
        &'a self,
        key: &'a MergeKey,
    ) -> BoxFuture<'a, Result<Option<RegressionEvidence>, TelemetryStoreError>> {
        let key = key.clone();
        Box::pin(self.with_conn(move |conn| {
            let raw: Option<String> = conn.query_row(
                "SELECT regression_evidence FROM merge_ci WHERE repo = ?1 AND pr_number = ?2 AND regression_evidence IS NOT NULL",
                params![key.repo, key.pr_number], |row| row.get(0)
            ).optional().map_err(merge_ci_error)?;
            raw.map(|s| serde_json::from_str(&s)).transpose().map_err(merge_ci_error)
        }))
    }

    fn due_reversals<'a>(
        &'a self,
        repos: &'a [String],
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<VerifiedMerge>, TelemetryStoreError>> {
        let repos = serde_json::json!(repos).to_string();
        Box::pin(self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT evidence -> 'delivery' FROM merge_ci
                     WHERE ci_at IS NOT NULL AND reversal_next_check <= ?1
                     AND (?2 = '[]' OR repo IN (SELECT value FROM json_each(?2)))
                     ORDER BY reversal_next_check, pr_number DESC, repo LIMIT ?3",
                )
                .map_err(merge_ci_error)?;
            stmt.query_map(params![format_ts(now), repos, REVERSAL_BATCH], |row| {
                row.get::<_, String>(0)
            })
            .map_err(merge_ci_error)?
            .map(|row| serde_json::from_str(&row.map_err(merge_ci_error)?).map_err(merge_ci_error))
            .collect()
        }))
    }

    fn record_reversals(
        &self,
        update: ReversalUpdate,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(self.with_conn(move |conn| {
            let key = &update.evidence.delivery.key;
            conn.execute(
                "UPDATE merge_ci SET reversal_checked_at = ?3, reversal_next_check = ?4, reversal_evidence = ?5
                 WHERE repo = ?1 AND pr_number = ?2 AND evidence -> 'delivery' = ?5 -> 'delivery'
                 AND (reversal_checked_at IS NULL OR reversal_checked_at < ?3)",
                params![key.repo, key.pr_number, format_ts(update.checked_at), update.next_check.map(format_ts),
                    serde_json::to_string(&update.evidence).map_err(merge_ci_error)?],
            ).map_err(merge_ci_error)?;
            Ok(())
        }))
    }

    fn reversals<'a>(
        &'a self,
        key: &'a MergeKey,
    ) -> BoxFuture<'a, Result<Option<ReversalEvidence>, TelemetryStoreError>> {
        let key = key.clone();
        Box::pin(self.with_conn(move |conn| {
            let raw: Option<String> = conn.query_row(
                "SELECT reversal_evidence FROM merge_ci WHERE repo = ?1 AND pr_number = ?2 AND reversal_evidence IS NOT NULL",
                params![key.repo, key.pr_number], |row| row.get(0)
            ).optional().map_err(merge_ci_error)?;
            raw.map(|s| serde_json::from_str(&s)).transpose().map_err(merge_ci_error)
        }))
    }

    fn ingest_events<'a>(
        &'a self,
        events: &'a [LogRecord],
    ) -> BoxFuture<'a, Result<IngestEventsOutcome, TelemetryStoreError>> {
        let owned = events.to_vec();
        Box::pin(async move {
            self.with_conn(move |conn| {
                let tx = conn.transaction().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed starting ingest_events transaction: {err}"
                    ))
                })?;

                let mut resp = IngestResponse::default();
                let mut accepted_event_ids = Vec::new();
                let mut accepted_event_seqs = Vec::new();
                let mut fleet_records: Vec<(&LogRecord, i64)> = Vec::new();

                for record in &owned {
                    if record.event_id.trim().is_empty() || record.event.trim().is_empty() {
                        resp.rejected += 1;
                        continue;
                    }

                    let fields_json = serde_json::to_string(&record.fields).map_err(|err| {
                        TelemetryStoreError::Validation(format!(
                            "failed serializing event fields: {err}"
                        ))
                    })?;
                    let issue_i64 = opt_u64_to_i64(record.issue_number, "issue_number")?;
                    let pr_i64 = opt_u64_to_i64(record.pr_number, "pr_number")?;
                    let unit = TopologyEventUnit::from_record(record);

                    let inserted = tx
                        .execute(
                            "INSERT INTO telemetry_events (
                                event_id, telemetry_schema_version, ts, level, event, agent, repo,
                                run_id, workflow, stage, issue_number, issue_trace_id, pr_number,
                                base_sha, head_sha, merge_commit_sha, copilot_session_id, fields_json, workflow_run_id
                            ) VALUES (
                                ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                                ?8, ?9, ?10, ?11, ?12, ?13,
                                ?14, ?15, ?16, ?17, ?18, ?19
                            )
                            ON CONFLICT(event_id) DO NOTHING",
                            params![
                                record.event_id,
                                i64::from(record.telemetry_schema_version),
                                format_ts(record.ts),
                                log_level_to_str(record.level),
                                record.event,
                                record.agent,
                                record.repo,
                                record.run_id,
                                record.workflow.as_str(),
                                record.stage.as_ref().map(fabrica_core::stage::StageId::as_str),
                                issue_i64,
                                record.issue_trace_id,
                                pr_i64,
                                record.base_sha,
                                record.head_sha,
                                record.merge_commit_sha,
                                record.copilot_session_id,
                                fields_json,
                                unit.and_then(TopologyEventUnit::workflow_run_id),
                            ],
                        )
                        .map_err(|err| {
                            TelemetryStoreError::Query(format!(
                                "failed inserting telemetry_events row: {err}"
                            ))
                        })?;

                    if inserted == 0 {
                        resp.duplicates += 1;
                        continue;
                    }

                    resp.accepted += 1;
                    let seq = tx.last_insert_rowid();
                    crate::active::project(&tx, seq, record)?;
                    if let Some(key) = MergeKey::from_record(record) {
                        enqueue_merge_ci(&tx, &key)?;
                    }
                    if fabrica_core::escalations::affects_escalations(&record.event) {
                        crate::escalations::on_event(&tx, record, issue_i64, pr_i64)?;
                    }
                    if let Some(unit) = unit {
                        topology::index_event(&tx, record, unit)?;
                    }
                    accepted_event_ids.push(record.event_id.clone());
                    accepted_event_seqs.push((record.event_id.clone(), seq));
                    if matches!(
                        record.event.as_str(),
                        events::RUNNER_HEARTBEAT | events::RUNNER_STOPPED
                    ) && !record.repo.trim().is_empty()
                        && !record.agent.trim().is_empty()
                    {
                        fleet_records.push((record, seq));
                    }
                    if let Some(participant) = derive_issue_participant(record) {
                        upsert_participant_tx(&tx, &participant)?;
                    }
                    project_execution_baseline(&tx, record)?;
                }

                let updated_fleet_states = project_fleet_batch(&tx, &fleet_records)?;

                tx.commit().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed committing ingest_events transaction: {err}"
                    ))
                })?;

                Ok(IngestEventsOutcome {
                    response: resp,
                    accepted_event_ids,
                    accepted_event_seqs,
                    projections_applied: true,
                    updated_fleet_states,
                })
            })
            .await
        })
    }

    fn ingest_metrics<'a>(
        &'a self,
        metrics: &'a [MetricRecord],
    ) -> BoxFuture<'a, Result<IngestResponse, TelemetryStoreError>> {
        let owned = metrics.to_vec();
        Box::pin(async move {
            self.with_conn(move |conn| {
                let tx = conn.transaction().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed starting ingest_metrics transaction: {err}"
                    ))
                })?;

                let mut resp = IngestResponse::default();

                for metric in &owned {
                    if metric.event_id.trim().is_empty()
                        || metric.name.trim().is_empty()
                        || !metric.value.is_finite()
                    {
                        resp.rejected += 1;
                        continue;
                    }

                    let repo = metric.labels.get("repo").cloned().unwrap_or_default();
                    let agent = metric.labels.get("agent").cloned().unwrap_or_default();
                    let labels_json = serde_json::to_string(&metric.labels).map_err(|err| {
                        TelemetryStoreError::Validation(format!(
                            "failed serializing metric labels: {err}"
                        ))
                    })?;

                    let inserted = tx
                        .execute(
                            "INSERT INTO telemetry_metrics (
                                metric_id, telemetry_schema_version, name, kind, value,
                                ts, repo, agent, labels_json
                            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                            ON CONFLICT(metric_id) DO NOTHING",
                            params![
                                metric.event_id,
                                i64::from(metric.telemetry_schema_version),
                                metric.name,
                                metric_kind_to_str(metric.kind),
                                metric.value,
                                format_ts(metric.ts),
                                repo,
                                agent,
                                labels_json,
                            ],
                        )
                        .map_err(|err| {
                            TelemetryStoreError::Query(format!(
                                "failed inserting telemetry_metrics row: {err}"
                            ))
                        })?;

                    if inserted == 0 {
                        resp.duplicates += 1;
                    } else {
                        resp.accepted += 1;
                    }
                }

                tx.commit().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed committing ingest_metrics transaction: {err}"
                    ))
                })?;

                Ok(resp)
            })
            .await
        })
    }

    fn insert_webhook(
        &self,
        delivery: WebhookDelivery,
    ) -> BoxFuture<'_, Result<WebhookInsert, TelemetryStoreError>> {
        Box::pin(self.with_conn(move |conn| {
            let changed = conn.execute(
                "INSERT INTO github_webhook_deliveries (app_id, delivery_id, received_at, receipt_json)
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT (app_id, delivery_id) DO NOTHING",
                params![
                    delivery.key.app_id.to_string(),
                    delivery.key.delivery_id.to_string(),
                    format_ts(delivery.received_at),
                    serde_json::to_string(&delivery.receipt).map_err(webhook_error)?,
                ],
            ).map_err(webhook_error)?;
            Ok(if changed == 1 { WebhookInsert::Inserted } else { WebhookInsert::Duplicate })
        }))
    }

    fn pending_webhooks(
        &self,
        retry_before: DateTime<Utc>,
        limit: u32,
    ) -> BoxFuture<'_, Result<Vec<PendingWebhook>, TelemetryStoreError>> {
        Box::pin(self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT app_id, delivery_id, received_at, receipt_json, attempts, last_attempt_at
                 FROM github_webhook_deliveries WHERE completed_at IS NULL
                   AND (last_attempt_at IS NULL OR last_attempt_at < ?1)
                 ORDER BY received_at, length(app_id), app_id, delivery_id LIMIT ?2",
            ).map_err(webhook_error)?;
            let mut rows = stmt
                .query(params![
                    format_ts(retry_before),
                    limit.min(MAX_PENDING_WEBHOOKS)
                ])
                .map_err(webhook_error)?;
            let mut pending = Vec::new();
            while let Some(row) = rows.next().map_err(webhook_error)? {
                let key = WebhookDeliveryKey {
                    app_id: get_col::<String>(row, "app_id")?
                        .parse()
                        .map_err(webhook_error)?,
                    delivery_id: get_col::<String>(row, "delivery_id")?
                        .parse()
                        .map_err(webhook_error)?,
                };
                pending.push(PendingWebhook {
                    delivery: WebhookDelivery {
                        key,
                        received_at: parse_ts(
                            &get_col::<String>(row, "received_at")?,
                            "received_at",
                        )?,
                        receipt: serde_json::from_str(&get_col::<String>(row, "receipt_json")?)
                            .map_err(|_| webhook_error("invalid normalized receipt"))?,
                    },
                    attempts: get_col(row, "attempts")?,
                    last_attempt_at: parse_opt_ts(
                        get_col(row, "last_attempt_at")?,
                        "last_attempt_at",
                    )?,
                });
            }
            Ok(pending)
        }))
    }

    fn checkpoint_github_sweep<'a>(
        &'a self,
        repo: &'a str,
        checkpoint: GitHubSweepCheckpoint,
    ) -> BoxFuture<'a, Result<GitHubSweepCheckpoint, TelemetryStoreError>> {
        let repo = repo.to_owned();
        Box::pin(self.with_conn(move |conn| {
            let (since, synced): (String, Option<String>) = conn.query_row(
                "INSERT INTO github_sweeps (repo, since_at, last_synced_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (repo) DO UPDATE SET
                   since_at = CASE WHEN excluded.last_synced_at > COALESCE(github_sweeps.last_synced_at, '')
                                   THEN excluded.since_at ELSE github_sweeps.since_at END,
                   last_synced_at = CASE WHEN excluded.last_synced_at > COALESCE(github_sweeps.last_synced_at, '')
                                         THEN excluded.last_synced_at ELSE github_sweeps.last_synced_at END
                 RETURNING since_at, last_synced_at",
                params![repo, format_ts(checkpoint.since), checkpoint.last_synced_at.map(format_ts)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).map_err(|e| TelemetryStoreError::Query(format!("GitHub sweep checkpoint: {e}")))?;
            Ok(GitHubSweepCheckpoint {
                since: parse_ts(&since, "since_at")?,
                last_synced_at: parse_opt_ts(synced, "last_synced_at")?,
            })
        }))
    }

    fn oldest_pending_webhook(
        &self,
    ) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, TelemetryStoreError>> {
        Box::pin(self.with_conn(|conn| {
            let oldest = conn.query_row(
                "SELECT MIN(received_at) FROM github_webhook_deliveries WHERE completed_at IS NULL",
                [], |row| row.get(0),
            ).map_err(webhook_error)?;
            parse_opt_ts(oldest, "received_at")
        }))
    }

    fn record_webhook_attempt(
        &self,
        key: WebhookDeliveryKey,
        attempted_at: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(self.with_conn(move |conn| {
            let changed = conn.execute(
                "UPDATE github_webhook_deliveries SET attempts = attempts + 1, last_attempt_at = ?3
                 WHERE app_id = ?1 AND delivery_id = ?2 AND completed_at IS NULL
                   AND (last_attempt_at IS NULL OR last_attempt_at < ?3)",
                params![key.app_id.to_string(), key.delivery_id.to_string(), format_ts(attempted_at)],
            ).map_err(webhook_error)?;
            if changed != 1 {
                return Err(webhook_error("attempt not recorded"));
            }
            Ok(())
        }))
    }

    fn complete_webhook(
        &self,
        key: WebhookDeliveryKey,
        attempted_at: DateTime<Utc>,
        completed_at: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<(), TelemetryStoreError>> {
        Box::pin(self.with_conn(move |conn| {
            let changed = conn.execute(
                "UPDATE github_webhook_deliveries SET completed_at = ?4, receipt_json = NULL
                 WHERE app_id = ?1 AND delivery_id = ?2 AND last_attempt_at = ?3 AND completed_at IS NULL",
                params![key.app_id.to_string(), key.delivery_id.to_string(), format_ts(attempted_at), format_ts(completed_at)],
            ).map_err(webhook_error)?;
            if changed != 1 {
                return Err(webhook_error("attempt no longer pending"));
            }
            Ok(())
        }))
    }

    fn expire_webhooks(
        &self,
        completed_before: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<usize, TelemetryStoreError>> {
        Box::pin(self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM github_webhook_deliveries WHERE completed_at < ?1",
                [format_ts(completed_before)],
            )
            .map_err(webhook_error)
        }))
    }

    fn pending_timeline_repairs<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<BTreeSet<GitHubTimelineTarget>, TelemetryStoreError>> {
        let repo = repo.to_owned();
        Box::pin(self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT entity_type, entity_number FROM github_timeline_events
                 WHERE repo = ?1 AND provisional = 1",
                )
                .map_err(webhook_error)?;
            let mut rows = stmt.query([repo]).map_err(webhook_error)?;
            let mut targets = BTreeSet::new();
            while let Some(row) = rows.next().map_err(webhook_error)? {
                let kind: String = get_col(row, "entity_type")?;
                let number = i64_to_u64(get_col(row, "entity_number")?, "entity_number")?;
                targets.insert(GitHubTimelineTarget::from_entity(&kind, number)?);
            }
            Ok(targets)
        }))
    }

    fn timeline_repair_batch(
        &self,
        after: Option<TimelineRepairKey>,
        limit: u32,
    ) -> BoxFuture<'_, Result<Vec<TimelineRepairKey>, TelemetryStoreError>> {
        Box::pin(self.with_conn(move |conn| {
            let (repo, target) = after.unwrap_or((String::new(), GitHubTimelineTarget::Issue(0)));
            let mut stmt = conn
                .prepare(
                    "SELECT repo, entity_type, entity_number FROM github_timeline_repairs
                 WHERE (repo, entity_type, entity_number) > (?1, ?2, ?3)
                 ORDER BY repo, entity_type, entity_number LIMIT ?4",
                )
                .map_err(webhook_error)?;
            let mut rows = stmt
                .query(params![
                    repo,
                    target.entity_type(),
                    u64_to_i64(target.number(), "entity_number")?,
                    limit.min(MAX_PENDING_WEBHOOKS)
                ])
                .map_err(webhook_error)?;
            let mut keys = Vec::new();
            while let Some(row) = rows.next().map_err(webhook_error)? {
                let kind: String = get_col(row, "entity_type")?;
                let n = i64_to_u64(get_col(row, "entity_number")?, "entity_number")?;
                keys.push((
                    get_col(row, "repo")?,
                    GitHubTimelineTarget::from_entity(&kind, n)?,
                ));
            }
            Ok(keys)
        }))
    }

    fn set_timeline_repair<'a>(
        &'a self,
        repo: &'a str,
        target: GitHubTimelineTarget,
        pending: bool,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
        let repo = repo.to_owned();
        Box::pin(self.with_conn(move |conn| {
            let sql = if pending {
                SCHEDULE_REPAIR
            } else {
                "DELETE FROM github_timeline_repairs WHERE repo = ?1 AND entity_type = ?2 AND entity_number = ?3"
            };
            conn.execute(sql, params![repo, target.entity_type(), u64_to_i64(target.number(), "entity_number")?])
                .map_err(webhook_error)?;
            Ok(())
        }))
    }

    fn apply_github_timeline(
        &self,
        batch: GitHubTimelineBatch,
    ) -> BoxFuture<'_, Result<usize, TelemetryStoreError>> {
        Box::pin(async move {
            self.with_conn(move |conn| {
                let tx = conn.transaction().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed starting upsert_github_timeline_events transaction: {err}"
                    ))
                })?;

                let mut affected = BTreeSet::new();
                if let Some(coverage) = batch.replacement_coverage()? {
                    let number = u64_to_i64(coverage.target.number(), "entity_number")?;
                    let removed = tx.execute(
                        "DELETE FROM github_timeline_events
                         WHERE repo = ?1 AND entity_type = ?2 AND entity_number = ?3
                           AND provisional = 1 AND occurred_at < ?4",
                        params![coverage.repo, coverage.target.entity_type(), number, format_ts(coverage.before)],
                    ).map_err(webhook_error)?;
                    if removed > 0 {
                        affected.insert((&coverage.repo, number, None));
                    }
                }
                for ev in &batch.events {
                    let entity_num = u64_to_i64(ev.entity_number, "entity_number")?;
                    let pr_num = opt_u64_to_i64(ev.pr_number, "pr_number")?;

                    if let Some(link) = batch.legacy_links.get(&ev.github_event_id) {
                        let source = u64_to_i64(link.source_pr, "pr_number")?;
                        let removed = tx.execute(
                            "DELETE FROM github_timeline_events
                             WHERE repo = ?1 AND entity_type = ?2 AND entity_number = ?3
                               AND github_event_id = ?4 AND event_type = 'connected'
                               AND occurred_at = ?5 AND actor IS ?6 AND pr_number = ?7
                               AND label_name IS ?8 AND merge_commit_sha IS ?9 AND state_reason IS ?10",
                            params![
                                ev.repo, ev.entity_type, entity_num, link.github_event_id,
                                format_ts(ev.occurred_at), ev.actor, source, ev.label_name,
                                ev.merge_commit_sha, ev.state_reason,
                            ],
                        ).map_err(|err| TelemetryStoreError::Query(format!(
                            "failed retiring legacy timeline connection: {err}"
                        )))?;
                        if removed > 0 {
                            affected.insert((&ev.repo, entity_num, Some(source)));
                        }
                    }

                    tx.execute(
                        "INSERT INTO github_timeline_events (
                            repo, entity_type, entity_number, github_event_id, event_type,
                            actor, label_name, pr_number, merge_commit_sha, state_reason, occurred_at, provisional
                        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                        ON CONFLICT(repo, entity_type, entity_number, github_event_id) DO UPDATE SET
                            event_type = excluded.event_type,
                            actor = excluded.actor,
                            label_name = excluded.label_name,
                            pr_number = excluded.pr_number,
                            merge_commit_sha = excluded.merge_commit_sha,
                            state_reason = excluded.state_reason,
                            occurred_at = excluded.occurred_at,
                            provisional = excluded.provisional",
                        params![
                            ev.repo,
                            ev.entity_type,
                            entity_num,
                            ev.github_event_id,
                            ev.event_type,
                            ev.actor,
                            ev.label_name,
                            pr_num,
                            ev.merge_commit_sha,
                            ev.state_reason,
                            format_ts(ev.occurred_at),
                            ev.is_provisional(),
                        ],
                    )
                    .map_err(|err| {
                        TelemetryStoreError::Query(format!(
                            "failed upserting github_timeline_events row: {err}"
                        ))
                    })?;
                    if fabrica_core::active_throughput::snapshot_pr(ev).is_some() {
                        tx.execute("INSERT INTO delivery_snapshots (repo, pr_number, merged_at, actor, sha)
                            VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (repo, pr_number) DO UPDATE SET
                            merged_at = excluded.merged_at, actor = excluded.actor, sha = excluded.sha",
                            params![ev.repo, pr_num, format_ts(ev.occurred_at), ev.actor, ev.merge_commit_sha])
                            .map_err(merge_ci_error)?;
                    }
                    if ev.is_provisional() {
                        tx.execute(SCHEDULE_REPAIR, params![ev.repo, ev.entity_type, entity_num])
                            .map_err(webhook_error)?;
                    }
                    affected.insert((&ev.repo, entity_num, pr_num));
                }
                for (repo, number, pr) in affected {
                    crate::escalations::refresh(&tx, repo, Some(number), pr)?;
                }

                tx.commit().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed committing upsert_github_timeline_events transaction: {err}"
                    ))
                })?;

                Ok(batch.events.len())
            })
            .await
        })
    }

    fn get_fleet_state<'a>(
        &'a self,
        repo: &'a str,
        agent: &'a str,
    ) -> BoxFuture<'a, Result<Option<AgentFleetStateRecord>, TelemetryStoreError>> {
        let repo = repo.to_owned();
        let agent = agent.to_owned();
        Box::pin(async move {
            self.with_conn(move |conn| get_fleet_state_conn(conn, &repo, &agent))
                .await
        })
    }

    fn upsert_fleet_state<'a>(
        &'a self,
        state: &'a AgentFleetStateRecord,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
        let state = state.clone();
        Box::pin(async move {
            self.with_conn(move |conn| upsert_fleet_state_conn(conn, &state))
                .await
        })
    }

    fn list_fleet_escalations<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<fabrica_core::escalations::FleetEscalations, TelemetryStoreError>>
    {
        let repo = repo.map(str::to_owned);
        let agent = agent.map(str::to_owned);
        Box::pin(self.with_conn(move |conn| {
            crate::escalations::list(conn, repo.as_deref(), agent.as_deref())
        }))
    }

    fn page_fleet_escalations(
        &self,
        query: fabrica_core::escalations::FleetEscalationQuery,
    ) -> BoxFuture<'_, Result<fabrica_core::escalations::FleetEscalationPage, TelemetryStoreError>>
    {
        Box::pin(self.with_conn(move |conn| crate::escalations::page(conn, query)))
    }

    fn list_fleet_agents<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<AgentFleetStateRecord>, TelemetryStoreError>> {
        let repo = repo.map(ToOwned::to_owned);
        let agent = agent.map(ToOwned::to_owned);
        Box::pin(async move {
            self.with_conn(move |conn| {
                let mut sql = format!("{AGENT_FLEET_STATE_SELECT} WHERE 1 = 1");
                let mut values: Vec<SqlValue> = Vec::new();
                if let Some(r) = repo {
                    values.push(SqlValue::Text(r));
                    let _ = write!(sql, " AND repo = ?{}", values.len());
                }
                if let Some(a) = agent {
                    values.push(SqlValue::Text(a));
                    let _ = write!(sql, " AND agent = ?{}", values.len());
                }
                sql.push_str(" ORDER BY last_seen_at DESC, repo ASC, agent ASC");

                let mut stmt = conn.prepare(&sql).map_err(|err| {
                    TelemetryStoreError::Query(format!("failed preparing list_fleet_agents: {err}"))
                })?;
                let mut rows = stmt.query(params_from_iter(values.iter())).map_err(|err| {
                    TelemetryStoreError::Query(format!("failed querying list_fleet_agents: {err}"))
                })?;

                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(|err| {
                    TelemetryStoreError::Query(format!("failed iterating list_fleet_agents: {err}"))
                })? {
                    out.push(decode_fleet_row(row)?);
                }
                Ok(out)
            })
            .await
        })
    }

    fn latest_event_seq(&self) -> BoxFuture<'_, Result<i64, TelemetryStoreError>> {
        Box::pin(async move {
            self.with_conn(|conn| {
                conn.query_row(
                    "SELECT COALESCE(MAX(seq), 0) FROM telemetry_events",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(|err| {
                    TelemetryStoreError::Query(format!("failed to query latest_event_seq: {err}"))
                })
            })
            .await
        })
    }

    fn list_events_after_seq<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
        after_seq: i64,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        let repo = repo.map(ToOwned::to_owned);
        let agent = agent.map(ToOwned::to_owned);
        Box::pin(async move {
            if limit == 0 {
                return Ok(Vec::new());
            }
            self.with_conn(move |conn| {
                let mut sql = format!("{TELEMETRY_EVENT_SELECT} WHERE seq > ?1");
                let mut values: Vec<SqlValue> = vec![SqlValue::Integer(after_seq)];
                if let Some(r) = repo {
                    values.push(SqlValue::Text(r));
                    let _ = write!(sql, " AND repo = ?{}", values.len());
                }
                if let Some(a) = agent {
                    values.push(SqlValue::Text(a));
                    let _ = write!(sql, " AND agent = ?{}", values.len());
                }
                let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
                values.push(SqlValue::Integer(limit_i64));
                let _ = write!(sql, " ORDER BY seq ASC LIMIT ?{}", values.len());

                let mut stmt = conn.prepare(&sql).map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed preparing list_events_after_seq: {err}"
                    ))
                })?;
                let mut rows = stmt.query(params_from_iter(values.iter())).map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed querying list_events_after_seq: {err}"
                    ))
                })?;

                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed iterating list_events_after_seq: {err}"
                    ))
                })? {
                    out.push(decode_stored_event(row)?);
                }
                Ok(out)
            })
            .await
        })
    }

    fn list_agent_events<'a>(
        &'a self,
        query: &'a TimeRangeQuery,
        pagination: &'a PaginationQuery,
    ) -> BoxFuture<'a, Result<EventsPageResponse, TelemetryStoreError>> {
        let query = query.clone();
        let pagination = pagination.clone();
        Box::pin(async move {
            if pagination.limit == Some(0) {
                return Ok(EventsPageResponse::default());
            }
            let cursor_seq = pagination
                .cursor
                .as_deref()
                .map(|raw| {
                    raw.parse::<i64>().map_err(|_| {
                        TelemetryStoreError::Validation(format!(
                            "invalid event pagination cursor '{raw}'"
                        ))
                    })
                })
                .transpose()?;
            let limit = effective_page_limit(pagination.limit);

            self.with_conn(move |conn| {
                let mut sql = format!("{TELEMETRY_EVENT_SELECT} WHERE 1 = 1");
                let mut values: Vec<SqlValue> = Vec::new();
                if let Some(r) = query.repo {
                    values.push(SqlValue::Text(r));
                    let _ = write!(sql, " AND repo = ?{}", values.len());
                }
                if let Some(a) = query.agent {
                    values.push(SqlValue::Text(a));
                    let _ = write!(sql, " AND agent = ?{}", values.len());
                }
                if let Some(from) = query.from {
                    values.push(SqlValue::Text(format_ts(from)));
                    let _ = write!(sql, " AND ts >= ?{}", values.len());
                }
                if let Some(to) = query.to {
                    values.push(SqlValue::Text(format_ts(to)));
                    let _ = write!(sql, " AND ts <= ?{}", values.len());
                }
                if let Some(seq) = cursor_seq {
                    values.push(SqlValue::Integer(seq));
                    let _ = write!(sql, " AND seq < ?{}", values.len());
                }

                let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
                values.push(SqlValue::Integer(fetch_limit));
                let _ = write!(sql, " ORDER BY seq DESC LIMIT ?{}", values.len());

                let mut stmt = conn.prepare(&sql).map_err(|err| {
                    TelemetryStoreError::Query(format!("failed preparing list_agent_events: {err}"))
                })?;
                let mut rows = stmt.query(params_from_iter(values.iter())).map_err(|err| {
                    TelemetryStoreError::Query(format!("failed querying list_agent_events: {err}"))
                })?;

                let mut events = Vec::new();
                while let Some(row) = rows.next().map_err(|err| {
                    TelemetryStoreError::Query(format!("failed iterating list_agent_events: {err}"))
                })? {
                    events.push(decode_stored_event(row)?);
                }

                let has_more = events.len() > limit;
                if has_more {
                    events.truncate(limit);
                }
                let next_cursor = if has_more {
                    events.last().map(|ev| ev.seq.to_string())
                } else {
                    None
                };

                Ok(EventsPageResponse {
                    events,
                    next_cursor,
                })
            })
            .await
        })
    }

    fn get_issue_events<'a>(
        &'a self,
        repo: &'a str,
        issue_trace_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        let repo = repo.to_owned();
        let trace_id = issue_trace_id.to_owned();
        Box::pin(async move {
            self.with_conn(move |conn| {
                let sql = format!(
                    "{TELEMETRY_EVENT_SELECT} \
                     WHERE repo = ?1 AND issue_trace_id = ?2 \
                     ORDER BY ts ASC, seq ASC"
                );
                let mut stmt = conn.prepare(&sql).map_err(|err| {
                    TelemetryStoreError::Query(format!("failed preparing get_issue_events: {err}"))
                })?;

                let mut rows = stmt.query(params![repo, trace_id]).map_err(|err| {
                    TelemetryStoreError::Query(format!("failed querying get_issue_events: {err}"))
                })?;

                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(|err| {
                    TelemetryStoreError::Query(format!("failed iterating get_issue_events: {err}"))
                })? {
                    out.push(decode_stored_event(row)?);
                }
                Ok(out)
            })
            .await
        })
    }

    fn get_workflow_run_events<'a>(
        &'a self,
        repo: &'a str,
        workflow: &'a WorkflowId,
        workflow_run_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        let key = (
            repo.to_owned(),
            workflow.to_string(),
            workflow_run_id.to_owned(),
        );
        Box::pin(async move {
            self.with_conn(move |conn| {
                let sql = format!("{TELEMETRY_EVENT_SELECT} WHERE repo = ?1 AND workflow = ?2 AND workflow_run_id = ?3 ORDER BY ts, seq");
                let mut stmt = conn.prepare(&sql).map_err(topology::db_error)?;
                let mut rows = stmt.query(key).map_err(topology::db_error)?;
                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(topology::db_error)? {
                    out.push(decode_stored_event(row)?);
                }
                Ok(out)
            }).await
        })
    }

    fn write_unit_topology_projection<'a>(
        &'a self,
        projection: &'a UnitTopologyProjection,
        lifecycle: Option<&'a IssueLifecycleSummary>,
        mode: TopologyWrite,
    ) -> BoxFuture<'a, Result<bool, TelemetryStoreError>> {
        let projection = projection.clone();
        let lifecycle = lifecycle.cloned();
        Box::pin(
            self.with_conn(move |conn| {
                topology::replace(conn, &projection, lifecycle.as_ref(), mode)
            }),
        )
    }

    fn list_observed_workflows<'a>(
        &'a self,
        range: &'a TimeRangeQuery,
    ) -> BoxFuture<'a, Result<Vec<ObservedWorkflow>, TelemetryStoreError>> {
        let range = range.clone();
        Box::pin(self.with_conn(move |conn| topology::observed(conn, &range)))
    }

    fn query_topology_projections<'a>(
        &'a self,
        query: &'a TopologyQuery,
        unit_limit: usize,
    ) -> BoxFuture<'a, Result<TopologyProjectionPage, TelemetryStoreError>> {
        let query = query.clone();
        Box::pin(self.with_conn(move |conn| topology::page(conn, &query, unit_limit)))
    }

    fn topology_backfill_batch<'a>(
        &'a self,
        repos: &'a [String],
        after: Option<&'a TopologyBackfillUnit>,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<TopologyBackfillUnit>, TelemetryStoreError>> {
        let repos = repos.to_vec();
        let after = after.cloned();
        Box::pin(
            self.with_conn(move |conn| topology::backfill(conn, &repos, after.as_ref(), limit)),
        )
    }

    fn get_issue_github_timeline<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Vec<StoredGitHubTimelineEvent>, TelemetryStoreError>> {
        let repo = repo.to_owned();
        Box::pin(async move {
            let issue_i64 = u64_to_i64(issue_number, "issue_number")?;
            self.with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT repo, entity_type, entity_number, github_event_id, event_type,
                                actor, label_name, pr_number, merge_commit_sha, state_reason, occurred_at
                         FROM github_timeline_events
                         WHERE repo = ?1
                           AND (
                               (entity_type = 'issue' AND entity_number = ?2)
                               OR (
                                   entity_type = 'pr'
                                   AND github_event_id != 'snapshot:pr:' || entity_number || ':merged'
                                   AND entity_number IN (
                                       SELECT pr_number FROM issue_lifecycles
                                       WHERE repo = ?1 AND issue_number = ?2 AND pr_number IS NOT NULL
                                   )
                               )
                           )
                         ORDER BY occurred_at ASC, github_event_id ASC, entity_type ASC, entity_number ASC",
                    )
                    .map_err(|err| {
                        TelemetryStoreError::Query(format!(
                            "failed preparing get_issue_github_timeline: {err}"
                        ))
                    })?;

                let mut rows = stmt.query(params![repo, issue_i64]).map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed querying get_issue_github_timeline: {err}"
                    ))
                })?;

                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed iterating get_issue_github_timeline: {err}"
                    ))
                })? {
                    out.push(decode_github_timeline_row(row)?);
                }
                Ok(out)
            })
            .await
        })
    }

    fn list_pr_issue_candidates<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
    ) -> BoxFuture<'a, Result<BTreeSet<u64>, TelemetryStoreError>> {
        let repo = repo.to_owned();
        Box::pin(self.with_conn(move |conn| {
            let pr = u64_to_i64(pr, "pr_number")?;
            let mut stmt = conn
                .prepare(
                    "SELECT issue_number FROM telemetry_events
                 WHERE repo = ?1 AND pr_number = ?2 AND issue_number > 0
                 UNION
                 SELECT entity_number FROM github_timeline_events
                 WHERE repo = ?1 AND pr_number = ?2 AND entity_type = 'issue'
                   AND lower(event_type) = 'connected' AND entity_number != ?2",
                )
                .map_err(webhook_error)?;
            let mut rows = stmt.query(params![repo, pr]).map_err(webhook_error)?;
            let mut issues = BTreeSet::new();
            while let Some(row) = rows.next().map_err(webhook_error)? {
                issues.insert(i64_to_u64(get_col(row, "issue_number")?, "issue_number")?);
            }
            Ok(issues)
        }))
    }

    fn list_github_work_events<'a>(
        &'a self,
        repo: &'a str,
        numbers: &'a [u64],
    ) -> BoxFuture<'a, Result<Vec<StoredGitHubTimelineEvent>, TelemetryStoreError>> {
        let repo = repo.to_owned();
        Box::pin(async move {
            if numbers.is_empty() {
                return Ok(Vec::new());
            }
            for &n in numbers {
                u64_to_i64(n, "entity_number")?;
            }
            let numbers = serde_json::to_string(numbers)
                .map_err(|e| TelemetryStoreError::Query(format!("encoding work numbers: {e}")))?;
            self.with_conn(move |conn| {
                let error = |e| TelemetryStoreError::Query(format!("failed to list_github_work_events: {e}"));
                let mut stmt = conn.prepare(
                    "WITH numbers AS (SELECT value FROM json_each(?2))
                     SELECT repo, entity_type, entity_number, github_event_id, event_type,
                            actor, label_name, pr_number, merge_commit_sha, state_reason, occurred_at
                     FROM github_timeline_events
                     WHERE repo = ?1 AND entity_type IN ('issue', 'pr')
                       AND event_type IN ('labeled', 'unlabeled', 'closed', 'reopened', 'merged', 'reviewed')
                       AND (entity_number IN numbers OR (event_type = 'merged' AND pr_number IN numbers))",
                ).map_err(error)?;
                let mut rows = stmt.query(params![repo, numbers]).map_err(error)?;
                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(error)? {
                    out.push(decode_github_timeline_row(row)?);
                }
                Ok(out)
            }).await
        })
    }

    fn list_issue_lifecycles_scoped<'a>(
        &'a self,
        query: &'a IssuesQuery,
        pagination: &'a PaginationQuery,
        keys: Option<&'a BTreeSet<IssueLifecycleKey>>,
    ) -> BoxFuture<'a, Result<IssuesListResponse, TelemetryStoreError>> {
        let query = query.clone();
        let pagination = pagination.clone();
        Box::pin(async move {
            let cursor = query.decode_cursor(&pagination, LegacyIssuesCursor::Delimited)?;
            if pagination.limit == Some(0) {
                return Ok(IssuesListResponse::default());
            }
            let limit = effective_page_limit(pagination.limit);
            let keys_json = keys
                .map(serde_json::to_string)
                .transpose()
                .map_err(|e| TelemetryStoreError::Query(format!("encoding issue keys: {e}")))?;

            self.with_conn(move |conn| {
                let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
                let (sql, values) = build_list_issue_lifecycles_sql(
                    &query,
                    cursor.as_ref(),
                    fetch_limit,
                    keys_json,
                );

                let mut stmt = conn.prepare(&sql).map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed preparing list_issue_lifecycles: {err}"
                    ))
                })?;
                let mut rows = stmt.query(params_from_iter(values.iter())).map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed querying list_issue_lifecycles: {err}"
                    ))
                })?;

                let mut issues = Vec::new();
                while let Some(row) = rows.next().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed iterating list_issue_lifecycles: {err}"
                    ))
                })? {
                    issues.push(decode_issue_lifecycle_row(row)?);
                }

                query.finish_page(issues, limit)
            })
            .await
        })
    }

    fn activity_spend<'a>(
        &'a self,
        query: &'a fabrica_core::activity_spend::ActivitySpendQuery,
    ) -> BoxFuture<
        'a,
        Result<fabrica_core::activity_spend::ActivitySpendSnapshot, TelemetryStoreError>,
    > {
        let query = query.clone();
        Box::pin(self.with_conn(move |conn| crate::activity_spend::read(conn, query)))
    }

    fn delivery_costs<'a>(
        &'a self,
        query: &'a fabrica_core::delivery_cost::DeliveryCostQuery,
    ) -> BoxFuture<'a, Result<fabrica_core::delivery_cost::DeliveryCostSnapshot, TelemetryStoreError>>
    {
        let query = query.clone();
        Box::pin(self.with_conn(move |conn| crate::delivery_cost::read(conn, query)))
    }

    fn requirement_costs<'a>(
        &'a self,
        query: &'a fabrica_core::requirement_cost::RequirementCostQuery,
    ) -> BoxFuture<
        'a,
        Result<fabrica_core::requirement_cost::RequirementCostSnapshot, TelemetryStoreError>,
    > {
        let query = query.clone();
        Box::pin(self.with_conn(move |conn| crate::delivery_cost::requirements(conn, &query)))
    }

    fn list_merged_issue_throughput_records<'a>(
        &'a self,
        repo: Option<&'a str>,
        agent: Option<&'a str>,
        workflow: Option<&'a WorkflowId>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<MergedIssueThroughputRecord>, TelemetryStoreError>> {
        let repo = repo.map(ToOwned::to_owned);
        let agent = agent.map(ToOwned::to_owned);
        let workflow = workflow.cloned();
        Box::pin(async move {
            if from > to {
                return Err(TelemetryStoreError::Validation(
                    "`from` must not be later than `to`".to_string(),
                ));
            }
            self.with_conn(move |conn| {
                let (sql, values) = build_list_merged_issue_throughput_records_sql(
                    repo.as_deref(),
                    agent.as_deref(),
                    workflow.as_ref(),
                    from,
                    to,
                );
                let mut stmt = conn.prepare(&sql).map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed preparing list_merged_issue_throughput_records: {err}"
                    ))
                })?;
                let mut rows = stmt.query(params_from_iter(values.iter())).map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed querying list_merged_issue_throughput_records: {err}"
                    ))
                })?;

                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed iterating list_merged_issue_throughput_records: {err}"
                    ))
                })? {
                    out.push(decode_merged_issue_throughput_row(row)?);
                }
                Ok(out)
            })
            .await
        })
    }

    fn upsert_issue_lifecycle<'a>(
        &'a self,
        summary: &'a IssueLifecycleSummary,
    ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
        let s = summary.clone();
        Box::pin(async move {
            self.with_conn(move |conn| {
                let tx = conn.transaction().map_err(topology::db_error)?;
                upsert_lifecycle(&tx, &s)?;
                tx.commit().map_err(topology::db_error)
            })
            .await
        })
    }

    fn upsert_issue_participants<'a>(
        &'a self,
        participants: &'a [IssueParticipantRecord],
    ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
        let owned = participants.to_vec();
        Box::pin(async move {
            self.with_conn(move |conn| {
                let tx = conn.transaction().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed starting upsert_issue_participants transaction: {err}"
                    ))
                })?;

                for participant in &owned {
                    upsert_participant_tx(&tx, participant)?;
                }

                tx.commit().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed committing upsert_issue_participants transaction: {err}"
                    ))
                })?;

                Ok(owned.len())
            })
            .await
        })
    }

    fn list_issue_participants<'a>(
        &'a self,
        query: &'a TimeRangeQuery,
        role: Option<AgentIssueRole>,
    ) -> BoxFuture<'a, Result<Vec<IssueParticipantRecord>, TelemetryStoreError>> {
        let query = query.clone();
        Box::pin(async move {
            self.with_conn(move |conn| {
                let mut sql = String::from(
                    "SELECT repo, issue_number, issue_trace_id, agent, role, first_seen_at, last_seen_at
                     FROM issue_participants
                     WHERE 1 = 1",
                );
                let mut values: Vec<SqlValue> = Vec::new();
                if let Some(r) = query.repo {
                    values.push(SqlValue::Text(r));
                    let _ = write!(sql, " AND repo = ?{}", values.len());
                }
                if let Some(a) = query.agent {
                    values.push(SqlValue::Text(a));
                    let _ = write!(sql, " AND agent = ?{}", values.len());
                }
                if let Some(from) = query.from {
                    values.push(SqlValue::Text(format_ts(from)));
                    let _ = write!(sql, " AND last_seen_at >= ?{}", values.len());
                }
                if let Some(to) = query.to {
                    values.push(SqlValue::Text(format_ts(to)));
                    let _ = write!(sql, " AND first_seen_at <= ?{}", values.len());
                }
                if let Some(role_val) = role {
                    values.push(SqlValue::Text(agent_role_to_str(role_val).to_string()));
                    let _ = write!(sql, " AND role = ?{}", values.len());
                }
                sql.push_str(" ORDER BY last_seen_at DESC, repo ASC, issue_number DESC, role ASC");

                let mut stmt = conn.prepare(&sql).map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed preparing list_issue_participants: {err}"
                    ))
                })?;
                let mut rows = stmt
                    .query(params_from_iter(values.iter()))
                    .map_err(|err| {
                        TelemetryStoreError::Query(format!(
                            "failed querying list_issue_participants: {err}"
                        ))
                    })?;

                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed iterating list_issue_participants: {err}"
                    ))
                })? {
                    out.push(decode_participant_row(row)?);
                }
                Ok(out)
            })
            .await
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
            let keys_json = serde_json::to_string(keys)
                .map_err(|e| TelemetryStoreError::Query(format!("encoding issue keys: {e}")))?;
            self.with_conn(move |conn| {
                let query_err = |e| {
                    TelemetryStoreError::Query(format!("failed to list_issue_authors_for_keys: {e}"))
                };
                let mut stmt = conn.prepare(
                    "SELECT repo, issue_number, issue_trace_id, agent, role, first_seen_at, last_seen_at
                     FROM issue_participants WHERE role = 'author' AND (repo, issue_number) IN (
                        SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]') FROM json_each(?1)
                     )",
                ).map_err(query_err)?;
                let mut rows = stmt.query([keys_json]).map_err(query_err)?;
                let mut authors = Vec::new();
                while let Some(row) = rows.next().map_err(query_err)? {
                    authors.push(decode_participant_row(row)?);
                }
                Ok(authors)
            })
            .await
        })
    }

    fn insert_execution_baselines<'a>(
        &'a self,
        baselines: &'a [ExecutionBaselineRecord],
    ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
        let owned = baselines.to_vec();
        Box::pin(async move {
            self.with_conn(move |conn| {
                let tx = conn.transaction().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed starting insert_execution_baselines transaction: {err}"
                    ))
                })?;

                let mut inserted_total = 0usize;
                for rec in &owned {
                    if rec.event_id.trim().is_empty() {
                        return Err(TelemetryStoreError::Validation(
                            "execution baseline event_id must not be empty".to_string(),
                        ));
                    }
                    inserted_total += insert_baseline_tx(&tx, rec)?;
                }

                tx.commit().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed committing insert_execution_baselines transaction: {err}"
                    ))
                })?;

                Ok(inserted_total)
            })
            .await
        })
    }

    fn query_execution_baselines<'a>(
        &'a self,
        source: Option<BaselineSourceFilter<'a>>,
        query: &'a TimeRangeQuery,
    ) -> BoxFuture<'a, Result<Vec<ExecutionBaselineRecord>, TelemetryStoreError>> {
        enum OwnedSourceFilter {
            Exact(String),
            Family(&'static [&'static str]),
        }

        let source_filter = source.map(|filter| match filter {
            BaselineSourceFilter::Exact(src) => OwnedSourceFilter::Exact(src.to_owned()),
            BaselineSourceFilter::CommandFamily => {
                OwnedSourceFilter::Family(COMMAND_BASELINE_SOURCES)
            }
            BaselineSourceFilter::CiFamily => OwnedSourceFilter::Family(CI_BASELINE_SOURCES),
        });
        let query = query.clone();
        Box::pin(async move {
            self.with_conn(move |conn| {
                let mut sql = String::from(
                    "SELECT COALESCE(event_id, '') AS event_id, repo, agent, source, category, command_fingerprint,
                            check_name, cache_state, host_profile_hash, runner_label, branch_context,
                            base_sha, head_sha, merge_commit_sha, duration_ms, exit_code,
                            conclusion, ts
                     FROM execution_baselines
                     WHERE 1 = 1",
                );
                let mut values: Vec<SqlValue> = Vec::new();
                if let Some(filter) = source_filter {
                    match filter {
                        OwnedSourceFilter::Exact(src) => {
                            values.push(SqlValue::Text(src));
                            let _ = write!(sql, " AND source = ?{}", values.len());
                        }
                        OwnedSourceFilter::Family(sources) => {
                            sql.push_str(" AND source IN (");
                            for (idx, src) in sources.iter().enumerate() {
                                if idx > 0 {
                                    sql.push_str(", ");
                                }
                                values.push(SqlValue::Text((*src).to_string()));
                                let _ = write!(sql, "?{}", values.len());
                            }
                            sql.push(')');
                        }
                    }
                }
                if let Some(r) = query.repo {
                    values.push(SqlValue::Text(r));
                    let _ = write!(sql, " AND repo = ?{}", values.len());
                }
                if let Some(a) = query.agent {
                    values.push(SqlValue::Text(a));
                    let _ = write!(sql, " AND agent = ?{}", values.len());
                }
                if let Some(from) = query.from {
                    values.push(SqlValue::Text(format_ts(from)));
                    let _ = write!(sql, " AND ts >= ?{}", values.len());
                }
                if let Some(to) = query.to {
                    values.push(SqlValue::Text(format_ts(to)));
                    let _ = write!(sql, " AND ts <= ?{}", values.len());
                }
                sql.push_str(" ORDER BY ts DESC, id DESC");

                let mut stmt = conn.prepare(&sql).map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed preparing query_execution_baselines: {err}"
                    ))
                })?;
                let mut rows = stmt.query(params_from_iter(values.iter())).map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed querying query_execution_baselines: {err}"
                    ))
                })?;

                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed iterating query_execution_baselines: {err}"
                    ))
                })? {
                    out.push(decode_baseline_row(row)?);
                }
                Ok(out)
            })
            .await
        })
    }

    fn list_events_by_names<'a>(
        &'a self,
        event_names: &'a [&'a str],
        query: &'a TimeRangeQuery,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        let names: Vec<String> = event_names.iter().map(|s| (*s).to_owned()).collect();
        let query = query.clone();
        Box::pin(async move {
            if names.is_empty() {
                return Ok(Vec::new());
            }
            self.with_conn(move |conn| {
                let mut sql = format!("{TELEMETRY_EVENT_SELECT} WHERE event IN (");
                let mut values: Vec<SqlValue> = Vec::with_capacity(names.len() + 4);
                for (idx, name) in names.into_iter().enumerate() {
                    if idx > 0 {
                        sql.push_str(", ");
                    }
                    values.push(SqlValue::Text(name));
                    let _ = write!(sql, "?{}", values.len());
                }
                sql.push(')');

                if let Some(r) = query.repo {
                    values.push(SqlValue::Text(r));
                    let _ = write!(sql, " AND repo = ?{}", values.len());
                }
                if let Some(a) = query.agent {
                    values.push(SqlValue::Text(a));
                    let _ = write!(sql, " AND agent = ?{}", values.len());
                }
                if let Some(from) = query.from {
                    values.push(SqlValue::Text(format_ts(from)));
                    let _ = write!(sql, " AND ts >= ?{}", values.len());
                }
                if let Some(to) = query.to {
                    values.push(SqlValue::Text(format_ts(to)));
                    let _ = write!(sql, " AND ts <= ?{}", values.len());
                }
                sql.push_str(" ORDER BY ts ASC, seq ASC");

                let mut stmt = conn.prepare(&sql).map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed preparing list_events_by_names: {err}"
                    ))
                })?;
                let mut rows = stmt.query(params_from_iter(values.iter())).map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed querying list_events_by_names: {err}"
                    ))
                })?;

                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed iterating list_events_by_names: {err}"
                    ))
                })? {
                    out.push(decode_stored_event(row)?);
                }
                Ok(out)
            })
            .await
        })
    }

    fn list_events_for_work_items<'a>(
        &'a self,
        event_names: &'a [&'a str],
        work_items: &'a [EventWorkItemFilter],
        to: Option<DateTime<Utc>>,
    ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
        let names: Vec<String> = event_names
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let deduped_items: Vec<EventWorkItemFilter> = work_items
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Box::pin(async move {
            if names.is_empty() || deduped_items.is_empty() {
                return Ok(Vec::new());
            }
            self.with_conn(move |conn| {
                let chunks: Vec<&[EventWorkItemFilter]> =
                    deduped_items.chunks(MAX_WORK_ITEMS_PER_BATCH).collect();
                let multi_chunk = chunks.len() > 1;
                let mut seen_seqs: HashSet<i64> = HashSet::new();
                let mut out = Vec::new();
                let to_str = to.map(format_ts);

                for chunk in chunks {
                    let (sql, values) =
                        build_list_events_for_work_items_sql(&names, chunk, to_str.as_deref())?;

                    let mut stmt = conn.prepare(&sql).map_err(|err| {
                        TelemetryStoreError::Query(format!(
                            "failed preparing list_events_for_work_items: {err}"
                        ))
                    })?;
                    let mut rows = stmt.query(params_from_iter(values.iter())).map_err(|err| {
                        TelemetryStoreError::Query(format!(
                            "failed querying list_events_for_work_items: {err}"
                        ))
                    })?;

                    while let Some(row) = rows.next().map_err(|err| {
                        TelemetryStoreError::Query(format!(
                            "failed iterating list_events_for_work_items: {err}"
                        ))
                    })? {
                        let ev = decode_stored_event(row)?;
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
            .await
        })
    }

    fn get_issue_lifecycle<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Option<IssueLifecycleSummary>, TelemetryStoreError>> {
        let repo = repo.to_owned();
        Box::pin(self.with_conn(move |conn| read_lifecycle(conn, &repo, issue_number)))
    }

    fn get_issue_lifecycles_batch<'a>(
        &'a self,
        keys: &'a [IssueLifecycleKey],
    ) -> BoxFuture<'a, Result<IssueLifecycleMap, TelemetryStoreError>> {
        let deduped_keys: Vec<(String, u64)> = keys
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Box::pin(async move {
            if deduped_keys.is_empty() {
                return Ok(BTreeMap::new());
            }
            let validated_keys: Vec<(String, i64)> = deduped_keys
                .into_iter()
                .map(|(repo, issue_number)| Ok((repo, u64_to_i64(issue_number, "issue_number")?)))
                .collect::<Result<_, TelemetryStoreError>>()?;

            self.with_conn(move |conn| {
                let mut out: BTreeMap<(String, u64), IssueLifecycleSummary> = BTreeMap::new();

                for chunk in validated_keys.chunks(MAX_WORK_ITEMS_PER_BATCH) {
                    let mut by_repo: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
                    for (repo, issue_i64) in chunk {
                        by_repo.entry(repo.as_str()).or_default().push(*issue_i64);
                    }

                    let base = ISSUE_LIFECYCLE_SELECT.as_str();
                    let mut sql = format!("{base} WHERE ");
                    let mut values: Vec<SqlValue> = Vec::with_capacity(chunk.len() + by_repo.len());

                    for (repo_idx, (repo, issue_numbers)) in by_repo.into_iter().enumerate() {
                        if repo_idx > 0 {
                            sql.push_str(" OR ");
                        }
                        values.push(SqlValue::Text(repo.to_owned()));
                        let _ = write!(sql, "(repo = ?{} AND issue_number IN (", values.len());
                        for (idx, issue_i64) in issue_numbers.into_iter().enumerate() {
                            if idx > 0 {
                                sql.push_str(", ");
                            }
                            values.push(SqlValue::Integer(issue_i64));
                            let _ = write!(sql, "?{}", values.len());
                        }
                        sql.push_str("))");
                    }

                    let mut stmt = conn.prepare(&sql).map_err(|err| {
                        TelemetryStoreError::Query(format!(
                            "failed preparing get_issue_lifecycles_batch: {err}"
                        ))
                    })?;
                    let mut rows = stmt.query(params_from_iter(values.iter())).map_err(|err| {
                        TelemetryStoreError::Query(format!(
                            "failed querying get_issue_lifecycles_batch: {err}"
                        ))
                    })?;

                    while let Some(row) = rows.next().map_err(|err| {
                        TelemetryStoreError::Query(format!(
                            "failed iterating get_issue_lifecycles_batch: {err}"
                        ))
                    })? {
                        let summary = decode_issue_lifecycle_row(row)?;
                        out.insert((summary.repo.clone(), summary.issue_number), summary);
                    }
                }

                Ok(out)
            })
            .await
        })
    }

    fn delete_issue_lifecycle<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<bool, TelemetryStoreError>> {
        let repo = repo.to_owned();
        Box::pin(async move {
            let issue_i64 = u64_to_i64(issue_number, "issue_number")?;
            self.with_conn(move |conn| {
                let tx = conn.transaction().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed starting delete_issue_lifecycle transaction: {err}"
                    ))
                })?;

                tx.execute(
                    "DELETE FROM workflow_units WHERE repo = ?1 AND issue_number = ?2",
                    params![&repo, issue_i64],
                )
                .map_err(topology::db_error)?;
                let deleted_lifecycles = tx
                    .execute(
                        "DELETE FROM issue_lifecycles WHERE repo = ?1 AND issue_number = ?2",
                        params![&repo, issue_i64],
                    )
                    .map_err(|err| {
                        TelemetryStoreError::Query(format!(
                            "failed deleting issue_lifecycles: {err}"
                        ))
                    })?;

                if deleted_lifecycles > 0 {
                    crate::escalations::refresh(&tx, &repo, Some(issue_i64), None)?;
                }
                let deleted_participants = tx
                    .execute(
                        "DELETE FROM issue_participants WHERE repo = ?1 AND issue_number = ?2",
                        params![&repo, issue_i64],
                    )
                    .map_err(|err| {
                        TelemetryStoreError::Query(format!(
                            "failed deleting issue_participants: {err}"
                        ))
                    })?;

                tx.commit().map_err(|err| {
                    TelemetryStoreError::Query(format!(
                        "failed committing delete_issue_lifecycle transaction: {err}"
                    ))
                })?;

                Ok(deleted_lifecycles > 0 || deleted_participants > 0)
            })
            .await
        })
    }

    fn list_known_repos(&self) -> BoxFuture<'_, Result<Vec<String>, TelemetryStoreError>> {
        Box::pin(async move {
            self.with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT repo FROM (
                            SELECT DISTINCT repo FROM agent_fleet_state WHERE TRIM(repo) <> ''
                            UNION
                            SELECT DISTINCT repo FROM issue_lifecycles WHERE TRIM(repo) <> ''
                            UNION
                            SELECT DISTINCT repo FROM telemetry_events WHERE TRIM(repo) <> ''
                        ) AS known_repos
                        ORDER BY repo ASC",
                    )
                    .map_err(|err| {
                        TelemetryStoreError::Query(format!(
                            "failed preparing list_known_repos: {err}"
                        ))
                    })?;

                let mut rows = stmt.query([]).map_err(|err| {
                    TelemetryStoreError::Query(format!("failed querying list_known_repos: {err}"))
                })?;

                let mut repos = Vec::new();
                while let Some(row) = rows.next().map_err(|err| {
                    TelemetryStoreError::Query(format!("failed iterating list_known_repos: {err}"))
                })? {
                    let repo: String = row.get(0).map_err(|err| {
                        TelemetryStoreError::Query(format!(
                            "failed reading repo in list_known_repos: {err}"
                        ))
                    })?;
                    repos.push(repo);
                }
                Ok(repos)
            })
            .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;
    use fabrica_core::config::LogLevel;
    use fabrica_core::stage::{Stage, StageId};
    use fabrica_core::telemetry::{RunnerState, WorkflowId};
    use fabrica_core::telemetry_api::IssueLifecycleStatus;

    fn decode_test_row<T>(
        sql: &str,
        decode: fn(&Row<'_>) -> Result<T, TelemetryStoreError>,
    ) -> Result<T, TelemetryStoreError> {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        let mut stmt = conn.prepare(sql).expect("prepare projection");
        let mut rows = stmt.query([]).expect("query");
        decode(rows.next().expect("next").expect("row"))
    }

    #[test]
    fn decode_baseline_row_reads_reversed_projection() {
        let decoded = decode_test_row(
            "SELECT '2026-12-12T10:15:30Z' AS ts, 'failure' AS conclusion, 2 AS exit_code,
                    1234 AS duration_ms, 'merge333' AS merge_commit_sha, 'head222' AS head_sha,
                    'base111' AS base_sha, 'feature' AS branch_context, 'linux' AS runner_label,
                    'host-7' AS host_profile_hash, 'warm' AS cache_state, 'build' AS check_name,
                    'cmd-42' AS command_fingerprint, 'compile' AS category, 'ci' AS source,
                    'agent-a' AS agent, 'octo/demo' AS repo, COALESCE(NULL, '') AS event_id",
            decode_baseline_row,
        )
        .expect("decode by name");

        assert_eq!(decoded.event_id, "");
        assert_eq!(decoded.repo, "octo/demo");
        assert_eq!(decoded.agent, "agent-a");
        assert_eq!(decoded.source, "ci");
        assert_eq!(decoded.category.as_deref(), Some("compile"));
        assert_eq!(decoded.command_fingerprint.as_deref(), Some("cmd-42"));
        assert_eq!(decoded.check_name.as_deref(), Some("build"));
        assert_eq!(decoded.cache_state.as_deref(), Some("warm"));
        assert_eq!(decoded.host_profile_hash.as_deref(), Some("host-7"));
        assert_eq!(decoded.runner_label.as_deref(), Some("linux"));
        assert_eq!(decoded.branch_context.as_deref(), Some("feature"));
        assert_eq!(decoded.base_sha.as_deref(), Some("base111"));
        assert_eq!(decoded.head_sha.as_deref(), Some("head222"));
        assert_eq!(decoded.merge_commit_sha.as_deref(), Some("merge333"));
        assert_eq!(decoded.duration_ms, 1234);
        assert_eq!(decoded.exit_code, Some(2));
        assert_eq!(decoded.conclusion.as_deref(), Some("failure"));
        assert_eq!(
            decoded.ts,
            "2026-12-12T10:15:30Z".parse::<DateTime<Utc>>().unwrap()
        );
    }

    #[test]
    fn decode_baseline_row_reports_missing_event_id_alias() {
        let err = decode_test_row(
            "SELECT COALESCE(NULL, ''), 1234 AS duration_ms, NULL AS exit_code,
                    NULL AS conclusion, '2026-12-12T10:15:30Z' AS ts",
            decode_baseline_row,
        )
        .expect_err("missing event_id alias should fail");
        assert!(err.to_string().contains("failed reading event_id"), "{err}");
    }

    #[test]
    fn decode_github_timeline_row_reads_reversed_projection() {
        let decoded = decode_test_row(
            "SELECT '2026-12-12T10:15:30Z' AS occurred_at, 'completed' AS state_reason,
                    'merge333' AS merge_commit_sha, 201 AS pr_number, 'ready' AS label_name,
                    'agent-b' AS actor, 'closed' AS event_type, 'gh-42' AS github_event_id,
                    140 AS entity_number, 'issue' AS entity_type, 'octo/demo' AS repo",
            decode_github_timeline_row,
        )
        .expect("decode by name");

        assert_eq!(decoded.repo, "octo/demo");
        assert_eq!(decoded.entity_type, "issue");
        assert_eq!(decoded.entity_number, 140);
        assert_eq!(decoded.github_event_id, "gh-42");
        assert_eq!(decoded.event_type, "closed");
        assert_eq!(decoded.actor.as_deref(), Some("agent-b"));
        assert_eq!(decoded.label_name.as_deref(), Some("ready"));
        assert_eq!(decoded.pr_number, Some(201));
        assert_eq!(decoded.merge_commit_sha.as_deref(), Some("merge333"));
        assert_eq!(decoded.state_reason.as_deref(), Some("completed"));
        assert_eq!(
            decoded.occurred_at,
            "2026-12-12T10:15:30Z".parse::<DateTime<Utc>>().unwrap()
        );
    }

    #[test]
    fn decode_github_timeline_row_reports_missing_occurred_at() {
        let err = decode_test_row("SELECT 'octo/demo' AS repo", decode_github_timeline_row)
            .expect_err("missing occurred_at should fail");
        assert!(
            err.to_string().contains("failed reading occurred_at"),
            "{err}"
        );
    }

    #[test]
    fn decode_participant_row_reads_reversed_projection() {
        let decoded = decode_test_row(
            "SELECT '2026-12-12T10:15:30Z' AS last_seen_at, '2026-12-12T10:00:00Z' AS first_seen_at,
                    'reviewer' AS role, 'agent-c' AS agent, 'trace-140' AS issue_trace_id,
                    140 AS issue_number, 'octo/demo' AS repo",
            decode_participant_row,
        )
        .expect("decode by name");

        assert_eq!(decoded.repo, "octo/demo");
        assert_eq!(decoded.issue_number, 140);
        assert_eq!(decoded.issue_trace_id, "trace-140");
        assert_eq!(decoded.agent, "agent-c");
        assert_eq!(decoded.role, AgentIssueRole::Reviewer);
        assert_eq!(
            decoded.first_seen_at,
            "2026-12-12T10:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert_eq!(
            decoded.last_seen_at,
            "2026-12-12T10:15:30Z".parse::<DateTime<Utc>>().unwrap()
        );
    }

    #[test]
    fn decode_participant_row_reports_missing_issue_number() {
        let err = decode_test_row(
            "SELECT 'octo/demo' AS repo, 140 AS other_number, 'trace-140' AS issue_trace_id,
                    'agent-c' AS agent, 'reviewer' AS role, '2026-12-12T10:00:00Z' AS first_seen_at,
                    '2026-12-12T10:15:30Z' AS last_seen_at",
            decode_participant_row,
        )
        .expect_err("missing issue_number should fail");
        assert!(
            err.to_string().contains("failed reading issue_number"),
            "{err}"
        );
    }

    #[test]
    fn decode_stored_event_reads_columns_by_name_regardless_of_projection_order() {
        let mut conn = Connection::open_in_memory().expect("open in-memory db");
        run_migrations(&mut conn).expect("run migrations");

        let ts = "2026-12-12T10:15:30.000000000Z";
        conn.execute(
            "INSERT INTO telemetry_events (
                event_id, telemetry_schema_version, ts, level, event, agent, repo,
                run_id, workflow, stage, issue_number, issue_trace_id, pr_number,
                base_sha, head_sha, merge_commit_sha, copilot_session_id, fields_json
            ) VALUES (
                'ev-reordered', 1, ?1, 'warn', 'stage.completed', 'agent-a[bot]', 'octo/demo',
                'run-42', 'feature_delivery', 'implementation', 140, 'trace-140', 200,
                'base111', 'head222', 'merge333', 'sess-99', '{\"ok\":true}'
            )",
            params![ts],
        )
        .expect("insert event");

        // Select columns in reverse order relative to TELEMETRY_EVENT_SELECT.
        let mut stmt = conn
            .prepare(
                "SELECT fields_json, copilot_session_id, merge_commit_sha, head_sha, base_sha,
                        pr_number, issue_trace_id, issue_number, stage, workflow, run_id, repo,
                        agent, event, level, ts, telemetry_schema_version, event_id, seq
                 FROM telemetry_events
                 WHERE event_id = 'ev-reordered'",
            )
            .expect("prepare reversed query");
        let mut rows = stmt.query([]).expect("query event");
        let row = rows.next().expect("next row").expect("row present");

        let decoded = decode_stored_event(row).expect("decode by name");
        assert!(decoded.seq > 0);
        assert_eq!(decoded.record.event_id, "ev-reordered");
        assert_eq!(decoded.record.telemetry_schema_version, 1);
        assert_eq!(
            decoded.record.ts,
            DateTime::parse_from_rfc3339(ts).expect("ts").to_utc()
        );
        assert_eq!(decoded.record.level, LogLevel::Warn);
        assert_eq!(decoded.record.event, "stage.completed");
        assert_eq!(decoded.record.agent, "agent-a[bot]");
        assert_eq!(decoded.record.repo, "octo/demo");
        assert_eq!(decoded.record.run_id, "run-42");
        assert_eq!(decoded.record.workflow, WorkflowId::feature_delivery());
        assert_eq!(
            decoded.record.stage,
            Some(StageId::from(Stage::Implementation))
        );
        assert_eq!(decoded.record.issue_number, Some(140));
        assert_eq!(decoded.record.issue_trace_id.as_deref(), Some("trace-140"));
        assert_eq!(decoded.record.pr_number, Some(200));
        assert_eq!(decoded.record.base_sha.as_deref(), Some("base111"));
        assert_eq!(decoded.record.head_sha.as_deref(), Some("head222"));
        assert_eq!(decoded.record.merge_commit_sha.as_deref(), Some("merge333"));
        assert_eq!(
            decoded.record.copilot_session_id.as_deref(),
            Some("sess-99")
        );
        assert_eq!(
            decoded.record.fields.get("ok"),
            Some(&JsonValue::Bool(true))
        );
    }

    #[test]
    fn decode_fleet_row_reads_columns_by_name_regardless_of_projection_order() {
        let mut conn = Connection::open_in_memory().expect("open in-memory db");
        run_migrations(&mut conn).expect("run migrations");

        let stage_ts = "2026-12-12T10:00:00.000000000Z";
        let seen_ts = "2026-12-12T10:05:00.000000000Z";
        let stopped_ts = "2026-12-12T10:10:00.000000000Z";
        let host_json = r#"{"os":"linux","arch":"x86_64","cpu_count":8,"containerized":true}"#;

        conn.execute(
            "INSERT INTO agent_fleet_state (
                repo, agent, run_id, runner_version, host_profile_json, reported_state,
                workflow, stage, stage_started_at, issue_number, issue_trace_id, pr_number, model,
                active_issue_count, polling_interval_seconds, heartbeat_interval_seconds,
                max_active_backlog_items, last_error, last_seen_at, stopped_at
            ) VALUES (
                'octo/demo', 'agent-b[bot]', 'run-7', '0.2.0', ?1, 'active',
                'feature_delivery', 'peer_review', ?2, 140, 'trace-140', 201, 'gpt-5',
                2, 60, 30, 5, 'transient timeout', ?3, ?4
            )",
            params![host_json, stage_ts, seen_ts, stopped_ts],
        )
        .expect("insert fleet state");

        // Select columns in reverse order relative to AGENT_FLEET_STATE_SELECT.
        let mut stmt = conn
            .prepare(
                "SELECT revision_json, stopped_at, last_seen_at, last_error, max_active_backlog_items,
                        heartbeat_interval_seconds, polling_interval_seconds, active_issue_count,
                        model, pr_number, issue_trace_id, issue_number, stage_started_at, stage,
                        workflow, reported_state, host_profile_json, runner_version, run_id,
                        agent, repo
                 FROM agent_fleet_state
                 WHERE repo = 'octo/demo' AND agent = 'agent-b[bot]'",
            )
            .expect("prepare reversed fleet query");
        let mut rows = stmt.query([]).expect("query fleet");
        let row = rows.next().expect("next row").expect("row present");

        let decoded = decode_fleet_row(row).expect("decode by name");
        assert_eq!(decoded.repo, "octo/demo");
        assert_eq!(decoded.agent, "agent-b[bot]");
        assert_eq!(decoded.run_id, "run-7");
        assert_eq!(decoded.runner_version, "0.2.0");
        assert_eq!(decoded.host_profile.os, "linux");
        assert_eq!(decoded.host_profile.arch, "x86_64");
        assert_eq!(decoded.host_profile.cpu_count, 8);
        assert!(decoded.host_profile.containerized);
        assert_eq!(decoded.reported_state, RunnerState::Active);
        assert_eq!(decoded.workflow, WorkflowId::feature_delivery());
        assert_eq!(
            decoded.stage,
            Some(StageId::new("peer_review").expect("valid stage"))
        );
        assert_eq!(
            decoded.stage_started_at,
            Some(DateTime::parse_from_rfc3339(stage_ts).expect("ts").to_utc())
        );
        assert_eq!(decoded.issue_number, Some(140));
        assert_eq!(decoded.issue_trace_id.as_deref(), Some("trace-140"));
        assert_eq!(decoded.pr_number, Some(201));
        assert_eq!(decoded.model.as_deref(), Some("gpt-5"));
        assert_eq!(decoded.active_issue_count, 2);
        assert_eq!(decoded.polling_interval_seconds, 60);
        assert_eq!(decoded.heartbeat_interval_seconds, 30);
        assert_eq!(decoded.max_active_backlog_items, Some(5));
        assert_eq!(decoded.last_error.as_deref(), Some("transient timeout"));
        assert_eq!(
            decoded.last_seen_at,
            DateTime::parse_from_rfc3339(seen_ts).expect("ts").to_utc()
        );
        assert_eq!(
            decoded.stopped_at,
            Some(
                DateTime::parse_from_rfc3339(stopped_ts)
                    .expect("ts")
                    .to_utc()
            )
        );
    }

    #[test]
    fn decode_missing_column_reports_column_name_in_query_error() {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        let mut stmt = conn.prepare("SELECT 1 AS seq").expect("prepare");
        let mut rows = stmt.query([]).expect("query");
        let row = rows.next().expect("next").expect("row");

        let err = decode_stored_event(row).expect_err("missing event_id should fail");
        let msg = err.to_string();
        assert!(
            msg.contains("failed reading event_id"),
            "unexpected error message: {msg}"
        );
    }

    #[test]
    fn decode_issue_lifecycle_row_reads_columns_by_name_regardless_of_projection_order() {
        let mut conn = Connection::open_in_memory().expect("open in-memory db");
        run_migrations(&mut conn).expect("run migrations");

        let created_ts = "2026-12-10T01:00:00.000000000Z";
        let triage_ts = "2026-12-10T02:00:00.000000000Z";
        let claimed_ts = "2026-12-10T03:00:00.000000000Z";
        let pr_opened_ts = "2026-12-10T04:00:00.000000000Z";
        let handoff_ts = "2026-12-10T05:00:00.000000000Z";
        let merged_ts = "2026-12-10T06:00:00.000000000Z";
        let closed_ts = "2026-12-10T07:00:00.000000000Z";
        let updated_ts = "2026-12-10T08:00:00.000000000Z";

        conn.execute(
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
                total_output_tokens, updated_at
            ) VALUES (
                'octo/demo', 399, 'trace-399', 'merged', 'agent-c[bot]', 410,
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, 'reviewer-h',
                1001, 1002,
                1003, 1004,
                1005, 1006,
                1007, 1008, 1009,
                1010, 1011, 1012,
                1013, 2, 3,
                1, 12.75, 20001,
                30002, ?8
            )",
            params![
                created_ts,
                triage_ts,
                claimed_ts,
                pr_opened_ts,
                handoff_ts,
                merged_ts,
                closed_ts,
                updated_ts
            ],
        )
        .expect("insert issue lifecycle");

        // Select all columns in reverse order with table alias `l.` to verify name-based decoding.
        let reversed_cols: Vec<String> = ISSUE_LIFECYCLE_COLUMNS
            .iter()
            .rev()
            .map(|col| format!("l.{col}"))
            .collect();
        let sql = format!(
            "SELECT {} FROM issue_lifecycles l WHERE l.repo = 'octo/demo' AND l.issue_number = 399",
            reversed_cols.join(", ")
        );
        let mut stmt = conn
            .prepare(&sql)
            .expect("prepare reversed lifecycle query");
        let mut rows = stmt.query([]).expect("query lifecycle");
        let row = rows.next().expect("next row").expect("row present");

        let parse = |s: &str| DateTime::parse_from_rfc3339(s).expect("ts").to_utc();
        let decoded = decode_issue_lifecycle_row(row).expect("decode by name");

        assert_eq!(decoded.repo, "octo/demo");
        assert_eq!(decoded.issue_number, 399);
        assert_eq!(decoded.issue_trace_id, "trace-399");
        assert_eq!(decoded.status, IssueLifecycleStatus::Merged);
        assert_eq!(decoded.owner_agent.as_deref(), Some("agent-c[bot]"));
        assert_eq!(decoded.pr_number, Some(410));
        assert_eq!(decoded.issue_created_at, Some(parse(created_ts)));
        assert_eq!(decoded.triage_completed_at, Some(parse(triage_ts)));
        assert_eq!(decoded.first_claimed_at, Some(parse(claimed_ts)));
        assert_eq!(decoded.pr_opened_at, Some(parse(pr_opened_ts)));
        assert_eq!(decoded.handoff_at, Some(parse(handoff_ts)));
        assert_eq!(decoded.merged_at, Some(parse(merged_ts)));
        assert_eq!(decoded.closed_at, Some(parse(closed_ts)));
        assert_eq!(decoded.merged_by.as_deref(), Some("reviewer-h"));
        assert_eq!(decoded.lead_time_ms, Some(1001));
        assert_eq!(decoded.cycle_time_ms, Some(1002));
        assert_eq!(decoded.pre_claim_triage_wait_ms, 1003);
        assert_eq!(decoded.pre_claim_backlog_wait_ms, 1004);
        assert_eq!(decoded.active_agent_execution_ms, 1005);
        assert_eq!(decoded.remote_ci_wait_ms, 1006);
        assert_eq!(decoded.peer_review_queue_wait_ms, 1007);
        assert_eq!(decoded.human_wait_ms, 1008);
        assert_eq!(decoded.unattributed_gap_ms, 1009);
        assert_eq!(decoded.rework_ms, 1010);
        assert_eq!(decoded.rework_active_agent_execution_ms, 1011);
        assert_eq!(decoded.rework_remote_ci_wait_ms, 1012);
        assert_eq!(decoded.rework_peer_review_queue_wait_ms, 1013);
        assert_eq!(decoded.rework_rounds, 2);
        assert_eq!(decoded.review_rounds, 3);
        assert_eq!(decoded.escalation_count, 1);
        assert_eq!(decoded.total_ai_credits.to_bits(), 12.75_f64.to_bits());
        assert_eq!(decoded.total_input_tokens, 20001);
        assert_eq!(decoded.total_output_tokens, 30002);
        assert_eq!(decoded.updated_at, parse(updated_ts));
    }

    #[test]
    fn decode_issue_lifecycle_row_missing_column_reports_column_name() {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        let mut stmt = conn
            .prepare("SELECT 'octo/demo' AS repo, 'merged' AS status")
            .expect("prepare");
        let mut rows = stmt.query([]).expect("query");
        let row = rows.next().expect("next").expect("row");

        let err = decode_issue_lifecycle_row(row).expect_err("missing updated_at should fail");
        let msg = err.to_string();
        assert!(
            msg.contains("failed reading updated_at"),
            "unexpected error message: {msg}"
        );
    }

    #[test]
    fn issue_lifecycle_select_lists_derive_from_shared_column_list() {
        let mut conn = Connection::open_in_memory().expect("open in-memory db");
        run_migrations(&mut conn).expect("run migrations");

        let mut stmt = conn
            .prepare("PRAGMA table_info(issue_lifecycles)")
            .expect("prepare table_info");
        let schema_cols: BTreeSet<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .expect("query table_info")
            .map(|r| r.expect("col name"))
            .collect();
        let declared_cols: BTreeSet<String> = ISSUE_LIFECYCLE_COLUMNS
            .iter()
            .map(|c| (*c).to_owned())
            .collect();
        assert_eq!(
            declared_cols.len(),
            ISSUE_LIFECYCLE_COLUMNS.len(),
            "ISSUE_LIFECYCLE_COLUMNS must not contain duplicate column names"
        );
        assert_eq!(
            declared_cols, schema_cols,
            "ISSUE_LIFECYCLE_COLUMNS must stay in sync with issue_lifecycles schema"
        );

        assert_eq!(
            ISSUE_LIFECYCLE_SELECT.as_str(),
            issue_lifecycle_select_sql(None)
        );
        let (list_sql, _) =
            build_list_issue_lifecycles_sql(&IssuesQuery::default(), None, 50, None);
        let expected_list_prefix = format!("{} WHERE 1 = 1", issue_lifecycle_select_sql(Some("l")));
        assert!(
            list_sql.starts_with(&expected_list_prefix),
            "list_issue_lifecycles SQL must derive from ISSUE_LIFECYCLE_COLUMNS: {list_sql}"
        );
    }

    fn seed_lifecycles_for_plan_tests(conn: &Connection) {
        let repos = ["octo/alpha", "octo/beta", "octo/gamma"];
        let statuses = [
            "merged",
            "in_progress",
            "awaiting_review",
            "awaiting_human_merge",
            "closed",
            "escalated",
        ];
        let base = DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .expect("ts")
            .to_utc();

        let mut stmt = conn
            .prepare(
                "INSERT INTO issue_lifecycles (
                    repo, issue_number, issue_trace_id, status, owner_agent, pr_number,
                    merged_at, closed_at,
                    pre_claim_triage_wait_ms, pre_claim_backlog_wait_ms,
                    active_agent_execution_ms, remote_ci_wait_ms,
                    peer_review_queue_wait_ms, human_wait_ms, unattributed_gap_ms,
                    rework_ms, rework_active_agent_execution_ms, rework_remote_ci_wait_ms,
                    rework_peer_review_queue_wait_ms, rework_rounds, review_rounds,
                    escalation_count, total_ai_credits, total_input_tokens, total_output_tokens,
                    updated_at
                ) VALUES (
                    ?1, ?2, ?3, ?4, 'agent-a[bot]', ?5,
                    ?6, ?7,
                    0, 0, 1000, 500, 200, 0, 0,
                    0, 0, 0, 0, 0, 1,
                    0, 1.0, 100, 50,
                    ?8
                )",
            )
            .expect("prepare seed insert");

        for (r_idx, repo) in repos.iter().enumerate() {
            for i in 1i64..=60 {
                let status = statuses[(usize::try_from(i).expect("pos") + r_idx) % statuses.len()];
                let ts = format_ts(
                    base + chrono::Duration::hours(i * 2 + i64::try_from(r_idx).expect("r")),
                );
                let merged_at = (status == "merged").then_some(ts.as_str());
                let closed_at = (status == "closed").then_some(ts.as_str());
                let trace = format!("trace-{repo}-{i}");
                stmt.execute(params![
                    repo,
                    i,
                    trace,
                    status,
                    i + 1000,
                    merged_at,
                    closed_at,
                    ts
                ])
                .expect("insert lifecycle");
            }
        }
        conn.execute_batch("ANALYZE;").expect("analyze");
    }

    fn explain_plan(conn: &Connection, sql: &str, values: &[SqlValue]) -> Vec<String> {
        let eqp_sql = format!("EXPLAIN QUERY PLAN {sql}");
        let mut stmt = conn.prepare(&eqp_sql).expect("prepare eqp");
        let mut rows = stmt
            .query(params_from_iter(values.iter()))
            .expect("query eqp");
        let mut details = Vec::new();
        while let Some(row) = rows.next().expect("next eqp row") {
            let detail: String = row.get(3).expect("detail col");
            details.push(detail);
        }
        details
    }

    #[test]
    fn list_events_for_work_items_seeks_each_repo_key_index() {
        let mut conn = Connection::open_in_memory().expect("open in-memory db");
        run_migrations(&mut conn).expect("run migrations");
        let names = [
            events::REVIEW_SUBMITTED,
            events::FEEDBACK_COMPLETED,
            events::WORK_CLAIMED,
            events::COPILOT_COMPLETED,
            events::PR_OPENED,
        ]
        .map(str::to_owned);
        let mut items = Vec::new();
        for n in 1..=65 {
            items.extend([
                EventWorkItemFilter::Pr {
                    repo: "octo/alpha".to_string(),
                    pr_number: n + 100,
                },
                EventWorkItemFilter::IssueTrace {
                    repo: "octo/alpha".to_string(),
                    issue_trace_id: format!("trace-{n}"),
                },
                EventWorkItemFilter::Issue {
                    repo: "octo/alpha".to_string(),
                    issue_number: n,
                },
            ]);
        }

        for to in [None, Some("2026-12-12T00:00:00.000000000Z")] {
            let (sql, values) = build_list_events_for_work_items_sql(&names, &items, to).unwrap();
            let plan = explain_plan(&conn, &sql, &values).join("\n");
            let bound = if to.is_some() { " AND ts<?" } else { "" };
            for (index, column) in [
                ("pr", "pr_number"),
                ("trace", "issue_trace_id"),
                ("issue", "issue_number"),
            ] {
                let search = format!(
                    "SEARCH telemetry_events USING INDEX idx_telemetry_events_repo_{index}_ts \
                     (repo=? AND {column}=?{bound})"
                );
                assert!(plan.contains(&search), "missing {search} in {plan}");
            }
            assert!(!plan.contains("idx_telemetry_events_event_ts"), "{plan}");
            assert!(!plan.contains("SCAN telemetry_events"), "{plan}");
        }
    }

    #[test]
    fn list_issue_lifecycles_uses_coalesce_expression_indexes_across_filter_combinations() {
        struct PlanCase<'a> {
            label: &'a str,
            query: IssuesQuery,
            cursor: Option<&'a IssuesCursor>,
            expected_indexes: &'a [&'a str],
            allow_temp_sort: bool,
        }

        let mut conn = Connection::open_in_memory().expect("open in-memory db");
        run_migrations(&mut conn).expect("run migrations");
        seed_lifecycles_for_plan_tests(&conn);

        let from = DateTime::parse_from_rfc3339("2026-12-02T00:00:00Z")
            .expect("from")
            .to_utc();
        let to = DateTime::parse_from_rfc3339("2026-12-05T00:00:00Z")
            .expect("to")
            .to_utc();
        let cursor = IssuesCursor {
            updated_at: DateTime::parse_from_rfc3339("2026-12-04T00:00:00Z")
                .expect("cursor")
                .to_utc(),
            repo: "octo/alpha".to_string(),
            issue_number: 20,
        };

        let cases = vec![
            PlanCase {
                label: "unfiltered",
                query: IssuesQuery::default(),
                cursor: None,
                expected_indexes: &["idx_issue_lifecycles_recency"],
                allow_temp_sort: false,
            },
            PlanCase {
                label: "unfiltered + time bounds",
                query: IssuesQuery {
                    range: TimeRangeQuery {
                        from: Some(from),
                        to: Some(to),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                cursor: None,
                expected_indexes: &["idx_issue_lifecycles_recency"],
                allow_temp_sort: false,
            },
            PlanCase {
                label: "unfiltered + cursor",
                query: IssuesQuery::default(),
                cursor: Some(&cursor),
                expected_indexes: &["idx_issue_lifecycles_recency"],
                allow_temp_sort: false,
            },
            PlanCase {
                label: "status=merged (default /issues)",
                query: IssuesQuery {
                    statuses: vec![IssueLifecycleStatus::Merged],
                    ..Default::default()
                },
                cursor: None,
                expected_indexes: &["idx_issue_lifecycles_status_recency"],
                allow_temp_sort: false,
            },
            PlanCase {
                label: "status=merged + time bounds + cursor",
                query: IssuesQuery {
                    range: TimeRangeQuery {
                        from: Some(from),
                        to: Some(to),
                        ..Default::default()
                    },
                    statuses: vec![IssueLifecycleStatus::Merged],
                    ..Default::default()
                },
                cursor: Some(&cursor),
                expected_indexes: &["idx_issue_lifecycles_status_recency"],
                allow_temp_sort: false,
            },
            PlanCase {
                label: "repo + status=merged",
                query: IssuesQuery {
                    range: TimeRangeQuery {
                        repo: Some("octo/alpha".to_string()),
                        ..Default::default()
                    },
                    statuses: vec![IssueLifecycleStatus::Merged],
                    ..Default::default()
                },
                cursor: None,
                expected_indexes: &["idx_issue_lifecycles_repo_status_recency"],
                allow_temp_sort: false,
            },
            PlanCase {
                label: "repo + status=merged + time bounds + cursor",
                query: IssuesQuery {
                    range: TimeRangeQuery {
                        repo: Some("octo/alpha".to_string()),
                        from: Some(from),
                        to: Some(to),
                        ..Default::default()
                    },
                    statuses: vec![IssueLifecycleStatus::Merged],
                    ..Default::default()
                },
                cursor: Some(&cursor),
                expected_indexes: &["idx_issue_lifecycles_repo_status_recency"],
                allow_temp_sort: false,
            },
            PlanCase {
                label: "repo unfiltered (all statuses) + time bounds + cursor",
                query: IssuesQuery {
                    range: TimeRangeQuery {
                        repo: Some("octo/alpha".to_string()),
                        from: Some(from),
                        to: Some(to),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                cursor: Some(&cursor),
                expected_indexes: &["idx_issue_lifecycles_repo_recency"],
                allow_temp_sort: false,
            },
            PlanCase {
                label: "multi-status (in_progress, awaiting_review) + time bounds",
                query: IssuesQuery {
                    range: TimeRangeQuery {
                        from: Some(from),
                        to: Some(to),
                        ..Default::default()
                    },
                    statuses: vec![
                        IssueLifecycleStatus::InProgress,
                        IssueLifecycleStatus::AwaitingReview,
                    ],
                    ..Default::default()
                },
                cursor: None,
                expected_indexes: &[
                    "idx_issue_lifecycles_recency",
                    "idx_issue_lifecycles_status_recency",
                ],
                allow_temp_sort: true,
            },
            PlanCase {
                label: "repo + multi-status (in_progress, awaiting_review) + time bounds",
                query: IssuesQuery {
                    range: TimeRangeQuery {
                        repo: Some("octo/alpha".to_string()),
                        from: Some(from),
                        to: Some(to),
                        ..Default::default()
                    },
                    statuses: vec![
                        IssueLifecycleStatus::InProgress,
                        IssueLifecycleStatus::AwaitingReview,
                    ],
                    ..Default::default()
                },
                cursor: None,
                expected_indexes: &[
                    "idx_issue_lifecycles_repo_recency",
                    "idx_issue_lifecycles_repo_status_recency",
                ],
                allow_temp_sort: true,
            },
        ];

        for case in cases {
            let (sql, values) = build_list_issue_lifecycles_sql(&case.query, case.cursor, 51, None);
            let plan = explain_plan(&conn, &sql, &values);
            let joined = plan.join(" | ");
            assert!(
                case.expected_indexes.iter().any(|idx| joined.contains(idx)),
                "case '{}' expected one of {:?}, got plan: {joined}",
                case.label,
                case.expected_indexes
            );
            if !case.allow_temp_sort {
                assert!(
                    !joined.contains("USE TEMP B-TREE FOR ORDER BY"),
                    "case '{}' unexpectedly sorted with temp B-tree: {joined}",
                    case.label
                );
            }
            if case.cursor.is_some()
                || case.query.range.from.is_some()
                || case.query.range.to.is_some()
            {
                assert!(
                    joined.contains("SEARCH l USING INDEX"),
                    "case '{}' expected SEARCH (index range seek), got plan: {joined}",
                    case.label
                );
            }
        }

        // ADR 0018 §3.2 GET /v1/kpis/throughput production SQL access patterns (all-repo and repo-scoped)
        let (throughput_all_sql, throughput_all_values) =
            build_list_merged_issue_throughput_records_sql(None, None, None, from, to);
        assert!(
            !throughput_all_sql.contains("telemetry_events"),
            "workflow=None throughput query must not join telemetry_events: {throughput_all_sql}"
        );
        let throughput_all_plan = explain_plan(&conn, &throughput_all_sql, &throughput_all_values);
        let throughput_all_joined = throughput_all_plan.join(" | ");
        assert!(
            throughput_all_joined
                .contains("SEARCH l USING INDEX idx_issue_lifecycles_status_recency"),
            "all-repo throughput query should range-seek idx_issue_lifecycles_status_recency, got: {throughput_all_joined}"
        );
        assert!(
            !throughput_all_joined.contains("USE TEMP B-TREE FOR ORDER BY"),
            "all-repo throughput query unexpectedly sorted with temp B-tree: {throughput_all_joined}"
        );

        let (throughput_repo_sql, throughput_repo_values) =
            build_list_merged_issue_throughput_records_sql(
                Some("octo/alpha"),
                None,
                None,
                from,
                to,
            );
        assert!(
            !throughput_repo_sql.contains("telemetry_events"),
            "workflow=None repo throughput query must not join telemetry_events: {throughput_repo_sql}"
        );
        let throughput_repo_plan =
            explain_plan(&conn, &throughput_repo_sql, &throughput_repo_values);
        let throughput_repo_joined = throughput_repo_plan.join(" | ");
        assert!(
            throughput_repo_joined
                .contains("SEARCH l USING INDEX idx_issue_lifecycles_repo_status_recency"),
            "repo-scoped throughput query should range-seek idx_issue_lifecycles_repo_status_recency, got: {throughput_repo_joined}"
        );
        assert!(
            !throughput_repo_joined.contains("USE TEMP B-TREE FOR ORDER BY"),
            "repo-scoped throughput query unexpectedly sorted with temp B-tree: {throughput_repo_joined}"
        );
    }
}
