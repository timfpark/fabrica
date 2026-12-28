use super::*;

// ---------- Contract test doubles ----------

pub(super) struct Clock {
    pub(super) start: tokio::time::Instant,
    pub(super) shutdown: tokio::sync::watch::Receiver<bool>,
}

impl AgentRuntimePort for Clock {
    fn now_utc(&self) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH + self.start.elapsed()
    }
    fn is_shutdown(&self) -> bool {
        *self.shutdown.borrow()
    }
    fn sleep_or_shutdown(&self, duration: Duration) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let mut rx = self.shutdown.clone();
            tokio::select! {
                () = tokio::time::sleep(duration) => false,
                _ = rx.wait_for(|done| *done) => true,
            }
        })
    }
    fn claim_jitter_duration(&self) -> Duration {
        Duration::from_secs(1)
    }
}

pub(super) struct RecordingTelemetry {
    pub(super) events: Mutex<Vec<LogRecord>>,
    pub(super) metrics: Mutex<Vec<MetricRecord>>,
}

impl RecordingTelemetry {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            metrics: Mutex::new(Vec::new()),
        })
    }
    pub(super) fn events(&self) -> Vec<LogRecord> {
        self.events.lock().unwrap().clone()
    }
}

impl TelemetrySink for RecordingTelemetry {
    fn emit(&self, record: LogRecord) {
        self.events.lock().unwrap().push(record);
    }
}

impl MetricsSinkPort for RecordingTelemetry {
    fn record(&self, metric: MetricRecord) {
        self.metrics.lock().unwrap().push(metric);
    }
}

#[derive(Default)]
pub(super) struct RecordingHeartbeat {
    pub(super) snapshots: Mutex<Vec<RunnerLiveSnapshot>>,
    pub(super) runtime_configs: Mutex<Vec<HeartbeatRuntimeConfig>>,
    pub(super) observations: Mutex<Vec<(String, bool)>>,
}

impl HeartbeatStatePort for RecordingHeartbeat {
    fn update(&self, snapshot: RunnerLiveSnapshot) {
        self.snapshots.lock().unwrap().push(snapshot);
    }
    fn set_last_error(&self, error: Option<String>) {
        let mut guard = self.snapshots.lock().unwrap();
        let mut next = guard.last().cloned().unwrap_or_default();
        next.last_error = error;
        guard.push(next);
    }
    fn update_runtime_config(&self, config: HeartbeatRuntimeConfig) {
        self.runtime_configs.lock().unwrap().push(config);
    }
    fn observe_update(&self, sha: &str, restart_pending: bool) {
        self.observations
            .lock()
            .unwrap()
            .push((sha.to_string(), restart_pending));
    }
    fn snapshot(&self) -> RunnerLiveSnapshot {
        self.snapshots
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default()
    }
}

pub(super) struct FakeRuntime {
    pub(super) now: Mutex<DateTime<Utc>>,
    tick: chrono::Duration,
    shutdown: AtomicBool,
    pub(super) sleeps: Mutex<Vec<Duration>>,
    shutdown_after_sleeps: Option<usize>,
}

impl FakeRuntime {
    pub(super) fn new() -> Arc<Self> {
        Self::with_tick(chrono::Duration::zero())
    }

    pub(super) fn with_tick(tick: chrono::Duration) -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap()),
            tick,
            shutdown: AtomicBool::new(false),
            sleeps: Mutex::new(Vec::new()),
            shutdown_after_sleeps: None,
        })
    }

    pub(super) fn ticking() -> Arc<Self> {
        // Leave gaps above the same-stage sliver threshold even around the 250 ms gate.
        Self::with_tick(chrono::Duration::seconds(2))
    }

    pub(super) fn shutting_down_after(sleeps: usize) -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap()),
            tick: chrono::Duration::zero(),
            shutdown: AtomicBool::new(false),
            sleeps: Mutex::new(Vec::new()),
            shutdown_after_sleeps: Some(sleeps),
        })
    }

    pub(super) fn trigger_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }
}

impl AgentRuntimePort for FakeRuntime {
    fn now_utc(&self) -> DateTime<Utc> {
        let mut now = self.now.lock().unwrap();
        let current = *now;
        *now += self.tick;
        current
    }

    fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    fn sleep_or_shutdown(&self, duration: Duration) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            {
                let mut now = self.now.lock().unwrap();
                if let Ok(delta) = chrono::Duration::from_std(duration) {
                    *now += delta;
                }
            }
            let count = {
                let mut guard = self.sleeps.lock().unwrap();
                guard.push(duration);
                guard.len()
            };
            if let Some(limit) = self.shutdown_after_sleeps
                && count >= limit
            {
                self.shutdown.store(true, Ordering::SeqCst);
            }
            self.shutdown.load(Ordering::SeqCst)
        })
    }

    fn claim_jitter_duration(&self) -> Duration {
        Duration::from_millis(10)
    }
}

type PrMergeableMeta = (Option<bool>, Option<String>, Option<String>);
type CreatedIssueRecord = (u64, String, String, Vec<String>, Vec<String>);

#[derive(Default)]
pub(super) struct FakeGitHubState {
    pub(super) workflow_push: WorkflowPushCapability,
    pub(super) workflow_probes: Vec<String>,
    pub(super) reject_push: bool,
    pub(super) triage_reads: Vec<u64>,
    pub(super) triage: VecDeque<Result<Option<TriageObservation>, AgentPortError>>,
    pub(super) triage_delay: Duration,
    pub(super) followup_work: Option<Result<Vec<AgentIssue>, AgentPortError>>,
    pub(super) interrupt_followup_post: bool,
    pub(super) delivery_pr: Option<fabrica_core::delivery::DeliveryPr>,
    pub(super) last_reopen: Option<fabrica_core::delivery::IssueReopen>,
    pub(super) ignore_close: bool,
    pub(super) group_parents: Vec<String>,
    pub(super) delivery_checks: HashMap<String, Vec<fabrica_core::delivery::DeliveryCheck>>,
    pub(super) delivery_runs: HashMap<u64, fabrica_core::delivery::DeliveryRun>,
    pub(super) delivery_change: Option<fn(&mut DeliveryEvidence)>,
    pub(super) parents: Vec<u64>,
    pub(super) links: Vec<IssueLinkMutation>,
    pub(super) fail_link: Option<IssueLinkMutation>,
    pub(super) child_types: Vec<Option<String>>,
    pub(super) label_actor: Option<Actor>,
    pub(super) label_applied_at: Option<DateTime<Utc>>,
    pub(super) label_actor_error: Option<AgentPortError>,
    pub(super) published: Vec<serde_json::Value>,
    pub(super) publish_error: Option<u16>,
    pub(super) publish_errors: VecDeque<Option<u16>>,
    pub(super) final_publish_error: Option<u16>,
    pub(super) human_gate_publish_error: Option<u16>,
    pub(super) labels_during_ci: Option<(u64, Vec<String>)>,
    pub(super) on_first_check: Option<fn(&mut FakeGitHubState)>,
    pub(super) closing_issues_on_check: HashMap<usize, (u64, Vec<u64>)>,
    pub(super) gate_at_merge: Option<serde_json::Value>,
    pub(super) issues: HashMap<u64, AgentIssue>,
    pub(super) comments: HashMap<u64, Vec<AgentIssueComment>>,
    pub(super) issue_comment_calls: usize,
    pub(super) timelines: HashMap<u64, Vec<IssueAssignmentEvent>>,
    pub(super) assignment_timeline_error: Option<String>,
    pub(super) list_pr_error: Option<String>,
    pub(super) list_pr_delay: Option<Duration>,
    pub(super) open_prs: Vec<AgentPullRequest>,
    pub(super) native: HashMap<u64, DeliveryPr>,
    pub(super) delivery_tips: HashMap<String, String>,
    pub(super) delivery_ancestry: HashSet<(String, String)>,
    pub(super) pending_pages: VecDeque<DeliveryPage>,
    pub(super) page_reads: Vec<Option<String>>,
    pub(super) withdrawals: Vec<Withdrawal>,
    pub(super) after_withdraw: Option<fn(&mut DeliveryPr)>,
    pub(super) delivery_backoff: Duration,
    pub(super) newly_opened: Vec<AgentPullRequest>,
    pub(super) pr_get_error: Option<String>,
    pub(super) pr_mergeable: HashMap<u64, PrMergeableMeta>,
    pub(super) pr_head_pusher: HashMap<u64, String>,
    pub(super) mergeability_after_push: VecDeque<PrMergeableMeta>,
    pub(super) pr_reviews: HashMap<u64, Vec<PrReview>>,
    pub(super) pr_review_threads: HashMap<u64, Vec<PrReviewThread>>,
    pub(super) pr_review_comments: HashMap<u64, Vec<ReviewCommentSource>>,
    pub(super) pr_conversation_comments: HashMap<u64, Vec<PrConversationComment>>,
    pub(super) pr_conversation_error_on_call: Option<(u32, String)>,
    pub(super) after_pr_conversation_read: Option<fn(&mut FakeGitHubState)>,
    pub(super) comment_clock: Option<Arc<dyn AgentRuntimePort>>,
    pub(super) needs_human_unlabels: HashMap<u64, Vec<NeedsHumanUnlabelEvent>>,
    pub(super) hold_history: HashMap<u64, Vec<NeedsHumanEvent>>,
    pub(super) pr_base_sha: Option<String>,
    pub(super) review_queue_since: HashMap<u64, DateTime<Utc>>,
    pub(super) requeued_during_revalidation: Option<DateTime<Utc>>,
    pub(super) issue_released_at: HashMap<u64, DateTime<Utc>>,
    pub(super) check_runs: HashMap<String, Vec<CheckRunInfo>>,
    pub(super) check_runs_sequence: HashMap<String, VecDeque<Vec<CheckRunInfo>>>,
    pub(super) check_runs_results: HashMap<String, VecDeque<Result<Vec<CheckRunInfo>, String>>>,
    pub(super) check_runs_error: HashMap<String, String>,
    pub(super) check_runs_calls: Vec<String>,
    pub(super) failed_run_logs: HashMap<u64, String>,
    pub(super) workflow_run_attempts: HashMap<u64, u32>,
    pub(super) workflow_run_attempt_errors: HashMap<u64, String>,
    pub(super) rerun_workflows: Vec<u64>,
    pub(super) rerun_workflow_error: HashMap<u64, String>,
    pub(super) submitted_reviews: Vec<(u64, ReviewSubmissionRequest)>,
    pub(super) review_requests: Vec<(u64, String)>,
    pub(super) review_request_result: Option<Result<ReviewRequestOutcome, AgentPortError>>,
    pub(super) review_submit_outcomes: VecDeque<ReviewSubmissionOutcome>,
    pub(super) approval_on_submit: Option<PrReview>,
    pub(super) reassigned_on_submit: Option<String>,
    pub(super) dismissals: Vec<ReviewDismissalRequest>,
    pub(super) dismissal_outcome: Option<ReviewDismissalOutcome>,
    pub(super) labels_during_review_submit: Option<Vec<String>>,
    pub(super) review_submit_error: Option<String>,
    pub(super) thread_replies: Vec<(u64, String, String)>,
    pub(super) resolved_threads: Vec<(u64, String)>,
    pub(super) resolve_thread_error: Option<String>,
    pub(super) removed_labels: Vec<(u64, String)>,
    pub(super) remove_label_error: HashMap<u64, String>,
    pub(super) created_prs: Vec<(String, String, String, String, u64)>,
    pub(super) create_pr_error: Option<String>,
    pub(super) create_pr_response_error: Option<String>,
    pub(super) create_draft_requests: Vec<bool>,
    pub(super) draft_unsupported: bool,
    pub(super) draft_transitions: Vec<(u64, bool)>,
    pub(super) updated_prs: Vec<(u64, Option<String>, Option<String>)>,
    pub(super) posted_comments: Vec<(u64, String)>,
    pub(super) pr_labels_at_review_release: Option<Vec<String>>,
    pub(super) review_release_error: Option<String>,
    pub(super) remove_assignees_error: Option<String>,
    pub(super) missing_comment_ids: BTreeSet<u64>,
    pub(super) comment_author: Option<String>,
    pub(super) added_labels: Vec<(u64, Vec<String>)>,
    pub(super) add_label_error: HashMap<u64, String>,
    pub(super) human_owner: Option<String>,
    pub(super) owner_unlabel_events: Option<Vec<TimelineUnlabelEvent>>,
    pub(super) owner_agent_logins: Vec<String>,
    pub(super) closed_issues: Vec<u64>,
    pub(super) merged_prs: Vec<(u64, MergeStrategy, String)>,
    pub(super) merge_clock: Option<Arc<FakeRuntime>>,
    pub(super) merge_pr_error: Option<AgentPortError>,
    pub(super) post_merge_reads: usize,
    pub(super) post_merge_read: Option<Result<DeliveryPr, AgentPortError>>,
    /// Optional queued outcomes for `merge_pull_request` (`Some(err)` fails with `AgentPortError::GitHub(err)`).
    pub(super) merge_pr_errors: VecDeque<Option<String>>,
    pub(super) merge_pr_attempts: u32,
    pub(super) write_permission_users: HashSet<String>,
    pub(super) permission_checks: Vec<String>,
    pub(super) after_gate_publication: Option<fn(&mut FakeGitHubState)>,
    pub(super) after_review_publication: Option<fn(&mut FakeGitHubState)>,
    pub(super) created_issues: Vec<CreatedIssueRecord>,
    pub(super) create_issue_failures_remaining: usize,
    pub(super) next_issue_number: u64,
    /// Optional override: changes PR `head_sha` on the next `get_pr_uncached` call (stale-head test).
    pub(super) pr_head_sha_on_get: HashMap<u64, VecDeque<String>>,
    pub(super) get_pr_errors: VecDeque<Option<String>>,
    pub(super) pr_author_on_get: HashMap<u64, Option<String>>,
    /// Optional override: updates PR mergeability metadata on each `get_pr_uncached` call.
    pub(super) pr_mergeable_on_get: HashMap<u64, VecDeque<PrMergeableMeta>>,
    pub(super) pr_reviews_on_get: HashMap<u64, VecDeque<Vec<PrReview>>>,
    pub(super) pr_reviews_calls: u32,
    pub(super) pr_conversation_calls: u32,
    pub(super) needs_human_unlabel_calls: u32,
}

