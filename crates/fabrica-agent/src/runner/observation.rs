//! A worker is admitted only after selection and joined before the next selector.
//! Each supervisor belongs to one repository; a reservation spans all PR heads.
use super::IssueAgentRunner;
use fabrica_core::agent::{
    AgentPortError, AgentPullRequest, AgentRuntimePort, ObservationPort, extract_pr_linked_issues,
};
use fabrica_core::config::{
    CiContext, LogLevel, MergeMode, ReconciliationConfig, ReconciliationMode,
};
use fabrica_core::convergence::{
    AuthoredPrDecision, AuthoredPrHold, CheckRunInfo, CiCheckStatus, CiReadMode, ForegroundReason,
    evaluate_authored_pr, summarize_head_ci,
};
use fabrica_core::marker::TrustedActorPolicy;
use fabrica_core::telemetry::{CorrelationContext, LogRecord, TelemetrySink, events};
use serde_json::{Map, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::Instant;

mod promotion;

const PAGE: usize = 100;
const SWEEP: Duration = Duration::from_secs(25);
const HOUR: Duration = Duration::from_secs(3600);

pub(super) struct Supervisor {
    github: Arc<dyn ObservationPort>,
    pub(super) revision: Option<String>,
    schedule: Arc<Mutex<Schedule>>,
    polling: watch::Sender<Polls>,
}

struct Candidate {
    number: u64,
    queued: Instant,
    closing_issues: Option<Vec<u64>>,
}

#[derive(Default)]
struct Schedule {
    pending: VecDeque<Candidate>,
    busy_pr: Option<u64>,
    draining: bool,
    writing: Option<(u64, watch::Receiver<()>)>,
    dispatched: BTreeMap<u64, String>,
    page: u32,
    next: Option<Instant>,
    failures: u32,
    calls: VecDeque<Instant>,
}

impl Schedule {
    fn enqueue(&mut self, prs: &[AgentPullRequest], author: &str) {
        let now = Instant::now();
        for pr in prs {
            if self.pending.len() == PAGE {
                break;
            }
            if pr.is_authored_by(author)
                && !pr.is_fork
                && !self.pending.iter().any(|key| key.number == pr.number)
            {
                self.pending.push_back(Candidate {
                    number: pr.number,
                    queued: now,
                    closing_issues: pr.closing_issues.clone(),
                });
            }
        }
    }
}

// The sole foreground poller always wins. Its results can inform observations,
// never the reverse, and never an uncached write fence.
#[derive(Default)]
struct Polls {
    recent: VecDeque<(String, Instant)>,
    current: Option<String>,
    latest: Option<(String, Arc<[CheckRunInfo]>)>,
}

pub(super) struct Poll<'a>(&'a watch::Sender<Polls>);

impl Poll<'_> {
    pub(super) fn complete(&self, checks: &[CheckRunInfo]) {
        let checks = Arc::from(checks);
        self.0.send_modify(|polls| {
            if let Some(head) = polls.current.take() {
                if polls.recent.len() == PAGE {
                    polls.recent.pop_front();
                }
                polls.recent.push_back((head.clone(), Instant::now()));
                polls.latest = Some((head, checks));
            }
        });
    }
}

impl Drop for Poll<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|polls| {
            polls.current = None;
        });
    }
}

impl IssueAgentRunner {
    #[must_use]
    pub fn with_observation(mut self, github: Arc<dyn ObservationPort>) -> Self {
        self.observer = Some(Supervisor {
            github,
            revision: self
                .ctx
                .explicit_config_path
                .as_ref()
                .map(|_| "pinned".into()),
            schedule: Arc::default(),
            polling: watch::channel(Polls::default()).0,
        });
        self
    }

