use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use fabrica_core::config::LogLevel;
use fabrica_core::stage::StageId;
use fabrica_core::telemetry::{
    DEFAULT_WORKFLOW, HostProfile, LogRecord, MetricKind, RunnerState, WorkflowId,
};
pub use fabrica_core::telemetry_api::IssuesCursor;
use fabrica_core::telemetry_api::{
    AgentFleetStateRecord, AgentIssueRole, AgentRoleFilter, BaselineSourceFilter,
    CI_BASELINE_SOURCES, COMMAND_BASELINE_SOURCES, EventWorkItemFilter, ExecutionBaselineRecord,
    IssueLifecycleStatus, IssueLifecycleSummary, IssueParticipantRecord, IssuesQuery,
    MergedIssueThroughputRecord, PaginationQuery, StoredGitHubTimelineEvent, StoredTelemetryEvent,
    TelemetryStoreError, TimeRangeQuery, normalize_issue_lifecycle_statuses,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx_core::{query_builder::QueryBuilder, row::Row};
use sqlx_postgres::{PgRow, Postgres};
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::LazyLock;

pub const DEFAULT_PAGE_LIMIT: usize = 50;
pub const MAX_PAGE_LIMIT: usize = 500;

/// Normalizes a requested page limit into `[1, MAX_PAGE_LIMIT]`.
pub fn normalize_page_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventsCursor {
    pub ts: DateTime<Utc>,
    pub seq: i64,
}

impl EventsCursor {
    pub fn encode(&self) -> String {
        let json = serde_json::to_vec(self).unwrap_or_default();
        URL_SAFE_NO_PAD.encode(json)
    }

    pub fn decode(raw: &str) -> Result<Self, TelemetryStoreError> {
        let bytes = URL_SAFE_NO_PAD
            .decode(raw.trim())
            .map_err(|e| TelemetryStoreError::Validation(format!("invalid events cursor: {e}")))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| TelemetryStoreError::Validation(format!("invalid events cursor: {e}")))
    }
}

pub const fn log_level_as_str(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Debug => "debug",
        LogLevel::Info => "info",
        LogLevel::Warn => "warn",
        LogLevel::Error => "error",
    }
}

pub fn parse_log_level(raw: &str) -> Result<LogLevel, TelemetryStoreError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "debug" => Ok(LogLevel::Debug),
        "info" => Ok(LogLevel::Info),
        "warn" => Ok(LogLevel::Warn),
        "error" => Ok(LogLevel::Error),
        other => Err(TelemetryStoreError::Query(format!(
            "unknown log level '{other}'"
        ))),
    }
}

pub const fn metric_kind_as_str(kind: MetricKind) -> &'static str {
    match kind {
        MetricKind::Counter => "counter",
        MetricKind::Histogram => "histogram",
    }
}

pub const fn issue_role_as_str(role: AgentIssueRole) -> &'static str {
    match role {
        AgentIssueRole::Author => "author",
        AgentIssueRole::Reviewer => "reviewer",
    }
}

pub fn parse_issue_role(raw: &str) -> Result<AgentIssueRole, TelemetryStoreError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "author" => Ok(AgentIssueRole::Author),
        "reviewer" => Ok(AgentIssueRole::Reviewer),
        other => Err(TelemetryStoreError::Query(format!(
            "unknown issue participant role '{other}'"
        ))),
    }
}

pub const fn issue_status_as_str(status: IssueLifecycleStatus) -> &'static str {
    match status {
        IssueLifecycleStatus::Open => "open",
        IssueLifecycleStatus::InProgress => "in_progress",
        IssueLifecycleStatus::AwaitingReview => "awaiting_review",
        IssueLifecycleStatus::AwaitingHumanMerge => "awaiting_human_merge",
        IssueLifecycleStatus::Merged => "merged",
        IssueLifecycleStatus::Closed => "closed",
        IssueLifecycleStatus::Escalated => "escalated",
    }
}

pub fn parse_issue_status(raw: &str) -> Result<IssueLifecycleStatus, TelemetryStoreError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "open" => Ok(IssueLifecycleStatus::Open),
        "in_progress" => Ok(IssueLifecycleStatus::InProgress),
        "awaiting_review" => Ok(IssueLifecycleStatus::AwaitingReview),
        "awaiting_human_merge" => Ok(IssueLifecycleStatus::AwaitingHumanMerge),
        "merged" => Ok(IssueLifecycleStatus::Merged),
        "closed" => Ok(IssueLifecycleStatus::Closed),
        "escalated" => Ok(IssueLifecycleStatus::Escalated),
        other => Err(TelemetryStoreError::Query(format!(
            "unknown issue lifecycle status '{other}'"
        ))),
    }
}

pub fn parse_runner_state(raw: &str) -> Result<RunnerState, TelemetryStoreError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "idle" => Ok(RunnerState::Idle),
        "active" => Ok(RunnerState::Active),
        "draining" => Ok(RunnerState::Draining),
        other => Err(TelemetryStoreError::Query(format!(
            "unknown runner state '{other}'"
        ))),
    }
}

pub fn u64_to_i64(value: u64, field: &str) -> Result<i64, TelemetryStoreError> {
    i64::try_from(value)
        .map_err(|_| TelemetryStoreError::Validation(format!("{field} overflows BIGINT: {value}")))
}

pub fn i64_to_u64(value: i64, field: &str) -> Result<u64, TelemetryStoreError> {
    u64::try_from(value)
        .map_err(|_| TelemetryStoreError::Query(format!("{field} is negative: {value}")))
}

pub fn u32_to_i32(value: u32, field: &str) -> Result<i32, TelemetryStoreError> {
    i32::try_from(value)
        .map_err(|_| TelemetryStoreError::Validation(format!("{field} overflows INTEGER: {value}")))
}

pub fn i32_to_u32(value: i32, field: &str) -> Result<u32, TelemetryStoreError> {
    u32::try_from(value)
        .map_err(|_| TelemetryStoreError::Query(format!("{field} is negative: {value}")))
}

pub(crate) const TELEMETRY_EVENT_SELECT: &str = "SELECT seq, event_id, telemetry_schema_version, ts, level, \
    event, agent, repo, run_id, workflow, stage, issue_number, issue_trace_id, pr_number, base_sha, \
    head_sha, merge_commit_sha, copilot_session_id, fields_json FROM telemetry_events";

pub(crate) const AGENT_FLEET_STATE_SELECT: &str = "SELECT repo, agent, run_id, runner_version, revision_json, \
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

pub static ISSUE_LIFECYCLE_SELECT: LazyLock<String> =
    LazyLock::new(|| issue_lifecycle_select_sql(None));
static LIST_ISSUE_LIFECYCLES_SELECT: LazyLock<String> =
    LazyLock::new(|| issue_lifecycle_select_sql(Some("l")));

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

/// Builds the parameterized `list_fleet_agents` query supporting optional `repo` and `agent`.
pub fn build_list_fleet_agents_query<'a>(
    repo: Option<&'a str>,
    agent: Option<&'a str>,
) -> QueryBuilder<'a, Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new(AGENT_FLEET_STATE_SELECT);
    qb.push(" WHERE TRUE");
    if let Some(r) = repo {
        qb.push(" AND repo = ").push_bind(r);
    }
    if let Some(a) = agent {
        qb.push(" AND agent = ").push_bind(a);
    }
    qb.push(" ORDER BY last_seen_at DESC, repo ASC, agent ASC");
    qb
}

/// Builds the `list_events_after_seq` query for SSE `Last-Event-ID` replay.
///
/// Commit-safe `seq` ordering is guaranteed at ingestion time by
/// [`crate::watermark::acquire_ingest_seq_lock`].
pub fn build_list_events_after_seq_query<'a>(
    repo: Option<&'a str>,
    agent: Option<&'a str>,
    after_seq: i64,
    limit: i64,
) -> QueryBuilder<'a, Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new(TELEMETRY_EVENT_SELECT);
    qb.push(" WHERE seq > ").push_bind(after_seq);
    if let Some(r) = repo {
        qb.push(" AND repo = ").push_bind(r);
    }
    if let Some(a) = agent {
        qb.push(" AND agent = ").push_bind(a);
    }
    qb.push(" ORDER BY seq ASC LIMIT ").push_bind(limit);
    qb
}

