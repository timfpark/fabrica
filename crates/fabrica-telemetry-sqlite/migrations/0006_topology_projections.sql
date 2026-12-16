-- ADR 0017: materialized workflow topology and longitudinal issue summaries.
ALTER TABLE issue_lifecycles ADD COLUMN workflow TEXT NOT NULL DEFAULT 'feature_delivery';
ALTER TABLE issue_lifecycles ADD COLUMN has_runner_telemetry INTEGER NOT NULL DEFAULT 0;
ALTER TABLE issue_lifecycles ADD COLUMN pre_claim_human_wait_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE issue_lifecycles ADD COLUMN first_pass_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE issue_lifecycles ADD COLUMN backward_loop_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE issue_lifecycles ADD COLUMN intra_phase_loop_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE issue_lifecycles ADD COLUMN backward_loop_cycles INTEGER NOT NULL DEFAULT 0;
ALTER TABLE issue_lifecycles ADD COLUMN intra_phase_loop_cycles INTEGER NOT NULL DEFAULT 0;
ALTER TABLE issue_lifecycles ADD COLUMN loop_summary_json TEXT NOT NULL DEFAULT '[]';

CREATE INDEX idx_issue_lifecycles_workflow_recency
    ON issue_lifecycles (workflow, COALESCE(merged_at, closed_at, updated_at) DESC, repo, issue_number DESC);
CREATE INDEX idx_issue_lifecycles_repo_workflow_status_recency
    ON issue_lifecycles (repo, workflow, status, COALESCE(merged_at, closed_at, updated_at) DESC);
CREATE INDEX idx_issue_lifecycles_workflow_impact
    ON issue_lifecycles (workflow, backward_loop_ms DESC, repo, issue_number DESC);
CREATE INDEX idx_issue_lifecycles_workflow_cycle
    ON issue_lifecycles (workflow, cycle_time_ms DESC, repo, issue_number DESC);
CREATE INDEX idx_issue_lifecycles_workflow_lead
    ON issue_lifecycles (workflow, lead_time_ms DESC, repo, issue_number DESC);
CREATE INDEX idx_issue_lifecycles_workflow_rework
    ON issue_lifecycles (workflow, backward_loop_cycles DESC, repo, issue_number DESC);

ALTER TABLE telemetry_events ADD COLUMN workflow_run_id TEXT;
UPDATE telemetry_events SET workflow_run_id = json_extract(fields_json, '$.workflow_run_id')
WHERE json_type(fields_json, '$.workflow_run_id') = 'text'
  AND trim(json_extract(fields_json, '$.workflow_run_id'), char(9,10,11,12,13,32)) <> '';
CREATE INDEX idx_telemetry_events_workflow_run ON telemetry_events (repo, workflow, workflow_run_id, ts);

-- NULL tracking means pending backfill. A projected unit can legitimately have zero rows.
CREATE TABLE workflow_units (
    repo TEXT NOT NULL, workflow TEXT NOT NULL, unit_key TEXT NOT NULL, issue_number INTEGER,
    latest_activity TEXT, completed INTEGER NOT NULL DEFAULT 0,
    has_runner_telemetry INTEGER, has_rows INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (repo, workflow, unit_key)
);
INSERT INTO workflow_units (repo, workflow, unit_key, issue_number, latest_activity, completed)
SELECT repo, workflow, COALESCE(workflow_run_id, issue_trace_id),
       MAX(CASE WHEN workflow_run_id IS NULL THEN issue_number END), MAX(ts),
       MAX(workflow_run_id IS NOT NULL AND workflow = 'security_review'
           AND event IN ('security_review.completed', 'security_review.failed'))
FROM telemetry_events
WHERE workflow_run_id IS NOT NULL OR (issue_number IS NOT NULL AND issue_trace_id IS NOT NULL)
GROUP BY repo, workflow, COALESCE(workflow_run_id, issue_trace_id);
INSERT INTO workflow_units (repo, workflow, unit_key, issue_number, latest_activity, completed)
SELECT repo, workflow, issue_trace_id, issue_number, COALESCE(merged_at, closed_at, updated_at),
       status IN ('merged', 'closed') FROM issue_lifecycles WHERE TRUE
ON CONFLICT (repo, workflow, unit_key) DO UPDATE SET issue_number = excluded.issue_number,
    latest_activity = excluded.latest_activity, completed = excluded.completed;
