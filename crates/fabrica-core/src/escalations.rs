//! Work-level escalation history derived from persisted evidence, not fleet state.

use crate::agent::{LABEL_NEEDS_CLARIFICATION, LABEL_NEEDS_HUMAN};
use crate::stage::StageId;
use crate::telemetry::{DiagnosticComment, DiagnosticTarget, EscalationCheck, LogRecord, events};
use crate::telemetry_api::{
    IssueLifecycleMap, IssueLifecycleStatus, PaginationQuery, StoredGitHubTimelineEvent,
    StoredTelemetryEvent, TelemetryStoreError,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationStatus {
    Outstanding,
    Resolved { at: DateTime<Utc> },
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum FleetEscalationState {
    Outstanding,
    Resolved,
    Unknown,
}

/// Safe references to the original work, independent of the current heartbeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FleetEscalationSummary {
    pub event_id: String,
    pub occurred_at: DateTime<Utc>,
    pub state: FleetEscalationState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<StageId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assigned_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic_comment: Option<DiagnosticComment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<EscalationCheck>,
}

impl From<Escalation> for FleetEscalationSummary {
    fn from(e: Escalation) -> Self {
        let (state, resolved_at) = match e.status {
            EscalationStatus::Outstanding => (FleetEscalationState::Outstanding, None),
            EscalationStatus::Resolved { at } => (FleetEscalationState::Resolved, Some(at)),
            EscalationStatus::Unknown => (FleetEscalationState::Unknown, None),
        };
        Self {
            event_id: e.event_id,
            occurred_at: e.occurred_at,
            state,
            resolved_at,
            issue_number: e.issue_number,
            issue_trace_id: e.issue_trace_id,
            pr_number: e.pr_number,
            stage: e.stage,
            reason_code: e.reason_code,
            label: e.label,
            assigned_to: e.assigned_to,
            diagnostic_comment: e.diagnostic_comment,
            checks: e.checks,
        }
    }
}

/// Selected work and outstanding work count, keyed by (repository, triggering agent).
pub type FleetEscalations = BTreeMap<(String, String), (FleetEscalationSummary, u64)>;

/// Confirmed outstanding handoffs for one repository and triggering agent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FleetEscalationPage {
    pub items: Vec<FleetEscalationSummary>,
    /// All outstanding work in this scope, including earlier pages.
    pub total: u64,
    /// Work with an original issue number across the entire matching set.
    pub issue_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

pub struct FleetEscalationQuery {
    pub repo: String,
    pub agent: String,
    pub before: Option<(DateTime<Utc>, String)>,
    limit: usize,
}

impl FleetEscalationQuery {
    pub fn new(
        repo: &str,
        agent: &str,
        pagination: &PaginationQuery,
    ) -> Result<Self, TelemetryStoreError> {
        let (repo, agent) = (repo.trim(), agent.trim());
        if repo.is_empty() || agent.is_empty() || repo.contains('\0') || agent.contains('\0') {
            return Err(TelemetryStoreError::Validation(
                "repo and agent must be nonblank and contain no NUL characters".into(),
            ));
        }
        let limit = pagination.limit.unwrap_or(50).min(500);
        if limit == 0 {
            return Err(TelemetryStoreError::Validation(
                "limit must be positive".into(),
            ));
        }
        let before = if let Some(cursor) = &pagination.cursor {
            let invalid =
                || TelemetryStoreError::Validation("invalid Fleet escalation cursor".into());
            let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
            let (r, a, at, id): (String, String, DateTime<Utc>, String) =
                serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            if r != repo || a != agent || id.trim().is_empty() || id.contains('\0') {
                return Err(invalid());
            }
            Some((at, id))
        } else {
            None
        };
        Ok(Self {
            repo: repo.into(),
            agent: agent.into(),
            before,
            limit,
        })
    }

    /// Fetch one extra row to detect another page without counting the remaining suffix.
    pub fn fetch_limit(&self) -> usize {
        self.limit + 1
    }

    pub fn finish(
        self,
        mut items: Vec<FleetEscalationSummary>,
        total: u64,
        issue_count: u64,
    ) -> Result<FleetEscalationPage, TelemetryStoreError> {
        let next_cursor = if items.len() > self.limit {
            items.truncate(self.limit);
            let last = &items[self.limit - 1];
            let key = (self.repo, self.agent, last.occurred_at, &last.event_id);
            let bytes = serde_json::to_vec(&key)
                .map_err(|e| TelemetryStoreError::Query(format!("encoding Fleet cursor: {e}")))?;
            Some(URL_SAFE_NO_PAD.encode(bytes))
        } else {
            None
        };
        Ok(FleetEscalationPage {
            items,
            total,
            issue_count,
            next_cursor,
        })
    }
}

pub fn affects_escalations(event: &str) -> bool {
    matches!(
        event,
        events::ESCALATION_TRIGGERED
            | events::ISSUE_COMPLETED
            | events::ISSUE_COMPLETED_RECONCILED
            | events::PR_MERGED
            | events::PR_MERGED_RECONCILED
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Escalation {
    pub event_id: String,
    pub agent: String,
    pub stage: Option<StageId>,
    pub issue_number: Option<u64>,
    pub issue_trace_id: Option<String>,
    pub pr_number: Option<u64>,
    pub occurred_at: DateTime<Utc>,
    pub reason_code: Option<String>,
    pub label: Option<String>,
    pub assigned_to: Option<String>,
    pub diagnostic_comment: Option<DiagnosticComment>,
    pub checks: Vec<EscalationCheck>,
    pub status: EscalationStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscalationHistory {
    pub latest: Escalation,
    /// Oldest first, with each state evaluated before the next trigger.
    pub previous: Vec<Escalation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscalationSnapshot {
    pub repo: String,
    /// An issue when known, otherwise the original PR. A dual post has just one key.
    pub items: BTreeMap<DiagnosticTarget, EscalationHistory>,
}

impl EscalationSnapshot {
    pub fn outstanding_count(&self) -> usize {
        self.items
            .values()
            .filter(|h| h.latest.status == EscalationStatus::Outstanding)
            .count()
    }
}

impl Escalation {
    fn from_trigger(record: &LogRecord) -> Self {
        let text = |key: &str| {
            record
                .fields
                .get(key)?
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
        };
        let issue_number = record.issue_number.filter(|n| *n > 0);
        let pr_number = record.pr_number.filter(|n| *n > 0);
        let diagnostic_comment = record
            .fields
            .get("diagnostic_comment")
            .and_then(|value| serde_json::from_value::<DiagnosticComment>(value.clone()).ok())
            .filter(|comment| match comment.target {
                DiagnosticTarget::Issue(n) => Some(n) == issue_number,
                DiagnosticTarget::Pr(n) => Some(n) == pr_number,
            });
        let checks = record
            .fields
            .get("checks")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|value| serde_json::from_value::<EscalationCheck>(value.clone()).ok())
            .filter(|check| check.check_id > 0 && check.workflow_run_id != Some(0))
            .collect();
        Self {
            event_id: record.event_id.clone(),
            agent: record.agent.clone(),
            stage: record.stage.clone(),
            issue_number,
            issue_trace_id: record.issue_trace_id.clone(),
            pr_number,
            occurred_at: record.ts,
            reason_code: text("reason_code"),
            label: text("label"),
            assigned_to: text("assigned_to"),
            diagnostic_comment,
            checks,
            status: EscalationStatus::Unknown,
        }
    }

    fn targets(&self) -> impl Iterator<Item = DiagnosticTarget> + use<> {
        self.issue_number
            .map(DiagnosticTarget::Issue)
            .into_iter()
            .chain(self.pr_number.map(DiagnosticTarget::Pr))
    }

    fn replay_key(&self) -> ReplayKey<'_> {
        (self.occurred_at, &self.event_id, Source::Runner)
    }
}

/// Canonical label for a human-wait blocker on an issue or PR.
pub fn blocker(label: &str) -> Option<&'static str> {
    [LABEL_NEEDS_HUMAN, LABEL_NEEDS_CLARIFICATION]
        .into_iter()
        .find(|name| name.eq_ignore_ascii_case(label))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Runner,
    Lifecycle,
    GitHub(DiagnosticTarget),
}

type ReplayKey<'a> = (DateTime<Utc>, &'a str, Source);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Label(&'static str, bool),
    Closed,
    Reopened,
    Merged(Option<u64>),
    Conflict,
}

type Evidence<'a> = BTreeMap<DiagnosticTarget, Vec<(ReplayKey<'a>, Change)>>;

