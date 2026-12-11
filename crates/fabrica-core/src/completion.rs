use crate::agent::{
    AssignmentEventType, IssueAssignmentEvent, LABEL_NEEDS_HUMAN, LABEL_NEEDS_TRIAGE,
    LABEL_REQUIRE_HUMAN_MERGE, has_any_label_ci,
};
use crate::attempt::parse_trace_anchor;
use crate::output::{FollowupCategory, FollowupProposal};
use chrono::{DateTime, Utc};
use globset::GlobBuilder;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::Write as _;

/// Result of evaluating the Stage 6 human reserved-path and label merge gate (ADR 0002).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanMergeGateDecision {
    pub requires_human_merge: bool,
    pub matched_paths: Vec<String>,
    pub has_require_human_merge_label: bool,
}

fn normalize_repo_path(path: &str) -> String {
    let replaced = path.trim().replace('\\', "/");
    let mut trimmed = replaced.as_str();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    trimmed.trim_start_matches('/').to_string()
}

/// Evaluates whether a PR must stop before `gh pr merge` at the Stage 6 human merge gate.
///
/// Triggers when ANY changed path matches a glob in `require_human_paths` (default `.fabrica/**`,
/// `.github/workflows/**`) OR when either the PR or linked issue carries `require-human-merge`.
pub fn evaluate_human_merge_gate(
    changed_files: &[String],
    require_human_paths: &[String],
    pr_labels: &[String],
    issue_labels: &[String],
) -> HumanMergeGateDecision {
    let has_label = has_any_label_ci(pr_labels, &[LABEL_REQUIRE_HUMAN_MERGE])
        || has_any_label_ci(issue_labels, &[LABEL_REQUIRE_HUMAN_MERGE]);

    let matchers: Vec<globset::GlobMatcher> = require_human_paths
        .iter()
        .filter_map(|raw| {
            let pat = normalize_repo_path(raw);
            if pat.is_empty() {
                return None;
            }
            GlobBuilder::new(&pat)
                .literal_separator(false)
                .build()
                .ok()
                .map(|g| g.compile_matcher())
        })
        .collect();

    let mut matched_set: BTreeSet<String> = BTreeSet::new();
    for raw_path in changed_files {
        let normalized = normalize_repo_path(raw_path);
        if normalized.is_empty() {
            continue;
        }
        if matchers.iter().any(|m| m.is_match(&normalized)) {
            matched_set.insert(normalized);
        }
    }

    let matched_paths: Vec<String> = matched_set.into_iter().collect();
    let requires_human_merge = !matched_paths.is_empty() || has_label;

    HumanMergeGateDecision {
        requires_human_merge,
        matched_paths,
        has_require_human_merge_label: has_label,
    }
}

/// Resolves the authoritative `first_claimed_at` timestamp per ADR 0003 Section 5:
/// earliest `assigned` timeline event on the issue, falling back to the PR trace anchor's
/// `claimed_at`, and finally `pr_created_at`.
pub fn resolve_first_claimed_at(
    issue_timeline: &[IssueAssignmentEvent],
    pr_body: &str,
    pr_created_at: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let earliest_assigned = issue_timeline
        .iter()
        .filter(|ev| ev.event_type == AssignmentEventType::Assigned)
        .filter_map(|ev| ev.created_at)
        .min();

    earliest_assigned
        .or_else(|| parse_trace_anchor(pr_body).map(|a| a.claimed_at))
        .or(pr_created_at)
}

/// Authoritative lifecycle timestamps for ADR 0003 `pr.merged` and `issue.completed` telemetry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleTimestamps {
    pub issue_created_at: Option<DateTime<Utc>>,
    pub triaged_at: Option<DateTime<Utc>>,
    pub first_claimed_at: Option<DateTime<Utc>>,
    pub pr_opened_at: Option<DateTime<Utc>>,
    pub merged_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// Standard ADR 0003 elapsed durations computed from [`LifecycleTimestamps`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleDurations {
    pub lead_time_ms: Option<u64>,
    pub triage_to_merge_ms: Option<u64>,
    pub cycle_time_ms: Option<u64>,
    pub end_to_end_ms: Option<u64>,
    pub claim_to_pr_ms: Option<u64>,
    pub pr_open_to_merge_ms: Option<u64>,
}

