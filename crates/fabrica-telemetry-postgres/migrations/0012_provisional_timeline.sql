ALTER TABLE github_timeline_events ADD COLUMN provisional BOOLEAN NOT NULL DEFAULT FALSE;
CREATE INDEX pending_timeline_repairs
    ON github_timeline_events (repo, entity_type, entity_number, occurred_at)
    WHERE provisional;
