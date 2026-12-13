-- Fabrica Telemetry PostgreSQL 16+ schema migration 0002: workflow identifier support (Issue #127)
-- Forward-only additive migration; existing rows backfill to 'feature_delivery'.

ALTER TABLE telemetry_events
    ADD COLUMN IF NOT EXISTS workflow TEXT NOT NULL DEFAULT 'feature_delivery';

ALTER TABLE agent_fleet_state
    ADD COLUMN IF NOT EXISTS workflow TEXT NOT NULL DEFAULT 'feature_delivery';

CREATE INDEX IF NOT EXISTS idx_telemetry_events_repo_workflow_ts
    ON telemetry_events (repo, workflow, ts);
