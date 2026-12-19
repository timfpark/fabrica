-- Only PR snapshots carry GitHub merged_at. Collapse copies on linked issue timelines.
CREATE TABLE delivery_snapshots (
    repo TEXT NOT NULL, pr_number INTEGER NOT NULL, merged_at TEXT NOT NULL,
    actor TEXT, sha TEXT, PRIMARY KEY (repo, pr_number)
);
INSERT OR REPLACE INTO delivery_snapshots
SELECT repo, pr_number, occurred_at, actor, merge_commit_sha FROM github_timeline_events
WHERE event_type = 'merged' AND github_event_id = 'snapshot:pr:' || pr_number || ':merged'
ORDER BY repo, pr_number, entity_type, entity_number;
CREATE INDEX delivery_snapshot_time ON delivery_snapshots (merged_at, repo);

ALTER TABLE merge_ci ADD COLUMN ci_at TEXT;
UPDATE merge_ci SET ci_at = strftime('%Y-%m-%dT%H:%M:%f000000Z', json_extract(evidence, '$.delivery.merged_at'))
WHERE evidence IS NOT NULL;
CREATE INDEX delivery_ci_time ON merge_ci (ci_at, repo);
CREATE INDEX delivery_owner ON issue_lifecycles (repo, pr_number, owner_agent)
    WHERE workflow = 'feature_delivery';
CREATE INDEX delivery_runner ON telemetry_events (repo, pr_number, merge_commit_sha, agent)
    WHERE workflow = 'feature_delivery' AND event = 'pr.merged';

CREATE VIEW delivery_times AS
SELECT m.repo, m.pr_number, m.ci_at AS merged_at, json_extract(m.evidence, '$.delivery.merged_by') AS actor,
       json_extract(m.evidence, '$.delivery.sha') AS sha
FROM merge_ci m WHERE m.ci_at IS NOT NULL OR NOT EXISTS
    (SELECT 1 FROM delivery_snapshots s WHERE s.repo = m.repo AND s.pr_number = m.pr_number)
UNION ALL
SELECT s.repo, s.pr_number, s.merged_at, s.actor, s.sha FROM delivery_snapshots s
JOIN merge_ci m ON m.repo = s.repo AND m.pr_number = s.pr_number WHERE m.ci_at IS NULL;

CREATE VIEW delivery_completions AS
SELECT d.*,
    (SELECT CASE WHEN MIN(l.issue_number) = MAX(l.issue_number) THEN MIN(l.issue_number) END
     FROM issue_lifecycles l WHERE l.repo = d.repo AND l.pr_number = d.pr_number AND l.workflow = 'feature_delivery') AS issue_number,
    (SELECT CASE WHEN COUNT(l.owner_agent) = 0 THEN
        (SELECT CASE WHEN MIN(lower(e.agent)) = MAX(lower(e.agent)) THEN MIN(lower(e.agent)) END
         FROM telemetry_events e WHERE e.repo = d.repo AND e.pr_number = d.pr_number
         AND e.workflow = 'feature_delivery' AND e.event = 'pr.opened')
     WHEN MIN(lower(l.owner_agent)) = MAX(lower(l.owner_agent)) THEN MIN(lower(l.owner_agent)) END
     FROM issue_lifecycles l WHERE l.repo = d.repo AND l.pr_number = d.pr_number AND l.workflow = 'feature_delivery') AS author,
    NOT EXISTS (SELECT 1 FROM issue_lifecycles l WHERE l.repo = d.repo AND l.pr_number = d.pr_number
        AND l.workflow = 'feature_delivery' AND l.has_runner_telemetry)
    AND NOT EXISTS (SELECT 1 FROM telemetry_events e WHERE e.repo = d.repo AND e.pr_number = d.pr_number
        AND e.workflow = 'feature_delivery' AND e.event IN ('pr.opened', 'pr.merged', 'copilot.completed', 'stage.completed', 'command.completed')) AS untracked,
    (SELECT MIN(e.agent) FROM telemetry_events e WHERE e.repo = d.repo AND e.pr_number = d.pr_number
     AND e.workflow = 'feature_delivery' AND e.event = 'pr.merged' AND e.merge_commit_sha = d.sha
     AND d.sha <> '' AND lower(e.agent) = lower(d.actor)) AS runner
FROM delivery_times d;

CREATE TABLE delivery_execution (
    seq INTEGER PRIMARY KEY, repo TEXT NOT NULL, agent TEXT NOT NULL,
    start_ms INTEGER, end_ms INTEGER NOT NULL, reviewer INTEGER NOT NULL
);
CREATE INDEX delivery_activity_time ON delivery_execution (end_ms, start_ms);
CREATE INDEX delivery_activity_repo ON delivery_execution (repo, end_ms, start_ms);
CREATE INDEX delivery_activity_agent ON delivery_execution (agent, end_ms, start_ms);
CREATE INDEX delivery_invocation ON telemetry_events (repo, agent, run_id, stage, ts)
    WHERE workflow = 'feature_delivery' AND event IN ('copilot.invoked', 'copilot.completed');

CREATE VIEW delivery_activity AS
SELECT x.*, e.issue_number, COALESCE(e.pr_number, l.pr_number) AS pr_number,
       COALESCE(m.ci_at, s.merged_at, CASE WHEN e.pr_number IS NULL OR e.pr_number = l.pr_number THEN l.merged_at END) AS terminal
FROM delivery_execution x JOIN telemetry_events e ON e.seq = x.seq
LEFT JOIN issue_lifecycles l ON l.repo = x.repo AND l.issue_number = e.issue_number AND l.workflow = 'feature_delivery'
LEFT JOIN merge_ci m ON m.repo = x.repo AND m.pr_number = COALESCE(e.pr_number, l.pr_number)
LEFT JOIN delivery_snapshots s ON s.repo = x.repo AND s.pr_number = COALESCE(e.pr_number, l.pr_number)
WHERE e.event <> 'copilot.invoked' OR COALESCE((
    SELECT n.event FROM telemetry_events n WHERE n.repo = e.repo AND n.agent = e.agent
    AND n.run_id = e.run_id AND n.stage IS e.stage AND n.copilot_session_id IS e.copilot_session_id
    AND n.issue_number IS e.issue_number AND n.pr_number IS e.pr_number
    AND n.workflow = 'feature_delivery' AND n.event IN ('copilot.invoked', 'copilot.completed')
    AND (n.ts, n.seq) > (e.ts, e.seq) ORDER BY n.ts, n.seq LIMIT 1
), '') <> 'copilot.completed';
