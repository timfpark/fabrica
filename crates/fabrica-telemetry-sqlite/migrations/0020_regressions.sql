ALTER TABLE merge_ci ADD COLUMN regression_checked_at TEXT;
ALTER TABLE merge_ci ADD COLUMN regression_next_check TEXT NOT NULL DEFAULT '1970-01-01T00:00:00.000000000Z';
ALTER TABLE merge_ci ADD COLUMN regression_evidence TEXT;
CREATE INDEX regression_due ON merge_ci (regression_next_check, pr_number DESC, repo)
    WHERE ci_at IS NOT NULL;