/// Builds the cursor-paginated `list_agent_events` query (`ts DESC, seq DESC`).
pub fn build_list_agent_events_query<'a>(
    query: &'a TimeRangeQuery,
    cursor: Option<&'a EventsCursor>,
    fetch_limit: i64,
) -> QueryBuilder<'a, Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new(TELEMETRY_EVENT_SELECT);
    qb.push(" WHERE TRUE");
    if let Some(r) = query.repo.as_deref() {
        qb.push(" AND repo = ").push_bind(r);
    }
    if let Some(a) = query.agent.as_deref() {
        qb.push(" AND agent = ").push_bind(a);
    }
    if let Some(from) = query.from {
        qb.push(" AND ts >= ").push_bind(from);
    }
    if let Some(to) = query.to {
        qb.push(" AND ts <= ").push_bind(to);
    }
    if let Some(cur) = cursor {
        qb.push(" AND (ts, seq) < (")
            .push_bind(cur.ts)
            .push(", ")
            .push_bind(cur.seq)
            .push(")");
    }
    qb.push(" ORDER BY ts DESC, seq DESC LIMIT ")
        .push_bind(fetch_limit);
    qb
}

/// Builds the `list_events_by_names` query (`ts ASC, seq ASC`) for non-empty `event_names`.
pub fn build_list_events_by_names_query<'a>(
    event_names: &'a [&'a str],
    query: &'a TimeRangeQuery,
) -> QueryBuilder<'a, Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new(TELEMETRY_EVENT_SELECT);
    qb.push(" WHERE event IN (");
    let mut separated = qb.separated(", ");
    for name in event_names {
        separated.push_bind(*name);
    }
    separated.push_unseparated(")");
    if let Some(r) = query.repo.as_deref() {
        qb.push(" AND repo = ").push_bind(r);
    }
    if let Some(a) = query.agent.as_deref() {
        qb.push(" AND agent = ").push_bind(a);
    }
    if let Some(from) = query.from {
        qb.push(" AND ts >= ").push_bind(from);
    }
    if let Some(to) = query.to {
        qb.push(" AND ts <= ").push_bind(to);
    }
    qb.push(" ORDER BY ts ASC, seq ASC");
    qb
}

/// Builds the `list_events_for_work_items` query (`ts ASC, seq ASC`) for non-empty
/// `event_names` and `work_items`.
pub fn build_list_events_for_work_items_query<'a>(
    event_names: &'a [&'a str],
    work_items: &'a [EventWorkItemFilter],
    to: Option<DateTime<Utc>>,
) -> Result<QueryBuilder<'a, Postgres>, TelemetryStoreError> {
    #[derive(Default)]
    struct RepoKeys<'k> {
        pr_numbers: BTreeSet<i64>,
        issue_trace_ids: BTreeSet<&'k str>,
        issue_numbers: BTreeSet<i64>,
    }

    if event_names.is_empty() || work_items.is_empty() {
        return Err(TelemetryStoreError::Validation(
            "event_names and work_items must be non-empty".to_string(),
        ));
    }

    let mut by_repo: BTreeMap<&'a str, RepoKeys<'a>> = BTreeMap::new();
    for item in work_items {
        match item {
            EventWorkItemFilter::Pr { repo, pr_number } => {
                let pr_i64 = u64_to_i64(*pr_number, "pr_number")?;
                by_repo
                    .entry(repo.as_str())
                    .or_default()
                    .pr_numbers
                    .insert(pr_i64);
            }
            EventWorkItemFilter::IssueTrace {
                repo,
                issue_trace_id,
            } => {
                by_repo
                    .entry(repo.as_str())
                    .or_default()
                    .issue_trace_ids
                    .insert(issue_trace_id.as_str());
            }
            EventWorkItemFilter::Issue { repo, issue_number } => {
                let issue_i64 = u64_to_i64(*issue_number, "issue_number")?;
                by_repo
                    .entry(repo.as_str())
                    .or_default()
                    .issue_numbers
                    .insert(issue_i64);
            }
        }
    }

    let mut qb = QueryBuilder::<Postgres>::new(TELEMETRY_EVENT_SELECT);
    qb.push(" WHERE event IN (");
    let mut names_sep = qb.separated(", ");
    for name in event_names.iter().copied().collect::<BTreeSet<_>>() {
        names_sep.push_bind(name);
    }
    names_sep.push_unseparated(") AND (");

    let mut separator = "";
    for (repo, keys) in by_repo {
        if !keys.pr_numbers.is_empty() {
            qb.push(separator)
                .push("(repo = ")
                .push_bind(repo)
                .push(" AND pr_number IN (");
            let mut sep = qb.separated(", ");
            for pr in keys.pr_numbers {
                sep.push_bind(pr);
            }
            sep.push_unseparated("))");
            separator = " OR ";
        }
        if !keys.issue_trace_ids.is_empty() {
            qb.push(separator)
                .push("(repo = ")
                .push_bind(repo)
                .push(" AND issue_trace_id IN (");
            let mut sep = qb.separated(", ");
            for trace in keys.issue_trace_ids {
                sep.push_bind(trace);
            }
            sep.push_unseparated("))");
            separator = " OR ";
        }
        if !keys.issue_numbers.is_empty() {
            qb.push(separator)
                .push("(repo = ")
                .push_bind(repo)
                .push(" AND issue_number IN (");
            let mut sep = qb.separated(", ");
            for issue in keys.issue_numbers {
                sep.push_bind(issue);
            }
            sep.push_unseparated("))");
            separator = " OR ";
        }
    }
    qb.push(")");

    if let Some(end) = to {
        qb.push(" AND ts <= ").push_bind(end);
    }
    qb.push(" ORDER BY ts ASC, seq ASC");
    Ok(qb)
}

/// Builds the `get_issue_lifecycles_batch` query for non-empty `(repo, issue_number)` keys,
/// grouped by `repo` to preserve primary-key index seeks and deduplicated within each repo.
pub fn build_get_issue_lifecycles_batch_query<'a>(
    keys: &'a [(String, u64)],
) -> Result<QueryBuilder<'a, Postgres>, TelemetryStoreError> {
    if keys.is_empty() {
        return Err(TelemetryStoreError::Validation(
            "keys must be non-empty".to_string(),
        ));
    }

    let mut by_repo: BTreeMap<&'a str, BTreeSet<i64>> = BTreeMap::new();
    for (repo, issue_number) in keys {
        let issue_i64 = u64_to_i64(*issue_number, "issue_number")?;
        by_repo.entry(repo.as_str()).or_default().insert(issue_i64);
    }

    let mut qb = QueryBuilder::<Postgres>::new(ISSUE_LIFECYCLE_SELECT.as_str());
    qb.push(" WHERE ");
    for (repo_idx, (repo, issue_numbers)) in by_repo.into_iter().enumerate() {
        if repo_idx > 0 {
            qb.push(" OR ");
        }
        qb.push("(repo = ")
            .push_bind(repo)
            .push(" AND issue_number IN (");
        let mut sep = qb.separated(", ");
        for issue_i64 in issue_numbers {
            sep.push_bind(issue_i64);
        }
        sep.push_unseparated("))");
    }
    Ok(qb)
}

