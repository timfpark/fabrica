//! ADR 0032: classify completed calls on the activity clock, not the merge clock.

use crate::copilot::StageOutcome;
use crate::delivery_cost::{Invocation, MAX_COST_ROWS, invocation_key, model};
use crate::stage::StageId;
use crate::telemetry::{CopilotUsage, LogRecord};
use crate::telemetry_api::{
    IssueLifecycleStatus, IssueLifecycleSummary, MAX_TOPOLOGY_UNITS, StoredGitHubTimelineEvent,
    TelemetryStoreError,
};
use chrono::{DateTime, Duration, Utc};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone)]
pub struct ActivitySpendQuery {
    pub repo: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}

impl ActivitySpendQuery {
    pub fn validate(&self) -> Result<(), TelemetryStoreError> {
        if self.from >= self.to || self.to - self.from > Duration::days(90) {
            return Err(TelemetryStoreError::Validation(
                "activity spend requires from < to and at most 90 days".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SpendClass {
    PostMerge,
    Abandoned,
    Unsuccessful,
    Delivered,
    Pending,
    Unknown,
}

#[derive(Debug, Default)]
pub struct Spend {
    pub invocations: usize,
    pub missing_usage: usize,
    pub measured_credits: f64,
}

impl Spend {
    fn record(&mut self, credits: Option<f64>) {
        self.invocations += 1;
        if let Some(value) = credits {
            self.measured_credits += value;
        } else {
            self.missing_usage += 1;
        }
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SpendGroup {
    pub class: SpendClass,
    pub stage: Option<StageId>,
    pub model: Option<String>,
    pub agent: String,
}

#[derive(Debug)]
pub struct ActivitySpendTotals {
    /// Same-scope event totals before session replay and conflict exclusions.
    pub recorded: Spend,
    pub period: Spend,
    pub classes: BTreeMap<SpendClass, Spend>,
    pub groups: BTreeMap<SpendGroup, Spend>,
    pub conflicted_invocations: usize,
}

impl ActivitySpendTotals {
    #[must_use]
    pub fn share(&self, class: SpendClass) -> Option<f64> {
        (self.period.measured_credits > 0.0)
            .then(|| self.classes[&class].measured_credits / self.period.measured_credits)
    }
}

#[derive(Debug)]
pub struct ActivitySpendSnapshot {
    pub query: ActivitySpendQuery,
    pub event_watermark: i64,
    pub units: usize,
    pub evidence_rows: usize,
    /// No exact result when a read budget was exceeded.
    pub totals: Option<ActivitySpendTotals>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Link {
    Issue(u64),
    Trace(String),
    Pr(u64),
}

type LifecycleKey<'a> = (&'a str, Option<u64>, Option<&'a str>, Option<u64>);

fn link(call: &LogRecord) -> Option<(String, Link)> {
    let key = call
        .issue_number
        .map(Link::Issue)
        .or_else(|| {
            call.issue_trace_id
                .clone()
                .filter(|id| !id.is_empty())
                .map(Link::Trace)
        })
        .or_else(|| call.pr_number.map(Link::Pr))?;
    Some((call.repo.clone(), key))
}

#[derive(Default)]
struct Transition {
    closed: Option<DateTime<Utc>>,
    reopened: Option<DateTime<Utc>>,
    not_planned: bool,
    conflicting_reason: bool,
}

impl Transition {
    fn observe(&mut self, event: &StoredGitHubTimelineEvent) {
        let at = Some(event.occurred_at);
        if event.event_type == "reopened" {
            self.reopened = self.reopened.max(at);
        } else if event.event_type == "closed" && at >= self.closed {
            if at > self.closed {
                self.closed = at;
                self.not_planned = false;
                self.conflicting_reason = false;
            }
            if let Some(reason) = &event.state_reason {
                self.not_planned |= reason.eq_ignore_ascii_case("not_planned");
                self.conflicting_reason |= !reason.eq_ignore_ascii_case("not_planned");
            }
        }
    }

    fn still_closed(&self) -> bool {
        self.closed > self.reopened
    }
}

/// Batches only keys reached from the bounded completion window. A second
/// lifecycle for the same PR or trace makes that link ambiguous, not additive.
pub struct SpendEvidence {
    calls: Vec<LogRecord>,
    links: BTreeMap<(String, Link), BTreeSet<u64>>,
    lifecycles: BTreeMap<(String, u64), IssueLifecycleSummary>,
    replaced: BTreeSet<(String, u64)>,
    transitions: BTreeMap<(String, String, u64), Transition>,
    merges: BTreeMap<(String, u64), DateTime<Utc>>,
    lifecycle_rows: usize,
    evidence_rows: usize,
}

impl SpendEvidence {
    #[must_use]
    pub fn new(calls: Vec<LogRecord>) -> Self {
        Self {
            links: calls
                .iter()
                .filter_map(link)
                .map(|k| (k, BTreeSet::new()))
                .collect(),
            lifecycles: BTreeMap::new(),
            evidence_rows: calls.len(),
            calls,
            replaced: BTreeSet::new(),
            transitions: BTreeMap::new(),
            merges: BTreeMap::new(),
            lifecycle_rows: 0,
        }
    }

    fn units(&self) -> usize {
        self.links.len().max(self.lifecycle_rows)
    }

    #[must_use]
    pub fn remaining(&self) -> usize {
        if self.units() > MAX_TOPOLOGY_UNITS {
            return 0;
        }
        (MAX_COST_ROWS + 1).saturating_sub(self.evidence_rows)
    }

    #[must_use]
    pub fn lifecycle_limit(&self) -> usize {
        self.remaining()
            .min((MAX_TOPOLOGY_UNITS + 1).saturating_sub(self.lifecycle_rows))
    }

    #[must_use]
    pub fn lifecycle_keys(&self) -> Vec<LifecycleKey<'_>> {
        self.links
            .keys()
            .map(|(repo, key)| match key {
                Link::Issue(n) => (repo.as_str(), Some(*n), None, None),
                Link::Trace(t) => (repo.as_str(), None, Some(t.as_str()), None),
                Link::Pr(n) => (repo.as_str(), None, None, Some(*n)),
            })
            .collect()
    }

    pub fn add_lifecycle(&mut self, lc: IssueLifecycleSummary, replaced: bool) {
        let key = (lc.repo.clone(), lc.issue_number);
        if replaced {
            self.replaced.insert(key.clone());
        }
        for link in [
            Some(Link::Issue(lc.issue_number)),
            Some(Link::Trace(lc.issue_trace_id.clone())),
            lc.pr_number.map(Link::Pr),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(matches) = self.links.get_mut(&(lc.repo.clone(), link)) {
                matches.insert(lc.issue_number);
            }
        }
        self.lifecycles.insert(key, lc);
        self.lifecycle_rows += 1;
        self.evidence_rows += 1;
    }

    #[must_use]
    pub fn threads(&self) -> BTreeSet<(String, &'static str, u64)> {
        let mut keys = BTreeSet::new();
        for call in &self.calls {
            if let Some(pr) = call.pr_number {
                keys.insert((call.repo.clone(), "pr", pr));
            }
        }
        for lc in self.lifecycles.values() {
            keys.insert((lc.repo.clone(), "issue", lc.issue_number));
            if let Some(pr) = lc.pr_number {
                keys.insert((lc.repo.clone(), "pr", pr));
            }
        }
        keys
    }

    pub fn add_merge(&mut self, repo: String, pr: u64, at: DateTime<Utc>) {
        self.merges.insert((repo, pr), at);
        self.evidence_rows += 1;
    }

    pub fn add_transition(&mut self, ev: &StoredGitHubTimelineEvent) {
        self.evidence_rows += 1;
        if ev.event_type == "merged" {
            let pr = if ev.entity_type == "pr" {
                Some(ev.entity_number)
            } else {
                ev.pr_number
            };
            if let Some(pr) = pr {
                self.merges
                    .entry((ev.repo.clone(), pr))
                    .or_insert(ev.occurred_at);
            }
        } else if !ev.is_provisional() || ev.event_type == "reopened" {
            self.transitions
                .entry((ev.repo.clone(), ev.entity_type.clone(), ev.entity_number))
                .or_default()
                .observe(ev);
        }
    }

    fn classify(&self, call: &LogRecord) -> SpendClass {
        use SpendClass::{Abandoned, Delivered, Pending, PostMerge, Unknown, Unsuccessful};
        let Some(key) = link(call) else {
            return Unknown;
        };
        let matches = &self.links[&key];
        if matches.len() > 1 {
            return Unknown;
        }
        let lc = matches
            .first()
            .and_then(|n| self.lifecycles.get(&(call.repo.clone(), *n)));
        if let Some(lc) = lc
            && (call
                .issue_trace_id
                .as_ref()
                .is_some_and(|id| id != &lc.issue_trace_id)
                || call
                    .pr_number
                    .zip(lc.pr_number)
                    .is_some_and(|(a, b)| a != b))
        {
            return Unknown;
        }
        let pr = call.pr_number.or_else(|| lc?.pr_number);
        let merged = pr
            .and_then(|n| self.merges.get(&(call.repo.clone(), n)).copied())
            .or_else(|| {
                lc.filter(|l| l.status == IssueLifecycleStatus::Merged)?
                    .merged_at
            });
        if let Some(at) = merged {
            return if call.ts > at { PostMerge } else { Delivered };
        }
        if let Some(lc) = lc {
            if lc.status == IssueLifecycleStatus::Merged || lc.merged_at.is_some() {
                return Unknown;
            }
            if lc.status == IssueLifecycleStatus::Closed {
                if self.replaced.contains(&(lc.repo.clone(), lc.issue_number)) {
                    return Unknown;
                }
                let issue =
                    self.transitions
                        .get(&(lc.repo.clone(), "issue".into(), lc.issue_number));
                if issue.is_some_and(|t| {
                    t.still_closed()
                        && t.closed == lc.closed_at
                        && t.not_planned
                        && !t.conflicting_reason
                }) {
                    return Abandoned;
                }
            }
        }
        if lc.is_none_or(|l| l.status == IssueLifecycleStatus::Closed)
            && pr.is_some_and(|n| {
                self.transitions
                    .get(&(call.repo.clone(), "pr".into(), n))
                    .is_some_and(Transition::still_closed)
            })
        {
            return Abandoned;
        }
        if let Some(outcome) = call.fields.get("outcome")
            && (matches!(outcome.as_str(), Some("failed" | "cancelled"))
                || serde_json::from_value::<StageOutcome>(outcome.clone())
                    .is_ok_and(|o| !o.is_success()))
        {
            return Unsuccessful;
        }
        if lc.is_some_and(|l| l.status != IssueLifecycleStatus::Closed) {
            Pending
        } else {
            Unknown
        }
    }

    fn totals(&self, query: &ActivitySpendQuery) -> ActivitySpendTotals {
        use SpendClass::{Abandoned, Delivered, Pending, PostMerge, Unknown, Unsuccessful};
        let mut totals = ActivitySpendTotals {
            recorded: Spend::default(),
            period: Spend::default(),
            classes: [
                PostMerge,
                Abandoned,
                Unsuccessful,
                Delivered,
                Pending,
                Unknown,
            ]
            .into_iter()
            .map(|class| (class, Spend::default()))
            .collect(),
            groups: BTreeMap::new(),
            conflicted_invocations: 0,
        };
        let mut calls = BTreeMap::<_, Invocation>::new();
        for event in &self.calls {
            if query
                .model
                .as_deref()
                .is_none_or(|m| Some(m) == model(event))
            {
                totals
                    .recorded
                    .record(CopilotUsage::event_credits(&event.fields));
            }
            let call = calls.entry(invocation_key(event)).or_default();
            if let Some(previous) = call.completed {
                call.conflict |= previous.issue_number != event.issue_number
                    || previous.issue_trace_id != event.issue_trace_id
                    || previous.pr_number != event.pr_number
                    || previous.fields.get("outcome") != event.fields.get("outcome");
            }
            call.observe(event);
        }
        for call in calls.values() {
            let event = call.completed.expect("only completion events selected");
            let model = (!call.conflict).then(|| model(event)).flatten();
            if query.model.as_deref().is_some_and(|m| Some(m) != model) {
                continue;
            }
            let (class, credits) = if call.conflict {
                totals.conflicted_invocations += 1;
                (Unknown, None)
            } else {
                (
                    self.classify(event),
                    CopilotUsage::event_credits(&event.fields),
                )
            };
            let group = SpendGroup {
                class,
                stage: (!call.conflict).then(|| event.stage.clone()).flatten(),
                model: model.map(str::to_owned),
                agent: event.agent.clone(),
            };
            totals.period.record(credits);
            totals.classes.entry(class).or_default().record(credits);
            totals.groups.entry(group).or_default().record(credits);
        }
        totals
    }

    #[must_use]
    pub fn finish(self, query: ActivitySpendQuery, event_watermark: i64) -> ActivitySpendSnapshot {
        ActivitySpendSnapshot {
            totals: (self.remaining() > 0).then(|| self.totals(&query)),
            units: self.units(),
            evidence_rows: self.evidence_rows,
            query,
            event_watermark,
        }
    }
}