pub(super) struct FakeGitHub(pub(super) Mutex<FakeGitHubState>);

impl FakeGitHub {
    pub(super) fn new(state: FakeGitHubState) -> Arc<Self> {
        Arc::new(Self(Mutex::new(state)))
    }

    fn set_draft(&self, node_id: Option<&str>, draft: bool) -> DraftTransitionOutcome {
        let state = &mut *self.0.lock().unwrap();
        let pr = state
            .open_prs
            .iter_mut()
            .find(|pr| pr.node_id.as_deref() == node_id)
            .unwrap();
        state.draft_transitions.push((pr.number, draft));
        if state.draft_unsupported {
            return DraftTransitionOutcome::UnsupportedPlan {
                details: "Unsupported plan".into(),
            };
        }
        if pr.is_draft == draft {
            return DraftTransitionOutcome::NoOp;
        }
        pr.is_draft = draft;
        DraftTransitionOutcome::Changed
    }
}

impl GitHubAgentPort for FakeGitHub {
    fn workflow_push_capability<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, WorkflowPushCapability> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            state.workflow_probes.push(repo.into());
            state.workflow_push
        })
    }

    fn delivery_retry_after(&self) -> Duration {
        self.0.lock().unwrap().delivery_backoff
    }

    fn delivery_page<'a>(
        &'a self,
        _: &'a str,
        author: &'a str,
        scan: DeliveryScan,
        cursor: Option<&'a DeliveryCursor>,
    ) -> BoxFuture<'a, Result<DeliveryPage, AgentPortError>> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            assert_eq!(scan, DeliveryScan::Pending);
            state.page_reads.push(cursor.map(|c| c.after.clone()));
            if let Some(page) = state.pending_pages.pop_front() {
                return Ok(page);
            }
            Ok(DeliveryPage {
                numbers: state
                    .open_prs
                    .iter()
                    .filter(|pr| {
                        pr.is_authored_by(author)
                            && has_any_label_ci(&pr.labels, &[fabrica_core::agent::LABEL_PENDING])
                    })
                    .map(|p| p.number)
                    .collect(),
                next: None,
            })
        })
    }

    fn delivery_pr<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
        fields: NativeFields,
    ) -> BoxFuture<'a, Result<DeliveryPr, AgentPortError>> {
        assert!(matches!(fields, NativeFields::All | NativeFields::None));
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            if state.merge_pr_attempts > 0 {
                state.post_merge_reads += 1;
                if let Some(result) = &state.post_merge_read {
                    return result.clone();
                }
            }
            if let Some(snapshot) = &state.delivery_pr {
                assert_eq!(snapshot.pr.number, number);
                return Ok(snapshot.clone());
            }
            let pr = state
                .open_prs
                .iter()
                .find(|pr| pr.number == number)
                .ok_or_else(|| AgentPortError::GitHub("missing PR".into()))?;
            let mut live = state
                .native
                .get(&number)
                .cloned()
                .unwrap_or_else(|| DeliveryPr {
                    repo: repo.into(),
                    created_at: Utc.with_ymd_and_hms(2026, 12, 10, 14, 0, 0).unwrap(),
                    head_repo: Some(repo.into()),
                    pr: pr.clone(),
                    base_sha: "b".repeat(40),
                    merged: None,
                    auto_merge: RequestState::Absent,
                    queue: RequestState::Absent,
                    events: vec![],
                });
            live.pr.clone_from(pr);
            Ok(live)
        })
    }

    fn delivery_issue<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<fabrica_core::delivery::DeliveryIssue, AgentPortError>> {
        use fabrica_core::backlog::{IssueStateReason, LiveIssueState};
        Box::pin(async move {
            let issue = self.get_issue_uncached(repo, number).await?;
            let state = if issue.is_open() {
                LiveIssueState::Open
            } else {
                LiveIssueState::Closed {
                    state_reason: IssueStateReason::from_github_str(issue.state_reason.as_deref()),
                }
            };
            Ok(fabrica_core::delivery::DeliveryIssue {
                state,
                last_reopen: self.0.lock().unwrap().last_reopen.clone(),
            })
        })
    }

    fn delivery_branch<'a>(
        &'a self,
        _: &'a str,
        branch: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<DeliveryBranch, AgentPortError>> {
        Box::pin(async move {
            let state = self.0.lock().unwrap();
            assert!(
                state.delivery_checks.contains_key(commit)
                    || state
                        .native
                        .values()
                        .any(|live| live.merged.as_ref().is_some_and(|m| m.sha == commit))
            );
            Ok(DeliveryBranch {
                tip: state.delivery_tips.get(branch).cloned(),
                parents: state.group_parents.clone(),
            })
        })
    }

    fn delivery_is_ancestor<'a>(
        &'a self,
        _: &'a str,
        ancestor: &'a str,
        descendant: &'a str,
    ) -> BoxFuture<'a, Result<bool, AgentPortError>> {
        Box::pin(async move {
            let state = self.0.lock().unwrap();
            Ok(ancestor == descendant
                || state
                    .delivery_ancestry
                    .contains(&(ancestor.into(), descendant.into())))
        })
    }

    fn withdraw_delivery<'a>(
        &'a self,
        node: &'a str,
        action: Withdrawal,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            state.withdrawals.push(action);
            if let Some(change) = state.after_withdraw {
                let FakeGitHubState {
                    open_prs, native, ..
                } = &mut *state;
                let pr = open_prs
                    .iter_mut()
                    .find(|p| p.node_id.as_deref() == Some(node))
                    .unwrap();
                let live = native.get_mut(&pr.number).unwrap();
                live.pr.clone_from(pr);
                change(live);
                pr.clone_from(&live.pr);
            }
            Err(AgentPortError::GitHub("response lost".into()))
        })
    }

    fn delivery_checks<'a>(
        &'a self,
        _: &'a str,
        sha: &'a str,
        _: bool,
    ) -> BoxFuture<'a, Result<Vec<fabrica_core::delivery::DeliveryCheck>, AgentPortError>> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap()
                .delivery_checks
                .get(sha)
                .cloned()
                .ok_or_else(|| AgentPortError::GitHub("missing checks".into()))
        })
    }

    fn delivery_run<'a>(
        &'a self,
        _: &'a str,
        sha: &'a str,
        id: u64,
    ) -> BoxFuture<'a, Result<fabrica_core::delivery::DeliveryRun, AgentPortError>> {
        Box::pin(async move {
            let state = self.0.lock().unwrap();
            assert!(
                state.delivery_checks[sha]
                    .iter()
                    .any(|c| c.check.run_id == Some(id))
            );
            state
                .delivery_runs
                .get(&id)
                .cloned()
                .ok_or_else(|| AgentPortError::GitHub("missing run".into()))
        })
    }

    fn delivery_job_log<'a>(
        &'a self,
        _: &'a str,
        id: u64,
    ) -> BoxFuture<'a, Result<String, AgentPortError>> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap()
                .failed_run_logs
                .get(&id)
                .cloned()
                .ok_or_else(|| AgentPortError::GitHub("missing job log".into()))
        })
    }

    fn delivery_evidence<'a>(
        &'a self,
        _: &'a str,
        branch: &'a str,
        config: &'a FabricaConfig,
    ) -> BoxFuture<'a, Result<DeliveryEvidence, AgentPortError>> {
        use fabrica_core::delivery::DeliveryOperation;
        use fabrica_core::governance::{RulesetOptions, build_default_branch_ruleset};
        Box::pin(async move {
            let policy = build_default_branch_ruleset(config, &RulesetOptions::default()).unwrap();
            let mut evidence = DeliveryEvidence {
                default_branch: branch.into(),
                rules: serde_json::from_value(policy.as_json()["rules"].clone()).unwrap(),
                allowed_methods: vec![config.merge.strategy],
                auto_merge_enabled: false,
                queue: None,
                classic_checks: vec![],
                group_checks: vec![],
                supported: vec![DeliveryOperation::Merge(config.merge.mode)],
                granted: vec![DeliveryOperation::Merge(config.merge.mode)],
            };
            if let Some(change) = self.0.lock().unwrap().delivery_change {
                change(&mut evidence);
            }
            Ok(evidence)
        })
    }

    fn get_parent_chain<'a>(
        &'a self,
        _: &'a str,
        _: u64,
    ) -> BoxFuture<'a, Result<Vec<u64>, AgentPortError>> {
        Box::pin(async { Ok(self.0.lock().unwrap().parents.clone()) })
    }

    fn latest_label_application<'a>(
        &'a self,
        _: &'a str,
        _: u64,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Option<LabelApplication>, AgentPortError>> {
        Box::pin(async {
            let mut state = self.0.lock().unwrap();
            if let Some(error) = state.label_actor_error.take() {
                return Err(error);
            }
            Ok(state.label_actor.clone().map(|actor| LabelApplication {
                actor,
                created_at: state.label_applied_at,
            }))
        })
    }

    fn list_assigned_open_issues<'a>(
        &'a self,
        _repo: &'a str,
        assignee: &'a str,
    ) -> BoxFuture<'a, Result<Vec<AgentIssue>, AgentPortError>> {
        Box::pin(async move {
            let guard = self.0.lock().unwrap();
            let mut out: Vec<AgentIssue> = guard
                .issues
                .values()
                .filter(|i| i.is_open() && !i.is_pull_request && i.has_assignee(assignee))
                .cloned()
                .collect();
            out.sort_by_key(|i| i.number);
            Ok(out)
        })
    }

    fn list_open_prs<'a>(
        &'a self,
        _repo: &'a str,
    ) -> BoxFuture<'a, Result<Vec<AgentPullRequest>, AgentPortError>> {
        Box::pin(async move {
            let delay = self.0.lock().unwrap().list_pr_delay.take();
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            let mut state = self.0.lock().unwrap();
            if let Some(error) = state.list_pr_error.take() {
                return Err(AgentPortError::GitHub(error));
            }
            Ok(state
                .open_prs
                .iter()
                .filter(|pr| pr.state.eq_ignore_ascii_case("open"))
                .cloned()
                .collect())
        })
    }

    fn followup_open_work<'a>(
        &'a self,
        _repo: &'a str,
    ) -> BoxFuture<'a, Result<Vec<AgentIssue>, AgentPortError>> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap()
                .followup_work
                .take()
                .unwrap_or_else(|| Ok(vec![]))
        })
    }

    fn get_issue_uncached<'a>(
        &'a self,
        _repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<AgentIssue, AgentPortError>> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap()
                .issues
                .get(&issue_number)
                .cloned()
                .ok_or_else(|| AgentPortError::GitHub(format!("issue #{issue_number} not found")))
        })
    }

    fn get_issue_comments<'a>(
        &'a self,
        _repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Vec<AgentIssueComment>, AgentPortError>> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            state.issue_comment_calls += 1;
            Ok(state
                .comments
                .get(&issue_number)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn get_issue_assignment_timeline<'a>(
        &'a self,
        _repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Vec<IssueAssignmentEvent>, AgentPortError>> {
        Box::pin(async move {
            let guard = self.0.lock().unwrap();
            if let Some(err) = &guard.assignment_timeline_error {
                return Err(AgentPortError::GitHub(err.clone()));
            }
            Ok(guard
                .timelines
                .get(&issue_number)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn get_issue_triage_timestamp<'a>(
        &'a self,
        _repo: &'a str,
        _issue_number: u64,
    ) -> BoxFuture<'a, Result<Option<DateTime<Utc>>, AgentPortError>> {
        Box::pin(async move { Ok(None) })
    }

    fn deferral_triage<'a>(
        &'a self,
        _: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<Option<TriageObservation>, AgentPortError>> {
        Box::pin(async move {
            let delay = {
                let mut state = self.0.lock().unwrap();
                state.triage_reads.push(number);
                state.triage_delay
            };
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            self.0
                .lock()
                .unwrap()
                .triage
                .pop_front()
                .expect("unexpected age read")
        })
    }

    fn add_issue_assignees<'a>(
        &'a self,
        _repo: &'a str,
        issue_number: u64,
        assignees: &'a [String],
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            if let Some(issue) = guard.issues.get_mut(&issue_number) {
                for a in assignees {
                    if !issue.has_assignee(a) {
                        issue.assignees.push(a.clone());
                    }
                }
            }
            if let Some(pr) = guard.open_prs.iter_mut().find(|p| p.number == issue_number) {
                for a in assignees {
                    if !pr.assignees.iter().any(|x| x.eq_ignore_ascii_case(a)) {
                        pr.assignees.push(a.clone());
                    }
                }
            }
            let tl = guard.timelines.entry(issue_number).or_default();
            for a in assignees {
                tl.push(IssueAssignmentEvent {
                    event_type: AssignmentEventType::Assigned,
                    assignee: a.clone(),
                    created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 5).unwrap()),
                });
            }
            Ok(())
        })
    }

    fn remove_issue_assignees<'a>(
        &'a self,
        _repo: &'a str,
        issue_number: u64,
        assignees: &'a [String],
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            if let Some(err) = &guard.remove_assignees_error {
                return Err(AgentPortError::GitHub(err.clone()));
            }
            if let Some(issue) = guard.issues.get_mut(&issue_number) {
                issue
                    .assignees
                    .retain(|cur| !assignees.iter().any(|r| r.eq_ignore_ascii_case(cur)));
            }
            if let Some(pr) = guard.open_prs.iter_mut().find(|p| p.number == issue_number) {
                pr.assignees
                    .retain(|cur| !assignees.iter().any(|r| r.eq_ignore_ascii_case(cur)));
            }
            let tl = guard.timelines.entry(issue_number).or_default();
            for a in assignees {
                tl.push(IssueAssignmentEvent {
                    event_type: AssignmentEventType::Unassigned,
                    assignee: a.clone(),
                    created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 6).unwrap()),
                });
            }
            Ok(())
        })
    }

    fn add_issue_labels<'a>(
        &'a self,
        _repo: &'a str,
        issue_number: u64,
        labels: &'a [String],
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            guard.added_labels.push((issue_number, labels.to_vec()));
            if let Some(err) = guard.add_label_error.get(&issue_number) {
                return Err(AgentPortError::GitHub(err.clone()));
            }
            let actor = guard
                .comment_author
                .clone()
                .unwrap_or_else(|| "agent-alpha".into());
            if has_any_label_ci(labels, &[LABEL_NEEDS_HUMAN])
                && let Some(events) = guard.hold_history.get_mut(&issue_number)
                && events.last().is_none_or(|event| !event.applied)
            {
                events.push(NeedsHumanEvent {
                    id: issue_number * 100 + events.len() as u64,
                    applied: true,
                    actor: Actor::human(actor),
                    created_at: Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap(),
                });
            }
            if let Some(issue) = guard.issues.get_mut(&issue_number) {
                for l in labels {
                    if !issue.labels.iter().any(|x| x.eq_ignore_ascii_case(l)) {
                        issue.labels.push(l.clone());
                    }
                }
            }
            if let Some(pr) = guard.open_prs.iter_mut().find(|p| p.number == issue_number) {
                for l in labels {
                    if !pr.labels.iter().any(|x| x.eq_ignore_ascii_case(l)) {
                        pr.labels.push(l.clone());
                    }
                }
            }
            Ok(())
        })
    }

    fn remove_issue_label<'a>(
        &'a self,
        _repo: &'a str,
        issue_number: u64,
        label: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            if let Some(err) = guard.remove_label_error.get(&issue_number) {
                return Err(AgentPortError::GitHub(err.clone()));
            }
            guard.removed_labels.push((issue_number, label.to_string()));
            if let Some(issue) = guard.issues.get_mut(&issue_number) {
                issue.labels.retain(|l| !l.eq_ignore_ascii_case(label));
            }
            if let Some(pr) = guard.open_prs.iter_mut().find(|p| p.number == issue_number) {
                pr.labels.retain(|l| !l.eq_ignore_ascii_case(label));
            }
            Ok(())
        })
    }

    fn comment_issue<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.comment_issue_with_id(repo, issue_number, body).await?;
            Ok(())
        })
    }

    fn comment_issue_with_id<'a>(
        &'a self,
        _repo: &'a str,
        issue_number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<Option<std::num::NonZeroU64>, AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            if body.contains("state=released") {
                guard.pr_labels_at_review_release = guard
                    .open_prs
                    .iter()
                    .find(|pr| pr.number == issue_number)
                    .map(|pr| pr.labels.clone());
                if let Some(err) = &guard.review_release_error {
                    return Err(AgentPortError::GitHub(err.clone()));
                }
            }
            guard.posted_comments.push((issue_number, body.to_string()));
            let next_id = 1000 + guard.posted_comments.len() as u64;
            let created_at = guard.comment_clock.as_ref().map_or_else(
                || Utc.with_ymd_and_hms(2026, 12, 10, 15, 1, 0).unwrap(),
                |clock| clock.now_utc(),
            );
            let author = guard
                .comment_author
                .clone()
                .or_else(|| {
                    guard
                        .open_prs
                        .iter()
                        .find(|p| p.number == issue_number)
                        .and_then(|p| p.author.clone())
                })
                .unwrap_or_else(|| "agent-alpha".to_string());
            guard
                .pr_conversation_comments
                .entry(issue_number)
                .or_default()
                .push(PrConversationComment {
                    id: next_id.to_string(),
                    author_login: author,
                    author_user_type: None,
                    author_association: AuthorAssociation::Member,
                    created_at,
                    body: body.to_string(),
                });
            Ok(if guard.missing_comment_ids.contains(&issue_number) {
                None
            } else {
                std::num::NonZeroU64::new(next_id)
            })
        })
    }

    fn open_prs_for_head_uncached<'a>(
        &'a self,
        _repo: &'a str,
        head: &'a str,
    ) -> BoxFuture<'a, Result<Vec<AgentPullRequest>, AgentPortError>> {
        Box::pin(async move {
            let state = self.0.lock().unwrap();
            Ok(state
                .newly_opened
                .iter()
                .filter(|pr| pr.head_ref == head)
                .cloned()
                .collect())
        })
    }

    fn create_pull_request<'a>(
        &'a self,
        _repo: &'a str,
        title: &'a str,
        body: &'a str,
        head: &'a str,
        base: &'a str,
        draft: bool,
    ) -> BoxFuture<'a, Result<CreatedPullRequest, AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            let pr_number = 100 + u64::try_from(guard.created_prs.len()).unwrap_or(0);
            guard.create_draft_requests.push(draft);
            if let Some(error) = guard.create_pr_error.take() {
                return Err(AgentPortError::GitHub(error));
            }
            guard.created_prs.push((
                title.to_string(),
                body.to_string(),
                head.to_string(),
                base.to_string(),
                pr_number,
            ));
            let mut opened = make_pr(pr_number, 0, "agent-alpha", &"b".repeat(40), &[], &[]);
            opened.body = body.into();
            opened.head_ref = head.into();
            opened.base_ref = base.into();
            opened.is_draft = draft && !guard.draft_unsupported;
            guard.newly_opened.push(opened);
            if let Some(error) = guard.create_pr_response_error.take() {
                return Err(AgentPortError::GitHub(error));
            }
            Ok(CreatedPullRequest {
                number: pr_number,
                node_id: None,
                is_draft: draft && !guard.draft_unsupported,
                url: format!("https://github.com/example-org/example-repo/pull/{pr_number}"),
                head_sha: "b".repeat(40),
            })
        })
    }

    fn mark_pr_ready_for_review<'a>(
        &'a self,
        node_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<DraftTransitionOutcome, AgentPortError>> {
        Box::pin(async move { Ok(self.set_draft(node_id, false)) })
    }

    fn convert_pr_to_draft<'a>(
        &'a self,
        node_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<DraftTransitionOutcome, AgentPortError>> {
        Box::pin(async move { Ok(self.set_draft(node_id, true)) })
    }

    fn request_pr_reviewers<'a>(
        &'a self,
        _repo: &'a str,
        pr_number: u64,
        reviewer: &'a str,
    ) -> BoxFuture<'a, Result<ReviewRequestOutcome, AgentPortError>> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            state
                .review_requests
                .push((pr_number, reviewer.to_string()));
            state
                .review_request_result
                .take()
                .unwrap_or(Ok(ReviewRequestOutcome::Requested))
        })
    }

    fn update_pull_request<'a>(
        &'a self,
        _repo: &'a str,
        pr_number: u64,
        title: Option<&'a str>,
        body: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            guard.updated_prs.push((
                pr_number,
                title.map(ToString::to_string),
                body.map(ToString::to_string),
            ));
            if let Some(pr) = guard.open_prs.iter_mut().find(|p| p.number == pr_number) {
                if let Some(t) = title {
                    pr.title = t.to_string();
                }
                if let Some(b) = body {
                    pr.body = b.to_string();
                }
            }
            Ok(())
        })
    }

    fn resolve_human_owner<'a>(
        &'a self,
        _repo: &'a str,
        issue_number: u64,
        backlog_issue_number: Option<u64>,
        agent_logins: &'a [String],
    ) -> BoxFuture<'a, Result<HumanOwnerResolution, AgentPortError>> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            state.owner_agent_logins = agent_logins.to_vec();
            if let Some(events) = &state.owner_unlabel_events {
                return Ok(fabrica_core::routing::resolve_human_owner(
                    state.issues[&issue_number].author.as_ref(),
                    events,
                    backlog_issue_number
                        .and_then(|number| state.issues.get(&number))
                        .and_then(|i| i.author.as_ref()),
                    agent_logins,
                ));
            }
            let assignee = state.human_owner.clone();
            Ok(HumanOwnerResolution {
                source: if assignee.is_some() {
                    HumanOwnerSource::IssueAuthor
                } else {
                    HumanOwnerSource::UnassignedFallback
                },
                assignee,
            })
        })
    }

    fn get_pr_uncached<'a>(
        &'a self,
        _repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<AgentPullRequestDetail, AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            if let Some(Some(error)) = guard.get_pr_errors.pop_front() {
                return Err(AgentPortError::GitHub(error));
            }
            if let Some(err) = &guard.pr_get_error {
                return Err(AgentPortError::GitHub(err.clone()));
            }
            if let Some(next_sha) = guard
                .pr_head_sha_on_get
                .get_mut(&pr_number)
                .and_then(VecDeque::pop_front)
                && let Some(pr) = guard.open_prs.iter_mut().find(|p| p.number == pr_number)
            {
                pr.head_sha = next_sha;
            }
            if let Some(next_mergeable) = guard
                .pr_mergeable_on_get
                .get_mut(&pr_number)
                .and_then(VecDeque::pop_front)
            {
                guard.pr_mergeable.insert(pr_number, next_mergeable);
            }
            let mut pr = guard
                .open_prs
                .iter()
                .chain(&guard.newly_opened)
                .find(|p| p.number == pr_number)
                .cloned()
                .ok_or_else(|| AgentPortError::GitHub(format!("PR #{pr_number} not found")))?;
            if let Some(author) = guard.pr_author_on_get.get(&pr_number) {
                pr.author.clone_from(author);
            }
            let (mergeable, mergeable_state, review_decision) = guard
                .pr_mergeable
                .get(&pr_number)
                .cloned()
                .unwrap_or((Some(true), Some("clean".to_string()), None));
            let head_pusher = guard.pr_head_pusher.get(&pr_number).cloned();
            Ok(AgentPullRequestDetail {
                base_sha: guard.pr_base_sha.clone().unwrap_or_else(|| "a".repeat(40)),
                pr,
                mergeable,
                mergeable_state,
                review_decision,
                head_pusher,
                created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 0, 0).unwrap()),
            })
        })
    }

    fn get_pr_reviews<'a>(
        &'a self,
        _repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<PrReview>, AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            guard.pr_reviews_calls += 1;
            if let Some(reviews) = guard
                .pr_reviews_on_get
                .get_mut(&pr_number)
                .and_then(VecDeque::pop_front)
            {
                guard.pr_reviews.insert(pr_number, reviews);
            }
            Ok(guard
                .pr_reviews
                .get(&pr_number)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn get_pr_review_threads<'a>(
        &'a self,
        _repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<PrReviewThread>, AgentPortError>> {
        Box::pin(async move {
            Ok(self
                .0
                .lock()
                .unwrap()
                .pr_review_threads
                .get(&pr_number)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn get_pr_review_comments<'a>(
        &'a self,
        _: &'a str,
        n: u64,
    ) -> BoxFuture<'a, Result<Vec<ReviewCommentSource>, AgentPortError>> {
        Box::pin(async move {
            Ok(self
                .0
                .lock()
                .unwrap()
                .pr_review_comments
                .get(&n)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn submit_pr_review<'a>(
        &'a self,
        _repo: &'a str,
        pr_number: u64,
        request: &'a ReviewSubmissionRequest,
    ) -> BoxFuture<'a, Result<ReviewSubmissionOutcome, AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            guard.submitted_reviews.push((pr_number, request.clone()));
            if let Some(labels) = guard.labels_during_review_submit.take() {
                guard
                    .open_prs
                    .iter_mut()
                    .find(|pr| pr.number == pr_number)
                    .unwrap()
                    .labels = labels;
            }
            if let Some(outcome) = guard.review_submit_outcomes.pop_front() {
                return Ok(outcome);
            }
            if let Some(error) = &guard.review_submit_error {
                return Err(AgentPortError::GitHub(error.clone()));
            }
            if let Some(login) = guard.reassigned_on_submit.take() {
                guard.open_prs[0].assignees = vec![login];
            }
            if let Some(mut approval) = guard.approval_on_submit.take() {
                approval.body.clone_from(&request.body);
                guard
                    .pr_reviews
                    .entry(pr_number)
                    .or_default()
                    .push(approval);
            }
            Ok(ReviewSubmissionOutcome::Submitted { review_id: 1 })
        })
    }

    fn dismiss_pr_review<'a>(
        &'a self,
        _: &'a str,
        pr: u64,
        request: &'a ReviewDismissalRequest,
        policy: &'a TrustedActorPolicy,
    ) -> BoxFuture<'a, Result<ReviewDismissalOutcome, AgentPortError>> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            assert_eq!(policy.self_login(), request.substitute_reviewer);
            request.audit_message(policy).unwrap();
            state.dismissals.push(request.clone());
            let outcome = state
                .dismissal_outcome
                .unwrap_or(ReviewDismissalOutcome::Verified);
            if outcome == ReviewDismissalOutcome::Verified {
                let reviews = state.pr_reviews.get_mut(&pr).unwrap();
                let target = reviews
                    .iter_mut()
                    .find(|r| r.id == request.review_id)
                    .unwrap();
                assert_eq!(target.state, "CHANGES_REQUESTED");
                target.state = "DISMISSED".into();
            }
            Ok(outcome)
        })
    }

    fn reply_to_review_thread<'a>(
        &'a self,
        _repo: &'a str,
        pr_number: u64,
        thread_id: &'a str,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            let author = guard
                .comment_author
                .clone()
                .unwrap_or_else(|| "agent-alpha".to_string());
            guard
                .thread_replies
                .push((pr_number, thread_id.to_string(), body.to_string()));
            if let Some(threads) = guard.pr_review_threads.get_mut(&pr_number)
                && let Some(t) = threads.iter_mut().find(|t| t.id == thread_id)
            {
                t.comments
                    .push(fabrica_core::convergence::PrReviewThreadComment {
                        id: format!("PRRC_reply_{}", t.comments.len() + 1),
                        database_id: None,
                        commit_id: None,
                        author,
                        author_association: AuthorAssociation::Member,
                        body: body.to_string(),
                        created_at: Some(Utc::now()),
                    });
            }
            Ok(())
        })
    }

    fn resolve_review_thread<'a>(
        &'a self,
        _repo: &'a str,
        pr_number: u64,
        thread_id: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            if let Some(err) = guard.resolve_thread_error.clone() {
                return Err(AgentPortError::GitHub(err));
            }
            guard
                .resolved_threads
                .push((pr_number, thread_id.to_string()));
            if let Some(threads) = guard.pr_review_threads.get_mut(&pr_number)
                && let Some(t) = threads.iter_mut().find(|t| t.id == thread_id)
            {
                t.is_resolved = true;
            }
            Ok(())
        })
    }

    fn get_pr_conversation_comments<'a>(
        &'a self,
        _repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<PrConversationComment>, AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            guard.pr_conversation_calls += 1;
            if let Some((call, err)) = &guard.pr_conversation_error_on_call
                && *call == guard.pr_conversation_calls
            {
                return Err(AgentPortError::GitHub(err.clone()));
            }
            let comments = guard
                .pr_conversation_comments
                .get(&pr_number)
                .cloned()
                .unwrap_or_default();
            if let Some(update) = guard.after_pr_conversation_read.take() {
                update(&mut guard);
            }
            Ok(comments)
        })
    }

    fn get_needs_human_unlabel_events<'a>(
        &'a self,
        _repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<NeedsHumanUnlabelEvent>, AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            guard.needs_human_unlabel_calls += 1;
            Ok(guard
                .needs_human_unlabels
                .get(&pr_number)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn review_wait_history<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
        issue: u64,
    ) -> BoxFuture<'a, Result<ReviewWaitHistory, AgentPortError>> {
        Box::pin(async move {
            let pr_unlabels = self.get_needs_human_unlabel_events(repo, pr).await?;
            let mut state = self.0.lock().unwrap();
            let pr_eligible_since = *state
                .review_queue_since
                .get(&pr)
                .ok_or_else(|| AgentPortError::GitHub("missing needs-review application".into()))?;
            if let Some(at) = state.requeued_during_revalidation.take() {
                state.review_queue_since.insert(pr, at);
            }
            Ok(ReviewWaitHistory {
                pr_eligible_since,
                issue_eligible_since: state.issue_released_at.get(&issue).copied(),
                pr_unlabels,
            })
        })
    }

    fn needs_human_history<'a>(
        &'a self,
        _repo: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<Vec<NeedsHumanEvent>, AgentPortError>> {
        Box::pin(async move {
            Ok(self
                .0
                .lock()
                .unwrap()
                .hold_history
                .get(&number)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn user_has_write_permission<'a>(
        &'a self,
        _repo: &'a str,
        username: &'a str,
    ) -> BoxFuture<'a, Result<bool, AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            guard.permission_checks.push(username.to_string());
            Ok(guard
                .write_permission_users
                .iter()
                .any(|u| u.eq_ignore_ascii_case(username)))
        })
    }

    fn upsert_check_run<'a>(
        &'a self,
        repo: &'a str,
        request: &'a fabrica_core::check_run::CheckRunRequest<'a>,
    ) -> BoxFuture<
        'a,
        Result<fabrica_core::check_run::CheckRunResult, fabrica_core::check_run::CheckRunError>,
    > {
        Box::pin(async move {
            use fabrica_core::check_run::{CheckRunError, CheckRunResult};
            let plan = request
                .prepare(repo, &SecretRedactor::new())
                .unwrap()
                .plan(None);
            let mut state = self.0.lock().unwrap();
            state.published.extend(plan.payloads);
            let (check_run_id, gate_error) = match request.gate {
                fabrica_core::check_run::CheckGate::HumanMergeGate => {
                    if let Some(change) = state.after_gate_publication.take() {
                        change(&mut state);
                    }
                    (456, state.human_gate_publish_error)
                }
                fabrica_core::check_run::CheckGate::PeerReview if request.conclusion.is_some() => {
                    if let Some(change) = state.after_review_publication.take() {
                        change(&mut state);
                    }
                    (123, None)
                }
                _ => (123, None),
            };
            if let Some(status) = state
                .publish_errors
                .pop_front()
                .flatten()
                .or(state.publish_error)
                .or(request.conclusion.and(state.final_publish_error))
                .or(gate_error)
            {
                return Err(CheckRunError {
                    http_status: Some(status),
                    details: "publication denied: synthetic-private-value".into(),
                });
            }
            Ok(CheckRunResult {
                check_run_id,
                updated: state.published.len() > 1,
                annotations_count: plan.annotations_count,
            })
        })
    }

    fn get_check_runs<'a>(
        &'a self,
        _repo: &'a str,
        git_ref: &'a str,
        _include_commit_statuses: bool,
        _mode: CiReadMode,
    ) -> BoxFuture<'a, Result<Vec<CheckRunInfo>, AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            guard.check_runs_calls.push(git_ref.to_string());
            if let Some(change) = guard.on_first_check.take() {
                change(&mut guard);
            }
            let call = guard.check_runs_calls.len();
            if let Some((number, issues)) = guard.closing_issues_on_check.remove(&call) {
                let pr = guard
                    .open_prs
                    .iter_mut()
                    .find(|p| p.number == number)
                    .unwrap();
                pr.closing_issues = Some(issues);
            }
            if call == 2
                && let Some((number, labels)) = guard.labels_during_ci.take()
            {
                if let Some(issue) = guard.issues.get_mut(&number) {
                    issue.labels = labels;
                } else {
                    guard
                        .open_prs
                        .iter_mut()
                        .find(|p| p.number == number)
                        .unwrap()
                        .labels = labels;
                }
            }
            if let Some(seq) = guard.check_runs_results.get_mut(git_ref)
                && let Some(next) = seq.pop_front()
            {
                return next.map_err(AgentPortError::GitHub);
            }
            if let Some(err) = guard.check_runs_error.get(git_ref).cloned() {
                return Err(AgentPortError::GitHub(err));
            }
            if let Some(seq) = guard.check_runs_sequence.get_mut(git_ref)
                && let Some(next) = seq.pop_front()
            {
                return Ok(next);
            }
            Ok(guard.check_runs.get(git_ref).cloned().unwrap_or_default())
        })
    }

    fn get_failed_run_logs<'a>(
        &'a self,
        _repo: &'a str,
        run_id: u64,
    ) -> BoxFuture<'a, Result<String, AgentPortError>> {
        Box::pin(async move {
            Ok(self
                .0
                .lock()
                .unwrap()
                .failed_run_logs
                .get(&run_id)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn get_workflow_run_attempt<'a>(
        &'a self,
        _repo: &'a str,
        run_id: u64,
    ) -> BoxFuture<'a, Result<u32, AgentPortError>> {
        Box::pin(async move {
            let guard = self.0.lock().unwrap();
            if let Some(err) = guard.workflow_run_attempt_errors.get(&run_id).cloned() {
                return Err(AgentPortError::GitHub(err));
            }
            Ok(guard
                .workflow_run_attempts
                .get(&run_id)
                .copied()
                .unwrap_or(1))
        })
    }

    fn rerun_failed_workflow<'a>(
        &'a self,
        _repo: &'a str,
        run_id: u64,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            guard.rerun_workflows.push(run_id);
            if let Some(err) = guard.rerun_workflow_error.get(&run_id).cloned() {
                return Err(AgentPortError::GitHub(err));
            }
            guard
                .workflow_run_attempts
                .entry(run_id)
                .and_modify(|attempt| *attempt = attempt.saturating_add(1))
                .or_insert(2);
            Ok(())
        })
    }

    fn merge_pull_request<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        strategy: MergeStrategy,
        expected_head_sha: &'a str,
    ) -> BoxFuture<'a, Result<MergePullRequestResult, AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            guard.merge_pr_attempts = guard.merge_pr_attempts.saturating_add(1);
            assert!(
                !guard
                    .open_prs
                    .iter()
                    .any(|pr| pr.number == pr_number && pr.is_draft)
            );
            guard.gate_at_merge = guard.published.last().cloned();
            if let Some(Some(err_msg)) = guard.merge_pr_errors.pop_front() {
                return Err(AgentPortError::GitHub(err_msg));
            }
            if let Some(err) = guard.merge_pr_error.clone() {
                return Err(err);
            }
            guard
                .merged_prs
                .push((pr_number, strategy, expected_head_sha.to_string()));
            let pr = guard
                .open_prs
                .iter_mut()
                .find(|p| p.number == pr_number)
                .unwrap();
            pr.state = "MERGED".into();
            let pr = pr.clone();
            let merged = fabrica_core::delivery::DeliveryMerge {
                sha: "9".repeat(40),
                at: guard.merge_clock.as_ref().map_or_else(
                    || Utc.with_ymd_and_hms(2026, 12, 10, 15, 30, 0).unwrap(),
                    |clock| clock.now_utc(),
                ),
            };
            guard.native.insert(
                pr_number,
                DeliveryPr {
                    repo: repo.into(),
                    created_at: Utc.with_ymd_and_hms(2026, 12, 10, 14, 0, 0).unwrap(),
                    head_repo: Some(repo.into()),
                    pr,
                    base_sha: "b".repeat(40),
                    merged: Some(merged),
                    auto_merge: RequestState::Absent,
                    queue: RequestState::Absent,
                    events: vec![],
                },
            );
            Ok(MergePullRequestResult {
                merge_commit_sha: "9".repeat(40),
            })
        })
    }

    fn close_issue<'a>(
        &'a self,
        _repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            guard.closed_issues.push(issue_number);
            if !guard.ignore_close
                && let Some(issue) = guard.issues.get_mut(&issue_number)
            {
                issue.state = "closed".to_string();
                issue.state_reason = Some("completed".into());
            }
            Ok(())
        })
    }

    fn close_superseded_issue<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            self.close_issue(repo, issue_number).await?;
            self.0
                .lock()
                .unwrap()
                .issues
                .get_mut(&issue_number)
                .unwrap()
                .state_reason = Some("not_planned".into());
            Ok(())
        })
    }

    fn list_issues_updated_since<'a>(
        &'a self,
        _: &'a str,
        _: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<AgentIssue>, AgentPortError>> {
        Box::pin(async { Ok(self.0.lock().unwrap().issues.values().cloned().collect()) })
    }

    fn create_decomposition_child<'a>(
        &'a self,
        repo: &'a str,
        title: &'a str,
        body: &'a str,
        labels: &'a [String],
        issue_type: Option<&'a str>,
    ) -> BoxFuture<'a, Result<CreatedIssue, AgentPortError>> {
        self.0
            .lock()
            .unwrap()
            .child_types
            .push(issue_type.map(str::to_owned));
        self.create_issue(repo, title, body, labels, &[])
    }

    fn apply_issue_link<'a>(
        &'a self,
        _: &'a str,
        link: IssueLinkMutation,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async move {
            let mut state = self.0.lock().unwrap();
            if state.fail_link == Some(link) {
                return Err(AgentPortError::GitHub("link failed".into()));
            }
            state.links.push(link);
            Ok(())
        })
    }

    fn create_issue_once<'a>(
        &'a self,
        repo: &'a str,
        title: &'a str,
        body: &'a str,
        labels: &'a [String],
        assignees: &'a [String],
    ) -> BoxFuture<'a, Result<CreatedIssue, AgentPortError>> {
        Box::pin(async move {
            let created = self
                .create_issue(repo, title, body, labels, assignees)
                .await?;
            let mut issue = base_issue(created.number, &[], &[]);
            issue.author = Some(Actor::human("agent-alpha"));
            issue.body = body.into();
            let interrupted = {
                let mut state = self.0.lock().unwrap();
                state.issues.insert(created.number, issue);
                state.interrupt_followup_post
            };
            if interrupted {
                std::future::pending::<()>().await;
            }
            Ok(created)
        })
    }

    fn create_issue<'a>(
        &'a self,
        repo: &'a str,
        title: &'a str,
        body: &'a str,
        labels: &'a [String],
        assignees: &'a [String],
    ) -> BoxFuture<'a, Result<CreatedIssue, AgentPortError>> {
        Box::pin(async move {
            let mut guard = self.0.lock().unwrap();
            if guard.create_issue_failures_remaining > 0 {
                guard.create_issue_failures_remaining -= 1;
                return Err(AgentPortError::GitHub("issue creation failed".into()));
            }
            if guard.next_issue_number == 0 {
                guard.next_issue_number = 500;
            }
            let num = guard.next_issue_number;
            guard.next_issue_number += 1;
            guard.created_issues.push((
                num,
                title.to_string(),
                body.to_string(),
                labels.to_vec(),
                assignees.to_vec(),
            ));
            Ok(CreatedIssue {
                number: num,
                database_id: Some(1000 + num),
                url: format!("https://github.com/{repo}/issues/{num}"),
            })
        })
    }
}