/// Appends the cursor-paginated `list_issue_lifecycles` SQL query and bound parameters
/// onto `qb`. Used by [`build_list_issue_lifecycles_query`] and `EXPLAIN` query-plan tests.
pub fn push_list_issue_lifecycles_query<'a>(
    qb: &mut QueryBuilder<'a, Postgres>,
    query: &'a IssuesQuery,
    cursor: Option<&'a IssuesCursor>,
    fetch_limit: i64,
    key_columns: Option<(Vec<String>, Vec<i64>)>,
) {
    qb.push(LIST_ISSUE_LIFECYCLES_SELECT.as_str())
        .push(" WHERE TRUE");
    if let Some((repos, numbers)) = key_columns {
        qb.push(" AND (l.repo, l.issue_number) IN (SELECT * FROM UNNEST(")
            .push_bind(repos)
            .push("::text[], ")
            .push_bind(numbers)
            .push("::bigint[]))");
    }
    if let Some(r) = query.range.repo.as_deref() {
        qb.push(" AND l.repo = ").push_bind(r);
    }
    if let Some(from) = query.range.from {
        qb.push(" AND COALESCE(l.merged_at, l.closed_at, l.updated_at) >= ")
            .push_bind(from);
    }
    if let Some(to) = query.range.to {
        qb.push(" AND COALESCE(l.merged_at, l.closed_at, l.updated_at) <= ")
            .push_bind(to);
    }
    let statuses = normalize_issue_lifecycle_statuses(&query.statuses);
    if !statuses.is_empty() {
        qb.push(" AND l.status IN (");
        let mut separated = qb.separated(", ");
        for status in statuses {
            separated.push_bind(issue_status_as_str(status));
        }
        separated.push_unseparated(")");
    }
    if let Some(agent) = query.range.agent.as_deref() {
        match query.role.unwrap_or(AgentRoleFilter::Any) {
            AgentRoleFilter::Reviewer => {
                qb.push(
                    " AND EXISTS (SELECT 1 FROM issue_participants p \
                     WHERE p.repo = l.repo AND p.issue_number = l.issue_number AND p.agent = ",
                )
                .push_bind(agent)
                .push(" AND p.role = 'reviewer')");
            }
            AgentRoleFilter::Author => {
                qb.push(" AND (l.owner_agent = ")
                    .push_bind(agent)
                    .push(
                        " OR EXISTS (SELECT 1 FROM issue_participants p \
                         WHERE p.repo = l.repo AND p.issue_number = l.issue_number AND p.agent = ",
                    )
                    .push_bind(agent)
                    .push(" AND p.role = 'author'))");
            }
            AgentRoleFilter::Any => {
                qb.push(" AND (l.owner_agent = ")
                    .push_bind(agent)
                    .push(
                        " OR EXISTS (SELECT 1 FROM issue_participants p \
                         WHERE p.repo = l.repo AND p.issue_number = l.issue_number AND p.agent = ",
                    )
                    .push_bind(agent)
                    .push("))");
            }
        }
    }
    if let Some(cur) = cursor {
        qb.push(" AND COALESCE(l.merged_at, l.closed_at, l.updated_at) <= ")
            .push_bind(cur.updated_at)
            .push(" AND (COALESCE(l.merged_at, l.closed_at, l.updated_at) < ")
            .push_bind(cur.updated_at)
            .push(" OR (COALESCE(l.merged_at, l.closed_at, l.updated_at) = ")
            .push_bind(cur.updated_at)
            .push(" AND (l.repo > ")
            .push_bind(cur.repo.as_str())
            .push(" OR (l.repo = ")
            .push_bind(cur.repo.as_str())
            .push(" AND l.issue_number < ")
            .push_bind(cur.issue_number)
            .push("))))");
    }
    qb.push(
        " ORDER BY COALESCE(l.merged_at, l.closed_at, l.updated_at) DESC, l.repo ASC, l.issue_number DESC LIMIT ",
    )
    .push_bind(fetch_limit);
}

/// Builds the cursor-paginated `list_issue_lifecycles` query with optional `repo`,
/// `statuses` (`IN (...)`), `from`/`to`, and `agent`/`role` filtering via `owner_agent` and
/// `issue_participants`.
pub fn build_list_issue_lifecycles_query<'a>(
    query: &'a IssuesQuery,
    cursor: Option<&'a IssuesCursor>,
    fetch_limit: i64,
    key_columns: Option<(Vec<String>, Vec<i64>)>,
) -> QueryBuilder<'a, Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new("");
    push_list_issue_lifecycles_query(&mut qb, query, cursor, fetch_limit, key_columns);
    qb
}

/// Appends the indexed `list_merged_issue_throughput_records` SQL query and bound parameters
/// onto `qb` (ADR 0018 §3.2). Used by [`build_list_merged_issue_throughput_records_query`] and
/// `EXPLAIN` query-plan tests.
pub fn push_list_merged_issue_throughput_records_query<'a>(
    qb: &mut QueryBuilder<'a, Postgres>,
    repo: Option<&'a str>,
    agent: Option<&'a str>,
    workflow: Option<&'a WorkflowId>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) {
    qb.push(
        "SELECT l.repo, l.issue_number, l.issue_trace_id, l.pr_number, \
         l.owner_agent, l.handoff_at, l.merged_by, \
         COALESCE(l.merged_at, l.closed_at, l.updated_at) AS effective_merged_at \
         FROM issue_lifecycles l WHERE l.status = 'merged'",
    );
    if let Some(r) = repo {
        qb.push(" AND l.repo = ").push_bind(r);
    }
    qb.push(" AND COALESCE(l.merged_at, l.closed_at, l.updated_at) >= ")
        .push_bind(from)
        .push(" AND COALESCE(l.merged_at, l.closed_at, l.updated_at) <= ")
        .push_bind(to);

    if let Some(a) = agent {
        qb.push(" AND (l.owner_agent = ")
            .push_bind(a)
            .push(
                " OR EXISTS (SELECT 1 FROM issue_participants p \
                 WHERE p.repo = l.repo AND p.issue_number = l.issue_number \
                 AND p.agent = ",
            )
            .push_bind(a)
            .push(" AND p.role = 'author'))");
    }

    if let Some(wf) = workflow {
        if wf.as_str() == DEFAULT_WORKFLOW {
            qb.push(
                " AND ((l.issue_trace_id <> '' AND EXISTS (SELECT 1 FROM telemetry_events e \
                 WHERE e.repo = l.repo AND e.issue_trace_id = l.issue_trace_id \
                 AND e.workflow = ",
            )
            .push_bind(wf.as_str())
            .push(
                ")) OR l.issue_trace_id = '' OR NOT EXISTS (SELECT 1 FROM telemetry_events e \
                 WHERE e.repo = l.repo AND e.issue_trace_id = l.issue_trace_id))",
            );
        } else {
            qb.push(
                " AND l.issue_trace_id <> '' AND EXISTS (SELECT 1 FROM telemetry_events e \
                 WHERE e.repo = l.repo AND e.issue_trace_id = l.issue_trace_id \
                 AND e.workflow = ",
            )
            .push_bind(wf.as_str())
            .push(")");
        }
    }

    qb.push(
        " ORDER BY COALESCE(l.merged_at, l.closed_at, l.updated_at) DESC, l.repo ASC, l.issue_number DESC",
    );
}

/// Builds the indexed `list_merged_issue_throughput_records` query (ADR 0018 §3.2).
pub fn build_list_merged_issue_throughput_records_query<'a>(
    repo: Option<&'a str>,
    agent: Option<&'a str>,
    workflow: Option<&'a WorkflowId>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> QueryBuilder<'a, Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new("");
    push_list_merged_issue_throughput_records_query(&mut qb, repo, agent, workflow, from, to);
    qb
}

pub fn row_to_merged_issue_throughput_record(
    row: &PgRow,
) -> Result<MergedIssueThroughputRecord, TelemetryStoreError> {
    let issue_number = i64_to_u64(
        row.try_get("issue_number")
            .map_err(|e| map_row_err("issue_number", &e))?,
        "issue_number",
    )?;
    let pr_number: Option<u64> = row
        .try_get::<Option<i64>, _>("pr_number")
        .map_err(|e| map_row_err("pr_number", &e))?
        .map(|v| i64_to_u64(v, "pr_number"))
        .transpose()?;

    Ok(MergedIssueThroughputRecord {
        repo: row.try_get("repo").map_err(|e| map_row_err("repo", &e))?,
        issue_number,
        issue_trace_id: row
            .try_get("issue_trace_id")
            .map_err(|e| map_row_err("issue_trace_id", &e))?,
        pr_number,
        owner_agent: row
            .try_get("owner_agent")
            .map_err(|e| map_row_err("owner_agent", &e))?,
        handoff_at: row
            .try_get("handoff_at")
            .map_err(|e| map_row_err("handoff_at", &e))?,
        merged_by: row
            .try_get("merged_by")
            .map_err(|e| map_row_err("merged_by", &e))?,
        effective_merged_at: row
            .try_get("effective_merged_at")
            .map_err(|e| map_row_err("effective_merged_at", &e))?,
    })
}