    pub(super) fn foreground_poll(&self, head: &str) -> Option<Poll<'_>> {
        let observer = self.observer.as_ref()?;
        if self.config.reconciliation.mode == ReconciliationMode::Off {
            return None;
        }
        observer.polling.send_modify(|polls| {
            polls.current = Some(head.into());
        });
        Some(Poll(&observer.polling))
    }

    pub(super) async fn reserve_published_pr(&self, number: u64) {
        if let Some(observer) = &self.observer {
            let writer = {
                let mut schedule = observer.schedule.lock().expect("observation schedule");
                schedule.busy_pr = Some(number);
                schedule.writing.clone()
            };
            if let Some((key, mut done)) = writer
                && key == number
            {
                // The sender lives through read-back, including an ambiguous response.
                let _ = done.changed().await;
            }
        }
    }

    pub(super) fn seed_observation(&self, prs: &[AgentPullRequest]) {
        let Some(observer) = &self.observer else {
            return;
        };
        // Poll results are compatible only within the trusted policy generation
        // and foreground cycle that produced them.
        observer.polling.send_replace(Polls::default());
        let mut schedule = observer.schedule.lock().expect("observation schedule");
        if self.config.reconciliation.mode == ReconciliationMode::Off || observer.revision.is_none()
        {
            schedule.pending.clear();
            schedule.page = 0;
        } else if schedule.pending.is_empty() {
            let index = schedule.page.saturating_sub(1) as usize * PAGE;
            let offset = if index >= prs.len() { 0 } else { index };
            let end = (offset + PAGE).min(prs.len());
            schedule.enqueue(&prs[offset..end], &self.ctx.agent_login);
            schedule.page = if end < prs.len() {
                u32::try_from(end / PAGE + 1).unwrap_or(1)
            } else {
                1
            };
        }
    }

    pub(super) fn start_observation(
        &self,
        workers: Option<&mut JoinSet<()>>,
        issue: Option<u64>,
        pr: Option<&AgentPullRequest>,
    ) {
        let (Some(workers), Some(supervisor)) = (workers, &self.observer) else {
            return;
        };
        if self.config.reconciliation.mode == ReconciliationMode::Off
            || self.ports.runtime.is_shutdown()
        {
            return;
        }
        let Some(revision) = supervisor.revision.clone() else {
            self.ports.telemetry.emit(LogRecord::new(
                LogLevel::Warn,
                events::RECONCILIATION_RESULT,
                &self.base_corr(),
                self.ports.runtime.now_utc(),
                Map::from_iter([
                    ("mode".into(), json!(self.config.reconciliation.mode)),
                    ("reason".into(), json!("policy_unavailable")),
                ]),
            ));
            return;
        };
        {
            let mut state = supervisor.schedule.lock().expect("observation schedule");
            state.busy_pr = pr.map(|p| p.number);
            state.draining = false;
        }
        let worker = self.observation_worker(supervisor, revision, issue, pr);
        workers.spawn(worker.run());
    }

    fn observation_worker(
        &self,
        supervisor: &Supervisor,
        revision: String,
        issue: Option<u64>,
        pr: Option<&AgentPullRequest>,
    ) -> Worker {
        let policy = self.config.trusted_actor_policy(&self.ctx.agent_login);
        let backlog = self.ctx.backlog_target.issue_number();
        let mut busy_issues = self.pending.issues.clone();
        busy_issues.extend(issue);
        if let Some(pr) = pr {
            busy_issues.extend(extract_pr_linked_issues(
                pr,
                &self.ctx.repo,
                backlog,
                &policy,
            ));
        }
        Worker {
            frozen: self.pending.frozen.clone(),
            github: supervisor.github.clone(),
            clock: self.ports.runtime.clone(),
            telemetry: self.ports.telemetry.clone(),
            schedule: supervisor.schedule.clone(),
            polling: supervisor.polling.subscribe(),
            base: self.base_corr(),
            branch: self.ctx.default_branch.clone(),
            busy_issues,
            backlog,
            policy,
            reconciliation: self.config.reconciliation.clone(),
            revision,
            interval: Duration::from_secs(self.config.polling.ci_poll_interval_seconds.max(30)),
            draft: self.draft_lifecycle_enabled(),
            wait: self.config.review.wait_for_ci,
            statuses: self.config.checks.include_commit_statuses,
            merge_mode: self.config.merge.mode,
            redactor: self.ports.redactor.clone(),
            observed: if self.config.reconciliation.mode == ReconciliationMode::Enabled {
                self.observed_ci.clone()
            } else {
                // Advisory polls must not change foreground eligibility.
                Arc::new(Mutex::new(
                    self.observed_ci
                        .lock()
                        .expect("CI observations poisoned")
                        .clone(),
                ))
            },
        }
    }

    pub(super) async fn drain_observation(&self, mut workers: JoinSet<()>) {
        let settling = self.observer.as_ref().is_some_and(|observer| {
            let mut state = observer.schedule.lock().expect("observation schedule");
            state.draining = true;
            state.writing.is_some()
        });
        if !settling {
            workers.abort_all();
        }
        while let Some(result) = workers.join_next().await {
            if result.is_err_and(|e| !e.is_cancelled()) {
                // The sole writer has exited. Keep its dispatched intent quarantined,
                // but don't block unrelated PRs behind a dead worker next cycle.
                if let Some(observer) = &self.observer {
                    observer
                        .schedule
                        .lock()
                        .expect("observation schedule")
                        .writing = None;
                }
                self.ports.telemetry.emit(LogRecord::new(
                    LogLevel::Warn,
                    events::RECONCILIATION_RESULT,
                    &self.base_corr(),
                    self.ports.runtime.now_utc(),
                    Map::from_iter([
                        ("reason".into(), json!("worker_failed")),
                        ("mode".into(), json!(self.config.reconciliation.mode)),
                    ]),
                ));
            }
        }
    }
}

