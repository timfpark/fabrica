use crate::gh::{GhClient, GhError, GhExecutor, NativeBlockedBySnapshot};
use chrono::Utc;
use fabrica_core::backlog::{
    BacklogDocument, BacklogTarget, CycleAnomaly, DependencySource, IssueStateReason,
    LiveIssueState, PrerequisiteAnomalyReason, PrerequisiteRef, PrerequisiteStateEvaluation,
    detect_prerequisite_cycles, evaluate_live_prerequisite_state,
};
use fabrica_core::config::LogLevel;
use fabrica_core::telemetry::{
    CorrelationContext, LogRecord, PrerequisiteAnomalySource, TelemetrySink, event_fields, events,
};
use serde_json::{Map, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};

// Bound both wide graphs and serial reads along a chain while holding the backlog lease.
const MAX_GRAPH_ISSUES: usize = 1_000;
const MAX_GRAPH_ROUNDS: usize = 32;

/// Recorded live prerequisite anomaly for an unclaimed backlog row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LivePrerequisiteAnomaly {
    pub issue_number: u64,
    pub prerequisite: PrerequisiteRef,
    pub reason: PrerequisiteAnomalyReason,
    pub source: PrerequisiteAnomalySource,
}

/// Evaluation status for a single unclaimed backlog row during Stage 1 Tier 3 scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowEligibilityStatus {
    Eligible,
    BlockedOpen { prerequisite: PrerequisiteRef },
    BlockedCycle { anomaly: CycleAnomaly },
    BlockedAnomaly { anomaly: LivePrerequisiteAnomaly },
}

/// Complete read-only Stage 1 Tier 3 backlog evaluation report (ADR 0004 Sections 2–3, ADR 0019 Section 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacklogEligibilityReport {
    /// Active rows with a parseable non-empty `Owner` (valid or malformed) for CONWIP accounting.
    pub active_owner_count: usize,
    /// Eligible unclaimed issue numbers in top-to-bottom backlog priority order.
    pub eligible_issues: Vec<u64>,
    /// Unclaimed valid rows that were blocked, keyed by issue number.
    pub blocked_issues: BTreeMap<u64, RowEligibilityStatus>,
    /// Cycle anomalies detected via three-color DFS across all valid rows.
    pub cycle_anomalies: BTreeMap<u64, CycleAnomaly>,
    /// Live GitHub state anomalies discovered while evaluating unclaimed rows.
    pub live_anomalies: Vec<LivePrerequisiteAnomaly>,
    /// Number of malformed rows skipped during scan.
    pub malformed_row_count: usize,
}

/// Read-only live GitHub prerequisite evaluator memoized per poll cycle
/// (ADR 0004 Section 3 & ADR 0019 Section 3).
pub struct PrerequisiteResolver<'a, E: GhExecutor> {
    gh: &'a GhClient<E>,
    repo: String,
    target: BacklogTarget,
    dependency_source: DependencySource,
    telemetry: &'a dyn TelemetrySink,
    corr: CorrelationContext,
    cache: HashMap<u64, LiveIssueState>,
    blocked_by_cache: HashMap<u64, Option<NativeBlockedBySnapshot>>,
}

impl<'a, E: GhExecutor> PrerequisiteResolver<'a, E> {
    pub fn new(
        gh: &'a GhClient<E>,
        repo: impl Into<String>,
        target: &BacklogTarget,
        telemetry: &'a dyn TelemetrySink,
        corr: CorrelationContext,
    ) -> Self {
        Self {
            gh,
            repo: repo.into(),
            target: target.clone(),
            dependency_source: DependencySource::Merged,
            telemetry,
            corr,
            cache: HashMap::new(),
            blocked_by_cache: HashMap::new(),
        }
    }

    /// Configures the ADR 0019 prerequisite dependency source (`Merged`, `Table`, or `Native`).
    #[must_use]
    pub const fn with_dependency_source(mut self, dependency_source: DependencySource) -> Self {
        self.dependency_source = dependency_source;
        self
    }

    /// Active dependency source used by this resolver.
    #[must_use]
    pub const fn dependency_source(&self) -> DependencySource {
        self.dependency_source
    }

    /// Number of distinct prerequisite issues cached during this poll cycle.
    pub fn cached_issue_count(&self) -> usize {
        self.cache.len()
    }

    /// Pre-populates the per-poll cache for any uncached `issue_numbers` using chunked GraphQL
    /// batch queries (`GhClient::get_issue_states_batch`), hydrating native `blockedBy` snapshots
    /// whenever `dependency_source` is `Merged` or `Native`.
    pub async fn prefetch_issue_states(&mut self, issue_numbers: &[u64]) -> Result<(), GhError> {
        let include_blocked_by = self.dependency_source != DependencySource::Table;
        let uncached: Vec<u64> = issue_numbers
            .iter()
            .copied()
            .filter(|n| {
                !self.cache.contains_key(n)
                    || (include_blocked_by && !self.blocked_by_cache.contains_key(n))
            })
            .collect();
        if uncached.is_empty() {
            return Ok(());
        }
        let hydrated = self
            .gh
            .get_issue_states_batch(&self.repo, &uncached, include_blocked_by)
            .await?;
        for (num, entry) in hydrated {
            self.cache.insert(num, entry.state);
            if include_blocked_by {
                self.blocked_by_cache.insert(num, entry.blocked_by);
            }
        }
        Ok(())
    }

    fn backlog_issue_numbers(&self, doc: &BacklogDocument) -> Result<BTreeSet<u64>, GhError> {
        let table_cycles = if self.dependency_source == DependencySource::Table {
            detect_prerequisite_cycles(&doc.prerequisite_edges(), &BTreeMap::new())
        } else {
            BTreeMap::new()
        };
        let mut numbers = BTreeSet::new();
        for (_, row) in doc.valid_rows() {
            numbers.insert(row.issue_number);
            let include_prerequisites = match self.dependency_source {
                // Even an owned row's off-table prerequisite can close a hybrid cycle.
                DependencySource::Merged => true,
                DependencySource::Native => false,
                DependencySource::Table => {
                    row.owner.is_none() && !table_cycles.contains_key(&row.issue_number)
                }
            };
            if include_prerequisites {
                numbers.extend(row.prerequisites.iter().copied());
            }
        }
        if self.dependency_source != DependencySource::Table {
            check_graph_size(numbers.len())?;
        }
        Ok(numbers)
    }

