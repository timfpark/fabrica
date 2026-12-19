use chrono::{DateTime, Utc};
use fabrica_core::stage::{Stage, StageId};
use fabrica_core::telemetry::{LogRecord, events};
use fabrica_core::telemetry_api::{
    GitHubIssueSnapshot, GitHubPrSnapshot, IssueLifecycleStatus, IssueLifecycleSummary,
    StoredGitHubTimelineEvent, TimelineDecompositionInput, TimelinePhaseBreakdown,
    UnitTopologyProjection, decompose_issue_timeline,
};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Clone, Copy, Default)]
pub(crate) struct IssueEvidence<'a> {
    pub runner_events: &'a [LogRecord],
    pub github_events: &'a [StoredGitHubTimelineEvent],
    pub issue_snapshot: Option<&'a GitHubIssueSnapshot>,
    pub pr_snapshot: Option<&'a GitHubPrSnapshot>,
    pub existing: Option<&'a IssueLifecycleSummary>,
    /// Authoritative history supersedes cached triage and closure before this instant.
    pub coverage_before: Option<DateTime<Utc>>,
}

fn is_authoritative_pr_link_event(ev: &StoredGitHubTimelineEvent) -> bool {
    ev.entity_type == "issue"
        && ev
            .pr_number
            .is_some_and(|pr| pr > 0 && pr != ev.entity_number)
        && ev.event_type.eq_ignore_ascii_case("connected")
}

pub(crate) fn runner_replay_order(a: &LogRecord, b: &LogRecord) -> std::cmp::Ordering {
    a.ts.cmp(&b.ts).then_with(|| a.event_id.cmp(&b.event_id))
}

// Keep polling's stable tie-break for partial histories, but don't project a
// delivery onto a guessed link when the latest correlations disagree.
pub(super) fn resolve_pr_link(
    runner_events: &[LogRecord],
    github_events: &[StoredGitHubTimelineEvent],
) -> (Option<u64>, bool) {
    let mut runner = runner_events
        .iter()
        .rev()
        .filter(|e| {
            !matches!(
                e.event.as_str(),
                events::PR_MERGED_RECONCILED | events::ISSUE_COMPLETED_RECONCILED
            )
        })
        .filter_map(|ev| Some((ev.ts, ev.pr_number.filter(|n| *n > 0)?)));
    if let Some((at, pr)) = runner.next() {
        let ambiguous = runner.take_while(|(ts, _)| *ts == at).any(|(_, n)| n != pr);
        return (Some(pr), ambiguous);
    }
    let mut github = github_events
        .iter()
        .rev()
        .filter(|ev| is_authoritative_pr_link_event(ev))
        .filter_map(|ev| Some((ev.occurred_at, ev.pr_number?)));
    let Some((at, pr)) = github.next() else {
        return (None, false);
    };
    let ambiguous = github.take_while(|(ts, _)| *ts == at).any(|(_, n)| n != pr);
    (Some(pr), ambiguous)
}