/// Builds the `list_issue_participants` query with optional `repo`, `agent`, `role`, and time range.
pub fn build_list_issue_participants_query(
    query: &TimeRangeQuery,
    role: Option<AgentIssueRole>,
) -> QueryBuilder<'_, Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT repo, issue_number, issue_trace_id, agent, role, first_seen_at, last_seen_at \
         FROM issue_participants WHERE TRUE",
    );
    if let Some(r) = query.repo.as_deref() {
        qb.push(" AND repo = ").push_bind(r);
    }
    if let Some(a) = query.agent.as_deref() {
        qb.push(" AND agent = ").push_bind(a);
    }
    if let Some(role_val) = role {
        qb.push(" AND role = ")
            .push_bind(issue_role_as_str(role_val));
    }
    if let Some(from) = query.from {
        qb.push(" AND last_seen_at >= ").push_bind(from);
    }
    if let Some(to) = query.to {
        qb.push(" AND first_seen_at <= ").push_bind(to);
    }
    qb.push(" ORDER BY last_seen_at DESC, repo ASC, issue_number DESC, agent ASC, role ASC");
    qb
}

/// Builds the `query_execution_baselines` query with optional `source`, `repo`, `agent`, and time range.
pub fn build_query_execution_baselines_query<'a>(
    source: Option<BaselineSourceFilter<'a>>,
    query: &'a TimeRangeQuery,
) -> QueryBuilder<'a, Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT event_id, repo, agent, source, category, command_fingerprint, check_name, cache_state, \
         host_profile_hash, runner_label, branch_context, base_sha, head_sha, merge_commit_sha, \
         duration_ms, exit_code, conclusion, ts FROM execution_baselines WHERE TRUE",
    );
    if let Some(filter) = source {
        match filter {
            BaselineSourceFilter::Exact(src) => {
                qb.push(" AND source = ").push_bind(src);
            }
            BaselineSourceFilter::CommandFamily => {
                qb.push(" AND source IN (");
                let mut separated = qb.separated(", ");
                for src in COMMAND_BASELINE_SOURCES {
                    separated.push_bind(*src);
                }
                separated.push_unseparated(")");
            }
            BaselineSourceFilter::CiFamily => {
                qb.push(" AND source IN (");
                let mut separated = qb.separated(", ");
                for src in CI_BASELINE_SOURCES {
                    separated.push_bind(*src);
                }
                separated.push_unseparated(")");
            }
        }
    }
    if let Some(r) = query.repo.as_deref() {
        qb.push(" AND repo = ").push_bind(r);
    }
    if let Some(a) = query.agent.as_deref() {
        qb.push(" AND agent = ").push_bind(a);
    }
    if let Some(from) = query.from {
        qb.push(" AND ts >= ").push_bind(from);
    }
    if let Some(to) = query.to {
        qb.push(" AND ts <= ").push_bind(to);
    }
    qb.push(" ORDER BY ts DESC, event_id ASC");
    qb
}

// ---------- Row mapping helpers ----------

fn map_row_err(col: &str, err: &sqlx_core::Error) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("failed to decode column '{col}': {err}"))
}

pub fn row_to_stored_event(row: &PgRow) -> Result<StoredTelemetryEvent, TelemetryStoreError> {
    let seq: i64 = row.try_get("seq").map_err(|e| map_row_err("seq", &e))?;
    let event_id: String = row
        .try_get("event_id")
        .map_err(|e| map_row_err("event_id", &e))?;
    let schema_ver_i32: i32 = row
        .try_get("telemetry_schema_version")
        .map_err(|e| map_row_err("telemetry_schema_version", &e))?;
    let telemetry_schema_version = i32_to_u32(schema_ver_i32, "telemetry_schema_version")?;
    let ts: DateTime<Utc> = row.try_get("ts").map_err(|e| map_row_err("ts", &e))?;
    let level_raw: String = row.try_get("level").map_err(|e| map_row_err("level", &e))?;
    let level = parse_log_level(&level_raw)?;
    let event: String = row.try_get("event").map_err(|e| map_row_err("event", &e))?;
    let agent: String = row.try_get("agent").map_err(|e| map_row_err("agent", &e))?;
    let repo: String = row.try_get("repo").map_err(|e| map_row_err("repo", &e))?;
    let run_id: String = row
        .try_get("run_id")
        .map_err(|e| map_row_err("run_id", &e))?;
    let workflow_raw: String = row
        .try_get("workflow")
        .map_err(|e| map_row_err("workflow", &e))?;
    let workflow = WorkflowId::from_str(&workflow_raw)
        .map_err(|e| TelemetryStoreError::Query(format!("invalid workflow: {e}")))?;
    let stage_raw: Option<String> = row.try_get("stage").map_err(|e| map_row_err("stage", &e))?;
    let stage = stage_raw
        .as_deref()
        .map(StageId::from_str)
        .transpose()
        .map_err(|e| TelemetryStoreError::Query(format!("invalid stage: {e}")))?;
    let issue_number_i64: Option<i64> = row
        .try_get("issue_number")
        .map_err(|e| map_row_err("issue_number", &e))?;
    let issue_number = issue_number_i64
        .map(|v| i64_to_u64(v, "issue_number"))
        .transpose()?;
    let issue_trace_id: Option<String> = row
        .try_get("issue_trace_id")
        .map_err(|e| map_row_err("issue_trace_id", &e))?;
    let pr_number_i64: Option<i64> = row
        .try_get("pr_number")
        .map_err(|e| map_row_err("pr_number", &e))?;
    let pr_number = pr_number_i64
        .map(|v| i64_to_u64(v, "pr_number"))
        .transpose()?;
    let base_sha: Option<String> = row
        .try_get("base_sha")
        .map_err(|e| map_row_err("base_sha", &e))?;
    let head_sha: Option<String> = row
        .try_get("head_sha")
        .map_err(|e| map_row_err("head_sha", &e))?;
    let merge_commit_sha: Option<String> = row
        .try_get("merge_commit_sha")
        .map_err(|e| map_row_err("merge_commit_sha", &e))?;
    let copilot_session_id: Option<String> = row
        .try_get("copilot_session_id")
        .map_err(|e| map_row_err("copilot_session_id", &e))?;
    let fields_json: Value = row
        .try_get("fields_json")
        .map_err(|e| map_row_err("fields_json", &e))?;
    let fields = match fields_json {
        Value::Object(map) => map,
        _ => Map::new(),
    };

    Ok(StoredTelemetryEvent {
        seq,
        record: LogRecord {
            telemetry_schema_version,
            event_id,
            ts,
            level,
            event,
            agent,
            repo,
            run_id,
            workflow,
            stage,
            issue_number,
            issue_trace_id,
            pr_number,
            base_sha,
            head_sha,
            merge_commit_sha,
            copilot_session_id,
            fields,
        },
    })
}

