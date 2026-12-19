ALTER TABLE issue_lifecycles ADD COLUMN rework_unavailable BOOLEAN NOT NULL DEFAULT FALSE;
CREATE INDEX idx_issue_lifecycles_pending_rework
    ON issue_lifecycles (workflow COLLATE "C", repo COLLATE "C", issue_trace_id COLLATE "C")
    WHERE NOT rework_unavailable AND rework_ms > 0 AND rework_active_agent_execution_ms = 0
      AND rework_remote_ci_wait_ms = 0 AND rework_peer_review_queue_wait_ms = 0;

-- PostgreSQL expanded l.* at view creation in 0018. Refresh it for the lifecycle decoder.
DROP VIEW delivery_cost_candidates;
CREATE VIEW delivery_cost_candidates AS
SELECT l.*,
    EXISTS (SELECT 1 FROM issue_lifecycles p
        WHERE p.workflow = 'feature_delivery' AND p.status = 'merged'
          AND p.repo = l.repo AND p.pr_number = l.pr_number AND p.issue_number <> l.issue_number)
    OR EXISTS (SELECT 1 FROM issue_lifecycles t
        WHERE t.workflow = 'feature_delivery' AND t.status = 'merged'
          AND t.repo = l.repo AND t.issue_trace_id = l.issue_trace_id AND t.issue_number <> l.issue_number)
    AS ambiguous,
    EXISTS (SELECT 1 FROM workflow_units u
        WHERE u.repo = l.repo AND u.workflow = l.workflow AND u.unit_key = l.issue_trace_id
          AND u.has_runner_telemetry IS NULL) AS backfilling
FROM issue_lifecycles l WHERE l.workflow = 'feature_delivery' AND l.status = 'merged';