    /// Pre-populates the per-poll cache with live GitHub states (and native `blockedBy`
    /// relationships when `dependency_source` is `Merged` or `Native`) for all valid backlog rows
    /// and applicable table prerequisites in batched GraphQL requests.
    pub async fn prefetch_for_backlog(&mut self, doc: &BacklogDocument) -> Result<(), GhError> {
        let list: Vec<u64> = self.backlog_issue_numbers(doc)?.into_iter().collect();
        self.prefetch_issue_states(&list).await
    }

    /// Resolves live GitHub state for `#issue_number`, memoizing per poll cycle so shared
    /// prerequisites are queried at most once per poll.
    pub async fn resolve_issue_state(
        &mut self,
        issue_number: u64,
    ) -> Result<LiveIssueState, GhError> {
        if let Some(cached) = self.cache.get(&issue_number) {
            return Ok(cached.clone());
        }

        let live_state = match self.gh.get_issue_optional(&self.repo, issue_number).await? {
            None => LiveIssueState::Missing,
            Some(issue) if issue.pull_request.is_some() => LiveIssueState::PullRequest,
            Some(issue) if issue.state.eq_ignore_ascii_case("closed") => LiveIssueState::Closed {
                state_reason: IssueStateReason::from_github_str(issue.state_reason.as_deref()),
            },
            Some(_) => LiveIssueState::Open,
        };

        self.cache.insert(issue_number, live_state.clone());
        Ok(live_state)
    }

    /// Resolves hydrated native GitHub `blockedBy` dependencies for `#issue_number`, memoizing per
    /// poll cycle.
    pub async fn resolve_native_blocked_by(
        &mut self,
        issue_number: u64,
    ) -> Result<Option<NativeBlockedBySnapshot>, GhError> {
        if let Some(cached) = self.blocked_by_cache.get(&issue_number) {
            return Ok(cached.clone());
        }
        self.prefetch_issue_states(&[issue_number]).await?;
        Ok(self.blocked_by_cache.get(&issue_number).cloned().flatten())
    }

    /// Evaluates every applicable prerequisite (Markdown table and/or native `blockedBy` per
    /// `self.dependency_source`) for `issue_number` (strictly read-only), emitting
    /// `backlog.prerequisite_anomaly` for cancelled, duplicate, missing, PR, or inaccessible
    /// cross-repo blocker refs.
    pub async fn evaluate_prerequisites_for_issue(
        &mut self,
        issue_number: u64,
        prerequisites: &[u64],
    ) -> Result<RowEligibilityStatus, GhError> {
        let (status, _) = self
            .evaluate_prerequisites_for_issue_detailed(issue_number, prerequisites)
            .await?;
        Ok(status)
    }

    /// Re-evaluates `issue_number` against a freshly fetched `BacklogDocument` during claim
    /// conflict recovery (ADR 0004 Section 5 & ADR 0019 Section 3): in `Merged`/`Native` mode,
    /// hydrates same-repository native `blockedBy` edges and runs unified hybrid three-color DFS
    /// cycle detection before evaluating direct prerequisites.
    pub async fn evaluate_claim_retry_for_issue(
        &mut self,
        doc: &BacklogDocument,
        issue_number: u64,
        prerequisites: &[u64],
    ) -> Result<RowEligibilityStatus, GhError> {
        if self.dependency_source == DependencySource::Table {
            if prerequisites.is_empty() {
                return Ok(RowEligibilityStatus::Eligible);
            }
            return self
                .evaluate_prerequisites_for_issue(issue_number, prerequisites)
                .await;
        }

        let table_edges = if self.dependency_source == DependencySource::Native {
            BTreeMap::new()
        } else {
            doc.prerequisite_edges()
        };

        let native_edges = self.hydrate_cycle_edges(doc).await?;
        let cycle_anomalies = detect_prerequisite_cycles(&table_edges, &native_edges);
        if let Some(cycle) = cycle_anomalies.get(&issue_number) {
            let source = self.cycle_anomaly_source(cycle, &table_edges);
            self.emit_prerequisite_anomaly(
                cycle.issue_number,
                &cycle.prerequisite_ref,
                PrerequisiteAnomalyReason::CyclicPrerequisite,
                Some(&cycle.cycle_path),
                Some(source),
            );
            return Ok(RowEligibilityStatus::BlockedCycle {
                anomaly: cycle.clone(),
            });
        }

        self.evaluate_prerequisites_for_issue(issue_number, prerequisites)
            .await
    }

    fn cycle_anomaly_source(
        &self,
        anomaly: &CycleAnomaly,
        table_edges: &BTreeMap<u64, Vec<u64>>,
    ) -> PrerequisiteAnomalySource {
        match self.dependency_source {
            DependencySource::Table => PrerequisiteAnomalySource::Table,
            DependencySource::Native => PrerequisiteAnomalySource::NativeBlockedBy,
            DependencySource::Merged => {
                let trigger_num = anomaly
                    .prerequisite_ref
                    .strip_prefix('#')
                    .and_then(|s| s.parse::<u64>().ok());
                let in_table = trigger_num.is_some_and(|t| {
                    table_edges
                        .get(&anomaly.issue_number)
                        .is_some_and(|edges| edges.contains(&t))
                });
                if in_table {
                    PrerequisiteAnomalySource::Table
                } else {
                    PrerequisiteAnomalySource::NativeBlockedBy
                }
            }
        }
    }

