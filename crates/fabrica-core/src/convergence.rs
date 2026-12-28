use crate::agent::{
    AgentPullRequest, AssignmentEventType, IssueAssignmentEvent, LABEL_NEEDS_CLARIFICATION,
    LABEL_NEEDS_HUMAN, LABEL_NEEDS_REVIEW, has_any_label_ci,
};
use crate::attempt::{
    AuthorAssociation, CommentMarkerRejection, MarkerError, PrConversationComment,
    comment_has_verified_author_feedback_marker, is_valid_marker_value, is_valid_sha40,
    latest_author_feedback_marker_at,
};
use crate::config::{
    BranchUpdatePolicy, CiContext, FabricaConfig, GitHubCheckRunsMode, MergeMode,
    ReconciliationConfig, ReviewCiPolicy, TestValidityMode,
};
use crate::diagnostics::is_bot_login;
use crate::marker::{
    KnownMarkerKind, MarkerFormatError, MarkerRejection, MarkerRejectionReason, MarkerSurface,
    MarkerVerificationContext, ParsedMarker, TrustedActorPolicy, extract_markers, format_kv_marker,
    review_claim_expired, verify_review_claim_freshness, verify_review_claim_scope,
};
use crate::output::{
    CiFixOutput, ConflictResolutionOutput, DiffSide, DispositionAction, FeedbackDisposition,
    FeedbackOutput, FindingSeverity, ReviewFinding, ReviewOutput, ReviewVerdict,
};
use crate::prompt::CommentEntry;
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::LazyLock;
use std::time::Duration;

mod dismissal;
pub use dismissal::{ReviewDismissalOutcome, ReviewDismissalRequest, ReviewDismissalState};
mod suggestions;
mod verification;
use suggestions::render_review_prose;
pub use suggestions::{
    GitHubSuggestionBlock, LineSuggestion, LineSuggestionError, ValidatedReviewSuggestion,
    apply_line_suggestions, extract_github_suggestion_blocks, format_github_suggestion_block,
    sanitize_review_prose,
};
pub use verification::{ReviewCommentSource, ReviewTarget, build_review_targets};

static DIFF_HUNK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").expect("valid diff hunk regex")
});

const INFRA_FLAKE_LOG_MARKERS: &[&str] = &[
    "lost communication with the server",
    "the hosted runner:",
    "runner has received a shutdown signal",
    "the self-hosted runner:",
    "failed to download action",
    "unable to download",
    "transient platform error",
    "502 bad gateway",
    "503 service unavailable",
    "504 gateway timeout",
    "error: connect etimedout",
];

