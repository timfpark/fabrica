CREATE TABLE merge_ci (
    repo TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    checked_at TEXT,
    next_check TEXT DEFAULT '1970-01-01T00:00:00.000000000Z',
    evidence TEXT,
    PRIMARY KEY (repo, pr_number)
);
CREATE INDEX merge_ci_due ON merge_ci (next_check, pr_number DESC, repo);

INSERT INTO merge_ci (repo, pr_number)
SELECT repo, pr_number FROM telemetry_events
WHERE workflow = 'feature_delivery' AND event IN ('pr.merged', 'pr.merged_reconciled')
  AND pr_number > 0 AND trim(repo) <> ''
UNION
SELECT repo, pr_number FROM issue_lifecycles
WHERE workflow = 'feature_delivery' AND status = 'merged'
  AND pr_number > 0 AND trim(repo) <> '';
