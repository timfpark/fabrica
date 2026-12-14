-- Fabrica Telemetry PostgreSQL 16+ schema migration 0005: COALESCE(merged_at, closed_at, updated_at) recency expression indexes (Issue #328 / ADR 0018 §3.2)
-- Forward-only additive migration serving GET /v1/issues keyset pagination and GET /v1/kpis/throughput range scans.

CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_recency
    ON issue_lifecycles ((COALESCE(merged_at, closed_at, updated_at)) DESC, repo ASC, issue_number DESC);

CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_status_recency
    ON issue_lifecycles (status, (COALESCE(merged_at, closed_at, updated_at)) DESC, repo ASC, issue_number DESC);

CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_repo_status_recency
    ON issue_lifecycles (repo, status, (COALESCE(merged_at, closed_at, updated_at)) DESC, issue_number DESC);

CREATE INDEX IF NOT EXISTS idx_issue_lifecycles_repo_recency
    ON issue_lifecycles (repo, (COALESCE(merged_at, closed_at, updated_at)) DESC, issue_number DESC);