// ---------- Stage 4 & Stage 5 Domain DTOs ----------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPullRequestDetail {
    pub pr: AgentPullRequest,
    #[serde(default)]
    pub base_sha: String,
    pub mergeable: Option<bool>,
    pub mergeable_state: Option<String>,
    pub review_decision: Option<String>,
    #[serde(default)]
    pub head_pusher: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrReview {
    pub id: u64,
    pub author: String,
    pub author_association: AuthorAssociation,
    pub state: String,
    pub commit_id: Option<String>,
    pub body: String,
    pub submitted_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrReviewThreadComment {
    pub id: String,
    pub database_id: Option<u64>,
    pub commit_id: Option<String>,
    pub author: String,
    pub author_association: AuthorAssociation,
    pub body: String,
    pub created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrReviewThread {
    pub id: String,
    pub is_resolved: bool,
    pub is_outdated: bool,
    pub path: Option<String>,
    pub line: Option<u32>,
    pub start_line: Option<u32>,
    pub diff_side: Option<DiffSide>,
    pub start_diff_side: Option<DiffSide>,
    pub comments: Vec<PrReviewThreadComment>,
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum CiCheckKind {
    #[default]
    CheckRun,
    CommitStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRunInfo {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub kind: CiCheckKind,
    pub workflow_name: Option<String>,
    pub status: String,
    pub conclusion: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub run_id: Option<u64>,
    pub run_attempt: u32,
    pub runner_label: Option<String>,
    #[serde(default)]
    pub details_url: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub app_slug: Option<String>,
}

impl CheckRunInfo {
    pub fn same_check_as(&self, other: &Self) -> bool {
        self.kind == other.kind && self.name.trim().eq_ignore_ascii_case(other.name.trim())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewSubmissionEvent {
    Approve,
    RequestChanges,
}

impl ReviewSubmissionEvent {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "APPROVE",
            Self::RequestChanges => "REQUEST_CHANGES",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewInlineComment {
    pub path: String,
    pub line: u32,
    pub side: DiffSide,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_side: Option<DiffSide>,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSubmissionRequest {
    pub commit_id: String,
    pub event: ReviewSubmissionEvent,
    pub body: String,
    pub comments: Vec<ReviewInlineComment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewSubmissionOutcome {
    Submitted { review_id: u64 },
    UnprocessableEntity { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrDiffSnapshot {
    pub unified_diff: String,
    pub diff_stat: String,
    pub changed_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOriginMainResult {
    AlreadyUpToDate,
    MergedCleanly { new_head_sha: String },
    Conflicts { conflict_files: Vec<String> },
    NonTextualConflicts,
}

// ---------- CI Check Summarization & Failure Attribution ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiReadMode {
    Poll,
    Uncached,
    /// Uncached, with no permission fallback for explicitly configured CI evidence.
    RequireComplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiCheckStatus {
    Passed,
    Pending,
    Failed,
    Missing,
    NotRequired,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiChecksSummary {
    pub status: CiCheckStatus,
    pub has_any_failure: bool,
    pub all_terminal: bool,
    pub total_checks: usize,
    pub failed_checks: Vec<CheckRunInfo>,
}

pub fn is_check_completed(check: &CheckRunInfo) -> bool {
    check.status.eq_ignore_ascii_case("completed")
}

pub fn is_check_passing_conclusion(conclusion: Option<&str>) -> bool {
    conclusion.is_some_and(|c| {
        matches!(
            c.trim().to_ascii_lowercase().as_str(),
            "success" | "neutral" | "skipped"
        )
    })
}

pub fn is_check_failing_conclusion(conclusion: Option<&str>) -> bool {
    conclusion.is_some_and(|c| !is_check_passing_conclusion(Some(c)))
}

pub fn is_fabrica_managed_check(check: &CheckRunInfo) -> bool {
    check.kind == CiCheckKind::CheckRun && is_fabrica_check_name(&check.name)
}

pub fn is_fabrica_check_name(name: &str) -> bool {
    name.trim().to_ascii_lowercase().starts_with("fabrica/")
}

pub fn filter_external_ci_checks(checks: &[CheckRunInfo]) -> Vec<&CheckRunInfo> {
    checks
        .iter()
        .filter(|check| !is_fabrica_managed_check(check))
        .collect()
}

/// Returns the latest external check per kind and normalized name (highest `run_attempt`, then latest
/// `completed_at`/`started_at`, then highest `id`).
pub fn latest_check_runs_by_name(checks: &[CheckRunInfo]) -> Vec<&CheckRunInfo> {
    let mut latest: BTreeMap<_, &CheckRunInfo> = BTreeMap::new();
    for check in filter_external_ci_checks(checks) {
        let key = (check.kind, check.name.trim().to_ascii_lowercase());
        latest
            .entry(key)
            .and_modify(|existing| {
                if is_newer_check_run(check, existing) {
                    *existing = check;
                }
            })
            .or_insert(check);
    }
    latest.into_values().collect()
}

fn is_newer_check_run(candidate: &CheckRunInfo, existing: &CheckRunInfo) -> bool {
    let cand_key = (
        candidate.run_attempt,
        candidate.completed_at.or(candidate.started_at),
        candidate.id,
    );
    let exist_key = (
        existing.run_attempt,
        existing.completed_at.or(existing.started_at),
        existing.id,
    );
    cand_key > exist_key
}

/// Evaluates observed checks without inferring repository policy from an empty result.
pub fn summarize_check_runs(checks: &[CheckRunInfo]) -> CiChecksSummary {
    summarize_latest(&latest_check_runs_by_name(checks))
}

fn summarize_latest(latest: &[&CheckRunInfo]) -> CiChecksSummary {
    let mut all_terminal = true;
    let mut failed_checks = Vec::new();
    for check in latest {
        if !is_check_completed(check) || check.conclusion.is_none() {
            all_terminal = false;
        } else if is_check_failing_conclusion(check.conclusion.as_deref()) {
            failed_checks.push((*check).clone());
        }
    }

    let has_any_failure = !failed_checks.is_empty();
    let status = if latest.is_empty() {
        CiCheckStatus::Missing
    } else if !all_terminal {
        CiCheckStatus::Pending
    } else if has_any_failure {
        CiCheckStatus::Failed
    } else {
        CiCheckStatus::Passed
    };

    CiChecksSummary {
        status,
        has_any_failure,
        all_terminal,
        total_checks: latest.len(),
        failed_checks,
    }
}

fn valid_ci_result(check: &CheckRunInfo) -> bool {
    if check.name.trim().is_empty() {
        return false;
    }
    if !is_check_completed(check) {
        return true;
    }
    let Some(conclusion) = check.conclusion.as_deref() else {
        return false;
    };
    let conclusion = conclusion.trim().to_ascii_lowercase();
    match check.kind {
        CiCheckKind::CheckRun => {
            is_check_passing_conclusion(Some(&conclusion))
                || matches!(
                    conclusion.as_str(),
                    "failure"
                        | "cancelled"
                        | "timed_out"
                        | "action_required"
                        | "stale"
                        | "startup_failure"
                )
        }
        CiCheckKind::CommitStatus => matches!(conclusion.as_str(), "success" | "failure" | "error"),
    }
}

/// Contexts can start late or vanish between discovery and submission. Only a new
/// head resets this lower bound; a previous result can never supply a missing pass.
pub fn summarize_head_ci(
    checks: &[CheckRunInfo],
    policy: &ReconciliationConfig,
    observed: &mut BTreeSet<CiContext>,
) -> CiChecksSummary {
    let latest = latest_check_runs_by_name(checks);
    let mut summary = summarize_latest(&latest);
    let current: BTreeSet<_> = latest
        .iter()
        .map(|check| CiContext {
            kind: check.kind,
            name: check.name.trim().to_ascii_lowercase(),
        })
        .collect();
    observed.extend(current.iter().cloned());
    let no_ci = policy.ci == Some(ReviewCiPolicy::None);
    if (no_ci && !observed.is_empty()) || latest.iter().any(|check| !valid_ci_result(check)) {
        summary.status = CiCheckStatus::Unavailable;
        summary.has_any_failure = false;
        summary.failed_checks.clear();
    } else if no_ci {
        summary.status = CiCheckStatus::NotRequired;
    } else if summary.status == CiCheckStatus::Passed
        && (!observed.is_subset(&current) || !policy.satisfied_by(&current))
    {
        summary.status = CiCheckStatus::Missing;
    }
    summary
}

/// Computes non-negative check run duration in milliseconds (`completed_at - started_at`),
/// discarding missing or negative intervals and synthetic Commit Status times.
pub fn check_run_duration_ms(check: &CheckRunInfo) -> Option<u64> {
    if check.kind == CiCheckKind::CommitStatus {
        return None;
    }
    let start = check.started_at?;
    let end = check.completed_at?;
    let ms = end.signed_duration_since(start).num_milliseconds();
    u64::try_from(ms).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiFailureClass {
    PrRegression,
    InheritedFromMain,
    InfraFlake,
    Unknown,
}

impl CiFailureClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PrRegression => "pr_regression",
            Self::InheritedFromMain => "inherited_from_main",
            Self::InfraFlake => "infra_flake",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiFailureAction {
    CiFix,
    Rerun,
    Wait,
    Escalate,
}

impl CiFailureAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CiFix => "ci_fix",
            Self::Rerun => "rerun",
            Self::Wait => "wait",
            Self::Escalate => "escalate",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiFailureClassification {
    pub check_name: String,
    pub classification: CiFailureClass,
    pub main_status: String,
    pub action: CiFailureAction,
}

/// Deterministically classifies a failing PR check run against `main`'s latest check runs
/// and optional failure log text per ADR 0002 & ADR 0003.
pub fn classify_ci_failure(
    pr_check: &CheckRunInfo,
    main_checks: &[CheckRunInfo],
    failed_log: Option<&str>,
) -> CiFailureClassification {
    let latest_main = latest_check_runs_by_name(main_checks);
    let main_match = latest_main
        .into_iter()
        .find(|mc| mc.same_check_as(pr_check));

    let main_status = match main_match {
        None => "missing",
        Some(mc) if !is_check_completed(mc) => "pending",
        Some(mc) if is_check_passing_conclusion(mc.conclusion.as_deref()) => "passed",
        Some(_) => "failed",
    };

    let is_infra_conclusion = pr_check.conclusion.as_deref().is_some_and(|c| {
        c.trim()
            .to_ascii_lowercase()
            .eq_ignore_ascii_case("startup_failure")
    });
    // Commit Statuses have no workflow logs; use only the provider's description,
    // not the context or target URL, as evidence of an infrastructure failure.
    let failure_text = match pr_check.kind {
        CiCheckKind::CommitStatus => pr_check.description.as_deref().or(failed_log),
        CiCheckKind::CheckRun => failed_log,
    };
    let is_infra_log = failure_text.is_some_and(|log| {
        let lower = log.to_ascii_lowercase();
        INFRA_FLAKE_LOG_MARKERS.iter().any(|m| lower.contains(m))
    });

    if is_infra_conclusion || is_infra_log {
        return CiFailureClassification {
            check_name: pr_check.name.clone(),
            classification: CiFailureClass::InfraFlake,
            main_status: main_status.to_string(),
            action: CiFailureAction::Rerun,
        };
    }

    let (classification, action) = match main_status {
        "failed" => (CiFailureClass::InheritedFromMain, CiFailureAction::Wait),
        "passed" => (CiFailureClass::PrRegression, CiFailureAction::CiFix),
        _ => (CiFailureClass::Unknown, CiFailureAction::Escalate),
    };

    CiFailureClassification {
        check_name: pr_check.name.clone(),
        classification,
        main_status: main_status.to_string(),
        action,
    }
}

/// Reduces per-check classifications on a failing PR head into a single deterministic Stage 5b action.
pub fn select_aggregate_ci_failure_class(
    classifications: &[CiFailureClassification],
) -> CiFailureClass {
    if classifications.is_empty() {
        return CiFailureClass::Unknown;
    }
    if classifications
        .iter()
        .all(|c| c.classification == CiFailureClass::InfraFlake)
    {
        return CiFailureClass::InfraFlake;
    }
    if classifications
        .iter()
        .any(|c| c.classification == CiFailureClass::PrRegression)
    {
        return CiFailureClass::PrRegression;
    }
    if classifications
        .iter()
        .any(|c| c.classification == CiFailureClass::InheritedFromMain)
    {
        return CiFailureClass::InheritedFromMain;
    }
    CiFailureClass::Unknown
}

/// Failed-step output for one CI snapshot, scoped to the workflow and job.
#[derive(Default)]
pub struct FailedJobLogs {
    by_job: BTreeMap<(u64, String), String>,
}

impl FailedJobLogs {
    pub fn insert_run(&mut self, run_id: u64, failed_checks: &[CheckRunInfo], log: String) {
        // `gh run view --log-failed` prefixes each line with job<TAB>step<TAB>.
        // Unlabelled output is usable only when there is one possible failed job.
        if !log.contains('\t') {
            let mut jobs = failed_checks.iter().filter(|check| {
                check.kind == CiCheckKind::CheckRun && check.run_id == Some(run_id)
            });
            if let Some(job) = jobs.next()
                && jobs.next().is_none()
                && !log.is_empty()
            {
                self.by_job
                    .insert((run_id, job.name.trim().to_ascii_lowercase()), log);
            }
            return;
        }
        for line in log.split_inclusive('\n') {
            if let Some((job, rest)) = line.split_once('\t')
                && rest.contains('\t')
            {
                self.by_job
                    .entry((run_id, job.trim().to_ascii_lowercase()))
                    .or_default()
                    .push_str(rest);
            }
        }
    }

    pub fn get(&self, check: &CheckRunInfo) -> Option<&str> {
        if check.kind != CiCheckKind::CheckRun {
            return None;
        }
        self.by_job
            .get(&(check.run_id?, check.name.trim().to_ascii_lowercase()))
            .map(String::as_str)
    }
}

/// Returns `true` if any of the latest external PR failures require default-branch
/// baseline attribution rather than being classified as infrastructure flakes.
pub fn has_non_infra_ci_failures(failed_pr_checks: &[CheckRunInfo], logs: &FailedJobLogs) -> bool {
    latest_check_runs_by_name(failed_pr_checks)
        .into_iter()
        .any(|check| {
            classify_ci_failure(check, &[], logs.get(check)).classification
                != CiFailureClass::InfraFlake
        })
}

/// Returns `true` when at least one non-infra failing PR check cannot yet be attributed
/// because the default branch's baseline CI run is still in flight (either the matching
/// check is `pending`, or it is `missing` while other checks on the default branch have
/// not reached a terminal state, such as downstream `needs:` jobs not yet scheduled).
pub fn has_pending_main_baseline_for_failures(
    failed_pr_checks: &[CheckRunInfo],
    main_checks: &[CheckRunInfo],
    logs: &FailedJobLogs,
) -> bool {
    let main_all_terminal = summarize_check_runs(main_checks).all_terminal;
    latest_check_runs_by_name(failed_pr_checks)
        .into_iter()
        .any(|check| {
            let cls = classify_ci_failure(check, main_checks, logs.get(check));
            cls.classification == CiFailureClass::Unknown
                && (cls.main_status == "pending"
                    || (cls.main_status == "missing" && !main_all_terminal))
        })
}

/// Recovery requires a terminal default branch and a passing latest result for
/// each previously failing check of the same kind and normalized name.
pub fn has_main_baseline_recovered_for_checks(
    failing_checks: &[&CheckRunInfo],
    main_checks: &[CheckRunInfo],
) -> bool {
    if failing_checks.is_empty() {
        return false;
    }
    let latest_main = latest_check_runs_by_name(main_checks);
    latest_main.iter().all(|mc| is_check_completed(mc))
        && failing_checks.iter().all(|failed| {
            latest_main.iter().any(|mc| {
                mc.same_check_as(failed) && is_check_passing_conclusion(mc.conclusion.as_deref())
            })
        })
}

/// Snapshot of a failing PR check run captured immediately before triggering
/// `rerun_failed_workflow`, used to ignore stale pre-rerun terminal check runs
/// while GitHub Actions asynchronously schedules the new attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RerunCheckBaseline {
    pub check_kind: CiCheckKind,
    pub check_name: String,
    pub check_run_id: u64,
    pub workflow_run_id: Option<u64>,
    pub run_attempt: u32,
}

impl RerunCheckBaseline {
    /// Builds deduplicated rerun baselines from the latest failed check runs per check name.
    pub fn from_check_runs(checks: &[CheckRunInfo]) -> Vec<Self> {
        latest_check_runs_by_name(checks)
            .into_iter()
            .map(|c| Self {
                check_kind: c.kind,
                check_name: c.name.clone(),
                check_run_id: c.id,
                workflow_run_id: c.run_id,
                run_attempt: c.run_attempt,
            })
            .collect()
    }
}

/// Returns `true` if any rerun target is missing or still shows its pre-rerun failure.
/// A prior non-terminal observation permits ID reuse only for a present Check Run.
pub fn is_post_rerun_snapshot_stale(
    baselines: &[RerunCheckBaseline],
    checks: &[CheckRunInfo],
    observed_non_terminal: &BTreeSet<String>,
) -> bool {
    if baselines.is_empty() {
        return false;
    }
    let latest = latest_check_runs_by_name(checks);
    baselines.iter().any(|baseline| {
        let target = baseline.check_name.trim().to_ascii_lowercase();
        let Some(mc) = latest.iter().copied().find(|c| {
            c.kind == CiCheckKind::CheckRun && c.name.trim().eq_ignore_ascii_case(&target)
        }) else {
            return true;
        };
        !observed_non_terminal.contains(&target)
            && is_check_completed(mc)
            && mc.id == baseline.check_run_id
            && mc.run_attempt <= baseline.run_attempt
            && is_check_failing_conclusion(mc.conclusion.as_deref())
    })
}

// ---------- Review Approval, Changes-Requested & Round Counting ----------

pub fn is_decisive_review_state(state: &str) -> bool {
    matches!(
        state.trim().to_ascii_uppercase().as_str(),
        "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
    )
}

fn latest_decisive_peer_reviews<'a>(
    pr_author: &str,
    reviews: &'a [PrReview],
) -> BTreeMap<String, &'a PrReview> {
    let pr_author_trimmed = pr_author.trim();
    let mut ordered: Vec<&PrReview> = reviews
        .iter()
        .filter(|r| !r.author.trim().eq_ignore_ascii_case(pr_author_trimmed))
        .filter(|r| is_decisive_review_state(&r.state))
        .collect();
    ordered.sort_by_key(|r| (r.submitted_at, r.id));

    let mut latest = BTreeMap::new();
    for review in ordered {
        latest.insert(review.author.trim().to_ascii_lowercase(), review);
    }
    latest
}

fn login_matches_opt(login: &str, candidate: Option<&str>) -> bool {
    candidate
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some_and(|value| login.trim().eq_ignore_ascii_case(value))
}

/// Counts peers whose latest decisive review is an approval of `head_sha`, excluding both
/// `pr_author` and `head_pusher` (who cannot satisfy `require_last_push_approval`).
pub fn count_distinct_peer_approvals(
    pr_author: &str,
    head_pusher: Option<&str>,
    head_sha: &str,
    reviews: &[PrReview],
) -> BTreeSet<String> {
    latest_decisive_peer_reviews(pr_author, reviews)
        .into_iter()
        .filter(|(login, r)| {
            !login.is_empty()
                && !login_matches_opt(login, head_pusher)
                && !head_sha.is_empty()
                && r.state.eq_ignore_ascii_case("APPROVED")
                && r.commit_id
                    .as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(head_sha))
        })
        .map(|(login, _)| login)
        .collect()
}

/// Returns `true` if `peer_login` already has an active `APPROVED` review on `head_sha`.
pub fn has_peer_active_approval(
    peer_login: &str,
    pr_author: &str,
    head_pusher: Option<&str>,
    head_sha: &str,
    reviews: &[PrReview],
) -> bool {
    count_distinct_peer_approvals(pr_author, head_pusher, head_sha, reviews)
        .contains(&peer_login.trim().to_ascii_lowercase())
}

/// Returns each non-author reviewer's latest decisive review when it is `CHANGES_REQUESTED`,
/// ordered deterministically by `(submitted_at, id)`.
///
/// Superseded historical `CHANGES_REQUESTED` reviews (including earlier `CHANGES_REQUESTED`
/// reviews by the same reviewer, or reviews later superseded by `APPROVED` or `DISMISSED`)
/// are excluded. Non-decisive `COMMENTED` reviews do not clear an active `CHANGES_REQUESTED`.
pub fn active_changes_requested_reviews<'a>(
    pr_author: &str,
    reviews: &'a [PrReview],
) -> Vec<&'a PrReview> {
    let mut active: Vec<&'a PrReview> = latest_decisive_peer_reviews(pr_author, reviews)
        .into_values()
        .filter(|r| r.state.eq_ignore_ascii_case("CHANGES_REQUESTED"))
        .collect();
    active.sort_by_key(|r| (r.submitted_at, r.id));
    active
}

/// Returns `true` if any non-author reviewer's latest decisive review is `CHANGES_REQUESTED`.
pub fn has_active_changes_requested(pr_author: &str, reviews: &[PrReview]) -> bool {
    !active_changes_requested_reviews(pr_author, reviews).is_empty()
}

/// Returns active `CHANGES_REQUESTED` reviews by `[bot]` accounts and trusted pool members
/// (including the current agent), ordered deterministically by `(submitted_at, id)`.
///
/// Write permission alone does not identify an agent. Human blockers escalate via Stage 5a
/// (`changes_requested_awaiting_reviewer`) rather than stalling in `needs-review`.
pub fn active_bot_changes_requested_reviews<'a>(
    pr_author: &str,
    reviews: &'a [PrReview],
    policy: &TrustedActorPolicy,
) -> Vec<&'a PrReview> {
    active_changes_requested_reviews(pr_author, reviews)
        .into_iter()
        .filter(|r| is_bot_login(&r.author) || policy.is_in_trusted_pool(&r.author))
        .collect()
}

/// Decision for Stage 1 Tier 1a / Tier 2 peer-review routing and stale `needs-review` cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerReviewRoutingDecision {
    /// Proceed with Stage 4 peer review (claim in Tier 2 or resume in Tier 1a).
    Proceed,
    /// Approval quorum is met and no automated reviewer holds an active
    /// `CHANGES_REQUESTED` review; skip Stage 4 and remove stale `needs-review`.
    SkipAndRemoveNeedsReview,
    /// `@me` already approved `head_sha` or approval quorum is already met while an automated
    /// reviewer holds an active `CHANGES_REQUESTED` review; skip Stage 4 and keep
    /// `needs-review`.
    SkipAlreadySatisfiedKeepNeedsReview,
    /// Other automated blockers cover the remaining required approval slots; defer to them
    /// and keep `needs-review`.
    DeferToBlockingBotReviewers,
}

/// Result of evaluating Stage 1 Tier 1a / Tier 2 peer-review routing on a PR head SHA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerReviewRouting {
    pub decision: PeerReviewRoutingDecision,
    pub approvals_count: usize,
    pub active_blocking_bot_reviewers: Vec<String>,
}

/// Evaluates Stage 1 Tier 1a / Tier 2 peer-review routing and stale `needs-review` reconciliation.
///
/// - An automated `CHANGES_REQUESTED` reviewer remains eligible (`Proceed`) even when other
///   peers already satisfied `required_approvals` on `head_sha`, so it can clear its own blocking
///   review.
/// - Explicit pool peers can take an open approval slot to verify earlier pool blockers.
///   Once a pool peer has approved, leave outstanding blockers to their original reviewers.
///   Neither an approval nor a bot suffix authorizes dismissal.
/// - When only human `CHANGES_REQUESTED` reviews remain and `required_approvals` is met,
///   returns `SkipAndRemoveNeedsReview` so Stage 5a escalates `changes_requested_awaiting_reviewer`.
pub fn evaluate_peer_review_routing(
    policy: &TrustedActorPolicy,
    pr_author: &str,
    head_pusher: Option<&str>,
    head_sha: &str,
    required_approvals: u8,
    reviews: &[PrReview],
) -> PeerReviewRouting {
    let approvers = count_distinct_peer_approvals(pr_author, head_pusher, head_sha, reviews);
    let approvals_count = approvers.len();
    let active_bot_cr = active_bot_changes_requested_reviews(pr_author, reviews, policy);
    let active_blocking_bot_reviewers: Vec<String> =
        active_bot_cr.iter().map(|r| r.author.clone()).collect();
    let self_is_active_bot_cr = active_bot_cr.iter().any(|r| policy.is_self(&r.author));
    if self_is_active_bot_cr {
        return PeerReviewRouting {
            decision: PeerReviewRoutingDecision::Proceed,
            approvals_count,
            active_blocking_bot_reviewers,
        };
    }

    let self_is_head_pusher = login_matches_opt(policy.self_login(), head_pusher);
    let required = usize::from(required_approvals);
    if required == 0 {
        let decision = if self_is_head_pusher {
            PeerReviewRoutingDecision::SkipAlreadySatisfiedKeepNeedsReview
        } else if active_bot_cr.is_empty() {
            PeerReviewRoutingDecision::Proceed
        } else {
            PeerReviewRoutingDecision::DeferToBlockingBotReviewers
        };
        return PeerReviewRouting {
            decision,
            approvals_count,
            active_blocking_bot_reviewers,
        };
    }

    if approvals_count >= required {
        let decision = if active_bot_cr.is_empty() {
            PeerReviewRoutingDecision::SkipAndRemoveNeedsReview
        } else {
            PeerReviewRoutingDecision::SkipAlreadySatisfiedKeepNeedsReview
        };
        return PeerReviewRouting {
            decision,
            approvals_count,
            active_blocking_bot_reviewers,
        };
    }

    if self_is_head_pusher || approvers.contains(policy.self_login()) {
        return PeerReviewRouting {
            decision: PeerReviewRoutingDecision::SkipAlreadySatisfiedKeepNeedsReview,
            approvals_count,
            active_blocking_bot_reviewers,
        };
    }

    if !active_bot_cr.is_empty() {
        let trusted: Vec<_> = active_bot_cr
            .iter()
            .filter(|r| policy.is_in_trusted_pool(&r.author))
            .collect();
        if !trusted.is_empty() {
            let can_verify = policy.trusted_logins().contains(policy.self_login())
                && !policy.is_self(pr_author)
                && !pr_author.trim().is_empty()
                && is_valid_sha40(head_sha)
                && trusted.iter().all(|r| {
                    r.id != 0
                        && r.submitted_at.is_some()
                        && r.commit_id.as_deref().is_some_and(|sha| {
                            is_valid_sha40(sha) && !sha.eq_ignore_ascii_case(head_sha)
                        })
                })
                && !approvers
                    .iter()
                    .any(|login| policy.is_in_trusted_pool(login));
            return PeerReviewRouting {
                decision: if can_verify {
                    PeerReviewRoutingDecision::Proceed
                } else {
                    PeerReviewRoutingDecision::DeferToBlockingBotReviewers
                },
                approvals_count,
                active_blocking_bot_reviewers,
            };
        }
        let additional_blocking_bots = active_bot_cr
            .iter()
            .filter(|r| {
                !approvers.contains(&r.author.trim().to_ascii_lowercase())
                    && !login_matches_opt(&r.author, head_pusher)
            })
            .count();
        if approvals_count.saturating_add(additional_blocking_bots) >= required {
            return PeerReviewRouting {
                decision: PeerReviewRoutingDecision::DeferToBlockingBotReviewers,
                approvals_count,
                active_blocking_bot_reviewers,
            };
        }
    }

    PeerReviewRouting {
        decision: PeerReviewRoutingDecision::Proceed,
        approvals_count,
        active_blocking_bot_reviewers,
    }
}

/// Evaluates Stage 4 Step 7 (`ReviewVerdict::Approve`) approval count and whether `needs-review`
/// should be removed.
///
/// Counts the current agent's just-submitted approval even under GitHub API read lag (unless the
/// current agent pushed `reviewed_head_sha`), treats its own prior `CHANGES_REQUESTED` review (if
/// any) as superseded, and preserves `needs-review` whenever any other automated reviewer still
/// holds an active `CHANGES_REQUESTED` review. Human `CHANGES_REQUESTED` reviews do not hold
/// `needs-review` once `required_approvals` is satisfied so Stage 5a can escalate cleanly.
pub fn evaluate_post_approval_needs_review(
    policy: &TrustedActorPolicy,
    pr_author: &str,
    head_pusher: Option<&str>,
    reviewed_head_sha: &str,
    required_approvals: u8,
    reviews: &[PrReview],
) -> (usize, bool) {
    let mut approvers =
        count_distinct_peer_approvals(pr_author, head_pusher, reviewed_head_sha, reviews);
    if !policy.self_login().is_empty()
        && !policy.is_self(pr_author)
        && !login_matches_opt(policy.self_login(), head_pusher)
    {
        approvers.insert(policy.self_login().to_string());
    }
    let count = approvers.len();
    let other_active_bot_cr = active_bot_changes_requested_reviews(pr_author, reviews, policy)
        .into_iter()
        .any(|r| !policy.is_self(&r.author));
    let remove_needs_review = count >= usize::from(required_approvals) && !other_active_bot_cr;
    (count, remove_needs_review)
}

/// Computes the reference start timestamp for bounded waiting on offline automated
/// `CHANGES_REQUESTED` reviewers while a PR carries `needs-review`.
///
/// The current uninterrupted queue interval bounds the wait, not the retry window. Only an
/// authorized PR reset changes which feedback markers count. Never date an undated blocker
/// from another review, a label or a comment.
pub fn offline_blocking_bot_review_wait_since(
    pr_author: &str,
    active_bot_changes_requested: &[&PrReview],
    comments: &[PrConversationComment],
    reset_at: Option<DateTime<Utc>>,
    ci_ready_at: Option<DateTime<Utc>>,
    eligible_since: DateTime<Utc>,
    policy: &TrustedActorPolicy,
) -> Option<DateTime<Utc>> {
    let (first, rest) = active_bot_changes_requested.split_first()?;
    let mut since = eligible_since.max(first.submitted_at?);
    for review in rest {
        since = since.max(review.submitted_at?);
    }
    Some(since)
        .max(latest_author_feedback_marker_at(
            pr_author, comments, reset_at, policy,
        ))
        .max(reset_at)
        .max(ci_ready_at)
}

/// Returns `true` when `active_changes_requested` is non-empty and every active
/// `CHANGES_REQUESTED` review has a `submitted_at` timestamp strictly earlier than an
/// ADR 0016 verified PR-author `type=feedback` `AttemptMarker` comment (`comment.created_at >
/// review.submitted_at`) within the active `needs-human` reset window.
///
/// Uses GitHub's server-authored comment `created_at` timestamp and does not restrict to
/// `marker.head == current_head_sha`, so subsequent Stage 5b `ci_fix` or Stage 5c `sync`
/// commits after addressing a review still classify that review as already addressed.
/// Returns `false` when `active_changes_requested` is empty or any active review lacks
/// `submitted_at`.
pub fn are_changes_requested_already_addressed(
    pr_author: &str,
    active_changes_requested: &[&PrReview],
    comments: &[PrConversationComment],
    reset_at: Option<DateTime<Utc>>,
    policy: &TrustedActorPolicy,
) -> bool {
    if active_changes_requested.is_empty() {
        return false;
    }
    let Some(latest_feedback_at) =
        latest_author_feedback_marker_at(pr_author, comments, reset_at, policy)
    else {
        return false;
    };
    active_changes_requested.iter().all(|review| {
        review
            .submitted_at
            .is_some_and(|submitted_at| latest_feedback_at > submitted_at)
    })
}

/// Counts `CHANGES_REQUESTED` reviews submitted by non-author reviewers after `reset_at`.
pub fn count_review_rounds(
    pr_author: &str,
    reviews: &[PrReview],
    reset_at: Option<DateTime<Utc>>,
) -> u32 {
    let count = reviews
        .iter()
        .filter(|r| !r.author.eq_ignore_ascii_case(pr_author))
        .filter(|r| r.state.eq_ignore_ascii_case("CHANGES_REQUESTED"))
        .filter(|r| match (reset_at, r.submitted_at) {
            (Some(reset), Some(ts)) => ts > reset,
            (Some(_), None) => false,
            (None, _) => true,
        })
        .count();
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Computes the effective 1-based Stage 5a review round for the upcoming feedback cycle by
/// combining `CHANGES_REQUESTED` reviews with completed `feedback` attempt cycles after `reset_at`.
///
/// This prevents repeated feedback cycles on `APPROVED` or `COMMENTED` PRs from bypassing
/// `limits.max_review_rounds`.
pub fn effective_feedback_review_round(
    pr_author: &str,
    reviews: &[PrReview],
    feedback_attempts: u32,
    reset_at: Option<DateTime<Utc>>,
) -> u32 {
    let changes_requested_rounds = count_review_rounds(pr_author, reviews, reset_at);
    changes_requested_rounds.max(feedback_attempts.saturating_add(1))
}

/// Determines whether required peer approvals are currently satisfied after a push or before merge.
pub fn are_required_approvals_met(
    pr_author: &str,
    head_pusher: Option<&str>,
    head_sha: &str,
    required_approvals: u8,
    review_decision: Option<&str>,
    reviews: &[PrReview],
) -> bool {
    !review_decision.is_some_and(|d| d.eq_ignore_ascii_case("CHANGES_REQUESTED"))
        && !has_active_changes_requested(pr_author, reviews)
        && count_distinct_peer_approvals(pr_author, head_pusher, head_sha, reviews).len()
            >= usize::from(required_approvals)
}

fn author_matches_pr_author(comment_author: &str, pr_author: &str) -> bool {
    let comment_trimmed = comment_author.trim();
    let pr_trimmed = pr_author.trim();
    !comment_trimmed.is_empty()
        && !pr_trimmed.is_empty()
        && comment_trimmed.eq_ignore_ascii_case(pr_trimmed)
}

/// Returns `true` when `thread` is unresolved and its latest comment is not already from `pr_author`.
///
/// Threads with no comments remain actionable as a fallback for minimal fixtures.
pub fn is_review_thread_actionable(pr_author: &str, thread: &PrReviewThread) -> bool {
    if thread.is_resolved {
        return false;
    }
    !thread
        .comments
        .last()
        .is_some_and(|c| author_matches_pr_author(&c.author, pr_author))
}

/// Filters `threads` to unresolved threads that still require a response from `pr_author`.
pub fn actionable_unresolved_review_threads(
    pr_author: &str,
    threads: &[PrReviewThread],
) -> Vec<PrReviewThread> {
    threads
        .iter()
        .filter(|t| is_review_thread_actionable(pr_author, t))
        .cloned()
        .collect()
}

/// Stage 5a feedback prompt entries combining actionable unresolved inline review threads
/// with synthetic `review:<id>` entries for active `CHANGES_REQUESTED` reviews.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedbackReviewEntries {
    pub thread_entries: Vec<CommentEntry>,
    pub expected_ids: Vec<String>,
    pub real_thread_ids: BTreeSet<String>,
}

/// Builds Stage 5a `review_threads` prompt entries, expected disposition IDs, and the set of real
/// inline review thread IDs.
///
/// Every actionable unresolved inline thread is included, and a synthetic `review:<id>` entry is
/// synthesized for every active `CHANGES_REQUESTED` review whose `body` is non-empty after
/// trimming (skipping only empty or whitespace-only bodies), even when unresolved inline threads
/// also exist. This ensures neither Stage 4 folded `## Findings` nor top-level human review
/// instructions are silently dropped.
pub fn build_stage5a_feedback_entries(
    unresolved_threads: &[PrReviewThread],
    active_changes_requested: &[&PrReview],
) -> FeedbackReviewEntries {
    let mut thread_entries = Vec::new();
    let mut expected_ids = Vec::new();
    let mut real_thread_ids = BTreeSet::new();

    for thread in unresolved_threads {
        real_thread_ids.insert(thread.id.clone());
        expected_ids.push(thread.id.clone());
        let mut body = String::new();
        let mut loc = match (&thread.path, thread.start_line, thread.line) {
            (Some(p), Some(start), Some(end)) => format!("{p}:{start}-{end}"),
            (Some(p), None, Some(l)) => format!("{p}:{l}"),
            (Some(p), _, None) => p.clone(),
            _ => "(general)".to_string(),
        };
        let side = |s| match s {
            DiffSide::Left => "LEFT",
            DiffSide::Right => "RIGHT",
        };
        if let Some(end) = thread.diff_side {
            let _ = write!(loc, ", side={}", side(end));
        }
        if let Some(start) = thread.start_diff_side
            && Some(start) != thread.diff_side
        {
            let _ = write!(loc, ", start_side={}", side(start));
        }
        let _ = writeln!(body, "Thread `{}` ({loc}):", thread.id);
        let mut inline_comment_starts = Vec::with_capacity(thread.comments.len());
        for c in &thread.comments {
            inline_comment_starts.push(body.len());
            let _ = writeln!(body, "- @{}:\n{}", c.author, c.body);
        }
        thread_entries.push(CommentEntry {
            id: thread.id.clone(),
            resolved: false,
            body,
            inline_comment_starts,
        });
    }

    for rev in active_changes_requested {
        if rev.body.trim().is_empty() {
            continue;
        }
        let syn_id = format!("review:{}", rev.id);
        expected_ids.push(syn_id.clone());
        thread_entries.push(CommentEntry::new(
            syn_id.clone(),
            false,
            format!(
                "Review `{syn_id}` by @{} (CHANGES_REQUESTED):\n{}",
                rev.author, rev.body
            ),
        ));
    }

    FeedbackReviewEntries {
        thread_entries,
        expected_ids,
        real_thread_ids,
    }
}

fn format_pr_review_thread_entry(thread: &PrReviewThread) -> CommentEntry {
    let loc = match (&thread.path, thread.line) {
        (Some(p), Some(l)) => format!("{p}:{l}"),
        (Some(p), None) => p.clone(),
        _ => "(general)".to_string(),
    };
    let mut body = String::new();
    let _ = writeln!(body, "Review thread `{}` ({loc}):", thread.id);
    for c in &thread.comments {
        let _ = writeln!(body, "- @{}: {}", c.author, c.body);
    }
    CommentEntry::new(thread.id.clone(), thread.is_resolved, body)
}

fn format_pr_review_body_entry(review: &PrReview, resolved: bool) -> Option<CommentEntry> {
    let trimmed_body = review.body.trim();
    if trimmed_body.is_empty() {
        return None;
    }
    let id = format!("review:{}", review.id);
    let state = review.state.trim().to_ascii_uppercase();
    let state_label = if state.is_empty() {
        "UNKNOWN"
    } else {
        state.as_str()
    };
    Some(CommentEntry::new(
        id.clone(),
        resolved,
        format!(
            "Review `{id}` by @{} ({state_label}):\n{trimmed_body}",
            review.author
        ),
    ))
}

fn is_stage5a_feedback_summary_comment(
    pr_author: &str,
    comment: &PrConversationComment,
    policy: &TrustedActorPolicy,
) -> bool {
    if comment.body.trim().is_empty() {
        return false;
    }
    if !parse_review_claim_markers(&comment.body).is_empty() {
        return false;
    }
    comment_has_verified_author_feedback_marker(pr_author, comment, None, policy)
}

fn format_feedback_summary_entry(comment: &PrConversationComment) -> CommentEntry {
    CommentEntry::new(
        format!("pr-comment:{}", comment.id),
        true,
        format!(
            "PR feedback summary by @{}:\n{}",
            comment.author_login,
            comment.body.trim()
        ),
    )
}

/// Read-only Stage 5a history, newest activity first, with undated items last.
/// Only the separate [`build_stage5a_feedback_entries`] supplies disposition IDs.
pub fn build_stage5a_prior_review_history(
    pr_author: &str,
    threads: &[PrReviewThread],
    reviews: &[PrReview],
    active_changes_requested: &[&PrReview],
    pr_comments: &[PrConversationComment],
    policy: &TrustedActorPolicy,
) -> Vec<CommentEntry> {
    let mut history = Vec::new();
    for thread in threads.iter().filter(|t| t.is_resolved) {
        let latest = thread.comments.iter().filter_map(|c| c.created_at).max();
        history.push((latest, format_pr_review_thread_entry(thread)));
    }
    let active_ids: BTreeSet<_> = active_changes_requested.iter().map(|r| r.id).collect();
    for review in reviews {
        if !active_ids.contains(&review.id)
            && let Some(entry) = format_pr_review_body_entry(review, true)
        {
            history.push((review.submitted_at, entry));
        }
    }
    for comment in pr_comments {
        if is_stage5a_feedback_summary_comment(pr_author, comment, policy) {
            history.push((
                Some(comment.created_at),
                format_feedback_summary_entry(comment),
            ));
        }
    }
    history.sort_by(|(a, left), (b, right)| b.cmp(a).then_with(|| left.id.cmp(&right.id)));
    history.into_iter().map(|(_, entry)| entry).collect()
}

/// Formats non-empty `PrReview` bodies (skipping empty or whitespace-only bodies) into
/// deterministic `(submitted_at, id)`-ordered `CommentEntry` records using synthetic
/// `review:<id>` IDs.
pub fn build_review_body_entries(reviews: &[PrReview], resolved: bool) -> Vec<CommentEntry> {
    let mut ordered: Vec<&PrReview> = reviews.iter().collect();
    ordered.sort_by_key(|r| (r.submitted_at, r.id));
    ordered
        .into_iter()
        .filter_map(|review| format_pr_review_body_entry(review, resolved))
        .collect()
}

/// Builds Stage 4 (`review`) `review_threads` prompt entries combining:
/// 1. Prior inline review threads (`PrReviewThread`),
/// 2. Prior non-empty `PrReview` bodies (marking active `CHANGES_REQUESTED` reviews unresolved),
/// 3. ADR 0016 verified PR-author Stage 5a `type=feedback` PR conversation summary comments
///    (carrying `review:<id>` dispositions) while excluding `fabrica:review-claim` chatter,
///    untrusted actors, and non-feedback comments.
pub fn build_stage4_review_context_entries(
    pr_author: &str,
    threads: &[PrReviewThread],
    reviews: &[PrReview],
    pr_comments: &[PrConversationComment],
    policy: &TrustedActorPolicy,
) -> Vec<CommentEntry> {
    let mut entries: Vec<CommentEntry> =
        threads.iter().map(format_pr_review_thread_entry).collect();

    let active_cr_ids: BTreeSet<u64> = active_changes_requested_reviews(pr_author, reviews)
        .into_iter()
        .map(|r| r.id)
        .collect();
    let mut ordered_reviews: Vec<&PrReview> = reviews.iter().collect();
    ordered_reviews.sort_by_key(|r| (r.submitted_at, r.id));
    for review in ordered_reviews {
        let resolved = !active_cr_ids.contains(&review.id);
        if let Some(entry) = format_pr_review_body_entry(review, resolved) {
            entries.push(entry);
        }
    }

    let mut feedback_comments: Vec<&PrConversationComment> = pr_comments
        .iter()
        .filter(|comment| is_stage5a_feedback_summary_comment(pr_author, comment, policy))
        .collect();
    feedback_comments.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    entries.extend(
        feedback_comments
            .into_iter()
            .map(format_feedback_summary_entry),
    );

    entries
}

/// Builds Stage 7 (`followup`) `review_threads` prompt entries combining inline review threads,
/// PR conversation comments, and all non-empty `PrReview` bodies (`APPROVED` `## Non-blocking
/// notes`, `CHANGES_REQUESTED` `## Findings`, and human `COMMENTED` summaries).
pub fn build_stage7_followup_review_entries(
    threads: &[PrReviewThread],
    reviews: &[PrReview],
    pr_comments: &[PrConversationComment],
) -> Vec<CommentEntry> {
    let mut entries: Vec<CommentEntry> =
        threads.iter().map(format_pr_review_thread_entry).collect();
    for c in pr_comments {
        entries.push(CommentEntry::new(
            format!("pr-comment:{}", c.id),
            true,
            format!("PR comment by @{}: {}", c.author_login, c.body),
        ));
    }
    entries.extend(build_review_body_entries(reviews, true));
    entries
}

// ---------- Stage 1 Tier 1 & Tier 2 Selection Helpers ----------

/// Discovery hints only. Re-evaluate on live state before promotion; foreground
/// work also requires the live issue and verified linkage. Not a merge gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthoredPrDecision {
    Hold(AuthoredPrHold),
    WaitForCi,
    WaitForPeer,
    EligibleForPromotion,
    Foreground(ForegroundReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthoredPrHold {
    NotAuthor,
    NotOpen,
    WrongBaseBranch,
    NeedsHuman,
    NeedsClarification,
    StaleHead,
    DraftLifecycleDisabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForegroundReason {
    OffReviewQueue,
    CiFailure,
    BaseSync,
}

fn pr_hold(pr: &AgentPullRequest) -> Option<AuthoredPrHold> {
    if !pr.state.eq_ignore_ascii_case("open") {
        Some(AuthoredPrHold::NotOpen)
    } else if has_any_label_ci(&pr.labels, &[LABEL_NEEDS_HUMAN]) {
        Some(AuthoredPrHold::NeedsHuman)
    } else {
        None
    }
}

pub fn authored_pr_hold(
    pr: &AgentPullRequest,
    agent_login: &str,
    default_branch: &str,
) -> Option<AuthoredPrHold> {
    if !pr.is_authored_by(agent_login) {
        return Some(AuthoredPrHold::NotAuthor);
    }
    if pr.base_ref != default_branch {
        return Some(AuthoredPrHold::WrongBaseBranch);
    }
    if has_any_label_ci(&pr.labels, &[LABEL_NEEDS_CLARIFICATION]) {
        return Some(AuthoredPrHold::NeedsClarification);
    }
    pr_hold(pr)
}

pub fn review_ci_ready(ci: &CiChecksSummary, wait_for_ci: bool) -> bool {
    !wait_for_ci
        || matches!(
            ci.status,
            CiCheckStatus::Passed | CiCheckStatus::NotRequired
        )
}

pub fn evaluate_authored_pr(
    pr: &AgentPullRequest,
    agent_login: &str,
    default_branch: &str,
    checked_head: &str,
    ci: &CiChecksSummary,
    draft_lifecycle_enabled: bool,
    wait_for_ci: bool,
) -> AuthoredPrDecision {
    if let Some(reason) = authored_pr_hold(pr, agent_login, default_branch) {
        return AuthoredPrDecision::Hold(reason);
    }
    if !pr.head_sha.eq_ignore_ascii_case(checked_head) {
        return AuthoredPrDecision::Hold(AuthoredPrHold::StaleHead);
    }
    if is_authored_pr_actionable(pr, ci) {
        return AuthoredPrDecision::Foreground(if ci.has_any_failure {
            ForegroundReason::CiFailure
        } else {
            ForegroundReason::OffReviewQueue
        });
    }
    if pr.is_draft && !draft_lifecycle_enabled {
        return AuthoredPrDecision::Hold(AuthoredPrHold::DraftLifecycleDisabled);
    }
    if should_promote_draft_pr_in_tier1c(
        pr,
        agent_login,
        default_branch,
        ci,
        draft_lifecycle_enabled,
    ) {
        AuthoredPrDecision::EligibleForPromotion
    } else if pr.is_draft || !review_ci_ready(ci, wait_for_ci) {
        AuthoredPrDecision::WaitForCi
    } else {
        AuthoredPrDecision::WaitForPeer
    }
}

/// Tier 1 priority 1: Resume only a still-eligible peer PR assigned to this agent.
pub fn is_interrupted_peer_review(pr: &AgentPullRequest, agent_login: &str) -> bool {
    is_peer_pr_candidate_for_tier2(pr, agent_login)
        && pr
            .assignees
            .iter()
            .any(|a| a.eq_ignore_ascii_case(agent_login))
}

/// Tier 1 priority 3: Authored PR is actionable when `needs-review` is absent OR CI has failed
/// on the current head SHA (skipping PRs waiting on CI or peer review so the author can service Tier 2).
pub fn is_authored_pr_actionable(pr: &AgentPullRequest, ci_summary: &CiChecksSummary) -> bool {
    pr_hold(pr).is_none()
        && (!has_any_label_ci(&pr.labels, &[LABEL_NEEDS_REVIEW]) || ci_summary.has_any_failure)
}

fn is_in_review_queue(pr: &AgentPullRequest) -> bool {
    pr_hold(pr).is_none() && has_any_label_ci(&pr.labels, &[LABEL_NEEDS_REVIEW])
}

/// Screen the PR before consulting Draft support or fetching CI.
pub fn is_draft_promotion_candidate(
    pr: &AgentPullRequest,
    agent_login: &str,
    default_branch: &str,
) -> bool {
    pr.is_draft
        && authored_pr_hold(pr, agent_login, default_branch).is_none()
        && has_any_label_ci(&pr.labels, &[LABEL_NEEDS_REVIEW])
}

/// Tier 1c: Only the author may promote a queued Draft after CI passes on `pr.head_sha`.
pub fn should_promote_draft_pr_in_tier1c(
    pr: &AgentPullRequest,
    agent_login: &str,
    default_branch: &str,
    ci_summary: &CiChecksSummary,
    draft_pr_lifecycle: bool,
) -> bool {
    draft_pr_lifecycle
        && is_draft_promotion_candidate(pr, agent_login, default_branch)
        && review_ci_ready(ci_summary, true)
}

/// Tier 2: Ready peer PR with `needs-review` and without `needs-human`.
pub fn is_peer_pr_candidate_for_tier2(pr: &AgentPullRequest, agent_login: &str) -> bool {
    !pr.is_draft
        && is_in_review_queue(pr)
        && pr
            .author
            .as_deref()
            .is_some_and(|a| !a.eq_ignore_ascii_case(agent_login))
}

/// A claim or review for a particular head cannot follow the PR across a push.
pub fn is_current_peer_pr_candidate(
    pr: &AgentPullRequest,
    agent_login: &str,
    expected_head: &str,
) -> bool {
    is_peer_pr_candidate_for_tier2(pr, agent_login)
        && pr.head_sha.eq_ignore_ascii_case(expected_head)
}

// ---------- Bot-safe PR review claim markers (ADR 0006) ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewClaimState {
    Claimed,
    Released,
}

impl ReviewClaimState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claimed => "claimed",
            Self::Released => "released",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewClaimMarker {
    pub agent: String,
    pub sha: String,
    pub state: ReviewClaimState,
}

impl ReviewClaimMarker {
    pub fn format_comment_line(&self) -> Result<String, MarkerError> {
        if !is_valid_marker_value(&self.agent) {
            return Err(MarkerError::InvalidFieldValue {
                field: "agent",
                value: self.agent.clone(),
            });
        }
        if !is_valid_sha40(&self.sha) {
            return Err(MarkerError::InvalidSha(self.sha.clone()));
        }
        format_kv_marker(
            "review-claim",
            1,
            &[
                ("agent", &self.agent),
                ("sha", &self.sha),
                ("state", self.state.as_str()),
            ],
        )
        .map_err(|err| match err {
            MarkerFormatError::LineTooLong { len, max } => MarkerError::LineTooLong { len, max },
            MarkerFormatError::InvalidVersion(v) => MarkerError::InvalidVersion(v),
            MarkerFormatError::InvalidValue { value, .. } => MarkerError::InvalidFieldValue {
                field: "agent",
                value,
            },
            other => MarkerError::InvalidFieldValue {
                field: "review-claim",
                value: other.to_string(),
            },
        })
    }
}

/// Active (unreleased and non-expired) review claim for a PR head SHA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveReviewClaim {
    pub agent: String,
    pub sha: String,
    pub claimed_at: DateTime<Utc>,
    pub comment_id: String,
    pub renewed_at: DateTime<Utc>,
}

/// Result of evaluating active bot review claims alongside ADR 0016 fail-closed marker rejections.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveReviewClaimsEvaluation {
    pub active_claims: Vec<ActiveReviewClaim>,
    pub rejections: Vec<CommentMarkerRejection>,
}

fn make_review_claim_rejection(
    parsed: &ParsedMarker,
    reason_code: MarkerRejectionReason,
    details: impl Into<String>,
) -> MarkerRejection {
    MarkerRejection {
        marker_kind: parsed.kind.clone(),
        trust_tier: parsed.trust_tier,
        surface: parsed.surface,
        reason_code,
        details: details.into(),
        span: parsed.span,
    }
}

fn review_claim_from_parsed(parsed: &ParsedMarker) -> Result<ReviewClaimMarker, MarkerRejection> {
    let agent = parsed.field("agent").ok_or_else(|| {
        make_review_claim_rejection(
            parsed,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:review-claim missing required 'agent' field",
        )
    })?;
    let sha = parsed.field("sha").ok_or_else(|| {
        make_review_claim_rejection(
            parsed,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:review-claim missing required 'sha' field",
        )
    })?;
    if !is_valid_sha40(sha) {
        return Err(make_review_claim_rejection(
            parsed,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:review-claim 'sha' must be 40 lowercase hex characters",
        ));
    }
    let raw_state = parsed.field("state").ok_or_else(|| {
        make_review_claim_rejection(
            parsed,
            MarkerRejectionReason::MissingRequiredField,
            "fabrica:review-claim missing required 'state' field",
        )
    })?;
    let state = match raw_state {
        "claimed" => ReviewClaimState::Claimed,
        "released" => ReviewClaimState::Released,
        _ => {
            return Err(make_review_claim_rejection(
                parsed,
                MarkerRejectionReason::MissingRequiredField,
                "fabrica:review-claim 'state' must be 'claimed' or 'released'",
            ));
        }
    };
    Ok(ReviewClaimMarker {
        agent: agent.to_string(),
        sha: sha.to_ascii_lowercase(),
        state,
    })
}

/// Parses canonical standalone `<!-- fabrica:review-claim v=1 ... -->` markers from a PR comment
/// body via the shared ADR 0016 `fabrica-core::marker` pipeline.
pub fn parse_review_claim_markers(body: &str) -> Vec<ReviewClaimMarker> {
    let extracted = extract_markers(body, MarkerSurface::PrComment);
    let mut out = Vec::new();
    for parsed in &extracted.markers {
        if parsed.known_kind != KnownMarkerKind::ReviewClaim {
            continue;
        }
        if let Ok(marker) = review_claim_from_parsed(parsed) {
            out.push(marker);
        }
    }
    out
}

/// Evaluates currently active (unreleased, non-expired) bot review claims for `head_sha` under
/// ADR 0016 trust verification (`is_trusted_runner`, `comment.author == marker.agent`, and
/// `comment.author != pr_author`), returning both active claims ordered by earliest
/// `(claimed_at, comment_id)` and all fail-closed marker rejections.
pub fn evaluate_active_review_claims(
    pr_author: &str,
    comments: &[PrConversationComment],
    head_sha: &str,
    now: DateTime<Utc>,
    timeout: Duration,
    policy: &TrustedActorPolicy,
) -> ActiveReviewClaimsEvaluation {
    let target_sha = head_sha.trim();
    let pr_author_trimmed = pr_author.trim();
    let timeout_secs = timeout.as_secs();

    let mut ordered: Vec<&PrConversationComment> = comments.iter().collect();
    ordered.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut by_agent: BTreeMap<String, ActiveReviewClaim> = BTreeMap::new();
    let mut rejections = Vec::new();

    for comment in ordered {
        let actor = comment.to_marker_actor();
        let extracted = extract_markers(&comment.body, MarkerSurface::PrComment);

        for rejection in extracted.rejections {
            rejections.push(CommentMarkerRejection {
                comment_id: comment.id.clone(),
                actor_login: comment.author_login.clone(),
                rejection,
            });
        }

        let claim_ctx =
            MarkerVerificationContext::for_pr_comment(&actor, pr_author_trimmed, target_sha)
                .with_review_claim_window(comment.created_at, now, timeout_secs);

        for parsed in &extracted.markers {
            if parsed.known_kind != KnownMarkerKind::ReviewClaim {
                continue;
            }

            if let Err(rejection) = verify_review_claim_scope(parsed, &claim_ctx, policy) {
                rejections.push(CommentMarkerRejection {
                    comment_id: comment.id.clone(),
                    actor_login: comment.author_login.clone(),
                    rejection,
                });
                continue;
            }

            let Ok(marker) = review_claim_from_parsed(parsed) else {
                continue;
            };

            let key = marker.agent.to_ascii_lowercase();
            match marker.state {
                ReviewClaimState::Claimed => {
                    // An old marker can establish priority only through an unbroken
                    // chain of renewals. Only the latest marker must still be fresh.
                    if let Err(rejection) = verify_review_claim_freshness(parsed, &claim_ctx) {
                        rejections.push(CommentMarkerRejection {
                            comment_id: comment.id.clone(),
                            actor_login: comment.author_login.clone(),
                            rejection,
                        });
                    }
                    if let Some(claim) = by_agent.get_mut(&key)
                        && !review_claim_expired(claim.renewed_at, comment.created_at, timeout_secs)
                    {
                        claim.renewed_at = comment.created_at;
                        continue;
                    }
                    by_agent.insert(
                        key,
                        ActiveReviewClaim {
                            agent: marker.agent,
                            sha: marker.sha,
                            claimed_at: comment.created_at,
                            comment_id: comment.id.clone(),
                            renewed_at: comment.created_at,
                        },
                    );
                }
                ReviewClaimState::Released => {
                    by_agent.remove(&key);
                }
            }
        }
    }

    let mut active: Vec<_> = by_agent
        .into_values()
        .filter(|claim| !review_claim_expired(claim.renewed_at, now, timeout_secs))
        .collect();
    active.sort_by(|a, b| {
        a.claimed_at
            .cmp(&b.claimed_at)
            .then_with(|| a.comment_id.cmp(&b.comment_id))
    });
    ActiveReviewClaimsEvaluation {
        active_claims: active,
        rejections,
    }
}

/// Computes currently active (unreleased, non-expired) bot review claims for `head_sha`,
/// ordered deterministically by earliest `claimed_at` (tie-broken by lowest `comment_id`).
///
/// Only markers authored by trusted pool runners (`policy.is_trusted_runner`), where
/// `comment.author == marker.agent` and `comment.author != pr_author`, are honored.
pub fn active_review_claims(
    pr_author: &str,
    comments: &[PrConversationComment],
    head_sha: &str,
    now: DateTime<Utc>,
    timeout: Duration,
    policy: &TrustedActorPolicy,
) -> Vec<ActiveReviewClaim> {
    evaluate_active_review_claims(pr_author, comments, head_sha, now, timeout, policy).active_claims
}

/// Returns `true` if `agent_login` holds the earliest active trusted bot review claim for `head_sha`.
pub fn verify_bot_review_claim_winner(
    agent_login: &str,
    pr_author: &str,
    comments: &[PrConversationComment],
    head_sha: &str,
    now: DateTime<Utc>,
    timeout: Duration,
    policy: &TrustedActorPolicy,
) -> bool {
    active_review_claims(pr_author, comments, head_sha, now, timeout, policy)
        .first()
        .is_some_and(|winner| winner.agent.eq_ignore_ascii_case(agent_login))
}

/// Returns the current assignment timestamp, if the timeline has caught up.
pub fn active_pr_assignment_since(
    assignee: &str,
    timeline: &[IssueAssignmentEvent],
) -> Option<DateTime<Utc>> {
    let assignee = assignee.trim();
    if assignee.is_empty() {
        return None;
    }
    timeline
        .iter()
        .rfind(|event| event.assignee.trim().eq_ignore_ascii_case(assignee))
        .filter(|event| event.event_type == AssignmentEventType::Assigned)
        .and_then(|event| event.created_at)
}

/// Evaluates whether a Tier 2 candidate PR is unassigned or all existing assignees have
/// timed out beyond `timeout`.
///
/// Returns:
/// - `Some(vec![])` when the PR is unassigned and ready to claim.
/// - `Some(stale_assignees)` when every existing assignee timed out and should be removed first.
/// - `None` when at least one active reviewer claim is still within `timeout`.
pub fn find_timed_out_pr_assignees(
    current_assignees: &[String],
    timeline: &[IssueAssignmentEvent],
    now: DateTime<Utc>,
    timeout: Duration,
) -> Option<Vec<String>> {
    if current_assignees.is_empty() {
        return Some(Vec::new());
    }

    let timeout_ms = i64::try_from(timeout.as_millis()).unwrap_or(i64::MAX);
    for assignee in current_assignees {
        let assigned_at = active_pr_assignment_since(assignee, timeline)?;
        let elapsed_ms = now.signed_duration_since(assigned_at).num_milliseconds();
        if elapsed_ms < timeout_ms {
            return None;
        }
    }

    Some(current_assignees.to_vec())
}

/// Returns `true` when GitHub itself reports the PR as conflicted or behind its base branch
/// (`mergeable == Some(false)` or `mergeable_state` in `dirty | behind | conflicting`).
pub fn is_pr_github_behind_or_conflicted(detail: &AgentPullRequestDetail) -> bool {
    if detail.mergeable == Some(false) {
        return true;
    }
    detail.mergeable_state.as_deref().is_some_and(|s| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "dirty" | "behind" | "conflicting"
        )
    })
}

/// Returns whether the PR is behind by ancestry or GitHub reports it behind or conflicted.
pub fn is_pr_behind_or_conflicted(
    detail: &AgentPullRequestDetail,
    origin_main_is_ancestor: bool,
) -> bool {
    !origin_main_is_ancestor || is_pr_github_behind_or_conflicted(detail)
}

/// GitHub may still be computing either field. An explicit sync requirement takes precedence.
pub fn is_pr_mergeability_unknown(detail: &AgentPullRequestDetail) -> bool {
    !is_pr_github_behind_or_conflicted(detail)
        && (detail.mergeable.is_none()
            || !detail.mergeable_state.as_deref().is_some_and(|state| {
                matches!(
                    state.trim().to_ascii_lowercase().as_str(),
                    "clean" | "unstable" | "blocked" | "draft" | "has_hooks"
                )
            }))
}

/// Returns whether the branch is behind by ancestry alone and Stage 5c can skip the sync.
pub fn is_ancestry_only_stage5c_sync(
    detail: &AgentPullRequestDetail,
    origin_main_is_ancestor: bool,
    stage6_base_sync_required: bool,
) -> bool {
    !origin_main_is_ancestor
        && !needs_stage5c_sync(detail, origin_main_is_ancestor, stage6_base_sync_required)
}

/// Trust GitHub's mergeability when clean, short-circuiting if `origin/<default>` is already an
/// ancestor so transient Stage 6b merge races retry Stage 6b without consuming `sync_attempts`.
/// Sync whenever GitHub reports behind/conflicted, or when `!origin_main_is_ancestor` and either
/// Stage 6b rejected this head for a base conflict/out-of-date branch or mergeability polling
/// remained inconclusive.
pub fn needs_stage5c_sync(
    detail: &AgentPullRequestDetail,
    origin_main_is_ancestor: bool,
    stage6_base_sync_required: bool,
) -> bool {
    if is_pr_github_behind_or_conflicted(detail) {
        return true;
    }
    if origin_main_is_ancestor {
        return false;
    }
    stage6_base_sync_required || is_pr_mergeability_unknown(detail)
}

/// Default-branch tip and its ancestry relative to the exact PR head, not a checkout's HEAD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage5cTarget {
    pub sha: String,
    pub is_ancestor: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage5cRequirement {
    Normal,
    DirectBaseRejected,
    BeforeQueueAdmission,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage5cSync {
    Skip,
    Local,
    ServerFirst,
    Exhausted,
}

fn confirmed_behind(detail: &AgentPullRequestDetail) -> bool {
    detail.mergeable == Some(true)
        && detail
            .mergeable_state
            .as_deref()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("behind"))
}

fn queue_can_combine(detail: &AgentPullRequestDetail, mode: MergeMode) -> bool {
    mode == MergeMode::MergeQueue && confirmed_behind(detail)
}

/// Only an explicit update requirement blocks review. A merge queue can combine
/// a clean behind head; ancestry and inconclusive results alone are not conflicts.
pub fn needs_pre_review_sync(detail: &AgentPullRequestDetail, mode: MergeMode) -> bool {
    is_pr_github_behind_or_conflicted(detail) && !queue_can_combine(detail, mode)
}

/// Plan a repair on the pinned head. A skipped repair is never permission to merge.
pub fn plan_stage5c_sync(
    detail: &AgentPullRequestDetail,
    target: &Stage5cTarget,
    requirement: Stage5cRequirement,
    config: &FabricaConfig,
    sync_attempts: u32,
) -> Stage5cSync {
    if (requirement == Stage5cRequirement::Normal && queue_can_combine(detail, config.merge.mode))
        || !needs_stage5c_sync(
            detail,
            target.is_ancestor,
            requirement != Stage5cRequirement::Normal,
        )
    {
        return Stage5cSync::Skip;
    }
    if sync_attempts >= config.limits.max_sync_attempts {
        return Stage5cSync::Exhausted;
    }
    let clean = detail.mergeable == Some(true)
        && !is_pr_github_behind_or_conflicted(detail)
        && !is_pr_mergeability_unknown(detail);
    if config.merge.update_branch == BranchUpdatePolicy::ServerFirst
        && (confirmed_behind(detail) || clean)
        && !target.is_ancestor
        && is_valid_sha40(&target.sha)
        && is_valid_sha40(&detail.pr.head_sha)
        && !detail.pr.is_fork
        && config.checks.local_command.is_none()
        && config.checks.github_check_runs.mode != GitHubCheckRunsMode::Enforce
        && config.checks.test_validity.mode == TestValidityMode::Off
    {
        Stage5cSync::ServerFirst
    } else {
        Stage5cSync::Local
    }
}

// ---------- Stage 4 Unified Diff Line Map & Inline/Folded Review Builder ----------

/// Valid commentable lines per repository-relative path in a PR diff.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffLineMap {
    files: BTreeMap<String, DiffFileLines>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DiffFileLines {
    left: BTreeSet<u32>,
    right: BTreeSet<u32>,
    right_hunks: Vec<std::ops::RangeInclusive<u32>>,
}

impl DiffLineMap {
    /// Return the same repository-relative path used for the inline comment.
    pub fn suggestion_path(&self, finding: &ReviewFinding) -> Result<String, &'static str> {
        let start = finding.line;
        let end = finding.end_line.unwrap_or(start);
        if finding.side != DiffSide::Right {
            return Err("side_not_right");
        }
        if start == 0 || end < start {
            return Err("file_line_out_of_bounds");
        }
        if end - start >= 25 {
            return Err("span_too_large");
        }
        if self.contains_right_range(&finding.path, start, end) {
            return Ok(normalize_diff_path(&finding.path));
        }
        if self.contains_line(&finding.path, finding.side, start)
            && self.contains_line(&finding.path, finding.side, end)
        {
            return Err("multi_hunk_span");
        }
        Err("out_of_diff_hunk")
    }

    pub fn contains_line(&self, path: &str, side: DiffSide, line: u32) -> bool {
        let normalized = normalize_diff_path(path);
        let Some(file) = self.files.get(&normalized) else {
            return false;
        };
        match side {
            DiffSide::Left => file.left.contains(&line),
            DiffSide::Right => file.right.contains(&line),
        }
    }

    /// Both endpoints must belong to the same hunk, even if two hunks are adjacent.
    pub fn contains_right_range(&self, path: &str, start: u32, end: u32) -> bool {
        start > 0
            && start <= end
            && self
                .files
                .get(&normalize_diff_path(path))
                .is_some_and(|file| {
                    file.right_hunks
                        .iter()
                        .any(|hunk| hunk.contains(&start) && hunk.contains(&end))
                })
    }

    pub fn supports_finding(&self, finding: &ReviewFinding) -> bool {
        if finding.side == DiffSide::Right {
            return self.contains_right_range(
                &finding.path,
                finding.line,
                finding.end_line.unwrap_or(finding.line),
            );
        }
        if !self.contains_line(&finding.path, finding.side, finding.line) {
            return false;
        }
        if let Some(end_line) = finding.end_line {
            if end_line < finding.line {
                return false;
            }
            if !self.contains_line(&finding.path, finding.side, end_line) {
                return false;
            }
        }
        true
    }
}

