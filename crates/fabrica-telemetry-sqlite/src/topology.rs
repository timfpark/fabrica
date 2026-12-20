use crate::convert::{
    format_ts, opt_u64_to_i64, parse_ts, str_to_stage, str_to_workflow, u64_to_i64,
};
use crate::store::upsert_lifecycle;
use fabrica_core::telemetry::LogRecord;
use fabrica_core::telemetry_api::{
    IssueLifecycleSummary, MAX_TOPOLOGY_UNITS, ObservedWorkflow, TelemetryStoreError,
    TimeRangeQuery, TopologyBackfillUnit, TopologyEventUnit, TopologyProjectionPage, TopologyQuery,
    TopologyStatus, TopologyWrite, UnitTopologyProjection, WorkflowLoopCycleItem,
    WorkflowStageExecutionRecord, WorkflowTransitionItem,
};
use rusqlite::{Connection, Transaction, params, params_from_iter, types::Value};

pub(crate) fn db_error(err: impl std::fmt::Display) -> TelemetryStoreError {
    TelemetryStoreError::Query(format!("SQLite topology: {err}"))
}

pub(crate) fn index_event(
    tx: &Transaction<'_>,
    record: &LogRecord,
    unit: TopologyEventUnit<'_>,
) -> Result<(), TelemetryStoreError> {
    tx.execute(
        "INSERT INTO workflow_units (repo, workflow, unit_key, issue_number, latest_activity, completed)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (repo, workflow, unit_key) DO UPDATE SET
            issue_number = COALESCE(excluded.issue_number, workflow_units.issue_number),
            latest_activity = MAX(COALESCE(workflow_units.latest_activity, excluded.latest_activity), excluded.latest_activity),
            completed = workflow_units.completed OR excluded.completed",
        params![record.repo, record.workflow.as_str(), unit.key, unit.issue_number, format_ts(record.ts), unit.completed],
    ).map_err(db_error)?;
    Ok(())
}