struct Worker {
    frozen: BTreeSet<u64>,
    github: Arc<dyn ObservationPort>,
    clock: Arc<dyn AgentRuntimePort>,
    telemetry: Arc<dyn TelemetrySink>,
    schedule: Arc<Mutex<Schedule>>,
    polling: watch::Receiver<Polls>,
    base: CorrelationContext,
    branch: String,
    busy_issues: BTreeSet<u64>,
    backlog: Option<u64>,
    policy: TrustedActorPolicy,
    reconciliation: ReconciliationConfig,
    revision: String,
    interval: Duration,
    draft: bool,
    wait: bool,
    statuses: bool,
    merge_mode: MergeMode,
    redactor: Arc<RwLock<fabrica_core::secret::SecretRedactor>>,
    observed: Arc<Mutex<BTreeMap<String, BTreeSet<CiContext>>>>,
}

impl Worker {
    async fn run(self) {
        loop {
            let due = *self
                .schedule
                .lock()
                .expect("observation schedule")
                .next
                .get_or_insert_with(|| Instant::now() + self.clock.claim_jitter_duration());
            if self
                .clock
                .sleep_or_shutdown(due.saturating_duration_since(Instant::now()))
                .await
                || self.clock.is_shutdown()
            {
                return;
            }
            let start = Instant::now();
            self.schedule.lock().expect("observation schedule").next =
                start.checked_add(self.interval);
            let mut sweep = Sweep {
                worker: &self,
                start,
                requests: 0,
                ci: None,
                foreground: None,
                settling: false,
            };
            let result = sweep.run().await;
            if self.clock.is_shutdown()
                || self.schedule.lock().expect("observation schedule").draining
            {
                return;
            }
            sweep.emit(
                &self.base,
                if result.is_ok() { "complete" } else { "defer" },
                result.err().unwrap_or("sweep"),
                start,
                start,
                0,
            );
            if result == Err("policy_changed") {
                return;
            }
            let mut state = self.schedule.lock().expect("observation schedule");
            if result.is_ok() {
                state.failures = 0;
            } else {
                let delay = self
                    .interval
                    .saturating_mul(1 << state.failures)
                    .min(Duration::from_secs(300))
                    .max(self.interval)
                    + self.clock.claim_jitter_duration();
                state.failures = (state.failures + 1).min(4);
                state.next = Instant::now().checked_add(delay.max(self.github.retry_after()));
            }
        }
    }

    fn linkage(&self, pr: &AgentPullRequest) -> Option<u64> {
        let issues = extract_pr_linked_issues(pr, &self.base.repo, self.backlog, &self.policy);
        let number = *issues.first()?;
        (issues.len() == 1 && Some(number) != self.backlog && !self.busy_issues.contains(&number))
            .then_some(number)
    }
}

struct Sweep<'a> {
    worker: &'a Worker,
    start: Instant,
    requests: usize,
    ci: Option<(String, Arc<[CheckRunInfo]>)>,
    foreground: Option<&'a IssueAgentRunner>,
    settling: bool,
}

type Outcome<T> = Result<T, &'static str>;