pub fn non_negative_duration_ms(
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
) -> Option<u64> {
    let s = start?;
    let e = end?;
    let ms = e.signed_duration_since(s).num_milliseconds();
    u64::try_from(ms).ok()
}

pub fn compute_lifecycle_durations(ts: &LifecycleTimestamps) -> LifecycleDurations {
    LifecycleDurations {
        lead_time_ms: non_negative_duration_ms(ts.issue_created_at, ts.merged_at),
        triage_to_merge_ms: non_negative_duration_ms(ts.triaged_at, ts.merged_at),
        cycle_time_ms: non_negative_duration_ms(ts.first_claimed_at, ts.merged_at),
        end_to_end_ms: non_negative_duration_ms(ts.first_claimed_at, ts.completed_at),
        claim_to_pr_ms: non_negative_duration_ms(ts.first_claimed_at, ts.pr_opened_at),
        pr_open_to_merge_ms: non_negative_duration_ms(ts.pr_opened_at, ts.merged_at),
    }
}

/// Formats the Stage 6 human merge-readiness handoff comment posted when `merge.require_human_paths`
/// or the `require-human-merge` label gates automated merge (ADR 0002).
#[allow(clippy::too_many_arguments)]
pub fn format_human_merge_handoff_comment(
    issue_number: u64,
    pr_number: u64,
    head_sha: &str,
    decision: &HumanMergeGateDecision,
    approvals_count: usize,
    required_approvals: u8,
    checks_count: usize,
    assigned_to: Option<&str>,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "## Ready for Human Merge (`{LABEL_NEEDS_HUMAN}`)\n");
    let _ = writeln!(
        out,
        "PR #{pr_number} for issue #{issue_number} passed all pre-merge checks on `{head_sha}`, \
         but stopped before automated merge at the Stage 6 human merge gate (ADR 0002).\n"
    );

    let _ = writeln!(out, "### Gate Triggers\n");
    if !decision.matched_paths.is_empty() {
        let _ = writeln!(
            out,
            "- **Matched reserved paths (`merge.require_human_paths`):**"
        );
        for path in &decision.matched_paths {
            let _ = writeln!(out, "  - `{path}`");
        }
    }
    if decision.has_require_human_merge_label {
        let _ = writeln!(
            out,
            "- **Explicit label gate:** `{LABEL_REQUIRE_HUMAN_MERGE}` label present on PR or linked issue"
        );
    }

    let _ = writeln!(out, "\n### Verification Results\n");
    let _ = writeln!(
        out,
        "- **Peer approvals on head SHA:** {approvals_count}/{required_approvals} distinct non-author approval(s)"
    );
    let _ = writeln!(
        out,
        "- **CI checks on head SHA:** all {checks_count} check(s) passed"
    );
    let _ = writeln!(
        out,
        "- **Mergeability:** cleanly mergeable against base branch"
    );
    if let Some(owner) = assigned_to {
        let _ = writeln!(out, "- **Assigned human owner:** @{owner}");
    }

    let _ = writeln!(
        out,
        "\nPlease review the reserved-path changes and merge PR #{pr_number} manually. \
         The local agent worktree has been cleaned up and Backlog `Outcome` was updated to \
         `Ready for human merge: PR #{pr_number}`."
    );
    out
}