pub(crate) fn replace(
    conn: &mut Connection,
    unit: &UnitTopologyProjection,
    lifecycle: Option<&IssueLifecycleSummary>,
    mode: TopologyWrite,
) -> Result<bool, TelemetryStoreError> {
    if let Some(summary) = lifecycle {
        unit.validate_lifecycle(summary)?;
    }
    let tx = conn.transaction().map_err(db_error)?;
    let workflow = unit.workflow.as_str();
    let issue = opt_u64_to_i64(unit.issue_number, "issue_number")?;
    let sql = match &mode {
        TopologyWrite::ReworkOnly(previous) => {
            let Some(summary) = lifecycle else {
                return Err(TelemetryStoreError::Validation("missing rework lifecycle".into()));
            };
            if !previous.needs_rework_backfill()
                || crate::store::read_lifecycle(&tx, &summary.repo, summary.issue_number)?.as_ref()
                    != Some(previous.as_ref())
            {
                return Ok(false);
            }
            tx.execute(
                "UPDATE issue_lifecycles SET rework_active_agent_execution_ms = ?3,
                 rework_remote_ci_wait_ms = ?4, rework_peer_review_queue_wait_ms = ?5,
                 rework_unavailable = ?6 WHERE repo = ?1 AND issue_number = ?2",
                params![summary.repo, issue, summary.rework_active_agent_execution_ms,
                    summary.rework_remote_ci_wait_ms, summary.rework_peer_review_queue_wait_ms,
                    summary.rework_unavailable],
            ).map_err(db_error)?;
            tx.commit().map_err(db_error)?;
            return Ok(true);
        }
        TopologyWrite::Live => "INSERT INTO workflow_units (repo, workflow, unit_key, issue_number, has_runner_telemetry, has_rows)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (repo, workflow, unit_key) DO UPDATE SET issue_number = excluded.issue_number,
            has_runner_telemetry = excluded.has_runner_telemetry, has_rows = excluded.has_rows",
        TopologyWrite::Backfill(_) => "UPDATE workflow_units SET has_runner_telemetry = ?5, has_rows = ?6
         WHERE repo = ?1 AND workflow = ?2 AND unit_key = ?3 AND issue_number IS ?4
           AND has_runner_telemetry IS NULL",
    };
    let changed = tx
        .execute(
            sql,
            params![
                unit.repo,
                workflow,
                unit.unit_key,
                issue,
                unit.has_runner_telemetry,
                unit.has_rows()
            ],
        )
        .map_err(db_error)?;
    if changed == 0 {
        return Ok(false);
    }
    if let (TopologyWrite::Backfill(previous), Some(summary)) = (mode, lifecycle)
        && crate::store::read_lifecycle(&tx, &summary.repo, summary.issue_number)?.as_ref()
            != previous.as_deref()
    {
        return Ok(false);
    }
    for table in [
        "workflow_stage_executions",
        "workflow_transitions",
        "workflow_loop_cycles",
    ] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE repo = ?1 AND workflow = ?2 AND unit_key = ?3"),
            params![unit.repo, workflow, unit.unit_key],
        )
        .map_err(db_error)?;
    }
    for (order, v) in unit.stage_executions.iter().enumerate() {
        tx.prepare_cached(
            "INSERT INTO workflow_stage_executions (repo, workflow, unit_key, issue_number, visit_index,
             node_id, stage, agent, model, pass_kind, loop_id, loop_cycle, started_at, ended_at,
             wall_clock_ms, active_duration_ms, ai_credits, row_order)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"
        ).map_err(db_error)?.execute(params![unit.repo, workflow, unit.unit_key, issue, v.visit_index,
            v.node_id, v.stage.as_ref().map(fabrica_core::stage::StageId::as_str), v.agent, v.model,
            v.pass_kind.as_str(), v.loop_id, v.loop_cycle, format_ts(v.started_at), format_ts(v.ended_at),
            u64_to_i64(v.wall_clock_ms, "wall_clock_ms")?, u64_to_i64(v.active_duration_ms, "active_duration_ms")?,
            v.ai_credits, order]).map_err(db_error)?;
    }
    for (order, t) in unit.transitions.iter().enumerate() {
        tx.prepare_cached(
            "INSERT INTO workflow_transitions (repo, workflow, unit_key, issue_number, transition_index,
             from_node, to_node, edge_kind, loop_id, loop_cycle, agent, model, occurred_at, row_order)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)"
        ).map_err(db_error)?.execute(params![unit.repo, workflow, unit.unit_key, issue, t.transition_index,
            t.from_node, t.to_node, t.edge_kind.as_str(), t.loop_id, t.loop_cycle, t.agent, t.model,
            format_ts(t.occurred_at), order]).map_err(db_error)?;
    }
    for (order, c) in unit.loop_cycles.iter().enumerate() {
        tx.prepare_cached(
            "INSERT INTO workflow_loop_cycles (repo, workflow, unit_key, issue_number, loop_id,
             loop_kind, cycle_number, trigger_node, return_node, agent, model, started_at, ended_at,
             wall_clock_ms, active_duration_ms, row_order) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"
        ).map_err(db_error)?.execute(params![unit.repo, workflow, unit.unit_key, issue, c.loop_id,
            c.loop_kind.as_str(), c.cycle_number, c.trigger_node, c.return_node, c.agent, c.model,
            format_ts(c.started_at), format_ts(c.ended_at), u64_to_i64(c.wall_clock_ms, "wall_clock_ms")?,
            u64_to_i64(c.active_duration_ms, "active_duration_ms")?, order]).map_err(db_error)?;
    }
    if let Some(summary) = lifecycle {
        upsert_lifecycle(&tx, summary)?;
    }
    tx.commit().map_err(db_error)?;
    Ok(true)
}

