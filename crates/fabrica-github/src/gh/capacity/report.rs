use super::{Graph, Inventory};
use fabrica_core::agent::{
    BacklogScanSnapshot, LABEL_NEEDS_CLARIFICATION, LABEL_NEEDS_HUMAN, LABEL_NEEDS_REVIEW,
    TIER3_BLOCKING_LABELS, count_conwip_active_items, has_any_label_ci,
    is_issue_eligible_for_tier3_claim,
};
use fabrica_core::backlog::{
    BacklogDocument, BacklogRow, DependencySource, LiveIssueState, PrerequisiteStateEvaluation,
    detect_prerequisite_cycles, evaluate_live_prerequisite_state, outcome_ready_for_human_merge,
    outcome_stale_handoff,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

#[derive(Serialize)]
pub struct CapacityReport {
    repo: String,
    backlog: u64,
    window: u8,
    total_rows: usize,
    dependency_source: &'static str,
    slot_limit: u32,
    occupied_slots: Option<usize>,
    available_slots: Option<usize>,
    eligible: Vec<u64>,
    eligible_count: Option<usize>,
    first_eligible_rank: Option<usize>,
    low_inventory: Option<bool>,
    warnings: Vec<String>,
    shared_blockers: BTreeMap<u64, BTreeSet<u64>>,
    actions: Vec<Action>,
    rows: Vec<Row>,
    prerequisite_rows: Vec<Row>,
}

fn count(value: Option<usize>) -> String {
    value.map_or_else(|| "unknown".into(), |n| n.to_string())
}

impl CapacityReport {
    pub fn render_pretty(&self) -> String {
        let first = if self.eligible_count == Some(0) {
            "none".into()
        } else {
            count(self.first_eligible_rank)
        };
        let mut out = format!(
            "{} #{}: first {} rows ({} of {}, {} dependencies)\nEligible unowned: {} {:?}; first rank: {first}\nRepository slots: {} occupied, {} available (limit {})\n",
            self.repo,
            self.backlog,
            self.window,
            self.rows.len(),
            self.total_rows,
            self.dependency_source,
            count(self.eligible_count),
            self.eligible,
            count(self.occupied_slots),
            count(self.available_slots),
            self.slot_limit
        );
        if self.low_inventory == Some(true) {
            out.push_str("Low inventory: fewer eligible rows than available slots.\n");
        }
        for warning in &self.warnings {
            let _ = writeln!(out, "Warning: {warning}");
        }
        for (id, waiting) in &self.shared_blockers {
            let _ = writeln!(out, "Shared blocker #{id}: {waiting:?}");
        }
        out.push_str("\nHuman scenarios (independent, before slot limits):\n");
        for action in &self.actions {
            let _ = writeln!(
                out,
                "{}: immediate {} {:?}; reachable dependents {} {:?}",
                action.scenario,
                action.immediate_count,
                action.immediate,
                action.reachable_count,
                action.reachable
            );
        }
        out.push_str("\nRank / issue: current conditions\n");
        for row in self.rows.iter().chain(&self.prerequisite_rows) {
            if row.rank == self.prerequisite_rows.first().map_or(0, |r| r.rank) {
                out.push_str("Related rows outside the window (not counted):\n");
            }
            let mut conditions = row.reasons.clone();
            conditions.extend(row.holds.iter().map(ToString::to_string));
            conditions.extend(
                row.open_prerequisites
                    .iter()
                    .map(|n| format!("waiting on #{n}")),
            );
            if row.eligible() {
                conditions.push("eligible".into());
            }
            conditions.extend_from_slice(&row.notes);
            let _ = writeln!(
                out,
                "{} / #{}: {}",
                row.rank,
                row.issue.map_or_else(|| "?".into(), |n| n.to_string()),
                conditions.join("; ")
            );
        }
        out
    }
}

#[derive(Serialize, Default)]
struct Row {
    rank: usize,
    issue: Option<u64>,
    reasons: Vec<String>,
    notes: Vec<String>,
    holds: Vec<&'static str>,
    open_prerequisites: BTreeSet<u64>,
    #[serde(skip)]
    merge: Option<u64>,
    #[serde(skip)]
    linked: bool,
    #[serde(skip)]
    uncertain: bool,
}

impl Row {
    fn eligible(&self) -> bool {
        self.reasons.is_empty() && self.holds.is_empty() && self.open_prerequisites.is_empty()
    }

    fn unknown(&mut self, reason: String) {
        self.reasons.push(reason);
        self.uncertain = true;
    }

    fn prerequisite(&mut self, reference: &str, local: Option<u64>, state: &LiveIssueState) {
        match evaluate_live_prerequisite_state(state) {
            PrerequisiteStateEvaluation::Satisfied => {}
            PrerequisiteStateEvaluation::BlockedOpen => {
                if let Some(id) = local {
                    self.open_prerequisites.insert(id);
                } else {
                    self.reasons.push(format!("open prerequisite {reference}"));
                }
            }
            PrerequisiteStateEvaluation::BlockedAnomaly(reason) => {
                self.reasons
                    .push(format!("{reference}: {}", reason.as_str()));
                self.uncertain |= !matches!(state, LiveIssueState::Closed { .. });
            }
        }
    }
}

#[derive(Serialize)]
struct Action {
    issue: u64,
    scenario: String,
    immediate_count: usize,
    immediate: Vec<u64>,
    reachable_count: usize,
    reachable: Vec<u64>,
}

impl Graph {
    fn assess(&self, raw: &BacklogRow, inventory: Option<&Inventory>) -> Row {
        let mut row = Row {
            rank: raw.raw.row_index + 1,
            issue: raw.parsed_issue_number(),
            ..Row::default()
        };
        let Some(valid) = raw.as_valid() else {
            row.unknown(format!(
                "malformed: {}",
                raw.as_malformed().unwrap().reason.reason_code()
            ));
            return row;
        };
        let n = valid.issue_number;
        if let Some(owner) = &valid.owner {
            row.reasons.push(format!("owned by @{owner}"));
        }
        for &dep in self.edges.get(&n).into_iter().flatten() {
            row.prerequisite(
                &format!("#{dep}"),
                Some(dep),
                self.states.get(&dep).unwrap_or(&LiveIssueState::Missing),
            );
        }
        for (reference, state) in self.external.get(&n).into_iter().flatten() {
            row.prerequisite(reference, None, state);
        }
        let unowned_and_unblocked = row.eligible();
        let Some(issue) = self.issues.get(&n) else {
            match self.states.get(&n) {
                Some(LiveIssueState::Closed { state_reason }) => {
                    row.reasons.push(format!("closed: {state_reason:?}"));
                }
                Some(LiveIssueState::PullRequest) => row.unknown("not an issue".into()),
                _ => row.unknown("missing or incomplete live issue".into()),
            }
            return row;
        };
        if !is_issue_eligible_for_tier3_claim(issue) {
            if !issue.assignees.is_empty() {
                row.reasons
                    .push(format!("assigned: {}", issue.assignees.join(", ")));
            }
            for &label in TIER3_BLOCKING_LABELS {
                if issue.has_any_label(&[label]) {
                    row.holds.push(label);
                }
            }
        }
        let Some(prs) = inventory else {
            row.unknown("open PR linkage unknown".into());
            return row;
        };
        let links = prs.links.get(&n).map_or(&[][..], Vec::as_slice);
        row.linked = !links.is_empty();
        let mut matched = false;
        for &index in links {
            let pr = &prs.prs[index];
            let status = prs.merge[&pr.number];
            row.reasons.push(format!(
                "open PR #{} at {}: {status}",
                pr.number, pr.head_sha
            ));
            let ready = valid.outcome == outcome_ready_for_human_merge(pr.number);
            if ready || valid.outcome == outcome_stale_handoff(pr.number) {
                matched = true;
                if matches!(status, "conflict" | "behind") {
                    row.reasons.push("stale handoff: base sync required".into());
                } else if ready
                    && matches!(status, "clean" | "blocked")
                    && unowned_and_unblocked
                    && links.len() == 1
                    && !pr.is_draft
                    && !pr.is_fork
                    && pr.base_ref == prs.default_branch
                    && pr.closing_issues.as_deref() == Some(&[n])
                    && row.holds == [LABEL_NEEDS_HUMAN]
                    && has_any_label_ci(&pr.labels, &[LABEL_NEEDS_HUMAN])
                    && !has_any_label_ci(
                        &pr.labels,
                        &[LABEL_NEEDS_REVIEW, LABEL_NEEDS_CLARIFICATION],
                    )
                {
                    row.merge = Some(pr.number);
                } else {
                    row.reasons.push("handoff readiness unconfirmed".into());
                }
            }
        }
        if !matched
            && (valid.outcome.starts_with("Ready for human merge:")
                || valid.outcome.starts_with("Human merge blocked:"))
        {
            row.notes
                .push("stale handoff: no matching linked open PR".into());
        }
        row
    }
}

fn rank_actions(rows: &[Row], window: usize, graph: &Graph) -> Vec<Action> {
    let mut reverse: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for (&n, deps) in &graph.edges {
        if graph.issues.contains_key(&n) {
            for &dep in deps {
                if graph.issues.contains_key(&dep) {
                    reverse.entry(dep).or_default().push(n);
                }
            }
        }
    }
    let selected = &rows[..window];
    let mut actions = vec![];
    for row in rows {
        let Some(issue) = row.issue else {
            continue;
        };
        if row.uncertain || row.holds.is_empty() {
            continue;
        }
        let mut seen = BTreeSet::from([issue]);
        let mut stack = vec![issue];
        while let Some(current) = stack.pop() {
            for &next in reverse.get(&current).into_iter().flatten() {
                if seen.insert(next) {
                    stack.push(next);
                }
            }
        }
        seen.remove(&issue);
        let reachable: Vec<_> = selected
            .iter()
            .filter_map(|r| r.issue.filter(|n| seen.contains(n)))
            .collect();
        if row.rank > window && reachable.is_empty() {
            continue;
        }
        let mut add = |scenario, immediate: Vec<u64>| {
            actions.push(Action {
                issue,
                scenario,
                immediate_count: immediate.len(),
                immediate,
                reachable_count: reachable.len(),
                reachable: reachable.clone(),
            });
        };
        if let Some(pr) = row.merge {
            let direct = selected
                .iter()
                .filter(|r| {
                    r.reasons.is_empty()
                        && r.holds.is_empty()
                        && r.open_prerequisites.len() == 1
                        && r.open_prerequisites.contains(&issue)
                })
                .filter_map(|r| r.issue)
                .collect();
            add(
                format!(
                    "After required checks and approval, merge PR #{pr} closing #{issue} as completed"
                ),
                direct,
            );
        } else if !row.linked && row.notes.is_empty() {
            for label in &row.holds {
                let released = row.rank <= window
                    && row.holds.len() == 1
                    && row.reasons.is_empty()
                    && row.open_prerequisites.is_empty();
                add(
                    format!("Resolve and clear only {label} on #{issue}"),
                    if released { vec![issue] } else { vec![] },
                );
            }
        }
    }
    actions.sort_by_key(|a| std::cmp::Reverse((a.immediate_count, a.reachable_count)));
    actions
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build(
    repo: &str,
    backlog: u64,
    doc: &BacklogDocument,
    window: u8,
    slot_limit: u32,
    source: DependencySource,
    inventory: Option<&Inventory>,
    graph: &Graph,
    mut warnings: Vec<String>,
) -> CapacityReport {
    let scan = BacklogScanSnapshot {
        active_owner_count: doc.count_active_backlog_items(),
        active_owner_issues: doc
            .rows
            .iter()
            .filter(|r| r.conwip_owner.is_some())
            .filter_map(BacklogRow::parsed_issue_number)
            .collect(),
        ..Default::default()
    };
    let occupied_slots = inventory.map(|prs| count_conwip_active_items(&scan, &prs.prs));
    let available_slots = occupied_slots.map(|used| (slot_limit as usize).saturating_sub(used));
    let cycles = detect_prerequisite_cycles(&graph.edges, &BTreeMap::new());
    let size = doc.rows.len().min(usize::from(window));
    let mut rows = Vec::new();
    for raw in &doc.rows {
        if raw.raw.row_index >= size
            && !raw
                .as_valid()
                .is_some_and(|v| graph.states.contains_key(&v.issue_number))
        {
            continue;
        }
        let mut row = graph.assess(raw, inventory);
        if let Some(cycle) = row.issue.and_then(|id| cycles.get(&id)) {
            row.unknown(format!("cycle: {:?}", cycle.cycle_path));
        }
        rows.push(row);
    }
    let actions = rank_actions(&rows, size, graph);
    let prerequisite_rows = rows.split_off(size);
    let mut shared_blockers: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    for row in &rows {
        if let Some(n) = row.issue {
            for &id in &row.open_prerequisites {
                shared_blockers.entry(id).or_default().insert(n);
            }
        }
    }
    shared_blockers.retain(|_, waiting| waiting.len() > 1);
    let eligible: Vec<_> = rows
        .iter()
        .filter(|r| r.eligible())
        .filter_map(|r| r.issue)
        .collect();
    let first_eligible_rank = rows
        .iter()
        .take_while(|r| !r.uncertain)
        .find(|r| r.eligible())
        .map(|r| r.rank);
    let complete = !rows.iter().any(|r| r.uncertain) && inventory.is_some();
    if !complete {
        warnings.push("Partial evidence: lists are confirmed results only; totals and first rank may be unknown".into());
    }
    let eligible_count = complete.then_some(eligible.len());
    let low_inventory = eligible_count
        .zip(available_slots)
        .map(|(ready, free)| ready < free);
    CapacityReport {
        repo: repo.to_owned(),
        backlog,
        window,
        total_rows: doc.rows.len(),
        dependency_source: source.as_str(),
        slot_limit,
        occupied_slots,
        available_slots,
        eligible,
        eligible_count,
        first_eligible_rank,
        low_inventory,
        warnings,
        shared_blockers,
        actions,
        rows,
        prerequisite_rows,
    }
}
