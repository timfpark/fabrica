//! Exercise the real supervisor, GitHub adapter and heartbeat without a live pool.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use fabrica_core::agent::{
    AgentRuntimePort, StageRunError, StageRunRequest, StageRunResult, StageRunnerPort,
};
use fabrica_core::copilot::{BoxFuture, IssueCreditBudget};
use fabrica_core::telemetry::{
    CorrelationContext, RunnerRevision, UpdateMode, compute_issue_trace_id,
};
use fabrica_observability::heartbeat::HeartbeatReporter;
use tokio::time::Instant;

const REPO: &str = "example-org/example-repo";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const GREEN: &str = "2026-12-10T20:09:55Z";

struct Clock {
    start: Instant,
    runtime: SystemAgentRuntime,
}

impl AgentRuntimePort for Clock {
    fn now_utc(&self) -> DateTime<Utc> {
        GREEN.parse::<DateTime<Utc>>().unwrap() - Duration::from_secs(32) + self.start.elapsed()
    }

    fn is_shutdown(&self) -> bool {
        self.runtime.is_shutdown()
    }

    fn sleep_or_shutdown(&self, duration: Duration) -> BoxFuture<'_, bool> {
        self.runtime.sleep_or_shutdown(duration)
    }

    fn claim_jitter_duration(&self) -> Duration {
        Duration::from_secs(1)
    }
}

pub(super) struct Draft {
    clock: Arc<Clock>,
    policy: String,
    requests: Vec<String>,
    ready: Option<DateTime<Utc>>,
}

impl Draft {
    fn pull_request(&self) -> Value {
        let trace = compute_issue_trace_id(REPO, 22);
        json!({
            "number":42, "node_id":"PR_42", "state":"open", "draft":self.ready.is_none(),
            "title":"Fix", "body":format!("Closes #22\n\n<!-- fabrica:trace v=1 issue=22 trace_id={trace} claimed_at=2026-12-10T20:00:00Z -->"),
            "user":{"login":"agent-alpha","type":"User"}, "labels":[{"name":"needs-review"}],
            "head":{"ref":"issue/22-fix","sha":HEAD,"repo":{"full_name":REPO}},
            "base":{"ref":"main","sha":"b".repeat(40),"repo":{"full_name":REPO}}
        })
    }

    fn snapshot(&self) -> Value {
        let pr = self.pull_request();
        let live_base = json!({"name":"main","target":{"oid":"c".repeat(40)}});
        let actor = json!({"__typename":"User","login":"agent-alpha"});
        let mut history = vec![
            json!({"__typename":"ConvertToDraftEvent","actor":actor,
                   "id":"rework","createdAt":"2026-12-10T20:00:00Z"}),
            json!({"__typename":"LabeledEvent","label":{"name":"needs-review"},"actor":actor,
                   "id":"queued","createdAt":"2026-12-10T20:01:00Z"}),
        ];
        if let Some(at) = self.ready {
            history.push(json!({"__typename":"ReadyForReviewEvent","actor":actor,"id":"ready","createdAt":at}));
        }
        json!({"data":{"repository":{
            "defaultBranchRef":live_base,
            "pullRequest":{
                "number":42,"id":pr["node_id"],"isDraft":pr["draft"],"title":pr["title"],"body":pr["body"],
                "state":"OPEN","author":actor,"headRefName":pr["head"]["ref"],"headRefOid":HEAD,
                "headRepository":{"nameWithOwner":REPO},"baseRefName":"main","baseRefOid":pr["base"]["sha"],
                "baseRef":live_base,
                "mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":"CHANGES_REQUESTED",
                "autoMergeRequest":null,"mergeQueueEntry":null,
                "labels":{"totalCount":1,"nodes":pr["labels"]},
                "latestOpinionatedReviews":{"totalCount":1,"nodes":[
                    {"state":"CHANGES_REQUESTED","commit":{"oid":"d".repeat(40)}}
                ]},
                "closingIssuesReferences":{"totalCount":1,"pageInfo":{"hasNextPage":false},"nodes":[{
                    "number":22,"state":"OPEN","repository":{"nameWithOwner":REPO},
                    "labels":{"totalCount":0,"nodes":[]},"assignees":{"totalCount":1,"nodes":[actor]}
                }]},
                "timelineItems":{"pageInfo":{"hasNextPage":false},"nodes":history}
            }
        }}})
    }

