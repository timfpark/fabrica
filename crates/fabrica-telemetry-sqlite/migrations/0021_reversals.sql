ALTER TABLE merge_ci ADD COLUMN reversal_checked_at TEXT;
ALTER TABLE merge_ci ADD COLUMN reversal_next_check TEXT DEFAULT '1970-01-01T00:00:00.000000000Z';
ALTER TABLE merge_ci ADD COLUMN reversal_evidence TEXT;
CREATE INDEX reversal_due ON merge_ci (reversal_next_check, pr_number DESC, repo)
    WHERE ci_at IS NOT NULL AND reversal_next_check IS NOT NULL;