fn normalize_diff_path(path: &str) -> String {
    let trimmed = path.trim();
    let stripped = trimmed
        .strip_prefix("a/")
        .or_else(|| trimmed.strip_prefix("b/"))
        .or_else(|| trimmed.strip_prefix("./"))
        .unwrap_or(trimmed);
    stripped.to_string()
}

/// Parses a unified Git diff to record every valid commentable line number on both `LEFT` and `RIGHT`.
pub fn parse_diff_commentable_lines(unified_diff: &str) -> DiffLineMap {
    let mut map = DiffLineMap::default();
    let mut current_path: Option<String> = None;
    let mut hunk = None;
    let mut old_line: u32 = 0;
    let mut new_line: u32 = 0;

    for raw_line in unified_diff.lines() {
        if let Some(rest) = raw_line.strip_prefix("diff --git ") {
            hunk = None;
            current_path = parse_diff_git_header_path(rest);
            continue;
        }
        if hunk.is_none()
            && let Some(path) = raw_line.strip_prefix("+++ ")
        {
            let trimmed = path.trim();
            if trimmed != "/dev/null" {
                current_path = Some(normalize_diff_path(trimmed));
            }
            continue;
        }
        if hunk.is_none()
            && let Some(path) = raw_line.strip_prefix("--- ")
        {
            let trimmed = path.trim();
            if current_path.is_none() && trimmed != "/dev/null" {
                current_path = Some(normalize_diff_path(trimmed));
            }
            continue;
        }
        if let Some(caps) = DIFF_HUNK_RE.captures(raw_line) {
            old_line = caps[1].parse::<u32>().unwrap_or(0);
            new_line = caps[3].parse::<u32>().unwrap_or(0);
            let count = |index| {
                caps.get(index)
                    .map_or(1, |n| n.as_str().parse::<u32>().unwrap_or(0))
            };
            hunk = Some((
                new_line,
                old_line.saturating_add(count(2)),
                new_line.saturating_add(count(4)),
            ));
            continue;
        }
        let Some((start, old_end, new_end)) = hunk else {
            continue;
        };
        let Some(ref path) = current_path else {
            continue;
        };

        if raw_line.starts_with('\\') {
            continue; // `\ No newline at end of file`
        }
        if !raw_line.starts_with(['+', '-', ' ']) {
            hunk = None;
            continue;
        }
        let file = map.files.entry(path.clone()).or_default();
        if !raw_line.starts_with('+') && old_line < old_end {
            file.left.insert(old_line);
            old_line = old_line.saturating_add(1);
        }
        if !raw_line.starts_with('-') && new_line < new_end {
            file.right.insert(new_line);
            if new_line == start {
                file.right_hunks.push(start..=start);
            } else if let Some(interval) = file.right_hunks.last_mut() {
                *interval = start..=new_line;
            }
            new_line = new_line.saturating_add(1);
        }
        if old_line == old_end && new_line == new_end {
            hunk = None;
        }
    }

    map
}

fn parse_diff_git_header_path(rest: &str) -> Option<String> {
    // Typical form: `a/path/to/file b/path/to/file`
    let b_pos = rest.rfind(" b/")?;
    let b_path = &rest[b_pos + 3..];
    if b_path.is_empty() {
        None
    } else {
        Some(b_path.trim().trim_matches('"').to_string())
    }
}

fn format_finding_inline_body(finding: &ReviewFinding) -> String {
    let badge = match finding.severity {
        FindingSeverity::Blocking => "**[blocking]**",
        FindingSeverity::NonBlocking => "**[non-blocking]**",
    };
    let mut body = format!("{badge}{}", render_review_prose(&finding.comment));
    if let Some(suggestion) = &finding.suggestion
        && !suggestion.trim().is_empty()
    {
        let _ = write!(
            body,
            "\n\n**Suggestion:**{}",
            render_review_prose(suggestion)
        );
    }
    body
}

/// Builds a `commit_id`-pinned GitHub Reviews API submission payload from `ReviewOutput`.
///
/// When `output.verdict == ReviewVerdict::Approve`, all findings are folded into an informational
/// `## Non-blocking notes` section in `body` (leaving `comments` empty) so approvals never create
/// unresolved inline review threads that force another Stage 5a cycle.
///
/// For `ReviewVerdict::RequestChanges`, any finding outside the PR diff hunk (or all findings when
/// `fold_all == true` after HTTP 422) is deterministically folded into a structured `## Findings`
/// section in `body`.
pub fn build_review_submission(
    output: &ReviewOutput,
    head_sha: &str,
    diff_map: Option<&DiffLineMap>,
    fold_all: bool,
) -> ReviewSubmissionRequest {
    build_review_submission_with_suggestions(output, head_sha, diff_map, fold_all, &BTreeMap::new())
}