    pub(super) fn respond(
        &mut self,
        method: &str,
        endpoint: &str,
        payload: Option<&Value>,
    ) -> Result<GhCommandOutput, GhError> {
        self.requests.push(format!("{method} {endpoint}"));
        let body = match (method, endpoint) {
            ("GET", path) if path.ends_with("/contents/.fabrica/config.yml?ref=main") => {
                json!({"content":STANDARD.encode(&self.policy)})
            }
            ("GET", path) if path.ends_with("/pulls?state=open&per_page=100") => {
                json!([self.pull_request()])
            }
            ("GET", path) if path.ends_with("/pulls/42") => self.pull_request(),
            ("GET", path) if path.ends_with(&format!("/{HEAD}/check-runs?per_page=100")) => {
                let mut runs = vec![
                    json!({"id":1,"name":"fabrica/local-check","status":"completed","conclusion":"success"}),
                ];
                if self.clock.now_utc() >= GREEN.parse::<DateTime<Utc>>().unwrap() {
                    runs.push(json!({"id":2,"name":"Build","status":"completed","conclusion":"success","completed_at":GREEN}));
                }
                json!({"check_runs":runs})
            }
            ("GET", path) if path.ends_with(&format!("/{HEAD}/status?per_page=100")) => {
                json!({"statuses":[]})
            }
            ("POST", "/graphql") => {
                let payload = payload.unwrap();
                let query = payload["query"].as_str().unwrap();
                if query.contains("markPullRequestReadyForReview") {
                    assert_eq!(payload["variables"]["id"], "PR_42");
                    assert!(self.ready.replace(self.clock.now_utc()).is_none());
                    return Err(GhError::SpawnFailed("lost response after Ready".into()));
                }
                assert!(query.starts_with("query") && query.contains("timelineItems"));
                assert!(query.contains("baseRef { name target { oid } }"));
                assert_eq!(payload["variables"]["number"], 42);
                self.snapshot()
            }
            _ => panic!("unexpected background call {method} {endpoint}"),
        };
        Ok(MockGitHubApiExecutor::http(200, "OK", &body.to_string()))
    }
}

struct BusyStage {
    api: Arc<Mutex<MockGitHubApiState>>,
    clock: Arc<Clock>,
    shutdown: watch::Sender<bool>,
    policy: String,
}

impl StageRunnerPort for BusyStage {
    fn execute_stage<'a>(
        &'a self,
        _: &'a FabricaConfig,
        request: &'a StageRunRequest,
        _: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<StageRunResult, StageRunError>> {
        Box::pin(async move {
            assert_eq!(request.correlation.issue_number, Some(11));
            let previous = self.api.lock().unwrap().rehearsal.replace(Draft {
                clock: self.clock.clone(),
                policy: self.policy.clone(),
                requests: Vec::new(),
                ready: None,
            });
            assert!(previous.is_none(), "unexpected second session");
            tokio::time::sleep(Duration::from_mins(30)).await;
            assert!(request.workdir.is_dir());
            self.shutdown.send_replace(true);
            Err(StageRunError::Cancelled)
        })
    }
}