pub(crate) fn backfill(
    conn: &Connection,
    repos: &[String],
    after: Option<&TopologyBackfillUnit>,
    limit: usize,
) -> Result<Vec<TopologyBackfillUnit>, TelemetryStoreError> {
    let mut stmt = conn
        .prepare(
            "WITH pending AS (
                SELECT repo, workflow, unit_key, issue_number, 0 AS rework_only FROM workflow_units
                WHERE has_runner_telemetry IS NULL AND (?1 = '[]' OR repo IN (SELECT value FROM json_each(?1)))
                  AND (workflow, repo, unit_key) > (?2, ?3, ?4)
                ORDER BY workflow, repo, unit_key LIMIT ?5
             ), repairs AS (
                SELECT repo, workflow, issue_trace_id AS unit_key, issue_number, 1 AS rework_only
                FROM issue_lifecycles
                WHERE NOT rework_unavailable AND rework_ms > 0 AND rework_active_agent_execution_ms = 0
                  AND rework_remote_ci_wait_ms = 0 AND rework_peer_review_queue_wait_ms = 0
                  AND (?1 = '[]' OR repo IN (SELECT value FROM json_each(?1)))
                  AND (workflow, repo, issue_trace_id) > (?2, ?3, ?4)
                ORDER BY workflow, repo, issue_trace_id LIMIT ?5
             )
             SELECT repo, workflow, unit_key, issue_number, MIN(rework_only) AS rework_only
             FROM (SELECT * FROM pending UNION ALL SELECT * FROM repairs)
             GROUP BY workflow, repo, unit_key, issue_number
             ORDER BY workflow, repo, unit_key LIMIT ?5",
        )
        .map_err(db_error)?;
    let mut rows = stmt
        .query(params![
            serde_json::to_string(repos).map_err(db_error)?,
            after.map_or("", |a| a.workflow.as_str()),
            after.map_or("", |a| &a.repo),
            after.map_or("", |a| &a.unit_key),
            i64::try_from(limit).unwrap_or(i64::MAX)
        ])
        .map_err(db_error)?;
    let mut result = Vec::new();
    while let Some(row) = rows.next().map_err(db_error)? {
        result.push(TopologyBackfillUnit {
            repo: row.get("repo").map_err(db_error)?,
            workflow: str_to_workflow(&row.get::<_, String>("workflow").map_err(db_error)?)?,
            unit_key: row.get("unit_key").map_err(db_error)?,
            issue_number: row.get("issue_number").map_err(db_error)?,
            rework_only: row.get("rework_only").map_err(db_error)?,
        });
    }
    Ok(result)
}

// Only emit active predicates so SQLite can seek composite indexes beyond the workflow prefix.
fn activity_filters(range: &TimeRangeQuery, values: &mut Vec<Value>) -> String {
    let mut sql = String::new();
    for (predicate, value) in [
        (" AND repo = ?", range.repo.clone()),
        (" AND agent = ?", range.agent.clone()),
        (" AND started_at >= ?", range.from.map(format_ts)),
        (" AND started_at <= ?", range.to.map(format_ts)),
    ] {
        if let Some(value) = value {
            sql.push_str(predicate);
            values.push(Value::Text(value));
        }
    }
    sql
}

pub(crate) fn observed(
    conn: &Connection,
    range: &TimeRangeQuery,
) -> Result<Vec<ObservedWorkflow>, TelemetryStoreError> {
    let mut values = Vec::new();
    let filters = activity_filters(range, &mut values);
    let mut stmt = conn
        .prepare(&format!(
            "SELECT workflow, COUNT(*) AS units, MAX(activity) AS latest FROM (
            SELECT workflow, repo, unit_key, MAX(ended_at) AS activity FROM workflow_activity
            WHERE TRUE {filters}
            GROUP BY workflow, repo, unit_key
         ) GROUP BY workflow ORDER BY workflow"
        ))
        .map_err(db_error)?;
    let mut rows = stmt.query(params_from_iter(values)).map_err(db_error)?;
    let mut result = Vec::new();
    while let Some(row) = rows.next().map_err(db_error)? {
        result.push(ObservedWorkflow {
            workflow: str_to_workflow(&row.get::<_, String>("workflow").map_err(db_error)?)?,
            observed_unit_count: row.get("units").map_err(db_error)?,
            last_activity_at: parse_ts(
                &row.get::<_, String>("latest").map_err(db_error)?,
                "latest",
            )?,
        });
    }
    Ok(result)
}