pub(super) struct FakeBacklog {
    pub(super) labeled_items: Mutex<Vec<LabeledBacklogItem>>,
    pub(super) scan_results: Mutex<VecDeque<BacklogScanResult>>,
    pub(super) fallback_scan: Mutex<BacklogScanResult>,
    pub(super) mutation_statuses: Mutex<VecDeque<BacklogMutationStatus>>,
    pub(super) mutation_results: Mutex<VecDeque<Result<BacklogMutationStatus, AgentPortError>>>,
    pub(super) mutation_wait: Option<Arc<FakeRuntime>>,
    pub(super) recorded_mutations: Mutex<Vec<BacklogMutation>>,
    pub(super) recorded_dependency_sources: Mutex<Vec<DependencySource>>,
    pub(super) probe_results: Mutex<VecDeque<Result<WorkGraphCapabilities, AgentPortError>>>,
    pub(super) probe_calls: AtomicUsize,
}

impl FakeBacklog {
    pub(super) fn new(
        scan: BacklogScanSnapshot,
        statuses: Vec<BacklogMutationStatus>,
    ) -> Arc<Self> {
        Arc::new(Self {
            labeled_items: Mutex::default(),
            scan_results: Mutex::new(VecDeque::new()),
            fallback_scan: Mutex::new(BacklogScanResult::Ready(scan, BacklogOwners::default())),
            mutation_statuses: Mutex::new(statuses.into()),
            mutation_results: Mutex::new(VecDeque::new()),
            mutation_wait: None,
            recorded_mutations: Mutex::new(Vec::new()),
            recorded_dependency_sources: Mutex::new(Vec::new()),
            probe_results: Mutex::new(VecDeque::new()),
            probe_calls: AtomicUsize::new(0),
        })
    }