#[tokio::test(start_paused = true)]
async fn busy_author_rehearsal() {
    let (_repo, origin, clone) = seed_repo_with_local_check();
    let work = tempdir().unwrap();
    for (mode, once) in [
        ("off", false),
        ("observe", false),
        ("enabled", false),
        ("enabled", true),
    ] {
        let policy = format!(
            "version: 1\nreconciliation: {{mode: {mode}, ci: [{{kind: check_run, name: Build}}]}}"
        );
        if !once {
            std::fs::write(clone.join(".fabrica/config.yml"), &policy).unwrap();
            run_git(&clone, &["commit", "-am", "test: change trusted policy"]);
            run_git(&clone, &["push", "origin", "main"]);
        }
        let (shutdown, rx) = watch::channel(false);
        let clock = Arc::new(Clock {
            start: Instant::now(),
            runtime: SystemAgentRuntime::new(rx.clone()),
        });
        let mut reporter = None;
        let (runner, state, logs) = mvp_runner_with(
            &origin,
            &clone,
            &work.path().join("wt"),
            Path::new("unused"),
            CliOverrides::default(),
            rx.clone(),
            |ports, api| {
                api.lock().unwrap().issues.get_mut(&11).unwrap()["assignees"] =
                    json!([{"login":"agent-alpha"}]);
                ports.runtime = clock.clone();
                ports.stage_runner = Arc::new(BusyStage {
                    api: api.clone(),
                    clock: clock.clone(),
                    shutdown: shutdown.clone(),
                    policy,
                });
                reporter = Some(Arc::new(HeartbeatReporter::new(
                    ports.telemetry.clone(),
                    ports.redactor.clone(),
                    CorrelationContext {
                        repo: REPO.into(),
                        agent: "agent-alpha".into(),
                        ..Default::default()
                    },
                    "test",
                    RunnerRevision::new("unknown", UpdateMode::Pinned),
                    detect_host_profile(),
                    60,
                    30,
                    None,
                )));
            },
        );
        let reporter = reporter.unwrap();
        let ticker = reporter.spawn_periodic_task(rx).unwrap();
        let mut runner = runner.with_heartbeat(reporter);
        let result = if once {
            fabrica_agent::runner::delivery::run(
                &mut runner,
                fabrica_agent::runner::delivery::Mode::Once,
            )
            .await
        } else {
            runner.run_loop().await
        }
        .unwrap();
        ticker.await.unwrap();
        assert_eq!(result.cycles_executed, 1);
        assert_eq!(result.last_outcome, CycleOutcome::Shutdown);
        assert_eq!(clock.start.elapsed().as_secs(), 1800);
        assert_eq!(
            std::fs::read_dir(work.path().join("wt")).unwrap().count(),
            0
        );
        let events: Vec<Value> = String::from_utf8(logs.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let ticks: Vec<_> = events
            .iter()
            .filter(|e| e["event"] == "runner.heartbeat" && e["level"] == "debug")
            .collect();
        // Shutdown and the final tick can share the 1,800-second deadline.
        assert!((59..=60).contains(&ticks.len()));
        assert!(
            ticks
                .iter()
                .all(|e| e["issue_number"] == 11 && e["pr_number"].is_null())
        );
        let draft = state.lock().unwrap().rehearsal.take().unwrap();
        if mode == "off" || once {
            assert_eq!(draft.requests.len(), 0);
            continue;
        }
        let sweeps: Vec<_> = events
            .iter()
            .filter(|e| e["event"] == "reconciliation.result" && e["scope"] == "sweep")
            .collect();
        assert_eq!(sweeps.len(), 60);
        assert!(sweeps.iter().all(|e| e["requests"].as_u64().unwrap() <= 36));
        assert_eq!(
            sweeps
                .iter()
                .map(|e| e["requests"].as_u64().unwrap())
                .sum::<u64>(),
            draft.requests.len() as u64
        );
        let actions: Vec<_> = events
            .iter()
            .filter(|e| e["event"] == "reconciliation.result" && e["pr_number"] == 42)
            .collect();
        assert_eq!(actions[0]["action"], "wait");
        assert_eq!(actions[1]["action"], "wait");
        let changes: Vec<_> = events
            .iter()
            .filter(|e| e["event"] == "pr.draft_state_changed")
            .collect();
        if mode == "observe" {
            assert_eq!(actions[2]["action"], "would_promote");
            assert!(draft.requests.iter().all(|r| r.starts_with("GET ")));
            assert_eq!(changes.len(), 0);
        } else {
            assert_eq!(actions[2]["action"], "promoted");
            assert_eq!(
                draft
                    .requests
                    .iter()
                    .filter(|r| *r == "POST /graphql")
                    .count(),
                3
            );
            assert_eq!(changes.len(), 1);
            let elapsed = draft.ready.unwrap() - GREEN.parse::<DateTime<Utc>>().unwrap();
            assert!((0..=60_000).contains(&elapsed.num_milliseconds()));
            assert_eq!(changes[0]["ci_to_ready_ms"], elapsed.num_milliseconds());
            assert_eq!(changes[0]["head_sha"], HEAD);
            assert_eq!(changes[0]["background"], true);
        }
    }
}