    async fn evaluate_prerequisites_for_issue_detailed(
        &mut self,
        issue_number: u64,
        prerequisites: &[u64],
    ) -> Result<(RowEligibilityStatus, Vec<LivePrerequisiteAnomaly>), GhError> {
        let mut first_blocking: Option<RowEligibilityStatus> = None;
        let mut anomalies = Vec::new();

        if self.dependency_source != DependencySource::Native {
            for &prereq in prerequisites {
                let live_state = self.resolve_issue_state(prereq).await?;
                let prereq_ref = PrerequisiteRef::LocalIssue(prereq);
                match evaluate_live_prerequisite_state(&live_state) {
                    PrerequisiteStateEvaluation::Satisfied => {}
                    PrerequisiteStateEvaluation::BlockedOpen => {
                        first_blocking.get_or_insert(RowEligibilityStatus::BlockedOpen {
                            prerequisite: prereq_ref,
                        });
                    }
                    PrerequisiteStateEvaluation::BlockedAnomaly(reason) => {
                        self.emit_prerequisite_anomaly(
                            issue_number,
                            &prereq_ref.to_string(),
                            reason,
                            None,
                            Some(PrerequisiteAnomalySource::Table),
                        );
                        let anomaly = LivePrerequisiteAnomaly {
                            issue_number,
                            prerequisite: prereq_ref,
                            reason,
                            source: PrerequisiteAnomalySource::Table,
                        };
                        anomalies.push(anomaly.clone());
                        if matches!(
                            first_blocking,
                            None | Some(RowEligibilityStatus::BlockedOpen { .. })
                        ) {
                            first_blocking = Some(RowEligibilityStatus::BlockedAnomaly { anomaly });
                        }
                    }
                }
            }
        }

        if self.dependency_source != DependencySource::Table
            && let Some(snapshot) = self.resolve_native_blocked_by(issue_number).await?
        {
            for node in &snapshot.nodes {
                let prereq_ref = match node.repo_name_with_owner.as_deref() {
                    Some(blocker_repo) if !blocker_repo.eq_ignore_ascii_case(&self.repo) => {
                        PrerequisiteRef::CrossRepoIssue {
                            repo: blocker_repo.to_string(),
                            number: node.number,
                        }
                    }
                    _ => PrerequisiteRef::LocalIssue(node.number),
                };

                match evaluate_live_prerequisite_state(&node.state) {
                    PrerequisiteStateEvaluation::Satisfied => {}
                    PrerequisiteStateEvaluation::BlockedOpen => {
                        first_blocking.get_or_insert(RowEligibilityStatus::BlockedOpen {
                            prerequisite: prereq_ref,
                        });
                    }
                    PrerequisiteStateEvaluation::BlockedAnomaly(reason) => {
                        self.emit_prerequisite_anomaly(
                            issue_number,
                            &prereq_ref.to_string(),
                            reason,
                            None,
                            Some(PrerequisiteAnomalySource::NativeBlockedBy),
                        );
                        let anomaly = LivePrerequisiteAnomaly {
                            issue_number,
                            prerequisite: prereq_ref,
                            reason,
                            source: PrerequisiteAnomalySource::NativeBlockedBy,
                        };
                        anomalies.push(anomaly.clone());
                        if matches!(
                            first_blocking,
                            None | Some(RowEligibilityStatus::BlockedOpen { .. })
                        ) {
                            first_blocking = Some(RowEligibilityStatus::BlockedAnomaly { anomaly });
                        }
                    }
                }
            }

            let inaccessible_count = snapshot.inaccessible_cross_repo_count();
            if inaccessible_count > 0 {
                let prereq_ref = PrerequisiteRef::InaccessibleCrossRepo {
                    count: inaccessible_count,
                };
                self.emit_prerequisite_anomaly(
                    issue_number,
                    &prereq_ref.to_string(),
                    PrerequisiteAnomalyReason::InaccessibleCrossRepoBlocker,
                    None,
                    Some(PrerequisiteAnomalySource::NativeBlockedBy),
                );
                let anomaly = LivePrerequisiteAnomaly {
                    issue_number,
                    prerequisite: prereq_ref,
                    reason: PrerequisiteAnomalyReason::InaccessibleCrossRepoBlocker,
                    source: PrerequisiteAnomalySource::NativeBlockedBy,
                };
                anomalies.push(anomaly.clone());
                if matches!(
                    first_blocking,
                    None | Some(RowEligibilityStatus::BlockedOpen { .. })
                ) {
                    first_blocking = Some(RowEligibilityStatus::BlockedAnomaly { anomaly });
                }
            }
        }

        Ok((
            first_blocking.unwrap_or(RowEligibilityStatus::Eligible),
            anomalies,
        ))
    }

    /// Each GraphQL snapshot contains only direct blockers. Expand one frontier at a time,
    /// including cached roots and closed issues, before handing the graph to the core DFS.
    pub(crate) async fn hydrate_cycle_edges(
        &mut self,
        doc: &BacklogDocument,
    ) -> Result<BTreeMap<u64, Vec<u64>>, GhError> {
        let mut edges: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
        if self.dependency_source == DependencySource::Table {
            return Ok(edges);
        }

        let mut seen = self.backlog_issue_numbers(doc)?;
        let mut frontier: Vec<_> = seen.iter().copied().collect();
        for _ in 0..MAX_GRAPH_ROUNDS {
            self.prefetch_issue_states(&frontier).await?;
            let mut next = Vec::new();
            for issue in frontier {
                let Some(snapshot) = self.blocked_by_cache.get(&issue).and_then(Option::as_ref)
                else {
                    continue;
                };
                for node in &snapshot.nodes {
                    if node
                        .repo_name_with_owner
                        .as_deref()
                        .is_some_and(|repo| !repo.eq_ignore_ascii_case(&self.repo))
                    {
                        continue;
                    }
                    edges.entry(issue).or_default().push(node.number);
                    if seen.insert(node.number) {
                        check_graph_size(seen.len())?;
                        next.push(node.number);
                    }
                }
            }
            if next.is_empty() {
                // Missing/PR table references are live-state anomalies, but a visible native
                // blocker is an Issue and must itself have a readable blockedBy connection.
                for blocker in edges.values().flatten() {
                    if !matches!(self.blocked_by_cache.get(blocker), Some(Some(_))) {
                        return Err(GhError::DependencyGraph(format!(
                            "unreadable local blocker #{blocker}"
                        )));
                    }
                }
                return Ok(edges);
            }
            frontier = next;
        }
        Err(GhError::DependencyGraph(format!(
            "exceeded {MAX_GRAPH_ROUNDS} hydration rounds"
        )))
    }

