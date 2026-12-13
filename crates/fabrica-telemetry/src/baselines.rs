use fabrica_core::telemetry::{HostProfile, LogRecord, event_fields, events, sha256_hex};
use fabrica_core::telemetry_api::{
    CiBaselinesResponse, CommandBaselinesResponse, ExecutionBaselineRecord, TelemetryStore,
    TelemetryStoreError, TimeRangeQuery, compute_ci_baselines, compute_command_baselines,
};
use serde_json::Value;
use std::sync::Arc;

/// Default maximum number of recent samples returned per baseline group.
pub const DEFAULT_MAX_RECENT_SAMPLES: usize = 20;

/// Computes a deterministic `host:<16-hex>` comparability key for a [`HostProfile`].
pub fn compute_host_profile_hash(profile: &HostProfile) -> String {
    let canonical = format!(
        "{}|{}|{}|{}",
        profile.os.trim().to_ascii_lowercase(),
        profile.arch.trim().to_ascii_lowercase(),
        profile.cpu_count,
        profile.containerized
    );
    let digest = sha256_hex(canonical.as_bytes());
    format!("host:{}", &digest[..16])
}

/// Projects a [`LogRecord`] (`command.completed`, `ci.check.completed`, or `ci.run.completed`)
/// into a normalized [`ExecutionBaselineRecord`] for rolling baseline storage and queries.
///
/// For `ci.run.completed` (`source = "ci_run"`), [`ExecutionBaselineRecord::duration_ms`] records
/// aggregate CI wall-clock wait time (`wait_ms`, falling back to `duration_ms` when `wait_ms` is
/// absent) rather than individual check execution time.
pub fn project_execution_baseline(record: &LogRecord) -> Option<ExecutionBaselineRecord> {
    if record.repo.trim().is_empty() || record.event_id.trim().is_empty() {
        return None;
    }

    match record.event.as_str() {
        events::COMMAND_COMPLETED => project_command_completed(record),
        events::CI_CHECK_COMPLETED => project_ci_check_completed(record),
        events::CI_RUN_COMPLETED => project_ci_run_completed(record),
        _ => None,
    }
}

/// Projects a slice of [`LogRecord`] events into normalized [`ExecutionBaselineRecord`] rows.
pub fn project_execution_baselines(records: &[LogRecord]) -> Vec<ExecutionBaselineRecord> {
    records
        .iter()
        .filter_map(project_execution_baseline)
        .collect()
}

fn project_command_completed(record: &LogRecord) -> Option<ExecutionBaselineRecord> {
    let duration_ms = record
        .fields
        .get(event_fields::DURATION_MS)
        .and_then(Value::as_u64)?;

    let source = record
        .fields
        .get(event_fields::SOURCE)
        .and_then(Value::as_str)
        .unwrap_or("command")
        .to_string();

    let category = record
        .fields
        .get("category")
        .and_then(Value::as_str)
        .map(String::from);

    let command_fingerprint = record
        .fields
        .get("command_fingerprint")
        .and_then(Value::as_str)
        .map(String::from);

    let cache_state = record
        .fields
        .get("cache_state")
        .and_then(Value::as_str)
        .map(String::from);

    let host_profile_hash = record
        .fields
        .get("host_profile_hash")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| {
            record
                .fields
                .get("host_profile")
                .and_then(|v| serde_json::from_value::<HostProfile>(v.clone()).ok())
                .map(|p| compute_host_profile_hash(&p))
        });

    let branch_context = record
        .fields
        .get("branch_context")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| {
            if record.merge_commit_sha.is_some() {
                Some("main".to_string())
            } else if record.pr_number.is_some() {
                Some("pr".to_string())
            } else {
                None
            }
        });

    let exit_code = record
        .fields
        .get("exit_code")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok());

    let conclusion = record
        .fields
        .get("conclusion")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| {
            record
                .fields
                .get("passed")
                .and_then(Value::as_bool)
                .map(|passed| if passed { "passed" } else { "failed" }.to_string())
        });

    Some(ExecutionBaselineRecord {
        event_id: record.event_id.clone(),
        repo: record.repo.clone(),
        source,
        category,
        command_fingerprint,
        check_name: None,
        cache_state,
        host_profile_hash,
        runner_label: None,
        branch_context,
        base_sha: record.base_sha.clone(),
        head_sha: record.head_sha.clone(),
        merge_commit_sha: record.merge_commit_sha.clone(),
        duration_ms,
        exit_code,
        conclusion,
        ts: record.ts,
    })
}