CREATE INDEX idx_workflow_units_pending ON workflow_units (workflow, repo, unit_key) WHERE has_runner_telemetry IS NULL;
CREATE INDEX idx_workflow_units_issue ON workflow_units (repo, issue_number);
CREATE INDEX idx_workflow_units_empty ON workflow_units (workflow, repo, latest_activity) WHERE NOT has_rows;

CREATE TABLE workflow_stage_executions (
    repo TEXT NOT NULL, workflow TEXT NOT NULL, unit_key TEXT NOT NULL, issue_number INTEGER,
    visit_index INTEGER NOT NULL, node_id TEXT NOT NULL, stage TEXT, agent TEXT, model TEXT,
    pass_kind TEXT NOT NULL, loop_id TEXT, loop_cycle INTEGER,
    started_at TEXT NOT NULL, ended_at TEXT NOT NULL, wall_clock_ms INTEGER NOT NULL,
    active_duration_ms INTEGER NOT NULL, ai_credits REAL NOT NULL, row_order INTEGER NOT NULL,
    PRIMARY KEY (repo, workflow, unit_key, visit_index),
    FOREIGN KEY (repo, workflow, unit_key) REFERENCES workflow_units ON DELETE CASCADE
);
CREATE INDEX idx_visits_repo ON workflow_stage_executions (workflow, repo, started_at);
CREATE INDEX idx_visits_agent ON workflow_stage_executions (workflow, agent, started_at);
CREATE INDEX idx_visits_model ON workflow_stage_executions (workflow, model, started_at);
CREATE INDEX idx_visits_unit ON workflow_stage_executions (repo, unit_key);

CREATE TABLE workflow_transitions (
    repo TEXT NOT NULL, workflow TEXT NOT NULL, unit_key TEXT NOT NULL, issue_number INTEGER,
    transition_index INTEGER NOT NULL, from_node TEXT NOT NULL, to_node TEXT NOT NULL,
    edge_kind TEXT NOT NULL, loop_id TEXT, loop_cycle INTEGER, agent TEXT, model TEXT,
    occurred_at TEXT NOT NULL, row_order INTEGER NOT NULL,
    PRIMARY KEY (repo, workflow, unit_key, transition_index),
    FOREIGN KEY (repo, workflow, unit_key) REFERENCES workflow_units ON DELETE CASCADE
);
CREATE INDEX idx_transitions_repo ON workflow_transitions (workflow, repo, occurred_at);
CREATE INDEX idx_transitions_loop ON workflow_transitions (workflow, loop_id, occurred_at);
CREATE INDEX idx_transitions_unit ON workflow_transitions (repo, unit_key);

CREATE TABLE workflow_loop_cycles (
    repo TEXT NOT NULL, workflow TEXT NOT NULL, unit_key TEXT NOT NULL, issue_number INTEGER,
    loop_id TEXT NOT NULL, loop_kind TEXT NOT NULL, cycle_number INTEGER NOT NULL,
    trigger_node TEXT NOT NULL, return_node TEXT NOT NULL, agent TEXT, model TEXT,
    started_at TEXT NOT NULL, ended_at TEXT NOT NULL, wall_clock_ms INTEGER NOT NULL,
    active_duration_ms INTEGER NOT NULL, row_order INTEGER NOT NULL,
    PRIMARY KEY (repo, workflow, unit_key, loop_id, cycle_number),
    FOREIGN KEY (repo, workflow, unit_key) REFERENCES workflow_units ON DELETE CASCADE
);
CREATE INDEX idx_cycles_repo ON workflow_loop_cycles (workflow, repo, started_at);
CREATE INDEX idx_cycles_loop ON workflow_loop_cycles (workflow, loop_id, started_at);
CREATE INDEX idx_cycles_agent ON workflow_loop_cycles (workflow, agent, started_at);
CREATE INDEX idx_cycles_model ON workflow_loop_cycles (workflow, model, started_at);
CREATE INDEX idx_cycles_unit ON workflow_loop_cycles (repo, unit_key);

CREATE VIEW workflow_activity AS
    SELECT repo, workflow, unit_key, agent, model, started_at, ended_at FROM workflow_stage_executions
    UNION ALL SELECT repo, workflow, unit_key, agent, model, occurred_at, occurred_at FROM workflow_transitions
    UNION ALL SELECT repo, workflow, unit_key, agent, model, started_at, ended_at FROM workflow_loop_cycles
    UNION ALL SELECT repo, workflow, unit_key, NULL, NULL, latest_activity, latest_activity
              FROM workflow_units WHERE NOT has_rows AND latest_activity IS NOT NULL;
