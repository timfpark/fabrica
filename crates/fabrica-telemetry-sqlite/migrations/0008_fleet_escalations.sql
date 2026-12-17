-- Positive issue or negative PR-only number: dual posts are one work item.
CREATE TABLE fleet_escalations (
    repo TEXT NOT NULL, work_key INTEGER NOT NULL,
    issue_number INTEGER, pr_number INTEGER,
    agent TEXT NOT NULL, occurred_at TEXT NOT NULL, event_id TEXT NOT NULL,
    outstanding INTEGER NOT NULL DEFAULT 0, summary TEXT,
    PRIMARY KEY (repo, work_key)
);
CREATE INDEX fleet_escalations_pr ON fleet_escalations (repo, pr_number);
CREATE INDEX fleet_escalations_rank ON fleet_escalations
    (repo, agent, outstanding DESC, occurred_at DESC, event_id DESC);
CREATE INDEX escalation_issue_evidence ON telemetry_events (repo, issue_number, event)
    WHERE event IN ('pr.merged','pr.merged_reconciled','issue.completed','issue.completed_reconciled');
CREATE INDEX escalation_pr_evidence ON telemetry_events (repo, pr_number, event)
    WHERE event IN ('pr.merged','pr.merged_reconciled');
CREATE INDEX escalation_merge_evidence ON github_timeline_events (repo, pr_number)
    WHERE event_type = 'merged';

-- The migration transaction derives summaries with the same Rust projector as live writes.
INSERT INTO fleet_escalations (repo, work_key, issue_number, pr_number, agent, occurred_at, event_id)
SELECT repo, work_key, issue_number, pr_number, agent, ts, event_id FROM (
    SELECT *, ROW_NUMBER() OVER (PARTITION BY repo, work_key ORDER BY ts DESC, event_id DESC) AS rank
    FROM (
        SELECT repo, CASE WHEN issue_number > 0 THEN issue_number ELSE -pr_number END AS work_key,
               issue_number, pr_number, agent, ts, event_id FROM telemetry_events
        WHERE event = 'escalation.triggered' AND (issue_number > 0 OR pr_number > 0)
    )
) WHERE rank = 1;