/// Formats the GitHub Issue body for a Stage 7 follow-up proposal filed with `needs-triage`.
pub fn format_followup_issue_body(
    proposal: &FollowupProposal,
    parent_issue_number: u64,
    merged_pr_number: u64,
    merge_commit_sha: &str,
) -> String {
    let category_label = match proposal.category {
        FollowupCategory::Feature => "feature",
        FollowupCategory::Bug => "bug",
        FollowupCategory::TechDebt => "tech_debt",
        FollowupCategory::Conventions => "conventions",
    };

    let mut out = String::new();
    let _ = writeln!(out, "{}\n", proposal.body_markdown.trim());

    let _ = writeln!(out, "## Follow-up Metadata\n");
    let _ = writeln!(out, "- **Category:** `{category_label}`");
    if !proposal.rationale.trim().is_empty() {
        let _ = writeln!(out, "- **Rationale:** {}", proposal.rationale.trim());
    }
    if !proposal.subsystems.is_empty() {
        let tags: Vec<String> = proposal
            .subsystems
            .iter()
            .map(|s| format!("`{}`", s.trim().trim_matches('`')))
            .collect();
        let _ = writeln!(out, "- **Subsystems:** {}", tags.join(", "));
    }
    let _ = writeln!(
        out,
        "- **Origin:** Follow-up discovered in Stage 7 after closing #{parent_issue_number} via PR #{merged_pr_number} (`{merge_commit_sha}`)"
    );
    if !proposal.source_refs.is_empty() {
        let _ = writeln!(out, "- **Source references:**");
        for src in &proposal.source_refs {
            if !src.trim().is_empty() {
                let _ = writeln!(out, "  - {}", src.trim());
            }
        }
    }
    let _ = writeln!(
        out,
        "\n*Filed with `{LABEL_NEEDS_TRIAGE}` per ADR 0002. A human should triage and add this issue to the central Backlog Issue if prioritized.*"
    );
    out
}

/// Formats the brief note posted on the closed issue when Stage 7 follow-up output fails validation
/// after repair (ADR 0003 Section 3).
pub fn format_stage7_validation_failure_note(
    pr_number: u64,
    reason_code: &str,
    detail: &str,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Stage 7 follow-up discovery after merging PR #{pr_number} did not produce valid structured output (`{reason_code}`)."
    );
    if !detail.trim().is_empty() {
        let _ = writeln!(out, "\nDetails: {}", detail.trim());
    }
    let _ = writeln!(
        out,
        "\nNo follow-up issues were filed; worktree and local branch cleanup proceeded unconditionally per ADR 0003."
    );
    out
}

