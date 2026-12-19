//! ADR 0032: delivery economics use the merge clock, not the activity clock.

use crate::stage::{Stage, StageId};
use crate::telemetry::{CopilotUsage, DEFAULT_WORKFLOW, LogRecord, events};
use crate::telemetry_api::{
    AgentIssueRole, IssueLifecycleSummary, MAX_TOPOLOGY_UNITS, SpanPassKind, TelemetryStoreError,
};
use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;

/// Separate from the unit ceiling: even one unusually busy trace must fit the read budget.
pub const MAX_COST_ROWS: usize = 100_000;

#[derive(Debug, Clone)]
pub struct DeliveryCostQuery {
    pub repo: Option<String>,
    pub author: Option<String>,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}

impl DeliveryCostQuery {
    pub fn validate(&self) -> Result<(), TelemetryStoreError> {
        if self.from >= self.to || self.to - self.from > Duration::days(90) {
            return Err(TelemetryStoreError::Validation(
                "delivery costs require from < to and at most 90 days".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct DeliveryCostSnapshot {
    pub query: DeliveryCostQuery,
    pub event_watermark: i64,
    pub lifecycle_rows: usize,
    pub evidence_rows: usize,
    /// None on overflow. Never present a prefix as an exact cohort.
    pub totals: Option<DeliveryCostTotals>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CostPass {
    FirstPass,
    InitialRetry,
    Rework,
    Unattributed,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CostGroup {
    pub stage: Option<StageId>,
    pub model: Option<String>,
    pub agent: String,
    pub role: Option<AgentIssueRole>,
    pub pass: CostPass,
}

#[derive(Debug, Default)]
pub struct DeliveryCostTotals {
    pub delivered: usize,
    pub measured: u32,
    pub untracked: usize,
    pub backfilling: usize,
    pub ambiguous: usize,
    pub missing_pr: usize,
    pub no_invocations: usize,
    pub incomplete_changes: usize,
    pub conflicted_invocations: usize,
    pub invocations: usize,
    pub priced: usize,
    pub measured_credits: f64,
    pub partial_credits: f64,
    /// Only cost-complete PRs, including their unknown dimensions.
    pub groups: BTreeMap<CostGroup, f64>,
    /// Rework requires complete pass attribution on both sides of the ratio.
    pub attributed_changes: usize,
    pub attributed_credits: f64,
    pub rework_credits: f64,
}

impl DeliveryCostTotals {
    #[must_use]
    pub fn credits_per_change(&self) -> Option<f64> {
        (self.measured > 0).then(|| self.measured_credits / f64::from(self.measured))
    }

    #[must_use]
    pub fn rework_share(&self) -> Option<f64> {
        (self.attributed_credits > 0.0).then(|| self.rework_credits / self.attributed_credits)
    }
}

/// Only the attribution columns of a stored stage visit. Its numeric credit
/// projection cannot distinguish missing usage from a real zero.
#[derive(Debug)]
pub struct CostVisit {
    pub stage: Option<String>,
    pub local_checks: bool,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub pass: SpanPassKind,
}

#[derive(Debug)]
pub struct DeliveryEvidence {
    pub lifecycle: IssueLifecycleSummary,
    pub ambiguous: bool,
    pub backfilling: bool,
    pub visits: Vec<CostVisit>,
    pub events: Vec<LogRecord>,
}

#[derive(Default)]
pub(crate) struct Invocation<'a> {
    started: Option<&'a LogRecord>,
    pub(crate) completed: Option<&'a LogRecord>,
    pub(crate) conflict: bool,
}

pub(crate) type InvocationKey<'a> = (&'a str, &'a str, &'a str, bool, &'a str);

pub(crate) fn invocation_key(event: &LogRecord) -> InvocationKey<'_> {
    // Older terminal-only records have no session; only their event ID is stable.
    let session = event
        .copilot_session_id
        .as_deref()
        .filter(|s| !s.is_empty());
    (
        &event.repo,
        &event.run_id,
        &event.agent,
        session.is_some(),
        session.unwrap_or(&event.event_id),
    )
}

pub(crate) fn model(record: &LogRecord) -> Option<&str> {
    record
        .fields
        .get("model")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

impl<'a> Invocation<'a> {
    pub(crate) fn credits(&self) -> Option<f64> {
        if self.conflict {
            return None;
        }
        CopilotUsage::event_credits(&self.completed?.fields)
    }

    pub(crate) fn observe(&mut self, record: &'a LogRecord) {
        let slot = if record.event == events::COPILOT_COMPLETED {
            &mut self.completed
        } else {
            &mut self.started
        };
        if let Some(previous) = slot {
            self.conflict |= previous.ts != record.ts
                || previous.stage != record.stage
                || model(previous) != model(record)
                || CopilotUsage::event_credits(&previous.fields)
                    != CopilotUsage::event_credits(&record.fields);
        } else {
            *slot = Some(record);
        }
        if let (Some(start), Some(end)) = (self.started, self.completed) {
            self.conflict |= start.ts > end.ts
                || start.stage != end.stage
                || matches!((model(start), model(end)), (Some(a), Some(b)) if a != b);
        }
    }
}

// The topology calculator records millisecond endpoints. A completing call
// belongs to the visit ending at that instant, not the next visit starting there.
fn cost_pass(visits: &[CostVisit], event: &LogRecord) -> CostPass {
    let Some(stage) = event.stage.as_ref() else {
        return CostPass::Unattributed;
    };
    let at = event.ts.timestamp_millis();
    let first = visits.partition_point(|v| v.ended_at.timestamp_millis() < at);
    let mut result = None;
    // Only end times are monotonic: a later-ending visit can enclose an earlier one.
    for visit in visits[first..]
        .iter()
        .filter(|v| v.started_at.timestamp_millis() <= at)
    {
        if visit.stage.as_deref() != Some(stage.as_str())
            && !(visit.local_checks
                && matches!(
                    stage.as_known_stage(),
                    Some(
                        Stage::Implementation
                            | Stage::Feedback
                            | Stage::CiFix
                            | Stage::ConflictResolution
                    )
                ))
        {
            continue;
        }
        if result.is_some() && visit.started_at.timestamp_millis() == at {
            continue;
        }
        let pass = match visit.pass {
            SpanPassKind::PreClaim | SpanPassKind::FirstPass => CostPass::FirstPass,
            SpanPassKind::BackwardLoop => CostPass::Rework,
            SpanPassKind::IntraPhaseLoop => CostPass::InitialRetry,
        };
        if result.is_some_and(|previous| previous != pass) {
            return CostPass::Unattributed;
        }
        result = Some(pass);
    }
    result.unwrap_or(CostPass::Unattributed)
}

impl DeliveryEvidence {
    /// Bind the selected lifecycle keys as one batch, retaining their result offsets.
    #[must_use]
    pub fn keys(units: &[Self]) -> Vec<(usize, &str, u64)> {
        units
            .iter()
            .enumerate()
            .filter(|(_, u)| {
                !u.ambiguous
                    && u.lifecycle.has_runner_telemetry
                    && u.lifecycle.pr_number.is_some_and(|n| n > 0)
            })
            .map(|(i, u)| (i, u.lifecycle.repo.as_str(), u.lifecycle.issue_number))
            .collect()
    }

    fn add_to(mut self, totals: &mut DeliveryCostTotals) {
        let lc = &self.lifecycle;
        if self.ambiguous || lc.issue_trace_id.is_empty() {
            totals.ambiguous += 1;
            return;
        }
        if !lc.has_runner_telemetry {
            if self.backfilling {
                totals.backfilling += 1;
            } else {
                totals.untracked += 1;
            }
            return;
        }
        let mut calls = BTreeMap::<_, Invocation>::new();
        for event in &self.events {
            if event.workflow.as_str() != DEFAULT_WORKFLOW
                || matches!(
                    event.stage.as_ref().map(StageId::as_str),
                    Some("followup" | "decomposition" | "decomposition_critique")
                )
                || !matches!(
                    event.event.as_str(),
                    events::COPILOT_INVOKED | events::COPILOT_COMPLETED
                )
            {
                continue;
            }
            if event.issue_number.is_some_and(|n| n != lc.issue_number)
                || event
                    .issue_trace_id
                    .as_ref()
                    .is_some_and(|trace| trace != &lc.issue_trace_id)
            {
                totals.ambiguous += 1;
                return;
            }
            calls
                .entry(invocation_key(event))
                .or_default()
                .observe(event);
        }
        if calls.is_empty() {
            totals.no_invocations += 1;
            return;
        }
        self.visits.retain(|v| v.stage.is_some() || v.local_checks);
        self.visits.sort_by_key(|v| (v.ended_at, v.started_at));
        let mut charges = Vec::new();
        totals.invocations += calls.len();
        for call in calls.values() {
            if call.conflict {
                totals.conflicted_invocations += 1;
                continue;
            }
            let Some(event) = call.completed else {
                continue;
            };
            let Some(credits) = call.credits() else {
                continue;
            };
            let role = event
                .stage
                .as_ref()
                .and_then(StageId::as_known_stage)
                .map(|s| {
                    if s == Stage::Review {
                        AgentIssueRole::Reviewer
                    } else {
                        AgentIssueRole::Author
                    }
                });
            let group = CostGroup {
                stage: event.stage.clone(),
                model: model(event)
                    .or_else(|| call.started.and_then(model))
                    .map(str::to_owned),
                agent: event.agent.clone(),
                role,
                pass: cost_pass(&self.visits, event),
            };
            charges.push((group, credits));
        }
        totals.priced += charges.len();
        let sum = charges.iter().map(|(_, c)| c).sum::<f64>();
        if charges.len() != calls.len() {
            totals.incomplete_changes += 1;
            totals.partial_credits += sum;
            return;
        }
        totals.measured += 1;
        totals.measured_credits += sum;
        let attributed = charges
            .iter()
            .all(|(group, _)| group.pass != CostPass::Unattributed);
        if attributed {
            totals.attributed_changes += 1;
            totals.attributed_credits += sum;
        }
        for (group, credits) in charges {
            if attributed && group.pass == CostPass::Rework {
                totals.rework_credits += credits;
            }
            *totals.groups.entry(group).or_default() += credits;
        }
    }
}

impl DeliveryCostSnapshot {
    #[must_use]
    pub fn calculate(
        query: DeliveryCostQuery,
        event_watermark: i64,
        units: Vec<DeliveryEvidence>,
    ) -> Self {
        let lifecycle_rows = units.len();
        let evidence_rows = units.iter().map(|u| u.events.len() + u.visits.len()).sum();
        let totals =
            (lifecycle_rows <= MAX_TOPOLOGY_UNITS && evidence_rows <= MAX_COST_ROWS).then(|| {
                let mut totals = DeliveryCostTotals::default();
                let mut prs = BTreeMap::new();
                for unit in units {
                    let Some(pr) = unit.lifecycle.pr_number.filter(|n| *n > 0) else {
                        totals.missing_pr += 1;
                        continue;
                    };
                    prs.entry((unit.lifecycle.repo.clone(), pr))
                        .and_modify(|previous: &mut DeliveryEvidence| previous.ambiguous = true)
                        .or_insert(unit);
                }
                totals.delivered = prs.len();
                for unit in prs.into_values() {
                    unit.add_to(&mut totals);
                }
                totals
            });
        Self {
            query,
            event_watermark,
            lifecycle_rows,
            evidence_rows,
            totals,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LogLevel;
    use crate::telemetry::CorrelationContext;

    #[test]
    fn cost_pass_checks_enclosing_visits_even_after_a_future_start() {
        let at = |ms| DateTime::from_timestamp_millis(ms).unwrap();
        let event = LogRecord::new(
            LogLevel::Info,
            events::COPILOT_COMPLETED,
            &CorrelationContext {
                stage: Some(Stage::Review.into()),
                ..Default::default()
            },
            at(10),
            serde_json::Map::new(),
        );
        let visit = |start, end, pass| CostVisit {
            stage: Some("review".into()),
            local_checks: false,
            started_at: at(start),
            ended_at: at(end),
            pass,
        };
        let visits = [
            visit(8, 11, SpanPassKind::FirstPass),
            visit(12, 13, SpanPassKind::FirstPass),
            visit(5, 14, SpanPassKind::BackwardLoop),
        ];

        assert_eq!(cost_pass(&visits[1..], &event), CostPass::Rework);
        assert_eq!(cost_pass(&visits, &event), CostPass::Unattributed);
    }
}