fn record_merge<'a>(
    evidence: &mut Evidence<'a>,
    issue: Option<u64>,
    pr: Option<u64>,
    key: ReplayKey<'a>,
) {
    for target in issue
        .map(DiagnosticTarget::Issue)
        .into_iter()
        .chain(pr.map(DiagnosticTarget::Pr))
    {
        evidence
            .entry(target)
            .or_default()
            .push((key, Change::Merged(pr)));
    }
}

fn index_github<'a>(
    evidence: &mut Evidence<'a>,
    repo: &str,
    github: &'a [StoredGitHubTimelineEvent],
) {
    use DiagnosticTarget::{Issue, Pr};

    let mut seen = BTreeSet::new();
    let mut snapshots = Vec::new();
    for e in github.iter().filter(|e| e.repo == repo) {
        let target = match e.entity_type.as_str() {
            "issue" => Issue(e.entity_number),
            "pr" => Pr(e.entity_number),
            _ => continue,
        };
        if !seen.insert((target, &e.github_event_id)) {
            continue;
        }
        let key = (
            e.occurred_at,
            e.github_event_id.as_str(),
            Source::GitHub(target),
        );
        let change = match e.event_type.as_str() {
            "labeled" | "unlabeled" => {
                let Some(label) = e.label_name.as_deref().and_then(blocker) else {
                    continue;
                };
                Change::Label(label, e.event_type == "labeled")
            }
            "closed" => {
                if let Issue(n) = target
                    && e.github_event_id == format!("snapshot:issue:{n}:closed")
                {
                    snapshots.push((key, target, Change::Closed, None));
                    continue;
                }
                Change::Closed
            }
            "reopened" => Change::Reopened,
            "merged" => {
                let (issue, pr) = match target {
                    Issue(n) => (Some(n), e.pr_number),
                    Pr(n) => (None, Some(n)),
                };
                if let Some(n) = pr
                    && e.github_event_id == format!("snapshot:pr:{n}:merged")
                {
                    snapshots.push((key, Pr(n), Change::Merged(pr), issue));
                    continue;
                }
                record_merge(evidence, issue, pr, key);
                continue;
            }
            _ => continue,
        };
        evidence.entry(target).or_default().push((key, change));
    }

    // Resolve snapshots only after indexing all native transitions. An issue-scoped
    // PR snapshot also links the issue to the merge's original replay position.
    for (snapshot, target, change, issue) in snapshots {
        let changes = evidence.entry(target).or_default();
        let native = changes
            .iter()
            .filter(|((at, _, source), c)| {
                *at == snapshot.0 && matches!(source, Source::GitHub(_)) && *c == change
            })
            .map(|&(key, _)| key)
            .min();
        if native.is_none() {
            changes.push((snapshot, change));
        }
        if let Some(n) = issue
            && native.is_none_or(|key| key.2 != Source::GitHub(Issue(n)))
        {
            evidence
                .entry(Issue(n))
                .or_default()
                .push((native.unwrap_or(snapshot), change));
        }
    }
}