/// Only render replacements verified against the detached worktree, keyed by finding index.
pub fn build_review_submission_with_suggestions(
    output: &ReviewOutput,
    head_sha: &str,
    diff_map: Option<&DiffLineMap>,
    fold_all: bool,
    suggestions: &BTreeMap<usize, ValidatedReviewSuggestion>,
) -> ReviewSubmissionRequest {
    let mut inline_comments = Vec::new();
    let mut folded_findings = Vec::new();
    let fold_for_approve = output.verdict == ReviewVerdict::Approve;

    for (index, finding) in output.findings.iter().enumerate() {
        let replacement = suggestions.get(&index);
        let can_inline = !fold_all
            && !fold_for_approve
            && diff_map.is_some_and(|dm| dm.supports_finding(finding));
        if can_inline {
            let normalized_path = normalize_diff_path(&finding.path);
            let (line, start_line, start_side) = match finding.end_line {
                Some(end) if end > finding.line => (end, Some(finding.line), Some(finding.side)),
                _ => (finding.line, None, None),
            };
            let mut body = format_finding_inline_body(finding);
            if let Some(code) = replacement {
                let _ = write!(body, "\n\n{}\n{}", code.marker, code.block);
            }
            inline_comments.push(ReviewInlineComment {
                path: normalized_path,
                line,
                side: finding.side,
                start_line,
                start_side,
                body,
            });
        } else {
            folded_findings.push((finding, replacement));
        }
    }

    let mut body = sanitize_review_prose(if output.review_body.trim().is_empty() {
        output.summary.trim()
    } else {
        output.review_body.trim()
    });

    if let Some(verification) = &output.verification {
        let _ = write!(
            body,
            "\n\n## Prior finding verification\n\nPR #{} at `{}`",
            verification.pr_number, verification.head_sha
        );
        for item in &verification.items {
            let _ = write!(
                body,
                "\n\n* Review `{}`, `{}` ({}),{}:{}: {} Regression check: {}",
                item.review_id,
                item.finding_id,
                if item.blocking_finding_index.is_some() {
                    "unresolved"
                } else {
                    "addressed"
                },
                render_review_prose(&item.path),
                item.line,
                sanitize_review_prose(&item.explanation),
                sanitize_review_prose(&item.regression_check)
            );
        }
    }

    if !folded_findings.is_empty() {
        let heading = if fold_for_approve {
            "## Non-blocking notes"
        } else {
            "## Findings"
        };
        let _ = writeln!(body, "\n\n{heading}\n");
        for (finding, replacement) in folded_findings {
            let severity = match finding.severity {
                FindingSeverity::Blocking => "blocking",
                FindingSeverity::NonBlocking => "non-blocking",
            };
            let loc = match finding.end_line {
                Some(end) if end > finding.line => {
                    format!("`{}:{}-{}`", finding.path, finding.line, end)
                }
                _ => format!("`{}:{}`", finding.path, finding.line),
            };
            let _ = writeln!(
                body,
                "- **[{severity}]** {loc}:{}",
                render_review_prose(&finding.comment)
            );
            if let Some(suggestion) = &finding.suggestion
                && !suggestion.trim().is_empty()
            {
                let _ = writeln!(
                    body,
                    "  - **Suggestion:**{}",
                    render_review_prose(suggestion)
                );
            }
            if let Some(code) = replacement {
                let _ = writeln!(body, "  - **Suggested code:**");
                for line in code.block.replacen("suggestion", "", 1).lines() {
                    let _ = writeln!(body, "    {line}");
                }
            }
        }
    }

    let event = match output.verdict {
        ReviewVerdict::Approve => ReviewSubmissionEvent::Approve,
        ReviewVerdict::RequestChanges => ReviewSubmissionEvent::RequestChanges,
    };

    ReviewSubmissionRequest {
        commit_id: head_sha.to_string(),
        event,
        body,
        comments: inline_comments,
    }
}

// ---------- Stage 4 & Stage 5 Deterministic Comment Formatters ----------

pub fn format_review_failure_comment(reason_code: &str, detail: &str, marker_line: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "## Peer Code Review Failure (`{reason_code}`)\n");
    let _ = writeln!(
        out,
        "The peer review session did not complete with a valid structured review; no partial review was submitted.\n"
    );
    if !detail.trim().is_empty() {
        let _ = writeln!(out, "### Diagnostics\n\n{}\n", detail.trim());
    }
    let _ = writeln!(out, "{marker_line}");
    out
}

pub fn format_review_escalation_comment(
    review_failures: u32,
    limit: u32,
    head_sha: &str,
    detail: &str,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "## Human Escalation Required (`{LABEL_NEEDS_HUMAN}`)\n"
    );
    let _ = writeln!(out, "- **Stage:** `review`");
    let _ = writeln!(out, "- **Reason:** `max_review_failures_exceeded`");
    let _ = writeln!(out, "- **Head SHA:** `{head_sha}`");
    let _ = writeln!(
        out,
        "- **Peer review failures:** {review_failures} / {limit}"
    );
    if !detail.trim().is_empty() {
        let _ = writeln!(out, "\n### Diagnostics\n\n{}", detail.trim());
    }
    let _ = writeln!(
        out,
        "\nRepeated peer review failures reached `limits.max_review_failures`. `{LABEL_NEEDS_REVIEW}` was removed and `{LABEL_NEEDS_HUMAN}` was applied. Please investigate and remove `{LABEL_NEEDS_HUMAN}` when ready."
    );
    out
}

pub fn format_feedback_thread_reply(disposition: &FeedbackDisposition) -> String {
    match disposition.action {
        DispositionAction::Implemented => {
            if let Some(sha) = &disposition.commit_sha
                && !sha.trim().is_empty()
            {
                format!(
                    "**Implemented** (commit `{}`): {}",
                    sha.trim(),
                    disposition.rationale.trim()
                )
            } else {
                format!("**Implemented**: {}", disposition.rationale.trim())
            }
        }
        DispositionAction::Declined => {
            format!("**Declined**: {}", disposition.rationale.trim())
        }
        DispositionAction::Deferred => {
            format!(
                "**Deferred**: {}\n\n*(This item will be evaluated during Stage 7 follow-up discovery rather than opening an un-triaged issue mid-PR.)*",
                disposition.rationale.trim()
            )
        }
    }
}

fn append_pr_metadata_note(
    out: &mut String,
    title: Option<&str>,
    summary_bullets: Option<&[String]>,
) {
    let mut updated = Vec::new();
    if title.and_then(crate::agent::clean_pr_title).is_some() {
        updated.push("title");
    }
    if summary_bullets
        .is_some_and(|bullets| !crate::agent::clean_pr_summary_bullets(bullets).is_empty())
    {
        updated.push("summary");
    }
    if !updated.is_empty() {
        let _ = writeln!(out, "- **PR metadata updated:** {}\n", updated.join(", "));
    }
}

pub fn format_feedback_summary_comment(
    output: &FeedbackOutput,
    review_round: u32,
    non_thread_dispositions: &[&FeedbackDisposition],
    marker_line: &str,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "## Review Feedback Addressed (Round {review_round})\n");
    let _ = writeln!(out, "{}\n", output.summary.trim());
    append_pr_metadata_note(
        &mut out,
        output.pr_title.as_deref(),
        output.pr_summary_bullets.as_deref(),
    );
    if !non_thread_dispositions.is_empty() {
        let _ = writeln!(out, "### Dispositions\n");
        for disp in non_thread_dispositions {
            let _ = writeln!(
                out,
                "- `{}`: {}",
                disp.thread_id,
                format_feedback_thread_reply(disp)
            );
        }
        let _ = writeln!(out);
    }
    if !marker_line.trim().is_empty() {
        let _ = writeln!(out, "{}", marker_line.trim());
    }
    out
}

pub fn format_ci_fix_comment(output: &CiFixOutput, marker_line: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "## CI Fix Applied\n");
    let _ = writeln!(out, "{}\n", output.summary.trim());
    if let Some(root_cause) = &output.root_cause
        && !root_cause.trim().is_empty()
    {
        let _ = writeln!(out, "- **Root cause:** {}", root_cause.trim());
    }
    if !output.failing_checks.is_empty() {
        let checks: Vec<String> = output
            .failing_checks
            .iter()
            .map(|c| format!("`{c}`"))
            .collect();
        let _ = writeln!(out, "- **Failing checks:** {}", checks.join(", "));
    }
    if let Some(changes_summary) = &output.changes_summary
        && !changes_summary.trim().is_empty()
    {
        let _ = writeln!(out, "- **Changes:** {}", changes_summary.trim());
    }
    let _ = writeln!(out, "\n{marker_line}");
    out
}

pub fn format_ci_inherited_from_main_comment(failing_checks: &[String], main_ref: &str) -> String {
    let checks: Vec<String> = failing_checks.iter().map(|c| format!("`{c}`")).collect();
    format!(
        "## CI Failure Attributed to `{main_ref}` (`inherited_from_main`)\n\n\
         The following failing check(s) are also currently failing on `{main_ref}`: {}.\n\n\
         Per ADR 0002, `ci_fix` was not invoked and `ci_fix_attempts` was not consumed. \
         Waiting for `{main_ref}` to recover before escalating if `{main_ref}` remains red.",
        checks.join(", ")
    )
}

