CREATE TABLE github_timeline_repairs (
    repo TEXT NOT NULL,
    entity_type TEXT NOT NULL CHECK (entity_type IN ('issue', 'pr')),
    entity_number INTEGER NOT NULL,
    PRIMARY KEY (repo, entity_type, entity_number)
);

INSERT INTO github_timeline_repairs
SELECT DISTINCT repo, entity_type, entity_number FROM github_timeline_events WHERE provisional = 1;