    /// Runs a strictly read-only Stage 1 Tier 3 eligibility scan over a parsed `BacklogDocument`:
    /// - Emits `backlog.row_malformed` for malformed rows (skipping them)
    /// - Counts active owners across ALL data rows for CONWIP
    /// - Runs unified three-color DFS cycle detection over `(table_edges, same_repo_native_edges)`
    ///   and emits `backlog.prerequisite_anomaly` (`cyclic_prerequisite`)
    /// - Resolves live GitHub state and native `blockedBy` dependencies (per `dependency_source`)
    ///   for remaining unclaimed rows (memoized per poll cycle).
    pub async fn evaluate_backlog(
        &mut self,
        doc: &BacklogDocument,
    ) -> Result<BacklogEligibilityReport, GhError> {
        let active_owner_count = doc.count_active_backlog_items();
        let mut malformed_row_count = 0usize;

        for (row, malformed) in doc.malformed_rows() {
            malformed_row_count += 1;
            let mut fields = Map::new();
            self.target.insert_telemetry_fields(&mut fields);
            fields.insert("row_index".to_string(), json!(row.raw.row_index));
            fields.insert("raw_issue".to_string(), json!(malformed.raw_issue));
            fields.insert(
                "reason_code".to_string(),
                json!(malformed.reason.reason_code()),
            );
            self.telemetry.emit(LogRecord::new(
                LogLevel::Warn,
                events::BACKLOG_ROW_MALFORMED,
                &self.corr,
                Utc::now(),
                fields,
            ));
        }

        let table_edges = if self.dependency_source == DependencySource::Native {
            BTreeMap::new()
        } else {
            doc.prerequisite_edges()
        };

        let native_edges = self.hydrate_cycle_edges(doc).await?;

        let cycle_anomalies = detect_prerequisite_cycles(&table_edges, &native_edges);
        for anomaly in cycle_anomalies.values() {
            let source = self.cycle_anomaly_source(anomaly, &table_edges);
            self.emit_prerequisite_anomaly(
                anomaly.issue_number,
                &anomaly.prerequisite_ref,
                PrerequisiteAnomalyReason::CyclicPrerequisite,
                Some(&anomaly.cycle_path),
                Some(source),
            );
        }

        let mut eligible_issues = Vec::new();
        let mut blocked_issues = BTreeMap::new();
        let mut live_anomalies = Vec::new();

        for (_, valid) in doc.valid_rows() {
            // Owned rows contribute to the graph but are not claim candidates.
            if valid.owner.is_some() {
                continue;
            }

            if let Some(cycle) = cycle_anomalies.get(&valid.issue_number) {
                blocked_issues.insert(
                    valid.issue_number,
                    RowEligibilityStatus::BlockedCycle {
                        anomaly: cycle.clone(),
                    },
                );
                continue;
            }

            if self.dependency_source == DependencySource::Table && valid.prerequisites.is_empty() {
                eligible_issues.push(valid.issue_number);
                continue;
            }

            let (status, row_anomalies) = self
                .evaluate_prerequisites_for_issue_detailed(valid.issue_number, &valid.prerequisites)
                .await?;
            live_anomalies.extend(row_anomalies);
            match status {
                RowEligibilityStatus::Eligible => {
                    eligible_issues.push(valid.issue_number);
                }
                other => {
                    blocked_issues.insert(valid.issue_number, other);
                }
            }
        }

        Ok(BacklogEligibilityReport {
            active_owner_count,
            eligible_issues,
            blocked_issues,
            cycle_anomalies,
            live_anomalies,
            malformed_row_count,
        })
    }

    fn emit_prerequisite_anomaly(
        &self,
        issue_number: u64,
        prerequisite_ref: &str,
        reason: PrerequisiteAnomalyReason,
        cycle_path: Option<&[u64]>,
        source: Option<PrerequisiteAnomalySource>,
    ) {
        let mut corr = self.corr.clone();
        corr.issue_number = Some(issue_number);

        let mut fields = Map::new();
        self.target.insert_telemetry_fields(&mut fields);
        fields.insert("prerequisite_ref".to_string(), json!(prerequisite_ref));
        fields.insert("reason_code".to_string(), json!(reason.as_str()));
        if let Some(path) = cycle_path {
            fields.insert("cycle_path".to_string(), json!(path));
        }
        if let Some(source) = source {
            fields.insert(event_fields::SOURCE.to_string(), json!(source.as_str()));
        }

        self.telemetry.emit(LogRecord::new(
            LogLevel::Warn,
            events::BACKLOG_PREREQUISITE_ANOMALY,
            &corr,
            Utc::now(),
            fields,
        ));
    }
}