pub fn format_sync_comment(
    conflict_resolution: Option<&ConflictResolutionOutput>,
    default_branch: &str,
    verified_local_checks: bool,
    marker_line: &str,
) -> String {
    let branch = if default_branch.trim().is_empty() {
        "main"
    } else {
        default_branch.trim()
    };
    let mut out = String::new();
    let _ = writeln!(out, "## Synced Branch with `origin/{branch}`\n");
    if let Some(cr) = conflict_resolution {
        let _ = writeln!(out, "{}\n", cr.summary.trim());
        append_pr_metadata_note(
            &mut out,
            cr.pr_title.as_deref(),
            cr.pr_summary_bullets.as_deref(),
        );
        if !cr.resolved_files.is_empty() {
            let _ = writeln!(out, "### Resolved Conflicts\n");
            for f in &cr.resolved_files {
                let _ = writeln!(out, "- `{}`: {}", f.path, f.resolution_summary.trim());
            }
            let _ = writeln!(out);
        }
    } else {
        let _ = writeln!(out, "Merged `origin/{branch}` cleanly with no conflicts.\n");
    }
    if verified_local_checks {
        out.push_str("Verified local checks before pushing.\n\n");
    } else {
        out.push_str("Skipped local checks (`checks.local_command: null`).\n\n");
    }
    let _ = writeln!(out, "{marker_line}");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stage::Stage;
    use chrono::TimeZone;

    const SHA_1: &str = "1111111111111111111111111111111111111111";
    const SHA_2: &str = "2222222222222222222222222222222222222222";

    fn check(name: &str, status: &str, conclusion: Option<&str>, id: u64) -> CheckRunInfo {
        CheckRunInfo {
            id,
            name: name.to_string(),
            kind: CiCheckKind::CheckRun,
            workflow_name: Some("CI".to_string()),
            status: status.to_string(),
            conclusion: conclusion.map(ToString::to_string),
            started_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap()),
            completed_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 10, 1, 0).unwrap()),
            run_id: Some(100),
            run_attempt: 1,
            runner_label: Some("ubuntu-latest".to_string()),
            details_url: None,
            description: None,
            app_slug: None,
        }
    }

    fn commit_status(name: &str, conclusion: Option<&str>, id: u64) -> CheckRunInfo {
        let status = if conclusion.is_some() {
            "completed"
        } else {
            "in_progress"
        };
        let run = check(name, status, conclusion, id);
        CheckRunInfo {
            kind: CiCheckKind::CommitStatus,
            run_id: None,
            workflow_name: None,
            runner_label: None,
            completed_at: conclusion.and(run.started_at),
            ..run
        }
    }

    #[test]
    fn legacy_check_runs_default_to_check_run_and_only_runs_have_durations() {
        let run: CheckRunInfo = serde_json::from_str(
            r#"{"id":1,"name":"build","status":"completed","run_attempt":1,
                "started_at":"2026-01-01T00:00:00Z","completed_at":"2026-01-01T00:00:01Z"}"#,
        )
        .unwrap();
        assert_eq!(run.kind, CiCheckKind::CheckRun);
        assert_eq!(
            (
                run.details_url.as_ref(),
                run.description.as_ref(),
                run.app_slug.as_ref()
            ),
            (None, None, None)
        );
        assert_eq!(check_run_duration_ms(&run), Some(1000));
        let status = CheckRunInfo {
            kind: CiCheckKind::CommitStatus,
            ..run
        };
        assert_eq!(check_run_duration_ms(&status), None);
    }

    #[test]
    fn only_check_runs_with_the_reserved_prefix_are_fabrica_managed() {
        let checks = [
            check("  FaBrIcA/peer-review ", "in_progress", None, 1),
            commit_status("fabrica/peer-review", Some("failure"), 1),
            check("fabrica-ci/build", "completed", Some("success"), 2),
        ];
        assert!(is_fabrica_managed_check(&checks[0]));
        assert_eq!(
            filter_external_ci_checks(&checks),
            vec![&checks[1], &checks[2]]
        );
        let summary = summarize_check_runs(&checks);
        assert_eq!(summary.total_checks, 2);
        assert_eq!(summary.status, CiCheckStatus::Failed);
    }

    #[test]
    fn ci_checks_deduplicate_and_match_baselines_by_kind_and_normalized_name() {
        let main = [
            check("CI/Build", "completed", Some("success"), 10),
            commit_status("ci/build", Some("success"), 9),
            commit_status(" CI/build ", Some("error"), 10),
        ];
        let summary = summarize_check_runs(&main);
        assert_eq!(summary.total_checks, 2);
        assert_eq!(summary.failed_checks, [main[2].clone()]);

        let failed = commit_status("ci/BUILD", Some("failure"), 11);
        assert_eq!(
            classify_ci_failure(&failed, &main, None).classification,
            CiFailureClass::InheritedFromMain
        );
        assert_eq!(
            classify_ci_failure(&failed, &main[..1], None).main_status,
            "missing"
        );
        assert!(!has_main_baseline_recovered_for_checks(&[&failed], &main));
        assert!(has_main_baseline_recovered_for_checks(
            &[&failed],
            &main[..2]
        ));

        let pending = [main[0].clone(), commit_status("ci/build", None, 12)];
        assert!(has_pending_main_baseline_for_failures(
            &[failed],
            &pending,
            &FailedJobLogs::default()
        ));
        let run = check("ci/build", "completed", Some("failure"), 13);
        assert_eq!(
            classify_ci_failure(&run, &pending, None).classification,
            CiFailureClass::PrRegression
        );
        assert!(!has_pending_main_baseline_for_failures(
            &[run],
            &pending,
            &FailedJobLogs::default()
        ));
    }

    #[test]
    fn review_ci_requires_complete_passing_contexts_or_explicit_no_ci() {
        let mut observed = BTreeSet::new();
        let mut policy = ReconciliationConfig {
            ci: Some(ReviewCiPolicy::Expected(vec![
                CiContext {
                    kind: CiCheckKind::CheckRun,
                    name: " build ".into(),
                },
                CiContext {
                    kind: CiCheckKind::CommitStatus,
                    name: "Build".into(),
                },
            ])),
            ..Default::default()
        };
        let run = check("Build", "completed", Some("skipped"), 1);
        let classify = |checks: &[CheckRunInfo], observed: &mut BTreeSet<CiContext>| {
            summarize_head_ci(checks, &policy, observed).status
        };
        assert_eq!(
            classify(&[check("Build", "in_progress", None, 1)], &mut observed),
            CiCheckStatus::Pending
        );
        assert_eq!(
            classify(std::slice::from_ref(&run), &mut observed),
            CiCheckStatus::Missing
        );
        for (conclusion, expected) in [
            (None, CiCheckStatus::Pending),
            (Some("failure"), CiCheckStatus::Failed),
            (Some("success"), CiCheckStatus::Passed),
            (Some("neutral"), CiCheckStatus::Unavailable),
        ] {
            assert_eq!(
                classify(
                    &[run.clone(), commit_status("BUILD", conclusion, 2)],
                    &mut observed
                ),
                expected
            );
        }
        policy.ci = Some(ReviewCiPolicy::None);
        observed.clear();
        assert_eq!(
            summarize_head_ci(&[], &policy, &mut observed).status,
            CiCheckStatus::NotRequired
        );
        assert_eq!(
            summarize_head_ci(&[run], &policy, &mut observed).status,
            CiCheckStatus::Unavailable
        );
    }

    #[test]
    fn summarize_check_runs_distinguishes_missing_and_deduplicates_latest() {
        let empty = summarize_check_runs(&[]);
        assert_eq!(empty.status, CiCheckStatus::Missing);
        assert!(empty.all_terminal);
        assert!(!empty.has_any_failure);

        let mut rerun = check("rust-test", "completed", Some("success"), 2);
        rerun.run_attempt = 2;
        let checks = vec![
            check("rust-test", "completed", Some("failure"), 1),
            rerun,
            check("lint", "completed", Some("skipped"), 3),
        ];
        let summary = summarize_check_runs(&checks);
        assert_eq!(summary.status, CiCheckStatus::Passed);
        assert_eq!(summary.total_checks, 2);
        assert_eq!(summary.failed_checks.len(), 0);
    }

    #[test]
    fn classify_ci_failure_distinguishes_all_four_adr_0002_categories() {
        let main_checks = vec![
            check("rust-test", "completed", Some("success"), 10),
            check("docs-lint", "completed", Some("failure"), 11),
        ];

        // 1. pr_regression: passes on main, fails on PR
        let pr_reg = classify_ci_failure(
            &check("rust-test", "completed", Some("failure"), 20),
            &main_checks,
            Some("assertion failed"),
        );
        assert_eq!(pr_reg.classification, CiFailureClass::PrRegression);
        assert_eq!(pr_reg.main_status, "passed");
        assert_eq!(pr_reg.action, CiFailureAction::CiFix);

        // 2. inherited_from_main: fails on main too
        let inherited = classify_ci_failure(
            &check("docs-lint", "completed", Some("failure"), 21),
            &main_checks,
            Some("MD060 failed"),
        );
        assert_eq!(inherited.classification, CiFailureClass::InheritedFromMain);
        assert_eq!(inherited.main_status, "failed");
        assert_eq!(inherited.action, CiFailureAction::Wait);

        // 3. infra_flake: startup_failure or runner lost log
        let flake = classify_ci_failure(
            &check("rust-test", "completed", Some("startup_failure"), 22),
            &main_checks,
            None,
        );
        assert_eq!(flake.classification, CiFailureClass::InfraFlake);
        assert_eq!(flake.action, CiFailureAction::Rerun);

        let runner_lost = classify_ci_failure(
            &check("rust-test", "completed", Some("failure"), 23),
            &main_checks,
            Some("The hosted runner: GitHub Actions 42 lost communication with the server."),
        );
        assert_eq!(runner_lost.classification, CiFailureClass::InfraFlake);

        // 4. unknown: no baseline check on main
        let unknown = classify_ci_failure(
            &check("brand-new-check", "completed", Some("failure"), 24),
            &main_checks,
            Some("some error"),
        );
        assert_eq!(unknown.classification, CiFailureClass::Unknown);
        assert_eq!(unknown.main_status, "missing");
        assert_eq!(unknown.action, CiFailureAction::Escalate);
    }

    #[test]
    fn has_pending_main_baseline_for_failures_detects_in_flight_main_checks() {
        let failed_pr = vec![check("Webapp validation", "completed", Some("failure"), 20)];
        let no_logs = FailedJobLogs::default();

        // Matching check on main is still in_progress -> wait
        let pending_main = vec![check("Webapp validation", "in_progress", None, 10)];
        assert!(has_pending_main_baseline_for_failures(
            &failed_pr,
            &pending_main,
            &no_logs,
        ));

        // Downstream check not yet created while another check on main is in_progress -> wait
        let failed_downstream = vec![check(
            "Rust embedded UI verification",
            "completed",
            Some("failure"),
            21,
        )];
        assert!(has_pending_main_baseline_for_failures(
            &failed_downstream,
            &pending_main,
            &no_logs,
        ));

        // Main checks are all terminal, but check doesn't exist on main -> do not wait
        let terminal_main = vec![check("Rust clippy", "completed", Some("success"), 11)];
        assert!(!has_pending_main_baseline_for_failures(
            &failed_downstream,
            &terminal_main,
            &no_logs,
        ));

        // Empty main check list (no baseline configured) -> do not wait
        assert!(!has_pending_main_baseline_for_failures(
            &failed_pr,
            &[],
            &no_logs,
        ));

        // Terminal matching check on main (passed or failed) -> do not wait
        let passed_main = vec![check("Webapp validation", "completed", Some("success"), 12)];
        assert!(!has_pending_main_baseline_for_failures(
            &failed_pr,
            &passed_main,
            &no_logs,
        ));

        // Infra flake on PR does not wait for pending main baseline
        let infra_failed_pr = vec![check(
            "Webapp validation",
            "completed",
            Some("startup_failure"),
            22,
        )];
        assert!(!has_pending_main_baseline_for_failures(
            &infra_failed_pr,
            &pending_main,
            &no_logs,
        ));
    }

    #[test]
    fn baseline_predicates_ignore_internal_runs_and_status_only_infra_failures() {
        let pending = [commit_status("build", None, 1)];
        let no_logs = FailedJobLogs::default();
        for failure in [
            check("fabrica/local-check", "completed", Some("failure"), 2),
            CheckRunInfo {
                description: Some("503 Service Unavailable".to_string()),
                ..commit_status("build", Some("error"), 3)
            },
        ] {
            let failures = std::slice::from_ref(&failure);
            assert!(!has_non_infra_ci_failures(failures, &no_logs));
            assert!(!has_pending_main_baseline_for_failures(
                failures, &pending, &no_logs
            ));
        }
    }

    #[test]
    fn baseline_predicates_use_the_latest_failure_per_kind_and_normalized_name() {
        let mut failures = vec![
            check("Build", "completed", Some("failure"), 1),
            CheckRunInfo {
                run_attempt: 2,
                run_id: Some(101),
                ..check(" build ", "completed", Some("failure"), 2)
            },
        ];
        let mut logs = FailedJobLogs::default();
        logs.insert_run(101, &failures, "502 Bad Gateway".into());
        let pending = [commit_status("build", None, 3)];
        assert!(!has_non_infra_ci_failures(&failures, &logs));
        assert!(!has_pending_main_baseline_for_failures(
            &failures, &pending, &logs
        ));

        let regression = commit_status("build", Some("failure"), 4);
        let passed = [commit_status("build", Some("success"), 5)];
        assert_eq!(
            classify_ci_failure(&regression, &passed, None).classification,
            CiFailureClass::PrRegression
        );
        failures.push(regression);
        assert!(has_non_infra_ci_failures(&failures, &logs));
        assert!(has_pending_main_baseline_for_failures(
            &failures, &pending, &logs
        ));
    }

    #[test]
    fn shared_run_does_not_assign_ambiguous_or_other_jobs_output_to_a_failure() {
        let failures = [
            check("Build", "completed", Some("failure"), 1),
            check("Build (linux)", "completed", Some("failure"), 2),
        ];
        let mut logs = FailedJobLogs::default();
        logs.insert_run(100, &failures, "503 Service Unavailable".into());
        assert!(failures.iter().all(|job| logs.get(job).is_none()));

        logs.insert_run(
            100,
            &failures,
            "Build (linux)\tSetup\t503 Service Unavailable\nBuild\tTest\tpanicked\n".into(),
        );
        assert_eq!(logs.get(&failures[0]), Some("Test\tpanicked\n"));
        assert!(has_non_infra_ci_failures(&failures, &logs));
        assert!(!has_non_infra_ci_failures(&failures[1..], &logs));
    }

    #[test]
    fn has_non_infra_ci_failures_distinguishes_infra_flakes_from_real_failures() {
        let no_logs = FailedJobLogs::default();
        assert!(!has_non_infra_ci_failures(&[], &no_logs));

        let startup_flake = vec![check("Rust CI", "completed", Some("startup_failure"), 1)];
        assert!(!has_non_infra_ci_failures(&startup_flake, &no_logs));

        let runner_lost_check = check("Rust CI", "completed", Some("failure"), 2);
        let mut flake_logs = FailedJobLogs::default();
        flake_logs.insert_run(
            100,
            std::slice::from_ref(&runner_lost_check),
            "The hosted runner: GitHub Actions 9 lost communication with the server.".to_string(),
        );
        assert!(!has_non_infra_ci_failures(
            std::slice::from_ref(&runner_lost_check),
            &flake_logs,
        ));

        let normal_failure = check("Webapp validation", "completed", Some("failure"), 3);
        assert!(has_non_infra_ci_failures(
            std::slice::from_ref(&normal_failure),
            &no_logs,
        ));
        assert!(has_non_infra_ci_failures(
            &[startup_flake[0].clone(), normal_failure],
            &no_logs,
        ));
    }

    #[test]
    fn has_main_baseline_recovered_for_checks_requires_all_failing_checks_terminal_and_passing() {
        let rust = check("Rust CI", "completed", Some("failure"), 1);
        let webapp = check("Webapp validation", "completed", Some("failure"), 2);
        let failing_checks = [&rust, &webapp];

        // Empty main checks or empty failing_checks never count as recovered.
        assert!(!has_main_baseline_recovered_for_checks(
            &failing_checks,
            &[]
        ));
        assert!(!has_main_baseline_recovered_for_checks(
            &[],
            &[check("Rust CI", "completed", Some("success"), 1)],
        ));

        // Partial check list (missing downstream check) does not count as recovered.
        let partial_main = vec![check("Rust CI", "completed", Some("success"), 1)];
        assert!(!has_main_baseline_recovered_for_checks(
            &failing_checks,
            &partial_main,
        ));

        // Unrelated in-progress check means default branch is not yet all terminal.
        let still_running_main = vec![
            check("Rust CI", "completed", Some("success"), 1),
            check("Webapp validation", "completed", Some("success"), 2),
            check("Docs lint", "in_progress", None, 3),
        ];
        assert!(!has_main_baseline_recovered_for_checks(
            &failing_checks,
            &still_running_main,
        ));

        // Completed check with missing conclusion or non-passing conclusion is not recovered.
        let none_conclusion_main = vec![
            check("Rust CI", "completed", Some("success"), 1),
            check("Webapp validation", "completed", None, 2),
        ];
        assert!(!has_main_baseline_recovered_for_checks(
            &failing_checks,
            &none_conclusion_main,
        ));

        let still_failing_main = vec![
            check("Rust CI", "completed", Some("success"), 1),
            check("Webapp validation", "completed", Some("failure"), 2),
        ];
        assert!(!has_main_baseline_recovered_for_checks(
            &failing_checks,
            &still_failing_main,
        ));

        // Latest attempt governs: attempt 1 failure + attempt 2 success -> recovered.
        let mut rerun_pass = check("webapp validation", "completed", Some("success"), 20);
        rerun_pass.run_attempt = 2;
        let recovered_main = vec![
            check("Rust CI", "completed", Some("neutral"), 10),
            check("Webapp validation", "completed", Some("failure"), 11),
            rerun_pass,
        ];
        assert!(has_main_baseline_recovered_for_checks(
            &failing_checks,
            &recovered_main,
        ));

        // Latest attempt governs in reverse: attempt 1 success + attempt 2 failure -> not recovered.
        let mut rerun_fail = check("Webapp validation", "completed", Some("failure"), 21);
        rerun_fail.run_attempt = 2;
        let regressed_main = vec![
            check("Rust CI", "completed", Some("success"), 10),
            check("Webapp validation", "completed", Some("success"), 11),
            rerun_fail,
        ];
        assert!(!has_main_baseline_recovered_for_checks(
            &failing_checks,
            &regressed_main,
        ));
    }

    #[test]
    fn is_post_rerun_snapshot_stale_detects_pre_rerun_failures_until_checks_advance() {
        let pre_rerun = vec![
            check("Rust CI", "completed", Some("failure"), 80),
            check("Webapp validation", "completed", Some("failure"), 81),
        ];
        let baselines = RerunCheckBaseline::from_check_runs(&pre_rerun);
        let empty_seen = BTreeSet::new();

        // No baselines -> never stale.
        assert!(!is_post_rerun_snapshot_stale(&[], &pre_rerun, &empty_seen));

        // Exact pre-rerun terminal snapshot -> stale.
        assert!(is_post_rerun_snapshot_stale(
            &baselines,
            &pre_rerun,
            &empty_seen,
        ));

        // Transiently empty or partial check list right after rerun -> stale.
        assert!(is_post_rerun_snapshot_stale(&baselines, &[], &empty_seen));
        assert!(is_post_rerun_snapshot_stale(
            &baselines,
            &[
                check("Rust CI", "completed", Some("success"), 82),
                commit_status("Webapp validation", Some("success"), 83),
            ],
            &empty_seen,
        ));
        assert!(is_post_rerun_snapshot_stale(
            &baselines,
            &[check("Rust CI", "completed", Some("success"), 82)],
            &empty_seen,
        ));

        // Only one check advanced while the other is still on the old terminal failure -> stale.
        let partial_advance = vec![
            check("Rust CI", "completed", Some("success"), 82),
            check("Webapp validation", "completed", Some("failure"), 81),
        ];
        assert!(is_post_rerun_snapshot_stale(
            &baselines,
            &partial_advance,
            &empty_seen,
        ));

        // Both checks advanced (new IDs or higher run_attempt), even if one failed again -> fresh.
        let mut second_attempt_fail = check("Webapp validation", "completed", Some("failure"), 81);
        second_attempt_fail.run_attempt = 2;
        let both_advanced = vec![
            check("Rust CI", "completed", Some("success"), 82),
            second_attempt_fail,
        ];
        assert!(!is_post_rerun_snapshot_stale(
            &baselines,
            &both_advanced,
            &empty_seen,
        ));

        // Checks previously observed non-terminal clear staleness even if ID/attempt are unchanged.
        let seen_both = BTreeSet::from(["rust ci".to_string(), "webapp validation".to_string()]);
        assert!(!is_post_rerun_snapshot_stale(
            &baselines, &pre_rerun, &seen_both,
        ));
    }

    #[test]
    fn peer_approval_and_review_round_counting_respect_head_sha_and_reset_window() {
        let t1 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap();
        let t3 = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();

        let reviews = vec![
            // Author self-approval is ignored
            PrReview {
                id: 1,
                author: "agent-author".to_string(),
                author_association: AuthorAssociation::Member,
                state: "APPROVED".to_string(),
                commit_id: Some(SHA_2.to_string()),
                body: String::new(),
                submitted_at: Some(t1),
            },
            // Peer 1 requested changes on SHA_1 before reset
            PrReview {
                id: 2,
                author: "agent-peer-1".to_string(),
                author_association: AuthorAssociation::Member,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(SHA_1.to_string()),
                body: "Fix bug".to_string(),
                submitted_at: Some(t1),
            },
            // Peer 1 approved on SHA_2
            PrReview {
                id: 3,
                author: "agent-peer-1".to_string(),
                author_association: AuthorAssociation::Member,
                state: "APPROVED".to_string(),
                commit_id: Some(SHA_2.to_string()),
                body: "LGTM".to_string(),
                submitted_at: Some(t2),
            },
            // Peer 1 later left a COMMENTED review — must NOT clear approval
            PrReview {
                id: 4,
                author: "agent-peer-1".to_string(),
                author_association: AuthorAssociation::Member,
                state: "COMMENTED".to_string(),
                commit_id: Some(SHA_2.to_string()),
                body: "Nit".to_string(),
                submitted_at: Some(t3),
            },
            // Peer 2 approved on SHA_2
            PrReview {
                id: 5,
                author: "agent-peer-2".to_string(),
                author_association: AuthorAssociation::Collaborator,
                state: "APPROVED".to_string(),
                commit_id: Some(SHA_2.to_string()),
                body: "LGTM".to_string(),
                submitted_at: Some(t3),
            },
        ];

        let approvals = count_distinct_peer_approvals("agent-author", None, SHA_2, &reviews);
        assert_eq!(approvals.len(), 2);
        assert!(are_required_approvals_met(
            "agent-author",
            None,
            SHA_2,
            2,
            None,
            &reviews
        ));
        assert!(!are_required_approvals_met(
            "agent-author",
            None,
            SHA_1,
            2,
            Some("APPROVED"),
            &reviews
        ));
        let mut dismissed = reviews.clone();
        dismissed.push(PrReview {
            id: 6,
            state: "DISMISSED".into(),
            commit_id: None,
            ..reviews[4].clone()
        });
        assert!(!are_required_approvals_met(
            "agent-author",
            None,
            SHA_2,
            2,
            Some("APPROVED"),
            &dismissed
        ));
        assert!(has_peer_active_approval(
            "agent-peer-1",
            "agent-author",
            None,
            SHA_2,
            &reviews
        ));
        assert!(!has_active_changes_requested("agent-author", &reviews));
        assert_eq!(count_review_rounds("agent-author", &reviews, None), 1);
        assert_eq!(count_review_rounds("agent-author", &reviews, Some(t1)), 0);
        // Effective Stage 5a round combines CHANGES_REQUESTED reviews and completed feedback cycles.
        assert_eq!(
            effective_feedback_review_round("agent-author", &reviews, 0, None),
            1
        );
        assert_eq!(
            effective_feedback_review_round("agent-author", &reviews, 2, None),
            3
        );
        // Even with zero CHANGES_REQUESTED reviews (e.g., APPROVED PR + inline threads), feedback
        // cycles still advance the round counter so limits.max_review_rounds cannot be bypassed.
        assert_eq!(
            effective_feedback_review_round("agent-author", &reviews, 3, Some(t1)),
            4
        );
    }

    #[test]
    fn active_changes_requested_reviews_excludes_superseded_dismissed_and_author_reviews() {
        let t1 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 10, 11, 0, 0).unwrap();
        let t3 = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
        let t4 = Utc.with_ymd_and_hms(2026, 12, 10, 13, 0, 0).unwrap();

        let reviews = vec![
            // Author self-review must always be ignored (case-insensitive / trimmed).
            PrReview {
                id: 1,
                author: " Agent-Author ".to_string(),
                author_association: AuthorAssociation::Member,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(SHA_1.to_string()),
                body: "self".to_string(),
                submitted_at: Some(t1),
            },
            // Peer 1 requested changes twice, then approved on SHA_2 -> superseded, excluded.
            PrReview {
                id: 10,
                author: "agent-peer-1[bot]".to_string(),
                author_association: AuthorAssociation::Member,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(SHA_1.to_string()),
                body: "first peer nit".to_string(),
                submitted_at: Some(t1),
            },
            PrReview {
                id: 11,
                author: "agent-peer-1[bot]".to_string(),
                author_association: AuthorAssociation::Member,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(SHA_1.to_string()),
                body: "second peer nit".to_string(),
                submitted_at: Some(t2),
            },
            PrReview {
                id: 12,
                author: "agent-peer-1[bot]".to_string(),
                author_association: AuthorAssociation::Member,
                state: "APPROVED".to_string(),
                commit_id: Some(SHA_2.to_string()),
                body: "LGTM".to_string(),
                submitted_at: Some(t3),
            },
            // Human reviewer requested changes twice (different casing), followed by non-decisive
            // COMMENTED -> only the latest CHANGES_REQUESTED (id 21) remains active.
            PrReview {
                id: 20,
                author: "Human-Reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(SHA_1.to_string()),
                body: "older human feedback".to_string(),
                submitted_at: Some(t1),
            },
            PrReview {
                id: 21,
                author: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(SHA_1.to_string()),
                body: "latest human feedback".to_string(),
                submitted_at: Some(t2),
            },
            PrReview {
                id: 22,
                author: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "COMMENTED".to_string(),
                commit_id: Some(SHA_2.to_string()),
                body: "follow-up note".to_string(),
                submitted_at: Some(t4),
            },
            // Dismissed reviewer -> excluded.
            PrReview {
                id: 30,
                author: "reviewer-dismissed".to_string(),
                author_association: AuthorAssociation::Collaborator,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(SHA_1.to_string()),
                body: "stale".to_string(),
                submitted_at: Some(t1),
            },
            PrReview {
                id: 31,
                author: "reviewer-dismissed".to_string(),
                author_association: AuthorAssociation::Collaborator,
                state: "DISMISSED".to_string(),
                commit_id: Some(SHA_1.to_string()),
                body: String::new(),
                submitted_at: Some(t3),
            },
            // Second active reviewer submitted later -> ordered deterministically after id 21.
            PrReview {
                id: 40,
                author: "another-reviewer".to_string(),
                author_association: AuthorAssociation::Member,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(SHA_2.to_string()),
                body: "second active review".to_string(),
                submitted_at: Some(t4),
            },
        ];

        let active = active_changes_requested_reviews("agent-author", &reviews);
        let ids: Vec<u64> = active.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![21, 40]);
        assert!(has_active_changes_requested("agent-author", &reviews));

        // When only superseded/dismissed reviews remain, active list is empty.
        let cleared: Vec<PrReview> = reviews
            .into_iter()
            .filter(|r| r.id != 20 && r.id != 21 && r.id != 40)
            .collect();
        assert_eq!(
            active_changes_requested_reviews("agent-author", &cleared),
            Vec::<&PrReview>::new()
        );
        assert!(!has_active_changes_requested("agent-author", &cleared));
    }

    #[test]
    fn substitute_requires_two_explicit_peers_and_never_replays_a_pool_approval() {
        use PeerReviewRoutingDecision::{DeferToBlockingBotReviewers, Proceed};
        let pool = ["first[bot]", "second", "third"];
        let blocker = PrReview {
            id: 11,
            author: pool[0].into(),
            state: "CHANGES_REQUESTED".into(),
            commit_id: Some(SHA_1.into()),
            author_association: AuthorAssociation::Contributor,
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap()),
            body: "Fix empty input".into(),
        };
        let route = |login, head, reviews: &[PrReview]| {
            evaluate_peer_review_routing(
                &TrustedActorPolicy::new(login, pool),
                "author",
                None,
                head,
                2,
                reviews,
            )
            .decision
        };
        let before = std::slice::from_ref(&blocker);
        assert_eq!(route("second", SHA_2, before), Proceed);
        assert_eq!(route("second", SHA_1, before), DeferToBlockingBotReviewers);
        assert_eq!(
            route("unlisted[bot]", SHA_2, before),
            DeferToBlockingBotReviewers
        );
        let approval = PrReview {
            id: 12,
            author: "second".into(),
            state: "APPROVED".into(),
            commit_id: Some(SHA_2.into()),
            ..blocker.clone()
        };
        let interrupted = [blocker, approval];
        assert_eq!(
            route("third", SHA_2, &interrupted),
            DeferToBlockingBotReviewers
        );
        assert_eq!(route("first[bot]", SHA_2, &interrupted), Proceed);
        assert!(!are_required_approvals_met(
            "author",
            None,
            SHA_2,
            1,
            Some("APPROVED"),
            &interrupted
        ));
    }

    #[test]
    fn peer_review_routing_keeps_trusted_machine_user_eligible_after_quorum() {
        let gamma = TrustedActorPolicy::new("agent-gamma", ["agent-beta"])
            .with_write_authorized_logins(["human-reviewer"]);
        let beta = TrustedActorPolicy::new("agent-beta", ["agent-gamma"]);
        let review = |id, author: &str, state: &str, sha: &str| PrReview {
            id,
            author: author.to_string(),
            author_association: AuthorAssociation::Member,
            state: state.to_string(),
            commit_id: Some(sha.to_string()),
            body: String::new(),
            submitted_at: None,
        };
        let mut reviews = vec![
            review(1, "Agent-Beta", "CHANGES_REQUESTED", SHA_1),
            review(2, "human-reviewer", "CHANGES_REQUESTED", SHA_1),
            review(3, "agent-gamma", "APPROVED", SHA_2),
        ];

        let routing = evaluate_peer_review_routing(&gamma, "agent-alpha", None, SHA_2, 1, &reviews);
        assert_eq!(routing.active_blocking_bot_reviewers, ["Agent-Beta"]);
        assert_eq!(
            routing.decision,
            PeerReviewRoutingDecision::SkipAlreadySatisfiedKeepNeedsReview
        );
        assert_eq!(
            evaluate_post_approval_needs_review(&gamma, "agent-alpha", None, SHA_2, 1, &reviews),
            (1, false)
        );
        assert_eq!(
            evaluate_peer_review_routing(&beta, "agent-alpha", None, SHA_2, 1, &reviews).decision,
            PeerReviewRoutingDecision::Proceed
        );
        assert_eq!(
            evaluate_post_approval_needs_review(&beta, "agent-alpha", None, SHA_2, 1, &reviews),
            (2, true)
        );

        reviews.push(review(4, "agent-beta", "APPROVED", SHA_2));
        assert_eq!(
            evaluate_peer_review_routing(&gamma, "agent-alpha", None, SHA_2, 1, &reviews).decision,
            PeerReviewRoutingDecision::SkipAndRemoveNeedsReview
        );
    }

    #[test]
    fn peer_review_routing_and_post_approval_preserve_needs_review_for_bot_blockers_only() {
        let carlos = TrustedActorPolicy::new("agent-carlos[bot]", Vec::<String>::new());
        let alejandro = TrustedActorPolicy::new("agent-alejandro[bot]", Vec::<String>::new());
        let diego = TrustedActorPolicy::new("agent-diego[bot]", Vec::<String>::new());
        let t1 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 5, 0).unwrap();

        let alejandro_cr = PrReview {
            id: 101,
            author: "agent-alejandro[bot]".to_string(),
            author_association: AuthorAssociation::Contributor,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(SHA_1.to_string()),
            body: "Fix edge case".to_string(),
            submitted_at: Some(t1),
        };
        let carlos_approve = PrReview {
            id: 102,
            author: "agent-carlos[bot]".to_string(),
            author_association: AuthorAssociation::Contributor,
            state: "APPROVED".to_string(),
            commit_id: Some(SHA_2.to_string()),
            body: "LGTM".to_string(),
            submitted_at: Some(t2),
        };
        let human_cr = PrReview {
            id: 103,
            author: "human-reviewer".to_string(),
            author_association: AuthorAssociation::Owner,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(SHA_1.to_string()),
            body: "Please clarify".to_string(),
            submitted_at: Some(t1),
        };

        // 1. required_approvals == 1, Alejandro[bot] holds active CR, 0 approvals on SHA_2:
        // Carlos defers, Alejandro proceeds.
        let cr_only = vec![alejandro_cr.clone()];
        assert_eq!(
            evaluate_peer_review_routing(&carlos, "agent-beatriz[bot]", None, SHA_2, 1, &cr_only,)
                .decision,
            PeerReviewRoutingDecision::DeferToBlockingBotReviewers
        );
        assert_eq!(
            evaluate_peer_review_routing(
                &alejandro,
                "agent-beatriz[bot]",
                None,
                SHA_2,
                1,
                &cr_only,
            )
            .decision,
            PeerReviewRoutingDecision::Proceed
        );

        // 2. required_approvals == 1, Carlos already approved SHA_2 while Alejandro still blocks:
        // Carlos skips WITHOUT removing needs-review; Alejandro remains eligible to Proceed.
        let race_reviews = vec![alejandro_cr.clone(), carlos_approve.clone()];
        assert_eq!(
            evaluate_peer_review_routing(
                &carlos,
                "agent-beatriz[bot]",
                None,
                SHA_2,
                1,
                &race_reviews,
            )
            .decision,
            PeerReviewRoutingDecision::SkipAlreadySatisfiedKeepNeedsReview
        );
        assert_eq!(
            evaluate_peer_review_routing(
                &alejandro,
                "agent-beatriz[bot]",
                None,
                SHA_2,
                1,
                &race_reviews,
            )
            .decision,
            PeerReviewRoutingDecision::Proceed
        );

        // Stage 4 post-approval: Carlos approving keeps needs-review while Alejandro blocks;
        // Alejandro approving supersedes own CR (even under read lag) and removes needs-review.
        assert_eq!(
            evaluate_post_approval_needs_review(
                &carlos,
                "agent-beatriz[bot]",
                None,
                SHA_2,
                1,
                &cr_only,
            ),
            (1, false)
        );
        assert_eq!(
            evaluate_post_approval_needs_review(
                &alejandro,
                "agent-beatriz[bot]",
                None,
                SHA_2,
                1,
                &cr_only,
            ),
            (1, true)
        );

        // 3. required_approvals == 2, 0 approvals + 1 blocking bot -> Carlos may take 2nd slot,
        // keeps needs-review on approval; once Carlos approved, Diego defers (1 + 1 >= 2);
        // Alejandro approves (2/2) and clears needs-review.
        assert_eq!(
            evaluate_peer_review_routing(&carlos, "agent-beatriz[bot]", None, SHA_2, 2, &cr_only,)
                .decision,
            PeerReviewRoutingDecision::Proceed
        );
        assert_eq!(
            evaluate_post_approval_needs_review(
                &carlos,
                "agent-beatriz[bot]",
                None,
                SHA_2,
                2,
                &cr_only,
            ),
            (1, false)
        );
        assert_eq!(
            evaluate_peer_review_routing(
                &diego,
                "agent-beatriz[bot]",
                None,
                SHA_2,
                2,
                &race_reviews,
            )
            .decision,
            PeerReviewRoutingDecision::DeferToBlockingBotReviewers
        );
        assert_eq!(
            evaluate_post_approval_needs_review(
                &alejandro,
                "agent-beatriz[bot]",
                None,
                SHA_2,
                2,
                &race_reviews,
            ),
            (2, true)
        );

        // 4. Human CHANGES_REQUESTED only: peer can claim, approving removes needs-review, and
        // satisfied quorum removes stale needs-review so Stage 5a escalates to the human.
        let human_only = vec![human_cr.clone()];
        assert_eq!(
            evaluate_peer_review_routing(
                &carlos,
                "agent-beatriz[bot]",
                None,
                SHA_2,
                1,
                &human_only,
            )
            .decision,
            PeerReviewRoutingDecision::Proceed
        );
        assert_eq!(
            evaluate_post_approval_needs_review(
                &carlos,
                "agent-beatriz[bot]",
                None,
                SHA_2,
                1,
                &human_only,
            ),
            (1, true)
        );
        let human_and_carlos = vec![human_cr, carlos_approve];
        assert_eq!(
            evaluate_peer_review_routing(
                &carlos,
                "agent-beatriz[bot]",
                None,
                SHA_2,
                1,
                &human_and_carlos,
            )
            .decision,
            PeerReviewRoutingDecision::SkipAndRemoveNeedsReview
        );
    }

    #[test]
    fn head_pusher_self_approval_does_not_satisfy_peer_quorum() {
        let alejandro = TrustedActorPolicy::new("agent-alejandro[bot]", Vec::<String>::new());
        let carlos = TrustedActorPolicy::new("agent-carlos[bot]", Vec::<String>::new());
        let t1 = Utc.with_ymd_and_hms(2026, 12, 28, 1, 30, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 28, 2, 0, 0).unwrap();

        let human_approve = PrReview {
            id: 201,
            author: "human-owner".to_string(),
            author_association: AuthorAssociation::Owner,
            state: "APPROVED".to_string(),
            commit_id: Some(SHA_2.to_string()),
            body: String::new(),
            submitted_at: Some(t1),
        };
        let carlos_approve = PrReview {
            id: 202,
            author: "agent-carlos[bot]".to_string(),
            author_association: AuthorAssociation::Contributor,
            state: "APPROVED".to_string(),
            commit_id: Some(SHA_2.to_string()),
            body: "Approved".to_string(),
            submitted_at: Some(t2),
        };
        let human_cr = PrReview {
            id: 203,
            author: "human-owner".to_string(),
            author_association: AuthorAssociation::Owner,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(SHA_2.to_string()),
            body: "Hold on".to_string(),
            submitted_at: Some(t2),
        };

        // Human pushed SHA_2 and approved it: must NOT count as independent peer approval.
        let human_only = vec![human_approve.clone()];
        assert!(
            count_distinct_peer_approvals(
                "agent-beatriz[bot]",
                Some("Human-Owner"),
                SHA_2,
                &human_only,
            )
            .is_empty()
        );
        assert_eq!(
            evaluate_peer_review_routing(
                &alejandro,
                "agent-beatriz[bot]",
                Some("human-owner"),
                SHA_2,
                1,
                &human_only,
            )
            .decision,
            PeerReviewRoutingDecision::Proceed
        );
        assert!(!are_required_approvals_met(
            "agent-beatriz[bot]",
            Some("human-owner"),
            SHA_2,
            1,
            Some("REVIEW_REQUIRED"),
            &human_only,
        ));
        assert_eq!(
            evaluate_post_approval_needs_review(
                &carlos,
                "agent-beatriz[bot]",
                Some("human-owner"),
                SHA_2,
                1,
                &human_only,
            ),
            (1, true)
        );
        assert_eq!(
            evaluate_post_approval_needs_review(
                &carlos,
                "agent-beatriz[bot]",
                Some("human-owner"),
                SHA_2,
                2,
                &human_only,
            ),
            (1, false)
        );

        // When PR author pushed SHA_2 instead, the human's approval DOES count as peer approval.
        assert_eq!(
            count_distinct_peer_approvals(
                "agent-beatriz[bot]",
                Some("agent-beatriz[bot]"),
                SHA_2,
                &human_only,
            )
            .len(),
            1
        );
        assert!(are_required_approvals_met(
            "agent-beatriz[bot]",
            Some("agent-beatriz[bot]"),
            SHA_2,
            1,
            Some("APPROVED"),
            &human_only,
        ));

        // Once an independent peer bot also approves, quorum is satisfied.
        let human_and_carlos = vec![human_approve, carlos_approve.clone()];
        assert!(are_required_approvals_met(
            "agent-beatriz[bot]",
            Some("human-owner"),
            SHA_2,
            1,
            Some("APPROVED"),
            &human_and_carlos,
        ));
        assert_eq!(
            evaluate_peer_review_routing(
                &alejandro,
                "agent-beatriz[bot]",
                Some("human-owner"),
                SHA_2,
                1,
                &human_and_carlos,
            )
            .decision,
            PeerReviewRoutingDecision::SkipAndRemoveNeedsReview
        );

        // A peer agent that pushed SHA_2 itself must defer to another peer rather than self-review.
        assert_eq!(
            evaluate_peer_review_routing(
                &carlos,
                "agent-beatriz[bot]",
                Some("agent-carlos[bot]"),
                SHA_2,
                1,
                &[],
            )
            .decision,
            PeerReviewRoutingDecision::SkipAlreadySatisfiedKeepNeedsReview
        );
        assert_eq!(
            evaluate_post_approval_needs_review(
                &carlos,
                "agent-beatriz[bot]",
                Some("agent-carlos[bot]"),
                SHA_2,
                1,
                &[],
            ),
            (0, false)
        );

        // A CHANGES_REQUESTED review from the head pusher still blocks merge.
        assert!(!are_required_approvals_met(
            "agent-beatriz[bot]",
            Some("human-owner"),
            SHA_2,
            1,
            Some("CHANGES_REQUESTED"),
            &[carlos_approve, human_cr],
        ));
    }

    #[test]
    fn offline_blocking_bot_review_wait_since_handles_feedback_fallback_reset_and_ci() {
        let t_rev = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap();
        let t_fb = Utc.with_ymd_and_hms(2026, 12, 10, 10, 10, 0).unwrap();
        let t_ci = Utc.with_ymd_and_hms(2026, 12, 10, 10, 15, 0).unwrap();
        let t_reset = Utc.with_ymd_and_hms(2026, 12, 10, 10, 30, 0).unwrap();

        let blocking = PrReview {
            id: 201,
            author: "agent-alejandro[bot]".to_string(),
            author_association: AuthorAssociation::Contributor,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(SHA_1.to_string()),
            body: "Fix issue".to_string(),
            submitted_at: Some(t_rev),
        };
        let fb_comment = PrConversationComment {
            id: "fb-1".to_string(),
            author_login: "agent-beatriz[bot]".to_string(),
            author_user_type: None,
            author_association: AuthorAssociation::Contributor,
            created_at: t_fb,
            body: format!(
                "<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_2} from={SHA_1} -->"
            ),
        };

        let policy = TrustedActorPolicy::new("agent-beatriz[bot]", ["agent-alejandro[bot]"]);
        let untrusted_policy = TrustedActorPolicy::new("agent-carlos[bot]", Vec::<String>::new());

        // Empty active bot CR -> None.
        assert_eq!(
            offline_blocking_bot_review_wait_since(
                "agent-beatriz[bot]",
                &[],
                &[],
                None,
                None,
                t_rev,
                &policy,
            ),
            None
        );

        // No feedback marker yet -> falls back to latest active blocking review timestamp.
        assert_eq!(
            offline_blocking_bot_review_wait_since(
                "agent-beatriz[bot]",
                &[&blocking],
                &[],
                None,
                None,
                t_rev,
                &policy,
            ),
            Some(t_rev)
        );

        // Untrusted PR author's feedback marker must NOT advance wait_since beyond t_rev.
        assert_eq!(
            offline_blocking_bot_review_wait_since(
                "agent-beatriz[bot]",
                &[&blocking],
                std::slice::from_ref(&fb_comment),
                None,
                None,
                t_rev,
                &untrusted_policy,
            ),
            Some(t_rev)
        );

        // Author feedback marker present -> uses feedback timestamp, advanced by CI completion.
        assert_eq!(
            offline_blocking_bot_review_wait_since(
                "agent-beatriz[bot]",
                &[&blocking],
                std::slice::from_ref(&fb_comment),
                None,
                None,
                t_rev,
                &policy,
            ),
            Some(t_fb)
        );
        assert_eq!(
            offline_blocking_bot_review_wait_since(
                "agent-beatriz[bot]",
                &[&blocking],
                std::slice::from_ref(&fb_comment),
                None,
                Some(t_ci),
                t_rev,
                &policy,
            ),
            Some(t_ci)
        );

        // Human `needs-human` unlabel reset advances the wait start so pre-reset markers/reviews
        // do not immediately re-escalate.
        assert_eq!(
            offline_blocking_bot_review_wait_since(
                "agent-beatriz[bot]",
                &[&blocking],
                std::slice::from_ref(&fb_comment),
                Some(t_reset),
                Some(t_ci),
                t_rev,
                &policy,
            ),
            Some(t_reset)
        );

        let undated = PrReview {
            submitted_at: None,
            ..blocking.clone()
        };
        assert_eq!(
            offline_blocking_bot_review_wait_since(
                "agent-beatriz[bot]",
                &[&blocking, &undated],
                &[fb_comment],
                Some(t_reset),
                Some(t_ci),
                t_rev,
                &policy,
            ),
            None
        );
    }

    #[test]
    fn stage5a_hints_keep_range_side_and_verbatim_suggestion_fences() {
        let body = "````suggestion\n    let ticks = \"```\";\n````";
        let thread = serde_json::from_value(serde_json::json!({
            "id":"t","is_resolved":false,"is_outdated":false,"path":"lib.rs","line":9,
            "start_line":5,"diff_side":"RIGHT","start_diff_side":"RIGHT",
            "comments":[{"id":"c","author":"human","author_association":"MEMBER","body":body}]
        }))
        .unwrap();
        let entries = build_stage5a_feedback_entries(&[thread], &[]);
        let hint = &entries.thread_entries[0].body;
        assert!(hint.contains("lib.rs:5-9, side=RIGHT"));
        assert!(hint.contains(&format!("\n{body}\n")));
    }

    #[test]
    fn build_stage5a_feedback_entries_includes_folded_findings_and_multi_reviewer_bodies_and_skips_empty_bodies()
     {
        let t1 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 5, 0).unwrap();

        // Scenario 1: Single reviewer with both an inline thread and folded `## Findings` in body.
        let inline_thread = PrReviewThread {
            id: "PRRT_1".to_string(),
            is_resolved: false,
            is_outdated: false,
            start_line: None,
            diff_side: None,
            start_diff_side: None,
            path: Some("src/lib.rs".to_string()),
            line: Some(12),
            comments: vec![PrReviewThreadComment {
                id: "PRRC_1".to_string(),
                database_id: Some(1),
                commit_id: None,
                author: "agent-peer".to_string(),
                author_association: AuthorAssociation::Member,
                body: "Fix inline bug.".to_string(),
                created_at: Some(t1),
            }],
        };
        let mixed_review = PrReview {
            id: 101,
            author: "agent-peer".to_string(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(SHA_1.to_string()),
            body: "Summary\n\n## Findings\n\n- **[blocking]** `src/other.rs:9`: Folded issue."
                .to_string(),
            submitted_at: Some(t1),
        };
        let entries =
            build_stage5a_feedback_entries(std::slice::from_ref(&inline_thread), &[&mixed_review]);
        assert_eq!(
            entries.expected_ids,
            vec!["PRRT_1".to_string(), "review:101".to_string()]
        );
        assert_eq!(
            entries.real_thread_ids,
            BTreeSet::from(["PRRT_1".to_string()])
        );
        assert_eq!(entries.thread_entries.len(), 2);
        assert_eq!(entries.thread_entries[0].id, "PRRT_1");
        assert!(entries.thread_entries[0].body.contains("Fix inline bug."));
        assert_eq!(entries.thread_entries[1].id, "review:101");
        assert!(entries.thread_entries[1].body.contains("## Findings"));
        assert!(entries.thread_entries[1].body.contains("Folded issue."));

        // Scenario 2: Multi-reviewer — Reviewer A has inline thread + empty/whitespace body,
        // Reviewer B has non-empty body-only CHANGES_REQUESTED.
        let empty_body_review = PrReview {
            id: 201,
            author: "agent-peer".to_string(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(SHA_1.to_string()),
            body: String::new(),
            submitted_at: Some(t1),
        };
        let whitespace_body_review = PrReview {
            id: 202,
            author: "agent-peer-2".to_string(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(SHA_1.to_string()),
            body: "  \n\t  ".to_string(),
            submitted_at: Some(t1),
        };
        let body_only_human_review = PrReview {
            id: 203,
            author: "human-maintainer".to_string(),
            author_association: AuthorAssociation::Owner,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(SHA_1.to_string()),
            body: "Please update the migration docs.".to_string(),
            submitted_at: Some(t2),
        };

        let multi = build_stage5a_feedback_entries(
            &[inline_thread],
            &[
                &empty_body_review,
                &whitespace_body_review,
                &body_only_human_review,
            ],
        );
        assert_eq!(
            multi.expected_ids,
            vec!["PRRT_1".to_string(), "review:203".to_string()]
        );
        assert_eq!(
            multi.real_thread_ids,
            BTreeSet::from(["PRRT_1".to_string()])
        );
        assert_eq!(multi.thread_entries.len(), 2);
        assert!(
            multi.thread_entries[1]
                .body
                .contains("Please update the migration docs.")
        );

        // Scenario 3: Empty/whitespace-only review without inline threads creates no spurious entries.
        let empty_only =
            build_stage5a_feedback_entries(&[], &[&empty_body_review, &whitespace_body_review]);
        assert_eq!(empty_only.expected_ids, Vec::<String>::new());
        assert_eq!(empty_only.thread_entries, Vec::<CommentEntry>::new());
        assert_eq!(empty_only.real_thread_ids, BTreeSet::new());
    }

    #[test]
    fn suggestions_require_one_right_hunk_even_when_endpoints_are_commentable() {
        let map = parse_diff_commentable_lines(
            "--- a/lib\n+++ b/lib\n@@ -2,2 +2,3 @@\n a\n+++ value\n b\n@@ -4 +5 @@\n c\n@@ -9 +10 @@\n d\n",
        );
        assert!(map.contains_right_range("lib", 2, 4));
        assert!(map.contains_right_range("b/lib", 5, 5));
        assert!(map.contains_line("lib", DiffSide::Right, 10));
        for (start, end) in [(4, 5), (5, 10), (3, 2), (0, 2), (10, 11)] {
            assert!(!map.contains_right_range("lib", start, end));
        }
        assert!(!map.contains_right_range("other", 2, 4));
    }

    #[test]
    fn submission_isolates_prose_even_without_suggested_code() {
        let review: ReviewOutput = serde_json::from_value(serde_json::json!({
            "schema_version":1,"stage":"review","summary":"bug","verdict":"request_changes",
            "review_body":"Fix","findings":[{"severity":"blocking","path":"lib","line":1,
            "comment":"```rust\nexample\n```\n<!-- fabrica:suggestion v=1 -->\n```SuGGestion\nx\n```",
            "suggestion":"  ``` suggestion extra\ny\n```\n  <!--fabrica:trace v=1 -->\n~~~rust\nopen"}]
        })).unwrap();
        let map = parse_diff_commentable_lines("+++ b/lib\n@@ -1 +1 @@\n a\n");
        for fold in [false, true] {
            let req = build_review_submission(&review, SHA_1, Some(&map), fold);
            let body = if fold {
                &req.body
            } else {
                &req.comments[0].body
            };
            assert_eq!(body.matches("```text").count(), 2, "{body}");
            assert_eq!(body.matches("&lt;!--").count(), 2, "{body}");
            assert!(body.trim_end().ends_with("open\n~~~"));
            assert_eq!(extract_github_suggestion_blocks(body), []);
        }
    }

    #[test]
    fn prose_cannot_hide_fences_or_runner_markers_in_open_html_comments() {
        let prose = "<!-- example\n```rust\n-->\n<!-- fabrica:suggestion v=1 -->\n```";
        let body = format!(
            "{}\n<!-- fabrica:suggestion v=1 head=runner -->",
            sanitize_review_prose(prose)
        );
        let parsed = extract_markers(&body, MarkerSurface::PrReviewComment);
        assert_eq!(parsed.rejections, []);
        assert_eq!(parsed.markers.len(), 1);
        assert_eq!(parsed.markers[0].field("head"), Some("runner"));
    }

    #[test]
    fn suggestion_validation_binds_the_normalized_payload_at_inclusive_limits() {
        let redactor = crate::secret::SecretRedactor::new();
        let code = format!("{}{}", "\t\n".repeat(39), "x".repeat(4096 - 78));
        let crlf = format!("{code}\n").replace('\n', "\r\n");
        let validated =
            ValidatedReviewSuggestion::validate(SHA_1, 1, 25, "old", &crlf, &redactor).unwrap();
        assert_eq!(
            extract_github_suggestion_blocks(&validated.block)[0].code,
            code
        );
        assert_eq!(
            validated.marker,
            crate::marker::format_suggestion_marker(SHA_1, 1, 25, &code).unwrap()
        );
        assert_eq!(
            ValidatedReviewSuggestion::validate("not-a-head", 1, 25, "old", &crlf, &redactor).err(),
            Some("invalid_suggestion_marker")
        );
    }

    #[test]
    fn suggestion_bare_fences_round_trip_through_marker_verification() {
        for code in ["```", "~~~"] {
            assert_suggestion_round_trip(code);
        }
    }

    #[test]
    fn suggestion_non_hunk_at_signs_round_trip_through_marker_verification() {
        assert_suggestion_round_trip("@@ template variable @@");
    }

    fn assert_suggestion_round_trip(code: &str) {
        let redactor = crate::secret::SecretRedactor::new();
        let validated =
            ValidatedReviewSuggestion::validate(SHA_1, 1, 1, "old", code, &redactor).unwrap();
        let result = verify_inline_suggestion(&validated.marker, &validated.block);
        assert_eq!(result.rejections, [], "{code}");
        assert_eq!(result.markers.len(), 1, "{code}");
    }

    #[test]
    fn suggestion_wrappers_and_hunk_headers_are_rejected_even_with_matching_hashes() {
        let redactor = crate::secret::SecretRedactor::new();
        for code in ["```rust\nx\n```", "~~~\n~~~", "x\n@@ -1,2 +3,4 @@ fn f()"] {
            assert_eq!(
                ValidatedReviewSuggestion::validate(SHA_1, 1, 1, "old", code, &redactor).err(),
                Some("malformed_diff_or_fence_wrapper"),
                "{code}"
            );
            let marker = crate::marker::format_suggestion_marker(SHA_1, 1, 1, code).unwrap();
            let block = format_github_suggestion_block(code).unwrap();
            let result = verify_inline_suggestion(&marker, &block);
            assert_eq!(result.markers, [], "{code}");
            assert_eq!(
                result.rejections[0].reason_code,
                MarkerRejectionReason::ScopeMismatch,
                "{code}"
            );
        }
    }

    fn verify_inline_suggestion(
        marker: &str,
        block: &str,
    ) -> crate::marker::MarkerExtractionResult {
        let peer = crate::marker::MarkerActor::new("peer");
        let thread = PrReviewThread {
            id: "t".into(),
            is_resolved: false,
            is_outdated: false,
            path: Some("README.md".into()),
            line: Some(1),
            start_line: None,
            diff_side: Some(DiffSide::Right),
            start_diff_side: None,
            comments: vec![],
        };
        let ctx = MarkerVerificationContext::for_pr_review_comment(
            &peer,
            "author",
            SHA_1,
            &thread,
            Some(SHA_1),
        );
        crate::marker::extract_verified_markers(
            &format!("{marker}\n{block}"),
            MarkerSurface::PrReviewComment,
            &ctx,
            &TrustedActorPolicy::new("author", ["peer"]),
        )
    }

    #[test]
    fn suggestion_fences_round_trip_without_exposing_inner_examples() {
        let payload =
            "  x````y\n```\n<!-- fabrica:suggestion v=1 -->\n```suggestion\nnested\n```\n";
        let block = format_github_suggestion_block(payload).unwrap();
        assert!(block.starts_with("`````suggestion\n"));
        assert_eq!(
            sanitize_review_prose(&block),
            block.replacen("suggestion", "text", 1)
        );
        let extracted = extract_github_suggestion_blocks(&block);
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0].code, payload);
        let parsed = extract_markers(&block, MarkerSurface::PrReviewComment);
        assert_eq!(parsed.markers, []);
        assert_eq!(parsed.rejections, []);
        assert!(format_github_suggestion_block(&"`".repeat(15)).is_some());
        assert!(format_github_suggestion_block(&"`".repeat(16)).is_none());
    }

    #[test]
    fn suggestion_parser_ignores_quotes_outer_fences_and_unclosed_blocks() {
        let body = "> ```suggestion\n> quoted\n> ```\n~~~~\n```suggestion\nnested\n```\n~~~~\n\
                    ``` suggestion\r\n  a\r\nb\r\n```` \r\n```suggestion\nopen";
        let blocks = extract_github_suggestion_blocks(body);
        assert_eq!(blocks.len(), 1);
        assert_eq!((blocks[0].start_line, blocks[0].end_line), (9, 12));
        assert_eq!(blocks[0].code, "  a\nb");
        assert_eq!(sanitize_review_prose("  ```rust\nx"), "  ```rust\nx\n```");
    }

    #[test]
    fn line_suggestions_preserve_original_offsets_endings_and_final_newline() {
        let edit = |start_line, end_line, replacement| LineSuggestion {
            start_line,
            end_line,
            replacement,
        };
        let edits = [edit(1, 1, "one\nextra"), edit(3, 4, "last")];
        assert_eq!(
            apply_line_suggestions("a\r\nb\r\nc\r\nd", &edits).unwrap(),
            "one\r\nextra\r\nb\r\nlast"
        );
        assert_eq!(
            apply_line_suggestions("a\nb\nc\nd\n", &[edits[1], edits[0]]).unwrap(),
            "one\nextra\nb\nlast\n"
        );
        for invalid in [
            edit(0, 1, "x"),
            edit(2, 1, "x"),
            edit(2, 5, "x"),
            edit(2, 2, ""),
            edit(2, 2, "b"),
            edit(1, 2, "x"),
        ] {
            assert!(apply_line_suggestions("a\nb\n", &[edits[0], invalid]).is_err());
        }
    }

    fn body_targets(body: String) -> Result<Vec<ReviewTarget>, &'static str> {
        let review = PrReview {
            id: 101,
            author: "agent-peer".into(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".into(),
            commit_id: Some(SHA_1.into()),
            body,
            submitted_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap()),
        };
        build_review_targets(&[&review], &[], &[], SHA_2)
    }

    #[test]
    fn folded_review_targets_keep_suggestions_and_code_with_their_parent() {
        let finding = |severity, line, comment: &str| ReviewFinding {
            severity,
            path: "src/lib.rs".into(),
            line,
            end_line: None,
            side: DiffSide::Right,
            comment: comment.into(),
            suggestion: Some("Return early.".into()),
            suggested_code: Some("return;\n".into()),
        };
        let output = ReviewOutput {
            verification: None,
            schema_version: 1,
            stage: Stage::Review,
            summary: "Check the error path.".into(),
            verdict: ReviewVerdict::RequestChanges,
            review_body: String::new(),
            findings: vec![
                finding(FindingSeverity::NonBlocking, 2, "Simplify this branch."),
                finding(FindingSeverity::Blocking, 5, "Avoid falling through."),
            ],
        };
        let redactor = crate::secret::SecretRedactor::new();
        let suggestions = output
            .findings
            .iter()
            .enumerate()
            .map(|(index, f)| {
                let code = ValidatedReviewSuggestion::validate(
                    SHA_1,
                    f.line,
                    f.line,
                    "break;",
                    f.suggested_code.as_deref().unwrap(),
                    &redactor,
                )
                .unwrap();
                (index, code)
            })
            .collect();
        let request =
            build_review_submission_with_suggestions(&output, SHA_1, None, true, &suggestions);
        let targets = body_targets(request.body).unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].finding_id, "body:1");
        assert_eq!(targets[1].finding_id, "body:11");
        assert!(targets[1].source.contains("Avoid falling through."));
        assert!(targets[1].source.contains("**Suggestion:** Return early."));
        assert!(targets[1].source.contains("    return;"));
    }

    #[test]
    fn folded_review_targets_accept_fence_first_comments_and_keep_numbering() {
        let body = "## Findings

- **[non-blocking]** `lib.rs:2`:
~~~md
- **[blocking]** `example:1`: Example only.
~~~
- **[blocking]** `lib.rs:5`:
````rs
    ````
fail();
````
  - **Suggestion:**
```rs
recover();
```
Separate objection.
- **[blocking]** `lib.rs:7`: Another bug.";
        let targets = body_targets(body.into()).unwrap();
        assert_eq!(targets.len(), 3);
        assert_eq!(targets[0].finding_id, "body:7");
        assert!(targets[0].source.contains("fail();"));
        assert!(targets[0].source.contains("recover();"));
        assert_eq!(targets[1].finding_id, "body:16");
        assert_eq!(targets[2].finding_id, "body:17");
    }

    #[test]
    fn folded_review_targets_reject_missing_or_truncated_comments() {
        for detail in [
            "",
            "\n```rs\n```",
            "\n```rs\nfail();",
            "\n  - **Suggestion:** Fix it.",
        ] {
            assert!(
                body_targets(format!(
                    "## Findings\n\n- **[blocking]** `lib.rs:5`:{detail}"
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn diff_line_map_and_review_submission_inline_valid_lines_and_fold_out_of_diff_findings() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,3 +10,5 @@ pub fn demo() {
     let a = 1;
-    let b = 2;
+    let b = 3;
+    let c = 4;
+    let d = 5;
     println!(\"{a}\");
";
        let diff_map = parse_diff_commentable_lines(diff);
        assert!(diff_map.contains_line("src/lib.rs", DiffSide::Right, 11));
        assert!(diff_map.contains_line("src/lib.rs", DiffSide::Right, 13));
        assert!(diff_map.contains_line("src/lib.rs", DiffSide::Left, 11));
        assert!(!diff_map.contains_line("src/lib.rs", DiffSide::Right, 99));

        let review = ReviewOutput {
            verification: None,
            schema_version: 1,
            stage: Stage::Review,
            summary: "Found one blocking bug and one out-of-diff note.".to_string(),
            verdict: ReviewVerdict::RequestChanges,
            review_body: "Please address the blocking issue below.".to_string(),
            findings: vec![
                ReviewFinding {
                    severity: FindingSeverity::Blocking,
                    path: "src/lib.rs".to_string(),
                    line: 11,
                    end_line: Some(13),
                    side: DiffSide::Right,
                    comment: "Unused local variables.".to_string(),
                    suggestion: Some("Remove unused vars.".to_string()),
                    suggested_code: None,
                },
                ReviewFinding {
                    severity: FindingSeverity::NonBlocking,
                    path: "src/other.rs".to_string(),
                    line: 50,
                    end_line: None,
                    side: DiffSide::Right,
                    comment: "Consider updating caller in other.rs.".to_string(),
                    suggestion: None,
                    suggested_code: None,
                },
            ],
        };

        let req = build_review_submission(&review, SHA_1, Some(&diff_map), false);
        assert_eq!(req.commit_id, SHA_1);
        assert_eq!(req.event, ReviewSubmissionEvent::RequestChanges);
        assert_eq!(req.comments.len(), 1);
        assert_eq!(req.comments[0].path, "src/lib.rs");
        assert_eq!(req.comments[0].start_line, Some(11));
        assert_eq!(req.comments[0].line, 13);
        assert!(req.body.contains("## Findings"));
        assert!(req.body.contains("src/other.rs:50"));
        assert!(!req.body.contains("src/lib.rs:11"));

        // On HTTP 422 retry (`fold_all = true`), all findings fold into body with empty comments.
        let folded_req = build_review_submission(&review, SHA_1, Some(&diff_map), true);
        assert_eq!(folded_req.comments.len(), 0);
        assert!(folded_req.body.contains("src/lib.rs:11-13"));
        assert!(folded_req.body.contains("src/other.rs:50"));

        // On APPROVE, even in-diff non-blocking findings are folded into `## Non-blocking notes`
        // with zero inline comments so approvals never create unresolved inline review threads.
        let approve_review = ReviewOutput {
            verification: None,
            schema_version: 1,
            stage: Stage::Review,
            summary: "Looks good with one informational note.".to_string(),
            verdict: ReviewVerdict::Approve,
            review_body: "LGTM overall.".to_string(),
            findings: vec![ReviewFinding {
                severity: FindingSeverity::NonBlocking,
                path: "src/lib.rs".to_string(),
                line: 11,
                end_line: None,
                side: DiffSide::Right,
                comment: "Informational note about follow-up cleanup.".to_string(),
                suggestion: Some("Track separately if needed.".to_string()),
                suggested_code: None,
            }],
        };
        let approve_req = build_review_submission(&approve_review, SHA_1, Some(&diff_map), false);
        assert_eq!(approve_req.event, ReviewSubmissionEvent::Approve);
        assert_eq!(approve_req.comments, Vec::<ReviewInlineComment>::new());
        assert!(approve_req.body.contains("## Non-blocking notes"));
        assert!(!approve_req.body.contains("## Findings"));
        assert!(approve_req.body.contains("src/lib.rs:11"));
        assert!(
            approve_req
                .body
                .contains("Informational note about follow-up cleanup.")
        );
    }

    #[test]
    fn find_timed_out_pr_assignees_detects_stale_and_active_claims() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap();
        let t_now = Utc.with_ymd_and_hms(2026, 12, 10, 10, 20, 0).unwrap();
        let timeout = Duration::from_mins(15);

        // Unassigned => ready immediately
        assert_eq!(
            find_timed_out_pr_assignees(&[], &[], t_now, timeout),
            Some(vec![])
        );

        // Assigned 20m ago (> 15m timeout) => stale
        let stale_timeline = vec![IssueAssignmentEvent {
            event_type: AssignmentEventType::Assigned,
            assignee: "agent-stale".to_string(),
            created_at: Some(t0),
        }];
        assert_eq!(
            find_timed_out_pr_assignees(
                &["agent-stale".to_string()],
                &stale_timeline,
                t_now,
                timeout
            ),
            Some(vec!["agent-stale".to_string()])
        );

        // Assigned 5m ago (< 15m timeout) => still active
        let fresh_timeline = vec![IssueAssignmentEvent {
            event_type: AssignmentEventType::Assigned,
            assignee: "agent-fresh".to_string(),
            created_at: Some(Utc.with_ymd_and_hms(2026, 12, 10, 10, 15, 0).unwrap()),
        }];
        assert_eq!(
            find_timed_out_pr_assignees(
                &["agent-fresh".to_string()],
                &fresh_timeline,
                t_now,
                timeout
            ),
            None
        );
    }

    #[test]
    fn bot_review_claim_markers_resolve_races_releases_timeouts_and_spoofing() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 11, 10, 0, 0).unwrap();
        let t1 = Utc.with_ymd_and_hms(2026, 12, 11, 10, 1, 0).unwrap();
        let t_now = Utc.with_ymd_and_hms(2026, 12, 11, 10, 5, 0).unwrap();
        let timeout = Duration::from_mins(15);

        let claim_beatriz = ReviewClaimMarker {
            agent: "fabrica-beatriz[bot]".to_string(),
            sha: SHA_1.to_string(),
            state: ReviewClaimState::Claimed,
        }
        .format_comment_line()
        .unwrap();
        let claim_carlos = ReviewClaimMarker {
            agent: "fabrica-carlos[bot]".to_string(),
            sha: SHA_1.to_string(),
            state: ReviewClaimState::Claimed,
        }
        .format_comment_line()
        .unwrap();
        let release_beatriz = ReviewClaimMarker {
            agent: "fabrica-beatriz[bot]".to_string(),
            sha: SHA_1.to_string(),
            state: ReviewClaimState::Released,
        }
        .format_comment_line()
        .unwrap();

        let comments = vec![
            // Spoofed in a code fence — ignored
            PrConversationComment {
                id: "1".to_string(),
                author_login: "fabrica-carlos[bot]".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::None,
                body: format!("```html\n{claim_carlos}\n```"),
                created_at: t0 - chrono::Duration::minutes(2),
            },
            // Spoofed by another author — ignored
            PrConversationComment {
                id: "2".to_string(),
                author_login: "random-user".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::None,
                body: claim_carlos.clone(),
                created_at: t0 - chrono::Duration::minutes(1),
            },
            // Beatriz claims first
            PrConversationComment {
                id: "3".to_string(),
                author_login: "fabrica-beatriz[bot]".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::None,
                body: claim_beatriz,
                created_at: t0,
            },
            // Carlos claims second
            PrConversationComment {
                id: "4".to_string(),
                author_login: "fabrica-carlos[bot]".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::None,
                body: claim_carlos,
                created_at: t1,
            },
        ];

        let policy = TrustedActorPolicy::new(
            "fabrica-carlos[bot]",
            ["fabrica-beatriz[bot]", "fabrica-carlos[bot]"],
        );
        let pr_author = "fabrica-alejandro[bot]";

        assert!(verify_bot_review_claim_winner(
            "fabrica-beatriz[bot]",
            pr_author,
            &comments,
            SHA_1,
            t_now,
            timeout,
            &policy
        ));
        assert!(!verify_bot_review_claim_winner(
            "fabrica-carlos[bot]",
            pr_author,
            &comments,
            SHA_1,
            t_now,
            timeout,
            &policy
        ));
        // Head SHA change invalidates prior claim
        assert_eq!(
            active_review_claims(pr_author, &comments, SHA_2, t_now, timeout, &policy),
            Vec::new()
        );

        // After Beatriz releases, Carlos becomes winner
        let mut with_release = comments.clone();
        with_release.push(PrConversationComment {
            id: "5".to_string(),
            author_login: "fabrica-beatriz[bot]".to_string(),
            author_user_type: None,
            author_association: AuthorAssociation::None,
            body: release_beatriz,
            created_at: t1 + chrono::Duration::seconds(10),
        });
        assert!(verify_bot_review_claim_winner(
            "fabrica-carlos[bot]",
            pr_author,
            &with_release,
            SHA_1,
            t_now,
            timeout,
            &policy
        ));

        // After timeout passes, claim expires
        let t_expired = Utc.with_ymd_and_hms(2026, 12, 11, 10, 30, 0).unwrap();
        assert_eq!(
            active_review_claims(pr_author, &with_release, SHA_1, t_expired, timeout, &policy),
            Vec::new()
        );
    }

    #[test]
    fn review_claim_renewal_preserves_priority_until_release_or_timeout() {
        let start = Utc.with_ymd_and_hms(2026, 12, 11, 10, 0, 0).unwrap();
        let owner = "alpha[bot]";
        let peer = "beta[bot]";
        let policy = TrustedActorPolicy::new(peer, [owner]);
        let comment = |id: &str, agent: &str, seconds, state| PrConversationComment {
            id: id.into(),
            author_login: agent.into(),
            author_user_type: None,
            author_association: AuthorAssociation::None,
            created_at: start + chrono::Duration::seconds(seconds),
            body: ReviewClaimMarker {
                agent: agent.into(),
                sha: SHA_1.into(),
                state,
            }
            .format_comment_line()
            .unwrap(),
        };
        let claims = |comments: &[PrConversationComment], seconds| {
            active_review_claims(
                "author",
                comments,
                SHA_1,
                start + chrono::Duration::seconds(seconds),
                Duration::from_secs(100),
                &policy,
            )
        };
        let mut comments = vec![
            comment("1", owner, 0, ReviewClaimState::Claimed),
            comment("2", peer, 10, ReviewClaimState::Claimed),
            comment("3", owner, 50, ReviewClaimState::Claimed),
        ];
        for seconds in [60, 105] {
            let active = claims(&comments, seconds);
            assert_eq!(active[0].comment_id, "1");
            assert_eq!(active[1].agent, peer);
        }
        comments.push(comment("4", peer, 90, ReviewClaimState::Claimed));
        comments.push(comment("5", owner, 150, ReviewClaimState::Claimed));
        assert_eq!(claims(&comments, 155)[0].agent, peer);
        comments.push(comment("6", peer, 160, ReviewClaimState::Released));
        comments.push(comment("7", peer, 170, ReviewClaimState::Claimed));
        assert_eq!(claims(&comments, 175)[0].comment_id, "5");
    }

    #[test]
    fn review_claim_marker_format_comment_line_validates_agent_and_sha() {
        let valid = ReviewClaimMarker {
            agent: "timfpark-agent-beatriz[bot]".to_string(),
            sha: SHA_1.to_string(),
            state: ReviewClaimState::Claimed,
        };
        assert_eq!(
            valid.format_comment_line().unwrap(),
            format!(
                "<!-- fabrica:review-claim v=1 agent=timfpark-agent-beatriz[bot] sha={SHA_1} state=claimed -->"
            )
        );

        for bad_agent in [
            "",
            " agent[bot]",
            "agent[bot] ",
            "bad agent[bot]",
            "agent\t[bot]",
            "agent--bad[bot]",
            "agent-->break",
        ] {
            let marker = ReviewClaimMarker {
                agent: bad_agent.to_string(),
                sha: SHA_1.to_string(),
                state: ReviewClaimState::Claimed,
            };
            assert_eq!(
                marker.format_comment_line(),
                Err(MarkerError::InvalidFieldValue {
                    field: "agent",
                    value: bad_agent.to_string(),
                }),
                "expected invalid agent '{bad_agent}' to be rejected"
            );
        }

        let uppercase_sha = "A".repeat(40);
        for bad_sha in [
            "",
            "short",
            uppercase_sha.as_str(),
            " 0123456789abcdef0123456789abcdef01234567",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            let marker = ReviewClaimMarker {
                agent: "fabrica-beatriz[bot]".to_string(),
                sha: bad_sha.to_string(),
                state: ReviewClaimState::Released,
            };
            assert_eq!(
                marker.format_comment_line(),
                Err(MarkerError::InvalidSha(bad_sha.to_string())),
                "expected invalid sha '{bad_sha}' to be rejected"
            );
        }
    }

    #[test]
    fn actionable_unresolved_threads_exclude_resolved_and_author_replied() {
        let make_comment = |id: &str, author: &str| PrReviewThreadComment {
            id: id.to_string(),
            database_id: None,
            commit_id: None,
            author: author.to_string(),
            author_association: AuthorAssociation::Member,
            body: "comment".to_string(),
            created_at: None,
        };
        let threads = vec![
            // Resolved thread -> excluded
            PrReviewThread {
                id: "PRRT_resolved".to_string(),
                is_resolved: true,
                is_outdated: false,
                start_line: None,
                diff_side: None,
                start_diff_side: None,
                path: Some("src/lib.rs".to_string()),
                line: Some(1),
                comments: vec![make_comment("c1", "fabrica-beatriz[bot]")],
            },
            // Unresolved thread where reviewer spoke last -> actionable
            PrReviewThread {
                id: "PRRT_reviewer_last".to_string(),
                is_resolved: false,
                is_outdated: false,
                start_line: None,
                diff_side: None,
                start_diff_side: None,
                path: Some("src/lib.rs".to_string()),
                line: Some(2),
                comments: vec![
                    make_comment("c2", "fabrica-beatriz[bot]"),
                    make_comment("c3", "fabrica-alejandro[bot]"),
                    make_comment("c4", "fabrica-beatriz[bot]"),
                ],
            },
            // Unresolved thread where PR author replied last (exact [bot] login, case-insensitive) -> excluded
            PrReviewThread {
                id: "PRRT_author_bot_last".to_string(),
                is_resolved: false,
                is_outdated: false,
                start_line: None,
                diff_side: None,
                start_diff_side: None,
                path: Some("src/lib.rs".to_string()),
                line: Some(3),
                comments: vec![
                    make_comment("c5", "fabrica-beatriz[bot]"),
                    make_comment("c6", "Fabrica-Alejandro[BOT]"),
                ],
            },
            // Unresolved thread where a human user shares the bot's bare slug -> distinct account, remains actionable
            PrReviewThread {
                id: "PRRT_human_same_slug_last".to_string(),
                is_resolved: false,
                is_outdated: false,
                start_line: None,
                diff_side: None,
                start_diff_side: None,
                path: Some("src/lib.rs".to_string()),
                line: Some(4),
                comments: vec![
                    make_comment("c7", "fabrica-beatriz[bot]"),
                    make_comment("c8", "fabrica-alejandro"),
                ],
            },
            // Unresolved thread with no comments -> actionable fallback
            PrReviewThread {
                id: "PRRT_empty".to_string(),
                is_resolved: false,
                is_outdated: false,
                start_line: None,
                diff_side: None,
                start_diff_side: None,
                path: Some("src/lib.rs".to_string()),
                line: Some(5),
                comments: vec![],
            },
        ];

        let actionable = actionable_unresolved_review_threads("fabrica-alejandro[bot]", &threads);
        let ids: Vec<&str> = actionable.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "PRRT_reviewer_last",
                "PRRT_human_same_slug_last",
                "PRRT_empty"
            ]
        );
    }

    #[test]
    fn format_sync_comment_uses_configured_default_branch() {
        let marker = "<!-- fabrica:attempt:test -->";
        let clean = format_sync_comment(None, "master", true, marker);
        assert!(clean.contains("`origin/master`"));
        assert!(!clean.contains("`origin/main`"));

        let fallback = format_sync_comment(None, "   ", false, marker);
        assert!(fallback.contains("Skipped local checks"));
        assert!(fallback.contains("`origin/main`"));

        let resolved = ConflictResolutionOutput {
            schema_version: 1,
            stage: crate::stage::Stage::ConflictResolution,
            summary: "Resolved Cargo.toml conflict".to_string(),
            status: crate::output::ConflictResolutionStatus::Resolved,
            resolved_files: vec![crate::output::ResolvedFile {
                path: "Cargo.toml".to_string(),
                resolution_summary: "Kept both entries".to_string(),
            }],
            tests_run: vec![],
            pr_title: Some("   ".to_string()),
            pr_summary_bullets: Some(vec!["Keep both dependencies".to_string()]),
            blocking_reason: None,
        };
        let conflict_comment = format_sync_comment(Some(&resolved), "trunk", true, marker);
        assert!(conflict_comment.contains("`origin/trunk`"));
        assert!(conflict_comment.contains("### Resolved Conflicts"));
        assert!(conflict_comment.contains("- **PR metadata updated:** summary\n"));
        assert!(conflict_comment.trim_end().ends_with(marker));
    }

    #[test]
    fn format_feedback_summary_comment_notes_pr_metadata_updates() {
        let fb = FeedbackOutput {
            schema_version: 1,
            stage: crate::stage::Stage::Feedback,
            summary: "Updated PR title and summary.".to_string(),
            status: crate::output::FeedbackStatus::Addressed,
            dispositions: vec![],
            commits_created: false,
            pr_title: Some("feat(adr): add ADR 0014".to_string()),
            pr_summary_bullets: Some(vec!["Add visual review spec".to_string()]),
            blocking_reason: None,
        };
        let comment = format_feedback_summary_comment(&fb, 2, &[], "<!-- fabrica:attempt -->");
        assert!(comment.contains("- **PR metadata updated:** title, summary"));
        assert!(comment.contains("<!-- fabrica:attempt -->"));
    }

    #[test]
    fn are_changes_requested_already_addressed_evaluates_feedback_markers_and_edge_cases() {
        let sha_1 = "1".repeat(40);
        let sha_2 = "2".repeat(40);
        let sha_3 = "3".repeat(40);
        let ts = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);

        let rev_a = PrReview {
            id: 101,
            author: "human-alice".to_string(),
            author_association: AuthorAssociation::Owner,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(sha_1.clone()),
            body: "Fix edge case".to_string(),
            submitted_at: Some(ts("2026-12-10T11:00:00Z")),
        };
        let rev_b_after = PrReview {
            id: 102,
            author: "human-bob".to_string(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(sha_2.clone()),
            body: "One more thing".to_string(),
            submitted_at: Some(ts("2026-12-10T11:10:00Z")),
        };
        let rev_exact = PrReview {
            id: 103,
            author: "human-carol".to_string(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(sha_1.clone()),
            body: "Exact timestamp race".to_string(),
            submitted_at: Some(ts("2026-12-10T11:05:00Z")),
        };
        let rev_no_ts = PrReview {
            id: 104,
            author: "human-dan".to_string(),
            author_association: AuthorAssociation::Member,
            state: "CHANGES_REQUESTED".to_string(),
            commit_id: Some(sha_1.clone()),
            body: "Missing timestamp".to_string(),
            submitted_at: None,
        };

        let comments_with_feedback_and_ci_fix = vec![
            // Feedback marker on sha_2 after rev_a (even though current head later moved to sha_3)
            PrConversationComment {
                id: "c1".to_string(),
                author_login: "agent-alpha[bot]".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Contributor,
                created_at: ts("2026-12-10T11:05:00Z"),
                body: format!(
                    "Addressed.\n<!-- fabrica:attempt v=1 type=feedback count=1 head={sha_2} from={sha_1} agent=agent-alpha[bot] -->"
                ),
            },
            // Subsequent Stage 5b ci_fix marker on sha_3
            PrConversationComment {
                id: "c2".to_string(),
                author_login: "agent-alpha[bot]".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Contributor,
                created_at: ts("2026-12-10T11:12:00Z"),
                body: format!(
                    "Fixed CI.\n<!-- fabrica:attempt v=1 type=ci_fix count=1 head={sha_3} from={sha_2} agent=agent-alpha[bot] -->"
                ),
            },
            // Spoofed feedback marker by non-author after rev_b_after -> ignored
            PrConversationComment {
                id: "c3".to_string(),
                author_login: "human-bob".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Member,
                created_at: ts("2026-12-10T11:15:00Z"),
                body: format!("<!-- fabrica:attempt v=1 type=feedback count=2 head={sha_3} -->"),
            },
        ];

        let policy = TrustedActorPolicy::new("agent-alpha[bot]", Vec::<String>::new());
        let untrusted_policy = TrustedActorPolicy::new("agent-other[bot]", Vec::<String>::new());

        // Empty active_changes_requested fails closed (false).
        assert!(!are_changes_requested_already_addressed(
            "agent-alpha[bot]",
            &[],
            &comments_with_feedback_and_ci_fix,
            None,
            &policy,
        ));

        // rev_a (11:00) < feedback comment (11:05) -> true (even with later ci_fix on sha_3).
        assert!(are_changes_requested_already_addressed(
            "agent-alpha[bot]",
            &[&rev_a],
            &comments_with_feedback_and_ci_fix,
            None,
            &policy,
        ));

        // Untrusted PR author's feedback marker must NOT classify changes as already addressed.
        assert!(!are_changes_requested_already_addressed(
            "agent-alpha[bot]",
            &[&rev_a],
            &comments_with_feedback_and_ci_fix,
            None,
            &untrusted_policy,
        ));

        // rev_b_after (11:10) arrived AFTER feedback (11:05); only ci_fix (11:12) and spoofed c3 follow -> false.
        assert!(!are_changes_requested_already_addressed(
            "agent-alpha[bot]",
            &[&rev_a, &rev_b_after],
            &comments_with_feedback_and_ci_fix,
            None,
            &policy,
        ));

        // Strict `>`: equal timestamp (11:05 == 11:05) -> false.
        assert!(!are_changes_requested_already_addressed(
            "agent-alpha[bot]",
            &[&rev_exact],
            &comments_with_feedback_and_ci_fix,
            None,
            &policy,
        ));

        // Missing submitted_at fails closed -> false.
        assert!(!are_changes_requested_already_addressed(
            "agent-alpha[bot]",
            &[&rev_no_ts],
            &comments_with_feedback_and_ci_fix,
            None,
            &policy,
        ));

        // Reset window at 11:06 excludes feedback comment at 11:05 -> false.
        assert!(!are_changes_requested_already_addressed(
            "agent-alpha[bot]",
            &[&rev_a],
            &comments_with_feedback_and_ci_fix,
            Some(ts("2026-12-10T11:06:00Z")),
            &policy,
        ));

        // Reset window at 11:04 keeps feedback comment at 11:05 -> true.
        assert!(are_changes_requested_already_addressed(
            "agent-alpha[bot]",
            &[&rev_a],
            &comments_with_feedback_and_ci_fix,
            Some(ts("2026-12-10T11:04:00Z")),
            &policy,
        ));

        // Only ci_fix/sync comments with no feedback marker -> false.
        assert!(!are_changes_requested_already_addressed(
            "agent-alpha[bot]",
            &[&rev_a],
            &comments_with_feedback_and_ci_fix[1..2],
            None,
            &policy,
        ));
    }

    #[test]
    fn build_review_body_entries_orders_chronologically_and_skips_empty_bodies() {
        let t1 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 5, 0).unwrap();
        let t3 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 10, 0).unwrap();

        let reviews = vec![
            PrReview {
                id: 30,
                author: "agent-peer".to_string(),
                author_association: AuthorAssociation::Member,
                state: "approved".to_string(),
                commit_id: Some(SHA_2.to_string()),
                body: "LGTM\n\n## Non-blocking notes\n\n- Extract helper.".to_string(),
                submitted_at: Some(t3),
            },
            PrReview {
                id: 10,
                author: "agent-peer".to_string(),
                author_association: AuthorAssociation::Member,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(SHA_1.to_string()),
                body: "  ## Findings\n\n- **[blocking]** `src/lib.rs:5`: Fix bug.  ".to_string(),
                submitted_at: Some(t1),
            },
            PrReview {
                id: 20,
                author: "human-reviewer".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "COMMENTED".to_string(),
                commit_id: Some(SHA_1.to_string()),
                body: "Human convention note.".to_string(),
                submitted_at: Some(t2),
            },
            PrReview {
                id: 21,
                author: "agent-empty".to_string(),
                author_association: AuthorAssociation::Member,
                state: "APPROVED".to_string(),
                commit_id: Some(SHA_2.to_string()),
                body: "   \n\t\r\n ".to_string(),
                submitted_at: Some(t2),
            },
            PrReview {
                id: 22,
                author: "agent-blank".to_string(),
                author_association: AuthorAssociation::Member,
                state: "COMMENTED".to_string(),
                commit_id: Some(SHA_2.to_string()),
                body: String::new(),
                submitted_at: Some(t2),
            },
        ];

        let entries = build_review_body_entries(&reviews, true);
        let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["review:10", "review:20", "review:30"]);
        assert!(entries.iter().all(|e| e.resolved));
        assert!(
            entries[0]
                .body
                .starts_with("Review `review:10` by @agent-peer (CHANGES_REQUESTED):\n")
        );
        assert!(
            entries[1]
                .body
                .starts_with("Review `review:20` by @human-reviewer (COMMENTED):\n")
        );
        assert!(
            entries[2]
                .body
                .starts_with("Review `review:30` by @agent-peer (APPROVED):\n")
        );
        assert!(entries[2].body.contains("## Non-blocking notes"));
    }

    #[test]
    fn build_stage7_followup_review_entries_appends_non_empty_review_bodies() {
        let t1 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 5, 0).unwrap();

        let threads = vec![PrReviewThread {
            id: "PRRT_1".to_string(),
            is_resolved: true,
            is_outdated: false,
            start_line: None,
            diff_side: None,
            start_diff_side: None,
            path: Some("src/lib.rs".to_string()),
            line: Some(12),
            comments: vec![PrReviewThreadComment {
                id: "PRRC_1".to_string(),
                database_id: Some(1),
                commit_id: None,
                author: "agent-peer".to_string(),
                author_association: AuthorAssociation::Member,
                body: "Inline note".to_string(),
                created_at: Some(t1),
            }],
        }];
        let pr_comments = vec![PrConversationComment {
            id: "c1".to_string(),
            author_login: "agent-author".to_string(),
            author_user_type: None,
            author_association: AuthorAssociation::Member,
            created_at: t1,
            body: "Synced branch.".to_string(),
        }];
        let reviews = vec![
            PrReview {
                id: 401,
                author: "agent-peer".to_string(),
                author_association: AuthorAssociation::Member,
                state: "APPROVED".to_string(),
                commit_id: Some(SHA_2.to_string()),
                body: "Approved.\n\n## Non-blocking notes\n\n- Follow up on docs.".to_string(),
                submitted_at: Some(t2),
            },
            PrReview {
                id: 402,
                author: "human-alice".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "COMMENTED".to_string(),
                commit_id: Some(SHA_2.to_string()),
                body: "   ".to_string(),
                submitted_at: Some(t2),
            },
        ];

        let entries = build_stage7_followup_review_entries(&threads, &reviews, &pr_comments);
        let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["PRRT_1", "pr-comment:c1", "review:401"]);
        assert!(entries[2].body.contains("## Non-blocking notes"));
        assert!(entries[2].body.contains("Follow up on docs."));
    }

    #[test]
    fn stage5a_prior_review_history_orders_by_latest_activity_then_id() {
        let when = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap();
        let review = |id, submitted_at| PrReview {
            id,
            author: "peer".into(),
            author_association: AuthorAssociation::Member,
            state: "COMMENTED".into(),
            commit_id: None,
            body: "Earlier review".into(),
            submitted_at,
        };
        let reviews = [
            review(3, None),
            review(2, Some(when)),
            review(1, Some(when)),
            review(4, Some(when + chrono::Duration::minutes(1))),
        ];
        let history = build_stage5a_prior_review_history(
            "author",
            &[],
            &reviews,
            &[],
            &[],
            &TrustedActorPolicy::new("author", Vec::<String>::new()),
        );
        assert_eq!(
            history.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["review:4", "review:1", "review:2", "review:3"]
        );
    }

    #[test]
    fn build_stage4_review_context_entries_includes_reviews_and_author_feedback_excluding_claims() {
        let t1 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 5, 0).unwrap();
        let t3 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 10, 0).unwrap();
        let t4 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 15, 0).unwrap();

        let threads = vec![PrReviewThread {
            id: "PRRT_1".to_string(),
            is_resolved: true,
            is_outdated: false,
            start_line: None,
            diff_side: None,
            start_diff_side: None,
            path: Some("src/lib.rs".to_string()),
            line: Some(7),
            comments: vec![PrReviewThreadComment {
                id: "PRRC_1".to_string(),
                database_id: Some(1),
                commit_id: None,
                author: "agent-peer".to_string(),
                author_association: AuthorAssociation::Member,
                body: "Prior inline comment.".to_string(),
                created_at: Some(t1),
            }],
        }];
        let reviews = vec![
            // Superseded CHANGES_REQUESTED by peer-1 -> included with resolved: true
            PrReview {
                id: 501,
                author: "agent-peer-1".to_string(),
                author_association: AuthorAssociation::Member,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(SHA_1.to_string()),
                body: "Round 1 issue".to_string(),
                submitted_at: Some(t1),
            },
            // Newer APPROVED by peer-1 -> included with resolved: true
            PrReview {
                id: 502,
                author: "agent-peer-1".to_string(),
                author_association: AuthorAssociation::Member,
                state: "APPROVED".to_string(),
                commit_id: Some(SHA_2.to_string()),
                body: "Round 2 approved".to_string(),
                submitted_at: Some(t2),
            },
            // Active CHANGES_REQUESTED by peer-2 -> included with resolved: false
            PrReview {
                id: 503,
                author: "agent-peer-2".to_string(),
                author_association: AuthorAssociation::Member,
                state: "CHANGES_REQUESTED".to_string(),
                commit_id: Some(SHA_1.to_string()),
                body: "## Findings\n\n- **[blocking]** `src/x.rs:3`: Fix panic.".to_string(),
                submitted_at: Some(t2),
            },
            // Whitespace-only review -> skipped
            PrReview {
                id: 504,
                author: "human-bob".to_string(),
                author_association: AuthorAssociation::Owner,
                state: "COMMENTED".to_string(),
                commit_id: Some(SHA_1.to_string()),
                body: "\n\t".to_string(),
                submitted_at: Some(t2),
            },
        ];
        let pr_comments = vec![
            // Internal review-claim marker by peer -> excluded
            PrConversationComment {
                id: "c_claim".to_string(),
                author_login: "agent-peer-2".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Member,
                created_at: t1,
                body: format!(
                    "<!-- fabrica:review-claim v=1 agent=agent-peer-2 sha={SHA_1} state=claimed -->"
                ),
            },
            // Author comment with BOTH review-claim and feedback marker -> excluded
            PrConversationComment {
                id: "c_mixed_claim".to_string(),
                author_login: "agent-author".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Member,
                created_at: t2,
                body: format!(
                    "<!-- fabrica:review-claim v=1 agent=agent-author sha={SHA_2} state=claimed -->\n<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_2} -->"
                ),
            },
            // Author Stage 5a feedback summary (out of order by timestamp) -> included
            PrConversationComment {
                id: "c_fb_2".to_string(),
                author_login: "Agent-Author".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Member,
                created_at: t4,
                body: format!(
                    "## Review Feedback Addressed (Round 2)\n\n- `review:503`: **Implemented**\n\n<!-- fabrica:attempt v=1 type=feedback count=2 head={SHA_2} -->"
                ),
            },
            PrConversationComment {
                id: "c_fb_1".to_string(),
                author_login: "agent-author".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Member,
                created_at: t3,
                body: format!(
                    "## Review Feedback Addressed (Round 1)\n\n- `review:501`: **Implemented**\n\n<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_1} -->"
                ),
            },
            // Author ci_fix comment -> excluded
            PrConversationComment {
                id: "c_cifix".to_string(),
                author_login: "agent-author".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Member,
                created_at: t3,
                body: format!(
                    "## CI Fix Applied\n\n<!-- fabrica:attempt v=1 type=ci_fix count=1 head={SHA_2} -->"
                ),
            },
            // Author comment with fenced feedback marker only -> excluded
            PrConversationComment {
                id: "c_fenced".to_string(),
                author_login: "agent-author".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::Member,
                created_at: t3,
                body: format!(
                    "Example:\n```\n<!-- fabrica:attempt v=1 type=feedback count=1 head={SHA_2} -->\n```"
                ),
            },
            // Non-author spoofed feedback marker -> excluded
            PrConversationComment {
                id: "c_spoof".to_string(),
                author_login: "other-user".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::None,
                created_at: t4,
                body: format!(
                    "Spoofed\n\n<!-- fabrica:attempt v=1 type=feedback count=3 head={SHA_2} -->"
                ),
            },
        ];

        let policy = TrustedActorPolicy::new("agent-reviewer", ["agent-author"]);
        let entries = build_stage4_review_context_entries(
            "agent-author",
            &threads,
            &reviews,
            &pr_comments,
            &policy,
        );
        let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "PRRT_1",
                "review:501",
                "review:502",
                "review:503",
                "pr-comment:c_fb_1",
                "pr-comment:c_fb_2",
            ]
        );
        // Untrusted PR author's feedback comments must NOT enter Stage 4 review context.
        let untrusted_policy = TrustedActorPolicy::new("agent-reviewer", Vec::<String>::new());
        let untrusted_entries = build_stage4_review_context_entries(
            "agent-author",
            &threads,
            &reviews,
            &pr_comments,
            &untrusted_policy,
        );
        let untrusted_ids: Vec<&str> = untrusted_entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            untrusted_ids,
            vec!["PRRT_1", "review:501", "review:502", "review:503"]
        );
        // Active CHANGES_REQUESTED review:503 is unresolved; superseded review:501 and review:502 are resolved.
        assert!(entries[1].resolved);
        assert!(entries[2].resolved);
        assert!(!entries[3].resolved);
        assert!(entries[4].body.contains("`review:501`"));
        assert!(entries[5].body.contains("`review:503`"));
    }

    fn detail_with_mergeability(
        mergeable: Option<bool>,
        mergeable_state: Option<&str>,
    ) -> AgentPullRequestDetail {
        AgentPullRequestDetail {
            base_sha: "b".repeat(40),
            pr: AgentPullRequest {
                number: 411,
                closing_issues: None,
                node_id: None,
                is_draft: false,
                title: "chore(config): update config".to_string(),
                body: "Closes #408".to_string(),
                state: "open".to_string(),
                head_ref: "issue/408-config".to_string(),
                head_sha: SHA_1.to_string(),
                base_ref: "main".to_string(),
                author: Some("agent-alpha".to_string()),
                author_user_type: None,
                is_fork: false,
                labels: vec![],
                assignees: vec![],
            },
            mergeable,
            mergeable_state: mergeable_state.map(ToString::to_string),
            review_decision: Some("APPROVED".to_string()),
            head_pusher: None,
            created_at: None,
        }
    }

    #[test]
    fn authored_discovery_requires_the_resolved_default_branch() {
        let mut pr = detail_with_mergeability(None, None).pr;
        let ci = summarize_check_runs(&[check("ci", "completed", Some("success"), 1)]);
        let decide = |pr: &AgentPullRequest| {
            evaluate_authored_pr(pr, "agent-alpha", "trunk", SHA_1, &ci, true, true)
        };
        let held = AuthoredPrDecision::Hold(AuthoredPrHold::WrongBaseBranch);
        assert_eq!(decide(&pr), held);
        pr.is_draft = true;
        pr.labels.push("needs-review".into());
        assert!(!is_draft_promotion_candidate(&pr, "agent-alpha", "trunk"));
        assert_eq!(decide(&pr), held);
        pr.base_ref = "trunk".into();
        assert_eq!(decide(&pr), AuthoredPrDecision::EligibleForPromotion);
    }

    #[test]
    fn authored_discovery_distinguishes_waits_from_foreground_rework() {
        use AuthoredPrDecision::{Foreground, WaitForCi, WaitForPeer};

        let mut pr = detail_with_mergeability(None, None).pr;
        let build = check("build", "in_progress", None, 1);
        let pending = summarize_check_runs(std::slice::from_ref(&build));
        let mixed = summarize_check_runs(&[build, check("lint", "completed", Some("failure"), 2)]);
        let decide = |pr: &AgentPullRequest, ci: &CiChecksSummary, wait| {
            evaluate_authored_pr(pr, "agent-alpha", "main", SHA_1, ci, false, wait)
        };
        assert_eq!(
            decide(&pr, &pending, true),
            Foreground(ForegroundReason::OffReviewQueue)
        );
        pr.labels.push("needs-review".into());
        assert_eq!(decide(&pr, &summarize_check_runs(&[]), true), WaitForCi);
        assert_eq!(decide(&pr, &pending, true), WaitForCi);
        assert_eq!(decide(&pr, &pending, false), WaitForPeer);
        pr.is_draft = true;
        assert_eq!(
            decide(&pr, &mixed, true),
            Foreground(ForegroundReason::CiFailure)
        );
    }

    #[test]
    fn authored_discovery_rechecks_draft_eligibility_on_the_checked_head() {
        use AuthoredPrDecision::{EligibleForPromotion, Hold, WaitForCi, WaitForPeer};

        let mut pr = detail_with_mergeability(None, None).pr;
        pr.is_draft = true;
        pr.labels.push("Needs-Review".into());
        let green = summarize_check_runs(&[check("ci", "completed", Some("success"), 1)]);
        let decide = |pr: &AgentPullRequest, enabled| {
            evaluate_authored_pr(pr, "AGENT-ALPHA", "main", SHA_1, &green, enabled, false)
        };
        assert_eq!(decide(&pr, true), EligibleForPromotion);
        assert_eq!(
            decide(&pr, false),
            Hold(AuthoredPrHold::DraftLifecycleDisabled)
        );
        let pending = summarize_check_runs(&[check("ci", "in_progress", None, 1)]);
        assert_eq!(
            evaluate_authored_pr(&pr, "agent-alpha", "main", SHA_1, &pending, true, false),
            WaitForCi
        );
        pr.is_draft = false;
        assert_eq!(decide(&pr, true), WaitForPeer);
        pr.is_draft = true;
        pr.head_sha = SHA_2.into();
        assert_eq!(decide(&pr, true), Hold(AuthoredPrHold::StaleHead));
        pr.head_sha = SHA_1.into();
        pr.labels.push("Needs-Human".into());
        assert_eq!(decide(&pr, true), Hold(AuthoredPrHold::NeedsHuman));
        pr.labels.pop();
        pr.author = None;
        assert_eq!(decide(&pr, true), Hold(AuthoredPrHold::NotAuthor));
    }

    #[test]
    fn peer_discovery_requires_a_current_queued_peer_and_respects_ci_opt_out() {
        let mut pr = detail_with_mergeability(None, None).pr;
        pr.labels.push("needs-review".into());
        let current = |pr: &AgentPullRequest| is_current_peer_pr_candidate(pr, "agent-beta", SHA_1);
        assert!(current(&pr));
        assert!(!is_current_peer_pr_candidate(&pr, "agent-alpha", SHA_1));
        assert!(!is_current_peer_pr_candidate(&pr, "agent-beta", SHA_2));
        assert!(!review_ci_ready(&summarize_check_runs(&[]), true));
        let failed = summarize_check_runs(&[check("ci", "completed", Some("failure"), 1)]);
        assert!(!review_ci_ready(&failed, true));
        assert!(review_ci_ready(&failed, false));
        pr.is_draft = true;
        assert!(!current(&pr));
    }

    #[test]
    fn draft_pr_selection_keeps_needs_review_authoritative_for_peers_and_authors() {
        let mut pr = detail_with_mergeability(None, None).pr;
        pr.assignees.push("agent-beta".into());
        let passed = summarize_check_runs(&[check("ci", "completed", Some("success"), 1)]);
        let promote = |pr: &AgentPullRequest| {
            should_promote_draft_pr_in_tier1c(pr, "AGENT-ALPHA", "main", &passed, true)
        };
        for (labels, queued) in [
            (vec![], false),
            (vec!["Needs-Review".into()], true),
            (vec!["needs-review".into(), "Needs-Human".into()], false),
        ] {
            pr.labels = labels;
            pr.is_draft = false;
            assert_eq!(is_peer_pr_candidate_for_tier2(&pr, "agent-beta"), queued);
            assert_eq!(is_interrupted_peer_review(&pr, "agent-beta"), queued);
            assert!(!promote(&pr));
            pr.is_draft = true;
            assert!(!is_peer_pr_candidate_for_tier2(&pr, "agent-beta"));
            assert!(!is_interrupted_peer_review(&pr, "agent-beta"));
            assert_eq!(promote(&pr), queued);
        }
    }

    #[test]
    fn draft_promotion_requires_author_open_pr_enabled_lifecycle_and_passing_ci() {
        let mut pr = detail_with_mergeability(None, None).pr;
        pr.is_draft = true;
        pr.labels.push("needs-review".into());
        let promote = |pr: &AgentPullRequest, login, checks: &[CheckRunInfo], enabled| {
            should_promote_draft_pr_in_tier1c(
                pr,
                login,
                "main",
                &summarize_check_runs(checks),
                enabled,
            )
        };
        let author = "agent-alpha";
        assert!(!promote(&pr, author, &[], true));
        assert!(!promote(&pr, "agent-beta", &[], true));
        assert!(!promote(&pr, author, &[], false));
        for ci in [
            check("ci", "in_progress", None, 1),
            check("ci", "completed", Some("failure"), 2),
        ] {
            assert!(!promote(&pr, author, &[ci], true));
        }
        pr.state = "closed".into();
        assert!(!promote(&pr, author, &[], true));
    }

    #[test]
    fn needs_stage5c_sync_skips_ancestry_only_sync_unless_stage6b_rejected_the_head() {
        for state in [Some("clean"), Some("unstable")] {
            let clean = detail_with_mergeability(Some(true), state);
            assert!(!is_pr_github_behind_or_conflicted(&clean));
            assert!(is_ancestry_only_stage5c_sync(&clean, false, false));
            assert!(!is_ancestry_only_stage5c_sync(&clean, false, true));
            assert!(!needs_stage5c_sync(&clean, false, false));
            assert!(needs_stage5c_sync(&clean, false, true));
            // When origin/<default> is already an ancestor and GitHub is clean, do not enter Stage 5c.
            assert!(!needs_stage5c_sync(&clean, true, false));
            assert!(!needs_stage5c_sync(&clean, true, true));
        }
    }

    #[test]
    fn needs_stage5c_sync_uses_ancestry_for_unknown_mergeability() {
        for (mergeable, state) in [
            (None, None),
            (None, Some("clean")),
            (None, Some("unknown")),
            (Some(true), None),
            (Some(true), Some(" ")),
            (Some(true), Some("unrecognized")),
            (Some(true), Some(" UNKNOWN ")),
        ] {
            let detail = detail_with_mergeability(mergeable, state);
            assert!(!is_ancestry_only_stage5c_sync(&detail, false, false));
            assert!(needs_stage5c_sync(&detail, false, false));
            assert!(!needs_stage5c_sync(&detail, true, false));
            assert!(!needs_stage5c_sync(&detail, true, true));
        }
    }

    #[test]
    fn stage5c_selects_only_required_updates_and_respects_queue_admission() {
        use Stage5cRequirement::{BeforeQueueAdmission, DirectBaseRejected, Normal};
        use Stage5cSync::{Exhausted, Local, ServerFirst, Skip};

        let mut cfg = FabricaConfig::default();
        cfg.merge.update_branch = BranchUpdatePolicy::ServerFirst;
        cfg.checks.local_command = None;
        let mut pr = detail_with_mergeability(Some(true), Some("clean"));
        pr.pr.base_ref = "trunk".into();
        let plan =
            |pr: &AgentPullRequestDetail, cfg: &FabricaConfig, required, ancestor, attempts| {
                let target = Stage5cTarget {
                    sha: SHA_2.into(),
                    is_ancestor: ancestor,
                };
                plan_stage5c_sync(pr, &target, required, cfg, attempts)
            };
        let limit = cfg.limits.max_sync_attempts;
        assert_eq!(plan(&pr, &cfg, Normal, false, limit), Skip);
        assert_eq!(plan(&pr, &cfg, DirectBaseRejected, false, 0), ServerFirst);
        assert_eq!(plan(&pr, &cfg, DirectBaseRejected, true, 0), Skip);
        pr.mergeable_state = Some("behind".into());
        assert_eq!(plan(&pr, &cfg, Normal, false, 0), ServerFirst);
        assert_eq!(plan(&pr, &cfg, Normal, true, 0), Local);
        assert_eq!(plan(&pr, &cfg, Normal, false, limit), Exhausted);
        cfg.merge.mode = MergeMode::MergeQueue;
        assert_eq!(plan(&pr, &cfg, Normal, false, limit), Skip);
        assert_eq!(plan(&pr, &cfg, BeforeQueueAdmission, false, 0), ServerFirst);
        pr.mergeable = None;
        assert_eq!(plan(&pr, &cfg, Normal, false, 0), Local);
        pr.mergeable = Some(false);
        assert_eq!(plan(&pr, &cfg, Normal, false, 0), Local);
        assert_eq!(plan(&pr, &cfg, Normal, false, limit), Exhausted);
        pr.mergeable = Some(true);
        for state in [Some("dirty"), Some("conflicting"), Some("unknown"), None] {
            pr.mergeable_state = state.map(str::to_owned);
            assert_eq!(plan(&pr, &cfg, Normal, false, 0), Local);
        }
    }

    #[test]
    fn stage5c_server_first_never_bypasses_pre_push_obligations() {
        let pr = detail_with_mergeability(Some(true), Some("behind"));
        let target = Stage5cTarget {
            sha: SHA_2.into(),
            is_ancestor: false,
        };
        let plan = |cfg: &FabricaConfig| {
            plan_stage5c_sync(&pr, &target, Stage5cRequirement::Normal, cfg, 0)
        };
        let mut cfg = FabricaConfig::default();
        cfg.merge.update_branch = BranchUpdatePolicy::ServerFirst;
        assert_eq!(plan(&cfg), Stage5cSync::Local);
        cfg.checks.local_command = None;
        cfg.checks.github_check_runs.mode = GitHubCheckRunsMode::Enforce;
        assert_eq!(plan(&cfg), Stage5cSync::Local);
        cfg.checks.github_check_runs.mode = GitHubCheckRunsMode::Auto;
        for mode in [TestValidityMode::Advisory, TestValidityMode::Enforce] {
            cfg.checks.test_validity.mode = mode;
            assert_eq!(plan(&cfg), Stage5cSync::Local);
        }
        cfg.checks.test_validity.mode = TestValidityMode::Off;
        assert_eq!(plan(&cfg), Stage5cSync::ServerFirst);
        cfg.merge.update_branch = BranchUpdatePolicy::Local;
        assert_eq!(plan(&cfg), Stage5cSync::Local);
    }

    #[test]
    fn needs_stage5c_sync_always_syncs_when_github_reports_behind_dirty_or_conflicting() {
        for (mergeable, state) in [
            (Some(true), Some("behind")),
            (Some(true), Some("BEHIND")),
            (Some(true), Some("dirty")),
            (Some(true), Some("conflicting")),
            (Some(false), Some("clean")),
            (Some(false), None),
        ] {
            let detail = detail_with_mergeability(mergeable, state);
            assert!(
                is_pr_github_behind_or_conflicted(&detail),
                "expected GitHub behind/conflicted for mergeable={mergeable:?}, state={state:?}"
            );
            assert!(
                !is_ancestry_only_stage5c_sync(&detail, false, false),
                "GitHub behind/conflicted must not be treated as ancestry-only"
            );
            assert!(
                needs_stage5c_sync(&detail, false, false),
                "GitHub behind/conflicted must sync"
            );
            assert!(
                needs_stage5c_sync(&detail, true, false),
                "GitHub behind/conflicted must sync even when local ancestry claims up-to-date"
            );
        }
    }

    #[test]
    fn evaluate_active_review_claims_enforces_trusted_pool_standalone_line_and_role_checks() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 11, 10, 0, 0).unwrap();
        let t_now = Utc.with_ymd_and_hms(2026, 12, 11, 10, 5, 0).unwrap();
        let timeout = Duration::from_mins(15);

        let claim = |agent: &str| {
            ReviewClaimMarker {
                agent: agent.to_string(),
                sha: SHA_1.to_string(),
                state: ReviewClaimState::Claimed,
            }
            .format_comment_line()
            .unwrap()
        };

        let comments = vec![
            // Untrusted `[bot]` NOT in `agents.trusted_logins` -> rejected (`UntrustedAuthor`)
            PrConversationComment {
                id: "c-rogue-bot".to_string(),
                author_login: "rogue-bot[bot]".to_string(),
                author_user_type: Some(crate::marker::ActorUserType::Bot),
                author_association: AuthorAssociation::Contributor,
                created_at: t0,
                body: claim("rogue-bot[bot]"),
            },
            // External user without write permission -> rejected (`UntrustedAuthor`)
            PrConversationComment {
                id: "c-outsider".to_string(),
                author_login: "outsider-human".to_string(),
                author_user_type: Some(crate::marker::ActorUserType::User),
                author_association: AuthorAssociation::None,
                created_at: t0 + chrono::Duration::seconds(5),
                body: claim("outsider-human"),
            },
            // PR author attempting to self-claim -> rejected (`UntrustedAuthor`)
            PrConversationComment {
                id: "c-self-author".to_string(),
                author_login: "fabrica-alejandro[bot]".to_string(),
                author_user_type: Some(crate::marker::ActorUserType::Bot),
                author_association: AuthorAssociation::Contributor,
                created_at: t0 + chrono::Duration::seconds(10),
                body: claim("fabrica-alejandro[bot]"),
            },
            // Trusted peer spoofing another peer's `agent=` -> rejected (`UntrustedAuthor`)
            PrConversationComment {
                id: "c-spoof-agent".to_string(),
                author_login: "fabrica-carlos[bot]".to_string(),
                author_user_type: Some(crate::marker::ActorUserType::Bot),
                author_association: AuthorAssociation::Contributor,
                created_at: t0 + chrono::Duration::seconds(15),
                body: claim("fabrica-beatriz[bot]"),
            },
            // Inline mid-line prose + blockquote + multi-line comment -> ignored cleanly
            PrConversationComment {
                id: "c-non-standalone".to_string(),
                author_login: "fabrica-carlos[bot]".to_string(),
                author_user_type: Some(crate::marker::ActorUserType::Bot),
                author_association: AuthorAssociation::Contributor,
                created_at: t0 + chrono::Duration::seconds(20),
                body: format!(
                    "Please see {} here\n> {}\n<!-- multi\n{}\n-->",
                    claim("fabrica-carlos[bot]"),
                    claim("fabrica-carlos[bot]"),
                    claim("fabrica-carlos[bot]")
                ),
            },
            // Missing `v=1` -> rejected (`MissingRequiredField`)
            PrConversationComment {
                id: "c-no-version".to_string(),
                author_login: "fabrica-carlos[bot]".to_string(),
                author_user_type: Some(crate::marker::ActorUserType::Bot),
                author_association: AuthorAssociation::Contributor,
                created_at: t0 + chrono::Duration::seconds(25),
                body: format!(
                    "<!-- fabrica:review-claim agent=fabrica-carlos[bot] sha={SHA_1} state=claimed -->"
                ),
            },
            // Legitimate trusted `[bot]` pool peer claim -> accepted
            PrConversationComment {
                id: "c-beatriz-ok".to_string(),
                author_login: "fabrica-beatriz[bot]".to_string(),
                author_user_type: Some(crate::marker::ActorUserType::Bot),
                author_association: AuthorAssociation::Contributor,
                created_at: t0 + chrono::Duration::seconds(30),
                body: claim("fabrica-beatriz[bot]"),
            },
            // Legitimate explicit non-bot `User` peer with live write permission -> accepted
            PrConversationComment {
                id: "c-user-write-ok".to_string(),
                author_login: "gh-token-reviewer".to_string(),
                author_user_type: Some(crate::marker::ActorUserType::User),
                author_association: AuthorAssociation::Member,
                created_at: t0 + chrono::Duration::seconds(35),
                body: claim("gh-token-reviewer"),
            },
        ];

        let policy = TrustedActorPolicy::new(
            "fabrica-carlos[bot]",
            ["fabrica-alejandro[bot]", "fabrica-beatriz[bot]"],
        )
        .with_write_authorized_logins(["gh-token-reviewer"]);

        let eval = evaluate_active_review_claims(
            "fabrica-alejandro[bot]",
            &comments,
            SHA_1,
            t_now,
            timeout,
            &policy,
        );

        let active_agents: Vec<&str> = eval
            .active_claims
            .iter()
            .map(|c| c.agent.as_str())
            .collect();
        assert_eq!(
            active_agents,
            vec!["fabrica-beatriz[bot]", "gh-token-reviewer"]
        );

        let rejected: Vec<(&str, MarkerRejectionReason)> = eval
            .rejections
            .iter()
            .map(|r| (r.comment_id.as_str(), r.rejection.reason_code))
            .collect();
        assert_eq!(
            rejected,
            vec![
                ("c-rogue-bot", MarkerRejectionReason::UntrustedAuthor),
                ("c-outsider", MarkerRejectionReason::UntrustedAuthor),
                ("c-self-author", MarkerRejectionReason::UntrustedAuthor),
                ("c-spoof-agent", MarkerRejectionReason::UntrustedAuthor),
                ("c-no-version", MarkerRejectionReason::MissingRequiredField),
            ]
        );
    }

    #[test]
    fn evaluate_active_review_claims_emits_scope_mismatch_for_stale_head_and_expired_claims() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 11, 10, 0, 0).unwrap();
        let t_now = Utc.with_ymd_and_hms(2026, 12, 11, 10, 25, 0).unwrap();
        let timeout = Duration::from_mins(20); // 20m

        let comments = vec![
            // Expired claim on current head (25m old >= 20m timeout) -> `ScopeMismatch`
            PrConversationComment {
                id: "c-expired".to_string(),
                author_login: "fabrica-beatriz[bot]".to_string(),
                author_user_type: Some(crate::marker::ActorUserType::Bot),
                author_association: AuthorAssociation::Contributor,
                created_at: t0,
                body: format!(
                    "<!-- fabrica:review-claim v=1 agent=fabrica-beatriz[bot] sha={SHA_1} state=claimed -->"
                ),
            },
            // Fresh claim for a stale head SHA_2 (current head is SHA_1) -> `ScopeMismatch`
            PrConversationComment {
                id: "c-stale-sha".to_string(),
                author_login: "fabrica-carlos[bot]".to_string(),
                author_user_type: Some(crate::marker::ActorUserType::Bot),
                author_association: AuthorAssociation::Contributor,
                created_at: t_now - chrono::Duration::seconds(30),
                body: format!(
                    "<!-- fabrica:review-claim v=1 agent=fabrica-carlos[bot] sha={SHA_2} state=claimed -->"
                ),
            },
            // Fresh claim on current head SHA_1 -> active
            PrConversationComment {
                id: "c-active".to_string(),
                author_login: "fabrica-daniela[bot]".to_string(),
                author_user_type: Some(crate::marker::ActorUserType::Bot),
                author_association: AuthorAssociation::Contributor,
                created_at: t_now - chrono::Duration::seconds(10),
                body: format!(
                    "<!-- fabrica:review-claim v=1 agent=fabrica-daniela[bot] sha={SHA_1} state=claimed -->"
                ),
            },
        ];

        let policy = TrustedActorPolicy::new(
            "fabrica-carlos[bot]",
            [
                "fabrica-alejandro[bot]",
                "fabrica-beatriz[bot]",
                "fabrica-daniela[bot]",
            ],
        );

        let eval = evaluate_active_review_claims(
            "fabrica-alejandro[bot]",
            &comments,
            SHA_1,
            t_now,
            timeout,
            &policy,
        );

        let active_agents: Vec<&str> = eval
            .active_claims
            .iter()
            .map(|c| c.agent.as_str())
            .collect();
        assert_eq!(active_agents, vec!["fabrica-daniela[bot]"]);

        let rejected: Vec<(&str, MarkerRejectionReason)> = eval
            .rejections
            .iter()
            .map(|r| (r.comment_id.as_str(), r.rejection.reason_code))
            .collect();
        assert_eq!(
            rejected,
            vec![
                ("c-expired", MarkerRejectionReason::ScopeMismatch),
                ("c-stale-sha", MarkerRejectionReason::ScopeMismatch),
            ]
        );
    }
}