    pub(super) fn with_scans(
        scans: Vec<BacklogScanSnapshot>,
        statuses: Vec<BacklogMutationStatus>,
    ) -> Arc<Self> {
        let fallback = scans.last().cloned().unwrap_or_default();
        Arc::new(Self {
            labeled_items: Mutex::default(),
            scan_results: Mutex::new(
                scans
                    .into_iter()
                    .map(|scan| BacklogScanResult::Ready(scan, BacklogOwners::default()))
                    .collect(),
            ),
            fallback_scan: Mutex::new(BacklogScanResult::Ready(fallback, BacklogOwners::default())),
            mutation_statuses: Mutex::new(statuses.into()),
            mutation_results: Mutex::new(VecDeque::new()),
            mutation_wait: None,
            recorded_mutations: Mutex::new(Vec::new()),
            recorded_dependency_sources: Mutex::new(Vec::new()),
            probe_results: Mutex::new(VecDeque::new()),
            probe_calls: AtomicUsize::new(0),
        })
    }

    pub(super) fn with_mutation_results(
        self: Arc<Self>,
        results: Vec<Result<BacklogMutationStatus, AgentPortError>>,
    ) -> Arc<Self> {
        *self.mutation_results.lock().unwrap() = results.into();
        self
    }

    pub(super) fn with_probe_results(
        self: Arc<Self>,
        results: Vec<Result<WorkGraphCapabilities, AgentPortError>>,
    ) -> Arc<Self> {
        *self.probe_results.lock().unwrap() = results.into();
        self
    }
}