pub(crate) fn materialize_issue_projection(
    repo: &str,
    issue_number: u64,
    issue_trace_id: &str,
    evidence: IssueEvidence<'_>,
    now: DateTime<Utc>,
) -> (IssueLifecycleSummary, UnitTopologyProjection) {
    let IssueEvidence {
        runner_events,
        github_events,
        issue_snapshot,
        pr_snapshot,
        existing,
        coverage_before,
    } = evidence;
    let outside_coverage = |at: &DateTime<Utc>| coverage_before.is_none_or(|before| *at >= before);
    let mut sorted_runner = runner_events.to_vec();
    sorted_runner.sort_by(runner_replay_order);

    let mut sorted_github = github_events.to_vec();
    sorted_github.sort_by(StoredGitHubTimelineEvent::cmp_replay_order);

    let (pr_number, _) = resolve_pr_link(&sorted_runner, &sorted_github);
    let existing_matches_pr =
        pr_number.is_some() && existing.and_then(|lc| lc.pr_number) == pr_number;

    let issue_created_at = issue_snapshot
        .map(|s| s.created_at)
        .or_else(|| {
            sorted_github
                .iter()
                .find(|ev| ev.event_type.eq_ignore_ascii_case("created"))
                .map(|ev| ev.occurred_at)
        })
        .or_else(|| existing.and_then(|lc| lc.issue_created_at))
        .or_else(|| sorted_runner.first().map(|e| e.ts));

    let triage_completed_at = sorted_github
        .iter()
        .find(|ev| ev.is_issue_triage_removal())
        .map(|ev| ev.occurred_at)
        .or_else(|| {
            existing
                .and_then(|lc| lc.triage_completed_at)
                .filter(outside_coverage)
        });

    let first_claimed_at = sorted_runner
        .iter()
        .find(|e| e.event == events::WORK_CLAIMED)
        .map(|e| e.ts)
        .or_else(|| existing.and_then(|lc| lc.first_claimed_at));

    let pr_opened_at = sorted_runner
        .iter()
        .find(|e| {
            e.event == events::PR_OPENED && (e.pr_number.is_none() || e.pr_number == pr_number)
        })
        .map(|e| e.ts)
        .or_else(|| pr_snapshot.map(|pr| pr.created_at))
        .or_else(|| {
            existing_matches_pr
                .then(|| existing.and_then(|lc| lc.pr_opened_at))
                .flatten()
        });

    let handoff_at = sorted_runner
        .iter()
        .rev()
        .find(|e| {
            e.event == events::PR_HANDOFF_HUMAN_MERGE
                && (e.pr_number.is_none() || e.pr_number == pr_number)
        })
        .map(|e| e.ts)
        .or_else(|| {
            existing
                .filter(|lc| lc.pr_number == pr_number)
                .and_then(|lc| lc.handoff_at)
        });

    let matching_github_merged = sorted_github
        .iter()
        .filter(|ev| {
            ev.event_type.eq_ignore_ascii_case("merged")
                && pr_number.is_some()
                && ev.pr_number == pr_number
        })
        .max_by_key(|ev| (ev.entity_type == "issue", ev.occurred_at));

    let runner_merge = sorted_runner.iter().rev().find(|e| {
        matches!(
            e.event.as_str(),
            events::PR_MERGED | events::PR_MERGED_RECONCILED
        ) && (e.pr_number.is_none() || e.pr_number == pr_number)
    });

    let merged_at = pr_snapshot
        .and_then(|pr| pr.merged_at)
        .or_else(|| matching_github_merged.map(|ev| ev.occurred_at))
        .or_else(|| runner_merge.map(|e| e.ts))
        .or_else(|| {
            existing_matches_pr
                .then(|| existing.and_then(|lc| lc.merged_at))
                .flatten()
        });

    let closed_at = resolve_closed_at(
        issue_snapshot,
        &sorted_github,
        &sorted_runner,
        existing
            .and_then(|lc| lc.closed_at)
            .filter(outside_coverage),
    );

    let merged_by = pr_snapshot
        .and_then(|pr| pr.merged_by.clone())
        .or_else(|| matching_github_merged.and_then(|ev| ev.actor.clone()))
        .or_else(|| {
            runner_merge.and_then(|e| {
                e.fields
                    .get("merged_by")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        (e.event == events::PR_MERGED && !e.agent.trim().is_empty())
                            .then(|| e.agent.clone())
                    })
            })
        })
        .or_else(|| {
            existing_matches_pr
                .then(|| existing.and_then(|lc| lc.merged_by.clone()))
                .flatten()
        });

    let owner_agent = sorted_runner
        .iter()
        .rev()
        .find(|e| {
            !e.agent.trim().is_empty()
                && ((e.event == events::WORK_CLAIMED
                    && e.stage.as_ref().and_then(StageId::as_known_stage) != Some(Stage::Review))
                    || matches!(
                        e.event.as_str(),
                        events::PR_OPENED
                            | events::PR_HANDOFF_HUMAN_MERGE
                            | events::PR_MERGED
                            | events::ISSUE_COMPLETED
                    ))
        })
        .map(|e| e.agent.clone())
        .or_else(|| existing.and_then(|lc| lc.owner_agent.clone()));

    let status = if merged_at.is_some() {
        IssueLifecycleStatus::Merged
    } else if closed_at.is_some() {
        IssueLifecycleStatus::Closed
    } else if handoff_at.is_some() {
        IssueLifecycleStatus::AwaitingHumanMerge
    } else {
        derive_open_status(
            first_claimed_at,
            pr_opened_at,
            issue_snapshot,
            &sorted_github,
            &sorted_runner,
        )
    };

    let latest_runner_at = sorted_runner.last().map(|e| e.ts);
    let latest_github_at = sorted_github.last().map(|e| e.occurred_at);
    let updated_at = [
        latest_runner_at,
        merged_at,
        closed_at,
        handoff_at,
        pr_opened_at,
        first_claimed_at,
        triage_completed_at,
        issue_created_at,
        latest_github_at,
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(now);

    let decomposition_created_at = issue_created_at.unwrap_or(now);
    let mut breakdown = decompose_issue_timeline(&TimelineDecompositionInput {
        issue_created_at: decomposition_created_at,
        triage_completed_at,
        merged_at,
        closed_at,
        as_of: Some(now),
        runner_events: sorted_runner.clone(),
        github_events: sorted_github,
    });

    let mut review_rounds: u32 = 0;
    let mut escalation_count: u32 = 0;
    let mut total_ai_credits: f64 = 0.0;
    let mut total_input_tokens: u64 = 0;
    let mut total_output_tokens: u64 = 0;

    for ev in &sorted_runner {
        match ev.event.as_str() {
            events::REVIEW_SUBMITTED => {
                review_rounds = review_rounds.saturating_add(1);
            }
            events::ESCALATION_TRIGGERED => {
                escalation_count = escalation_count.saturating_add(1);
            }
            events::COPILOT_COMPLETED => {
                let usage = crate::copilot_usage::decode(&ev.fields);
                if let Some(credits) = usage.ai_credits {
                    total_ai_credits += credits;
                }
                if let Some(inp) = usage.input_tokens {
                    total_input_tokens = total_input_tokens.saturating_add(inp);
                }
                if let Some(out) = usage.output_tokens {
                    total_output_tokens = total_output_tokens.saturating_add(out);
                }
            }
            _ => {}
        }
    }

    let lifecycle = IssueLifecycleSummary {
        repo: repo.to_string(),
        issue_number,
        issue_trace_id: issue_trace_id.to_string(),
        workflow: sorted_runner
            .first()
            .map(|event| &event.workflow)
            .or_else(|| existing.map(|summary| &summary.workflow))
            .cloned()
            .unwrap_or_default(),
        has_runner_telemetry: !sorted_runner.is_empty(),
        status,
        owner_agent,
        pr_number,
        issue_created_at,
        triage_completed_at,
        first_claimed_at,
        pr_opened_at,
        handoff_at,
        merged_at,
        closed_at,
        merged_by,
        lead_time_ms: breakdown.lead_time_ms,
        cycle_time_ms: breakdown.cycle_time_ms,
        pre_claim_triage_wait_ms: breakdown.pre_claim_triage_wait_ms,
        pre_claim_backlog_wait_ms: breakdown.pre_claim_backlog_wait_ms,
        active_agent_execution_ms: breakdown.active_agent_execution_ms,
        remote_ci_wait_ms: breakdown.remote_ci_wait_ms,
        peer_review_queue_wait_ms: breakdown.peer_review_queue_wait_ms,
        human_wait_ms: breakdown.human_wait_ms,
        unattributed_gap_ms: breakdown.unattributed_gap_ms,
        rework_ms: breakdown.rework_ms,
        rework_unavailable: false,
        rework_active_agent_execution_ms: breakdown.rework_active_agent_execution_ms,
        rework_remote_ci_wait_ms: breakdown.rework_remote_ci_wait_ms,
        rework_peer_review_queue_wait_ms: breakdown.rework_peer_review_queue_wait_ms,
        rework_rounds: breakdown.rework_rounds,
        pre_claim_human_wait_ms: breakdown.pre_claim_human_wait_ms,
        first_pass_ms: breakdown.first_pass_ms,
        backward_loop_ms: breakdown.backward_loop_ms,
        intra_phase_loop_ms: breakdown.intra_phase_loop_ms,
        backward_loop_cycles: breakdown.backward_loop_cycles,
        intra_phase_loop_cycles: breakdown.intra_phase_loop_cycles,
        loop_breakdown: std::mem::take(&mut breakdown.loop_breakdown),
        review_rounds,
        escalation_count,
        total_ai_credits,
        total_input_tokens,
        total_output_tokens,
        updated_at,
    };
    let topology = issue_topology(&lifecycle, breakdown);
    (lifecycle, topology)
}

