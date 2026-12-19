//! Tier 1 discovery. Cursors schedule reads; only GitHub evidence can release work.

use super::{AgentError, Continuation, IssueAgentRunner};
use chrono::{DateTime, Utc};
use fabrica_core::agent::{AgentPullRequest, extract_pr_linked_issues_without_trace};
use fabrica_core::config::LogLevel;
use fabrica_core::delivery::{DeliveryCursor, DeliveryScan};
use fabrica_core::telemetry::LogRecord;
use serde_json::{Map, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

const PER_LANE: usize = 8;

type SaveCooldown = dyn Fn(DateTime<Utc>) -> std::io::Result<()> + Send + Sync;

#[derive(Default)]
pub(in crate::runner) struct Pending {
    resume_after: Option<DateTime<Utc>>,
    save_cooldown: Option<Box<SaveCooldown>>,
    cursor: Option<DeliveryCursor>,
    page: VecDeque<u64>,
    after_open: u64,
    next_scan: Option<DateTime<Utc>>,
    scan_failed: bool,
    held: BTreeMap<u64, Hold>,
    pub(in crate::runner) frozen: BTreeSet<u64>,
    pub(in crate::runner) issues: BTreeSet<u64>,
}

struct Hold {
    issues: BTreeSet<u64>,
    outcome: Continuation,
    next: DateTime<Utc>,
}

impl Pending {
    pub(in crate::runner) fn complete(&self) -> bool {
        !self.scan_failed
            && self.cursor.is_none()
            && self.page.is_empty()
            && self.held.values().all(|hold| !hold.issues.is_empty())
    }
}

impl IssueAgentRunner {
    /// Reuse the host singleton's metadata for scheduling only, never as proof of PR state.
    #[must_use]
    pub fn with_delivery_cooldown(
        mut self,
        resume_after: Option<DateTime<Utc>>,
        save: impl Fn(DateTime<Utc>) -> std::io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.pending.resume_after = resume_after;
        self.pending.save_cooldown = Some(Box::new(save));
        self
    }

    pub fn pending_continuation(&self, pr: u64) -> Option<&Continuation> {
        self.pending.held.get(&pr).map(|hold| &hold.outcome)
    }

    fn next_delivery_poll(&self) -> DateTime<Utc> {
        let delay = Duration::from_secs(self.config.polling.interval_seconds)
            .max(self.ports.github.delivery_retry_after());
        let now = self.ports.runtime.now_utc();
        chrono::Duration::from_std(delay)
            .ok()
            .and_then(|d| now.checked_add_signed(d))
            .unwrap_or(DateTime::<Utc>::MAX_UTC)
    }

    fn recovery_event(&self, number: Option<u64>, issue: Option<u64>, outcome: &Continuation) {
        let mut corr = self.base_corr();
        if let Some(number) = number {
            corr = self.pr_corr(issue, number, None);
        }
        let (level, action) = match outcome {
            Continuation::Human(reason) => (LogLevel::Warn, *reason),
            Continuation::Waiting => (LogLevel::Info, "waiting"),
            Continuation::Completion(_) => (LogLevel::Info, "completion"),
            Continuation::Update => (LogLevel::Info, "update"),
            Continuation::Ejected(_) => (LogLevel::Info, "ejected"),
            Continuation::Withdrawn => (LogLevel::Info, "withdrawn"),
            Continuation::Closed => (LogLevel::Warn, "closed_unmerged"),
        };
        self.ports.telemetry.emit(LogRecord::new(
            level,
            "delivery.recovery",
            &corr,
            self.ports.runtime.now_utc(),
            Map::from_iter([("action".into(), json!(action))]),
        ));
    }

    async fn pending_page(&mut self, now: DateTime<Utc>) {
        if !self.pending.page.is_empty() || self.pending.next_scan.is_some_and(|next| now < next) {
            return;
        }
        if !self.ports.github.delivery_retry_after().is_zero() {
            self.pending.scan_failed = true;
            self.pending.next_scan = Some(self.next_delivery_poll());
            return;
        }
        let page = self
            .ports
            .github
            .delivery_page(
                &self.ctx.repo,
                &self.ctx.agent_login,
                DeliveryScan::Pending,
                self.pending.cursor.as_ref(),
            )
            .await;
        self.pending.next_scan = Some(self.next_delivery_poll());
        if let Ok(page) = page {
            self.pending.scan_failed = false;
            self.pending.cursor = page.next;
            self.pending.page = page.numbers.into();
        } else {
            // A changing total invalidates the cursor. Never treat a partial scan as empty.
            self.pending.cursor = None;
            self.pending.scan_failed = true;
            self.recovery_event(None, None, &Continuation::Human("pending_scan_incomplete"));
        }
    }

    pub(in crate::runner) async fn reconcile_pending(
        &mut self,
        open: &[AgentPullRequest],
    ) -> Result<(), AgentError> {
        let now = self.ports.runtime.now_utc();
        if self.pending.resume_after.is_some_and(|at| now < at) {
            self.pending.scan_failed = true;
            self.pending.frozen.extend(
                open.iter()
                    .filter(|pr| pr.is_authored_by(&self.ctx.agent_login))
                    .map(|pr| pr.number),
            );
            return Ok(());
        }
        self.pending.resume_after = None;
        self.pending_page(now).await;
        // Reuse Stage 1's complete open list; reserve independent capacity for missing indexes.
        let authored: BTreeMap<_, _> = open
            .iter()
            .filter(|p| p.is_authored_by(&self.ctx.agent_login))
            .map(|pr| (pr.number, pr))
            .collect();
        let mut work = BTreeSet::new();
        for _ in 0..PER_LANE {
            let Some(n) = self.pending.page.pop_front() else {
                break;
            };
            work.insert(n);
        }
        let mut numbers: Vec<_> = authored
            .keys()
            .chain(self.pending.held.keys())
            .copied()
            .filter(|n| !work.contains(n) && self.pending.held.get(n).is_none_or(|h| now >= h.next))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let start = numbers.partition_point(|n| *n <= self.pending.after_open);
        numbers.rotate_left(start);
        for number in numbers.into_iter().take(PER_LANE) {
            self.pending.after_open = number;
            work.insert(number);
        }
        self.pending.frozen = authored.keys().copied().collect();
        for number in work {
            if self
                .pending
                .held
                .get(&number)
                .is_some_and(|hold| now < hold.next)
            {
                continue;
            }
            let mut issues = BTreeSet::new();
            if let Some(pr) = authored.get(&number) {
                issues.extend(extract_pr_linked_issues_without_trace(pr, &self.ctx.repo));
            }
            let result = if self.ports.runtime.is_shutdown()
                || !self.ports.github.delivery_retry_after().is_zero()
            {
                Some(Continuation::Human("delivery_deferred"))
            } else {
                match self.recover_delivery(number, &mut issues).await {
                    Ok(outcome) => outcome,
                    Err(_) => Some(Continuation::Human("delivery_evidence_unverified")),
                }
            };
            if let Some(outcome) = result {
                if let Some(prior) = self.pending.held.get(&number) {
                    issues.extend(&prior.issues);
                }
                self.recovery_event(Some(number), issues.first().copied(), &outcome);
                self.pending.held.insert(
                    number,
                    Hold {
                        issues,
                        outcome,
                        next: self.next_delivery_poll(),
                    },
                );
            } else {
                self.pending.held.remove(&number);
                self.pending.frozen.remove(&number);
            }
        }
        self.pending.issues.clear();
        for (number, hold) in &self.pending.held {
            self.pending.frozen.insert(*number);
            self.pending.issues.extend(&hold.issues);
        }
        for n in &self.pending.frozen {
            if let Some(pr) = authored.get(n) {
                self.pending
                    .issues
                    .extend(extract_pr_linked_issues_without_trace(pr, &self.ctx.repo));
            }
        }
        if let Some(save) = &self.pending.save_cooldown
            && let Some(until) = self
                .pending
                .held
                .values()
                .map(|h| h.next)
                .chain(self.pending.next_scan.filter(|_| !self.pending.complete()))
                .max()
        {
            save(until).map_err(|e| {
                AgentError::UnsupportedCapability(format!(
                    "cannot save delivery poll deadline: {e}"
                ))
            })?;
        }
        Ok(())
    }
}