impl BacklogPort for FakeBacklog {
    fn apply_handoff_mutation<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
        config: &'a FabricaConfig,
        mutation: &'a BacklogMutation,
        guard: &'a dyn fabrica_core::agent::HandoffGuard,
        corr: &'a CorrelationContext,
    ) -> BoxFuture<'a, Result<BacklogMutationStatus, AgentPortError>> {
        Box::pin(async move {
            if !guard.revalidate().await? {
                return Ok(BacklogMutationStatus::AbortedIneligible {
                    reason: "changed".into(),
                    claim_rolled_back: false,
                });
            }
            self.apply_mutation(repo, target, config, mutation, corr)
                .await
        })
    }

    fn tier1_backlog<'a>(
        &'a self,
        _: &'a str,
        _: &'a BacklogTarget,
        owner_login: &'a str,
    ) -> BoxFuture<'a, Result<Tier1Backlog, AgentPortError>> {
        Box::pin(async move {
            let rows = self.labeled_items.lock().unwrap();
            let owned = rows
                .iter()
                .filter(|item| item.row.owner.as_deref() == Some(owner_login))
                .map(|item| EligibleBacklogItem {
                    issue_number: item.row.issue_number,
                    subsystems: item.row.subsystems.clone(),
                })
                .collect();
            let priority = rows
                .iter()
                .enumerate()
                .map(|(i, item)| (item.row.issue_number, i))
                .collect();
            Ok(Tier1Backlog { owned, priority })
        })
    }

    fn list_labeled_backlog_items<'a>(
        &'a self,
        _: &'a str,
        _: &'a BacklogTarget,
        label: &'a str,
    ) -> BoxFuture<'a, Result<Vec<LabeledBacklogItem>, AgentPortError>> {
        Box::pin(async move {
            assert_eq!(label, LABEL_NEEDS_CLARIFICATION);
            Ok(self
                .labeled_items
                .lock()
                .unwrap()
                .iter()
                .filter(|item| has_any_label_ci(&item.labels, &[label]))
                .cloned()
                .collect())
        })
    }

    fn prerequisite_edges<'a>(
        &'a self,
        _: &'a str,
        _: &'a BacklogTarget,
    ) -> BoxFuture<'a, Result<BTreeMap<u64, Vec<u64>>, AgentPortError>> {
        Box::pin(async { Ok(BTreeMap::from([(11, vec![]), (12, vec![11]), (17, vec![])])) })
    }

    fn scan_backlog<'a>(
        &'a self,
        _repo: &'a str,
        _target: &'a BacklogTarget,
        dependency_source: fabrica_core::backlog::DependencySource,
        _corr: &'a CorrelationContext,
    ) -> BoxFuture<'a, Result<BacklogScanResult, AgentPortError>> {
        Box::pin(async move {
            self.recorded_dependency_sources
                .lock()
                .unwrap()
                .push(dependency_source);
            if let Some(next) = self.scan_results.lock().unwrap().pop_front() {
                Ok(next)
            } else {
                Ok(self.fallback_scan.lock().unwrap().clone())
            }
        })
    }

    fn apply_mutation<'a>(
        &'a self,
        _repo: &'a str,
        _target: &'a BacklogTarget,
        _config: &'a FabricaConfig,
        mutation: &'a BacklogMutation,
        _corr: &'a CorrelationContext,
    ) -> BoxFuture<'a, Result<BacklogMutationStatus, AgentPortError>> {
        Box::pin(async move {
            if let Some(clock) = &self.mutation_wait {
                clock.sleep_or_shutdown(Duration::from_secs(10)).await;
            }
            self.recorded_mutations
                .lock()
                .unwrap()
                .push(mutation.clone());
            if let Some(next) = self.mutation_results.lock().unwrap().pop_front() {
                return next;
            }
            let next = self
                .mutation_statuses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(BacklogMutationStatus::Updated {
                    verify_retries: 0,
                    no_op: false,
                });
            Ok(next)
        })
    }

    fn probe_work_graph_capabilities<'a>(
        &'a self,
        _repo: &'a str,
    ) -> BoxFuture<'a, Result<WorkGraphCapabilities, AgentPortError>> {
        Box::pin(async move {
            self.probe_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(next) = self.probe_results.lock().unwrap().pop_front() {
                next
            } else {
                Ok(WorkGraphCapabilities {
                    repo_owner_type: fabrica_core::telemetry::RepoOwnerType::User,
                    blocked_by: true,
                    blocked_by_unavailable_reason: None,
                })
            }
        })
    }
}