fn check_graph_size(count: usize) -> Result<(), GhError> {
    if count > MAX_GRAPH_ISSUES {
        return Err(GhError::DependencyGraph(format!(
            "exceeded {MAX_GRAPH_ISSUES} distinct issues"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::GhCommandOutput;
    use fabrica_core::backlog::{ProjectOwner, parse_backlog_document};
    use fabrica_core::secret::SecretRedactor;
    use std::path::Path;
    use std::sync::Mutex;

    const ISSUE_TARGET: BacklogTarget = BacklogTarget::Issue { issue_number: 1 };

    struct RecordingSink {
        records: Mutex<Vec<LogRecord>>,
    }

    impl RecordingSink {
        fn new() -> Self {
            Self {
                records: Mutex::new(Vec::new()),
            }
        }

        fn records(&self) -> Vec<LogRecord> {
            self.records.lock().unwrap().clone()
        }
    }

    impl TelemetrySink for RecordingSink {
        fn emit(&self, record: LogRecord) {
            self.records.lock().unwrap().push(record);
        }
    }

    struct MapExecutor {
        responses: HashMap<String, GhCommandOutput>,
        called_endpoints: Mutex<Vec<String>>,
    }

    impl GhExecutor for MapExecutor {
        fn exec(
            &self,
            args: &[String],
            _cwd: Option<&Path>,
            _env_overrides: &[(String, String)],
            _env_removals: &[String],
        ) -> impl std::future::Future<Output = Result<GhCommandOutput, GhError>> + Send {
            // Find endpoint arg (starts with /repos/)
            let endpoint = args
                .iter()
                .find(|a| a.starts_with("/repos/"))
                .cloned()
                .unwrap_or_default();
            // Ensure strictly read-only GET calls during Stage 1 evaluation!
            assert!(
                args.contains(&"GET".to_string()),
                "Stage 1 prerequisite evaluation must be strictly read-only: {args:?}"
            );
            self.called_endpoints.lock().unwrap().push(endpoint.clone());
            let resp = self
                .responses
                .get(&endpoint)
                .cloned()
                .unwrap_or_else(|| GhCommandOutput {
                    status_code: 1,
                    stdout: "HTTP/2.0 404 Not Found\r\nDate: Thu, 10 Dec 2026 21:00:00 GMT\r\n\r\n{\"message\":\"Not Found\"}"
                        .to_string(),
                    stderr: String::new(),
                });
            std::future::ready(Ok(resp))
        }
    }

    fn ok_http(body: &str) -> GhCommandOutput {
        GhCommandOutput {
            status_code: 0,
            stdout: format!("HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:00:00 GMT\r\n\r\n{body}"),
            stderr: String::new(),
        }
    }

    fn status_http(code: u16, reason: &str, body: &str) -> GhCommandOutput {
        GhCommandOutput {
            status_code: 1,
            stdout: format!(
                "HTTP/2.0 {code} {reason}\r\nDate: Thu, 10 Dec 2026 21:00:00 GMT\r\n\r\n{body}"
            ),
            stderr: String::new(),
        }
    }

    #[tokio::test]
    async fn evaluates_live_states_memoizes_shared_prereqs_and_emits_anomalies() {
        let backlog_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 10 | #10 Unblocked via completed | `core` | | | #100, #101 |
| 11 | #11 Shares prereq 100 and open 102 | `core` | | | #100, #102 |
| 12 | #12 Blocked by not_planned | `core` | | | #103 |
| 13 | #13 Blocked by duplicate | `core` | | | #104 |
| 14 | #14 Blocked by missing 404 | `core` | | | #105 |
| 15 | #15 Blocked by deleted 410 | `core` | | | #106 |
| 16 | #16 Blocked by PR | `core` | | | #107 |
| 17 | #17 Cycle A | `core` | | | #18 |
| 18 | #18 Cycle B | `core` | | | #17 |
| 19 | #19 Transitive cycle | `core` | | | #17 |
| 20 | #20 Already claimed | `core` | `@agent-alpha` | In progress | #102 |
| 21 | #21 Malformed prereq | `core` | `@agent-beta` | In progress | TBD |
";
        let repo = "example-org/example-repo";
        let doc = parse_backlog_document(backlog_body, Some(repo)).unwrap();

        let mut responses = HashMap::new();
        // #100: CLOSED COMPLETED
        responses.insert(
            format!("/repos/{repo}/issues/100"),
            ok_http(r#"{"number":100,"title":"P100","state":"closed","state_reason":"completed","labels":[],"assignees":[]}"#),
        );
        // #101: CLOSED null (legacy)
        responses.insert(
            format!("/repos/{repo}/issues/101"),
            ok_http(r#"{"number":101,"title":"P101","state":"closed","state_reason":null,"labels":[],"assignees":[]}"#),
        );
        // #102: OPEN
        responses.insert(
            format!("/repos/{repo}/issues/102"),
            ok_http(r#"{"number":102,"title":"P102","state":"open","state_reason":null,"labels":[],"assignees":[]}"#),
        );
        // #103: CLOSED NOT_PLANNED
        responses.insert(
            format!("/repos/{repo}/issues/103"),
            ok_http(r#"{"number":103,"title":"P103","state":"closed","state_reason":"not_planned","labels":[],"assignees":[]}"#),
        );
        // #104: CLOSED DUPLICATE
        responses.insert(
            format!("/repos/{repo}/issues/104"),
            ok_http(r#"{"number":104,"title":"P104","state":"closed","state_reason":"duplicate","labels":[],"assignees":[]}"#),
        );
        // #105: 404 Not Found (default in MapExecutor)
        // #106: 410 Gone
        responses.insert(
            format!("/repos/{repo}/issues/106"),
            status_http(410, "Gone", r#"{"message":"Deleted"}"#),
        );
        // #107: Pull Request
        responses.insert(
            format!("/repos/{repo}/issues/107"),
            ok_http(r#"{"number":107,"title":"PR 107","state":"closed","state_reason":null,"pull_request":{"url":"https://api.github.com/repos/example-org/example-repo/pulls/107"},"labels":[],"assignees":[]}"#),
        );

        let executor = MapExecutor {
            responses,
            called_endpoints: Mutex::new(Vec::new()),
        };
        let gh = GhClient::with_executor(executor, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let corr = CorrelationContext {
            agent: "agent-alpha".to_string(),
            repo: repo.to_string(),
            run_id: "run-1".to_string(),
            ..Default::default()
        };

        let mut resolver = PrerequisiteResolver::new(&gh, repo, &ISSUE_TARGET, &sink, corr)
            .with_dependency_source(DependencySource::Table);
        let report = resolver.evaluate_backlog(&doc).await.unwrap();

        // Only row #10 is eligible!
        assert_eq!(report.eligible_issues, vec![10]);
        // Rows #20 (valid) and #21 (malformed) both have parseable non-empty Owners -> CONWIP = 2
        assert_eq!(report.active_owner_count, 2);
        assert_eq!(report.malformed_row_count, 1);

        // Verify memoization: #100 was referenced by BOTH #10 and #11, queried ONLY ONCE!
        assert_eq!(resolver.cached_issue_count(), 8);

        // Verify anomaly telemetry events emitted
        let records = sink.records();
        let malformed_events: Vec<_> = records
            .iter()
            .filter(|r| r.event == events::BACKLOG_ROW_MALFORMED)
            .collect();
        assert_eq!(malformed_events.len(), 1);
        assert_eq!(malformed_events[0].fields["raw_issue"], json!("21"));

        let anomaly_events: Vec<_> = records
            .iter()
            .filter(|r| r.event == events::BACKLOG_PREREQUISITE_ANOMALY)
            .collect();
        // 3 cyclic (#17, #18, #19) + 5 live anomalies (#12, #13, #14, #15, #16) = 8
        assert_eq!(anomaly_events.len(), 8);
        assert!(anomaly_events.iter().any(|r| {
            r.issue_number == Some(19)
                && r.fields["reason_code"] == json!("cyclic_prerequisite")
                && r.fields["cycle_path"] == json!([17, 18, 17])
        }));
        assert!(anomaly_events.iter().any(|r| {
            r.issue_number == Some(12) && r.fields["reason_code"] == json!("closed_not_planned")
        }));
        assert!(anomaly_events.iter().any(|r| {
            r.issue_number == Some(13) && r.fields["reason_code"] == json!("closed_duplicate")
        }));
        assert!(anomaly_events.iter().any(|r| {
            r.issue_number == Some(14) && r.fields["reason_code"] == json!("missing_issue")
        }));
        assert!(anomaly_events.iter().any(|r| {
            r.issue_number == Some(15) && r.fields["reason_code"] == json!("missing_issue")
        }));
        assert!(anomaly_events.iter().any(|r| {
            r.issue_number == Some(16) && r.fields["reason_code"] == json!("not_an_issue")
        }));
        // Normal OPEN prerequisite (#11 -> #102) must NOT emit an anomaly event!
        assert!(!anomaly_events.iter().any(|r| r.issue_number == Some(11)));
    }

    #[tokio::test]
    async fn scan_warnings_identify_only_the_configured_backlog_target() {
        let repo = "example-org/example-repo";
        let doc = parse_backlog_document(
            "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 10 | #10 Missing blocker | `core` | | | #20 |
| 11 | #11 Malformed | `core` | | | TBD |
",
            Some(repo),
        )
        .unwrap();
        let executor = MapExecutor {
            responses: HashMap::new(),
            called_endpoints: Mutex::new(Vec::new()),
        };
        let gh = GhClient::with_executor(executor, None, SecretRedactor::new()).without_sleep();
        for (target, key, number, absent) in [
            (ISSUE_TARGET, "backlog_issue", 1, "project_number"),
            (
                BacklogTarget::ProjectV2 {
                    owner: ProjectOwner::Organization("example-org".into()),
                    number: 9,
                },
                "project_number",
                9,
                "backlog_issue",
            ),
        ] {
            let sink = RecordingSink::new();
            PrerequisiteResolver::new(&gh, repo, &target, &sink, CorrelationContext::default())
                .with_dependency_source(DependencySource::Table)
                .evaluate_backlog(&doc)
                .await
                .unwrap();
            let records = sink.records();
            for event in [
                events::BACKLOG_ROW_MALFORMED,
                events::BACKLOG_PREREQUISITE_ANOMALY,
            ] {
                let record = records.iter().find(|r| r.event == event).unwrap();
                assert_eq!(record.fields[key], number);
                assert!(!record.fields.contains_key(absent));
            }
        }
    }

    struct GraphqlOnlyExecutor {
        response: GhCommandOutput,
        calls: std::sync::Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl GhExecutor for GraphqlOnlyExecutor {
        fn exec(
            &self,
            args: &[String],
            _cwd: Option<&Path>,
            _env_overrides: &[(String, String)],
            _env_removals: &[String],
        ) -> impl std::future::Future<Output = Result<GhCommandOutput, GhError>> + Send {
            assert!(
                args.contains(&"/graphql".to_string()),
                "expected only batched /graphql calls after prefetch_for_backlog, got: {args:?}"
            );
            self.calls.lock().unwrap().push(args.to_vec());
            std::future::ready(Ok(self.response.clone()))
        }
    }

    #[tokio::test]
    async fn prefetch_for_backlog_populates_cache_in_single_graphql_batch() {
        let backlog_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 10 | #10 Ready after completed prereq | `core` | | | #100 |
| 11 | #11 Blocked by open prereq | `core` | | | #101 |
| 12 | #12 Already closed row | `core` | `@agent-alpha` | In progress | #999 |
";
        let repo = "example-org/example-repo";
        let doc = parse_backlog_document(backlog_body, Some(repo)).unwrap();

        let empty_blocked_by = json!({
            "totalCount": 0,
            "pageInfo": { "hasNextPage": false, "endCursor": null },
            "nodes": []
        });
        let graphql_body = json!({
            "data": {
                "repository": {
                    "i10": { "__typename": "Issue", "state": "OPEN", "stateReason": null, "blockedBy": empty_blocked_by },
                    "i11": { "__typename": "Issue", "state": "OPEN", "stateReason": null, "blockedBy": empty_blocked_by },
                    "i12": { "__typename": "Issue", "state": "CLOSED", "stateReason": "COMPLETED", "blockedBy": empty_blocked_by },
                    "i100": { "__typename": "Issue", "state": "CLOSED", "stateReason": "COMPLETED", "blockedBy": empty_blocked_by },
                    "i101": { "__typename": "Issue", "state": "OPEN", "stateReason": null, "blockedBy": empty_blocked_by },
                    "i999": { "__typename": "Issue", "state": "OPEN", "stateReason": null, "blockedBy": empty_blocked_by }
                }
            }
        });
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        let executor = GraphqlOnlyExecutor {
            response: ok_http(&graphql_body.to_string()),
            calls: std::sync::Arc::clone(&calls),
        };
        let gh = GhClient::with_executor(executor, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let corr = CorrelationContext {
            agent: "agent-alpha".to_string(),
            repo: repo.to_string(),
            run_id: "run-batch".to_string(),
            ..Default::default()
        };

        for (source, cached, eligible) in [
            (DependencySource::Merged, 6, vec![10]),
            (DependencySource::Table, 5, vec![10]),
            (DependencySource::Native, 3, vec![10, 11]),
        ] {
            let mut resolver =
                PrerequisiteResolver::new(&gh, repo, &ISSUE_TARGET, &sink, corr.clone())
                    .with_dependency_source(source);
            resolver.prefetch_for_backlog(&doc).await.unwrap();
            assert_eq!(resolver.cached_issue_count(), cached);
            let report = resolver.evaluate_backlog(&doc).await.unwrap();

            assert_eq!(report.eligible_issues, eligible);
            assert_eq!(
                resolver.resolve_issue_state(12).await.unwrap(),
                LiveIssueState::Closed {
                    state_reason: Some(IssueStateReason::Completed),
                }
            );
            let mut batch = calls.lock().unwrap();
            assert_eq!(batch.len(), 1);
            batch.clear();
        }
    }

    #[tokio::test]
    async fn merged_scan_detects_cycle_through_owned_rows_off_table_prerequisite() {
        let repo = "example-org/example-repo";
        let doc = parse_backlog_document(
            "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 10 | #10 Owned | `backlog` | `@agent-alpha` | In progress | #11 |
| 12 | #12 Unclaimed | `backlog` | | Blocked | #10 |
",
            Some(repo),
        )
        .unwrap();
        let empty = json!({
            "totalCount": 0, "pageInfo": { "hasNextPage": false }, "nodes": []
        });
        let body = json!({ "data": { "repository": {
            "i10": { "__typename": "Issue", "state": "OPEN", "blockedBy": empty },
            "i11": { "__typename": "Issue", "state": "OPEN", "blockedBy": {
                "totalCount": 1, "pageInfo": { "hasNextPage": false },
                "nodes": [{ "number": 12, "state": "OPEN", "repository": { "nameWithOwner": repo } }]
            }},
            "i12": { "__typename": "Issue", "state": "OPEN", "blockedBy": empty }
        }}});

        for prefetch in [false, true] {
            let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
            let executor = GraphqlOnlyExecutor {
                response: ok_http(&body.to_string()),
                calls: std::sync::Arc::clone(&calls),
            };
            let gh = GhClient::with_executor(executor, None, SecretRedactor::new()).without_sleep();
            let sink = RecordingSink::new();
            let mut resolver = PrerequisiteResolver::new(
                &gh,
                repo,
                &ISSUE_TARGET,
                &sink,
                CorrelationContext::default(),
            );
            if prefetch {
                resolver.prefetch_for_backlog(&doc).await.unwrap();
            }
            let report = resolver.evaluate_backlog(&doc).await.unwrap();

            assert!(matches!(
                report.blocked_issues.get(&12),
                Some(RowEligibilityStatus::BlockedCycle { anomaly })
                    if anomaly.cycle_path == [10, 11, 12, 10]
            ));
            assert_eq!(report.eligible_issues, Vec::<u64>::new());
            assert!(!report.blocked_issues.contains_key(&10));
            assert_eq!(report.active_owner_count, 1);
            assert!(sink.records().iter().any(|r| {
                r.event == events::BACKLOG_PREREQUISITE_ANOMALY
                    && r.issue_number == Some(12)
                    && r.fields["reason_code"] == json!("cyclic_prerequisite")
                    && r.fields["prerequisite_ref"] == json!("#10")
                    && r.fields["cycle_path"] == json!([10, 11, 12, 10])
            }));
            assert_eq!(calls.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn stage_one_batches_shared_off_table_blockers_and_skips_foreign_edges() {
        let repo = "example-org/example-repo";
        let doc = parse_backlog_document(
            "| # | Work item | Subsystems | Owner | Outcome | Prerequisite |\n\
             |---|---|---|---|---|---|\n\
             | 10 | #10 Candidate | | | Ready | #11 |\n\
             | 20 | #20 Other | | | Ready | None |\n",
            Some(repo),
        )
        .unwrap();
        let issue =
            |state: &str, blockers: &[(u64, &str)]| {
                let nodes: Vec<_> = blockers.iter().map(|(number, name)| {
                json!({
                    "number": number, "state": "CLOSED", "repository": {"nameWithOwner": name}
                })
            }).collect();
                json!({"__typename": "Issue", "state": state, "blockedBy": {
                    "totalCount": nodes.len(), "pageInfo": {"hasNextPage": false}, "nodes": nodes
                }})
            };
        let graph = json!({"data":{"repository":{
            "i10": issue("OPEN", &[]),
            "i11": issue("CLOSED", &[(12, repo), (13, repo)]),
            "i20": issue("OPEN", &[(13, repo), (99, "other-org/repo")]),
            "i12": issue("CLOSED", &[(10, repo)]),
            "i13": issue("CLOSED", &[]),
        }}});
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        let executor = GraphqlOnlyExecutor {
            response: ok_http(&graph.to_string()),
            calls: std::sync::Arc::clone(&calls),
        };
        let gh = GhClient::with_executor(executor, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let mut resolver = PrerequisiteResolver::new(
            &gh,
            repo,
            &ISSUE_TARGET,
            &sink,
            CorrelationContext::default(),
        );
        resolver.prefetch_for_backlog(&doc).await.unwrap();
        let report = resolver.evaluate_backlog(&doc).await.unwrap();
        assert_eq!(report.eligible_issues, [20]);
        assert_eq!(report.cycle_anomalies[&10].cycle_path, [10, 11, 12, 10]);
        assert_eq!(resolver.cached_issue_count(), 5);
        assert_eq!(calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn evaluates_native_blocked_by_strict_satisfaction_cross_repo_and_redacted_fail_closed() {
        let backlog_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 10 | #10 Satisfied local + cross-repo | `backlog` | | Ready | None |
| 11 | #11 Blocked by open local native | `backlog` | | Blocked | None |
| 12 | #12 Blocked by not_planned native | `backlog` | | Blocked | None |
| 13 | #13 Blocked by duplicate native | `backlog` | | Blocked | None |
| 14 | #14 Same-number cross-repo not_planned | `backlog` | | Blocked | None |
| 15 | #15 Redacted private cross-repo | `backlog` | | Blocked | None |
| 16 | #16 Visible open cross-repo | `backlog` | | Blocked | None |
";
        let repo = "example-org/example-repo";
        let doc = parse_backlog_document(backlog_body, Some(repo)).unwrap();

        let mut graphql_body = json!({
            "data": {
                "repository": {
                    "i10": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 2,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 100, "state": "CLOSED", "stateReason": "COMPLETED", "repository": { "nameWithOwner": repo } },
                                { "number": 5, "state": "CLOSED", "stateReason": null, "repository": { "nameWithOwner": "other-org/shared-lib" } }
                            ]
                        }
                    },
                    "i11": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 101, "state": "OPEN", "stateReason": null, "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    },
                    "i12": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 102, "state": "CLOSED", "stateReason": "NOT_PLANNED", "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    },
                    "i13": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 103, "state": "CLOSED", "stateReason": "DUPLICATE", "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    },
                    "i14": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                // Same issue number (#14) in another repo must NOT trigger a local self-cycle!
                                { "number": 14, "state": "CLOSED", "stateReason": "NOT_PLANNED", "repository": { "nameWithOwner": "other-org/shared-lib" } }
                            ]
                        }
                    },
                    "i15": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 2,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 200, "state": "CLOSED", "stateReason": "COMPLETED", "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    },
                    "i16": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 99, "state": "OPEN", "stateReason": null, "repository": { "nameWithOwner": "other-org/shared-lib" } }
                            ]
                        }
                    }
                }
            }
        });

        for number in [100, 101, 102, 103, 200] {
            graphql_body["data"]["repository"][format!("i{number}")] = json!({
                "__typename": "Issue", "state": "OPEN",
                "blockedBy": {"totalCount": 0, "pageInfo": {"hasNextPage": false}, "nodes": []}
            });
        }
        let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
        let executor = GraphqlOnlyExecutor {
            response: ok_http(&graphql_body.to_string()),
            calls: std::sync::Arc::clone(&calls),
        };
        let gh = GhClient::with_executor(executor, None, SecretRedactor::new()).without_sleep();
        let sink = RecordingSink::new();
        let corr = CorrelationContext {
            agent: "agent-alpha".to_string(),
            repo: repo.to_string(),
            run_id: "run-native".to_string(),
            ..Default::default()
        };

        let mut resolver = PrerequisiteResolver::new(&gh, repo, &ISSUE_TARGET, &sink, corr)
            .with_dependency_source(DependencySource::Merged);
        resolver.prefetch_for_backlog(&doc).await.unwrap();
        let report = resolver.evaluate_backlog(&doc).await.unwrap();

        assert_eq!(report.eligible_issues, vec![10]);
        assert!(report.cycle_anomalies.is_empty());
        assert_eq!(
            report.blocked_issues.get(&11),
            Some(&RowEligibilityStatus::BlockedOpen {
                prerequisite: PrerequisiteRef::LocalIssue(101)
            })
        );
        assert_eq!(
            report.blocked_issues.get(&16),
            Some(&RowEligibilityStatus::BlockedOpen {
                prerequisite: PrerequisiteRef::CrossRepoIssue {
                    repo: "other-org/shared-lib".to_string(),
                    number: 99,
                }
            })
        );

        let anomaly_events: Vec<_> = sink
            .records()
            .into_iter()
            .filter(|r| r.event == events::BACKLOG_PREREQUISITE_ANOMALY)
            .collect();
        // #12 (not_planned), #13 (duplicate), #14 (cross-repo not_planned), #15 (inaccessible_cross_repo_blocker)
        assert_eq!(anomaly_events.len(), 4);
        assert!(anomaly_events.iter().any(|r| {
            r.issue_number == Some(12)
                && r.fields["reason_code"] == json!("closed_not_planned")
                && r.fields["source"] == json!("native_blocked_by")
                && r.fields["prerequisite_ref"] == json!("#102")
        }));
        assert!(anomaly_events.iter().any(|r| {
            r.issue_number == Some(13)
                && r.fields["reason_code"] == json!("closed_duplicate")
                && r.fields["source"] == json!("native_blocked_by")
                && r.fields["prerequisite_ref"] == json!("#103")
        }));
        assert!(anomaly_events.iter().any(|r| {
            r.issue_number == Some(14)
                && r.fields["reason_code"] == json!("closed_not_planned")
                && r.fields["source"] == json!("native_blocked_by")
                && r.fields["prerequisite_ref"] == json!("other-org/shared-lib#14")
        }));
        assert!(anomaly_events.iter().any(|r| {
            r.issue_number == Some(15)
                && r.fields["reason_code"] == json!("inaccessible_cross_repo_blocker")
                && r.fields["source"] == json!("native_blocked_by")
                && r.fields["prerequisite_ref"] == json!("inaccessible_cross_repo(1)")
        }));
        // Normal open blockers (#11, #16) must not emit anomaly events.
        assert!(!anomaly_events.iter().any(|r| r.issue_number == Some(11)));
        assert!(!anomaly_events.iter().any(|r| r.issue_number == Some(16)));
        assert_eq!(calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn detects_hybrid_table_and_native_cycles_and_respects_dependency_source_modes() {
        // Hybrid cycle: #10 -> #11 (Markdown table), #11 -> #10 (native blockedBy); #12 -> #10 (table).
        let backlog_body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 10 | #10 Table edge to 11 | `backlog` | | Blocked | #11 |
| 11 | #11 Native edge to 10 | `backlog` | | Blocked | None |
| 12 | #12 Transitive on hybrid cycle | `backlog` | | Blocked | #10 |
";
        let repo = "example-org/example-repo";
        let doc = parse_backlog_document(backlog_body, Some(repo)).unwrap();

        let graphql_body = json!({
            "data": {
                "repository": {
                    "i10": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": { "totalCount": 0, "pageInfo": { "hasNextPage": false, "endCursor": null }, "nodes": [] }
                    },
                    "i11": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": {
                            "totalCount": 1,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                { "number": 10, "state": "OPEN", "stateReason": null, "repository": { "nameWithOwner": repo } }
                            ]
                        }
                    },
                    "i12": {
                        "__typename": "Issue", "state": "OPEN", "stateReason": null,
                        "blockedBy": { "totalCount": 0, "pageInfo": { "hasNextPage": false, "endCursor": null }, "nodes": [] }
                    }
                }
            }
        });

        let corr = CorrelationContext {
            agent: "agent-alpha".to_string(),
            repo: repo.to_string(),
            run_id: "run-hybrid".to_string(),
            ..Default::default()
        };

        // 1. Merged mode: detects hybrid cycle across #10, #11, and transitive dependent #12.
        {
            let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
            let gh = GhClient::with_executor(
                GraphqlOnlyExecutor {
                    response: ok_http(&graphql_body.to_string()),
                    calls,
                },
                None,
                SecretRedactor::new(),
            )
            .without_sleep();
            let sink = RecordingSink::new();
            let mut resolver =
                PrerequisiteResolver::new(&gh, repo, &ISSUE_TARGET, &sink, corr.clone())
                    .with_dependency_source(DependencySource::Merged);
            resolver.prefetch_for_backlog(&doc).await.unwrap();
            let report = resolver.evaluate_backlog(&doc).await.unwrap();

            assert_eq!(report.eligible_issues, Vec::<u64>::new());
            assert_eq!(report.cycle_anomalies.len(), 3);
            assert!(report.cycle_anomalies.contains_key(&10));
            assert!(report.cycle_anomalies.contains_key(&11));
            assert!(report.cycle_anomalies.contains_key(&12));
            let anomalies: Vec<_> = sink
                .records()
                .into_iter()
                .filter(|r| r.event == events::BACKLOG_PREREQUISITE_ANOMALY)
                .collect();
            assert!(anomalies.iter().any(|r| {
                r.issue_number == Some(10)
                    && r.fields["reason_code"] == json!("cyclic_prerequisite")
                    && r.fields["source"] == json!("table")
            }));
            assert!(anomalies.iter().any(|r| {
                r.issue_number == Some(11)
                    && r.fields["reason_code"] == json!("cyclic_prerequisite")
                    && r.fields["source"] == json!("native_blocked_by")
            }));
        }

        // 2. Table mode: ignores native blockedBy on #11, so #11 is eligible and no cycle exists.
        {
            let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
            let gh = GhClient::with_executor(
                GraphqlOnlyExecutor {
                    response: ok_http(&graphql_body.to_string()),
                    calls,
                },
                None,
                SecretRedactor::new(),
            )
            .without_sleep();
            let sink = RecordingSink::new();
            let mut resolver =
                PrerequisiteResolver::new(&gh, repo, &ISSUE_TARGET, &sink, corr.clone())
                    .with_dependency_source(DependencySource::Table);
            resolver.prefetch_for_backlog(&doc).await.unwrap();
            let report = resolver.evaluate_backlog(&doc).await.unwrap();

            assert_eq!(report.eligible_issues, vec![11]);
            assert!(report.cycle_anomalies.is_empty());
        }

        // 3. Native mode: ignores Markdown Prerequisite cells on #10 and #12, so #10 and #12 are
        //    eligible while #11 is blocked only by its open native blocker #10.
        {
            let calls = std::sync::Arc::new(Mutex::new(Vec::new()));
            let gh = GhClient::with_executor(
                GraphqlOnlyExecutor {
                    response: ok_http(&graphql_body.to_string()),
                    calls,
                },
                None,
                SecretRedactor::new(),
            )
            .without_sleep();
            let sink = RecordingSink::new();
            let mut resolver = PrerequisiteResolver::new(&gh, repo, &ISSUE_TARGET, &sink, corr)
                .with_dependency_source(DependencySource::Native);
            resolver.prefetch_for_backlog(&doc).await.unwrap();
            let report = resolver.evaluate_backlog(&doc).await.unwrap();

            assert_eq!(report.eligible_issues, vec![10, 12]);
            assert!(report.cycle_anomalies.is_empty());
            assert_eq!(
                report.blocked_issues.get(&11),
                Some(&RowEligibilityStatus::BlockedOpen {
                    prerequisite: PrerequisiteRef::LocalIssue(10)
                })
            );
        }
    }
}
