CREATE TABLE github_sweeps (
    repo TEXT PRIMARY KEY NOT NULL,
    since_at TEXT NOT NULL,
    last_synced_at TEXT
);