pub(super) fn issue_topology(
    lifecycle: &IssueLifecycleSummary,
    breakdown: TimelinePhaseBreakdown,
) -> UnitTopologyProjection {
    UnitTopologyProjection {
        repo: lifecycle.repo.clone(),
        workflow: lifecycle.workflow.clone(),
        unit_key: lifecycle.issue_trace_id.clone(),
        issue_number: Some(lifecycle.issue_number),
        has_runner_telemetry: lifecycle.has_runner_telemetry,
        stage_executions: breakdown.stage_executions,
        transitions: breakdown.transitions,
        loop_cycles: breakdown.loop_cycles,
    }
}

fn resolve_closed_at(
    issue_snapshot: Option<&GitHubIssueSnapshot>,
    sorted_github: &[StoredGitHubTimelineEvent],
    sorted_runner: &[LogRecord],
    cached_closed_at: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    if let Some(snap) = issue_snapshot {
        if snap.state.eq_ignore_ascii_case("open") {
            return None;
        }
        if snap.closed_at.is_some() {
            return snap.closed_at;
        }
    }

    let mut states = sorted_github.iter().rev().filter(|e| {
        e.entity_type == "issue"
            && (e.event_type.eq_ignore_ascii_case("closed")
                || e.event_type.eq_ignore_ascii_case("reopened"))
    });
    if let Some(last) = states.next() {
        if last.event_type.eq_ignore_ascii_case("reopened")
            || states
                .take_while(|e| e.occurred_at == last.occurred_at)
                .any(|e| {
                    e.event_type.eq_ignore_ascii_case("reopened")
                        && (last.is_provisional() || e.is_provisional())
                })
        {
            return None;
        }
        return Some(last.occurred_at);
    }

    sorted_runner
        .iter()
        .rev()
        .find(|e| e.event == events::ISSUE_COMPLETED)
        .map(|e| e.ts)
        .or(cached_closed_at)
}