pub fn row_to_fleet_state(row: &PgRow) -> Result<AgentFleetStateRecord, TelemetryStoreError> {
    let revision_json: Option<serde_json::Value> = row
        .try_get("revision_json")
        .map_err(|e| map_row_err("revision_json", &e))?;
    let host_profile_val: Value = row
        .try_get("host_profile_json")
        .map_err(|e| map_row_err("host_profile_json", &e))?;
    let host_profile: HostProfile = serde_json::from_value(host_profile_val).map_err(|e| {
        TelemetryStoreError::Query(format!("invalid host_profile_json payload: {e}"))
    })?;
    let reported_state_raw: String = row
        .try_get("reported_state")
        .map_err(|e| map_row_err("reported_state", &e))?;
    let reported_state = parse_runner_state(&reported_state_raw)?;
    let workflow_raw: String = row
        .try_get("workflow")
        .map_err(|e| map_row_err("workflow", &e))?;
    let workflow = WorkflowId::from_str(&workflow_raw)
        .map_err(|e| TelemetryStoreError::Query(format!("invalid workflow: {e}")))?;
    let stage_raw: Option<String> = row.try_get("stage").map_err(|e| map_row_err("stage", &e))?;
    let stage = stage_raw
        .as_deref()
        .map(StageId::from_str)
        .transpose()
        .map_err(|e| TelemetryStoreError::Query(format!("invalid stage: {e}")))?;

    let issue_number = row
        .try_get::<Option<i64>, _>("issue_number")
        .map_err(|e| map_row_err("issue_number", &e))?
        .map(|v| i64_to_u64(v, "issue_number"))
        .transpose()?;
    let pr_number = row
        .try_get::<Option<i64>, _>("pr_number")
        .map_err(|e| map_row_err("pr_number", &e))?
        .map(|v| i64_to_u64(v, "pr_number"))
        .transpose()?;
    let active_issue_count = i32_to_u32(
        row.try_get("active_issue_count")
            .map_err(|e| map_row_err("active_issue_count", &e))?,
        "active_issue_count",
    )?;
    let polling_interval_seconds = i64_to_u64(
        row.try_get("polling_interval_seconds")
            .map_err(|e| map_row_err("polling_interval_seconds", &e))?,
        "polling_interval_seconds",
    )?;
    let heartbeat_interval_seconds = i64_to_u64(
        row.try_get("heartbeat_interval_seconds")
            .map_err(|e| map_row_err("heartbeat_interval_seconds", &e))?,
        "heartbeat_interval_seconds",
    )?;
    let max_active_backlog_items = row
        .try_get::<Option<i32>, _>("max_active_backlog_items")
        .map_err(|e| map_row_err("max_active_backlog_items", &e))?
        .map(|v| i32_to_u32(v, "max_active_backlog_items"))
        .transpose()?;

    Ok(AgentFleetStateRecord {
        repo: row.try_get("repo").map_err(|e| map_row_err("repo", &e))?,
        agent: row.try_get("agent").map_err(|e| map_row_err("agent", &e))?,
        run_id: row
            .try_get("run_id")
            .map_err(|e| map_row_err("run_id", &e))?,
        runner_version: row
            .try_get("runner_version")
            .map_err(|e| map_row_err("runner_version", &e))?,
        revision: revision_json
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| {
                TelemetryStoreError::Query(format!("invalid revision_json payload: {e}"))
            })?,
        host_profile,
        reported_state,
        workflow,
        stage,
        stage_started_at: row
            .try_get("stage_started_at")
            .map_err(|e| map_row_err("stage_started_at", &e))?,
        issue_number,
        issue_trace_id: row
            .try_get("issue_trace_id")
            .map_err(|e| map_row_err("issue_trace_id", &e))?,
        pr_number,
        model: row.try_get("model").map_err(|e| map_row_err("model", &e))?,
        active_issue_count,
        polling_interval_seconds,
        heartbeat_interval_seconds,
        max_active_backlog_items,
        last_error: row
            .try_get("last_error")
            .map_err(|e| map_row_err("last_error", &e))?,
        last_seen_at: row
            .try_get("last_seen_at")
            .map_err(|e| map_row_err("last_seen_at", &e))?,
        stopped_at: row
            .try_get("stopped_at")
            .map_err(|e| map_row_err("stopped_at", &e))?,
    })
}

pub fn row_to_github_timeline_event(
    row: &PgRow,
) -> Result<StoredGitHubTimelineEvent, TelemetryStoreError> {
    let entity_number = i64_to_u64(
        row.try_get("entity_number")
            .map_err(|e| map_row_err("entity_number", &e))?,
        "entity_number",
    )?;
    let pr_number = row
        .try_get::<Option<i64>, _>("pr_number")
        .map_err(|e| map_row_err("pr_number", &e))?
        .map(|v| i64_to_u64(v, "pr_number"))
        .transpose()?;

    Ok(StoredGitHubTimelineEvent {
        repo: row.try_get("repo").map_err(|e| map_row_err("repo", &e))?,
        entity_type: row
            .try_get("entity_type")
            .map_err(|e| map_row_err("entity_type", &e))?,
        entity_number,
        github_event_id: row
            .try_get("github_event_id")
            .map_err(|e| map_row_err("github_event_id", &e))?,
        event_type: row
            .try_get("event_type")
            .map_err(|e| map_row_err("event_type", &e))?,
        actor: row.try_get("actor").map_err(|e| map_row_err("actor", &e))?,
        label_name: row
            .try_get("label_name")
            .map_err(|e| map_row_err("label_name", &e))?,
        pr_number,
        merge_commit_sha: row
            .try_get("merge_commit_sha")
            .map_err(|e| map_row_err("merge_commit_sha", &e))?,
        state_reason: row
            .try_get("state_reason")
            .map_err(|e| map_row_err("state_reason", &e))?,
        occurred_at: row
            .try_get("occurred_at")
            .map_err(|e| map_row_err("occurred_at", &e))?,
    })
}

pub fn row_to_issue_lifecycle(row: &PgRow) -> Result<IssueLifecycleSummary, TelemetryStoreError> {
    let get_u64 = |col: &str| -> Result<u64, TelemetryStoreError> {
        let v: i64 = row.try_get(col).map_err(|e| map_row_err(col, &e))?;
        i64_to_u64(v, col)
    };
    let get_opt_u64 = |col: &str| -> Result<Option<u64>, TelemetryStoreError> {
        let v: Option<i64> = row.try_get(col).map_err(|e| map_row_err(col, &e))?;
        v.map(|n| i64_to_u64(n, col)).transpose()
    };
    let get_u32 = |col: &str| -> Result<u32, TelemetryStoreError> {
        let v: i32 = row.try_get(col).map_err(|e| map_row_err(col, &e))?;
        i32_to_u32(v, col)
    };

    let status_raw: String = row
        .try_get("status")
        .map_err(|e| map_row_err("status", &e))?;

    Ok(IssueLifecycleSummary {
        repo: row.try_get("repo").map_err(|e| map_row_err("repo", &e))?,
        issue_number: get_u64("issue_number")?,
        issue_trace_id: row
            .try_get("issue_trace_id")
            .map_err(|e| map_row_err("issue_trace_id", &e))?,
        status: parse_issue_status(&status_raw)?,
        owner_agent: row
            .try_get("owner_agent")
            .map_err(|e| map_row_err("owner_agent", &e))?,
        pr_number: get_opt_u64("pr_number")?,
        issue_created_at: row
            .try_get("issue_created_at")
            .map_err(|e| map_row_err("issue_created_at", &e))?,
        triage_completed_at: row
            .try_get("triage_completed_at")
            .map_err(|e| map_row_err("triage_completed_at", &e))?,
        first_claimed_at: row
            .try_get("first_claimed_at")
            .map_err(|e| map_row_err("first_claimed_at", &e))?,
        pr_opened_at: row
            .try_get("pr_opened_at")
            .map_err(|e| map_row_err("pr_opened_at", &e))?,
        handoff_at: row
            .try_get("handoff_at")
            .map_err(|e| map_row_err("handoff_at", &e))?,
        merged_at: row
            .try_get("merged_at")
            .map_err(|e| map_row_err("merged_at", &e))?,
        closed_at: row
            .try_get("closed_at")
            .map_err(|e| map_row_err("closed_at", &e))?,
        merged_by: row
            .try_get("merged_by")
            .map_err(|e| map_row_err("merged_by", &e))?,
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
        rework_unavailable: row
            .try_get("rework_unavailable")
            .map_err(|e| map_row_err("rework_unavailable", &e))?,
        rework_active_agent_execution_ms: get_u64("rework_active_agent_execution_ms")?,
        rework_remote_ci_wait_ms: get_u64("rework_remote_ci_wait_ms")?,
        rework_peer_review_queue_wait_ms: get_u64("rework_peer_review_queue_wait_ms")?,
        workflow: WorkflowId::from_str(
            row.try_get("workflow")
                .map_err(|e| map_row_err("workflow", &e))?,
        )
        .map_err(|e| TelemetryStoreError::Query(format!("invalid workflow: {e}")))?,
        has_runner_telemetry: row
            .try_get("has_runner_telemetry")
            .map_err(|e| map_row_err("has_runner_telemetry", &e))?,
        pre_claim_human_wait_ms: get_u64("pre_claim_human_wait_ms")?,
        first_pass_ms: get_u64("first_pass_ms")?,
        backward_loop_ms: get_u64("backward_loop_ms")?,
        intra_phase_loop_ms: get_u64("intra_phase_loop_ms")?,
        backward_loop_cycles: get_u32("backward_loop_cycles")?,
        intra_phase_loop_cycles: get_u32("intra_phase_loop_cycles")?,
        loop_breakdown: serde_json::from_str(
            row.try_get("loop_summary_json")
                .map_err(|e| map_row_err("loop_summary_json", &e))?,
        )
        .map_err(|e| TelemetryStoreError::Query(format!("invalid loop_summary_json: {e}")))?,
        rework_rounds: get_u32("rework_rounds")?,
        review_rounds: get_u32("review_rounds")?,
        escalation_count: get_u32("escalation_count")?,
        total_ai_credits: row
            .try_get("total_ai_credits")
            .map_err(|e| map_row_err("total_ai_credits", &e))?,
        total_input_tokens: get_u64("total_input_tokens")?,
        total_output_tokens: get_u64("total_output_tokens")?,
        updated_at: row
            .try_get("updated_at")
            .map_err(|e| map_row_err("updated_at", &e))?,
    })
}

