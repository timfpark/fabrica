ALTER TABLE issue_lifecycles ADD COLUMN rework_unavailable INTEGER NOT NULL DEFAULT 0;
CREATE INDEX idx_issue_lifecycles_pending_rework
    ON issue_lifecycles (workflow, repo, issue_trace_id)
    WHERE NOT rework_unavailable AND rework_ms > 0 AND rework_active_agent_execution_ms = 0
      AND rework_remote_ci_wait_ms = 0 AND rework_peer_review_queue_wait_ms = 0;