fn index_evidence<'a>(
    repo: &str,
    runner: &'a [StoredTelemetryEvent],
    github: &'a [StoredGitHubTimelineEvent],
    lifecycles: &IssueLifecycleMap,
) -> Evidence<'a> {
    use DiagnosticTarget::Issue;

    let mut evidence = Evidence::new();
    let mut seen = BTreeSet::new();
    for e in runner
        .iter()
        .map(|e| &e.record)
        .filter(|e| e.repo == repo && seen.insert(&e.event_id))
    {
        let key = (e.ts, e.event_id.as_str(), Source::Runner);
        match e.event.as_str() {
            events::PR_MERGED | events::PR_MERGED_RECONCILED => {
                record_merge(&mut evidence, e.issue_number, e.pr_number, key);
            }
            events::ISSUE_COMPLETED | events::ISSUE_COMPLETED_RECONCILED => {
                if let Some(n) = e.issue_number {
                    evidence
                        .entry(Issue(n))
                        .or_default()
                        .push((key, Change::Closed));
                }
            }
            _ => {}
        }
    }
    index_github(&mut evidence, repo, github);
    for lc in lifecycles.values().filter(|lc| lc.repo == repo) {
        let changes = evidence.entry(Issue(lc.issue_number)).or_default();
        let consistent = match lc.status {
            IssueLifecycleStatus::Closed => lc.closed_at.is_some(),
            IssueLifecycleStatus::Merged => lc.merged_at.is_some(),
            _ => lc.closed_at.is_none() && lc.merged_at.is_none(),
        };
        if !consistent {
            changes.push((
                (lc.updated_at, "lifecycle:unknown", Source::Lifecycle),
                Change::Conflict,
            ));
            continue;
        }
        // A projected milestone must not replay the same event across a trigger boundary.
        for (at, id, change) in [
            (lc.closed_at, "lifecycle:closed", Change::Closed),
            (
                lc.merged_at,
                "lifecycle:merged",
                Change::Merged(lc.pr_number),
            ),
        ] {
            if let Some(at) = at
                && !changes
                    .iter()
                    .any(|((ts, _, _), c)| *ts == at && *c == change)
            {
                changes.push(((at, id, Source::Lifecycle), change));
            }
        }
    }
    evidence
}

