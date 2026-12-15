use fabrica_core::telemetry_api::{
    BaselineSourceFilter, CiBaselinesResponse, CommandBaselinesResponse, ExecutionBaselineRecord,
    TEST_VALIDITY_SOURCE, TelemetryStore, TelemetryStoreError, TimeRangeQuery,
    compute_ci_baselines, compute_command_baselines,
};
pub use fabrica_core::telemetry_api::{
    compute_host_profile_hash, project_execution_baseline, project_execution_baselines,
};
use std::sync::Arc;

/// Default maximum number of recent samples returned per baseline group.
pub const DEFAULT_MAX_RECENT_SAMPLES: usize = 20;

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

        let raw = self
            .store
            .query_execution_baselines(Some(BaselineSourceFilter::CommandFamily), range)
            .await?;
        let filtered: Vec<ExecutionBaselineRecord> = raw
            .into_iter()
            .filter(|rec| rec.source != TEST_VALIDITY_SOURCE)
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
            .query_execution_baselines(Some(BaselineSourceFilter::Exact(source)), range)
            .await?;
        let filtered: Vec<ExecutionBaselineRecord> = raw
            .into_iter()
            .filter(|rec| rec.source != TEST_VALIDITY_SOURCE)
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
    use fabrica_core::telemetry::{HostProfile, event_fields};
    use fabrica_core::telemetry_api::IngestEventsRequest;
    use serde_json::json;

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

    #[tokio::test]
    async fn excludes_test_validity_events_on_ingest_and_defensively_on_query() {
        let store = Arc::new(InMemoryTelemetryStore::new());
        let ingestion = TelemetryIngestionService::new(store.clone());
        let baselines = BaselineProjectorService::new(store.clone());

        let host = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        };

        let gate_ev = sample_command_event(
            "cmd-gate",
            "octo/demo",
            "cmd:cargo-test",
            "warm",
            &host,
            "pr",
            2_500,
            0,
            dt("2026-12-11T10:00:00Z"),
        );

        let mut tv_ev = sample_command_event(
            "cmd-tv-ingested",
            "octo/demo",
            "cmd:cargo-test",
            "warm",
            &host,
            "pr",
            9_999,
            0,
            dt("2026-12-11T10:01:00Z"),
        );
        tv_ev
            .fields
            .insert(event_fields::SOURCE.to_string(), json!("test_validity"));

        ingestion
            .ingest_events(IngestEventsRequest {
                events: vec![gate_ev, tv_ev],
            })
            .await
            .unwrap();

        // Ingested test_validity event must never be persisted to execution_baselines.
        let stored_rows = store
            .query_execution_baselines(None, &TimeRangeQuery::default())
            .await
            .unwrap();
        assert_eq!(stored_rows.len(), 1);
        assert_eq!(stored_rows[0].event_id, "cmd-gate");

        // Even if a pre-existing/legacy test_validity row exists in storage, query_command_baselines excludes it.
        let legacy_tv = ExecutionBaselineRecord {
            event_id: "cmd-tv-legacy".to_string(),
            repo: "octo/demo".to_string(),
            agent: "octo-agent-alejandro[bot]".to_string(),
            source: TEST_VALIDITY_SOURCE.to_string(),
            category: Some("test".to_string()),
            command_fingerprint: Some("cmd:cargo-test".to_string()),
            check_name: None,
            cache_state: Some("warm".to_string()),
            host_profile_hash: Some(compute_host_profile_hash(&host)),
            runner_label: None,
            branch_context: Some("pr".to_string()),
            base_sha: None,
            head_sha: Some("abc123".to_string()),
            merge_commit_sha: None,
            duration_ms: 88_000,
            exit_code: Some(0),
            conclusion: Some("passed".to_string()),
            ts: dt("2026-12-11T10:02:00Z"),
        };
        store
            .insert_execution_baselines(&[legacy_tv])
            .await
            .unwrap();

        let cmd_resp = baselines
            .query_command_baselines(
                &TimeRangeQuery::default(),
                &CommandBaselineFilter::default(),
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(cmd_resp.groups.len(), 1);
        assert_eq!(cmd_resp.groups[0].distribution.count, 1);
        assert_eq!(cmd_resp.groups[0].distribution.p50_ms, Some(2_500.0));
    }

    #[tokio::test]
    async fn query_baselines_pushes_source_filter_down_to_store() {
        use fabrica_core::telemetry_api::{
            AgentFleetStateRecord, AgentIssueRole, BoxFuture, EventWorkItemFilter,
            EventsPageResponse, IngestEventsOutcome, IssueLifecycleKey, IssueLifecycleMap,
            IssueLifecycleSummary, IssueParticipantRecord, IssuesListResponse, IssuesQuery,
            PaginationQuery, StoredGitHubTimelineEvent, StoredTelemetryEvent,
        };
        use std::sync::Mutex;

        #[derive(Debug, Clone, PartialEq, Eq)]
        enum RecordedFilter {
            None,
            Exact(String),
            CommandFamily,
            CiFamily,
        }

        struct RecordingBaselineStore {
            inner: InMemoryTelemetryStore,
            filters: Mutex<Vec<RecordedFilter>>,
        }

        impl TelemetryStore for RecordingBaselineStore {
            fn backend_name(&self) -> &'static str {
                self.inner.backend_name()
            }

            fn schema_version(&self) -> BoxFuture<'_, Result<u32, TelemetryStoreError>> {
                self.inner.schema_version()
            }

            fn ingest_events<'a>(
                &'a self,
                events: &'a [fabrica_core::telemetry::LogRecord],
            ) -> BoxFuture<'a, Result<IngestEventsOutcome, TelemetryStoreError>> {
                self.inner.ingest_events(events)
            }

            fn ingest_metrics<'a>(
                &'a self,
                metrics: &'a [fabrica_core::telemetry::MetricRecord],
            ) -> BoxFuture<
                'a,
                Result<fabrica_core::telemetry_api::IngestResponse, TelemetryStoreError>,
            > {
                self.inner.ingest_metrics(metrics)
            }

            fn get_fleet_state<'a>(
                &'a self,
                repo: &'a str,
                agent: &'a str,
            ) -> BoxFuture<'a, Result<Option<AgentFleetStateRecord>, TelemetryStoreError>>
            {
                self.inner.get_fleet_state(repo, agent)
            }

            fn upsert_fleet_state<'a>(
                &'a self,
                record: &'a AgentFleetStateRecord,
            ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
                self.inner.upsert_fleet_state(record)
            }

            fn list_fleet_agents<'a>(
                &'a self,
                repo: Option<&'a str>,
                agent: Option<&'a str>,
            ) -> BoxFuture<'a, Result<Vec<AgentFleetStateRecord>, TelemetryStoreError>>
            {
                self.inner.list_fleet_agents(repo, agent)
            }

            fn list_events_after_seq<'a>(
                &'a self,
                repo: Option<&'a str>,
                agent: Option<&'a str>,
                after_seq: i64,
                limit: usize,
            ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
                self.inner
                    .list_events_after_seq(repo, agent, after_seq, limit)
            }

            fn latest_event_seq(&self) -> BoxFuture<'_, Result<i64, TelemetryStoreError>> {
                self.inner.latest_event_seq()
            }

            fn list_agent_events<'a>(
                &'a self,
                query: &'a TimeRangeQuery,
                pagination: &'a PaginationQuery,
            ) -> BoxFuture<'a, Result<EventsPageResponse, TelemetryStoreError>> {
                self.inner.list_agent_events(query, pagination)
            }

            fn get_issue_events<'a>(
                &'a self,
                repo: &'a str,
                issue_trace_id: &'a str,
            ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
                self.inner.get_issue_events(repo, issue_trace_id)
            }

            fn get_issue_github_timeline<'a>(
                &'a self,
                repo: &'a str,
                issue_number: u64,
            ) -> BoxFuture<'a, Result<Vec<StoredGitHubTimelineEvent>, TelemetryStoreError>>
            {
                self.inner.get_issue_github_timeline(repo, issue_number)
            }

            fn get_issue_lifecycle<'a>(
                &'a self,
                repo: &'a str,
                issue_number: u64,
            ) -> BoxFuture<'a, Result<Option<IssueLifecycleSummary>, TelemetryStoreError>>
            {
                self.inner.get_issue_lifecycle(repo, issue_number)
            }

            fn get_issue_lifecycles_batch<'a>(
                &'a self,
                keys: &'a [IssueLifecycleKey],
            ) -> BoxFuture<'a, Result<IssueLifecycleMap, TelemetryStoreError>> {
                self.inner.get_issue_lifecycles_batch(keys)
            }

            fn list_issue_lifecycles<'a>(
                &'a self,
                query: &'a IssuesQuery,
                pagination: &'a PaginationQuery,
            ) -> BoxFuture<'a, Result<IssuesListResponse, TelemetryStoreError>> {
                self.inner.list_issue_lifecycles(query, pagination)
            }

            fn list_merged_issue_throughput_records<'a>(
                &'a self,
                repo: Option<&'a str>,
                agent: Option<&'a str>,
                workflow: Option<&'a fabrica_core::telemetry::WorkflowId>,
                from: chrono::DateTime<chrono::Utc>,
                to: chrono::DateTime<chrono::Utc>,
            ) -> BoxFuture<
                'a,
                Result<
                    Vec<fabrica_core::telemetry_api::MergedIssueThroughputRecord>,
                    TelemetryStoreError,
                >,
            > {
                self.inner
                    .list_merged_issue_throughput_records(repo, agent, workflow, from, to)
            }

            fn list_known_repos(&self) -> BoxFuture<'_, Result<Vec<String>, TelemetryStoreError>> {
                self.inner.list_known_repos()
            }

            fn upsert_issue_lifecycle<'a>(
                &'a self,
                summary: &'a IssueLifecycleSummary,
            ) -> BoxFuture<'a, Result<(), TelemetryStoreError>> {
                self.inner.upsert_issue_lifecycle(summary)
            }

            fn delete_issue_lifecycle<'a>(
                &'a self,
                repo: &'a str,
                issue_number: u64,
            ) -> BoxFuture<'a, Result<bool, TelemetryStoreError>> {
                self.inner.delete_issue_lifecycle(repo, issue_number)
            }

            fn upsert_issue_participants<'a>(
                &'a self,
                participants: &'a [IssueParticipantRecord],
            ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
                self.inner.upsert_issue_participants(participants)
            }

            fn list_issue_participants<'a>(
                &'a self,
                query: &'a TimeRangeQuery,
                role: Option<AgentIssueRole>,
            ) -> BoxFuture<'a, Result<Vec<IssueParticipantRecord>, TelemetryStoreError>>
            {
                self.inner.list_issue_participants(query, role)
            }

            fn insert_execution_baselines<'a>(
                &'a self,
                baselines: &'a [ExecutionBaselineRecord],
            ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
                self.inner.insert_execution_baselines(baselines)
            }

            fn query_execution_baselines<'a>(
                &'a self,
                source: Option<BaselineSourceFilter<'a>>,
                query: &'a TimeRangeQuery,
            ) -> BoxFuture<'a, Result<Vec<ExecutionBaselineRecord>, TelemetryStoreError>>
            {
                let recorded = match source {
                    None => RecordedFilter::None,
                    Some(BaselineSourceFilter::Exact(s)) => RecordedFilter::Exact(s.to_string()),
                    Some(BaselineSourceFilter::CommandFamily) => RecordedFilter::CommandFamily,
                    Some(BaselineSourceFilter::CiFamily) => RecordedFilter::CiFamily,
                };
                self.filters.lock().unwrap().push(recorded);
                self.inner.query_execution_baselines(source, query)
            }

            fn list_events_by_names<'a>(
                &'a self,
                event_names: &'a [&'a str],
                query: &'a TimeRangeQuery,
            ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
                self.inner.list_events_by_names(event_names, query)
            }

            fn list_events_for_work_items<'a>(
                &'a self,
                event_names: &'a [&'a str],
                work_items: &'a [EventWorkItemFilter],
                to: Option<chrono::DateTime<chrono::Utc>>,
            ) -> BoxFuture<'a, Result<Vec<StoredTelemetryEvent>, TelemetryStoreError>> {
                self.inner
                    .list_events_for_work_items(event_names, work_items, to)
            }

            fn upsert_github_timeline_events<'a>(
                &'a self,
                events: &'a [StoredGitHubTimelineEvent],
            ) -> BoxFuture<'a, Result<usize, TelemetryStoreError>> {
                self.inner.upsert_github_timeline_events(events)
            }
        }

        let store = Arc::new(RecordingBaselineStore {
            inner: InMemoryTelemetryStore::new(),
            filters: Mutex::new(Vec::new()),
        });
        let ingestion = TelemetryIngestionService::new(store.clone());
        let baselines = BaselineProjectorService::new(store.clone());

        let host = HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        };

        let mut default_cmd = sample_command_event(
            "cmd-default",
            "octo/demo",
            "cmd:check",
            "warm",
            &host,
            "pr",
            1_000,
            0,
            dt("2026-12-11T10:00:00Z"),
        );
        default_cmd.fields.remove(event_fields::SOURCE);

        let gate_cmd = sample_command_event(
            "cmd-gate",
            "octo/demo",
            "cmd:check",
            "warm",
            &host,
            "pr",
            2_000,
            0,
            dt("2026-12-11T10:01:00Z"),
        );

        let mut tool_cmd = sample_command_event(
            "cmd-tool",
            "octo/demo",
            "cmd:check",
            "warm",
            &host,
            "pr",
            3_000,
            0,
            dt("2026-12-11T10:02:00Z"),
        );
        tool_cmd
            .fields
            .insert(event_fields::SOURCE.to_string(), json!("copilot_tool"));

        let ci_check = sample_ci_check_event(
            "ci-check-1",
            "octo/demo",
            "rust-test",
            "ubuntu-latest",
            "pr",
            "success",
            15_000,
            dt("2026-12-11T10:03:00Z"),
        );
        let ci_run = sample_ci_run_event(
            "ci-run-1",
            "octo/demo",
            "pr",
            "success",
            30_000,
            dt("2026-12-11T10:04:00Z"),
        );

        ingestion
            .ingest_events(IngestEventsRequest {
                events: vec![default_cmd, gate_cmd, tool_cmd, ci_check, ci_run],
            })
            .await
            .unwrap();

        let cmd_resp = baselines
            .query_command_baselines(
                &TimeRangeQuery::default(),
                &CommandBaselineFilter::default(),
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(cmd_resp.groups.len(), 1);
        assert_eq!(cmd_resp.groups[0].distribution.count, 3);

        let ci_default_resp = baselines
            .query_ci_baselines(
                &TimeRangeQuery::default(),
                &CiBaselineFilter::default(),
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(ci_default_resp.groups.len(), 1);
        assert_eq!(ci_default_resp.groups[0].check_name, "rust-test");

        let ci_run_resp = baselines
            .query_ci_baselines(
                &TimeRangeQuery::default(),
                &CiBaselineFilter {
                    source: Some("ci_run".to_string()),
                    ..Default::default()
                },
                DEFAULT_MAX_RECENT_SAMPLES,
            )
            .await
            .unwrap();
        assert_eq!(ci_run_resp.groups.len(), 1);
        assert_eq!(ci_run_resp.groups[0].check_name, "ci_run");

        assert_eq!(
            *store.filters.lock().unwrap(),
            vec![
                RecordedFilter::CommandFamily,
                RecordedFilter::Exact("ci_check".to_string()),
                RecordedFilter::Exact("ci_run".to_string()),
            ]
        );
    }
}
