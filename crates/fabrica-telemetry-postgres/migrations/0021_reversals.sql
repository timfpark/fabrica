ALTER TABLE merge_ci ADD COLUMN reversal_checked_at TIMESTAMPTZ;
ALTER TABLE merge_ci ADD COLUMN reversal_next_check TIMESTAMPTZ DEFAULT 'epoch';
ALTER TABLE merge_ci ADD COLUMN reversal_evidence JSONB;
CREATE INDEX reversal_due ON merge_ci (reversal_next_check, pr_number DESC, repo)
    WHERE ci_at IS NOT NULL AND reversal_next_check IS NOT NULL;
