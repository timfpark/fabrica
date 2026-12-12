-- Fabrica Phase 1 Telemetry Schema for PostgreSQL 16+ (ADR 0007 & ADR 0008)

CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS telemetry_events (
    event_id TEXT PRIMARY KEY,
    seq BIGINT GENERATED ALWAYS AS IDENTITY NOT NULL UNIQUE,
    ingest_xid xid8 NOT NULL DEFAULT pg_current_xact_id(),
    telemetry_schema_version INTEGER NOT NULL,
    ts TIMESTAMPTZ NOT NULL,
    level TEXT NOT NULL,
    event TEXT NOT NULL,
    agent TEXT NOT NULL,
    repo TEXT NOT NULL,
    run_id TEXT NOT NULL,
    stage TEXT,
    issue_number BIGINT,
    issue_trace_id TEXT,
    pr_number BIGINT,
    base_sha TEXT,
    head_sha TEXT,
    merge_commit_sha TEXT,
    copilot_session_id TEXT,
    fields_json JSONB NOT NULL DEFAULT '{}'::jsonb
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

CREATE INDEX IF NOT EXISTS idx_telemetry_events_repo_merge_sha
    ON telemetry_events (repo, merge_commit_sha);

CREATE TABLE IF NOT EXISTS telemetry_metrics (
    metric_id TEXT PRIMARY KEY,
    telemetry_schema_version INTEGER NOT NULL,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('counter', 'histogram')),
    value DOUBLE PRECISION NOT NULL,
    ts TIMESTAMPTZ NOT NULL,
    repo TEXT NOT NULL DEFAULT '',
    agent TEXT NOT NULL DEFAULT '',
    labels_json JSONB NOT NULL DEFAULT '{}'::jsonb
);

CREATE INDEX IF NOT EXISTS idx_telemetry_metrics_repo_name_ts
    ON telemetry_metrics (repo, name, ts);

CREATE INDEX IF NOT EXISTS idx_telemetry_metrics_agent_name_ts
    ON telemetry_metrics (agent, name, ts);

CREATE TABLE IF NOT EXISTS agent_fleet_state (
    repo TEXT NOT NULL,
    agent TEXT NOT NULL,
    run_id TEXT NOT NULL,
    runner_version TEXT NOT NULL,
    host_profile_json JSONB NOT NULL,
    reported_state TEXT NOT NULL CHECK (reported_state IN ('idle', 'active', 'draining')),
    stage TEXT,
    stage_started_at TIMESTAMPTZ,
    issue_number BIGINT,
    issue_trace_id TEXT,
    pr_number BIGINT,
    model TEXT,
    active_issue_count INTEGER NOT NULL DEFAULT 0,
    polling_interval_seconds BIGINT NOT NULL DEFAULT 0,
    heartbeat_interval_seconds BIGINT NOT NULL DEFAULT 0,
    last_error TEXT,
    last_seen_at TIMESTAMPTZ NOT NULL,
    stopped_at TIMESTAMPTZ,
    PRIMARY KEY (repo, agent)
);

CREATE INDEX IF NOT EXISTS idx_agent_fleet_state_agent_last_seen
    ON agent_fleet_state (agent, last_seen_at DESC);

CREATE TABLE IF NOT EXISTS github_timeline_events (
    repo TEXT NOT NULL,
    entity_type TEXT NOT NULL,
    entity_number BIGINT NOT NULL,
    github_event_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    actor TEXT,
    label_name TEXT,
    pr_number BIGINT,
    merge_commit_sha TEXT,
    state_reason TEXT,
    occurred_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (repo, entity_type, entity_number, github_event_id)
);

CREATE INDEX IF NOT EXISTS idx_github_timeline_repo_entity_ts
    ON github_timeline_events (repo, entity_type, entity_number, occurred_at);

CREATE TABLE IF NOT EXISTS issue_lifecycles (
    repo TEXT NOT NULL,
    issue_number BIGINT NOT NULL,
    issue_trace_id TEXT NOT NULL,
    status TEXT NOT NULL CHECK (
        status IN (
            'open',
            'in_progress',
            'awaiting_review',
            'awaiting_human_merge',
            'merged',
            'closed',
            'escalated'
        )
    ),
    owner_agent TEXT,
    pr_number BIGINT,
    issue_created_at TIMESTAMPTZ,
    triage_completed_at TIMESTAMPTZ,
    first_claimed_at TIMESTAMPTZ,
    pr_opened_at TIMESTAMPTZ,
    handoff_at TIMESTAMPTZ,
    merged_at TIMESTAMPTZ,
    closed_at TIMESTAMPTZ,
    merged_by TEXT,
    lead_time_ms BIGINT,
    cycle_time_ms BIGINT,
    pre_claim_triage_wait_ms BIGINT NOT NULL DEFAULT 0,
    pre_claim_backlog_wait_ms BIGINT NOT NULL DEFAULT 0,
    active_agent_execution_ms BIGINT NOT NULL DEFAULT 0,
    remote_ci_wait_ms BIGINT NOT NULL DEFAULT 0,
    peer_review_queue_wait_ms BIGINT NOT NULL DEFAULT 0,
    human_wait_ms BIGINT NOT NULL DEFAULT 0,
    unattributed_gap_ms BIGINT NOT NULL DEFAULT 0,
    rework_ms BIGINT NOT NULL DEFAULT 0,
    rework_rounds INTEGER NOT NULL DEFAULT 0,
    review_rounds INTEGER NOT NULL DEFAULT 0,
    escalation_count INTEGER NOT NULL DEFAULT 0,
    total_ai_credits DOUBLE PRECISION NOT NULL DEFAULT 0,
    total_input_tokens BIGINT NOT NULL DEFAULT 0,
    total_output_tokens BIGINT NOT NULL DEFAULT 0,
    updated_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (repo, issue_number)
);

CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_trace
    ON issue_lifecycles (issue_trace_id);

CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_repo_status_updated
    ON issue_lifecycles (repo, status, updated_at DESC);

CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_updated
    ON issue_lifecycles (updated_at DESC, repo, issue_number DESC);

CREATE TABLE IF NOT EXISTS issue_participants (
    repo TEXT NOT NULL,
    issue_number BIGINT NOT NULL,
    issue_trace_id TEXT NOT NULL,
    agent TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('author', 'reviewer')),
    first_seen_at TIMESTAMPTZ NOT NULL,
    last_seen_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (repo, issue_number, agent, role)
);

CREATE INDEX IF NOT EXISTS idx_issue_participants_agent_last_seen
    ON issue_participants (agent, last_seen_at DESC);

CREATE INDEX IF NOT EXISTS idx_issue_participants_repo_issue
    ON issue_participants (repo, issue_number);

CREATE TABLE IF NOT EXISTS execution_baselines (
    event_id TEXT PRIMARY KEY,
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
    duration_ms BIGINT NOT NULL,
    exit_code INTEGER,
    conclusion TEXT,
    ts TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_execution_baselines_repo_source_ts
    ON execution_baselines (repo, source, ts DESC);

CREATE INDEX IF NOT EXISTS idx_execution_baselines_agent_source_ts
    ON execution_baselines (agent, source, ts DESC);

CREATE INDEX IF NOT EXISTS idx_execution_baselines_source_ts
    ON execution_baselines (source, ts DESC);
