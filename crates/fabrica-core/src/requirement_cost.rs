//! ADR 0032: attribute delivery and split costs to the last required merge.

use crate::decomposition::ParentDisposition;
use crate::delivery_cost::{
    DeliveryCostQuery, DeliveryEvidence, Invocation, InvocationKey, MAX_COST_ROWS, invocation_key,
};
use crate::marker::proposal_parent;
use crate::telemetry::{LogRecord, compute_issue_trace_id, events};
use crate::telemetry_api::{IssueLifecycleKey as Key, MAX_TOPOLOGY_UNITS, TelemetryStoreError};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub struct RequirementCostQuery {
    pub scope: DeliveryCostQuery,
    /// Independently verified facts, not inferred from the absence of telemetry.
    pub verified_unsplit: BTreeSet<Key>,
    /// (repository, child, parent). Native containment can corroborate but not authorize a split.
    pub native_parents: BTreeSet<(String, u64, u64)>,
}

impl RequirementCostQuery {
    pub fn validate(&self) -> Result<(), TelemetryStoreError> {
        self.scope.validate()?;
        if self.scope.author.is_some() {
            return Err(TelemetryStoreError::Validation(
                "requirement costs are repository-scoped; remove the author filter".into(),
            ));
        }
        if self.verified_unsplit.len() + self.native_parents.len() > MAX_TOPOLOGY_UNITS {
            return Err(TelemetryStoreError::Validation(
                "too many requirement links; narrow the repository scope".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct RequirementCostSnapshot {
    pub scope: DeliveryCostQuery,
    pub event_watermark: i64,
    pub expanded_issues: usize,
    pub evidence_rows: usize,
    /// Withheld on either row limit, including overflow during expansion.
    pub totals: Option<RequirementCostTotals>,
}

#[derive(Debug, Default)]
pub struct RequirementCostTotals {
    pub completed: u32,
    pub completed_at: BTreeMap<Key, DateTime<Utc>>,
    pub measured: u32,
    pub measured_credits: f64,
    pub partial_credits: f64,
    pub required_members: usize,
    pub measured_members: usize,
    pub invocations: usize,
    pub priced: usize,
    pub conflicted_invocations: usize,
    pub missing_planning: usize,
    pub untracked: usize,
    pub backfilling: usize,
    pub no_invocations: usize,
    pub pending: BTreeSet<Key>,
    pub ambiguous: BTreeSet<Key>,
    pub unpriced: BTreeSet<Key>,
}

impl RequirementCostTotals {
    pub fn credits_per_requirement(&self) -> Option<f64> {
        (self.measured > 0).then(|| self.measured_credits / f64::from(self.measured))
    }

    pub fn coverage(&self) -> Option<f64> {
        (self.completed > 0).then(|| f64::from(self.measured) / f64::from(self.completed))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Split {
    proposal: String,
    agent: String,
    disposition: ParentDisposition,
    children: BTreeSet<u64>,
}

#[derive(Default)]
struct Issue {
    parents: BTreeSet<u64>,
    children: BTreeSet<u64>,
    approval: Option<(String, String, DateTime<Utc>)>,
    materialized_at: Option<DateTime<Utc>>,
    split: Option<Split>,
    invalid: bool,
    delivery: Option<DeliveryEvidence>,
}

impl Issue {
    fn required(&self) -> bool {
        self.split
            .as_ref()
            .is_none_or(|s| s.disposition == ParentDisposition::RescopeParent)
    }

    fn ambiguous(&self) -> bool {
        self.invalid
            || self.parents.len() > 1
            || match &self.split {
                None => !self.children.is_empty() || self.approval.is_some(),
                Some(s) => {
                    self.children != s.children
                        || self.approval.as_ref().is_none_or(|(id, agent, at)| {
                            id != &s.proposal
                                || agent != &s.agent
                                || Some(*at) > self.materialized_at
                        })
                }
            }
    }
}

/// One trace seek and, for a required delivery, one PR seek. Replaced parents
/// need no lifecycle row: their trace follows the runner's deterministic key.
pub struct RequirementSource {
    pub repo: String,
    pub trace: String,
    pub pr: Option<u64>,
    pub through: DateTime<Utc>,
    pub events: Vec<LogRecord>,
    key: Key,
}

/// Both stores feed the same bounded graph, then batch only its selected call keys.
pub struct RequirementRead<'a> {
    query: &'a RequirementCostQuery,
    snapshot: RequirementCostSnapshot,
    issues: BTreeMap<Key, Issue>,
    plans: BTreeMap<Key, Vec<LogRecord>>,
    families: BTreeMap<Key, Vec<RequirementSource>>,
    totals: RequirementCostTotals,
}

impl<'a> RequirementRead<'a> {
    pub fn new(query: &'a RequirementCostQuery, watermark: i64, records: Vec<LogRecord>) -> Self {
        let mut read = Self {
            query,
            snapshot: RequirementCostSnapshot {
                scope: query.scope.clone(),
                event_watermark: watermark,
                expanded_issues: 0,
                evidence_rows: records.len(),
                totals: None,
            },
            issues: BTreeMap::new(),
            plans: BTreeMap::new(),
            families: BTreeMap::new(),
            totals: RequirementCostTotals::default(),
        };
        for (repo, child, parent) in &query.native_parents {
            if query.scope.repo.as_ref().is_none_or(|r| r == repo) {
                read.link(repo, *parent, *child);
                if read.overflow() {
                    return read;
                }
            }
        }
        for record in records {
            if read.overflow() {
                break;
            }
            read.observe(record);
        }
        read
    }

    fn link(&mut self, repo: &str, parent: u64, child: u64) {
        self.issues
            .entry((repo.into(), parent))
            .or_default()
            .children
            .insert(child);
        self.issues
            .entry((repo.into(), child))
            .or_default()
            .parents
            .insert(parent);
    }

    fn observe(&mut self, record: LogRecord) {
        let Some(n) = record.issue_number else { return };
        let key = (record.repo.clone(), n);
        let fields = &record.fields;
        let id = fields
            .get("proposal_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let valid = record.issue_trace_id == Some(compute_issue_trace_id(&record.repo, n))
            && !record.agent.is_empty()
            && record.pr_number.is_none();
        match record.event.as_str() {
            events::MARKER_REJECTED
                if fields.get("marker_kind").is_some_and(|v| v == "lineage") =>
            {
                self.issues.entry(key).or_default().invalid = true;
            }
            events::DECOMPOSITION_APPROVED => {
                let issue = self.issues.entry(key).or_default();
                // The runner performs the live permission check before emitting
                // this receipt. Do not accept an incomplete or self-approval row.
                let human = fields
                    .get("approver")
                    .and_then(|v| v.as_str())
                    .is_some_and(|login| {
                        crate::backlog::is_valid_github_login(login)
                            && !crate::diagnostics::is_bot_login(login)
                            && !login.eq_ignore_ascii_case(&record.agent)
                    });
                issue.invalid |= !valid || !human || proposal_parent(id) != Some(n);
                if let Some((proposal, agent, at)) = &mut issue.approval {
                    issue.invalid |= proposal != id || *agent != record.agent;
                    *at = (*at).min(record.ts);
                } else {
                    issue.approval = Some((id.into(), record.agent, record.ts));
                }
            }
            events::DECOMPOSITION_MATERIALIZED => {
                // Keep identifiable children connected even on malformed/conflicting
                // receipts, so a bad link cannot turn them into independent roots.
                let raw = fields
                    .get("child_issues")
                    .and_then(|v| v.as_array())
                    .map_or(&[][..], Vec::as_slice);
                let mut children = BTreeSet::new();
                for child in raw.iter().filter_map(serde_json::Value::as_u64) {
                    self.link(&key.0, n, child);
                    children.insert(child);
                    if self.overflow() {
                        return;
                    }
                }
                let issue = self.issues.entry(key.clone()).or_default();
                issue.invalid |= !valid
                    || proposal_parent(id) != Some(n)
                    || !(2..=8).contains(&children.len())
                    || children.len() != raw.len()
                    || children.contains(&0)
                    || children.contains(&n);
                let Some(disposition) = fields
                    .get("parent_disposition")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                else {
                    issue.invalid = true;
                    return;
                };
                let split = Split {
                    proposal: id.into(),
                    agent: record.agent.clone(),
                    disposition,
                    children,
                };
                issue.invalid |= issue.split.as_ref().is_some_and(|s| s != &split);
                issue.split = Some(split);
                issue.materialized_at = Some(
                    issue
                        .materialized_at
                        .map_or(record.ts, |ts| ts.min(record.ts)),
                );
            }
            events::DECOMPOSITION_STARTED
            | events::DECOMPOSITION_PROPOSED
            | events::DECOMPOSITION_CRITIQUE_COMPLETED
                if valid =>
            {
                self.plans.entry(key).or_default().push(record);
            }
            _ => {}
        }
    }

    pub fn overflow(&self) -> bool {
        self.issues.len() > MAX_TOPOLOGY_UNITS || self.snapshot.evidence_rows > MAX_COST_ROWS
    }

    /// Keys which can contribute even when their own merge predates `from`.
    pub fn earlier_keys(&self) -> Vec<&Key> {
        self.issues.keys().collect()
    }

    pub fn add_delivery(&mut self, unit: DeliveryEvidence) {
        let lc = &unit.lifecycle;
        let key = (lc.repo.clone(), lc.issue_number);
        let issue = self.issues.entry(key).or_default();
        issue.invalid |= unit.ambiguous
            || lc.pr_number.is_none_or(|p| p == 0)
            || lc.issue_trace_id != compute_issue_trace_id(&lc.repo, lc.issue_number);
        issue.delivery = Some(unit);
    }

    pub fn remaining(&self) -> usize {
        (MAX_COST_ROWS + 1).saturating_sub(self.snapshot.evidence_rows)
    }

    /// Walk connected components iteratively. In a connected graph with at most
    /// one parent per node, exactly one root rules out every cycle.
    pub fn select(&mut self) {
        if self.overflow() {
            return;
        }
        let query = self.query;
        let mut seen = BTreeSet::new();
        for seed in self.issues.keys() {
            if seen.contains(seed) {
                continue;
            }
            let mut stack = vec![seed.clone()];
            let mut members = Vec::new();
            let mut roots = Vec::new();
            let mut invalid = false;
            let mut pending = false;
            let mut last = None;
            while let Some(key) = stack.pop() {
                if !seen.insert(key.clone()) {
                    continue;
                }
                let issue = &self.issues[&key];
                if issue.parents.is_empty() {
                    roots.push(key.clone());
                }
                stack.extend(
                    issue
                        .parents
                        .union(&issue.children)
                        .map(|n| (key.0.clone(), *n)),
                );
                invalid |= issue.ambiguous();
                // ADR 0011 permits at most two levels of children.
                if issue.split.is_some()
                    && issue
                        .parents
                        .iter()
                        .any(|parent| !self.issues[&(key.0.clone(), *parent)].parents.is_empty())
                {
                    invalid = true;
                }
                if query.verified_unsplit.contains(&key) {
                    invalid |= !issue.parents.is_empty() || issue.split.is_some();
                } else if issue.parents.is_empty() && issue.split.is_none() {
                    invalid = true;
                }
                if let Some(split) = &issue.split
                    && self
                        .plans
                        .get(&key)
                        .is_some_and(|p| conflicting_proposal(split, p))
                {
                    invalid = true;
                }
                if issue.required() {
                    let merge = issue.delivery.as_ref().and_then(|d| d.lifecycle.merged_at);
                    pending |= merge.is_none();
                    last = last.max(merge);
                }
                members.push(key);
            }
            if invalid || roots.len() != 1 {
                if roots.is_empty() {
                    roots.push(seed.clone());
                }
                self.totals.ambiguous.extend(roots);
                continue;
            }
            let root = roots.pop().expect("one root");
            if pending {
                self.totals.pending.insert(root);
                continue;
            }
            let Some(completion) = last.filter(|t| *t >= query.scope.from && *t < query.scope.to)
            else {
                continue;
            };
            if members.iter().any(|key| {
                self.issues[key]
                    .materialized_at
                    .is_some_and(|at| at > completion)
            }) {
                self.totals.ambiguous.insert(root);
                continue;
            }
            let sources = members
                .into_iter()
                .map(|key| {
                    let issue = &self.issues[&key];
                    let delivery = issue.delivery.as_ref().filter(|_| issue.required());
                    RequirementSource {
                        repo: key.0.clone(),
                        trace: compute_issue_trace_id(&key.0, key.1),
                        pr: delivery.and_then(|d| d.lifecycle.pr_number),
                        through: delivery
                            .and_then(|d| d.lifecycle.merged_at)
                            .unwrap_or(completion),
                        events: Vec::new(),
                        key,
                    }
                })
                .collect();
            self.totals.completed_at.insert(root.clone(), completion);
            self.families.insert(root, sources);
        }
    }

    pub fn sources(&mut self) -> Vec<&mut RequirementSource> {
        self.families.values_mut().flatten().collect()
    }

    pub fn finish(mut self) -> RequirementCostSnapshot {
        self.snapshot.expanded_issues = self.issues.len();
        self.snapshot.evidence_rows += self
            .families
            .values()
            .flatten()
            .map(|s| s.events.len())
            .sum::<usize>();
        if self.overflow() {
            return self.snapshot;
        }
        let mut owners = BTreeMap::new();
        let mut costs = BTreeMap::new();
        for (root, sources) in &self.families {
            let mut cost = FamilyCost::default();
            for source in sources {
                let plans = self.plans.get(&source.key).map_or(&[][..], Vec::as_slice);
                cost.observe(source, &self.issues[&source.key], plans);
            }
            for key in cost.calls.keys() {
                if let Some(previous) = owners.insert((&root.0, *key), root) {
                    self.totals.ambiguous.insert(previous.clone());
                    self.totals.ambiguous.insert(root.clone());
                }
            }
            costs.insert(root, cost);
        }
        for (root, cost) in costs {
            if cost.invalid || self.totals.ambiguous.contains(root) {
                self.totals.ambiguous.insert(root.clone());
                self.totals.completed_at.remove(root);
            } else {
                cost.add_to(root, &mut self.totals);
            }
        }
        self.snapshot.totals = Some(self.totals);
        self.snapshot
    }
}

fn conflicting_proposal(split: &Split, plans: &[LogRecord]) -> bool {
    plans.iter().any(|e| {
        e.event == events::DECOMPOSITION_PROPOSED
            && e.fields
                .get("proposal_id")
                .is_some_and(|id| id == &split.proposal)
            && (e.agent != split.agent
                || e.fields
                    .get("child_count")
                    .and_then(serde_json::Value::as_u64)
                    != u64::try_from(split.children.len()).ok()
                || e.fields
                    .get("parent_disposition")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    != Some(split.disposition))
    })
}

struct PlanningWindow<'a> {
    start: DateTime<Utc>,
    proposal: &'a LogRecord,
    critiques: usize,
}

impl<'a> PlanningWindow<'a> {
    fn find(split: &Split, plans: &'a [LogRecord]) -> Option<Self> {
        let proposal = plans
            .iter()
            .filter(|e| {
                e.event == events::DECOMPOSITION_PROPOSED
                    && e.fields
                        .get("proposal_id")
                        .is_some_and(|id| id == &split.proposal)
            })
            .min_by_key(|e| e.ts)?;
        let same_run = |e: &&LogRecord| {
            e.run_id == proposal.run_id && e.agent == proposal.agent && e.ts <= proposal.ts
        };
        let start = plans
            .iter()
            .filter(same_run)
            .filter(|e| e.event == events::DECOMPOSITION_STARTED)
            .map(|e| e.ts)
            .max()?;
        let critiques = plans
            .iter()
            .filter(same_run)
            .filter(|e| e.ts >= start && e.event == events::DECOMPOSITION_CRITIQUE_COMPLETED)
            .filter_map(|e| e.fields.get("round")?.as_u64())
            .max()
            .map_or(0, |n| {
                usize::try_from(n).unwrap_or(usize::MAX).saturating_add(1)
            });
        Some(Self {
            start,
            proposal,
            critiques,
        })
    }

    fn includes(&self, e: &LogRecord) -> bool {
        e.agent == self.proposal.agent
            && e.run_id == self.proposal.run_id
            && (self.start..=self.proposal.ts).contains(&e.ts)
    }
}

#[derive(Default)]
struct FamilyCost<'a> {
    calls: BTreeMap<InvocationKey<'a>, Invocation<'a>>,
    tracked_members: Vec<BTreeSet<InvocationKey<'a>>>,
    untracked: usize,
    backfilling: usize,
    missing_planning: usize,
    invalid: bool,
}

impl<'a> FamilyCost<'a> {
    fn observe(&mut self, source: &'a RequirementSource, issue: &Issue, plans: &[LogRecord]) {
        let window = issue
            .split
            .as_ref()
            .and_then(|s| PlanningWindow::find(s, plans));
        let mut delivery = BTreeSet::new();
        let mut drafts = BTreeSet::new();
        let mut critiques = BTreeSet::new();
        for event in &source.events {
            let key = invocation_key(event);
            match event.stage.as_ref().map(crate::stage::StageId::as_str) {
                Some("followup") => continue,
                Some(stage @ ("decomposition" | "decomposition_critique")) => {
                    if !window.as_ref().is_some_and(|w| w.includes(event)) {
                        continue;
                    }
                    if stage == "decomposition" {
                        drafts.insert(key);
                    } else {
                        critiques.insert(key);
                    }
                }
                _ if issue.required() => {
                    delivery.insert(key);
                }
                Some("readiness") if window.as_ref().is_some_and(|w| event.ts <= w.start) => {}
                _ => continue,
            }
            self.invalid |= event.issue_number.is_some_and(|n| n != source.key.1)
                || event
                    .issue_trace_id
                    .as_ref()
                    .is_some_and(|t| t != &source.trace);
            self.calls.entry(key).or_default().observe(event);
        }
        if issue.split.is_some()
            && (window
                .is_none_or(|w| drafts.len() < w.critiques.max(1) || critiques.len() < w.critiques)
                || drafts
                    .iter()
                    .chain(&critiques)
                    .any(|k| self.calls[k].credits().is_none()))
        {
            self.missing_planning += 1;
        }
        if issue.required() {
            let unit = issue.delivery.as_ref().expect("completed member");
            if unit.lifecycle.has_runner_telemetry {
                self.tracked_members.push(delivery);
            } else if unit.backfilling {
                self.backfilling += 1;
            } else {
                self.untracked += 1;
            }
        }
    }

    fn add_to(self, root: &Key, totals: &mut RequirementCostTotals) {
        totals.completed += 1;
        let without_telemetry = self.untracked + self.backfilling;
        totals.required_members += self.tracked_members.len() + without_telemetry;
        totals.untracked += self.untracked;
        totals.backfilling += self.backfilling;
        totals.missing_planning += self.missing_planning;
        let mut incomplete = self.missing_planning > 0 || without_telemetry > 0;
        for member in &self.tracked_members {
            if !member.is_empty() && member.iter().all(|k| self.calls[k].credits().is_some()) {
                totals.measured_members += 1;
            } else {
                incomplete = true;
                totals.no_invocations += usize::from(member.is_empty());
            }
        }
        let mut sum = 0.0;
        totals.invocations += self.calls.len();
        for call in self.calls.values() {
            if let Some(credits) = call.credits() {
                totals.priced += 1;
                sum += credits;
            } else {
                totals.conflicted_invocations += usize::from(call.conflict);
                incomplete = true;
            }
        }
        if incomplete {
            totals.unpriced.insert(root.clone());
            totals.partial_credits += sum;
        } else {
            totals.measured += 1;
            totals.measured_credits += sum;
        }
    }
}
