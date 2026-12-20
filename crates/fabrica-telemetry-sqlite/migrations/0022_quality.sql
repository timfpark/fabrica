CREATE INDEX quality_sha ON merge_ci (repo, json_extract(evidence, '$.delivery.sha'), pr_number);

-- An implementation can predate PR creation. Compare the earliest linked trace
-- invocation with the earliest PR invocation, without replaying the trace.
CREATE VIEW quality_deliveries AS
SELECT d.repo, d.pr_number, d.issue_number, d.author, d.merged_at, d.sha, d.untracked,
    (SELECT CASE WHEN json_type(e.fields_json, '$.model') = 'text'
                 THEN NULLIF(trim(json_extract(e.fields_json, '$.model')), '') END
     FROM telemetry_events e WHERE e.seq IN (
        (SELECT t.seq FROM telemetry_events t INDEXED BY idx_delivery_trace_calls
            WHERE t.repo = d.repo AND t.issue_trace_id = l.issue_trace_id
            AND t.pr_number IS NULL AND t.workflow = 'feature_delivery'
            AND t.event IN ('copilot.invoked','copilot.completed') AND t.event = 'copilot.invoked'
            AND t.stage = 'implementation' AND t.ts <= d.merged_at ORDER BY t.ts, t.seq LIMIT 1),
        (SELECT t.seq FROM telemetry_events t INDEXED BY idx_delivery_pr_calls
            WHERE t.repo = d.repo AND t.pr_number = d.pr_number
            AND t.pr_number IS NOT NULL AND t.workflow = 'feature_delivery'
            AND t.event IN ('copilot.invoked','copilot.completed') AND t.event = 'copilot.invoked'
            AND t.stage = 'implementation' AND t.ts <= d.merged_at ORDER BY t.ts, t.seq LIMIT 1)
     ) ORDER BY e.ts, e.seq LIMIT 1) AS model,
    EXISTS (SELECT 1 FROM merge_ci s WHERE s.repo = d.repo
        AND json_extract(s.evidence, '$.delivery.sha') = d.sha AND s.pr_number <> d.pr_number) AS shared_sha,
    m.evidence, m.regression_evidence, m.reversal_evidence, parent.evidence AS parent
FROM delivery_completions d JOIN merge_ci m USING (repo, pr_number)
LEFT JOIN issue_lifecycles l ON l.repo = d.repo AND l.issue_number = d.issue_number
LEFT JOIN merge_ci parent ON parent.repo = d.repo AND parent.pr_number = (
    SELECT CASE WHEN count(*) = 1 THEN min(p.pr_number) END FROM merge_ci p
    WHERE p.repo = d.repo AND json_extract(p.evidence, '$.delivery.sha') =
        json_extract(m.evidence, '$.delivery.first_parent'));