struct FakeWorktreeLease {
    path: PathBuf,
    review_dir: Option<tempfile::TempDir>,
    base_sha: String,
    branch: Option<String>,
    reaped: Vec<fabrica_core::worktree::ReapedWorktree>,
    live_counter: Arc<AtomicUsize>,
    cleaned: AtomicBool,
    fail_cleanup: bool,
}

impl FakeWorktreeLease {
    fn new(
        path: PathBuf,
        base_sha: String,
        branch: Option<String>,
        live_counter: Arc<AtomicUsize>,
    ) -> Self {
        live_counter.fetch_add(1, Ordering::SeqCst);
        Self {
            path,
            review_dir: None,
            base_sha,
            branch,
            reaped: Vec::new(),
            live_counter,
            cleaned: AtomicBool::new(false),
            fail_cleanup: false,
        }
    }

    fn with_reaped(mut self, reaped: Vec<fabrica_core::worktree::ReapedWorktree>) -> Self {
        self.reaped = reaped;
        self
    }
}

impl Drop for FakeWorktreeLease {
    fn drop(&mut self) {
        if !self.cleaned.swap(true, Ordering::SeqCst) {
            self.live_counter.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl WorktreeLease for FakeWorktreeLease {
    fn path(&self) -> &Path {
        &self.path
    }
    fn base_sha(&self) -> &str {
        &self.base_sha
    }
    fn branch(&self) -> Option<&str> {
        self.branch.as_deref()
    }
    fn reaped_worktrees(&self) -> &[fabrica_core::worktree::ReapedWorktree] {
        &self.reaped
    }
    fn cleanup(self: Box<Self>) -> Result<(), AgentPortError> {
        if self.fail_cleanup {
            return Err(AgentPortError::Git("cleanup failed".into()));
        }
        Ok(())
    }
}

pub(super) struct FakeGitWorkspace {
    pub(super) refreshed_config_yaml: Mutex<Option<String>>,
    pub(super) origin_files: HashMap<String, String>,
    pub(super) refresh_config_calls: AtomicUsize,
    pub(super) prompt_overrides: Mutex<PromptOverrides>,
    pub(super) live_worktrees: Arc<AtomicUsize>,
    pub(super) fail_detached_cleanup: AtomicBool,
    pub(super) fail_readiness: AtomicBool,
    pub(super) branch_probes: Mutex<Vec<String>>,
    pub(super) deleted_branches: Mutex<Vec<(String, String)>>,
    pub(super) delete_failure_tips: Mutex<VecDeque<Option<String>>>,
    pub(super) remote_branch: Mutex<Result<Option<String>, String>>,
    pub(super) pushed_branches: Mutex<Vec<String>>,
    pub(super) remote: Mutex<Option<Arc<FakeGitHub>>>,
    current_head: Mutex<String>,
    pub(super) head_shas: Mutex<VecDeque<String>>,
    pub(super) pr_diff: Mutex<PrDiffSnapshot>,
    pub(super) origin_main_ancestors: Mutex<VecDeque<bool>>,
    pub(super) origin_main_shas: Mutex<VecDeque<Result<Option<String>, String>>>,
    pub(super) merge_results: Mutex<VecDeque<MergeOriginMainResult>>,
    pub(super) merge_origin_main_calls: AtomicUsize,
    pub(super) merge_aborted_count: AtomicUsize,
    pub(super) reconstructed_worktree_count: AtomicUsize,
    pub(super) reconstruction_paths: Mutex<VecDeque<PathBuf>>,
    pub(super) committed_messages: Mutex<Vec<String>>,
    pub(super) commit_error: Mutex<Option<String>>,
    pub(super) startup_reap_calls: AtomicUsize,
    pub(super) startup_reaped: Mutex<Vec<fabrica_core::worktree::ReapedWorktree>>,
    pub(super) feature_reaped: Mutex<Vec<fabrica_core::worktree::ReapedWorktree>>,
}

impl FakeGitWorkspace {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            refreshed_config_yaml: Mutex::new(None),
            origin_files: HashMap::new(),
            refresh_config_calls: AtomicUsize::new(0),
            prompt_overrides: Mutex::new(PromptOverrides::default()),
            live_worktrees: Arc::new(AtomicUsize::new(0)),
            fail_detached_cleanup: AtomicBool::new(false),
            fail_readiness: AtomicBool::new(false),
            branch_probes: Mutex::new(Vec::new()),
            deleted_branches: Mutex::new(Vec::new()),
            delete_failure_tips: Mutex::new(VecDeque::new()),
            remote_branch: Mutex::new(Ok(None)),
            pushed_branches: Mutex::new(Vec::new()),
            remote: Mutex::new(None),
            current_head: Mutex::new(String::new()),
            head_shas: Mutex::new(VecDeque::new()),
            pr_diff: Mutex::new(PrDiffSnapshot {
                unified_diff: "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,3 @@\n fn a() {}\n+fn b() {}\n".to_string(),
                diff_stat: " src/lib.rs | 1 +\n".to_string(),
                changed_files: vec!["src/lib.rs".to_string()],
            }),
            origin_main_ancestors: Mutex::new(VecDeque::new()),
            origin_main_shas: Mutex::new(VecDeque::new()),
            merge_results: Mutex::new(VecDeque::new()),
            merge_origin_main_calls: AtomicUsize::new(0),
            merge_aborted_count: AtomicUsize::new(0),
            reconstructed_worktree_count: AtomicUsize::new(0),
            reconstruction_paths: Mutex::new(VecDeque::new()),
            committed_messages: Mutex::new(Vec::new()),
            commit_error: Mutex::new(None),
            startup_reap_calls: AtomicUsize::new(0),
            startup_reaped: Mutex::new(Vec::new()),
            feature_reaped: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn live_worktree_count(&self) -> usize {
        self.live_worktrees.load(Ordering::SeqCst)
    }
}

impl GitWorkspacePort for FakeGitWorkspace {
    fn verification_base(&self, _head: &str) -> Result<String, AgentPortError> {
        Ok("a".repeat(40))
    }

    fn verification_checkout(
        &self,
        sha: &str,
        overlay: Option<(&str, &str)>,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError> {
        let temp = tempfile::tempdir().unwrap();
        let mut lease = FakeWorktreeLease::new(
            temp.path().to_owned(),
            sha.into(),
            None,
            self.live_worktrees.clone(),
        );
        std::fs::create_dir(temp.path().join("tests")).unwrap();
        if let Some((head, path)) = overlay {
            assert_eq!(path, "tests/regression.rs");
            assert_eq!(head, "b".repeat(40));
            assert_eq!(sha, "a".repeat(40));
        }
        let source = if sha == "a".repeat(40) && overlay.is_none() {
            ""
        } else {
            "#[test] fn regression() { assert_eq!(sample::increment(3), 4); }"
        };
        std::fs::write(temp.path().join("tests/regression.rs"), source).unwrap();
        std::fs::create_dir(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/lib.rs"),
            if sha == "a".repeat(40) {
                "pub fn increment(n: u32) -> u32 { n }"
            } else {
                "pub fn increment(n: u32) -> u32 { n + 1 }"
            },
        )
        .unwrap();
        std::fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            temp.path().join("Cargo.lock"),
            "version = 4\n[[package]]\nname = \"sample\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        lease.review_dir = Some(temp);
        Ok(Box::new(lease))
    }

    fn uses_push_token_for(&self, repo: &str) -> bool {
        repo == "example-org/example-repo"
    }

    fn refresh_origin_main_config(&self) -> Result<Option<String>, AgentPortError> {
        self.refresh_config_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.refreshed_config_yaml.lock().unwrap().clone())
    }

    fn fetch_origin_main_sha(&self) -> Result<Option<String>, AgentPortError> {
        match self.origin_main_shas.lock().unwrap().pop_front() {
            Some(Ok(sha)) => Ok(sha),
            Some(Err(msg)) => Err(AgentPortError::Git(msg)),
            None => Ok(None),
        }
    }

    fn load_prompt_overrides(
        &self,
        _prompts_dir: &str,
        _stage: ReasoningStage,
    ) -> Result<PromptOverrides, AgentPortError> {
        Ok(self.prompt_overrides.lock().unwrap().clone())
    }

    fn origin_adr_blobs(&self) -> Result<BTreeMap<String, String>, AgentPortError> {
        Ok(BTreeMap::from([(
            "docs/adrs/0002-life.md".into(),
            "a".repeat(40),
        )]))
    }

    fn load_scoped_guides(
        &self,
        _changed_files: &[String],
    ) -> Result<ScopedGuideSources, AgentPortError> {
        Ok(ScopedGuideSources::default())
    }

    fn read_origin_main_file(&self, relative_path: &str) -> Option<String> {
        if let Some(file) = self.origin_files.get(relative_path) {
            return Some(file.clone());
        }
        match relative_path {
            "AGENTS.md" => Some("Synthetic AGENTS guide".to_string()),
            "docs/adrs/README.md" => Some(
                "| ADR | Title | Subsystems | Summary | Status |\n|---|---|---|---|---|\n\
                 | [0002](./0002-life.md) | Lifecycle | `agent` | Summary | Accepted |\n\
                 | [0099](./0099-late.md) | Late | `other` | Summary | Accepted |\n"
                    .to_string(),
            ),
            "docs/adrs/0002-life.md" => {
                Some("## Decision summary\n\n* Follow ADR 0002.\n".to_string())
            }
            "docs/adrs/0099-late.md" => Some(
                "<!--\n## Decision summary\n-->\nObsolete\n## Context\n\
                 ## Decision summary\n\n* Late<!-- note --> decision.\n# Context\nNot a rule."
                    .to_string(),
            ),
            _ => None,
        }
    }

    fn reap_stale_worktrees(
        &self,
    ) -> Result<Vec<fabrica_core::worktree::ReapedWorktree>, AgentPortError> {
        self.startup_reap_calls.fetch_add(1, Ordering::SeqCst);
        Ok(std::mem::take(&mut *self.startup_reaped.lock().unwrap()))
    }

    fn create_detached_readiness_worktree(
        &self,
        label: &str,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError> {
        if self.fail_readiness.load(Ordering::SeqCst) {
            return Err(AgentPortError::Git("checkout failed".into()));
        }
        let mut lease = FakeWorktreeLease::new(
            PathBuf::from(format!("/tmp/fake-wt/{label}")),
            "a".repeat(40),
            None,
            self.live_worktrees.clone(),
        );
        lease.fail_cleanup = self.fail_detached_cleanup.load(Ordering::SeqCst);
        Ok(Box::new(lease))
    }

    fn create_detached_review_worktree(
        &self,
        _pr_number: u64,
        head_sha: &str,
        _head_ref: &str,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "fn a() {}\r\nfn b() {}\r\n").unwrap();
        let mut lease = FakeWorktreeLease::new(
            dir.path().to_path_buf(),
            head_sha.to_string(),
            None,
            self.live_worktrees.clone(),
        );
        lease.review_dir = Some(dir);
        Ok(Box::new(lease))
    }

    fn delete_remote_branch(&self, branch: &str, expected_sha: &str) -> Result<(), AgentPortError> {
        let mut tip = self.remote_branch.lock().unwrap();
        assert_eq!(tip.as_ref().unwrap().as_deref(), Some(expected_sha));
        if let Some(after) = self.delete_failure_tips.lock().unwrap().pop_front() {
            *tip = Ok(after);
            return Err(AgentPortError::Git("remote delete failed".into()));
        }
        self.deleted_branches
            .lock()
            .unwrap()
            .push((branch.into(), expected_sha.into()));
        *tip = Ok(None);
        Ok(())
    }

    fn remote_branch_sha(&self, branch: &str) -> Result<Option<String>, AgentPortError> {
        self.branch_probes.lock().unwrap().push(branch.to_string());
        self.remote_branch
            .lock()
            .unwrap()
            .clone()
            .map_err(AgentPortError::Git)
    }

    fn create_feature_worktree(
        &self,
        issue_number: u64,
        title_or_slug: &str,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError> {
        let branch = issue_branch_name(issue_number, title_or_slug);
        let reaped = std::mem::take(&mut *self.feature_reaped.lock().unwrap());
        Ok(Box::new(
            FakeWorktreeLease::new(
                PathBuf::from(format!("/tmp/fake-wt/issue-{issue_number}")),
                "a".repeat(40),
                Some(branch),
                self.live_worktrees.clone(),
            )
            .with_reaped(reaped),
        ))
    }

    fn reconstruct_remote_pr_worktree(
        &self,
        remote_branch: &str,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError> {
        self.reconstructed_worktree_count
            .fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeWorktreeLease::new(
            self.reconstruction_paths
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    PathBuf::from(format!("/tmp/fake-wt/reconstruct-{remote_branch}"))
                }),
            "a".repeat(40),
            Some(remote_branch.to_string()),
            self.live_worktrees.clone(),
        )))
    }

    fn recover_pr_diff(
        &self,
        _pr_number: u64,
        _target_sha: &str,
        _head_sha: &str,
    ) -> Result<PrDiffSnapshot, AgentPortError> {
        Ok(self.pr_diff.lock().unwrap().clone())
    }

    fn compute_pr_diff(
        &self,
        _workdir: &Path,
        _base_branch: &str,
        _head_sha: &str,
    ) -> Result<PrDiffSnapshot, AgentPortError> {
        Ok(self.pr_diff.lock().unwrap().clone())
    }

    fn current_head_sha(&self, _workdir: &Path) -> Result<String, AgentPortError> {
        let head = self
            .head_shas
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "b".repeat(40));
        self.current_head.lock().unwrap().clone_from(&head);
        Ok(head)
    }