pub(crate) fn page(
    conn: &mut Connection,
    query: &TopologyQuery,
    limit: usize,
) -> Result<TopologyProjectionPage, TelemetryStoreError> {
    let limit = limit.min(MAX_TOPOLOGY_UNITS);
    let tx = conn.transaction().map_err(db_error)?;
    let mut page = TopologyProjectionPage::default();
    let mut values = vec![Value::Text(query.workflow.to_string())];
    let filters = activity_filters(&query.range, &mut values);
    let status = match query.status {
        TopologyStatus::All => "",
        TopologyStatus::Active => " AND NOT completed",
        TopologyStatus::Completed => " AND completed",
    };
    let model = if let Some(model) = &query.model {
        values.push(Value::Text(model.clone()));
        "WHERE model = ?"
    } else {
        ""
    };
    values.push(Value::Integer(
        i64::try_from(limit + 1).expect("topology cap fits i64"),
    ));
    // Scope models before the model selector, and cap distinct tracked units, never rows.
    let mut stmt = tx.prepare(&format!(
        "WITH scoped AS (
            SELECT repo, unit_key, issue_number, has_runner_telemetry AS tracked, model, ended_at
            FROM workflow_activity JOIN workflow_units USING (repo, workflow, unit_key)
            WHERE workflow = ? {filters} {status} AND has_runner_telemetry IS NOT NULL
         ), matching AS (
            SELECT repo, unit_key, issue_number, tracked, MAX(ended_at) AS activity FROM scoped
            {model} GROUP BY repo, unit_key, issue_number, tracked
         ), recent AS (
            SELECT * FROM matching WHERE tracked ORDER BY activity DESC, repo, unit_key LIMIT ?
         )
         SELECT repo, unit_key, issue_number, activity, NULL AS model, NULL AS excluded FROM recent
         UNION ALL SELECT DISTINCT NULL, NULL, NULL, NULL, model, NULL FROM scoped WHERE tracked AND model IS NOT NULL
         UNION ALL SELECT NULL, NULL, NULL, NULL, NULL, COUNT(*) FROM matching WHERE NOT tracked
         ORDER BY activity DESC, repo, unit_key, model"
    )).map_err(db_error)?;
    let mut rows = stmt.query(params_from_iter(values)).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        if let Some(model) = row.get("model").map_err(db_error)? {
            page.available_models.push(model);
        } else if let Some(count) = row.get("excluded").map_err(db_error)? {
            page.untracked_units_excluded = count;
        } else if page.units.len() == limit {
            page.truncated = true;
        } else {
            page.units.push(UnitTopologyProjection {
                repo: row.get("repo").map_err(db_error)?,
                workflow: query.workflow.clone(),
                unit_key: row.get("unit_key").map_err(db_error)?,
                issue_number: row.get("issue_number").map_err(db_error)?,
                has_runner_telemetry: true,
                stage_executions: Vec::new(),
                transitions: Vec::new(),
                loop_cycles: Vec::new(),
            });
        }
    }
    if !page.units.is_empty() {
        load_rows(&tx, query, &mut page.units)?;
    }
    Ok(page)
}

