ALTER TABLE merge_ci ADD COLUMN regression_checked_at TIMESTAMPTZ;
ALTER TABLE merge_ci ADD COLUMN regression_next_check TIMESTAMPTZ NOT NULL DEFAULT 'epoch';
ALTER TABLE merge_ci ADD COLUMN regression_evidence JSONB;
CREATE INDEX regression_due ON merge_ci (regression_next_check, pr_number DESC, repo)
    WHERE ci_at IS NOT NULL;
