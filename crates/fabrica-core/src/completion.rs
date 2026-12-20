use crate::agent::{
    AssignmentEventType, IssueAssignmentEvent, LABEL_NEEDS_HUMAN, LABEL_NEEDS_TRIAGE,
    LABEL_REQUIRE_HUMAN_MERGE, has_any_label_ci, normalize_issue_subsystems,
    parse_issue_subsystems,
};
use crate::attempt::{PrConversationComment, is_valid_sha40, parse_trace_anchor};
use crate::convergence::{PrReview, is_decisive_review_state};
use crate::diagnostics::is_bot_login;
use crate::marker::{HoldPurpose, TrustedActorPolicy, VerifiedTraceAnchor};
use crate::output::{FollowupCategory, FollowupProposal};
use chrono::{DateTime, Utc};
use globset::GlobBuilder;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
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
/// `.github/CODEOWNERS`, `.github/workflows/**`) OR when either the PR or linked issue carries
/// `require-human-merge`.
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

/// Returns `true` if any changed file modifies a GitHub Actions workflow under `.github/workflows/`.
pub fn touches_github_workflows(changed_files: &[String]) -> bool {
    changed_files
        .iter()
        .map(|raw| normalize_repo_path(raw))
        .any(|normalized| normalized.starts_with(".github/workflows/"))
}

/// Returns `true` if a GitHub merge error indicates missing `workflows` permission on the token.
pub fn is_missing_workflows_permission_error(err_msg: &str) -> bool {
    let lower = err_msg.to_ascii_lowercase();
    (lower.contains("refusing to allow")
        && (lower.contains("workflow") || lower.contains(".github/workflows")))
        || lower.contains("without `workflows` permission")
        || lower.contains("without `workflow` scope")
        || lower.contains("without workflows permission")
        || lower.contains("without workflow scope")
}

fn is_automated_reviewer(login: &str, policy: &TrustedActorPolicy) -> bool {
    is_bot_login(login) || policy.is_in_trusted_pool(login)
}

/// Extracts distinct human reviewers other than the author whose **latest** decisive review on the
/// PR (`APPROVED`, `CHANGES_REQUESTED`, or `DISMISSED`) is `APPROVED` pinned to the exact
/// `head_sha`.
///
/// Decisive reviews are evaluated across the entire PR before checking `head_sha` so that a later
/// `CHANGES_REQUESTED` or `DISMISSED` review (even with a different or missing `commit_id`)
/// revokes an earlier `APPROVED` review on `head_sha`.
pub fn human_merge_approval_candidates(
    pr_author: &str,
    head_sha: &str,
    reviews: &[PrReview],
    policy: &TrustedActorPolicy,
) -> Vec<String> {
    let head_sha = head_sha.trim();
    if head_sha.is_empty() {
        return Vec::new();
    }

    let mut ordered: Vec<&PrReview> = reviews
        .iter()
        .filter(|r| !r.author.trim().is_empty())
        .filter(|r| !r.author.trim().eq_ignore_ascii_case(pr_author.trim()))
        .filter(|r| !is_automated_reviewer(&r.author, policy))
        .filter(|r| is_decisive_review_state(&r.state))
        .collect();
    ordered.sort_by_key(|r| (r.submitted_at, r.id));

    let mut latest: BTreeMap<String, &PrReview> = BTreeMap::new();
    for review in ordered {
        latest.insert(review.author.trim().to_ascii_lowercase(), review);
    }

    latest
        .into_values()
        .filter(|r| r.state.eq_ignore_ascii_case("APPROVED"))
        .filter(|r| {
            r.commit_id
                .as_deref()
                .is_some_and(|cid| cid.trim().eq_ignore_ascii_case(head_sha))
        })
        .map(|r| r.author.trim().to_string())
        .collect()
}