// Pass the bounded key set as one parameter, avoiding both N+1 reads and SQLite's bind limit.
fn load_rows(
    tx: &Transaction<'_>,
    query: &TopologyQuery,
    units: &mut [UnitTopologyProjection],
) -> Result<(), TelemetryStoreError> {
    let keys: Vec<_> = units.iter().map(|u| (&u.repo, &u.unit_key)).collect();
    let keys = serde_json::to_string(&keys)
        .map_err(|e| TelemetryStoreError::Query(format!("encoding topology keys: {e}")))?;
    for (table, time) in [
        ("workflow_stage_executions", "started_at"),
        ("workflow_transitions", "occurred_at"),
        ("workflow_loop_cycles", "started_at"),
    ] {
        let mut stmt = tx.prepare(&format!(
            "SELECT k.key AS unit_index, t.* FROM json_each(?1) k CROSS JOIN {table} t
             WHERE t.repo = json_extract(k.value, '$[0]') AND t.workflow = ?2 AND t.unit_key = json_extract(k.value, '$[1]')
               AND (?3 IS NULL OR t.agent = ?3) AND (?4 IS NULL OR t.model = ?4)
               AND (?5 IS NULL OR t.{time} >= ?5) AND (?6 IS NULL OR t.{time} <= ?6)
             ORDER BY k.key, t.row_order"
        )).map_err(db_error)?;
        let mut rows = stmt
            .query(params![
                keys,
                query.workflow.as_str(),
                query.range.agent,
                query.model,
                query.range.from.map(format_ts),
                query.range.to.map(format_ts)
            ])
            .map_err(db_error)?;
        while let Some(row) = rows.next().map_err(db_error)? {
            let unit = &mut units[row.get::<_, usize>("unit_index").map_err(db_error)?];
            let agent = row.get("agent").map_err(db_error)?;
            let model = row.get("model").map_err(db_error)?;
            let text = |name: &str| row.get::<_, String>(name).map_err(db_error);
            let ts = |name: &str| parse_ts(&text(name)?, name);
            match table {
                "workflow_stage_executions" => {
                    unit.stage_executions.push(WorkflowStageExecutionRecord {
                        visit_index: row.get("visit_index").map_err(db_error)?,
                        node_id: text("node_id")?,
                        stage: row
                            .get::<_, Option<String>>("stage")
                            .map_err(db_error)?
                            .as_deref()
                            .map(str_to_stage)
                            .transpose()?,
                        agent,
                        model,
                        pass_kind: text("pass_kind")?.parse()?,
                        loop_id: row.get("loop_id").map_err(db_error)?,
                        loop_cycle: row.get("loop_cycle").map_err(db_error)?,
                        started_at: ts("started_at")?,
                        ended_at: ts("ended_at")?,
                        wall_clock_ms: row.get("wall_clock_ms").map_err(db_error)?,
                        active_duration_ms: row.get("active_duration_ms").map_err(db_error)?,
                        ai_credits: row.get("ai_credits").map_err(db_error)?,
                    });
                }
                "workflow_transitions" => unit.transitions.push(WorkflowTransitionItem {
                    transition_index: row.get("transition_index").map_err(db_error)?,
                    from_node: text("from_node")?,
                    to_node: text("to_node")?,
                    edge_kind: text("edge_kind")?.parse()?,
                    loop_id: row.get("loop_id").map_err(db_error)?,
                    loop_cycle: row.get("loop_cycle").map_err(db_error)?,
                    agent,
                    model,
                    occurred_at: ts("occurred_at")?,
                }),
                _ => unit.loop_cycles.push(WorkflowLoopCycleItem {
                    loop_id: text("loop_id")?,
                    loop_kind: text("loop_kind")?.parse()?,
                    cycle_number: row.get("cycle_number").map_err(db_error)?,
                    trigger_node: text("trigger_node")?,
                    return_node: text("return_node")?,
                    agent,
                    model,
                    started_at: ts("started_at")?,
                    ended_at: ts("ended_at")?,
                    wall_clock_ms: row.get("wall_clock_ms").map_err(db_error)?,
                    active_duration_ms: row.get("active_duration_ms").map_err(db_error)?,
                }),
            }
        }
    }
    Ok(())
}
