ALTER TABLE issue_lifecycles ADD COLUMN rework_unavailable BOOLEAN NOT NULL DEFAULT FALSE;
CREATE INDEX idx_issue_lifecycles_pending_rework
    ON issue_lifecycles (workflow COLLATE "C", repo COLLATE "C", issue_trace_id COLLATE "C")
    WHERE NOT rework_unavailable AND rework_ms > 0 AND rework_active_agent_execution_ms = 0
      AND rework_remote_ci_wait_ms = 0 AND rework_peer_review_queue_wait_ms = 0;