pub fn row_to_issue_participant(
    row: &PgRow,
) -> Result<IssueParticipantRecord, TelemetryStoreError> {
    let issue_number = i64_to_u64(
        row.try_get("issue_number")
            .map_err(|e| map_row_err("issue_number", &e))?,
        "issue_number",
    )?;
    let role_raw: String = row.try_get("role").map_err(|e| map_row_err("role", &e))?;

    Ok(IssueParticipantRecord {
        repo: row.try_get("repo").map_err(|e| map_row_err("repo", &e))?,
        issue_number,
        issue_trace_id: row
            .try_get("issue_trace_id")
            .map_err(|e| map_row_err("issue_trace_id", &e))?,
        agent: row.try_get("agent").map_err(|e| map_row_err("agent", &e))?,
        role: parse_issue_role(&role_raw)?,
        first_seen_at: row
            .try_get("first_seen_at")
            .map_err(|e| map_row_err("first_seen_at", &e))?,
        last_seen_at: row
            .try_get("last_seen_at")
            .map_err(|e| map_row_err("last_seen_at", &e))?,
    })
}

pub fn row_to_execution_baseline(
    row: &PgRow,
) -> Result<ExecutionBaselineRecord, TelemetryStoreError> {
    let duration_ms = i64_to_u64(
        row.try_get("duration_ms")
            .map_err(|e| map_row_err("duration_ms", &e))?,
        "duration_ms",
    )?;

    Ok(ExecutionBaselineRecord {
        event_id: row
            .try_get("event_id")
            .map_err(|e| map_row_err("event_id", &e))?,
        repo: row.try_get("repo").map_err(|e| map_row_err("repo", &e))?,
        agent: row.try_get("agent").map_err(|e| map_row_err("agent", &e))?,
        source: row
            .try_get("source")
            .map_err(|e| map_row_err("source", &e))?,
        category: row
            .try_get("category")
            .map_err(|e| map_row_err("category", &e))?,
        command_fingerprint: row
            .try_get("command_fingerprint")
            .map_err(|e| map_row_err("command_fingerprint", &e))?,
        check_name: row
            .try_get("check_name")
            .map_err(|e| map_row_err("check_name", &e))?,
        cache_state: row
            .try_get("cache_state")
            .map_err(|e| map_row_err("cache_state", &e))?,
        host_profile_hash: row
            .try_get("host_profile_hash")
            .map_err(|e| map_row_err("host_profile_hash", &e))?,
        runner_label: row
            .try_get("runner_label")
            .map_err(|e| map_row_err("runner_label", &e))?,
        branch_context: row
            .try_get("branch_context")
            .map_err(|e| map_row_err("branch_context", &e))?,
        base_sha: row
            .try_get("base_sha")
            .map_err(|e| map_row_err("base_sha", &e))?,
        head_sha: row
            .try_get("head_sha")
            .map_err(|e| map_row_err("head_sha", &e))?,
        merge_commit_sha: row
            .try_get("merge_commit_sha")
            .map_err(|e| map_row_err("merge_commit_sha", &e))?,
        duration_ms,
        exit_code: row
            .try_get("exit_code")
            .map_err(|e| map_row_err("exit_code", &e))?,
        conclusion: row
            .try_get("conclusion")
            .map_err(|e| map_row_err("conclusion", &e))?,
        ts: row.try_get("ts").map_err(|e| map_row_err("ts", &e))?,
    })
}