    fn is_working_tree_clean(&self, workdir: &Path) -> Result<bool, AgentPortError> {
        Ok(!workdir.join("untracked").exists())
    }

    fn commit_tracked_paths(
        &self,
        workdir: &Path,
        paths: &[&str],
        message: &str,
    ) -> Result<(), AgentPortError> {
        assert_eq!(paths, ["lib.rs"]);
        assert_eq!(
            std::fs::read_to_string(workdir.join(paths[0])).unwrap(),
            "  fixed\nend\n"
        );
        self.committed_messages.lock().unwrap().push(message.into());
        if let Some(error) = self.commit_error.lock().unwrap().take() {
            return Err(AgentPortError::Git(error));
        }
        self.head_shas.lock().unwrap().push_back("c".repeat(40));
        Ok(())
    }

    fn stage5c_target(
        &self,
        _pr_number: u64,
        _head_sha: &str,
        _head_ref: &str,
    ) -> Result<Stage5cTarget, AgentPortError> {
        Ok(Stage5cTarget {
            sha: "a".repeat(40),
            is_ancestor: self
                .origin_main_ancestors
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(true),
        })
    }

    fn is_sync_target_ancestor(
        &self,
        _workdir: &Path,
        target_sha: &str,
    ) -> Result<bool, AgentPortError> {
        assert_eq!(target_sha, "a".repeat(40));
        Ok(self
            .origin_main_ancestors
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(true))
    }