/// Returns the eligible reviewer or the ADR 0022 telemetry reason for skipping the request.
/// Only manual-merge handoffs suppress an existing approval.
pub fn human_review_request_target<'a>(
    reviewer: Option<&'a str>,
    pr_author: &str,
    manual_merge: Option<(&str, &[PrReview])>,
    policy: &TrustedActorPolicy,
) -> Result<&'a str, &'static str> {
    let login = reviewer.ok_or("no_human_resolved")?;
    if login.eq_ignore_ascii_case(pr_author.trim()) {
        return Err("pr_author");
    }
    if is_automated_reviewer(login, policy) {
        return Err("bot_actor");
    }
    if let Some((head_sha, reviews)) = manual_merge
        && human_merge_approval_candidates(pr_author, head_sha, reviews, policy)
            .iter()
            .any(|author| author.eq_ignore_ascii_case(login))
    {
        return Err("already_approved_head");
    }
    Ok(login)
}

/// Returns the first reviewer login that satisfies the Stage 6 human merge gate on `head_sha`:
///
/// - Reviewer is not `pr_author`, a bot, the runner, or a configured pool peer.
/// - Reviewer's latest decisive review on the PR is `APPROVED` pinned to `head_sha`.
/// - Reviewer holds repository `write`, `maintain`, or `admin` permission (present in
///   `write_authorized_logins`, compared case-insensitively).
pub fn find_authorized_human_merge_approver(
    pr_author: &str,
    head_sha: &str,
    reviews: &[PrReview],
    write_authorized_logins: &BTreeSet<String>,
    policy: &TrustedActorPolicy,
) -> Option<String> {
    human_merge_approval_candidates(pr_author, head_sha, reviews, policy)
        .into_iter()
        .find(|candidate| {
            write_authorized_logins
                .iter()
                .any(|authorized| authorized.trim().eq_ignore_ascii_case(candidate))
        })
}