fn derive_open_status(
    first_claimed_at: Option<DateTime<Utc>>,
    pr_opened_at: Option<DateTime<Utc>>,
    issue_snapshot: Option<&GitHubIssueSnapshot>,
    sorted_github: &[StoredGitHubTimelineEvent],
    sorted_runner: &[LogRecord],
) -> IssueLifecycleStatus {
    let active_labels = compute_active_labels(issue_snapshot, sorted_github);
    let escalated_by_label =
        active_labels.contains("needs-human") || active_labels.contains("needs-clarification");
    let latest_escalation_ts = sorted_runner
        .iter()
        .rev()
        .find(|e| e.event == events::ESCALATION_TRIGGERED)
        .map(|e| e.ts);
    let latest_progress_ts = sorted_runner
        .iter()
        .rev()
        .find(|e| {
            matches!(
                e.event.as_str(),
                events::WORK_CLAIMED | events::PR_OPENED | events::PR_HANDOFF_HUMAN_MERGE
            )
        })
        .map(|e| e.ts);
    let escalated_by_runner = match (latest_escalation_ts, latest_progress_ts) {
        (Some(esc), Some(prog)) => esc > prog,
        (Some(_), None) => true,
        (None, _) => false,
    };

    if escalated_by_label || escalated_by_runner {
        return IssueLifecycleStatus::Escalated;
    }

    if active_labels.contains("needs-review") {
        return IssueLifecycleStatus::AwaitingReview;
    }
    if let Some(opened_ts) = pr_opened_at {
        let later_author_work = sorted_runner.iter().any(|e| {
            e.ts > opened_ts
                && e.event == events::WORK_CLAIMED
                && e.stage.as_ref().and_then(StageId::as_known_stage) != Some(Stage::Review)
        });
        if !later_author_work {
            return IssueLifecycleStatus::AwaitingReview;
        }
    }

    if first_claimed_at.is_some() {
        return IssueLifecycleStatus::InProgress;
    }

    IssueLifecycleStatus::Open
}

pub(super) fn compute_active_labels(
    issue_snapshot: Option<&GitHubIssueSnapshot>,
    sorted_github: &[StoredGitHubTimelineEvent],
) -> BTreeSet<String> {
    if let Some(snap) = issue_snapshot {
        return snap.labels.iter().map(|l| l.to_ascii_lowercase()).collect();
    }

    let mut active = BTreeSet::new();
    for ev in sorted_github.iter().filter(|ev| ev.entity_type == "issue") {
        let Some(label) = ev.label_name.as_deref() else {
            continue;
        };
        let lower = label.to_ascii_lowercase();
        if ev.event_type.eq_ignore_ascii_case("labeled") {
            active.insert(lower);
        } else if ev.event_type.eq_ignore_ascii_case("unlabeled") {
            active.remove(&lower);
        }
    }
    active
}