    fn merge_sync_target(
        &self,
        _workdir: &Path,
        target_sha: &str,
    ) -> Result<MergeOriginMainResult, AgentPortError> {
        assert_eq!(target_sha, "a".repeat(40));
        self.merge_origin_main_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .merge_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(MergeOriginMainResult::AlreadyUpToDate))
    }

    fn abort_merge(&self, _workdir: &Path) -> Result<(), AgentPortError> {
        self.merge_aborted_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn push_branch(
        &self,
        _workdir: &Path,
        branch: &str,
        _gh_token: Option<&SecretString>,
    ) -> Result<(), AgentPortError> {
        self.pushed_branches
            .lock()
            .unwrap()
            .push(branch.to_string());
        if let Some(remote) = self.remote.lock().unwrap().as_ref() {
            let mut state = remote.0.lock().unwrap();
            if state.reject_push {
                return Err(AgentPortError::Git("workflow push rejected".into()));
            }
            if let Some(pr) = state.open_prs.iter_mut().find(|pr| pr.head_ref == branch) {
                let number = pr.number;
                pr.head_sha.clone_from(&self.current_head.lock().unwrap());
                state.pr_mergeable.remove(&number);
                if let Some(meta) = state.mergeability_after_push.pop_front() {
                    state.pr_mergeable.insert(number, meta);
                }
            }
        }
        Ok(())
    }
}

pub(super) type StageCallback = Box<
    dyn FnMut(
            &FabricaConfig,
            &StageRunRequest,
            &mut IssueCreditBudget,
        ) -> Result<StageRunResult, StageRunError>
        + Send,
>;

pub(super) struct FakeStageRunner {
    pub(super) queue: Mutex<VecDeque<StageCallback>>,
    pub(super) invoked_stages: Mutex<Vec<(ReasoningStage, Option<u64>)>>,
}

impl FakeStageRunner {
    pub(super) fn new(callbacks: Vec<StageCallback>) -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(callbacks.into()),
            invoked_stages: Mutex::new(Vec::new()),
        })
    }
}

impl StageRunnerPort for FakeStageRunner {
    fn execute_stage<'a>(
        &'a self,
        config: &'a FabricaConfig,
        request: &'a StageRunRequest,
        issue_budget: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<StageRunResult, StageRunError>> {
        Box::pin(async move {
            self.invoked_stages
                .lock()
                .unwrap()
                .push((request.stage, request.correlation.pr_number));
            let mut cb = self
                .queue
                .lock()
                .unwrap()
                .pop_front()
                .expect("expected queued stage result");
            cb(config, request, issue_budget)
        })
    }
}

pub(super) struct FakeLocalChecks {
    pub(super) nextest: Mutex<VecDeque<(bool, fabrica_core::test_validity::CommandOutput)>>,
    results: Mutex<VecDeque<LocalGateCommandResult>>,
    pub(super) calls: Mutex<Vec<(String, CacheState)>>,
}

impl FakeLocalChecks {
    pub(super) fn new(results: Vec<LocalGateCommandResult>) -> Arc<Self> {
        Arc::new(Self {
            nextest: Mutex::default(),
            results: Mutex::new(results.into()),
            calls: Mutex::new(Vec::new()),
        })
    }
}

impl LocalCheckRunnerPort for FakeLocalChecks {
    fn run_nextest<'a>(
        &'a self,
        _workdir: &'a Path,
        _suite: &'a fabrica_core::config::RustTestSuite,
        list: bool,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<fabrica_core::test_validity::CommandOutput, AgentPortError>> {
        Box::pin(async move {
            let (expected, report) = self
                .nextest
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected nextest invocation");
            assert_eq!(list, expected);
            Ok(report)
        })
    }

    fn run_local_check<'a>(
        &'a self,
        _workdir: &'a Path,
        command: &'a str,
        _timeout: Duration,
        cache_state: CacheState,
        _config: &'a FabricaConfig,
    ) -> BoxFuture<'a, Result<LocalGateCommandResult, AgentPortError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push((command.to_string(), cache_state));
            Ok(self
                .results
                .lock()
                .unwrap()
                .pop_front()
                .expect("expected queued local check result"))
        })
    }
}

pub(super) fn base_issue(number: u64, assignees: &[&str], labels: &[&str]) -> AgentIssue {
    AgentIssue {
        number,
        database_id: Some(1000 + number),
        issue_type: None,
        title: format!("Implement feature #{number}"),
        body: "## Context\n\nDetails\n\n## Subsystems\n\n`agent`\n".to_string(),
        state: "open".to_string(),
        state_reason: None,
        created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 0, 0).unwrap()),
        author: Some(Actor::human("maintainer-alice")),
        author_user_type: Some(fabrica_core::marker::ActorUserType::User),
        labels: labels.iter().map(|s| (*s).to_string()).collect(),
        assignees: assignees.iter().map(|s| (*s).to_string()).collect(),
        is_pull_request: false,
    }
}

pub(super) fn ok_stage_result(output: StageOutput, credits: f64) -> StageRunResult {
    StageRunResult {
        exit_code: Some(0),
        parsed_output: Some(ParsedStageOutput {
            output,
            source: ExtractionSource::Sentinels,
            test_declarations: fabrica_core::test_validity::Declarations::default(),
        }),
        ..stage_result(StageOutcome::Success, credits)
    }
}

pub(super) fn stage_result(outcome: StageOutcome, credits: f64) -> StageRunResult {
    StageRunResult {
        session_id: "sess-1".to_string(),
        outcome,
        exit_code: None,
        parsed_output: None,
        repaired: false,
        duration_ms: 100,
        timing_totals: LocalTimingTotals::default(),
        usage: Some(CopilotUsage {
            ai_credits: Some(credits),
            ..Default::default()
        }),
        thrashing_alert: None,
        retained_log_dir: None,
        detail: None,
        issue_budget_exceeded: false,
        cancelled: false,
        observed_commands: vec![],
    }
}

pub(super) fn gate_result(passed: bool, exit_code: i32, tail: &str) -> LocalGateCommandResult {
    LocalGateCommandResult {
        command: "./tools/check".to_string(),
        category: CommandCategory::Check,
        command_fingerprint: "cmd:tools_check".to_string(),
        cache_state: CacheState::Cold,
        exit_code: Some(exit_code),
        passed,
        timed_out: false,
        cancelled: false,
        duration_ms: 250,
        output_tail: tail.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn make_runner(
    config: FabricaConfig,
    github: Arc<FakeGitHub>,
    backlog: Arc<FakeBacklog>,
    git: Arc<FakeGitWorkspace>,
    stage_runner: Arc<FakeStageRunner>,
    local_checks: Arc<FakeLocalChecks>,
    runtime: Arc<FakeRuntime>,
    telemetry: Arc<RecordingTelemetry>,
) -> IssueAgentRunner {
    make_runner_with_default_branch(
        config,
        "main",
        github,
        backlog,
        git,
        stage_runner,
        local_checks,
        runtime,
        telemetry,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn make_runner_with_default_branch(
    config: FabricaConfig,
    default_branch: &str,
    github: Arc<FakeGitHub>,
    backlog: Arc<FakeBacklog>,
    git: Arc<FakeGitWorkspace>,
    stage_runner: Arc<FakeStageRunner>,
    local_checks: Arc<FakeLocalChecks>,
    runtime: Arc<FakeRuntime>,
    telemetry: Arc<RecordingTelemetry>,
) -> IssueAgentRunner {
    *git.remote.lock().unwrap() = Some(github.clone());
    let ctx = RunnerContext {
        repo: "example-org/example-repo".to_string(),
        default_branch: default_branch.to_string(),
        backlog_target: BacklogTarget::Issue { issue_number: 1 },
        agent_login: "agent-alpha".to_string(),
        run_id: "run-test-1".to_string(),
        host_profile: HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        },
        copilot_home: None,
        gh_token: None,
        explicit_config_path: None,
        cli_overrides: CliOverrides::default(),
        env_overrides: EnvOverrides::default(),
    };
    let ports = RunnerPorts {
        github,
        backlog,
        git,
        decomposition_planner: Arc::new(decomposition::FakePlanner::default()),
        stage_runner,
        local_checks,
        runtime,
        metrics: telemetry.clone(),
        telemetry,
        redactor: Arc::new(RwLock::new(SecretRedactor::new())),
    };
    IssueAgentRunner::new(config, ctx, ports)
        .with_transient_retry_base_delay(Duration::from_millis(1))
}

pub(super) fn make_check(
    id: u64,
    name: &str,
    status: &str,
    conclusion: Option<&str>,
    run_id: Option<u64>,
) -> CheckRunInfo {
    CheckRunInfo {
        id,
        name: name.to_string(),
        kind: CiCheckKind::CheckRun,
        workflow_name: Some("CI".to_string()),
        status: status.to_string(),
        conclusion: conclusion.map(ToString::to_string),
        started_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 58, 0).unwrap()),
        completed_at: if status == "completed" {
            Some(Utc.with_ymd_and_hms(2026, 12, 10, 14, 59, 0).unwrap())
        } else {
            None
        },
        run_id,
        run_attempt: 1,
        runner_label: Some("ubuntu-latest".to_string()),
        details_url: None,
        description: None,
        app_slug: None,
    }
}

pub(super) fn green_ci() -> Vec<CheckRunInfo> {
    vec![make_check(1, "CI", "completed", Some("success"), None)]
}

pub(super) fn make_pr(
    number: u64,
    issue_number: u64,
    author: &str,
    head_sha: &str,
    labels: &[&str],
    assignees: &[&str],
) -> AgentPullRequest {
    AgentPullRequest {
        number,
        closing_issues: None,
        node_id: Some(format!("PR_{number}")),
        is_draft: false,
        title: format!("feat: resolve #{issue_number}"),
        body: format!("Summary\n\nCloses #{issue_number}"),
        state: "open".to_string(),
        head_ref: format!("issue/{issue_number}-work"),
        head_sha: head_sha.to_string(),
        base_ref: "main".to_string(),
        author: Some(author.to_string()),
        author_user_type: None,
        is_fork: false,
        labels: labels.iter().map(|s| (*s).to_string()).collect(),
        assignees: assignees.iter().map(|s| (*s).to_string()).collect(),
    }
}

pub(super) fn test_ctx() -> RunnerContext {
    RunnerContext {
        repo: "example-org/example-repo".to_string(),
        default_branch: "main".to_string(),
        backlog_target: BacklogTarget::Issue { issue_number: 1 },
        agent_login: "agent-alice".to_string(),
        run_id: "run-reconcile".to_string(),
        host_profile: HostProfile {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            cpu_count: 4,
            containerized: true,
        },
        copilot_home: None,
        gh_token: None,
        explicit_config_path: None,
        cli_overrides: CliOverrides::default(),
        env_overrides: EnvOverrides::default(),
    }
}
