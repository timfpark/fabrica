-- Fabrica Telemetry PostgreSQL 16+ schema migration 0003: CONWIP cap heartbeat reporting (ADR 0018 §3.1)
-- Forward-only additive migration; existing rows remain NULL until runners report max_active_backlog_items.

ALTER TABLE agent_fleet_state
    ADD COLUMN IF NOT EXISTS max_active_backlog_items INTEGER;