impl Sweep<'_> {
    async fn read<T>(
        &mut self,
        future: impl Future<Output = Result<T, AgentPortError>>,
    ) -> Outcome<T> {
        let w = self.worker;
        if self.foreground.is_none() && !w.github.retry_after().is_zero() {
            return Err("rate_limit");
        }
        if !self.settling && w.clock.is_shutdown() {
            return Err("shutdown");
        }
        let remaining = SWEEP.checked_sub(self.start.elapsed()).ok_or("timeout")?;
        if self.foreground.is_none() {
            let mut state = w.schedule.lock().expect("observation schedule");
            while state.calls.front().is_some_and(|t| t.elapsed() >= HOUR) {
                state.calls.pop_front();
            }
            if state.calls.len() >= 1200 || self.requests >= 36 {
                return Err("budget");
            }
            state.calls.push_back(Instant::now());
            self.requests += 1;
        }
        if self.settling {
            return tokio::time::timeout(remaining, future)
                .await
                .map_err(|_| "timeout")?
                .map_err(|_| "read_failed");
        }
        tokio::select! {
            biased;
            shutdown = w.clock.sleep_or_shutdown(remaining) => Err(if shutdown { "shutdown" } else { "timeout" }),
            result = future => result.map_err(|_| "read_failed"),
        }
    }

    async fn run(&mut self) -> Outcome<()> {
        let w = self.worker;
        let repo = &w.base.repo;
        if w.revision != "pinned"
            && self.read(w.github.policy_revision(repo, &w.branch)).await? != w.revision
        {
            return Err("policy_changed");
        }
        let page = {
            let state = w.schedule.lock().expect("observation schedule");
            state.pending.is_empty().then_some(state.page)
        };
        if let Some(page) = page {
            let prs = self.read(w.github.open_page(repo, page)).await?;
            let mut state = w.schedule.lock().expect("observation schedule");
            state.page = if prs.len() == PAGE {
                page.saturating_add(1)
            } else {
                1
            };
            state.enqueue(&prs, &w.base.agent);
        }
        for _ in 0..2 {
            if w.schedule.lock().expect("observation schedule").draining {
                return Err("shutdown");
            }
            let key = w
                .schedule
                .lock()
                .expect("observation schedule")
                .pending
                .pop_front();
            let Some(key) = key else { break };
            let started = Instant::now();
            let before = self.requests;
            let mut corr = w.base.clone();
            corr.pr_number = Some(key.number);
            let result = self.observe(&key, &mut corr, started, before).await;
            let (action, reason) = result.unwrap_or_else(|e| ("defer", e));
            self.emit(&corr, action, reason, key.queued, started, before);
            if w.clock.is_shutdown() {
                return Err("shutdown");
            }
            result?;
        }
        Ok(())
    }

    async fn observe(
        &mut self,
        key: &Candidate,
        corr: &mut CorrelationContext,
        started: Instant,
        before: usize,
    ) -> Outcome<(&'static str, &'static str)> {
        let w = self.worker;
        let number = key.number;
        if w.frozen.contains(&number)
            || Some(number) == w.schedule.lock().expect("observation schedule").busy_pr
        {
            return Ok(("skip", "foreground_pr"));
        }
        let repo = &w.base.repo;
        let mut pr = self.read(w.github.pull_request(repo, number)).await?;
        if pr.number != number
            || pr.is_fork
            || !pr.is_authored_by(&w.base.agent)
            || pr.head_sha.len() != 40
            || !pr.head_sha.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Ok(("skip", "identity_changed"));
        }
        let Some(issue) = w.linkage(&pr) else {
            return Ok(("skip", "unrelated_not_verified"));
        };
        // A lightweight REST refresh must not silently override native closing
        // references already hydrated by foreground discovery.
        if key.closing_issues.is_some() && pr.closing_issues.is_none() {
            pr.closing_issues.clone_from(&key.closing_issues);
            if w.linkage(&pr) != Some(issue) {
                return Ok(("skip", "ambiguous_linkage"));
            }
            pr.closing_issues = None;
        }
        corr.issue_number = Some(issue);
        corr.head_sha = Some(pr.head_sha.clone());
        self.emit(corr, "attempt", "discovery", key.queued, started, before);
        let mut polling = w.polling.clone();
        let same_head = |polls: &Polls| {
            polls
                .current
                .as_ref()
                .is_some_and(|h| h.eq_ignore_ascii_case(&pr.head_sha))
                || polls.recent.iter().any(|(head, at)| {
                    head.eq_ignore_ascii_case(&pr.head_sha) && at.elapsed() < w.interval
                })
        };
        let checks = tokio::select! {
            biased;
            result = polling.wait_for(same_head) => {
                let polls = result.map_err(|_| "shutdown")?;
                let Some((head, checks)) = &polls.latest else { return Ok(("skip", "foreground_poll")); };
                if !head.eq_ignore_ascii_case(&pr.head_sha) || polls.current.is_some() {
                    return Ok(("skip", "foreground_poll"));
                }
                checks.clone()
            },
            result = async {
                if let Some((head, checks)) = &self.ci && *head == pr.head_sha {
                    return Ok(checks.clone());
                }
                let checks = self.checks(&pr.head_sha, CiReadMode::Poll).await?;
                Ok::<_, &'static str>(Arc::from(checks))
            } => result?,
        };
        self.ci = Some((pr.head_sha.clone(), checks.clone()));
        let live = self.read(w.github.pull_request(repo, number)).await?;
        if live != pr || Some(number) == w.schedule.lock().expect("observation schedule").busy_pr {
            return Ok(("skip", "stale_pr"));
        }
        let ci = summarize_head_ci(
            &checks,
            &w.reconciliation,
            w.observed
                .lock()
                .expect("CI observations poisoned")
                .entry(pr.head_sha.clone())
                .or_default(),
        );
        let decision = evaluate_authored_pr(
            &live,
            &w.base.agent,
            &w.branch,
            &pr.head_sha,
            &ci,
            w.draft,
            w.wait,
        );
        Ok(match decision {
            AuthoredPrDecision::EligibleForPromotion
                if w.reconciliation.mode == ReconciliationMode::Enabled =>
            {
                return self.promote(&live, corr).await;
            }
            AuthoredPrDecision::EligibleForPromotion if ci.status == CiCheckStatus::NotRequired => {
                ("would_promote", "ci_not_required")
            }
            AuthoredPrDecision::EligibleForPromotion => ("would_promote", "ci_passed"),
            AuthoredPrDecision::WaitForCi
                if ci.total_checks == 0
                    && w.reconciliation.ci.is_none()
                    && w.reconciliation.required_names.is_empty() =>
            {
                ("defer", "missing_ci_policy")
            }
            AuthoredPrDecision::WaitForCi => ("wait", "ci"),
            AuthoredPrDecision::WaitForPeer => ("wait", "peer"),
            AuthoredPrDecision::Foreground(ForegroundReason::BaseSync) => {
                ("foreground", "base_sync")
            }
            AuthoredPrDecision::Foreground(ForegroundReason::CiFailure) => {
                ("foreground", "ci_failure")
            }
            AuthoredPrDecision::Foreground(ForegroundReason::OffReviewQueue) => {
                ("foreground", "off_review_queue")
            }
            AuthoredPrDecision::Hold(reason) => (
                "skip",
                match reason {
                    AuthoredPrHold::NotAuthor => "not_author",
                    AuthoredPrHold::NotOpen => "not_open",
                    AuthoredPrHold::WrongBaseBranch => "wrong_base",
                    AuthoredPrHold::NeedsClarification => "needs_clarification",
                    AuthoredPrHold::NeedsHuman => "needs_human",
                    AuthoredPrHold::StaleHead => "stale_head",
                    AuthoredPrHold::DraftLifecycleDisabled => "draft_lifecycle_disabled",
                },
            ),
        })
    }

    fn emit(
        &self,
        corr: &CorrelationContext,
        action: &str,
        reason: &str,
        queued: Instant,
        started: Instant,
        before: usize,
    ) {
        let w = self.worker;
        let event = if action == "attempt" {
            events::RECONCILIATION_ATTEMPT
        } else {
            events::RECONCILIATION_RESULT
        };
        w.telemetry.emit(LogRecord::new(
            if action == "defer" {
                LogLevel::Warn
            } else {
                LogLevel::Info
            },
            event,
            corr,
            w.clock.now_utc(),
            Map::from_iter([
                ("mode".into(), json!(w.reconciliation.mode)),
                ("policy_revision".into(), json!(w.revision)),
                (
                    "scope".into(),
                    json!(if corr.pr_number.is_some() {
                        "pr"
                    } else {
                        "sweep"
                    }),
                ),
                ("action".into(), json!(action)),
                ("reason".into(), json!(reason)),
                (
                    "queue_age_ms".into(),
                    json!(started.duration_since(queued).as_millis()),
                ),
                ("duration_ms".into(), json!(started.elapsed().as_millis())),
                ("requests".into(), json!(self.requests - before)),
                (
                    "rate_delay_ms".into(),
                    json!(w.github.retry_after().as_millis()),
                ),
            ]),
        ));
    }
}
