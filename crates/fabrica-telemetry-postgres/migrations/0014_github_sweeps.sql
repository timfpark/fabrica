CREATE TABLE github_sweeps (
    repo TEXT COLLATE "C" PRIMARY KEY,
    since_at TIMESTAMPTZ NOT NULL,
    last_synced_at TIMESTAMPTZ
);
