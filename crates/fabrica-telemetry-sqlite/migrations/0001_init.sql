-- Fabrica Telemetry Phase 1 SQLite Schema (ADR 0007 / ADR 0008)

CREATE TABLE IF NOT EXISTS telemetry_events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT NOT NULL UNIQUE,
    telemetry_schema_version INTEGER NOT NULL,
    ts TEXT NOT NULL,
    level TEXT NOT NULL,
    event TEXT NOT NULL,
    agent TEXT NOT NULL,
    repo TEXT NOT NULL,
    run_id TEXT NOT NULL,
    stage TEXT,
    issue_number INTEGER,
    issue_trace_id TEXT,
    pr_number INTEGER,
    base_sha TEXT,
    head_sha TEXT,
    merge_commit_sha TEXT,
    copilot_session_id TEXT,
    fields_json TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_telemetry_events_repo_trace_ts
    ON telemetry_events (repo, issue_trace_id, ts);
CREATE INDEX IF NOT EXISTS idx_telemetry_events_repo_agent_ts
    ON telemetry_events (repo, agent, ts);
CREATE INDEX IF NOT EXISTS idx_telemetry_events_agent_ts
    ON telemetry_events (agent, ts);
CREATE INDEX IF NOT EXISTS idx_telemetry_events_event_ts
    ON telemetry_events (event, ts);
CREATE INDEX IF NOT EXISTS idx_telemetry_events_repo_head_sha
    ON telemetry_events (repo, head_sha);
CREATE INDEX IF NOT EXISTS idx_telemetry_events_repo_merge_commit_sha
    ON telemetry_events (repo, merge_commit_sha);

CREATE TABLE IF NOT EXISTS telemetry_metrics (
    metric_id TEXT PRIMARY KEY,
    telemetry_schema_version INTEGER NOT NULL,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    value REAL NOT NULL,
    ts TEXT NOT NULL,
    repo TEXT NOT NULL,
    agent TEXT NOT NULL,
    labels_json TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_telemetry_metrics_repo_name_ts
    ON telemetry_metrics (repo, name, ts);
CREATE INDEX IF NOT EXISTS idx_telemetry_metrics_agent_ts
    ON telemetry_metrics (agent, ts);

CREATE TABLE IF NOT EXISTS agent_fleet_state (
    repo TEXT NOT NULL,
    agent TEXT NOT NULL,
    run_id TEXT NOT NULL,
    runner_version TEXT NOT NULL,
    host_profile_json TEXT NOT NULL,
    reported_state TEXT NOT NULL,
    stage TEXT,
    stage_started_at TEXT,
    issue_number INTEGER,
    issue_trace_id TEXT,
    pr_number INTEGER,
    model TEXT,
    active_issue_count INTEGER NOT NULL,
    polling_interval_seconds INTEGER NOT NULL,
    heartbeat_interval_seconds INTEGER NOT NULL,
    last_error TEXT,
    last_seen_at TEXT NOT NULL,
    stopped_at TEXT,
    PRIMARY KEY (repo, agent)
);

CREATE INDEX IF NOT EXISTS idx_agent_fleet_state_agent_last_seen
    ON agent_fleet_state (agent, last_seen_at);

CREATE TABLE IF NOT EXISTS github_timeline_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    repo TEXT NOT NULL,
    entity_type TEXT NOT NULL,
    entity_number INTEGER NOT NULL,
    github_event_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    actor TEXT,
    label_name TEXT,
    pr_number INTEGER,
    merge_commit_sha TEXT,
    state_reason TEXT,
    occurred_at TEXT NOT NULL,
    UNIQUE (repo, entity_type, entity_number, github_event_id)
);

CREATE INDEX IF NOT EXISTS idx_github_timeline_events_repo_entity_ts
    ON github_timeline_events (repo, entity_type, entity_number, occurred_at);

CREATE TABLE IF NOT EXISTS issue_lifecycles (
    repo TEXT NOT NULL,
    issue_number INTEGER NOT NULL,
    issue_trace_id TEXT NOT NULL,
    status TEXT NOT NULL,
    owner_agent TEXT,
    pr_number INTEGER,
    issue_created_at TEXT,
    triage_completed_at TEXT,
    first_claimed_at TEXT,
    pr_opened_at TEXT,
    handoff_at TEXT,
    merged_at TEXT,
    closed_at TEXT,
    merged_by TEXT,
    lead_time_ms INTEGER,
    cycle_time_ms INTEGER,
    pre_claim_triage_wait_ms INTEGER NOT NULL,
    pre_claim_backlog_wait_ms INTEGER NOT NULL,
    active_agent_execution_ms INTEGER NOT NULL,
    remote_ci_wait_ms INTEGER NOT NULL,
    peer_review_queue_wait_ms INTEGER NOT NULL,
    human_wait_ms INTEGER NOT NULL,
    unattributed_gap_ms INTEGER NOT NULL,
    rework_ms INTEGER NOT NULL,
    rework_rounds INTEGER NOT NULL,
    review_rounds INTEGER NOT NULL,
    escalation_count INTEGER NOT NULL,
    total_ai_credits REAL NOT NULL,
    total_input_tokens INTEGER NOT NULL,
    total_output_tokens INTEGER NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (repo, issue_number)
);

CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_trace
    ON issue_lifecycles (repo, issue_trace_id);
CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_status_updated
    ON issue_lifecycles (status, updated_at);
CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_updated
    ON issue_lifecycles (updated_at, repo, issue_number);

CREATE TABLE IF NOT EXISTS issue_participants (
    repo TEXT NOT NULL,
    issue_number INTEGER NOT NULL,
    issue_trace_id TEXT NOT NULL,
    agent TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('author', 'reviewer')),
    first_seen_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    PRIMARY KEY (repo, issue_number, agent, role)
);

CREATE INDEX IF NOT EXISTS idx_issue_participants_agent_last_seen
    ON issue_participants (agent, last_seen_at);
CREATE INDEX IF NOT EXISTS idx_issue_participants_repo_issue
    ON issue_participants (repo, issue_number);

CREATE TABLE IF NOT EXISTS execution_baselines (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id TEXT UNIQUE,
    repo TEXT NOT NULL,
    agent TEXT NOT NULL DEFAULT '',
    source TEXT NOT NULL,
    category TEXT,
    command_fingerprint TEXT,
    check_name TEXT,
    cache_state TEXT,
    host_profile_hash TEXT,
    runner_label TEXT,
    branch_context TEXT,
    base_sha TEXT,
    head_sha TEXT,
    merge_commit_sha TEXT,
    duration_ms INTEGER NOT NULL,
    exit_code INTEGER,
    conclusion TEXT,
    ts TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_execution_baselines_repo_source_ts
    ON execution_baselines (repo, source, ts);
CREATE INDEX IF NOT EXISTS idx_execution_baselines_agent_ts
    ON execution_baselines (agent, ts);
CREATE INDEX IF NOT EXISTS idx_execution_baselines_cmd
    ON execution_baselines (command_fingerprint, cache_state, host_profile_hash, branch_context, ts);
CREATE INDEX IF NOT EXISTS idx_execution_baselines_ci
    ON execution_baselines (check_name, runner_label, branch_context, ts);
