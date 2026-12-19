ALTER TABLE github_timeline_events ADD COLUMN provisional INTEGER NOT NULL DEFAULT 0;
CREATE INDEX pending_timeline_repairs
    ON github_timeline_events (repo, entity_type, entity_number, occurred_at)
    WHERE provisional = 1;