/// Formats the brief diagnostic note posted on the closed issue when Stage 6 Backlog Issue cleanup
/// cannot be applied (e.g. schema/malformed error) so cleanup continues unconditionally to Stage 7.
pub fn format_stage6_backlog_fallback_note(pr_number: u64, detail: &str) -> String {
    format!(
        "PR #{pr_number} was merged, but Stage 6 could not update the central Backlog Issue automatically: {detail}\n\n\
         Please remove this issue's row (and unblock dependent prerequisites) in the Backlog Issue manually. \
         The runner proceeded unconditionally to Stage 7 cleanup per ADR 0004."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn human_merge_gate_matches_default_reserved_globs_and_normalizes_paths() {
        let patterns = vec![
            ".fabrica/**".to_string(),
            ".github/workflows/**".to_string(),
        ];
        let changed = vec![
            "crates/fabrica-agent/src/runner.rs".to_string(),
            "./.fabrica/config.yml".to_string(),
            ".fabrica/prompts/review.append.md".to_string(),
            ".github/workflows/ci.yml".to_string(),
        ];

        let decision = evaluate_human_merge_gate(&changed, &patterns, &[], &[]);
        assert!(decision.requires_human_merge);
        assert!(!decision.has_require_human_merge_label);
        assert_eq!(
            decision.matched_paths,
            vec![
                ".fabrica/config.yml",
                ".fabrica/prompts/review.append.md",
                ".github/workflows/ci.yml",
            ]
        );
    }

    #[test]
    fn human_merge_gate_triggers_on_label_on_either_pr_or_issue() {
        let patterns = vec![".fabrica/**".to_string()];
        let changed = vec!["src/lib.rs".to_string()];

        let on_pr = evaluate_human_merge_gate(
            &changed,
            &patterns,
            &["Require-Human-Merge".to_string()],
            &[],
        );
        assert!(on_pr.requires_human_merge);
        assert!(on_pr.has_require_human_merge_label);
        assert_eq!(on_pr.matched_paths, Vec::<String>::new());

        let on_issue = evaluate_human_merge_gate(
            &changed,
            &patterns,
            &[],
            &["require-human-merge".to_string()],
        );
        assert!(on_issue.requires_human_merge);
        assert!(on_issue.has_require_human_merge_label);
        assert_eq!(on_issue.matched_paths, Vec::<String>::new());

        let clean =
            evaluate_human_merge_gate(&changed, &patterns, &["enhancement".to_string()], &[]);
        assert!(!clean.requires_human_merge);
    }

    #[test]
    fn resolve_first_claimed_at_prefers_timeline_then_trace_anchor_then_pr_created() {
        let t1 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap();
        let t3 = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();

        let timeline = vec![
            IssueAssignmentEvent {
                event_type: AssignmentEventType::Assigned,
                assignee: "adam".to_string(),
                created_at: Some(t2),
            },
            IssueAssignmentEvent {
                event_type: AssignmentEventType::Assigned,
                assignee: "adam".to_string(),
                created_at: Some(t1),
            },
        ];
        let body_with_anchor = "Closes #13\n<!-- fabrica:trace v=1 issue=13 trace_id=4d8f2a1c9b7e3051a6c4e2d8f0193b7a claimed_at=2026-12-10T11:30:00Z -->\n";

        assert_eq!(
            resolve_first_claimed_at(&timeline, body_with_anchor, Some(t3)),
            Some(t1)
        );
        assert_eq!(
            resolve_first_claimed_at(&[], body_with_anchor, Some(t3)),
            Some(Utc.with_ymd_and_hms(2026, 12, 10, 11, 30, 0).unwrap())
        );
        assert_eq!(
            resolve_first_claimed_at(&[], "Closes #13", Some(t3)),
            Some(t3)
        );
    }

    #[test]
    fn compute_lifecycle_durations_handles_all_milestones_and_null_triage() {
        let ts = LifecycleTimestamps {
            issue_created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap()),
            triaged_at: None,
            first_claimed_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 10, 10, 0).unwrap()),
            pr_opened_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 10, 25, 0).unwrap()),
            merged_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 10, 40, 0).unwrap()),
            completed_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 10, 45, 0).unwrap()),
        };
        let d = compute_lifecycle_durations(&ts);
        assert_eq!(d.lead_time_ms, Some(40 * 60 * 1000));
        assert_eq!(d.triage_to_merge_ms, None);
        assert_eq!(d.cycle_time_ms, Some(30 * 60 * 1000));
        assert_eq!(d.end_to_end_ms, Some(35 * 60 * 1000));
        assert_eq!(d.claim_to_pr_ms, Some(15 * 60 * 1000));
        assert_eq!(d.pr_open_to_merge_ms, Some(15 * 60 * 1000));
    }

    #[test]
    fn format_followup_issue_body_includes_category_backlinks_and_triage_notice() {
        let proposal = FollowupProposal {
            category: FollowupCategory::Conventions,
            title: "Document Stage 6 reserved-path rules in AGENTS.md".to_string(),
            rationale: "Peer review surfaced missing guidance on reserved paths.".to_string(),
            subsystems: vec!["agent".to_string(), "docs".to_string()],
            body_markdown: "## Context\n\nUpdate AGENTS.md with reserved-path notes.".to_string(),
            source_refs: vec!["PR #42 review comment".to_string()],
        };
        let body = format_followup_issue_body(&proposal, 13, 42, "abcdef1234");
        assert!(body.contains("`conventions`"));
        assert!(body.contains("#13"));
        assert!(body.contains("PR #42"));
        assert!(body.contains("`abcdef1234`"));
        assert!(body.contains("`needs-triage`"));
        assert!(body.contains("PR #42 review comment"));
    }
}