fn status(
    key: DiagnosticTarget,
    escalation: &Escalation,
    evidence: &Evidence<'_>,
    until: Option<ReplayKey<'_>>,
) -> EscalationStatus {
    let start = escalation.replay_key();
    let original = escalation.label.as_deref().and_then(blocker);
    let mut active = BTreeSet::new();
    // The runner labels before emitting. The trigger alone proves neither that the
    // label remains active nor that removing it from one thread cleared both.
    let mut pending: BTreeSet<_> = escalation.targets().collect();
    let mut cleared_at = None;
    let mut completion = None;
    let mut conflict = false;
    let mut changes: Vec<_> = escalation
        .targets()
        .flat_map(|target| {
            evidence
                .get(&target)
                .into_iter()
                .flatten()
                .map(move |&(position, change)| (position, target, change))
        })
        .collect();
    changes.sort_by_key(|&(position, target, _)| (position, target));
    for (position, target, change) in changes {
        if until.is_some_and(|end| position >= end) {
            break;
        }
        let after = position > start;
        let at = position.0;
        match change {
            Change::Label(label, true) => {
                active.insert((target, label));
                if until.is_none() {
                    cleared_at = None;
                }
            }
            Change::Label(label, false) => {
                active.remove(&(target, label));
                if after && Some(label) == original {
                    pending.remove(&target);
                }
                if active.is_empty() && pending.is_empty() {
                    cleared_at.get_or_insert(at);
                }
            }
            Change::Closed | Change::Reopened if target != key => {}
            Change::Merged(pr) if escalation.pr_number.is_some() && escalation.pr_number != pr => {}
            Change::Closed | Change::Merged(_) => {
                if after {
                    completion.get_or_insert(at);
                    conflict = false;
                } else {
                    active.clear();
                }
            }
            Change::Reopened | Change::Conflict => {
                active.clear();
                completion = None;
                cleared_at = None;
                conflict = after;
            }
        }
    }
    if conflict {
        return EscalationStatus::Unknown;
    }
    if let Some(at) = completion.into_iter().chain(cleared_at).min() {
        EscalationStatus::Resolved { at }
    } else if !active.is_empty() {
        EscalationStatus::Outstanding
    } else {
        EscalationStatus::Unknown
    }
}

/// Evaluate only the indexed latest trigger, using the history query's evidence rules.
pub fn derive_fleet_escalation(
    trigger: &LogRecord,
    completions: &[StoredTelemetryEvent],
    github: &[StoredGitHubTimelineEvent],
    lifecycles: &IssueLifecycleMap,
) -> Option<FleetEscalationSummary> {
    let mut latest = Escalation::from_trigger(trigger);
    let key = latest.targets().next()?;
    let evidence = index_evidence(&trigger.repo, completions, github, lifecycles);
    latest.status = status(key, &latest, &evidence, None);
    Some(latest.into())
}

pub fn derive_escalations(
    repo: &str,
    triggers: &[StoredTelemetryEvent],
    completions: &[StoredTelemetryEvent],
    github: &[StoredGitHubTimelineEvent],
    lifecycles: &IssueLifecycleMap,
) -> EscalationSnapshot {
    let evidence = index_evidence(repo, completions, github, lifecycles);
    let mut grouped = BTreeMap::<_, Vec<Escalation>>::new();
    let mut seen = BTreeSet::new();
    for event in triggers.iter().map(|e| &e.record) {
        if event.repo == repo
            && event.event == events::ESCALATION_TRIGGERED
            && seen.insert(&event.event_id)
        {
            let escalation = Escalation::from_trigger(event);
            if let Some(key) = escalation.targets().next() {
                grouped.entry(key).or_default().push(escalation);
            }
        }
    }
    let items = grouped
        .into_iter()
        .map(|(key, mut previous)| {
            previous.sort_by(|a, b| a.replay_key().cmp(&b.replay_key()));
            let mut latest = previous.pop().expect("each work item has a trigger");
            latest.status = status(key, &latest, &evidence, None);
            let mut until = latest.replay_key();
            for event in previous.iter_mut().rev() {
                event.status = status(key, event, &evidence, Some(until));
                until = event.replay_key();
            }
            (key, EscalationHistory { latest, previous })
        })
        .collect();
    EscalationSnapshot {
        repo: repo.to_owned(),
        items,
    }
}