/// Resolves the authoritative `first_claimed_at` timestamp per ADR 0003 Section 5 and ADR 0016:
/// earliest `assigned` timeline event on the issue, falling back to an ADR 0016 verified PR
/// `fabrica:trace` anchor's `claimed_at`, and finally `pr_created_at`.
pub fn resolve_first_claimed_at_with_trace(
    issue_timeline: &[IssueAssignmentEvent],
    verified_trace: Option<&VerifiedTraceAnchor>,
    pr_created_at: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let earliest_assigned = issue_timeline
        .iter()
        .filter(|ev| ev.event_type == AssignmentEventType::Assigned)
        .filter_map(|ev| ev.created_at)
        .min();

    earliest_assigned
        .or_else(|| verified_trace.map(|a| a.claimed_at))
        .or(pr_created_at)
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

fn handoff_prefix(issue: u64, pr: u64) -> String {
    format!(
        "## Ready for Human Merge (`{LABEL_NEEDS_HUMAN}`)\n\nPR #{pr} for issue #{issue} passed all pre-merge checks on `"
    )
}

const HANDOFF_STOP: &str =
    "`, but stopped before automated merge at the Stage 6 human merge gate (ADR 0002).";

/// This author summary is not a receipt, approval or release.
pub fn handoff_summary(body: &str, issue: u64, pr: u64) -> Option<(&str, HoldPurpose)> {
    let (head, text) = body
        .strip_prefix(&handoff_prefix(issue, pr))?
        .split_once(HANDOFF_STOP)?;
    if !is_valid_sha40(head) {
        return None;
    }
    let purpose = if text.contains("**manual merge is required**") {
        HoldPurpose::ManualOnly
    } else {
        HoldPurpose::HumanMerge
    };
    Some((head, purpose))
}

/// Prior handoffs can only tighten the live gate.
pub fn prior_handoff(
    comments: &[PrConversationComment],
    author: &str,
    issue: u64,
    pr: u64,
) -> Option<HoldPurpose> {
    let mut prior = None;
    for comment in comments {
        if comment.author_login.eq_ignore_ascii_case(author)
            && let Some((_, purpose)) = handoff_summary(&comment.body, issue, pr)
        {
            prior = Some(purpose);
            if purpose == HoldPurpose::ManualOnly {
                break;
            }
        }
    }
    prior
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
    manual_merge_only_reason: Option<&str>,
) -> String {
    let mut out = handoff_prefix(issue_number, pr_number);
    let _ = writeln!(out, "{head_sha}{HANDOFF_STOP}\n");

    let _ = writeln!(out, "### Gate Triggers\n");
    if decision.requires_human_merge
        && decision.matched_paths.is_empty()
        && !decision.has_require_human_merge_label
    {
        let _ = writeln!(
            out,
            "- A prior Stage 6 handoff requires human approval of this head."
        );
    }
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
    if let Some(reason) = manual_merge_only_reason {
        let _ = writeln!(out, "- **Workflow permissions:** {reason}");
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

    let requires_manual_merge =
        manual_merge_only_reason.is_some() || touches_github_workflows(&decision.matched_paths);
    let _ = writeln!(out, "\n### Next Steps\n");
    if requires_manual_merge {
        let _ = writeln!(
            out,
            "Because this PR modifies `.github/workflows/**` (or the agent token lacks GitHub \
             `workflows` permission), **manual merge is required**—approving and removing \
             `{LABEL_NEEDS_HUMAN}` cannot allow the agent to merge workflow files automatically. \
             Please review the changes and merge PR #{pr_number} manually."
        );
    } else {
        let _ = writeln!(
            out,
            "- **Option 1 (automated merge + cleanup):** Approve PR #{pr_number} on commit \
             `{head_sha}` and remove `{LABEL_NEEDS_HUMAN}` from PR #{pr_number}. The agent \
             clears only a verified matching hold on issue #{issue_number} and rechecks all \
             merge gates. After merge it updates the Backlog and runs Stage 7 follow-up discovery. \
             If the issue stays paused, inspect its hold before clearing it manually."
        );
        let _ = writeln!(
            out,
            "- **Option 2 (manual merge):** Review and merge PR #{pr_number} manually \
             (note: PRs modifying `.github/workflows/**` always require manual merge)."
        );
    }
    let _ = writeln!(
        out,
        "\nThe agent will clean up its worktree and reconcile Backlog `Outcome` to \
         `Ready for human merge: PR #{pr_number}` after verification."
    );
    out
}

pub fn followup_origin(issue: u64, pr: u64, merge_sha: &str) -> String {
    format!(
        "- **Origin:** Follow-up discovered in Stage 7 after closing #{issue} via PR #{pr} (`{merge_sha}`)"
    )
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

    let body = proposal.body_markdown.trim();
    let (embedded_tags, fields) = parse_issue_subsystems(body);
    let mut out = String::new();
    let mut start = 0;
    for field in fields {
        out.push_str(&body[start..field.start]);
        start = field.end;
    }
    out.push_str(&body[start..]);
    out.truncate(out.trim_end().len());
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    let mut tags = normalize_issue_subsystems(proposal.subsystems.iter().map(String::as_str));
    if tags.is_empty() {
        tags = embedded_tags;
    }
    if !tags.is_empty() {
        let _ = writeln!(out, "## Subsystems\n\n`{}`\n", tags.join("`, `"));
    }
    let _ = writeln!(out, "## Follow-up Metadata\n");
    let _ = writeln!(out, "- **Category:** `{category_label}`");
    if !proposal.rationale.trim().is_empty() {
        let _ = writeln!(out, "- **Rationale:** {}", proposal.rationale.trim());
    }
    let origin = followup_origin(parent_issue_number, merged_pr_number, merge_commit_sha);
    let _ = writeln!(out, "{origin}");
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

/// Classification of a Stage 6b `PUT /repos/{owner}/{repo}/pulls/{pr}/merge` error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrMergeFailureKind {
    /// Concurrent merge to the base branch, merge conflicts, out-of-date branch, or transient
    /// mergeability race (GitHub HTTP 405/409). Recoverable by returning to Stage 5c to refresh
    /// `origin/main` and merge/resolve conflicts.
    BaseConflictOrOutOfDate,
    /// PR head branch advanced remotely (`expected_head_sha` mismatch, GitHub HTTP 409).
    /// Recoverable by reconstructing the remote PR worktree and re-entering Stage 5.
    HeadBranchModified,
    /// Permanent or policy failure (403 permissions, 404, 422, disallowed merge method,
    /// draft PR, branch-protection policy error, etc.). Must escalate immediately.
    Permanent,
}

/// Classifies an error string returned from Stage 6b `merge_pull_request` into a recoverable
/// concurrent-merge race or a permanent failure.
pub fn classify_pr_merge_failure(err_msg: &str) -> PrMergeFailureKind {
    const RECOVERABLE_BASE_MARKERS: &[&str] = &[
        "pull request has merge conflicts",
        "merge conflict",
        "base branch was modified",
        "pull request is not mergeable",
        "not up to date",
        "out of date",
        "out-of-date",
        "must be up to date with base",
        "branch is behind",
        "mergeable state",
        "mergeability",
    ];

    let lower = err_msg.to_ascii_lowercase();
    let is_405 = lower.contains("http 405")
        || lower.contains("\"status\":\"405\"")
        || lower.contains("\"status\": \"405\"");
    let is_409 = lower.contains("http 409")
        || lower.contains("\"status\":\"409\"")
        || lower.contains("\"status\": \"409\"");

    if !is_405 && !is_409 {
        return PrMergeFailureKind::Permanent;
    }

    if is_409
        && (lower.contains("head branch was modified")
            || lower.contains("expected head sha")
            || lower.contains("does not match"))
    {
        return PrMergeFailureKind::HeadBranchModified;
    }

    if RECOVERABLE_BASE_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return PrMergeFailureKind::BaseConflictOrOutOfDate;
    }

    PrMergeFailureKind::Permanent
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
    fn followup_subsystems_round_trip_to_matching_adrs() {
        use crate::agent::{extract_subsystems_from_issue_body, select_relevant_adrs};

        let index = "\
| ADR | Title | Subsystems | Summary | Status |
|---|---|---|---|---|
| [0001](./0001-repo.md) | Repo | `repo` | Layout | Accepted |
| [0002](./0002-tools.md) | Tools | `tools`, `agent` | Helpers | Accepted |
| [0003](./0003-ui.md) | UI | `webapp` | Views | Accepted |
";
        for (subsystems, expected, expected_selection) in [
            (
                vec!["tools"],
                vec!["tools"],
                vec![
                    ("docs/adrs/0001-repo.md".to_string(), false),
                    ("docs/adrs/0002-tools.md".to_string(), true),
                    ("docs/adrs/0003-ui.md".to_string(), false),
                ],
            ),
            (
                vec![" `Tools` ", "tools", "", "webapp", "New Platform"],
                vec!["Tools", "webapp", "New Platform"],
                vec![
                    ("docs/adrs/0001-repo.md".to_string(), false),
                    ("docs/adrs/0002-tools.md".to_string(), true),
                    ("docs/adrs/0003-ui.md".to_string(), true),
                ],
            ),
        ] {
            let proposal = FollowupProposal {
                open_work_check: crate::output::OpenWorkCheck::Distinct,
                category: FollowupCategory::Bug,
                title: "Repair the helper".into(),
                rationale: "Found during review.".into(),
                subsystems: subsystems.into_iter().map(String::from).collect(),
                body_markdown: "## Context\n\nSee ADR 0001.\n\n### Subsystems\n\nrepo\n\n\
                                ## Scope\n\nKeep this scope.\n\n> ## Subsystems\n> example"
                    .into(),
                source_refs: vec!["PR #42".into()],
            };
            let body = format_followup_issue_body(&proposal, 13, 42, "abcdef1234");
            let tags = extract_subsystems_from_issue_body(&body);
            assert_eq!(tags, expected);
            let selection = select_relevant_adrs(index, &tags, &[]);
            assert_eq!(selection.unmatched_subsystem_count, 0);
            assert_eq!(selection.paths, expected_selection);
            assert!(body.contains(&format!("## Subsystems\n\n`{}`\n", expected.join("`, `"))));
            assert!(!body.contains("### Subsystems"));
            assert!(body.contains("## Scope\n\nKeep this scope.\n\n> ## Subsystems\n> example"));
            assert!(!body.contains("**Subsystems:**"));
        }
    }

    #[test]
    fn format_followup_issue_body_includes_category_backlinks_and_triage_notice() {
        let proposal = FollowupProposal {
            open_work_check: crate::output::OpenWorkCheck::Distinct,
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

    #[test]
    fn classify_pr_merge_failure_identifies_recoverable_races_and_permanent_errors() {
        // Exact GitHub 405 conflict response when a concurrent PR merges to `main`.
        assert_eq!(
            classify_pr_merge_failure(
                r#"GitHub operation failed: GitHub API returned HTTP 405: {"message":"Pull Request has merge conflicts","documentation_url":"https://docs.github.com/rest/pulls/pulls#merge-a-pull-request","status":"405"}"#
            ),
            PrMergeFailureKind::BaseConflictOrOutOfDate
        );
        assert_eq!(
            classify_pr_merge_failure(
                r#"GitHub API returned HTTP 405: {"message":"Base branch was modified. Review and try the merge again.","status":"405"}"#
            ),
            PrMergeFailureKind::BaseConflictOrOutOfDate
        );
        assert_eq!(
            classify_pr_merge_failure(
                r#"GitHub API returned HTTP 405: {"message":"Pull Request is not mergeable","status":"405"}"#
            ),
            PrMergeFailureKind::BaseConflictOrOutOfDate
        );
        assert_eq!(
            classify_pr_merge_failure(
                r#"GitHub API returned HTTP 405: {"message":"Required status check failed: branch is out-of-date with base branch","status":"405"}"#
            ),
            PrMergeFailureKind::BaseConflictOrOutOfDate
        );
        assert_eq!(
            classify_pr_merge_failure(
                r#"GitHub API returned HTTP 409: {"message":"Merge conflict","status":"409"}"#
            ),
            PrMergeFailureKind::BaseConflictOrOutOfDate
        );
        assert_eq!(
            classify_pr_merge_failure(
                r#"GitHub API returned HTTP 409: {"message":"Head branch was modified. Review and try the merge again.","status":"409"}"#
            ),
            PrMergeFailureKind::HeadBranchModified
        );

        // Permanent errors must NOT trigger Stage 5 retries.
        for permanent in [
            r#"GitHub API returned HTTP 403: {"message":"refusing to allow a GitHub App to create or update workflow `.github/workflows/ci.yml` without `workflows` permission","status":"403"}"#,
            r#"GitHub API returned HTTP 404: {"message":"Not Found","status":"404"}"#,
            r#"GitHub API returned HTTP 422: {"message":"Invalid merge_method","status":"422"}"#,
            r#"GitHub API returned HTTP 405: {"message":"Squash merges are not allowed on this repository","status":"405"}"#,
            r#"GitHub API returned HTTP 405: {"message":"Draft pull requests cannot be merged","status":"405"}"#,
            r#"GitHub API returned HTTP 405: {"message":"Pull Request is not open","status":"405"}"#,
            r#"GitHub API returned HTTP 405: {"message":"At least 1 approving review is required by reviewers with write access.","status":"405"}"#,
            r#"GitHub API returned HTTP 405: {"message":"Required status check \"CI\" is expected.","status":"405"}"#,
            "failed to spawn gh CLI: No such file or directory",
        ] {
            assert_eq!(
                classify_pr_merge_failure(permanent),
                PrMergeFailureKind::Permanent,
                "expected Permanent for: {permanent}"
            );
        }
    }

    fn make_review(
        id: u64,
        author: &str,
        state: &str,
        commit_id: Option<&str>,
        minute: u32,
    ) -> PrReview {
        PrReview {
            id,
            author: author.to_string(),
            author_association: crate::attempt::AuthorAssociation::Member,
            state: state.to_string(),
            commit_id: commit_id.map(str::to_string),
            body: String::new(),
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 12, 10, minute, 0).unwrap()),
        }
    }

    #[test]
    fn human_review_request_only_skips_active_owner_approval_for_manual_merge() {
        let policy = TrustedActorPolicy::default();
        let mut reviews = vec![
            make_review(1, "owner", "APPROVED", Some("old"), 1),
            make_review(2, "other", "APPROVED", Some("head"), 2),
        ];
        let target = |reviews: &[PrReview]| {
            human_review_request_target(Some("Owner"), "author", Some(("head", reviews)), &policy)
        };
        assert_eq!(target(&reviews), Ok("Owner"));
        reviews.push(make_review(3, "owner", "APPROVED", Some("head"), 3));
        assert_eq!(target(&reviews), Err("already_approved_head"));
        assert_eq!(
            human_review_request_target(Some("Owner"), "author", None, &policy),
            Ok("Owner")
        );
        reviews.push(make_review(4, "owner", "DISMISSED", None, 4));
        assert_eq!(target(&reviews), Ok("Owner"));
    }

    #[test]
    fn human_gate_and_review_requests_exclude_self_and_configured_machine_users() {
        let policy = TrustedActorPolicy::new("agent-alpha", ["agent-beta"]);
        let reviews = [
            make_review(1, "Agent-Alpha", "APPROVED", Some("head"), 1),
            make_review(2, "AGENT-BETA", "APPROVED", Some("head"), 2),
            make_review(3, "maintainer", "APPROVED", Some("head"), 3),
        ];
        let mut writers = BTreeSet::from(["agent-alpha".into(), "agent-beta".into()]);
        assert_eq!(
            human_merge_approval_candidates("author", "head", &reviews, &policy),
            ["maintainer"]
        );
        assert_eq!(
            find_authorized_human_merge_approver("author", "head", &reviews, &writers, &policy),
            None
        );
        writers.insert("maintainer".into());
        assert_eq!(
            find_authorized_human_merge_approver("author", "head", &reviews, &writers, &policy),
            Some("maintainer".into())
        );
        for login in ["Agent-Alpha", "AGENT-BETA"] {
            assert_eq!(
                human_review_request_target(
                    Some(login),
                    "author",
                    Some(("head", &reviews)),
                    &policy
                ),
                Err("bot_actor")
            );
        }
    }

    #[test]
    fn authorized_human_approval_on_exact_head_sha_satisfies_gate() {
        let policy = TrustedActorPolicy::new("agent-self", Vec::<String>::new());
        let sha = "a".repeat(40);
        let reviews = vec![
            make_review(1, "agent-reviewer[bot]", "APPROVED", Some(&sha), 1),
            make_review(2, "maintainer-alice", "APPROVED", Some(&sha), 2),
            make_review(3, "maintainer-alice", "COMMENTED", Some(&sha), 3),
            make_review(4, "Agent-Self", "APPROVED", Some(&sha), 4),
        ];
        let candidates =
            human_merge_approval_candidates("agent-author[bot]", &sha, &reviews, &policy);
        assert_eq!(candidates, vec!["maintainer-alice".to_string()]);

        let writers = BTreeSet::from(["Maintainer-Alice".to_string()]);
        assert_eq!(
            find_authorized_human_merge_approver(
                "agent-author[bot]",
                &sha,
                &reviews,
                &writers,
                &policy
            ),
            Some("maintainer-alice".to_string())
        );
    }

    #[test]
    fn bot_author_and_non_write_approvals_do_not_satisfy_gate() {
        let policy = TrustedActorPolicy::default();
        let sha = "b".repeat(40);
        let reviews = vec![
            make_review(1, "agent-author", "APPROVED", Some(&sha), 1),
            make_review(2, "fabrica-peer[bot]", "APPROVED", Some(&sha), 2),
            make_review(3, "external-reader", "APPROVED", Some(&sha), 3),
        ];
        let candidates = human_merge_approval_candidates("agent-author", &sha, &reviews, &policy);
        assert_eq!(candidates, vec!["external-reader".to_string()]);

        let writers = BTreeSet::from(["maintainer-alice".to_string()]);
        assert_eq!(
            find_authorized_human_merge_approver("agent-author", &sha, &reviews, &writers, &policy),
            None
        );
    }

    #[test]
    fn stale_sha_or_later_changes_requested_or_dismissed_revokes_human_approval() {
        let policy = TrustedActorPolicy::default();
        let sha_old = "c".repeat(40);
        let sha_new = "d".repeat(40);
        let writers = BTreeSet::from(["maintainer-alice".to_string()]);

        // Stale SHA after conflict resolution or feedback push
        let stale_reviews = vec![make_review(
            1,
            "maintainer-alice",
            "APPROVED",
            Some(&sha_old),
            1,
        )];
        assert_eq!(
            find_authorized_human_merge_approver(
                "agent-author",
                &sha_new,
                &stale_reviews,
                &writers,
                &policy,
            ),
            None
        );

        // Later CHANGES_REQUESTED (even without commit_id) revokes earlier approval on sha_new
        let revoked_by_changes = vec![
            make_review(1, "maintainer-alice", "APPROVED", Some(&sha_new), 1),
            make_review(2, "maintainer-alice", "CHANGES_REQUESTED", None, 2),
        ];
        assert_eq!(
            find_authorized_human_merge_approver(
                "agent-author",
                &sha_new,
                &revoked_by_changes,
                &writers,
                &policy,
            ),
            None
        );

        // Later DISMISSED revokes earlier approval on sha_new
        let revoked_by_dismiss = vec![
            make_review(1, "maintainer-alice", "APPROVED", Some(&sha_new), 1),
            make_review(2, "maintainer-alice", "DISMISSED", Some(&sha_new), 2),
        ];
        assert_eq!(
            find_authorized_human_merge_approver(
                "agent-author",
                &sha_new,
                &revoked_by_dismiss,
                &writers,
                &policy,
            ),
            None
        );
    }

    #[test]
    fn workflow_detection_and_missing_workflows_permission_error_matching() {
        assert!(touches_github_workflows(&[
            "src/lib.rs".to_string(),
            "./.github/workflows/ci.yml".to_string()
        ]));
        assert!(!touches_github_workflows(&[
            ".fabrica/config.yml".to_string(),
            ".github/instructions/rust.instructions.md".to_string(),
        ]));

        assert!(is_missing_workflows_permission_error(
            "HTTP 403: refusing to allow a GitHub App to create or update workflow `.github/workflows/ci.yml` without `workflows` permission"
        ));
        assert!(is_missing_workflows_permission_error(
            "refusing to allow a Personal Access Token to create or update workflow `.github/workflows/release.yml` without `workflow` scope"
        ));
        assert!(!is_missing_workflows_permission_error(
            "HTTP 405: Pull Request is not mergeable"
        ));
    }

    #[test]
    fn handoff_comment_documents_approve_and_unlabel_and_workflow_manual_merge() {
        let decision = HumanMergeGateDecision {
            requires_human_merge: true,
            matched_paths: vec![".fabrica/config.yml".to_string()],
            has_require_human_merge_label: false,
        };
        let comment = format_human_merge_handoff_comment(
            72,
            101,
            "abcdef1234",
            &decision,
            1,
            1,
            3,
            Some("maintainer-alice"),
            None,
        );
        assert!(
            comment.contains("Approve PR #101 on commit `abcdef1234` and remove `needs-human`")
        );
        assert!(comment.contains("Stage 7"));
        assert!(comment.contains(".github/workflows/**"));

        let wf_decision = HumanMergeGateDecision {
            requires_human_merge: true,
            matched_paths: vec![".github/workflows/ci.yml".to_string()],
            has_require_human_merge_label: false,
        };
        let wf_comment = format_human_merge_handoff_comment(
            72,
            102,
            "abcdef1234",
            &wf_decision,
            1,
            1,
            3,
            Some("maintainer-alice"),
            Some("PR modifies `.github/workflows/**`."),
        );
        assert!(wf_comment.contains("**manual merge is required**"));
        assert!(wf_comment.contains("workflows"));
    }
}
