CREATE TABLE merge_ci (
    repo TEXT NOT NULL,
    pr_number BIGINT NOT NULL,
    checked_at TIMESTAMPTZ,
    next_check TIMESTAMPTZ DEFAULT 'epoch',
    evidence JSONB,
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