/// Decodes an optional events cursor from [`PaginationQuery`].
pub fn decode_events_cursor(
    pagination: &PaginationQuery,
) -> Result<Option<EventsCursor>, TelemetryStoreError> {
    pagination
        .cursor
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(EventsCursor::decode)
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_migrated_columns(table: &str, columns: &[&str]) {
        use crate::migrations::{MIGRATIONS, split_sql_statements};

        let selected: BTreeSet<_> = columns.iter().copied().collect();
        assert_eq!(selected.len(), columns.len(), "duplicate {table} column");

        // The initial DDL has one column per line; CHECK continuations are indented further.
        let (_, definition) = MIGRATIONS[0]
            .sql
            .split_once(&format!("CREATE TABLE IF NOT EXISTS {table} ("))
            .expect("initial table definition");
        let mut migrated: BTreeSet<_> = definition
            .split_once(");")
            .unwrap()
            .0
            .lines()
            .filter_map(|line| line.strip_prefix("    "))
            .filter(|line| line.starts_with(|c: char| c.is_ascii_lowercase()))
            .map(|line| line.split_whitespace().next().unwrap().to_owned())
            .collect();
        for migration in &MIGRATIONS[1..] {
            for statement in split_sql_statements(migration.sql) {
                let words = statement.split_whitespace().collect::<Vec<_>>();
                if let ["ALTER", "TABLE", name, "ADD", "COLUMN", rest @ ..] = words.as_slice()
                    && *name == table
                {
                    let rest = rest.strip_prefix(&["IF", "NOT", "EXISTS"]).unwrap_or(rest);
                    migrated.insert(rest[0].to_owned());
                }
            }
        }
        assert_eq!(
            selected,
            migrated.iter().map(String::as_str).collect(),
            "{table}"
        );
    }

    #[test]
    fn lifecycle_selects_cover_migrated_columns_once_with_matching_aliases() {
        assert_migrated_columns("issue_lifecycles", ISSUE_LIFECYCLE_COLUMNS);
        let columns = ISSUE_LIFECYCLE_COLUMNS.join(", ");
        assert_eq!(
            ISSUE_LIFECYCLE_SELECT.as_str(),
            format!("SELECT {columns} FROM issue_lifecycles")
        );

        let query = IssuesQuery::default();
        let mut qb = QueryBuilder::<Postgres>::new("EXPLAIN ");
        push_list_issue_lifecycles_query(&mut qb, &query, None, 25, None);
        let aliased = ISSUE_LIFECYCLE_COLUMNS.join(", l.");
        assert!(qb.sql().starts_with(&format!(
            "EXPLAIN SELECT l.{aliased} FROM issue_lifecycles l WHERE TRUE "
        )));
    }

    #[test]
    fn fleet_selects_share_all_migrated_columns_once() {
        let columns = AGENT_FLEET_STATE_SELECT
            .strip_prefix("SELECT ")
            .unwrap()
            .strip_suffix(" FROM agent_fleet_state")
            .unwrap()
            .split(", ")
            .collect::<Vec<_>>();
        assert_migrated_columns("agent_fleet_state", &columns);
        let qb = build_list_fleet_agents_query(None, None);
        assert!(
            qb.sql()
                .starts_with(&format!("{AGENT_FLEET_STATE_SELECT} WHERE TRUE "))
        );
    }

    fn dt(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn cursors_round_trip_and_reject_corrupt_input() {
        let ev_cur = EventsCursor {
            ts: dt("2026-12-11T12:34:56.789Z"),
            seq: 42,
        };
        let encoded = ev_cur.encode();
        assert_eq!(EventsCursor::decode(&encoded).unwrap(), ev_cur);
        assert!(matches!(
            EventsCursor::decode("not-valid-base64!!!"),
            Err(TelemetryStoreError::Validation(_))
        ));

        let issue_cur = IssuesCursor {
            updated_at: dt("2026-12-11T12:34:56Z"),
            repo: "octo/demo".to_string(),
            issue_number: 49,
        };
        let legacy = URL_SAFE_NO_PAD.encode(
            br#"{"updated_at":"2026-12-11T12:34:56Z","repo":"octo/demo","issue_number":49}"#,
        );
        let pagination = PaginationQuery {
            cursor: Some(legacy),
            limit: None,
        };
        assert_eq!(
            IssuesQuery::default()
                .decode_cursor(
                    &pagination,
                    fabrica_core::telemetry_api::LegacyIssuesCursor::Base64Json
                )
                .unwrap(),
            Some(issue_cur)
        );
    }

    #[test]
    fn list_events_after_seq_query_applies_optional_filters() {
        let qb_agent =
            build_list_events_after_seq_query(None, Some("octo-agent-alejandro[bot]"), 10, 100);
        let sql_agent = qb_agent.sql();
        assert!(sql_agent.contains("WHERE seq > $1"));
        assert!(!sql_agent.contains("AND repo ="));
        assert!(sql_agent.contains("AND agent = $2"));
        assert!(sql_agent.contains("ORDER BY seq ASC LIMIT $3"));

        let qb_repo = build_list_events_after_seq_query(Some("octo/demo"), None, 10, 50);
        let sql_repo = qb_repo.sql();
        assert!(sql_repo.contains("WHERE seq > $1"));
        assert!(sql_repo.contains("AND repo = $2"));
        assert!(!sql_repo.contains("AND agent ="));
        assert!(sql_repo.contains("ORDER BY seq ASC LIMIT $3"));
    }

    #[test]
    fn list_issue_lifecycles_query_joins_issue_participants_for_agent_and_role() {
        let query = IssuesQuery {
            range: TimeRangeQuery {
                repo: None, // all-repo aggregation
                agent: Some("octo-agent-beatriz[bot]".to_string()),
                from: Some(dt("2026-12-01T00:00:00Z")),
                to: Some(dt("2026-12-12T00:00:00Z")),
            },
            statuses: vec![IssueLifecycleStatus::Merged],
            role: Some(AgentRoleFilter::Reviewer),
            ..Default::default()
        };
        let cursor = IssuesCursor {
            updated_at: dt("2026-12-10T00:00:00Z"),
            repo: "octo/alpha".to_string(),
            issue_number: 12,
        };
        let qb = build_list_issue_lifecycles_query(&query, Some(&cursor), 51, None);
        let sql = qb.sql();

        assert!(!sql.contains("AND l.repo ="));
        assert!(sql.contains("AND COALESCE(l.merged_at, l.closed_at, l.updated_at) >= $1"));
        assert!(sql.contains("AND COALESCE(l.merged_at, l.closed_at, l.updated_at) <= $2"));
        assert!(sql.contains("AND l.status IN ($3)"));
        assert!(!sql.contains("l.owner_agent ="));
        assert!(sql.contains("EXISTS (SELECT 1 FROM issue_participants p"));
        assert!(sql.contains("AND p.agent = $4"));
        assert!(sql.contains("AND p.role = 'reviewer'"));
        assert!(sql.contains("AND COALESCE(l.merged_at, l.closed_at, l.updated_at) <= $5"));
        assert!(sql.contains("AND (COALESCE(l.merged_at, l.closed_at, l.updated_at) < $6"));
        assert!(sql.contains(
            "ORDER BY COALESCE(l.merged_at, l.closed_at, l.updated_at) DESC, l.repo ASC, l.issue_number DESC LIMIT"
        ));

        let author_query = IssuesQuery {
            range: TimeRangeQuery {
                repo: Some("octo/alpha".to_string()),
                agent: Some("fabrica-agent-1".to_string()),
                ..Default::default()
            },
            role: Some(AgentRoleFilter::Author),
            ..Default::default()
        };
        let author_qb = build_list_issue_lifecycles_query(&author_query, None, 50, None);
        let author_sql = author_qb.sql();
        assert!(author_sql.contains(
            "AND (l.owner_agent = $2 OR EXISTS (SELECT 1 FROM issue_participants p \
             WHERE p.repo = l.repo AND p.issue_number = l.issue_number AND p.agent = $3 \
             AND p.role = 'author'))"
        ));
        assert!(author_sql.contains("LIMIT $4"));

        for role in [None, Some(AgentRoleFilter::Any)] {
            let any_query = IssuesQuery {
                range: TimeRangeQuery {
                    agent: Some("fabrica-agent-1".to_string()),
                    ..Default::default()
                },
                role,
                ..Default::default()
            };
            let any_qb = build_list_issue_lifecycles_query(&any_query, None, 25, None);
            let any_sql = any_qb.sql();
            assert!(any_sql.contains(
                "AND (l.owner_agent = $1 OR EXISTS (SELECT 1 FROM issue_participants p \
                 WHERE p.repo = l.repo AND p.issue_number = l.issue_number AND p.agent = $2))"
            ));
            assert!(!any_sql.contains("AND p.role ="));
            assert!(any_sql.contains("LIMIT $3"));
        }
    }

    #[test]
    fn list_issue_lifecycles_query_builds_deduplicated_multi_status_in_clause() {
        let multi = IssuesQuery {
            statuses: vec![
                IssueLifecycleStatus::InProgress,
                IssueLifecycleStatus::AwaitingReview,
                IssueLifecycleStatus::InProgress,
            ],
            ..Default::default()
        };
        let qb = build_list_issue_lifecycles_query(&multi, None, 25, None);
        assert!(qb.sql().contains("AND l.status IN ($1, $2)"));
        assert!(qb.sql().contains("LIMIT $3"));

        let unfiltered = IssuesQuery::default();
        let qb_unfiltered = build_list_issue_lifecycles_query(&unfiltered, None, 25, None);
        assert!(!qb_unfiltered.sql().contains("AND l.status"));
    }

    #[test]
    fn fleet_participants_and_baselines_queries_support_optional_repo_and_agent() {
        let fleet_all = build_list_fleet_agents_query(None, None);
        assert!(!fleet_all.sql().contains("AND repo ="));
        assert!(!fleet_all.sql().contains("AND agent ="));

        let fleet_both = build_list_fleet_agents_query(Some("octo/a"), Some("bot-a"));
        assert!(fleet_both.sql().contains("AND repo = $1"));
        assert!(fleet_both.sql().contains("AND agent = $2"));
    }

    #[test]
    fn list_issue_participants_query_uses_inclusive_interval_overlap() {
        let range = TimeRangeQuery {
            from: Some(dt("2026-12-12T10:00:00Z")),
            to: Some(dt("2026-12-12T11:00:00Z")),
            ..Default::default()
        };
        let qb = build_list_issue_participants_query(&range, None);
        assert!(qb.sql().contains("AND last_seen_at >= $1"));
        assert!(qb.sql().contains("AND first_seen_at <= $2"));
    }

    #[test]
    fn list_events_by_names_query_builds_in_clause_and_optional_filters() {
        let query = TimeRangeQuery {
            repo: Some("octo/alpha".to_string()),
            agent: Some("octo-agent-alejandro[bot]".to_string()),
            from: Some(dt("2026-12-01T00:00:00Z")),
            to: Some(dt("2026-12-12T00:00:00Z")),
        };
        let names = ["pr.merged", "review.submitted"];
        let qb = build_list_events_by_names_query(&names, &query);
        let sql = qb.sql();

        assert!(sql.contains("WHERE event IN ($1, $2)"));
        assert!(sql.contains("AND repo = $3"));
        assert!(sql.contains("AND agent = $4"));
        assert!(sql.contains("AND ts >= $5"));
        assert!(sql.contains("AND ts <= $6"));
        assert!(sql.contains("ORDER BY ts ASC, seq ASC"));

        let range = TimeRangeQuery {
            repo: Some("octo/a".to_string()),
            agent: Some("bot-a".to_string()),
            from: None,
            to: None,
        };
        let part_qb = build_list_issue_participants_query(&range, Some(AgentIssueRole::Author));
        assert!(part_qb.sql().contains("AND repo = $1"));
        assert!(part_qb.sql().contains("AND agent = $2"));
        assert!(part_qb.sql().contains("AND role = $3"));

        let base_qb = build_query_execution_baselines_query(
            Some(BaselineSourceFilter::Exact("runner_gate")),
            &range,
        );
        assert!(base_qb.sql().contains("SELECT event_id, repo, agent,"));
        assert!(base_qb.sql().contains("AND source = $1"));
        assert!(base_qb.sql().contains("AND repo = $2"));
        assert!(base_qb.sql().contains("AND agent = $3"));

        let exact_cmd_qb = build_query_execution_baselines_query(
            Some(BaselineSourceFilter::Exact("command")),
            &range,
        );
        assert!(exact_cmd_qb.sql().contains("AND source = $1"));
        assert!(!exact_cmd_qb.sql().contains("AND source IN ("));
        assert!(exact_cmd_qb.sql().contains("AND repo = $2"));
        assert!(exact_cmd_qb.sql().contains("AND agent = $3"));

        let cmd_family_qb = build_query_execution_baselines_query(
            Some(BaselineSourceFilter::CommandFamily),
            &range,
        );
        assert!(cmd_family_qb.sql().contains("AND source IN ($1, $2, $3)"));
        assert!(cmd_family_qb.sql().contains("AND repo = $4"));
        assert!(cmd_family_qb.sql().contains("AND agent = $5"));

        let ci_family_qb =
            build_query_execution_baselines_query(Some(BaselineSourceFilter::CiFamily), &range);
        assert!(ci_family_qb.sql().contains("AND source IN ($1, $2, $3)"));
        assert!(ci_family_qb.sql().contains("AND repo = $4"));
        assert!(ci_family_qb.sql().contains("AND agent = $5"));

        let unfiltered_qb = build_query_execution_baselines_query(None, &range);
        assert!(!unfiltered_qb.sql().contains("AND source"));
        assert!(unfiltered_qb.sql().contains("AND repo = $1"));
        assert!(unfiltered_qb.sql().contains("AND agent = $2"));
    }

    #[test]
    fn list_events_for_work_items_query_pairs_each_key_with_repo_and_deduplicates_filters() {
        let names = ["pr.opened", "copilot.completed", "pr.opened"];
        let work_items = vec![
            EventWorkItemFilter::Pr {
                repo: "octo/alpha".to_string(),
                pr_number: 100,
            },
            EventWorkItemFilter::Pr {
                repo: "octo/alpha".to_string(),
                pr_number: 100,
            },
            EventWorkItemFilter::Pr {
                repo: "octo/alpha".to_string(),
                pr_number: 101,
            },
            EventWorkItemFilter::IssueTrace {
                repo: "octo/alpha".to_string(),
                issue_trace_id: "trace-10".to_string(),
            },
            EventWorkItemFilter::Issue {
                repo: "octo/alpha".to_string(),
                issue_number: 10,
            },
            EventWorkItemFilter::IssueTrace {
                repo: "octo/beta".to_string(),
                issue_trace_id: "trace-20".to_string(),
            },
        ];
        let qb = build_list_events_for_work_items_query(
            &names,
            &work_items,
            Some(dt("2026-12-12T00:00:00Z")),
        )
        .expect("query builds");
        let sql = qb.sql();

        assert!(sql.contains("WHERE event IN ($1, $2)"));
        assert!(sql.contains(
            "AND ((repo = $3 AND pr_number IN ($4, $5)) OR (repo = $6 AND issue_trace_id IN ($7)) \
             OR (repo = $8 AND issue_number IN ($9)) OR (repo = $10 AND issue_trace_id IN ($11)))"
        ));
        assert!(sql.contains("AND ts <= $12"));
        assert!(sql.contains("ORDER BY ts ASC, seq ASC"));
    }

    #[test]
    fn get_issue_lifecycles_batch_query_groups_by_repo_and_deduplicates_keys() {
        let keys = vec![
            ("octo/beta".to_string(), 20),
            ("octo/alpha".to_string(), 10),
            ("octo/alpha".to_string(), 10),
            ("octo/alpha".to_string(), 12),
        ];
        let qb = build_get_issue_lifecycles_batch_query(&keys).expect("query builds");
        let sql = qb.sql();

        assert!(sql.starts_with(ISSUE_LIFECYCLE_SELECT.as_str()));
        assert!(sql.contains("FROM issue_lifecycles WHERE "));
        assert!(sql.contains(
            "WHERE (repo = $1 AND issue_number IN ($2, $3)) OR (repo = $4 AND issue_number IN ($5))"
        ));

        assert!(matches!(
            build_get_issue_lifecycles_batch_query(&[]),
            Err(TelemetryStoreError::Validation(_))
        ));
        assert!(matches!(
            build_get_issue_lifecycles_batch_query(&[("octo/alpha".to_string(), u64::MAX)]),
            Err(TelemetryStoreError::Validation(_))
        ));
    }

    #[test]
    fn list_merged_issue_throughput_records_query_avoids_events_join_when_workflow_none() {
        let from = dt("2026-12-01T00:00:00Z");
        let to = dt("2026-12-10T00:00:00Z");

        let qb_no_wf = build_list_merged_issue_throughput_records_query(
            Some("octo/alpha"),
            Some("octo-agent-alejandro[bot]"),
            None,
            from,
            to,
        );
        let sql_no_wf = qb_no_wf.sql();
        assert!(sql_no_wf.contains("WHERE l.status = 'merged'"));
        assert!(sql_no_wf.contains("AND l.repo = $1"));
        assert!(sql_no_wf.contains("AND COALESCE(l.merged_at, l.closed_at, l.updated_at) >= $2"));
        assert!(sql_no_wf.contains("AND COALESCE(l.merged_at, l.closed_at, l.updated_at) <= $3"));
        assert!(
            sql_no_wf
                .contains("AND (l.owner_agent = $4 OR EXISTS (SELECT 1 FROM issue_participants p")
        );
        assert!(sql_no_wf.contains("AND p.role = 'author'"));
        assert!(!sql_no_wf.contains("telemetry_events"));
        assert!(sql_no_wf.contains(
            "ORDER BY COALESCE(l.merged_at, l.closed_at, l.updated_at) DESC, l.repo ASC, l.issue_number DESC"
        ));

        let default_wf = WorkflowId::feature_delivery();
        let qb_default_wf = build_list_merged_issue_throughput_records_query(
            None,
            None,
            Some(&default_wf),
            from,
            to,
        );
        let sql_default_wf = qb_default_wf.sql();
        assert!(sql_default_wf.contains("telemetry_events"));
        assert!(sql_default_wf.contains("NOT EXISTS (SELECT 1 FROM telemetry_events e"));

        let custom_wf = WorkflowId::new("security_review").unwrap();
        let qb_custom_wf = build_list_merged_issue_throughput_records_query(
            None,
            None,
            Some(&custom_wf),
            from,
            to,
        );
        let sql_custom_wf = qb_custom_wf.sql();
        assert!(sql_custom_wf.contains("EXISTS (SELECT 1 FROM telemetry_events e"));
        assert!(!sql_custom_wf.contains("NOT EXISTS"));
    }
}
