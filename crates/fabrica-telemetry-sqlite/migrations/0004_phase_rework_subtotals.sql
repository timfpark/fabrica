-- Fabrica Telemetry SQLite schema migration 0004: Option A additive Rework phase-wait sub-totals (ADR 0018 §3.3)
-- Forward-only additive migration; existing rows default to 0 until re-reconciled (KpisQueryService falls back on read).

ALTER TABLE issue_lifecycles ADD COLUMN rework_active_agent_execution_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE issue_lifecycles ADD COLUMN rework_remote_ci_wait_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE issue_lifecycles ADD COLUMN rework_peer_review_queue_wait_ms INTEGER NOT NULL DEFAULT 0;
