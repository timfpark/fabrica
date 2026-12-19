CREATE INDEX idx_telemetry_events_repo_pr_ts
    ON telemetry_events (repo, pr_number, ts)
    WHERE pr_number IS NOT NULL;

CREATE INDEX idx_telemetry_events_repo_issue_ts
    ON telemetry_events (repo, issue_number, ts)
    WHERE issue_number IS NOT NULL;