fn project_ci_check_completed(record: &LogRecord) -> Option<ExecutionBaselineRecord> {
    let duration_ms = record
        .fields
        .get(event_fields::DURATION_MS)
        .and_then(Value::as_u64)?;

    let check_name = record
        .fields
        .get("check_name")
        .and_then(Value::as_str)
        .map(String::from)?;

    let runner_label = record
        .fields
        .get("runner_label")
        .and_then(Value::as_str)
        .map(String::from);

    let branch_context = record
        .fields
        .get("branch_context")
        .and_then(Value::as_str)
        .map(String::from);

    let conclusion = record
        .fields
        .get("conclusion")
        .and_then(Value::as_str)
        .map(String::from);

    Some(ExecutionBaselineRecord {
        event_id: record.event_id.clone(),
        repo: record.repo.clone(),
        source: "ci_check".to_string(),
        category: Some("ci".to_string()),
        command_fingerprint: None,
        check_name: Some(check_name),
        cache_state: None,
        host_profile_hash: None,
        runner_label,
        branch_context,
        base_sha: record.base_sha.clone(),
        head_sha: record.head_sha.clone(),
        merge_commit_sha: record.merge_commit_sha.clone(),
        duration_ms,
        exit_code: None,
        conclusion,
        ts: record.ts,
    })
}

fn project_ci_run_completed(record: &LogRecord) -> Option<ExecutionBaselineRecord> {
    let duration_ms = record
        .fields
        .get(event_fields::WAIT_MS)
        .or_else(|| record.fields.get(event_fields::DURATION_MS))
        .and_then(Value::as_u64)?;

    let check_name = record
        .fields
        .get("check_name")
        .or_else(|| record.fields.get("workflow_name"))
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| Some("ci_run".to_string()));

    let runner_label = record
        .fields
        .get("runner_label")
        .and_then(Value::as_str)
        .map(String::from);

    let branch_context = record
        .fields
        .get("branch_context")
        .and_then(Value::as_str)
        .map(String::from);

    let conclusion = record
        .fields
        .get("outcome")
        .or_else(|| record.fields.get("conclusion"))
        .and_then(Value::as_str)
        .map(String::from);

    Some(ExecutionBaselineRecord {
        event_id: record.event_id.clone(),
        repo: record.repo.clone(),
        source: "ci_run".to_string(),
        category: Some("ci".to_string()),
        command_fingerprint: None,
        check_name,
        cache_state: None,
        host_profile_hash: None,
        runner_label,
        branch_context,
        base_sha: record.base_sha.clone(),
        head_sha: record.head_sha.clone(),
        merge_commit_sha: record.merge_commit_sha.clone(),
        duration_ms,
        exit_code: None,
        conclusion,
        ts: record.ts,
    })
}

/// Optional dimension filters for rolling command baseline queries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandBaselineFilter {
    pub command_fingerprint: Option<String>,
    pub host_profile_hash: Option<String>,
    pub cache_state: Option<String>,
    pub branch_context: Option<String>,
}

/// Optional dimension filters for rolling CI baseline queries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CiBaselineFilter {
    pub check_name: Option<String>,
    pub runner_label: Option<String>,
    pub branch_context: Option<String>,
    pub source: Option<String>,
}

/// Rolling execution baseline query service backed by [`TelemetryStore`].
#[derive(Clone)]
pub struct BaselineProjectorService<S: TelemetryStore + ?Sized> {
    store: Arc<S>,
}

