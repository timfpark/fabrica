CREATE INDEX idx_delivery_merges ON issue_lifecycles (merged_at, repo, owner_agent)
    WHERE workflow = 'feature_delivery' AND status = 'merged';
CREATE INDEX idx_delivery_pr ON issue_lifecycles (repo, pr_number, issue_number)
    WHERE workflow = 'feature_delivery' AND status = 'merged';
CREATE INDEX idx_delivery_trace_calls ON telemetry_events (repo, issue_trace_id, ts)
    WHERE workflow = 'feature_delivery' AND event IN ('copilot.invoked', 'copilot.completed')
      AND pr_number IS NULL;
CREATE INDEX idx_delivery_pr_calls ON telemetry_events (repo, pr_number, ts)
    WHERE workflow = 'feature_delivery' AND event IN ('copilot.invoked', 'copilot.completed')
      AND pr_number IS NOT NULL;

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
