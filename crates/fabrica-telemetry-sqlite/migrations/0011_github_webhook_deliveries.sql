CREATE TABLE github_webhook_deliveries (
    app_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    received_at TEXT NOT NULL,
    receipt_json TEXT,
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 4294967295),
    last_attempt_at TEXT,
    completed_at TEXT,
    PRIMARY KEY (app_id, delivery_id),
    CHECK ((completed_at IS NULL) = (receipt_json IS NOT NULL))
);

-- Decimal App IDs preserve the full unsigned range. Sort equal-time IDs numerically.
CREATE INDEX github_webhook_pending ON github_webhook_deliveries
    (received_at, length(app_id), app_id, delivery_id) WHERE completed_at IS NULL;
CREATE INDEX github_webhook_retention ON github_webhook_deliveries
    (completed_at) WHERE completed_at IS NOT NULL;
