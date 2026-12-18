CREATE TABLE github_timeline_repairs (
    repo TEXT COLLATE "C" NOT NULL,
    entity_type TEXT COLLATE "C" NOT NULL CHECK (entity_type IN ('issue', 'pr')),
    entity_number BIGINT NOT NULL,
    PRIMARY KEY (repo, entity_type, entity_number)
);

INSERT INTO github_timeline_repairs
SELECT DISTINCT repo, entity_type, entity_number FROM github_timeline_events WHERE provisional;