impl<S: TelemetryStore + ?Sized> BaselineProjectorService<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self { store }
    }

    /// Queries persisted command baselines grouped by
    /// `(repo, command_fingerprint, cache_state, host_profile_hash, branch_context)`.
    pub async fn query_command_baselines(
        &self,
        range: &TimeRangeQuery,
        filter: &CommandBaselineFilter,
        max_recent_samples: usize,
    ) -> Result<CommandBaselinesResponse, TelemetryStoreError> {
        if let (Some(from), Some(to)) = (range.from, range.to)
            && from > to
        {
            return Err(TelemetryStoreError::Validation(
                "`from` must not be later than `to`".to_string(),
            ));
        }

        let raw = self.store.query_execution_baselines(None, range).await?;
        let filtered: Vec<ExecutionBaselineRecord> = raw
            .into_iter()
            .filter(|rec| rec.command_fingerprint.is_some())
            .filter(|rec| {
                filter
                    .command_fingerprint
                    .as_deref()
                    .is_none_or(|fp| rec.command_fingerprint.as_deref() == Some(fp))
            })
            .filter(|rec| {
                filter
                    .host_profile_hash
                    .as_deref()
                    .is_none_or(|hp| rec.host_profile_hash.as_deref() == Some(hp))
            })
            .filter(|rec| {
                filter
                    .cache_state
                    .as_deref()
                    .is_none_or(|cs| rec.cache_state.as_deref() == Some(cs))
            })
            .filter(|rec| {
                filter
                    .branch_context
                    .as_deref()
                    .is_none_or(|bc| rec.branch_context.as_deref() == Some(bc))
            })
            .collect();

        Ok(CommandBaselinesResponse {
            groups: compute_command_baselines(&filtered, max_recent_samples),
        })
    }

    /// Queries persisted CI baselines grouped by `(repo, check_name, runner_label, branch_context)`.
    ///
    /// Defaults to `source = "ci_check"` (per-check execution duration) so aggregate CI wait-time
    /// rows (`source = "ci_run"`) are excluded unless explicitly requested via `filter.source`.
    /// When querying `source = "ci_run"`, reported `duration_ms` values represent aggregate CI
    /// wall-clock wait time (`wait_ms`, falling back to `duration_ms` when `wait_ms` is absent)
    /// rather than individual check execution time.
    pub async fn query_ci_baselines(
        &self,
        range: &TimeRangeQuery,
        filter: &CiBaselineFilter,
        max_recent_samples: usize,
    ) -> Result<CiBaselinesResponse, TelemetryStoreError> {
        if let (Some(from), Some(to)) = (range.from, range.to)
            && from > to
        {
            return Err(TelemetryStoreError::Validation(
                "`from` must not be later than `to`".to_string(),
            ));
        }

        let source = filter.source.as_deref().unwrap_or("ci_check");
        let raw = self
            .store
            .query_execution_baselines(Some(source), range)
            .await?;
        let filtered: Vec<ExecutionBaselineRecord> = raw
            .into_iter()
            .filter(|rec| rec.source == source)
            .filter(|rec| rec.check_name.is_some())
            .filter(|rec| {
                filter
                    .check_name
                    .as_deref()
                    .is_none_or(|cn| rec.check_name.as_deref() == Some(cn))
            })
            .filter(|rec| {
                filter
                    .runner_label
                    .as_deref()
                    .is_none_or(|rl| rec.runner_label.as_deref() == Some(rl))
            })
            .filter(|rec| {
                filter
                    .branch_context
                    .as_deref()
                    .is_none_or(|bc| rec.branch_context.as_deref() == Some(bc))
            })
            .collect();

        Ok(CiBaselinesResponse {
            groups: compute_ci_baselines(&filtered, max_recent_samples),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingestion::TelemetryIngestionService;
    use crate::test_support::{
        InMemoryTelemetryStore, dt, sample_ci_check_event, sample_ci_run_event,
        sample_command_event,
    };
    use fabrica_core::telemetry_api::IngestEventsRequest;

    #[test]
    fn host_profile_hash_is_deterministic_and_distinguishes_environments() {
        let linux_4 = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        };
        let linux_4_upper = HostProfile {
            os: "Linux".to_string(),
            arch: "X86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        };
        let mac_8 = HostProfile {
            os: "macos".to_string(),
            arch: "aarch64".to_string(),
            cpu_count: 8,
            containerized: false,
        };

        assert_eq!(
            compute_host_profile_hash(&linux_4),
            compute_host_profile_hash(&linux_4_upper)
        );
        assert_ne!(
            compute_host_profile_hash(&linux_4),
            compute_host_profile_hash(&mac_8)
        );
    }

    #[tokio::test]
    async fn projects_and_queries_command_and_ci_baselines() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(store.clone());
        let baselines = BaselineProjectorService::new(store);

        let host_a = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        };
        let host_b = HostProfile {
            os: "macos".to_string(),
            arch: "aarch64".to_string(),
            cpu_count: 8,
            containerized: false,
        };

        let events = vec![
            sample_command_event(
                "cmd-1",
                "octo/demo",
                "cmd:aaa111",
                "warm",
                &host_a,
                "pr",
                1_000,
                0,
                dt("2026-12-11T10:00:00Z"),
            ),
            sample_command_event(
                "cmd-2",
                "octo/demo",
                "cmd:aaa111",
                "warm",
                &host_a,
                "pr",
                3_000,
                0,
                dt("2026-12-11T10:05:00Z"),
            ),
            sample_command_event(
                "cmd-3",
                "octo/demo",
                "cmd:aaa111",
                "warm",
                &host_b,
                "pr",
                500,
                0,
                dt("2026-12-11T10:10:00Z"),
            ),
            sample_ci_check_event(
                "ci-1",
                "octo/demo",
                "rust-test",
                "ubuntu-latest",
                "pr",
                "success",
                20_000,
                dt("2026-12-11T10:02:00Z"),
            ),
            sample_ci_check_event(
                "ci-2",
                "octo/demo",
                "rust-test",
                "ubuntu-latest",
                "main",
                "success",
                18_000,
                dt("2026-12-11T10:20:00Z"),
            ),
            sample_ci_run_event(
                "cirun-1",
                "octo/demo",
                "pr",
                "success",
                45_000,
                dt("2026-12-11T10:03:00Z"),
            ),
        ];

        ingestion
            .ingest_events(IngestEventsRequest { events })
            .await
            .unwrap();

        let range = TimeRangeQuery {
            repo: Some("octo/demo".to_string()),
            ..Default::default()
        };

        // Command baselines split by host_profile_hash
        let cmd_resp = baselines
            .query_command_baselines(
                &range,
                &CommandBaselineFilter {
                    command_fingerprint: Some("cmd:aaa111".to_string()),
                    ..Default::default()
                },
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(cmd_resp.groups.len(), 2);

        let host_a_hash = compute_host_profile_hash(&host_a);
        let group_a = cmd_resp
            .groups
            .iter()
            .find(|g| g.host_profile_hash == host_a_hash)
            .unwrap();
        assert_eq!(group_a.distribution.count, 2);
        assert_eq!(group_a.distribution.mean_ms, Some(2_000.0));
        assert_eq!(group_a.recent_samples.len(), 2);
        assert_eq!(group_a.recent_samples[0].duration_ms, 3_000);

        // Default CI baseline query excludes ci_run wait-time rows and returns only ci_check groups
        let default_ci_resp = baselines
            .query_ci_baselines(
                &range,
                &CiBaselineFilter::default(),
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(default_ci_resp.groups.len(), 2);
        assert!(
            default_ci_resp
                .groups
                .iter()
                .all(|g| g.check_name == "rust-test")
        );
        assert!(
            default_ci_resp
                .groups
                .iter()
                .any(|g| g.branch_context == "pr" && g.distribution.p50_ms == Some(20_000.0))
        );
        assert!(
            default_ci_resp
                .groups
                .iter()
                .any(|g| g.branch_context == "main" && g.distribution.p50_ms == Some(18_000.0))
        );

        // Explicit source = "ci_run" returns CI run wait-time baselines
        let ci_run_resp = baselines
            .query_ci_baselines(
                &range,
                &CiBaselineFilter {
                    source: Some("ci_run".to_string()),
                    ..Default::default()
                },
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(ci_run_resp.groups.len(), 1);
        assert_eq!(ci_run_resp.groups[0].repo, "octo/demo");
        assert_eq!(ci_run_resp.groups[0].check_name, "ci_run");
        assert_eq!(ci_run_resp.groups[0].distribution.p50_ms, Some(45_000.0));
    }

    #[tokio::test]
    async fn all_repos_baseline_queries_keep_distinct_repos_separate() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(store.clone());
        let baselines = BaselineProjectorService::new(store);

        let host = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        };

        let events = vec![
            sample_command_event(
                "cmd-alpha",
                "octo/alpha",
                "cmd:shared",
                "warm",
                &host,
                "pr",
                1_000,
                0,
                dt("2026-12-11T10:00:00Z"),
            ),
            sample_command_event(
                "cmd-beta",
                "octo/beta",
                "cmd:shared",
                "warm",
                &host,
                "pr",
                5_000,
                0,
                dt("2026-12-11T10:05:00Z"),
            ),
            sample_ci_check_event(
                "ci-alpha",
                "octo/alpha",
                "rust-test",
                "ubuntu-latest",
                "pr",
                "success",
                10_000,
                dt("2026-12-11T10:01:00Z"),
            ),
            sample_ci_check_event(
                "ci-beta",
                "octo/beta",
                "rust-test",
                "ubuntu-latest",
                "pr",
                "success",
                40_000,
                dt("2026-12-11T10:06:00Z"),
            ),
        ];

        ingestion
            .ingest_events(IngestEventsRequest { events })
            .await
            .unwrap();

        let all_repos = TimeRangeQuery::default();

        let cmd_resp = baselines
            .query_command_baselines(
                &all_repos,
                &CommandBaselineFilter::default(),
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(cmd_resp.groups.len(), 2);
        assert_eq!(cmd_resp.groups[0].repo, "octo/alpha");
        assert_eq!(cmd_resp.groups[0].distribution.p50_ms, Some(1_000.0));
        assert_eq!(cmd_resp.groups[1].repo, "octo/beta");
        assert_eq!(cmd_resp.groups[1].distribution.p50_ms, Some(5_000.0));

        let ci_resp = baselines
            .query_ci_baselines(
                &all_repos,
                &CiBaselineFilter::default(),
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(ci_resp.groups.len(), 2);
        assert_eq!(ci_resp.groups[0].repo, "octo/alpha");
        assert_eq!(ci_resp.groups[0].distribution.p50_ms, Some(10_000.0));
        assert_eq!(ci_resp.groups[1].repo, "octo/beta");
        assert_eq!(ci_resp.groups[1].distribution.p50_ms, Some(40_000.0));
    }

    #[tokio::test]
    async fn baseline_queries_filter_by_agent_and_reject_inverted_windows() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(store.clone());
        let baselines = BaselineProjectorService::new(store);

        let host = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        };

        let mut cmd_a = sample_command_event(
            "cmd-a",
            "octo/demo",
            "cmd:test",
            "warm",
            &host,
            "pr",
            1_200,
            0,
            dt("2026-12-11T10:00:00Z"),
        );
        cmd_a.agent = "agent-a[bot]".to_string();

        let mut cmd_b = sample_command_event(
            "cmd-b",
            "octo/demo",
            "cmd:test",
            "warm",
            &host,
            "pr",
            4_800,
            0,
            dt("2026-12-11T10:05:00Z"),
        );
        cmd_b.agent = "agent-b[bot]".to_string();

        ingestion
            .ingest_events(IngestEventsRequest {
                events: vec![cmd_a, cmd_b],
            })
            .await
            .unwrap();

        let agent_a_resp = baselines
            .query_command_baselines(
                &TimeRangeQuery {
                    agent: Some("agent-a[bot]".to_string()),
                    ..Default::default()
                },
                &CommandBaselineFilter::default(),
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(agent_a_resp.groups.len(), 1);
        assert_eq!(agent_a_resp.groups[0].distribution.count, 1);
        assert_eq!(agent_a_resp.groups[0].distribution.p50_ms, Some(1_200.0));

        let inverted = TimeRangeQuery {
            from: Some(dt("2026-12-12T00:00:00Z")),
            to: Some(dt("2026-12-11T00:00:00Z")),
            ..Default::default()
        };
        assert!(matches!(
            baselines
                .query_command_baselines(&inverted, &CommandBaselineFilter::default(), 20)
                .await
                .unwrap_err(),
            TelemetryStoreError::Validation(_)
        ));
        assert!(matches!(
            baselines
                .query_ci_baselines(&inverted, &CiBaselineFilter::default(), 20)
                .await
                .unwrap_err(),
            TelemetryStoreError::Validation(_)
        ));
    }
}
