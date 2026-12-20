use crate::attempt::{
    MarkerError, NeedsHumanUnlabelEvent, PrConversationComment, TRACE_ANCHOR_VERSION, TraceAnchor,
};
use crate::backlog::{
    BacklogDocument, BacklogMutation, BacklogSchemaError, ClaimConwipLimit, DependencySource,
    IssueStateReason, RowMalformedReason, ValidBacklogRow, WorkGraphCapabilities, pipe_row_cells,
    unescape_gfm_pipes,
};
pub use crate::backlog::{BacklogTarget, ProjectOwner};
use crate::check_run::{CheckRunError, CheckRunRequest, CheckRunResult};
use crate::config::{EffectiveConflictPolicy, FabricaConfig, MergeStrategy};
use crate::convergence::{
    AgentPullRequestDetail, CheckRunInfo, CiCheckKind, CiReadMode, MergeOriginMainResult,
    PrDiffSnapshot, PrReview, PrReviewThread, ReviewCommentSource, ReviewDismissalOutcome,
    ReviewDismissalRequest, ReviewSubmissionOutcome, ReviewSubmissionRequest, Stage5cTarget,
};
use crate::copilot::{
    BoxFuture, IssueCreditBudget, LocalTimingTotals, ObservedCommandEvent, StageOutcome,
    ThrashingAlert, dirty_worktree_prefix,
};
use crate::delivery::{
    DeliveryBranch, DeliveryCheck, DeliveryCursor, DeliveryIssue, DeliveryPage, DeliveryPr,
    DeliveryRun, DeliveryScan, NativeFields,
};
use crate::markdown::{MarkdownFence, backtick_fence_len, detect_opening_fence};
use crate::marker::{
    ActorUserType, ByteSpan, MarkerActor, TraceVerificationContext, TrustedActorPolicy,
    VerifiedTraceAnchor, extract_local_closing_issues, strip_atx_closing_hashes,
    strip_non_executable_markdown, strip_up_to_three_spaces, verify_trace_anchor,
};
use crate::output::{
    ImplementationOutput, OutputValidationContext, ParsedStageOutput, ReadinessOutput,
};
use crate::prompt::{PromptOverrides, ScopedGuideSources};
use crate::routing::{Actor, HumanOwnerResolution};
use crate::secret::SecretString;
use crate::stage::{ReasoningStage, Stage, StageId};
use crate::telemetry::{
    CacheState, CommandCategory, CopilotUsage, CorrelationContext, HostProfile, RepoOwnerType,
};
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

// ---------- Standard ADR 0002 label constants ----------

pub const LABEL_NEEDS_REVIEW: &str = "needs-review";
pub const LABEL_PENDING: &str = "fabrica:pending";
pub const LABEL_NEEDS_CLARIFICATION: &str = "needs-clarification";
pub const LABEL_NEEDS_HUMAN: &str = "needs-human";
pub const LABEL_NEEDS_TRIAGE: &str = "needs-triage";
pub const LABEL_REQUIRE_HUMAN_MERGE: &str = "require-human-merge";
pub const LABEL_BLOCKED: &str = "blocked";

/// Labels that block Stage 1 Tier 3 issue claiming per ADR 0002 Section 4.
pub const TIER3_BLOCKING_LABELS: &[&str] = &[
    LABEL_NEEDS_TRIAGE,
    LABEL_NEEDS_CLARIFICATION,
    LABEL_NEEDS_HUMAN,
    LABEL_BLOCKED,
];

/// Labels that exclude an assigned issue from Stage 1 Tier 1 resumption per ADR 0002 Section 4.
pub const TIER1_EXCLUDED_LABELS: &[&str] = &[LABEL_NEEDS_CLARIFICATION, LABEL_NEEDS_HUMAN];

static CLOSING_FOOTER_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?):?\s+(?:[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)?#[1-9][0-9]*\b",
    )
    .expect("valid closing footer regex")
});

static ISSUE_BRANCH_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^issue/([1-9][0-9]*)(?:-|$)").expect("valid branch regex"));

static ADR_MD_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[[^\]]+\]\((?:\./)?(?:docs/adrs/)?([0-9]{4}(?:-[-a-zA-Z0-9_.]+)?\.md)\)$")
        .expect("valid adr link regex")
});

static LOCAL_GATE_CRASH_SIGNATURE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\b(?:sigbus|sigsegv|sigabrt|sigill)\b|\bbus\s+error\b|\bsegmentation\s+fault\b|\b(?:worker|fork|child\s+process)\b[^\n]{0,80}\b(?:exited\s+unexpectedly|terminated\s+by\s+signal|killed\s+(?:by|with)\s+signal|exited\s+with\s+signal)\b)",
    )
    .expect("valid local gate crash signature regex")
});

// ---------- Core DTOs for Issue Agent orchestration ----------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIssue {
    pub number: u64,
    #[serde(default)]
    pub database_id: Option<u64>,
    #[serde(default)]
    pub issue_type: Option<String>,
    pub title: String,
    pub body: String,
    pub state: String,
    #[serde(default)]
    pub state_reason: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub author: Option<Actor>,
    #[serde(default)]
    pub author_user_type: Option<ActorUserType>,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub is_pull_request: bool,
}

impl AgentIssue {
    pub fn is_open(&self) -> bool {
        self.state.eq_ignore_ascii_case("open")
    }

    /// Returns `true` when this is an issue (not a PR) in `CLOSED` state with a
    /// completed or legacy unspecified `state_reason` (ADR 0004 Section 3).
    pub fn is_closed_completed(&self) -> bool {
        !self.is_pull_request
            && self.state.eq_ignore_ascii_case("closed")
            && matches!(
                IssueStateReason::from_github_str(self.state_reason.as_deref()),
                None | Some(IssueStateReason::Completed)
            )
    }

    pub fn has_assignee(&self, login: &str) -> bool {
        self.assignees.iter().any(|a| a.eq_ignore_ascii_case(login))
    }

    pub fn has_any_label(&self, targets: &[&str]) -> bool {
        has_any_label_ci(&self.labels, targets)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIssueComment {
    pub id: String,
    pub author: String,
    #[serde(default)]
    pub author_user_type: Option<ActorUserType>,
    pub body: String,
    pub created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelApplication {
    pub actor: Actor,
    pub created_at: Option<DateTime<Utc>>,
}

/// One native `needs-human` transition. GitHub event IDs distinguish same-second reapplications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsHumanEvent {
    pub id: u64,
    pub applied: bool,
    pub actor: Actor,
    pub created_at: DateTime<Utc>,
}

/// Uncached review eligibility evidence. A never-paused issue has no release timestamp.
#[derive(Debug, Clone)]
pub struct ReviewWaitHistory {
    pub pr_eligible_since: DateTime<Utc>,
    pub issue_eligible_since: Option<DateTime<Utc>>,
    pub pr_unlabels: Vec<NeedsHumanUnlabelEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignmentEventType {
    Assigned,
    Unassigned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueAssignmentEvent {
    pub event_type: AssignmentEventType,
    pub assignee: String,
    pub created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPullRequest {
    pub number: u64,
    /// Complete repository-local GitHub closing references. Only `None` permits keyword fallback.
    #[serde(default)]
    pub closing_issues: Option<Vec<u64>>,
    pub node_id: Option<String>,
    #[serde(default)]
    pub is_draft: bool,
    pub title: String,
    pub body: String,
    pub state: String,
    pub head_ref: String,
    pub head_sha: String,
    pub base_ref: String,
    pub author: Option<String>,
    #[serde(default)]
    pub author_user_type: Option<ActorUserType>,
    #[serde(default)]
    pub is_fork: bool,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
}

impl AgentPullRequest {
    pub fn is_authored_by(&self, login: &str) -> bool {
        self.author
            .as_deref()
            .is_some_and(|author| author.eq_ignore_ascii_case(login))
    }

    /// Converts this PR's author metadata into an ADR 0016 [`MarkerActor`].
    #[must_use]
    pub fn author_marker_actor(&self) -> MarkerActor {
        let mut actor = MarkerActor::new(self.author.as_deref().unwrap_or(""));
        if let Some(user_type) = self.author_user_type {
            actor = actor.with_user_type(user_type);
        }
        actor
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedPullRequest {
    pub number: u64,
    pub node_id: Option<String>,
    #[serde(default)]
    pub is_draft: bool,
    pub url: String,
    pub head_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftTransitionOutcome {
    Changed,
    NoOp,
    UnsupportedPlan { details: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewRequestOutcome {
    Requested,
    Rejected { status_code: u16 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePullRequestResult {
    pub merge_commit_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedIssue {
    pub number: u64,
    #[serde(default)]
    pub database_id: Option<u64>,
    pub url: String,
}

/// GitHub addresses the target by repository issue number and the related issue by database ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueLinkMutation {
    AddSubIssue { parent: u64, child_id: u64 },
    AddBlockedBy { issue: u64, blocker_id: u64 },
    RemoveBlockedBy { issue: u64, blocker_id: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EligibleBacklogItem {
    pub issue_number: u64,
    pub subsystems: Vec<String>,
}

/// Latest verified needs-triage removal and the GitHub Date of the same read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriageObservation {
    pub triaged_at: DateTime<Utc>,
    pub server_date: DateTime<Utc>,
}

impl TriageObservation {
    pub fn within_limit(self, policy: EffectiveConflictPolicy) -> bool {
        let age = self.server_date - self.triaged_at;
        matches!(policy, EffectiveConflictPolicy::Prefer { max_deferral_age }
            if age >= chrono::TimeDelta::zero() && age < max_deferral_age)
    }
}

/// ADR 0035 age evidence, not authority to claim. Only the oldest removal can
/// reach the limit first; keep its time rather than a host-local expiry timer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferralEvidence {
    repo: String,
    policy: EffectiveConflictPolicy,
    eligible: Vec<EligibleBacklogItem>,
    winner: u64,
    oldest: DateTime<Utc>,
    observed_at: DateTime<Utc>,
}

impl DeferralEvidence {
    /// Input is the complete, live-eligible window in priority order, not raw backlog rows.
    pub fn skipped(
        policy: EffectiveConflictPolicy,
        eligible: &[EligibleBacklogItem],
        winner: u64,
    ) -> Option<&[EligibleBacklogItem]> {
        let EffectiveConflictPolicy::Prefer { max_deferral_age } = policy else {
            return None;
        };
        if max_deferral_age <= chrono::TimeDelta::zero() || !(2..=5).contains(&eligible.len()) {
            return None;
        }
        let mut seen = BTreeSet::new();
        if eligible
            .iter()
            .any(|row| row.issue_number == 0 || !seen.insert(row.issue_number))
        {
            return None;
        }
        let index = eligible.iter().position(|row| row.issue_number == winner)?;
        (index > 0).then_some(&eligible[..index])
    }

    pub fn verify(
        repo: &str,
        policy: EffectiveConflictPolicy,
        eligible: &[EligibleBacklogItem],
        winner: u64,
        readings: &[(u64, TriageObservation)],
    ) -> Option<Self> {
        let skipped = Self::skipped(policy, eligible, winner)?;
        if readings.len() != skipped.len()
            || readings
                .iter()
                .zip(skipped)
                .any(|((number, reading), row)| {
                    *number != row.issue_number || !reading.within_limit(policy)
                })
        {
            return None;
        }
        let observed_at = readings.last()?.1.server_date;
        let oldest = readings
            .iter()
            .map(|(_, reading)| reading.triaged_at)
            .min()?;
        if readings
            .windows(2)
            .any(|pair| pair[0].1.server_date > pair[1].1.server_date)
        {
            return None;
        }
        let evidence = Self {
            repo: repo.to_owned(),
            policy,
            eligible: eligible.to_vec(),
            winner,
            oldest,
            observed_at,
        };
        evidence.current_at(observed_at).then_some(evidence)
    }

    fn current_at(&self, now: DateTime<Utc>) -> bool {
        now >= self.observed_at
            && TriageObservation {
                triaged_at: self.oldest,
                server_date: now,
            }
            .within_limit(self.policy)
    }

    /// Repeat at every write fence, including verification retries. Supply the
    /// raw server Date, never a lock runtime's local fallback.
    pub fn permits(
        &self,
        repo: &str,
        policy: EffectiveConflictPolicy,
        eligible: &[EligibleBacklogItem],
        winner: u64,
        server_date: Option<DateTime<Utc>>,
    ) -> bool {
        self.repo == repo
            && self.policy == policy
            && self.eligible == eligible
            && self.winner == winner
            && server_date.is_some_and(|now| self.current_at(now))
    }
}

/// Ownership and priority from one backlog read, independent of Tier 3 claim eligibility.
#[derive(Debug, Default)]
pub struct Tier1Backlog {
    pub owned: Vec<EligibleBacklogItem>,
    pub priority: BTreeMap<u64, usize>,
}

impl Tier1Backlog {
    pub fn from_document(doc: &BacklogDocument, owner_login: &str) -> Self {
        let owner = owner_login.trim().trim_start_matches('@');
        let mut snapshot = Self::default();
        for row in &doc.rows {
            if let Some(valid) = row.as_valid() {
                snapshot
                    .priority
                    .insert(valid.issue_number, row.raw.row_index);
            }
            // Malformed rows can still carry ownership, but cannot establish priority.
            if let Some(issue_number) = row.parsed_issue_number()
                && row.conwip_owner.as_deref().is_some_and(|login| {
                    login
                        .trim()
                        .trim_start_matches('@')
                        .eq_ignore_ascii_case(owner)
                })
            {
                snapshot.owned.push(EligibleBacklogItem {
                    issue_number,
                    subsystems: row.as_valid().map_or_default(|v| v.subsystems.clone()),
                });
            }
        }
        snapshot
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabeledBacklogItem {
    pub row: ValidBacklogRow,
    pub labels: Vec<String>,
}

/// A valid backlog row whose linked GitHub issue was observed as `CLOSED` (`COMPLETED` or `null`)
/// during Stage 1 scanning and is a candidate for bounded `BacklogMutation::Complete` cleanup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedBacklogItem {
    pub issue_number: u64,
    pub had_owner: bool,
    pub outcome: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BacklogScanSnapshot {
    pub active_owner_count: usize,
    pub active_owner_issues: BTreeSet<u64>,
    pub eligible_items: Vec<EligibleBacklogItem>,
    #[serde(default)]
    pub closed_items: Vec<ClosedBacklogItem>,
    pub malformed_row_count: usize,
}

/// Owner identities and tags from the same document as the eligibility scan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BacklogOwners(pub Vec<(String, EligibleBacklogItem)>);

impl BacklogOwners {
    pub fn from_document(doc: &BacklogDocument) -> Self {
        Self(
            doc.rows
                .iter()
                .filter_map(|row| {
                    Some((
                        row.conwip_owner.clone()?,
                        EligibleBacklogItem {
                            issue_number: row.parsed_issue_number()?,
                            subsystems: row
                                .as_valid()
                                .map_or_default(|valid| valid.subsystems.clone()),
                        },
                    ))
                })
                .collect(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BacklogScanResult {
    Ready(BacklogScanSnapshot, BacklogOwners),
    MarkdownSchemaError(BacklogSchemaError),
    BackendError {
        reason_code: String,
        details: String,
    },
}

/// Pure representation of an ADR 0004 locked Backlog Issue mutation outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BacklogMutationStatus {
    Updated {
        verify_retries: u32,
        no_op: bool,
    },
    AbortedSchemaError(BacklogSchemaError),
    AbortedMalformedTargetRow {
        issue_number: u64,
        reason: RowMalformedReason,
    },
    AbortedRowNotFound {
        issue_number: u64,
    },
    AbortedAlreadyClaimed {
        current_owner: String,
        claim_rolled_back: bool,
    },
    AbortedIneligible {
        reason: String,
        claim_rolled_back: bool,
    },
    AbortedConwipCapReached {
        active: usize,
        max: usize,
        claim_rolled_back: bool,
    },
    AbortedNotOwned {
        issue_number: u64,
        current_owner: Option<String>,
    },
    ConflictAbortedHumanSuperseded {
        details: String,
        claim_rolled_back: bool,
    },
    AcquireExhaustedClaimRolledBack,
    AcquireExhaustedProceeded,
    AcquireExhaustedNotedOnIssue,
    VerificationFailedClaimRolledBack {
        retries_attempted: u32,
    },
    VerificationFailedProceeded {
        retries_attempted: u32,
    },
    VerificationFailedNotedOnIssue {
        retries_attempted: u32,
    },
}

impl BacklogMutationStatus {
    pub const fn is_updated(&self) -> bool {
        matches!(self, Self::Updated { .. })
    }
}

/// Result of running the deterministic pre-push `checks.local_command` gate (ADR 0002 & 0003).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalGateCommandResult {
    pub command: String,
    pub category: CommandCategory,
    pub command_fingerprint: String,
    pub cache_state: CacheState,
    pub exit_code: Option<i32>,
    pub passed: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
    pub output_tail: String,
}

/// Returns `true` when a failed pre-push local gate result exhibits transient host/runtime
/// crash indicators (OS signal termination, POSIX signal exit code `129..=192`, or known
/// runtime/worker crash signatures in `output_tail`).
pub fn is_transient_local_gate_crash(res: &LocalGateCommandResult) -> bool {
    if res.passed || res.cancelled || res.timed_out {
        return false;
    }

    if res.exit_code.is_none() {
        return true;
    }

    if res
        .exit_code
        .is_some_and(|code| (129..=192).contains(&code))
    {
        return true;
    }

    LOCAL_GATE_CRASH_SIGNATURE_RE.is_match(&res.output_tail)
}

/// Request passed across [`StageRunnerPort`] to invoke a single Copilot CLI stage.
#[derive(Debug, Clone)]
pub struct StageRunRequest {
    pub stage: ReasoningStage,
    pub workdir: PathBuf,
    pub base_sha: String,
    pub rendered_prompt: String,
    pub correlation: CorrelationContext,
    pub validation_ctx: OutputValidationContext,
    pub host_profile: HostProfile,
    pub copilot_home: Option<PathBuf>,
    pub timeout_override: Option<Duration>,
}

/// Outcome returned across [`StageRunnerPort`] after a Copilot CLI stage finishes.
#[derive(Debug, Clone)]
pub struct StageRunResult {
    pub session_id: String,
    pub outcome: StageOutcome,
    pub exit_code: Option<i32>,
    pub parsed_output: Option<ParsedStageOutput>,
    pub repaired: bool,
    pub duration_ms: u64,
    pub timing_totals: LocalTimingTotals,
    pub usage: Option<CopilotUsage>,
    pub thrashing_alert: Option<ThrashingAlert>,
    pub retained_log_dir: Option<PathBuf>,
    pub detail: Option<String>,
    pub issue_budget_exceeded: bool,
    pub cancelled: bool,
    pub observed_commands: Vec<ObservedCommandEvent>,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum StageRunError {
    #[error("cumulative issue credit budget exceeded ({spent:.2} > {limit:.2})")]
    IssueBudgetExceeded { spent: f64, limit: f64 },

    #[error("stage execution cancelled by shutdown signal")]
    Cancelled,

    #[error("stage harness failed: {0}")]
    Harness(String),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentPortError {
    #[error("GitHub operation failed: {0}")]
    GitHub(String),

    /// The pinned merge may have succeeded. Reconcile against GitHub, never replay it.
    #[error("GitHub merge outcome uncertain: {0}")]
    AmbiguousMerge(String),

    #[error("GitHub rate pressure: backoff {0:?}")]
    GitHubBackoff(Duration),

    #[error("Backlog operation failed: {0}")]
    Backlog(String),

    #[error("Git workspace operation failed: {0}")]
    Git(String),

    #[error("local check execution failed: {0}")]
    LocalCheck(String),
}

// ---------- Pure lifecycle eligibility, ownership, and CONWIP helpers ----------

pub fn has_any_label_ci(labels: &[String], targets: &[&str]) -> bool {
    labels
        .iter()
        .any(|l| targets.iter().any(|t| l.eq_ignore_ascii_case(t)))
}

/// Evaluates whether an individual GitHub issue is eligible to be claimed in Stage 1 Tier 3.
pub fn is_issue_eligible_for_tier3_claim(issue: &AgentIssue) -> bool {
    issue.is_open()
        && !issue.is_pull_request
        && issue.assignees.is_empty()
        && !issue.has_any_label(TIER3_BLOCKING_LABELS)
}

/// Maximum number of live-eligible issues to gather for ADR 0035.
pub const TIER3_PREFERENCE_WINDOW: usize = 5;

/// A proposal, not a claim. The caller must check every bypassed row's age
/// before choosing `proposed` over `first`.
#[derive(Debug, PartialEq, Eq)]
pub struct Tier3Choice<'a> {
    pub first: &'a EligibleBacklogItem,
    pub proposed: &'a EligibleBacklogItem,
    pub bypassed: &'a [EligibleBacklogItem],
}

/// Rank already eligible rows in human order. `owned` must include all owned
/// backlog issues from the same snapshot (including this agent's, not PR-only
/// work). Pass `None` for incomplete evidence, `Some(&[])` for known empty.
pub fn rank_tier3_candidates<'a>(
    policy: EffectiveConflictPolicy,
    eligible: &'a [EligibleBacklogItem],
    owned: Option<&[EligibleBacklogItem]>,
) -> Option<Tier3Choice<'a>> {
    let first = eligible.first()?;
    let index = match (policy, owned) {
        (EffectiveConflictPolicy::Prefer { .. }, Some(owned)) => {
            preferred_tier3_index(eligible, owned).unwrap_or(0)
        }
        (EffectiveConflictPolicy::Off, _) | (_, None) => 0,
    };
    Some(Tier3Choice {
        first,
        proposed: &eligible[index],
        bypassed: &eligible[..index],
    })
}

fn preferred_tier3_index(
    eligible: &[EligibleBacklogItem],
    owned: &[EligibleBacklogItem],
) -> Option<usize> {
    let tags = |item: &EligibleBacklogItem| {
        let keys: BTreeSet<_> = item
            .subsystems
            .iter()
            .filter_map(|tag| usable_subsystem_tag(tag))
            .map(str::to_lowercase)
            .collect();
        (!keys.is_empty()).then_some(keys)
    };
    let mut by_issue = BTreeMap::<u64, BTreeSet<String>>::new();
    for item in owned {
        by_issue
            .entry(item.issue_number)
            .or_default()
            .extend(tags(item)?);
    }

    let mut best = (usize::MAX, 0);
    for (index, item) in eligible.iter().take(TIER3_PREFERENCE_WINDOW).enumerate() {
        let candidate = tags(item)?;
        let score = by_issue
            .values()
            .filter(|active| !candidate.is_disjoint(active))
            .count();
        best = best.min((score, index));
    }
    Some(best.1)
}

/// Evaluates live individual issue eligibility inside `refs/fabrica/locks/backlog` for
/// `BacklogMutation::Claim` with an actor-aware assignee rule (ADR 0004 & ADR 0006):
/// - `OPEN`, not a pull request, and none of [`TIER3_BLOCKING_LABELS`]
/// - `[bot]` actors: no assignees
/// - Non-bot user actors: exactly `agent_login` as sole assignee (they self-assign before taking the lock)
pub fn check_issue_eligible_for_in_lock_claim(
    issue: &AgentIssue,
    agent_login: &str,
) -> Result<(), String> {
    if !issue.is_open() {
        return Err(format!("issue state is '{}'", issue.state));
    }
    if issue.is_pull_request {
        return Err("target is a pull request".to_string());
    }
    if let Some(blocking) = issue.labels.iter().find(|l| {
        TIER3_BLOCKING_LABELS
            .iter()
            .any(|t| l.eq_ignore_ascii_case(t))
    }) {
        return Err(format!("issue has blocking label '{blocking}'"));
    }
    if crate::diagnostics::is_bot_login(agent_login) {
        if !issue.assignees.is_empty() {
            return Err(format!(
                "issue has assignees {:?} (expected none for bot actor)",
                issue.assignees
            ));
        }
    } else {
        let normalized_agent = agent_login.trim().trim_matches('`').trim_start_matches('@');
        if issue.assignees.len() != 1 || !issue.assignees[0].eq_ignore_ascii_case(normalized_agent)
        {
            return Err(format!(
                "issue assignees {:?} do not match sole actor '{normalized_agent}'",
                issue.assignees
            ));
        }
    }
    Ok(())
}

/// Combines the issue branch with GitHub closing references, falling back to local
/// Markdown keywords only when the connection is unavailable.
pub fn extract_pr_linked_issues_without_trace(pr: &AgentPullRequest, repo: &str) -> BTreeSet<u64> {
    let mut linked = pr.closing_issues.as_deref().map_or_else(
        || extract_local_closing_issues(&pr.body, repo),
        |issues| issues.iter().copied().collect(),
    );

    if let Some(caps) = ISSUE_BRANCH_PREFIX_RE.captures(pr.head_ref.trim())
        && let Ok(num) = caps[1].parse::<u64>()
    {
        linked.insert(num);
    }

    linked
}

/// Adds a verified `fabrica:trace` anchor to branch and closing-issue linkage.
pub fn extract_pr_linked_issues_with_verified_trace(
    pr: &AgentPullRequest,
    repo: &str,
    verified_trace: Option<&VerifiedTraceAnchor>,
) -> BTreeSet<u64> {
    let mut linked = extract_pr_linked_issues_without_trace(pr, repo);
    if let Some(anchor) = verified_trace {
        linked.insert(anchor.issue);
    }
    linked
}

/// Extracts issue numbers from branch, closing issues and an ADR 0016 verified trace.
pub fn extract_pr_linked_issues(
    pr: &AgentPullRequest,
    repo: &str,
    backlog_issue: Option<u64>,
    policy: &TrustedActorPolicy,
) -> BTreeSet<u64> {
    let pr_author = pr.author_marker_actor();
    let trace_ctx = TraceVerificationContext {
        repo,
        backlog_issue,
        closing_issues: pr.closing_issues.as_deref(),
        is_fork: pr.is_fork,
        pr_author: &pr_author,
    };
    let verified_trace = verify_trace_anchor(&pr.body, &trace_ctx, policy).anchor;
    extract_pr_linked_issues_with_verified_trace(pr, repo, verified_trace.as_ref())
}

pub fn pr_links_issue(
    pr: &AgentPullRequest,
    issue_number: u64,
    repo: &str,
    backlog_issue: Option<u64>,
    policy: &TrustedActorPolicy,
) -> bool {
    extract_pr_linked_issues(pr, repo, backlog_issue, policy).contains(&issue_number)
}

/// Returns the first open pull request in `open_prs` linking to `issue_number` via
/// [`pr_links_issue`] (enforcing ADR 0016 verified `fabrica:trace` context), regardless of PR
/// author, draft status, or labels.
#[must_use]
pub fn find_open_linked_pr<'a>(
    open_prs: &'a [AgentPullRequest],
    issue_number: u64,
    repo: &str,
    backlog_issue: Option<u64>,
    policy: &TrustedActorPolicy,
) -> Option<&'a AgentPullRequest> {
    open_prs.iter().find(|pr| {
        pr.state.eq_ignore_ascii_case("open")
            && pr_links_issue(pr, issue_number, repo, backlog_issue, policy)
    })
}

/// Returns `true` when `body` contains an authoritative closing-issue linkage for
/// `(repo, issue_number)`: either an ADR 0016 verified `<!-- fabrica:trace ... issue=<n> ... -->`
/// anchor (only when caller supplies PR fork/author provenance and trust policy via
/// `trace_verification`) or a GitHub closing issue. Supplied repository-local closing issues
/// replace keyword extraction, even when the list is empty.
///
/// When `trace_verification` is `None` (PR provenance cannot be established), `fabrica:trace` is
/// not trusted and linkage falls back strictly to authoritative closing keywords.
#[must_use]
pub fn pr_body_links_issue_authoritatively(
    body: &str,
    repo: &str,
    issue_number: u64,
    trace_verification: Option<(&TraceVerificationContext<'_>, &TrustedActorPolicy)>,
) -> bool {
    if let Some((trace_ctx, policy)) =
        trace_verification.filter(|(ctx, _)| ctx.repo.trim().eq_ignore_ascii_case(repo.trim()))
    {
        let trace_res = verify_trace_anchor(body, trace_ctx, policy);
        if let Some(anchor) = trace_res.anchor
            && anchor.issue == issue_number
        {
            return true;
        }
        if let Some(issues) = trace_ctx.closing_issues {
            return issues.contains(&issue_number);
        }
    }

    extract_local_closing_issues(body, repo).contains(&issue_number)
}

/// Checks whether an open issue owned by `agent_login` satisfies Stage 1 Tier 1b issue-level
/// resume preconditions (open, not a PR, not the central Backlog Issue, actor-appropriate
/// ownership, and no Tier 1 excluded labels), independent of open PR checks.
pub fn is_issue_eligible_for_tier1_resume(
    issue: &AgentIssue,
    agent_login: &str,
    backlog_issue_number: Option<u64>,
) -> bool {
    let ownership_ok = if crate::diagnostics::is_bot_login(agent_login) {
        // `[bot]` actors own issues via the central Backlog Issue Owner column (ADR 0006)
        // rather than GitHub issue assignees; ensure no human has claimed the issue.
        issue.assignees.is_empty()
    } else {
        issue.has_assignee(agent_login)
    };

    issue.is_open()
        && !issue.is_pull_request
        && Some(issue.number) != backlog_issue_number
        && ownership_ok
        && !issue.has_any_label(TIER1_EXCLUDED_LABELS)
}

/// Checks whether an open issue assigned to `agent_login` should be resumed in Stage 1 Tier 1
/// (excluding the central Backlog Issue, `needs-clarification`, `needs-human`, and issues that
/// already have an open linked PR verified under ADR 0016).
pub fn is_issue_resumable_in_tier1(
    issue: &AgentIssue,
    agent_login: &str,
    backlog_issue_number: Option<u64>,
    open_prs: &[AgentPullRequest],
    repo: &str,
    policy: &TrustedActorPolicy,
) -> bool {
    if !is_issue_eligible_for_tier1_resume(issue, agent_login, backlog_issue_number) {
        return false;
    }

    find_open_linked_pr(open_prs, issue.number, repo, backlog_issue_number, policy).is_none()
}

/// Counts open agent-authored `issue/<n>-...` PRs whose linked issue is not already counted in
/// the backlog owner set (`scan.active_owner_issues`).
pub fn count_extra_conwip_pr_items(
    scan: &BacklogScanSnapshot,
    open_prs: &[AgentPullRequest],
) -> usize {
    count_extra_conwip_items(scan, open_prs, &BTreeSet::new())
}

/// Count pending deliveries and open PRs once, without changing the scanned owner inventory.
pub fn count_extra_conwip_items(
    scan: &BacklogScanSnapshot,
    open_prs: &[AgentPullRequest],
    pending: &BTreeSet<u64>,
) -> usize {
    let mut extra_pr_issues: BTreeSet<_> = pending
        .difference(&scan.active_owner_issues)
        .copied()
        .collect();
    for pr in open_prs {
        if !pr.state.eq_ignore_ascii_case("open") {
            continue;
        }
        if let Some(caps) = ISSUE_BRANCH_PREFIX_RE.captures(pr.head_ref.trim())
            && let Ok(num) = caps[1].parse::<u64>()
            && !scan.active_owner_issues.contains(&num)
        {
            extra_pr_issues.insert(num);
        }
    }
    extra_pr_issues.len()
}

/// Computes repo-wide active CONWIP count per ADR 0002 & ADR 0004:
/// starts from all backlog rows with a parseable non-empty `Owner` (valid or malformed), plus
/// any open agent-authored `issue/<n>-...` PR whose linked issue is not already counted in the
/// backlog owner set so the same issue is never double-counted.
pub fn count_conwip_active_items(
    scan: &BacklogScanSnapshot,
    open_prs: &[AgentPullRequest],
) -> usize {
    scan.active_owner_count
        .saturating_add(count_extra_conwip_pr_items(scan, open_prs))
}

/// Result of Stage 1 Tier 3 sole-ownership verification via assignment timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnershipVerification {
    SoleOwner,
    LostRace { winner: String },
    NotAssigned,
}

/// Verifies sole ownership of a claimed issue after the post-assign jitter pause (ADR 0002).
///
/// If multiple assignees are present due to a concurrent claim race, the earliest active
/// `assigned` timeline event among current assignees wins (breaking identical timestamps
/// deterministically by lowercase GitHub login).
pub fn verify_sole_ownership(
    agent_login: &str,
    current_assignees: &[String],
    timeline: &[IssueAssignmentEvent],
) -> OwnershipVerification {
    let me_lower = agent_login.trim().to_ascii_lowercase();
    let mut current_map: BTreeMap<String, String> = BTreeMap::new();
    for assignee in current_assignees {
        let lower = assignee.trim().to_ascii_lowercase();
        if !lower.is_empty() {
            current_map.entry(lower).or_insert_with(|| assignee.clone());
        }
    }

    if !current_map.contains_key(&me_lower) {
        return OwnershipVerification::NotAssigned;
    }

    if current_map.len() == 1 {
        return OwnershipVerification::SoleOwner;
    }

    // Track the latest active assignment event for each login across the timeline.
    let mut active_since: BTreeMap<String, (Option<DateTime<Utc>>, usize)> = BTreeMap::new();
    for (idx, ev) in timeline.iter().enumerate() {
        let lower = ev.assignee.trim().to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        match ev.event_type {
            AssignmentEventType::Assigned => {
                active_since.insert(lower, (ev.created_at, idx));
            }
            AssignmentEventType::Unassigned => {
                active_since.remove(&lower);
            }
        }
    }

    let winner_lower = current_map
        .keys()
        .min_by(|a, b| {
            let ta = active_since.get(*a);
            let tb = active_since.get(*b);
            match (ta, tb) {
                (Some((Some(da), ia)), Some((Some(db), ib))) => {
                    da.cmp(db).then_with(|| ia.cmp(ib)).then_with(|| a.cmp(b))
                }
                (Some((Some(_), _)), _) | (Some(_), None) => std::cmp::Ordering::Less,
                (_, Some((Some(_), _))) | (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some((None, ia)), Some((None, ib))) => ia.cmp(ib).then_with(|| a.cmp(b)),
                (None, None) => a.cmp(b),
            }
        })
        .cloned()
        .unwrap_or_else(|| me_lower.clone());

    if winner_lower == me_lower {
        OwnershipVerification::SoleOwner
    } else {
        let winner = current_map
            .get(&winner_lower)
            .cloned()
            .unwrap_or(winner_lower);
        OwnershipVerification::LostRace { winner }
    }
}

// ---------- ADR context extraction helpers ----------

/// Returns unique accepted paths in trusted index order, marking scope matches without
/// discarding candidates that may be cited, amend another decision, or fit as fallback.
pub fn select_relevant_adr_paths(
    adr_index_md: &str,
    subsystems: &[String],
    changed_files: &[String],
) -> Vec<(String, bool)> {
    select_relevant_adrs(adr_index_md, subsystems, changed_files).paths
}

pub struct AdrSelection {
    pub paths: Vec<(String, bool)>,
    /// Nonzero only when supplied subsystem tags failed to match any accepted ADR.
    pub unmatched_subsystem_count: usize,
}

fn adr_columns(header: &[&str]) -> Option<(usize, usize)> {
    let unique = |name: &str| {
        let index = header.iter().position(|cell| *cell == name)?;
        (!header[index + 1..].contains(&name)).then_some(index)
    };
    if unique("ADR")? != 0 {
        return None;
    }
    Some((unique("Subsystems")?, unique("Status")?))
}

fn accepted_adr_rows(index: &str) -> impl Iterator<Item = (&str, &str)> {
    // Accept standalone table fragments; in a document, wait for the Records heading.
    let mut expect_header = index
        .lines()
        .all(|line| line.starts_with('|') || line.trim().is_empty());
    let mut columns = None;
    let mut fence: Option<MarkdownFence> = None;
    index.lines().filter_map(move |line| {
        if let Some(active) = fence {
            if active.is_closed_by(line) {
                fence = None;
            }
            return None;
        }
        fence = detect_opening_fence(line);
        if let Some((level @ ("#" | "##"), title)) = line.split_once(char::is_whitespace) {
            expect_header = level == "##" && title.trim() == "Records";
            columns = None;
        }
        if !line.starts_with('|') {
            return None;
        }
        if expect_header {
            columns = adr_columns(&pipe_row_cells(line));
            expect_header = false;
            return None;
        }
        let (subsystems, status) = columns?;
        let cells = pipe_row_cells(line);
        if !cells.get(status)?.eq_ignore_ascii_case("accepted") {
            return None;
        }
        let filename = ADR_MD_LINK_RE.captures(cells.first()?)?.get(1)?.as_str();
        Some((filename, *cells.get(subsystems)?))
    })
}

/// Returns accepted ADR paths with scope-match flags while distinguishing unmatched
/// subsystem input from the normal unfiltered, empty-input case.
pub fn select_relevant_adrs(
    adr_index_md: &str,
    subsystems: &[String],
    changed_files: &[String],
) -> AdrSelection {
    let want_subsystems: BTreeSet<String> = subsystems
        .iter()
        .map(|s| s.trim().trim_matches('`').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let want_files: BTreeSet<String> = changed_files
        .iter()
        .flat_map(|path| path.split(['/', '-', '.']))
        .map(|s| s.trim().trim_matches('`').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut seen = BTreeSet::new();
    let mut paths = Vec::new();
    let mut any_subsystem_matched = false;

    for (filename, subsystem_cell) in accepted_adr_rows(adr_index_md) {
        if !seen.insert(&filename[..4]) {
            continue;
        }
        let path = format!("docs/adrs/{filename}");
        let mut matches_subsystem = false;
        let mut matches_file_token = false;
        for raw in unescape_gfm_pipes(subsystem_cell).split(',') {
            let tag = raw.trim().trim_matches('`').to_ascii_lowercase();
            if tag.is_empty() {
                continue;
            }
            if want_subsystems.contains(&tag) {
                matches_subsystem = true;
            }
            if want_files.contains(&tag) {
                matches_file_token = true;
            }
        }
        if matches_subsystem {
            any_subsystem_matched = true;
        }
        let matches_scope =
            matches_subsystem || matches_file_token || changed_files.contains(&path);
        paths.push((path, matches_scope));
    }

    AdrSelection {
        paths,
        unmatched_subsystem_count: if any_subsystem_matched {
            0
        } else {
            want_subsystems.len()
        },
    }
}

/// Extracts the first visible `## Decision summary` up to the next level-one or
/// level-two heading. Without that section, returns the first 30 source lines.
pub fn extract_decision_summary(adr_markdown: &str) -> String {
    let mut in_frontmatter = adr_markdown.lines().next() == Some("---");
    let mut in_comment = false;
    let mut fence: Option<MarkdownFence> = None;
    let mut in_summary = false;
    let mut result = String::new();

    for (index, mut line) in adr_markdown.lines().enumerate() {
        // As in tools/check, recognize fences before comments, at any indentation.
        let literal = if in_frontmatter {
            in_frontmatter = index == 0 || line != "---";
            true
        } else if let Some(open) = fence {
            if open.is_closed_by(line.trim()) {
                fence = None;
            }
            true
        } else if in_comment {
            false
        } else {
            fence = MarkdownFence::from_prefix(line.trim_start());
            fence.is_some()
        };

        let visible;
        if !literal && (in_comment || line.contains("<!--")) {
            visible = strip_adr_comments(line, &mut in_comment);
            if visible.trim().is_empty() {
                continue;
            }
            line = &visible;
        }
        if !literal
            && line
                .strip_prefix("##")
                .or_else(|| line.strip_prefix('#'))
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
        {
            if in_summary {
                break;
            }
            if line.trim_end().eq_ignore_ascii_case("## Decision summary") {
                result.clear();
                in_summary = true;
                continue;
            }
        }
        if in_summary || index < 30 {
            result.push_str(line);
            result.push('\n');
        }
    }
    result.trim().to_string()
}

fn strip_adr_comments(mut line: &str, in_comment: &mut bool) -> String {
    const PREFIX: &str = "text ";

    if *in_comment {
        let Some((_, rest)) = line.split_once("-->") else {
            return String::new();
        };
        *in_comment = false;
        line = rest;
    }

    // Force inline parsing so a leading HTML block cannot hide later literal marker examples.
    let paragraph = format!("{PREFIX}{line}");
    let mut code = pulldown_cmark::Parser::new(&paragraph)
        .into_offset_iter()
        .filter_map(|(event, range)| {
            matches!(event, pulldown_cmark::Event::Code(_)).then_some(range)
        })
        .peekable();
    let mut visible = String::new();
    let mut cursor = PREFIX.len();
    for (start, _) in paragraph.match_indices("<!--") {
        if start < cursor {
            continue;
        }
        while code.next_if(|range| range.end <= start).is_some() {}
        if code.peek().is_some_and(|range| range.contains(&start)) {
            continue;
        }
        visible.push_str(&paragraph[cursor..start]);
        let after = start + "<!--".len();
        let Some(end) = paragraph[after..].find("-->") else {
            *in_comment = true;
            return visible;
        };
        cursor = after + end + "-->".len();
    }
    visible.push_str(&paragraph[cursor..]);
    visible
}

fn usable_subsystem_tag(tag: &str) -> Option<&str> {
    let tag = tag.trim().trim_matches('`').trim();
    (!tag.is_empty()
        && !tag.eq_ignore_ascii_case("_No response_")
        && !tag.eq_ignore_ascii_case("none")
        && !tag.eq_ignore_ascii_case("n/a")
        && !matches!(tag, "-" | "—")
        && !tag.contains(['\r', '\n', '`']))
    .then_some(tag)
}

pub(crate) fn normalize_issue_subsystems<'a>(
    values: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    values
        .into_iter()
        .flat_map(|value| value.split([',', ';']))
        .filter_map(usable_subsystem_tag)
        .filter(|tag| seen.insert(tag.to_ascii_lowercase()))
        .map(str::to_owned)
        .collect()
}

/// The last nonempty Subsystems section wins. Legacy metadata is a fallback only.
pub fn extract_subsystems_from_issue_body(body: &str) -> Vec<String> {
    parse_issue_subsystems(body).0
}

static SUBSYSTEM_LIST_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[-*+]|[0-9]{1,9}[.)])(?:[ \t]+|$)").expect("valid list marker regex")
});

/// Return the field lines as well as the tags so Stage 7 can replace embedded fields
/// without rewriting surrounding prose or quoted examples.
pub(crate) fn parse_issue_subsystems(body: &str) -> (Vec<String>, Vec<ByteSpan>) {
    let mut sections = Vec::new();
    let mut metadata = Vec::new();
    let mut fields = Vec::new();
    let mut in_subsystems = false;
    let mut in_metadata = false;
    for line in strip_non_executable_markdown(body) {
        let Some(text) = strip_up_to_three_spaces(line.text) else {
            continue;
        };
        let title = text.trim_start_matches('#');
        let level = text.len() - title.len();
        if (1..=6).contains(&level) && (title.is_empty() || title.starts_with([' ', '\t'])) {
            let title = strip_atx_closing_hashes(title.trim());
            in_subsystems = matches!(level, 2 | 3) && title.eq_ignore_ascii_case("Subsystems");
            in_metadata = level == 2 && title.eq_ignore_ascii_case("Follow-up Metadata");
            if in_subsystems {
                sections.push(Vec::new());
                fields.push(line.span);
            }
            continue;
        }
        if in_subsystems && let Some(section) = sections.last_mut() {
            let value = SUBSYSTEM_LIST_MARKER
                .find(text)
                .map_or(text, |marker| &text[marker.end()..])
                .trim();
            if !value.is_empty() && value.split([',', ';']).all(is_subsystem_token) {
                section.push(value);
                fields.push(line.span);
            }
        } else if in_metadata && let Some(value) = line.text.strip_prefix("- **Subsystems:**") {
            metadata.push(value);
            fields.push(line.span);
        }
    }
    let tags = sections
        .into_iter()
        .rev()
        .map(normalize_issue_subsystems)
        .find(|tags| !tags.is_empty())
        .unwrap_or_else(|| normalize_issue_subsystems(metadata));
    (tags, fields)
}

fn is_subsystem_token(token: &str) -> bool {
    let token = token.trim();
    token.eq_ignore_ascii_case("_No response_")
        || (token.starts_with('`') && token.ends_with('`'))
        || (!token.contains(char::is_whitespace) && !token.starts_with(['<', '>', '*', '"']))
}

// ---------- Deterministic GitHub comment and PR body formatters ----------

pub fn format_readiness_clarification_comment(output: &ReadinessOutput) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "## Readiness Assessment: Clarification Needed\n");
    let _ = writeln!(out, "{}\n", output.summary.trim());
    let _ = writeln!(out, "### Questions\n");
    for q in &output.questions {
        let _ = writeln!(out, "- **[{}]** {}: {}", q.id, q.topic, q.question);
        if !q.file_refs.is_empty() {
            let refs: Vec<String> = q.file_refs.iter().map(|r| format!("`{r}`")).collect();
            let _ = writeln!(out, "  - References: {}", refs.join(", "));
        }
        if let Some(default) = &q.suggested_default
            && !default.trim().is_empty()
        {
            let _ = writeln!(out, "  - Suggested default: {}", default.trim());
        }
    }
    let _ = writeln!(
        out,
        "\nPlease clarify the questions above, remove the `{LABEL_NEEDS_CLARIFICATION}` label, and unassign yourself when ready for an agent to resume."
    );
    out
}

pub fn format_readiness_already_resolved_comment(output: &ReadinessOutput) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "## Readiness Assessment: Appears Already Resolved\n");
    let _ = writeln!(out, "{}\n", output.summary.trim());
    let _ = writeln!(out, "### Verification Evidence on `main`\n");
    for ev in &output.resolution_evidence {
        let _ = writeln!(out, "- **{}**: {}", ev.criterion, ev.evidence);
        if !ev.refs.is_empty() {
            let refs: Vec<String> = ev.refs.iter().map(|r| format!("`{r}`")).collect();
            let _ = writeln!(out, "  - References: {}", refs.join(", "));
        }
    }
    let _ = writeln!(
        out,
        "\nPer ADR 0002, this issue was not closed automatically. Please verify the evidence above and close the issue (or remove `{LABEL_NEEDS_HUMAN}` and clarify remaining work)."
    );
    out
}

pub fn format_readiness_too_complex_comment(output: &ReadinessOutput) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "## Readiness Assessment: Too Complex (Needs Decomposition)\n"
    );
    let _ = writeln!(out, "{}\n", output.summary.trim());
    if let Some(rationale) = &output.complexity_rationale
        && !rationale.trim().is_empty()
    {
        let _ = writeln!(out, "### Complexity Rationale\n\n{}\n", rationale.trim());
    }
    if !output.suggested_subtasks.is_empty() {
        let _ = writeln!(out, "### Suggested Subtasks\n");
        for task in &output.suggested_subtasks {
            let _ = writeln!(out, "- {task}");
        }
        let _ = writeln!(out);
    }
    let _ = writeln!(
        out,
        "Please split or scope this issue, remove `{LABEL_NEEDS_CLARIFICATION}`, and unassign yourself when ready for implementation."
    );
    out
}

pub fn format_escalation_comment(
    reason_code: &str,
    stage: impl Into<StageId>,
    detail: &str,
    local_fix_attempts: u32,
    credits_spent: f64,
    credit_limit: Option<f64>,
) -> String {
    let stage = stage.into();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "## Human Escalation Required (`{LABEL_NEEDS_HUMAN}`)\n"
    );
    let _ = writeln!(out, "- **Stage:** `{stage}`");
    let _ = writeln!(out, "- **Reason:** `{reason_code}`");
    if local_fix_attempts > 0 {
        let _ = writeln!(out, "- **Local fix attempts:** {local_fix_attempts}");
    }
    if let Some(limit) = credit_limit {
        let _ = writeln!(
            out,
            "- **Issue AI credits:** {credits_spent:.2} / {limit:.2}"
        );
    }
    if reason_code == StageOutcome::ContractViolation.as_str()
        && let Ok(reasoning_stage) = stage.as_str().parse()
        && detail.starts_with(&dirty_worktree_prefix(reasoning_stage))
    {
        let fence = "`".repeat(backtick_fence_len(detail));
        let _ = writeln!(out, "\n### Diagnostics\n\n{fence}\n{detail}\n{fence}");
    } else if !detail.trim().is_empty() {
        let _ = writeln!(out, "\n### Diagnostics\n\n{}", detail.trim());
    }
    if stage == Stage::Implementation
        && matches!(
            reason_code,
            "remote_branch_exists" | "check_run_publish_failed" | "pr_create_failed"
        )
    {
        let _ = writeln!(
            out,
            "\nInspect the branch and check for an existing PR. If none exists, open one if appropriate, or remove the branch only after confirming it is disposable. Resolve this before clearing `{LABEL_NEEDS_HUMAN}` and unassigning yourself."
        );
    } else if matches!(
        reason_code,
        "worktree_setup_failed" | "worktree_reconstruct_failed" | "remote_branch_lookup_failed"
    ) {
        let _ = writeln!(
            out,
            "\nNo pre-existing local worktree or branch was modified. Please investigate, remove `{LABEL_NEEDS_HUMAN}`, and unassign yourself when ready for an agent to resume."
        );
    } else {
        let _ = writeln!(
            out,
            "\nThe local worktree was cleaned up without pushing an unverified branch. Please investigate, remove `{LABEL_NEEDS_HUMAN}`, and unassign yourself when ready for an agent to resume."
        );
    }
    out
}

/// Formats the Stage 3 pull request body per ADR 0002 & ADR 0003:
/// - Summary and bullets from `ImplementationOutput`
/// - Runner-verified `## Validation` section built exclusively from runner-observed
///   `checks.local_command` gate results and runner-observed `command.completed` telemetry
///   (never trusting advisory LLM `tests_run` entries)
/// - Deterministic `Closes #<issue_number>`
/// - Single-line `<!-- fabrica:trace ... -->` correlation anchor
#[allow(clippy::too_many_arguments)]
pub fn format_pr_body(
    issue_number: u64,
    trace_id: &str,
    claimed_at: DateTime<Utc>,
    impl_output: &ImplementationOutput,
    configured_local_command: Option<&str>,
    local_gate_result: Option<&LocalGateCommandResult>,
    local_fix_attempts: u32,
    observed_commands: &[ObservedCommandEvent],
) -> Result<String, MarkerError> {
    let anchor = TraceAnchor {
        v: TRACE_ANCHOR_VERSION,
        issue: issue_number,
        trace_id: trace_id.to_string(),
        claimed_at,
    };
    let trace_line = anchor.format_comment_line()?;

    let mut out = String::new();
    let _ = writeln!(out, "## Summary\n");
    let _ = writeln!(out, "{}\n", impl_output.summary.trim());

    let cleaned_bullets = clean_pr_summary_bullets(&impl_output.pr_summary_bullets);
    if !cleaned_bullets.is_empty() {
        for bullet in &cleaned_bullets {
            let _ = writeln!(out, "- {bullet}");
        }
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "## Validation\n");
    match (configured_local_command, local_gate_result) {
        (Some(cmd), Some(res)) => {
            let status = if res.passed { "PASSED" } else { "FAILED" };
            let exit_display = res
                .exit_code
                .map_or_else(|| "none".to_string(), |c| c.to_string());
            let _ = writeln!(
                out,
                "- **Runner local gate (`runner_gate`):** `{cmd}` — **{status}** (exit `{exit_display}`, {}ms, local fix attempts: {local_fix_attempts})",
                res.duration_ms
            );
        }
        (None, _) => {
            let _ = writeln!(
                out,
                "- **Runner local gate (`runner_gate`):** disabled (`checks.local_command: null`)"
            );
        }
        (Some(cmd), None) => {
            let _ = writeln!(
                out,
                "- **Runner local gate (`runner_gate`):** `{cmd}` (not executed)"
            );
        }
    }

    if !observed_commands.is_empty() {
        let _ = writeln!(out, "\n### Observed Stage Commands (`command.completed`)\n");
        for cmd in observed_commands {
            let status = if cmd.passed { "passed" } else { "failed" };
            let _ = writeln!(
                out,
                "- `{}` [{}]: {} (exit `{}`, {}ms)",
                cmd.command,
                cmd.category.as_str(),
                status,
                cmd.exit_code,
                cmd.duration_ms
            );
        }
    }

    let _ = writeln!(out, "\nCloses #{issue_number}");
    let _ = writeln!(out, "\n{trace_line}");

    Ok(out)
}

/// Replace only Fabrica's local gate entry, retaining other validation evidence and markers.
pub fn refresh_pr_validation(body: &str, validation: &str) -> String {
    let nl = if body.contains("\r\n") { "\r\n" } else { "\n" };
    let entry = format!("- **Runner local gate (`runner_gate`):** {validation}");
    let mut fence: Option<MarkdownFence> = None;
    let mut offset = 0;
    for raw in body.split_inclusive('\n') {
        offset += raw.len();
        let line = raw.trim_end_matches(['\r', '\n']);
        if let Some(active) = fence {
            if active.is_closed_by(line) {
                fence = None;
            }
        } else if let Some(open) = detect_opening_fence(line) {
            fence = Some(open);
        } else if line.trim().eq_ignore_ascii_case("## Validation") {
            let rest = body[offset..].trim_start_matches(['\r', '\n']);
            let mut suffix = rest;
            if rest.starts_with("- **Runner local gate (`runner_gate`):**") {
                suffix = rest.split_once('\n').map_or("", |(_, tail)| tail);
                let observed = suffix.trim_start_matches(['\r', '\n']);
                if observed.starts_with("### Observed Stage Commands (`command.completed`)")
                    && let Some((_, commands)) = observed.split_once('\n')
                {
                    suffix = commands.trim_start_matches(['\r', '\n']);
                    while suffix.starts_with("- `")
                        && suffix
                            .lines()
                            .next()
                            .is_some_and(|s| s.contains(" (exit `"))
                    {
                        suffix = suffix.split_once('\n').map_or("", |(_, tail)| tail);
                    }
                }
            }
            let prefix = body[..offset].trim_end_matches(['\r', '\n']);
            return format!(
                "{prefix}{nl}{nl}{entry}{nl}{nl}{}",
                suffix.trim_start_matches(['\r', '\n'])
            );
        }
    }
    format!("{body}{nl}{nl}## Validation{nl}{nl}{entry}{nl}")
}

fn normalize_single_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for segment in raw.split(['\r', '\n']) {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(trimmed);
    }
    out
}

/// Normalizes a PR title by trimming whitespace and collapsing any embedded
/// line breaks (`\r` / `\n`) into single ASCII spaces. Returns `None` when empty.
pub fn clean_pr_title(title: &str) -> Option<String> {
    let normalized = normalize_single_line(title);
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

/// Cleans PR summary bullet entries by collapsing embedded line breaks (`\r` / `\n`)
/// into single spaces, trimming whitespace, stripping redundant leading Markdown bullet
/// markers (`- ` / `* `), and dropping empty entries.
pub fn clean_pr_summary_bullets(bullets: &[String]) -> Vec<String> {
    bullets
        .iter()
        .filter_map(|b| {
            let normalized = normalize_single_line(b);
            if normalized.is_empty() || normalized == "-" || normalized == "*" {
                return None;
            }
            let stripped = normalized
                .strip_prefix("- ")
                .or_else(|| normalized.strip_prefix("* "))
                .map_or(normalized.as_str(), str::trim);
            if stripped.is_empty() {
                None
            } else {
                Some(stripped.to_string())
            }
        })
        .collect()
}

fn is_summary_section_boundary(trimmed: &str) -> bool {
    trimmed.starts_with("# ")
        || trimmed.starts_with("## ")
        || trimmed.starts_with("<!--")
        || CLOSING_FOOTER_LINE_RE.is_match(trimmed)
}

/// Refreshes the `## Summary` section of `existing_body` with `summary_bullets` while preserving
/// all runner-managed and surrounding sections (`## Validation`, `Closes #N`,
/// `<!-- fabrica:trace ... -->`, and any other headings or structured blocks) verbatim.
///
/// Returns `None` when `summary_bullets` contains no non-empty bullet entries.
pub fn refresh_pr_body_summary(existing_body: &str, summary_bullets: &[String]) -> Option<String> {
    let cleaned = clean_pr_summary_bullets(summary_bullets);
    if cleaned.is_empty() {
        return None;
    }

    let nl = if existing_body.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut new_summary = String::new();
    new_summary.push_str("## Summary");
    new_summary.push_str(nl);
    new_summary.push_str(nl);
    for bullet in &cleaned {
        new_summary.push_str("- ");
        new_summary.push_str(bullet);
        new_summary.push_str(nl);
    }

    let mut active_fence: Option<MarkdownFence> = None;
    let mut summary_start: Option<usize> = None;
    let mut summary_end: Option<usize> = None;
    let mut offset = 0usize;

    for raw_line in existing_body.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim();

        if let Some(fence) = active_fence {
            if fence.is_closed_by(line) {
                active_fence = None;
            }
            continue;
        }

        if let Some(fence) = detect_opening_fence(line) {
            active_fence = Some(fence);
            continue;
        }

        if summary_start.is_none() {
            if trimmed.eq_ignore_ascii_case("## summary") {
                summary_start = Some(line_start);
            }
        } else if is_summary_section_boundary(trimmed) {
            summary_end = Some(line_start);
            break;
        }
    }

    if let Some(start) = summary_start {
        let end = summary_end.unwrap_or(existing_body.len());
        let prefix = &existing_body[..start];
        let suffix = &existing_body[end..];
        let mut out = String::with_capacity(prefix.len() + new_summary.len() + suffix.len() + 4);
        out.push_str(prefix);
        out.push_str(&new_summary);
        if !suffix.is_empty() {
            out.push_str(nl);
            out.push_str(suffix);
        }
        Some(out)
    } else if existing_body.trim().is_empty() {
        Some(new_summary)
    } else {
        let rest = existing_body.trim_start_matches(['\r', '\n']);
        let mut out = String::with_capacity(new_summary.len() + rest.len() + 4);
        out.push_str(&new_summary);
        out.push_str(nl);
        out.push_str(rest);
        Some(out)
    }
}

/// Resolves a deterministic PR title from `ImplementationOutput` and issue metadata.
pub fn resolve_pr_title(
    impl_output: &ImplementationOutput,
    issue_number: u64,
    issue_title: &str,
) -> String {
    if let Some(title) = impl_output.pr_title.as_deref().and_then(clean_pr_title) {
        return title;
    }
    if let Some(commit) = impl_output
        .commit_summary
        .as_deref()
        .and_then(clean_pr_title)
    {
        return commit;
    }
    let fallback_title = clean_pr_title(issue_title).unwrap_or_default();
    format!("feat: resolve #{issue_number}: {fallback_title}")
}

// ---------- Outbound contract port traits ----------

/// RAII handle for an isolated Git worktree (detached or feature branch).
/// Dropping the handle removes the worktree (and local feature branch if applicable).
pub trait WorktreeLease: Send + Sync {
    fn path(&self) -> &Path;
    fn base_sha(&self) -> &str;
    fn branch(&self) -> Option<&str>;
    fn reaped_worktrees(&self) -> &[crate::worktree::ReapedWorktree] {
        &[]
    }
    fn cleanup(self: Box<Self>) -> Result<(), AgentPortError>;
}

/// Evidence about the Git push credential, not permission to merge the resulting PR.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WorkflowPushCapability {
    Verified,
    Missing,
    #[default]
    Unknown,
}

/// Outbound port for GitHub issue/PR queries and mutations (implemented by `fabrica-github`).
pub trait GitHubAgentPort: Send + Sync {
    /// Read uncached ADR 0023 evidence with the identity that would dispatch the write.
    fn delivery_evidence<'a>(
        &'a self,
        repo: &'a str,
        branch: &'a str,
        config: &'a FabricaConfig,
    ) -> BoxFuture<'a, Result<crate::delivery::DeliveryEvidence, AgentPortError>>;

    /// One fresh page: pending in all states or open regardless of labels.
    fn delivery_page<'a>(
        &'a self,
        _repo: &'a str,
        _author: &'a str,
        _scan: DeliveryScan,
        _cursor: Option<&'a DeliveryCursor>,
    ) -> BoxFuture<'a, Result<DeliveryPage, AgentPortError>> {
        Box::pin(async {
            Err(AgentPortError::GitHub(
                "delivery discovery unavailable".into(),
            ))
        })
    }

    fn delivery_pr<'a>(
        &'a self,
        _repo: &'a str,
        _number: u64,
        _fields: NativeFields,
    ) -> BoxFuture<'a, Result<DeliveryPr, AgentPortError>> {
        Box::pin(async { Err(AgentPortError::GitHub("delivery PR unavailable".into())) })
    }

    /// One attempt only. The caller must re-read the request even after an error.
    fn withdraw_delivery<'a>(
        &'a self,
        _node_id: &'a str,
        _action: crate::delivery::Withdrawal,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        Box::pin(async { Err(AgentPortError::GitHub("withdrawal unavailable".into())) })
    }

    fn delivery_retry_after(&self) -> Duration {
        Duration::ZERO
    }

    /// Never retry an ambiguous append; the next poll reads the entire conversation.
    fn record_delivery_comment<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<Option<NonZeroU64>, AgentPortError>> {
        self.comment_issue_with_id(repo, number, body)
    }

    fn delivery_branch<'a>(
        &'a self,
        _repo: &'a str,
        _branch: &'a str,
        _commit: &'a str,
    ) -> BoxFuture<'a, Result<DeliveryBranch, AgentPortError>> {
        Box::pin(async { Err(AgentPortError::GitHub("delivery branch unavailable".into())) })
    }

    /// Uncached, complete checks with provider identity, verified against the requested SHA.
    fn delivery_checks<'a>(
        &'a self,
        _repo: &'a str,
        _sha: &'a str,
        _include_statuses: bool,
    ) -> BoxFuture<'a, Result<Vec<DeliveryCheck>, AgentPortError>> {
        Box::pin(async { Err(AgentPortError::GitHub("delivery checks unavailable".into())) })
    }

    /// Verify the repository, revision, run ID and every job's attempt before returning.
    fn delivery_run<'a>(
        &'a self,
        _repo: &'a str,
        _sha: &'a str,
        _run_id: u64,
    ) -> BoxFuture<'a, Result<DeliveryRun, AgentPortError>> {
        Box::pin(async { Err(AgentPortError::GitHub("delivery run unavailable".into())) })
    }

    /// Full, redacted log for a specific job, never the latest run's aggregate log.
    fn delivery_job_log<'a>(
        &'a self,
        _repo: &'a str,
        _job_id: u64,
    ) -> BoxFuture<'a, Result<String, AgentPortError>> {
        Box::pin(async {
            Err(AgentPortError::GitHub(
                "delivery job log unavailable".into(),
            ))
        })
    }

    fn delivery_is_ancestor<'a>(
        &'a self,
        _repo: &'a str,
        _ancestor: &'a str,
        _descendant: &'a str,
    ) -> BoxFuture<'a, Result<bool, AgentPortError>> {
        Box::pin(async {
            Err(AgentPortError::GitHub(
                "delivery ancestry unavailable".into(),
            ))
        })
    }

    fn delivery_issue<'a>(
        &'a self,
        _repo: &'a str,
        _number: u64,
    ) -> BoxFuture<'a, Result<DeliveryIssue, AgentPortError>> {
        Box::pin(async { Err(AgentPortError::GitHub("delivery issue unavailable".into())) })
    }

    fn get_parent_chain<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Vec<u64>, AgentPortError>>;

    fn latest_label_application<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        label: &'a str,
    ) -> BoxFuture<'a, Result<Option<LabelApplication>, AgentPortError>>;

    fn list_assigned_open_issues<'a>(
        &'a self,
        repo: &'a str,
        assignee: &'a str,
    ) -> BoxFuture<'a, Result<Vec<AgentIssue>, AgentPortError>>;

    fn list_open_prs<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Vec<AgentPullRequest>, AgentPortError>>;

    /// Fresh candidates for a pushed branch across all bases. Reject partial results
    /// and flag missing or foreign repository evidence as a fork.
    fn open_prs_for_head_uncached<'a>(
        &'a self,
        repo: &'a str,
        head: &'a str,
    ) -> BoxFuture<'a, Result<Vec<AgentPullRequest>, AgentPortError>>;

    /// Fresh, unfiltered open issues and PRs (including drafts). Never return a partial list.
    fn followup_open_work<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Vec<AgentIssue>, AgentPortError>>;

    fn get_issue_uncached<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<AgentIssue, AgentPortError>>;

    fn get_issue_comments<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Vec<AgentIssueComment>, AgentPortError>>;

    fn get_issue_assignment_timeline<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Vec<IssueAssignmentEvent>, AgentPortError>>;

    fn get_issue_triage_timestamp<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Option<DateTime<Utc>>, AgentPortError>>;

    /// One uncached, single-attempt timeline read outside the backlog lease.
    fn deferral_triage<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<Option<TriageObservation>, AgentPortError>>;

    fn add_issue_assignees<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        assignees: &'a [String],
    ) -> BoxFuture<'a, Result<(), AgentPortError>>;

    fn remove_issue_assignees<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        assignees: &'a [String],
    ) -> BoxFuture<'a, Result<(), AgentPortError>>;

    fn add_issue_labels<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        labels: &'a [String],
    ) -> BoxFuture<'a, Result<(), AgentPortError>>;

    fn remove_issue_label<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        label: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>>;

    fn comment_issue<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>>;

    /// Never replay an ambiguous POST. Reconcile from conversation history first.
    fn comment_issue_once<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>> {
        self.comment_issue(repo, issue_number, body)
    }

    /// Post once, returning the REST comment ID when available from that write.
    /// A successful write without metadata must not be retried or looked up.
    fn comment_issue_with_id<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<Option<NonZeroU64>, AgentPortError>> {
        Box::pin(async move {
            self.comment_issue(repo, issue_number, body).await?;
            Ok(None)
        })
    }

    fn create_pull_request<'a>(
        &'a self,
        repo: &'a str,
        title: &'a str,
        body: &'a str,
        head: &'a str,
        base: &'a str,
        draft: bool,
    ) -> BoxFuture<'a, Result<CreatedPullRequest, AgentPortError>>;

    fn mark_pr_ready_for_review<'a>(
        &'a self,
        node_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<DraftTransitionOutcome, AgentPortError>>;

    fn convert_pr_to_draft<'a>(
        &'a self,
        node_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<DraftTransitionOutcome, AgentPortError>>;

    fn request_pr_reviewers<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        reviewer: &'a str,
    ) -> BoxFuture<'a, Result<ReviewRequestOutcome, AgentPortError>>;

    fn update_pull_request<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        title: Option<&'a str>,
        body: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), AgentPortError>>;

    fn resolve_human_owner<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
        backlog_issue_number: Option<u64>,
        agent_logins: &'a [String],
    ) -> BoxFuture<'a, Result<HumanOwnerResolution, AgentPortError>>;

    fn get_pr_uncached<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<AgentPullRequestDetail, AgentPortError>>;

    fn get_pr_reviews<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<PrReview>, AgentPortError>>;

    fn get_pr_review_threads<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<PrReviewThread>, AgentPortError>>;

    /// Uncached, complete REST inventory, including replies and the owning review IDs.
    fn get_pr_review_comments<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<ReviewCommentSource>, AgentPortError>>;

    fn submit_pr_review<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        request: &'a ReviewSubmissionRequest,
    ) -> BoxFuture<'a, Result<ReviewSubmissionOutcome, AgentPortError>>;

    /// Attempt at most one targeted dismissal, reconciling against fresh reviews before returning.
    fn dismiss_pr_review<'a>(
        &'a self,
        _repo: &'a str,
        _pr_number: u64,
        _request: &'a ReviewDismissalRequest,
        _policy: &'a TrustedActorPolicy,
    ) -> BoxFuture<'a, Result<ReviewDismissalOutcome, AgentPortError>> {
        Box::pin(async { Ok(ReviewDismissalOutcome::DeniedOrUnsupported { status_code: None }) })
    }

    fn reply_to_review_thread<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        thread_id: &'a str,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>>;

    fn resolve_review_thread<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        thread_id: &'a str,
    ) -> BoxFuture<'a, Result<(), AgentPortError>>;

    fn get_pr_conversation_comments<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<PrConversationComment>, AgentPortError>>;

    fn get_needs_human_unlabel_events<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<Vec<NeedsHumanUnlabelEvent>, AgentPortError>>;

    /// Read both complete timelines. Missing queue entry or ambiguous transitions are errors.
    fn review_wait_history<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
        issue: u64,
    ) -> BoxFuture<'a, Result<ReviewWaitHistory, AgentPortError>>;

    /// Complete, uncached, oldest-first label history for an issue or PR.
    fn needs_human_history<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<Vec<NeedsHumanEvent>, AgentPortError>>;

    /// Checks whether `username` holds repository `write`, `maintain`, or `admin` permission.
    fn user_has_write_permission<'a>(
        &'a self,
        repo: &'a str,
        username: &'a str,
    ) -> BoxFuture<'a, Result<bool, AgentPortError>> {
        let _ = (repo, username);
        Box::pin(async { Ok(false) })
    }

    /// Publish only under the authenticated App's identity. Preserve HTTP status for mode policy.
    fn upsert_check_run<'a>(
        &'a self,
        _repo: &'a str,
        _request: &'a CheckRunRequest<'a>,
    ) -> BoxFuture<'a, Result<CheckRunResult, CheckRunError>> {
        Box::pin(async {
            Err(CheckRunError {
                http_status: None,
                details: "Check Run publication is not supported by this adapter".into(),
            })
        })
    }

    fn get_check_runs<'a>(
        &'a self,
        repo: &'a str,
        git_ref: &'a str,
        include_commit_statuses: bool,
        mode: CiReadMode,
    ) -> BoxFuture<'a, Result<Vec<CheckRunInfo>, AgentPortError>>;

    fn get_failed_run_logs<'a>(
        &'a self,
        repo: &'a str,
        run_id: u64,
    ) -> BoxFuture<'a, Result<String, AgentPortError>>;

    fn get_workflow_run_attempt<'a>(
        &'a self,
        repo: &'a str,
        run_id: u64,
    ) -> BoxFuture<'a, Result<u32, AgentPortError>>;

    fn rerun_failed_workflow<'a>(
        &'a self,
        repo: &'a str,
        run_id: u64,
    ) -> BoxFuture<'a, Result<(), AgentPortError>>;

    fn merge_pull_request<'a>(
        &'a self,
        repo: &'a str,
        pr_number: u64,
        strategy: MergeStrategy,
        expected_head_sha: &'a str,
    ) -> BoxFuture<'a, Result<MergePullRequestResult, AgentPortError>>;

    fn close_issue<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<(), AgentPortError>>;

    /// Close a replaced parent as `not_planned`, never as a satisfied prerequisite.
    fn close_superseded_issue<'a>(
        &'a self,
        repo: &'a str,
        issue_number: u64,
    ) -> BoxFuture<'a, Result<(), AgentPortError>>;

    /// Uncached issues (including closed issues) updated since the given time.
    fn list_issues_updated_since<'a>(
        &'a self,
        repo: &'a str,
        posted: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<Vec<AgentIssue>, AgentPortError>>;

    /// Do not replay an ambiguous POST. The next attempt reconciles by marker first.
    fn create_decomposition_child<'a>(
        &'a self,
        repo: &'a str,
        title: &'a str,
        body: &'a str,
        labels: &'a [String],
        issue_type: Option<&'a str>,
    ) -> BoxFuture<'a, Result<CreatedIssue, AgentPortError>>;

    /// Replaying an existing link or removing an absent blocker is idempotent.
    fn apply_issue_link<'a>(
        &'a self,
        repo: &'a str,
        link: IssueLinkMutation,
    ) -> BoxFuture<'a, Result<(), AgentPortError>>;

    fn create_issue<'a>(
        &'a self,
        repo: &'a str,
        title: &'a str,
        body: &'a str,
        labels: &'a [String],
        assignees: &'a [String],
    ) -> BoxFuture<'a, Result<CreatedIssue, AgentPortError>>;

    /// Do not retry a potentially successful POST after an ambiguous response.
    fn create_issue_once<'a>(
        &'a self,
        repo: &'a str,
        title: &'a str,
        body: &'a str,
        labels: &'a [String],
        assignees: &'a [String],
    ) -> BoxFuture<'a, Result<CreatedIssue, AgentPortError>>;

    /// Check the same provider used by `current_git_push_token`, never the stage credential.
    fn workflow_push_capability<'a>(
        &'a self,
        _repo: &'a str,
    ) -> BoxFuture<'a, WorkflowPushCapability> {
        Box::pin(async { WorkflowPushCapability::Unknown })
    }

    /// Returns the live Git push token (for example an auto-refreshed GitHub App installation
    /// token), or `Ok(None)` when the runner should fall back to static `RunnerContext::gh_token`.
    fn current_git_push_token(
        &self,
    ) -> BoxFuture<'_, Result<Option<SecretString>, AgentPortError>> {
        Box::pin(async { Ok(None) })
    }
}

/// Feature delivery rechecks its decision against the exact document being
/// patched. No I/O is allowed between the server-time fence and the write.
pub trait Tier3ClaimGuard: Sync {
    fn revalidate<'a>(
        &'a self,
        scan: &'a BacklogScanSnapshot,
        owners: &'a BacklogOwners,
    ) -> BoxFuture<'a, Result<Option<ClaimConwipLimit>, AgentPortError>>;

    fn permits_write(&self, server_date: Option<DateTime<Utc>>) -> bool;
}

#[derive(Clone, Copy)]
pub enum ClaimCheck<'a> {
    Priority { extra_pr_only_count: usize },
    Guarded(&'a dyn Tier3ClaimGuard),
}

/// Live Stage 6 evidence fence for an unowned handoff row.
pub trait HandoffGuard: Sync {
    fn revalidate(&self) -> BoxFuture<'_, Result<bool, AgentPortError>>;
}

/// Outbound port for ADR 0004 & ADR 0019 backlog scanning and locked mutations (implemented by `fabrica-github`).
pub trait BacklogPort: Send + Sync {
    /// Open issues with this label on valid rows, regardless of claim eligibility.
    fn list_labeled_backlog_items<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
        label: &'a str,
    ) -> BoxFuture<'a, Result<Vec<LabeledBacklogItem>, AgentPortError>>;

    /// Includes blocked and owned rows, not just Stage 1 candidates.
    fn prerequisite_edges<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
    ) -> BoxFuture<'a, Result<BTreeMap<u64, Vec<u64>>, AgentPortError>>;

    fn scan_backlog<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
        dependency_source: DependencySource,
        corr: &'a CorrelationContext,
    ) -> BoxFuture<'a, Result<BacklogScanResult, AgentPortError>>;

    fn apply_mutation<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
        config: &'a FabricaConfig,
        mutation: &'a BacklogMutation,
        corr: &'a CorrelationContext,
    ) -> BoxFuture<'a, Result<BacklogMutationStatus, AgentPortError>>;

    /// Recheck the held PR and issue under the lease before each outcome change.
    fn apply_handoff_mutation<'a>(
        &'a self,
        _repo: &'a str,
        _target: &'a BacklogTarget,
        _config: &'a FabricaConfig,
        _mutation: &'a BacklogMutation,
        _guard: &'a dyn HandoffGuard,
        _corr: &'a CorrelationContext,
    ) -> BoxFuture<'a, Result<BacklogMutationStatus, AgentPortError>> {
        Box::pin(async {
            Err(AgentPortError::Backlog(
                "guarded handoffs unsupported".into(),
            ))
        })
    }

    /// Applies a Stage 1 Tier 3 claim with the ordinary PR-only count or a
    /// mandatory recheck under the backlog lease (ADR 0035).
    fn apply_claim_mutation<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
        config: &'a FabricaConfig,
        mutation: &'a BacklogMutation,
        check: ClaimCheck<'a>,
        corr: &'a CorrelationContext,
    ) -> BoxFuture<'a, Result<BacklogMutationStatus, AgentPortError>> {
        if matches!(check, ClaimCheck::Guarded(_)) {
            return Box::pin(async {
                Err(AgentPortError::Backlog("guarded claims unsupported".into()))
            });
        }
        self.apply_mutation(repo, target, config, mutation, corr)
    }

    /// Read all valid row priorities alongside the caller's owned items without resolving prerequisites.
    fn tier1_backlog<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
        owner_login: &'a str,
    ) -> BoxFuture<'a, Result<Tier1Backlog, AgentPortError>>;

    fn list_owned_backlog_issues<'a>(
        &'a self,
        repo: &'a str,
        target: &'a BacklogTarget,
        owner_login: &'a str,
    ) -> BoxFuture<'a, Result<Vec<EligibleBacklogItem>, AgentPortError>> {
        Box::pin(async move { Ok(self.tier1_backlog(repo, target, owner_login).await?.owned) })
    }

    /// Probes the target repository's GitHub host for ADR 0019 native work-graph capabilities
    /// (for example when a config reload transitions `backlog.dependency_source` from `table` to
    /// `merged` or `native` after startup skipped probing).
    fn probe_work_graph_capabilities<'a>(
        &'a self,
        _repo: &'a str,
    ) -> BoxFuture<'a, Result<WorkGraphCapabilities, AgentPortError>> {
        Box::pin(async {
            Ok(WorkGraphCapabilities {
                repo_owner_type: RepoOwnerType::User,
                blocked_by: true,
                blocked_by_unavailable_reason: None,
            })
        })
    }
}

/// Outbound port for `origin/main` reads, worktrees, and branch push (implemented by `fabrica-git`).
pub trait GitWorkspacePort: Send + Sync {
    fn verification_base(&self, _head: &str) -> Result<String, AgentPortError> {
        Err(AgentPortError::Git("verification base unavailable".into()))
    }

    fn verification_checkout(
        &self,
        _sha: &str,
        _overlay: Option<(&str, &str)>,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError> {
        Err(AgentPortError::Git(
            "verification checkout unavailable".into(),
        ))
    }

    /// Refreshes `origin/main` and returns raw `.fabrica/config.yml` contents if present on `origin/main`.
    fn refresh_origin_main_config(&self) -> Result<Option<String>, AgentPortError>;

    /// Fetches `origin/main` and returns its commit SHA for optional update-boundary checks.
    fn fetch_origin_main_sha(&self) -> Result<Option<String>, AgentPortError> {
        Ok(None)
    }

    fn load_prompt_overrides(
        &self,
        prompts_dir: &str,
        stage: ReasoningStage,
    ) -> Result<PromptOverrides, AgentPortError>;

    fn origin_adr_blobs(&self) -> Result<BTreeMap<String, String>, AgentPortError>;

    fn load_scoped_guides(
        &self,
        changed_files: &[String],
    ) -> Result<ScopedGuideSources, AgentPortError>;

    fn read_origin_main_file(&self, relative_path: &str) -> Option<String>;

    /// Prunes dead/orphaned Fabrica-owned worktrees belonging to the current agent identity
    /// (plus `git worktree prune`). Called once on runner startup.
    fn reap_stale_worktrees(&self) -> Result<Vec<crate::worktree::ReapedWorktree>, AgentPortError> {
        Ok(Vec::new())
    }

    fn create_detached_readiness_worktree(
        &self,
        label: &str,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError>;

    fn create_detached_review_worktree(
        &self,
        pr_number: u64,
        head_sha: &str,
        head_ref: &str,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError>;

    /// Reads the exact `refs/heads/<branch>` on origin. Only confirmed absence returns `Ok(None)`.
    fn remote_branch_sha(&self, branch: &str) -> Result<Option<String>, AgentPortError>;

    /// Delete only the named remote head at the exact expected revision, without a checkout.
    fn delete_remote_branch(&self, branch: &str, expected_sha: &str) -> Result<(), AgentPortError>;

    /// Whether the effective origin push destination uses the supplied HTTPS token for `repo`.
    fn uses_push_token_for(&self, repo: &str) -> bool;

    fn create_feature_worktree(
        &self,
        issue_number: u64,
        title_or_slug: &str,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError>;

    fn reconstruct_remote_pr_worktree(
        &self,
        remote_branch: &str,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError>;

    fn compute_pr_diff(
        &self,
        workdir: &Path,
        base_branch: &str,
        head_sha: &str,
    ) -> Result<PrDiffSnapshot, AgentPortError>;

    /// Full original PR evidence from the verified delivery SHAs, independent of live refs.
    fn recover_pr_diff(
        &self,
        pr_number: u64,
        target_sha: &str,
        head_sha: &str,
    ) -> Result<PrDiffSnapshot, AgentPortError>;

    fn current_head_sha(&self, workdir: &Path) -> Result<String, AgentPortError>;

    /// Checks the index, unstaged changes and untracked files before reusing a worktree.
    fn is_working_tree_clean(&self, workdir: &Path) -> Result<bool, AgentPortError>;

    /// Commit only the named tracked files, treating paths literally, without pushing.
    fn commit_tracked_paths(
        &self,
        workdir: &Path,
        paths: &[&str],
        message: &str,
    ) -> Result<(), AgentPortError>;

    /// Pin the target repository's default tip and check ancestry without a feature checkout.
    fn stage5c_target(
        &self,
        pr_number: u64,
        head_sha: &str,
        head_ref: &str,
    ) -> Result<Stage5cTarget, AgentPortError>;

    fn is_sync_target_ancestor(
        &self,
        workdir: &Path,
        target_sha: &str,
    ) -> Result<bool, AgentPortError>;

    fn merge_sync_target(
        &self,
        workdir: &Path,
        target_sha: &str,
    ) -> Result<MergeOriginMainResult, AgentPortError>;

    fn abort_merge(&self, workdir: &Path) -> Result<(), AgentPortError>;

    fn push_branch(
        &self,
        workdir: &Path,
        branch: &str,
        gh_token: Option<&SecretString>,
    ) -> Result<(), AgentPortError>;
}

/// Outbound port for executing Copilot CLI stages (implemented by `fabrica-copilot`).
pub trait StageRunnerPort: Send + Sync {
    fn execute_stage<'a>(
        &'a self,
        config: &'a FabricaConfig,
        request: &'a StageRunRequest,
        issue_budget: &'a mut IssueCreditBudget,
    ) -> BoxFuture<'a, Result<StageRunResult, StageRunError>>;
}

/// Outbound port for executing the deterministic pre-push `checks.local_command` gate.
pub trait LocalCheckRunnerPort: Send + Sync {
    fn run_nextest<'a>(
        &'a self,
        _workdir: &'a Path,
        _suite: &'a crate::config::RustTestSuite,
        _list: bool,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<crate::test_validity::CommandOutput, AgentPortError>> {
        Box::pin(async { Err(AgentPortError::LocalCheck("nextest unavailable".into())) })
    }

    fn run_local_check<'a>(
        &'a self,
        workdir: &'a Path,
        command: &'a str,
        timeout: Duration,
        cache_state: CacheState,
        config: &'a FabricaConfig,
    ) -> BoxFuture<'a, Result<LocalGateCommandResult, AgentPortError>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftEventKind {
    Queued,
    Withdrawn,
    Draft,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftEvent {
    pub id: String,
    pub actor: String,
    pub kind: DraftEventKind,
    pub at: DateTime<Utc>,
}

/// One uncached GitHub view of the PR, its unique local closing issue and
/// complete queue/Draft history in timeline order.
pub struct PromotionSnapshot {
    pub detail: AgentPullRequestDetail,
    pub default_branch: String,
    pub base_sha: String,
    pub issue_open: bool,
    pub issue_labels: Vec<String>,
    pub assignees: Vec<String>,
    pub backlog_owner: Option<String>,
    pub delivery_pending: bool,
    pub blocking_review: bool,
    pub history: Vec<DraftEvent>,
}

/// One request per call, with no retries, token minting or implicit hydration.
/// Oversized CI responses must fail rather than return partial evidence.
pub trait ObservationPort: Send + Sync {
    fn policy_revision<'a>(
        &'a self,
        repo: &'a str,
        branch: &'a str,
    ) -> BoxFuture<'a, Result<String, AgentPortError>>;

    fn open_page<'a>(
        &'a self,
        repo: &'a str,
        page: u32,
    ) -> BoxFuture<'a, Result<Vec<AgentPullRequest>, AgentPortError>>;

    fn pull_request<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
    ) -> BoxFuture<'a, Result<AgentPullRequest, AgentPortError>>;

    fn checks<'a>(
        &'a self,
        repo: &'a str,
        head: &'a str,
        kind: CiCheckKind,
        mode: CiReadMode,
    ) -> BoxFuture<'a, Result<Vec<CheckRunInfo>, AgentPortError>>;

    fn promotion_snapshot<'a>(
        &'a self,
        repo: &'a str,
        number: u64,
        backlog: Option<u64>,
    ) -> BoxFuture<'a, Result<PromotionSnapshot, AgentPortError>>;

    /// The only reconciliation write. Even success requires live verification.
    fn promote<'a>(
        &'a self,
        node_id: &'a str,
    ) -> BoxFuture<'a, Result<DraftTransitionOutcome, AgentPortError>>;

    /// Includes shared foreground throttling and the reserved quota for liveness.
    fn retry_after(&self) -> Duration;

    /// Admission must leave capacity for the mutation and complete read-back.
    fn has_promotion_budget(&self) -> bool;
}

/// Outbound runtime port for time, cancellable sleeps, jitter, and shutdown polling.
pub trait AgentRuntimePort: Send + Sync {
    fn now_utc(&self) -> DateTime<Utc>;
    fn is_shutdown(&self) -> bool;
    /// Sleeps for `duration`, returning `true` if interrupted early by shutdown.
    fn sleep_or_shutdown(&self, duration: Duration) -> BoxFuture<'_, bool>;
    /// Returns randomized claim verification jitter duration (typically 500–1500ms).
    fn claim_jitter_duration(&self) -> Duration;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::{
        ImplementationStatus, ReadinessQuestion, ReadinessVerdict, ResolutionEvidence,
        TestRunRecord,
    };
    use crate::telemetry::compute_issue_trace_id;
    use chrono::TimeZone;

    fn make_issue(number: u64, labels: &[&str], assignees: &[&str]) -> AgentIssue {
        AgentIssue {
            number,
            database_id: None,
            issue_type: None,
            title: format!("Issue #{number}"),
            body: "Spec".to_string(),
            state: "open".to_string(),
            state_reason: None,
            created_at: None,
            author: Some(Actor::human("alice")),
            author_user_type: Some(ActorUserType::User),
            labels: labels.iter().map(|s| (*s).to_string()).collect(),
            assignees: assignees.iter().map(|s| (*s).to_string()).collect(),
            is_pull_request: false,
        }
    }

    fn make_pr(number: u64, head_ref: &str, body: &str) -> AgentPullRequest {
        AgentPullRequest {
            number,
            closing_issues: None,
            node_id: None,
            is_draft: false,
            title: format!("PR #{number}"),
            body: body.to_string(),
            state: "open".to_string(),
            head_ref: head_ref.to_string(),
            head_sha: "a".repeat(40),
            base_ref: "main".to_string(),
            author: Some("agent-alpha".to_string()),
            author_user_type: None,
            is_fork: false,
            labels: vec!["needs-review".to_string()],
            assignees: vec![],
        }
    }

    #[test]
    fn tier3_eligibility_rejects_assigned_closed_pr_and_blocking_labels() {
        assert!(is_issue_eligible_for_tier3_claim(&make_issue(
            11,
            &["enhancement"],
            &[]
        )));
        assert!(!is_issue_eligible_for_tier3_claim(&make_issue(
            11,
            &["needs-triage"],
            &[]
        )));
        assert!(!is_issue_eligible_for_tier3_claim(&make_issue(
            11,
            &["Needs-Clarification"],
            &[]
        )));
        assert!(!is_issue_eligible_for_tier3_claim(&make_issue(
            11,
            &["needs-human"],
            &[]
        )));
        assert!(!is_issue_eligible_for_tier3_claim(&make_issue(
            11,
            &["blocked"],
            &[]
        )));
        assert!(!is_issue_eligible_for_tier3_claim(&make_issue(
            11,
            &[],
            &["agent-a"]
        )));

        let mut closed = make_issue(11, &[], &[]);
        closed.state = "closed".to_string();
        assert!(!is_issue_eligible_for_tier3_claim(&closed));
    }

    const PREFER: EffectiveConflictPolicy = EffectiveConflictPolicy::Prefer {
        max_deferral_age: chrono::TimeDelta::seconds(60),
    };

    fn backlog_item(issue_number: u64, tags: &[&str]) -> EligibleBacklogItem {
        EligibleBacklogItem {
            issue_number,
            subsystems: tags.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn tier3_ranking_counts_issues_not_owners_or_tags_and_stops_at_five() {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 11 | #11 One | `API`, `db`, `UI` | @agent-alpha | | None |
| 12 | #12 Two | `api`, `db` | @agent-alpha | | None |
| 13 | #13 Three | `api`, `cli` | @agent-alpha | | None |
";
        let doc = crate::backlog::parse_backlog_document(body, None).unwrap();
        let mut owned = Tier1Backlog::from_document(&doc, "agent-alpha").owned;
        // Scores [3, 2, 1, 1, 3]; the sixth issue would score zero.
        let mut eligible = [
            backlog_item(60, &["api"]),
            backlog_item(50, &["DB"]),
            backlog_item(40, &["ui", "UI"]),
            backlog_item(30, &["cli"]),
            backlog_item(20, &["api", "db"]),
            backlog_item(10, &["docs"]),
        ];
        for _ in 0..3 {
            assert_eq!(
                rank_tier3_candidates(PREFER, &eligible, Some(&owned)),
                Some(Tier3Choice {
                    first: &eligible[0],
                    proposed: &eligible[2],
                    bypassed: &eligible[..2],
                })
            );
            owned.rotate_left(1);
        }
        eligible.swap(4, 5);
        eligible[5].subsystems.clear();
        let choice = rank_tier3_candidates(PREFER, &eligible, Some(&owned)).unwrap();
        assert_eq!(choice.proposed.issue_number, 10);
        assert_eq!(choice.bypassed, &eligible[..4]);
    }

    #[test]
    fn tier3_ranking_deduplicates_owned_issues_and_keeps_priority_on_ties() {
        let eligible = [backlog_item(9, &["a"]), backlog_item(2, &["b", "c"])];
        let owned = [
            backlog_item(11, &["a"]),
            backlog_item(12, &["B", "C"]),
            backlog_item(12, &["b"]),
            backlog_item(13, &["a"]),
        ];
        let tied = rank_tier3_candidates(PREFER, &eligible, Some(&owned[..3])).unwrap();
        assert_eq!(tied.proposed, &eligible[0]);
        assert_eq!(tied.bypassed, []);
        let choice = rank_tier3_candidates(PREFER, &eligible, Some(&owned)).unwrap();
        assert_eq!(choice.proposed, &eligible[1]);
        assert_eq!(choice.bypassed, &eligible[..1]);
        assert_eq!(rank_tier3_candidates(PREFER, &[], Some(&owned)), None);
    }

    #[test]
    fn tier3_ranking_falls_back_for_off_or_incomplete_evidence() {
        let eligible = [
            backlog_item(1, &["api"]),
            backlog_item(2, &["docs"]),
            backlog_item(3, &[" ", "None", "-"]),
        ];
        let owned = [backlog_item(4, &["api"]), backlog_item(5, &[])];
        let complete = Some(&owned[..1]);
        let candidates = &eligible[..2];
        let preferred = rank_tier3_candidates(PREFER, candidates, complete).unwrap();
        assert_eq!(preferred.proposed, &eligible[1]);
        for (policy, rows, inventory) in [
            (EffectiveConflictPolicy::Off, candidates, complete),
            (PREFER, candidates, None),
            (PREFER, candidates, Some(&owned[..])),
            (PREFER, &eligible[..], complete),
            (PREFER, candidates, Some(&[][..])),
        ] {
            let choice = rank_tier3_candidates(policy, rows, inventory).unwrap();
            assert_eq!(choice.first, &eligible[0]);
            assert_eq!(choice.proposed, choice.first);
            assert_eq!(choice.bypassed, []);
        }
    }

    #[test]
    fn tier1_ranks_valid_rows_independently_of_ownership_and_prerequisites() {
        let body = "\
| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
| 27 | #27 Recovered | `agent` | | Waiting | #12 |
| 19 | #19 Malformed | `agent` | `@agent-alpha[bot]` | | TBD |
| 12 | #12 Owned | `agent` | `@agent-alpha[bot]` | | None |
";
        let doc = crate::backlog::parse_backlog_document(body, None).unwrap();
        let snapshot = Tier1Backlog::from_document(&doc, "Agent-Alpha[bot]");
        assert!(snapshot.priority[&27] < snapshot.priority[&12]);
        assert!(!snapshot.priority.contains_key(&19));
        assert_eq!(
            snapshot
                .owned
                .iter()
                .map(|item| item.issue_number)
                .collect::<Vec<_>>(),
            [19, 12]
        );
    }

    #[test]
    fn tier1_resume_skips_backlog_excluded_labels_and_issues_with_open_prs() {
        let policy = TrustedActorPolicy::new("agent-alpha", Vec::<String>::new());
        let open_prs = vec![
            make_pr(32, "issue/10-harness", "Closes #10"),
            make_pr(33, "feat/other", "Fixes #12"),
        ];
        assert!(is_issue_resumable_in_tier1(
            &make_issue(11, &["enhancement"], &["agent-alpha"]),
            "agent-alpha",
            Some(1),
            &open_prs,
            "octo/demo",
            &policy,
        ));
        // Already has open PR via branch/Closes
        assert!(!is_issue_resumable_in_tier1(
            &make_issue(10, &[], &["agent-alpha"]),
            "agent-alpha",
            Some(1),
            &open_prs,
            "octo/demo",
            &policy,
        ));
        assert!(!is_issue_resumable_in_tier1(
            &make_issue(12, &[], &["agent-alpha"]),
            "agent-alpha",
            Some(1),
            &open_prs,
            "octo/demo",
            &policy,
        ));
        // Excluded labels
        assert!(!is_issue_resumable_in_tier1(
            &make_issue(11, &["needs-clarification"], &["agent-alpha"]),
            "agent-alpha",
            Some(1),
            &open_prs,
            "octo/demo",
            &policy,
        ));
        assert!(!is_issue_resumable_in_tier1(
            &make_issue(11, &["needs-human"], &["agent-alpha"]),
            "agent-alpha",
            Some(1),
            &open_prs,
            "octo/demo",
            &policy,
        ));
        // Backlog issue itself is excluded
        assert!(!is_issue_resumable_in_tier1(
            &make_issue(1, &["fabrica:backlog"], &["agent-alpha"]),
            "agent-alpha",
            Some(1),
            &open_prs,
            "octo/demo",
            &policy,
        ));
        assert!(is_issue_resumable_in_tier1(
            &make_issue(1, &[], &["agent-alpha"]),
            "agent-alpha",
            None,
            &open_prs,
            "octo/demo",
            &policy,
        ));
    }

    #[test]
    fn conwip_counts_backlog_owners_and_untracked_issue_prs_without_double_counting() {
        let scan = BacklogScanSnapshot {
            active_owner_count: 2,
            active_owner_issues: BTreeSet::from([10, 11]),
            eligible_items: vec![],
            closed_items: vec![],
            malformed_row_count: 0,
        };
        let prs = vec![
            make_pr(30, "issue/10-already-counted", "Closes #10"),
            make_pr(31, "issue/12-untracked", "Closes #12"),
            make_pr(32, "chore/human-pr", "Manual docs update"),
        ];
        assert_eq!(count_conwip_active_items(&scan, &prs), 3);
    }

    #[test]
    fn closing_linkage_ignores_markdown_examples() {
        let body = "Example: `Fixes #42`\n\n> Closes #42\n\n    Resolves #42\n\n\
                    <!--\nFixes #42\n-->\n\n<pre>\nCloses #42\n</pre>\n\n\
                    | A |\n| --- |\n| live | Closes #42 |\n\nCloses #99";
        assert_eq!(
            extract_pr_linked_issues_without_trace(&make_pr(1, "feat/example", body), "octo/demo"),
            BTreeSet::from([99])
        );
        assert!(!pr_body_links_issue_authoritatively(
            body,
            "octo/demo",
            42,
            None
        ));
        assert!(pr_body_links_issue_authoritatively(
            body,
            "octo/demo",
            99,
            None
        ));
    }

    #[test]
    fn closing_linkage_distinguishes_legacy_empty_and_manual_links() {
        let repo = "octo/demo";
        let policy = TrustedActorPolicy::new("agent-alpha", Vec::<&str>::new());
        let mut fixture = serde_json::json!({
            "number": 10, "title": "Example", "state": "open",
            "body": "Closes OCTO/DEMO#42\nFixes other/demo#43",
            "head_ref": "issue/7-topic", "head_sha": "abc", "base_ref": "main",
            "labels": [], "assignees": []
        });
        let linked = |value| {
            let pr = serde_json::from_value(value).unwrap();
            extract_pr_linked_issues(&pr, repo, None, &policy)
        };
        assert_eq!(linked(fixture.clone()), BTreeSet::from([7, 42]));
        fixture["closing_issues"] = serde_json::json!([]);
        assert_eq!(linked(fixture.clone()), BTreeSet::from([7]));
        fixture["closing_issues"] = serde_json::json!([99]);
        fixture["body"] = format!(
            "Closes #42\n<!-- fabrica:trace v=1 issue=42 trace_id={} claimed_at=2026-12-10T18:30:00Z -->",
            crate::telemetry::compute_issue_trace_id(repo, 42)
        ).into();
        assert_eq!(linked(fixture.clone()), BTreeSet::from([7, 99]));
        fixture["closing_issues"] = serde_json::json!([98, 99]);
        assert_eq!(linked(fixture), BTreeSet::from([7, 42, 98, 99]));
    }

    #[test]
    fn closing_linkage_uses_authoritative_issues_instead_of_body_keywords() {
        let author = MarkerActor::new("octo-agent[bot]");
        let policy = TrustedActorPolicy::new("octo-agent[bot]", Vec::<&str>::new());
        let ctx = TraceVerificationContext {
            repo: "octo/demo",
            backlog_issue: None,
            is_fork: false,
            pr_author: &author,
            closing_issues: Some(&[99]),
        };
        let linked = |issue| {
            pr_body_links_issue_authoritatively(
                "Closes #42",
                ctx.repo,
                issue,
                Some((&ctx, &policy)),
            )
        };
        assert!(linked(99));
        assert!(!linked(42));
    }

    #[test]
    fn pr_body_links_issue_authoritatively_distinguishes_closing_keywords_from_mentions() {
        let body = "Implements #21. Related to #157, #158, and #196.\n\nCloses #21\nFixes: octo/demo#22\nResolves other/repo#23\n```\nCloses #157\n```";

        assert!(pr_body_links_issue_authoritatively(
            body,
            "octo/demo",
            21,
            None
        ));
        assert!(pr_body_links_issue_authoritatively(
            body,
            "OCTO/DEMO",
            22,
            None
        ));
        assert!(!pr_body_links_issue_authoritatively(
            body,
            "octo/demo",
            23,
            None
        ));
        assert!(!pr_body_links_issue_authoritatively(
            body,
            "octo/demo",
            157,
            None
        ));
        assert!(!pr_body_links_issue_authoritatively(
            body,
            "octo/demo",
            158,
            None
        ));
        assert!(!pr_body_links_issue_authoritatively(
            body,
            "octo/demo",
            2,
            None
        ));

        let valid_trace_id = crate::telemetry::compute_issue_trace_id("octo/demo", 45);
        let trace_body = format!(
            "<!-- fabrica:trace v=1 issue=45 trace_id={valid_trace_id} claimed_at=2026-12-11T10:00:00Z -->\nSummary mentioning #99"
        );
        let non_fork_author = MarkerActor::new("octo-agent-carlos[bot]");
        let non_fork_ctx = TraceVerificationContext {
            repo: "octo/demo",
            backlog_issue: Some(1),
            closing_issues: None,
            is_fork: false,
            pr_author: &non_fork_author,
        };
        let policy = TrustedActorPolicy::new("octo-agent-carlos[bot]", ["octo-agent-beatriz[bot]"]);

        // Without provenance, `fabrica:trace` is NOT trusted (falls back to closing keywords only).
        assert!(!pr_body_links_issue_authoritatively(
            &trace_body,
            "octo/demo",
            45,
            None,
        ));
        // With verified non-fork provenance, valid `fabrica:trace` links authoritatively.
        assert!(pr_body_links_issue_authoritatively(
            &trace_body,
            "octo/demo",
            45,
            Some((&non_fork_ctx, &policy)),
        ));
        assert!(!pr_body_links_issue_authoritatively(
            &trace_body,
            "octo/demo",
            99,
            Some((&non_fork_ctx, &policy)),
        ));
        // Untrusted fork PR with a valid deterministic `trace_id` fails closed per ADR 0016.
        let untrusted_fork_author =
            MarkerActor::new("external-forker").with_user_type(ActorUserType::User);
        let untrusted_fork_ctx = TraceVerificationContext {
            repo: "octo/demo",
            backlog_issue: Some(1),
            closing_issues: None,
            is_fork: true,
            pr_author: &untrusted_fork_author,
        };
        assert!(!pr_body_links_issue_authoritatively(
            &trace_body,
            "octo/demo",
            45,
            Some((&untrusted_fork_ctx, &policy)),
        ));
        // Trusted-pool fork PR with valid deterministic `trace_id` succeeds.
        let trusted_fork_author =
            MarkerActor::new("octo-agent-beatriz[bot]").with_user_type(ActorUserType::Bot);
        let trusted_fork_ctx = TraceVerificationContext {
            repo: "octo/demo",
            backlog_issue: Some(1),
            closing_issues: None,
            is_fork: true,
            pr_author: &trusted_fork_author,
        };
        assert!(pr_body_links_issue_authoritatively(
            &trace_body,
            "octo/demo",
            45,
            Some((&trusted_fork_ctx, &policy)),
        ));
        // Backlog issue number is excluded even with a matching deterministic hash.
        let backlog_trace_id = crate::telemetry::compute_issue_trace_id("octo/demo", 1);
        let backlog_trace_body = format!(
            "<!-- fabrica:trace v=1 issue=1 trace_id={backlog_trace_id} claimed_at=2026-12-11T10:00:00Z -->"
        );
        assert!(!pr_body_links_issue_authoritatively(
            &backlog_trace_body,
            "octo/demo",
            1,
            Some((&non_fork_ctx, &policy)),
        ));
        // Forged/mismatched deterministic trace_id must fail closed per ADR 0016.
        let forged_trace_body = "<!-- fabrica:trace v=1 issue=45 trace_id=abcdef0123456789abcdef0123456789 claimed_at=2026-12-11T10:00:00Z -->\nSummary mentioning #99";
        assert!(!pr_body_links_issue_authoritatively(
            forged_trace_body,
            "octo/demo",
            45,
            Some((&non_fork_ctx, &policy)),
        ));
    }

    #[test]
    fn verify_sole_ownership_resolves_concurrent_race_by_earliest_active_assignment() {
        let t1 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 1).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 2).unwrap();
        let t3 = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 3).unwrap();

        let timeline = vec![
            // beta assigned early then unassigned
            IssueAssignmentEvent {
                event_type: AssignmentEventType::Assigned,
                assignee: "agent-beta".to_string(),
                created_at: Some(t1),
            },
            IssueAssignmentEvent {
                event_type: AssignmentEventType::Unassigned,
                assignee: "agent-beta".to_string(),
                created_at: Some(t1),
            },
            // alpha wins active race at t2, beta re-assigns later at t3
            IssueAssignmentEvent {
                event_type: AssignmentEventType::Assigned,
                assignee: "agent-alpha".to_string(),
                created_at: Some(t2),
            },
            IssueAssignmentEvent {
                event_type: AssignmentEventType::Assigned,
                assignee: "agent-beta".to_string(),
                created_at: Some(t3),
            },
        ];

        let assignees = vec!["agent-alpha".to_string(), "agent-beta".to_string()];
        assert_eq!(
            verify_sole_ownership("agent-alpha", &assignees, &timeline),
            OwnershipVerification::SoleOwner
        );
        assert_eq!(
            verify_sole_ownership("agent-beta", &assignees, &timeline),
            OwnershipVerification::LostRace {
                winner: "agent-alpha".to_string()
            }
        );
        assert_eq!(
            verify_sole_ownership("agent-gamma", &assignees, &timeline),
            OwnershipVerification::NotAssigned
        );
    }

    #[test]
    fn refresh_validation_preserves_fences_other_evidence_and_footers() {
        let before = "```\r\n## Validation\r\n```\r\n## Validation\r\n\r\n";
        let after = "<!-- fabrica:test-validity v=1 -->\r\nCloses #12\r\n<!-- fabrica:trace -->";
        let body = format!(
            "{before}- **Runner local gate (`runner_gate`):** old\r\n\r\n### Observed Stage Commands (`command.completed`)\r\n\r\n- `build` [build]: passed (exit `0`, 1ms)\r\n\r\n{after}"
        );
        let updated = refresh_pr_validation(&body, "new");
        assert_eq!(
            updated,
            format!("{before}- **Runner local gate (`runner_gate`):** new\r\n\r\n{after}")
        );
        assert_eq!(refresh_pr_validation(&updated, "new"), updated);
    }

    #[test]
    fn pr_body_renders_runner_verified_validation_and_ignores_advisory_tests_run() {
        let impl_out = ImplementationOutput {
            schema_version: 1,
            stage: Stage::Implementation,
            summary: "Implemented Stage 1-3 runner loop.".to_string(),
            status: ImplementationStatus::Completed,
            commit_summary: Some("feat(agent): implement runner loop".to_string()),
            pr_title: Some("feat(agent): implement runner loop".to_string()),
            pr_summary_bullets: vec!["Add Stage 1-3 orchestration".to_string()],
            tests_run: vec![TestRunRecord {
                command: "echo ADVISORY_FAKE_TEST".to_string(),
                passed: true,
                notes: Some("Model claimed this ran".to_string()),
            }],
            blocking_reason: None,
        };
        let gate = LocalGateCommandResult {
            command: "./tools/check".to_string(),
            category: CommandCategory::Check,
            command_fingerprint: "cmd:1234".to_string(),
            cache_state: CacheState::Cold,
            exit_code: Some(0),
            passed: true,
            timed_out: false,
            cancelled: false,
            duration_ms: 4200,
            output_tail: String::new(),
        };
        let observed = vec![ObservedCommandEvent {
            category: CommandCategory::Test,
            command: "cargo test -p fabrica-agent".to_string(),
            command_fingerprint: "cmd:abcd".to_string(),
            cache_state: CacheState::Cold,
            exit_code: 0,
            passed: true,
            duration_ms: 1500,
        }];
        let trace_id = compute_issue_trace_id("example-org/example-repo", 11);
        let claimed_at = Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap();

        let body = format_pr_body(
            11,
            &trace_id,
            claimed_at,
            &impl_out,
            Some("./tools/check"),
            Some(&gate),
            1,
            &observed,
        )
        .unwrap();

        assert!(body.contains("## Validation"));
        assert!(body.contains("./tools/check"));
        assert!(body.contains("**PASSED**"));
        assert!(body.contains("local fix attempts: 1"));
        assert!(body.contains("cargo test -p fabrica-agent"));
        assert!(!body.contains("ADVISORY_FAKE_TEST"));
        assert!(body.contains("Closes #11"));
        assert!(body.contains(&format!(
            "<!-- fabrica:trace v=1 issue=11 trace_id={trace_id} claimed_at=2026-12-10T15:00:00Z -->"
        )));
    }

    #[test]
    fn format_pr_body_fails_closed_on_invalid_trace_anchor_fields() {
        let impl_out = ImplementationOutput {
            schema_version: 1,
            stage: Stage::Implementation,
            summary: "Implemented feature.".to_string(),
            status: ImplementationStatus::Completed,
            commit_summary: Some("feat: implement".to_string()),
            pr_title: Some("feat: implement".to_string()),
            pr_summary_bullets: vec!["Add logic".to_string()],
            tests_run: vec![],
            blocking_reason: None,
        };
        let trace_id = compute_issue_trace_id("example-org/example-repo", 11);
        let claimed_at = Utc.with_ymd_and_hms(2026, 12, 10, 15, 0, 0).unwrap();

        assert_eq!(
            format_pr_body(0, &trace_id, claimed_at, &impl_out, None, None, 0, &[]),
            Err(MarkerError::InvalidIssue)
        );
        assert_eq!(
            format_pr_body(
                11,
                "not-a-trace-id",
                claimed_at,
                &impl_out,
                None,
                None,
                0,
                &[]
            ),
            Err(MarkerError::InvalidFieldValue {
                field: "trace_id",
                value: "not-a-trace-id".to_string(),
            })
        );
    }

    fn dirty_worktree_escalation(porcelain: &str) -> (String, String) {
        use crate::copilot::{
            GitCommitExpectation, GitWorktreeState, check_git_post_conditions, summarize_git_status,
        };
        use crate::secret::SecretRedactor;

        let mut redactor = SecretRedactor::new();
        redactor.register_str("synthetic-value");
        let worktree = GitWorktreeState {
            clean: false,
            status_summary: summarize_git_status(porcelain, &redactor),
            head_sha: "a".repeat(40),
            commits_ahead_of_base: 0,
            has_unmerged_paths: false,
            has_merge_head: false,
            origin_main_is_ancestor: true,
        };
        let detail = check_git_post_conditions(
            Stage::Implementation,
            &worktree.head_sha,
            &worktree,
            GitCommitExpectation::RequireNewCommits,
        )
        .unwrap_err();
        let comment = format_escalation_comment(
            "contract_violation",
            Stage::Implementation,
            &detail,
            0,
            0.0,
            None,
        );
        (detail, comment)
    }

    #[test]
    fn escalation_preserves_dirty_worktree_columns_and_literal_filenames() {
        use pulldown_cmark::{Event, Parser, Tag, TagEnd};

        let (detail, comment) =
            dirty_worktree_escalation(" M tracked.rs\nM  staged.rs\n?? [*a*](b)````.md\n");
        assert!(comment.contains("\n### Diagnostics\n\n`````\n"));
        assert!(detail.ends_with("worktree:  M tracked.rs; M  staged.rs; ?? [*a*](b)````.md"));
        let mut events = Parser::new(&comment);
        assert!(events.any(|event| matches!(event, Event::Start(Tag::CodeBlock(_)))));
        assert_eq!(
            events.next(),
            Some(Event::Text(format!("{detail}\n").into()))
        );
        assert_eq!(events.next(), Some(Event::End(TagEnd::CodeBlock)));
    }

    #[test]
    fn escalation_fences_the_entire_redacted_truncated_dirty_worktree_detail() {
        let (detail, comment) = dirty_worktree_escalation(&format!(
            "?? synthetic-value-{}.rs\n M extra.rs\n",
            "x".repeat(2500)
        ));
        assert!(!comment.contains("synthetic-value"));
        assert!(comment.contains("?? [REDACTED]-"));
        assert!(detail.len() <= 2048);
        assert!(detail.contains(" bytes omitted)"));
        assert!(detail.ends_with(".rs; ... (1 of 2 omitted)"));
        assert!(comment.contains(&format!("\n```\n{detail}\n```\n")));
    }

    #[test]
    fn escalation_keeps_other_contract_violations_as_markdown() {
        let comment = format_escalation_comment(
            "contract_violation",
            Stage::Implementation,
            "  No commits ahead of `base_sha`.  ",
            0,
            0.0,
            None,
        );
        assert!(comment.contains("\n### Diagnostics\n\nNo commits ahead of `base_sha`.\n\n"));
    }

    #[test]
    fn readiness_comment_formatters_include_structured_details() {
        let clarif = ReadinessOutput {
            schema_version: 1,
            stage: Stage::Readiness,
            summary: "Need clarification on retry cap.".to_string(),
            verdict: ReadinessVerdict::NeedsClarification,
            questions: vec![ReadinessQuestion {
                id: "q1".to_string(),
                topic: "Retry cap".to_string(),
                question: "Should timeout retry once?".to_string(),
                file_refs: vec![
                    "docs/adrs/0003-stage-prompts-contracts-observability.md".to_string(),
                ],
                suggested_default: Some("Yes".to_string()),
            }],
            resolution_evidence: vec![],
            complexity_rationale: None,
            suggested_subtasks: vec![],
            acceptance_criteria_checked: vec![],
            assumptions: vec![],
        };
        let c1 = format_readiness_clarification_comment(&clarif);
        assert!(c1.contains("[q1]"));
        assert!(c1.contains("Suggested default: Yes"));

        let resolved = ReadinessOutput {
            schema_version: 1,
            stage: Stage::Readiness,
            summary: "Already implemented on main.".to_string(),
            verdict: ReadinessVerdict::AlreadyResolved,
            questions: vec![],
            resolution_evidence: vec![ResolutionEvidence {
                criterion: "Parser exists".to_string(),
                evidence: "Implemented in backlog.rs".to_string(),
                refs: vec!["crates/fabrica-core/src/backlog.rs".to_string()],
            }],
            complexity_rationale: None,
            suggested_subtasks: vec![],
            acceptance_criteria_checked: vec![],
            assumptions: vec![],
        };
        let c2 = format_readiness_already_resolved_comment(&resolved);
        assert!(c2.contains("not closed automatically"));
        assert!(c2.contains("Parser exists"));

        let complex = ReadinessOutput {
            schema_version: 1,
            stage: Stage::Readiness,
            summary: "Spans three independent subsystems.".to_string(),
            verdict: ReadinessVerdict::TooComplex,
            questions: vec![],
            resolution_evidence: vec![],
            complexity_rationale: Some("Too broad for a single PR.".to_string()),
            suggested_subtasks: vec!["Split API".to_string(), "Split CLI".to_string()],
            acceptance_criteria_checked: vec![],
            assumptions: vec![],
        };
        let c3 = format_readiness_too_complex_comment(&complex);
        assert!(c3.contains("Too broad for a single PR."));
        assert!(c3.contains("- Split API"));
    }

    #[test]
    fn issue_subsystems_prefer_nonempty_headings_and_stop_at_the_next_section() {
        for heading in ["## Subsystems", "### sUBSYSTEMS"] {
            let body = format!(
                "## Follow-up Metadata\r\n- **Subsystems:** legacy\r\n\r\n\
                 {heading}\r\n\r\n- `Tools`, `agent`; tools\r\n* new-platform\r\n+ AGENT\r\n1. `custom/ui`\r\n\
                 #### Notes\r\n- not-a-tag\r\n\
                 ## Follow-up Metadata\r\n- **Subsystems:** other\r\n"
            );
            assert_eq!(
                extract_subsystems_from_issue_body(&body),
                ["Tools", "agent", "new-platform", "custom/ui"]
            );
        }
    }

    #[test]
    fn issue_subsystems_read_only_the_legacy_metadata_field() {
        let body = "\
### Subsystems
_No response_

## Follow-up Metadata

- **Category:** `bug`
- **Subsystems:** `tools`, `Tools`, `custom/ui`
- **Origin:** `agent`
- **Source references:**
  - `repo`

### Other
- **Subsystems:** unrelated
";
        assert_eq!(
            extract_subsystems_from_issue_body(body),
            ["tools", "custom/ui"]
        );
    }

    #[test]
    fn issue_subsystems_ignore_examples_unrelated_bullets_and_empty_values() {
        let body = "\
## Context
- **Subsystems:** `repo`
> ## Subsystems
> `quoted`

```markdown
## Subsystems
`fenced`
```

    ## Subsystems
    `indented`

## Subsystems
``, ; -, None, N/A
> `quoted`
<!--example-->
- **Owner:** user, `not-a-tag`

## Follow-up Metadata
- **Subsystems:**
> - **Subsystems:** `quoted`
- **Origin:** `agent`
- **Source references:**
  - **Subsystems:** `nested-example`
";
        assert_eq!(
            extract_subsystems_from_issue_body(body),
            Vec::<String>::new()
        );
    }

    #[test]
    fn selects_relevant_adrs_from_named_records_columns() {
        let index = r"## Examples
| ADR | Title | Subsystems | Summary | Status |
|---|---|---|---|---|
| [0009](./0009-example.md) | Example | `agent` | Example | Accepted |

## Records

| ADR | Title \| Notes | Status | Subsystems | Summary |
|---|---|---|---|---|
| [0002](./0002-second-decision.md) | Second \| Decision | Accepted | `agent` | Later |
| [0001](./0001-first-decision.md) | First | Accepted | `tools`, `repo` | Earlier |
| [0003](./0003-old.md) | Old | Superseded | `legacy` | Accepted |

## Appendix
| [0004](./0004-extra.md) | Extra | Accepted | `legacy` | Accepted |
";
        let selection = select_relevant_adrs(index, &["agent".into()], &[]);
        assert_eq!(
            selection.paths,
            [
                ("docs/adrs/0002-second-decision.md".into(), true),
                ("docs/adrs/0001-first-decision.md".into(), false),
            ]
        );
        assert_eq!(selection.unmatched_subsystem_count, 0);

        let unmatched = select_relevant_adrs(index, &["legacy".into()], &["tools/check".into()]);
        assert_eq!(
            unmatched.paths,
            [
                ("docs/adrs/0002-second-decision.md".into(), false),
                ("docs/adrs/0001-first-decision.md".into(), true),
            ]
        );
        assert_eq!(unmatched.unmatched_subsystem_count, 1);
    }

    #[test]
    fn selects_relevant_adrs_with_subsystems_before_title() {
        let index = r"## Records
| ADR | Subsystems | Title | Status |
|---|---|---|---|
| [0001](./0001-first-decision.md) | `tools`, `repo` | agent | Accepted |
| [0002](./0002-second-decision.md) | `agent` | Second \| Decision | Accepted |
";
        let selection = select_relevant_adrs(index, &["agent".into()], &[]);
        assert_eq!(
            selection.paths,
            [
                ("docs/adrs/0001-first-decision.md".into(), false),
                ("docs/adrs/0002-second-decision.md".into(), true),
            ]
        );
        assert_eq!(selection.unmatched_subsystem_count, 0);
    }

    #[test]
    fn selects_no_adrs_when_records_headers_are_missing_or_ambiguous() {
        for header in [
            "ADR | Title | Tags | Summary | Status",
            "ADR | Title | Subsystems | Summary | State",
            "ADR | Subsystems | Subsystems | Summary | Status",
            "ADR | Title | Subsystems | Status | Status",
            "Title | ADR | Subsystems | Summary | Status",
        ] {
            let index = format!(
                "## Records\n| {header} |\n|---|---|---|---|---|\n\
                 | [0001](./0001-first.md) | First | `agent` | Overview | Accepted |"
            );
            let selection = select_relevant_adrs(&index, &["agent".into()], &[]);
            assert!(selection.paths.is_empty(), "{header}");
            assert_eq!(selection.unmatched_subsystem_count, 1, "{header}");
        }
    }

    #[test]
    fn selects_relevant_adrs_by_subsystem_and_extracts_decision_summary() {
        let index = "\
| ADR | Title | Subsystems | Summary | Status |
|---|---|---|---|---|
| [0001](./0001-monorepo-structure.md) | Repo | `repo`, `backlog` | Summary 1 | Accepted |
| [0002](./0002-issue-agent-lifecycle.md) | Lifecycle | `agent`, `backlog` | Summary 2 | Accepted |
| [0003](./0003-stage-prompts-contracts-observability.md) | Prompts | `agent` | Summary 3 | Accepted |
| [0004](./0004-old.md) | Old | `agent` | Old | Superseded |
| [0005](./0005-no.md) | No | `agent` | No | Rejected |
| [0006](./0006-draft.md) | Draft | `agent` | Draft | Proposed |
| [0007](../../other.md) | Outside | `agent` | Invalid | Accepted |
| [0002](docs/adrs/0002-duplicate.md) | Duplicate | `agent` | Duplicate | Accepted |
";
        let selection = select_relevant_adrs(index, &["agent".to_string()], &[]);
        assert_eq!(selection.unmatched_subsystem_count, 0);
        assert_eq!(
            selection.paths,
            vec![
                ("docs/adrs/0001-monorepo-structure.md".into(), false),
                ("docs/adrs/0002-issue-agent-lifecycle.md".into(), true),
                (
                    "docs/adrs/0003-stage-prompts-contracts-observability.md".into(),
                    true
                ),
            ]
        );
        assert_eq!(
            select_relevant_adrs(index, &[], &[]).unmatched_subsystem_count,
            0
        );
        let unmatched = select_relevant_adrs(
            index,
            &["custom".to_string(), "other".to_string()],
            &["crates/fabrica-agent/src/runner.rs".to_string()],
        );
        assert_eq!(unmatched.unmatched_subsystem_count, 2);
        assert_eq!(
            unmatched.paths,
            vec![
                ("docs/adrs/0001-monorepo-structure.md".into(), false),
                ("docs/adrs/0002-issue-agent-lifecycle.md".into(), true),
                (
                    "docs/adrs/0003-stage-prompts-contracts-observability.md".into(),
                    true
                ),
            ]
        );

        let adr_md =
            "# Title\n\n## Decision summary\n\n* Rule A\n* Rule B\n\n## Context\n\nMore text\n";
        assert_eq!(extract_decision_summary(adr_md), "* Rule A\n* Rule B");
    }

    #[test]
    fn decision_summary_ignores_hidden_and_example_headings() {
        let adr = "---\n## Decision summary\n---\n\
                   <!--\n## Decision summary\n```\n-->\nObsolete\n## Context\n\
                   ````markdown\n```\n## Decision summary\nExample\n````\n\
                   ~~~\n## Decision summary\n<!--\n~~~~\n\
                   <!-- note -->## DECISION SUMMARY <!-- draft -->\nCurrent\n";
        assert_eq!(extract_decision_summary(adr), "Current");
    }

    #[test]
    fn decision_summary_preserves_visible_text_and_literal_examples() {
        let adr = "## Decision summary\n\
                   Before<!-- one --> and <!-- two -->after\n\
                   Left<!--\n# Hidden\n--><!-- more -->Right\n\
                   ### Examples\n<!-- draft -->`<!-- marker -->` and `<!--`\n\
                   ```md\n# Example\n## Decision summary\n<!-- literal -->\n```\n\
                   Still here\n# Context\nNot included";
        assert_eq!(
            extract_decision_summary(adr),
            "Before and after\nLeft\nRight\n\
             ### Examples\n`<!-- marker -->` and `<!--`\n\
             ```md\n# Example\n## Decision summary\n<!-- literal -->\n```\n\
             Still here"
        );
    }

    #[test]
    fn decision_summary_stops_at_visible_top_level_sections_only() {
        for boundary in [
            "# Context",
            "##\tContext",
            "<!-- end -->## Decision summary",
        ] {
            let adr = format!("## Decision summary\nRule\n  ## Indented\n{boundary}\nMore");
            assert_eq!(extract_decision_summary(&adr), "Rule\n  ## Indented");
        }
    }

    #[test]
    fn decision_summary_falls_back_to_the_first_thirty_lines_without_comments() {
        let lines = "Leading text\n".repeat(28);
        let adr = format!("Title<!-- draft -->\n{lines}Last\nNot included");
        assert_eq!(
            extract_decision_summary(&adr),
            format!("Title\n{lines}Last")
        );
    }

    #[test]
    fn is_closed_completed_matches_adr_0004_rules() {
        let mut issue = make_issue(10, &[], &[]);
        assert!(!issue.is_closed_completed());

        issue.state = "closed".to_string();
        issue.state_reason = None;
        assert!(issue.is_closed_completed());

        issue.state_reason = Some("completed".to_string());
        assert!(issue.is_closed_completed());

        issue.state_reason = Some("not_planned".to_string());
        assert!(!issue.is_closed_completed());

        issue.state_reason = Some("duplicate".to_string());
        assert!(!issue.is_closed_completed());

        issue.state_reason = Some("completed".to_string());
        issue.is_pull_request = true;
        assert!(!issue.is_closed_completed());
    }

    #[test]
    fn in_lock_claim_eligibility_enforces_actor_aware_assignee_and_blocking_label_rules() {
        // Bot actor: open, no labels, no assignees -> Ok
        assert!(
            check_issue_eligible_for_in_lock_claim(&make_issue(45, &[], &[]), "agent-beatriz[bot]")
                .is_ok()
        );
        // Bot actor: any assignee -> Err
        assert!(
            check_issue_eligible_for_in_lock_claim(
                &make_issue(45, &[], &["maintainer-carol"]),
                "agent-beatriz[bot]"
            )
            .is_err()
        );
        // Bot actor: blocking label -> Err
        assert!(
            check_issue_eligible_for_in_lock_claim(
                &make_issue(45, &["needs-human"], &[]),
                "agent-beatriz[bot]"
            )
            .is_err()
        );

        // Non-bot user actor: sole assignee == agent -> Ok
        assert!(
            check_issue_eligible_for_in_lock_claim(
                &make_issue(45, &[], &["agent-alpha"]),
                "Agent-Alpha"
            )
            .is_ok()
        );
        // Non-bot user actor: unassigned -> Err
        assert!(
            check_issue_eligible_for_in_lock_claim(&make_issue(45, &[], &[]), "agent-alpha")
                .is_err()
        );
        // Non-bot user actor: multiple assignees -> Err
        assert!(
            check_issue_eligible_for_in_lock_claim(
                &make_issue(45, &[], &["agent-alpha", "maintainer-carol"]),
                "agent-alpha"
            )
            .is_err()
        );
        // Non-bot user actor: closed issue -> Err
        let mut closed = make_issue(45, &[], &["agent-alpha"]);
        closed.state = "closed".to_string();
        assert!(check_issue_eligible_for_in_lock_claim(&closed, "agent-alpha").is_err());
    }

    #[test]
    fn find_open_linked_pr_matches_open_prs_across_link_forms_and_ignores_closed() {
        let policy = TrustedActorPolicy::new("timfpark-agent-alejandro[bot]", Vec::<String>::new());
        let mut closed_pr = make_pr(400, "issue/328-old-attempt", "Closes #328");
        closed_pr.state = "closed".to_string();

        let mut merged_pr = make_pr(401, "feat/merged", "Fixes #328");
        merged_pr.state = "merged".to_string();

        let mut branch_pr = make_pr(402, "issue/328-fix-bug", "Summary without footer");
        branch_pr.author = Some("timfpark-agent-alejandro[bot]".to_string());
        branch_pr.labels = vec!["needs-human".to_string()];

        let mut keyword_pr = make_pr(403, "feat/human-fix", "Resolves #329");
        keyword_pr.author = Some("human-contributor".to_string());
        keyword_pr.labels = vec![];

        let valid_trace_330 = crate::telemetry::compute_issue_trace_id("octo/demo", 330);
        let mut trace_pr = make_pr(
            404,
            "feat/traced-fix",
            &format!(
                "<!-- fabrica:trace v=1 issue=330 trace_id={valid_trace_330} claimed_at=2026-12-10T18:30:00Z -->"
            ),
        );
        trace_pr.author = None;
        trace_pr.state = "OPEN".to_string();

        // Trace-only PR with forged hash must NOT link.
        let forged_hash_pr = make_pr(
            405,
            "feat/forged-hash",
            "<!-- fabrica:trace v=1 issue=331 trace_id=abcdef0123456789abcdef0123456789 claimed_at=2026-12-10T18:30:00Z -->",
        );

        // Trace-only PR from an untrusted fork with a valid hash must NOT link.
        let valid_trace_332 = crate::telemetry::compute_issue_trace_id("octo/demo", 332);
        let mut untrusted_fork_pr = make_pr(
            406,
            "feat/fork-spoof",
            &format!(
                "<!-- fabrica:trace v=1 issue=332 trace_id={valid_trace_332} claimed_at=2026-12-10T18:30:00Z -->"
            ),
        );
        untrusted_fork_pr.is_fork = true;
        untrusted_fork_pr.author = Some("external-forker".to_string());
        untrusted_fork_pr.author_user_type = Some(ActorUserType::User);

        let prs = vec![
            closed_pr,
            merged_pr,
            branch_pr,
            keyword_pr,
            trace_pr,
            forged_hash_pr,
            untrusted_fork_pr,
        ];

        // Skips closed and merged PRs, returning the open branch-linked PR even with `needs-human`.
        let matched_328 = find_open_linked_pr(&prs, 328, "octo/demo", Some(1), &policy)
            .expect("open PR #402 links #328");
        assert_eq!(matched_328.number, 402);

        // Matches human-authored PR via closing keyword.
        let matched_329 = find_open_linked_pr(&prs, 329, "octo/demo", Some(1), &policy)
            .expect("open PR #403 links #329");
        assert_eq!(matched_329.number, 403);

        // Matches case-insensitive OPEN state via verified non-fork `fabrica:trace` anchor.
        let matched_330 = find_open_linked_pr(&prs, 330, "octo/demo", Some(1), &policy)
            .expect("open PR #404 links #330");
        assert_eq!(matched_330.number, 404);

        // Rejects trace-only PR with wrong deterministic hash and untrusted fork PR.
        assert!(find_open_linked_pr(&prs, 331, "octo/demo", Some(1), &policy).is_none());
        assert!(find_open_linked_pr(&prs, 332, "octo/demo", Some(1), &policy).is_none());
        assert!(find_open_linked_pr(&prs[..2], 328, "octo/demo", Some(1), &policy).is_none());

        // Tier 1 resume must still allow resuming #331 and #332 when only invalid/untrusted
        // trace-only PRs exist.
        assert!(is_issue_resumable_in_tier1(
            &make_issue(331, &[], &[]),
            "timfpark-agent-alejandro[bot]",
            Some(1),
            &prs,
            "octo/demo",
            &policy,
        ));
        assert!(is_issue_resumable_in_tier1(
            &make_issue(332, &[], &[]),
            "timfpark-agent-alejandro[bot]",
            Some(1),
            &prs,
            "octo/demo",
            &policy,
        ));
    }

    #[test]
    fn refresh_pr_body_summary_replaces_summary_and_preserves_runner_managed_sections() {
        let impl_out = ImplementationOutput {
            schema_version: 1,
            stage: Stage::Implementation,
            summary: "Old summary mentioning deferred checks.gates[].".to_string(),
            status: ImplementationStatus::Completed,
            commit_summary: Some("feat(adr): add ADR 0014".to_string()),
            pr_title: Some("feat(adr): add ADR 0014".to_string()),
            pr_summary_bullets: vec![
                "Add checks.gates[] section".to_string(),
                "Add visual review spec".to_string(),
            ],
            tests_run: vec![],
            blocking_reason: None,
        };
        let gate = LocalGateCommandResult {
            command: "./tools/check".to_string(),
            category: CommandCategory::Check,
            command_fingerprint: "cmd:1234".to_string(),
            cache_state: CacheState::Cold,
            exit_code: Some(0),
            passed: true,
            timed_out: false,
            cancelled: false,
            duration_ms: 4200,
            output_tail: String::new(),
        };
        let trace_id = compute_issue_trace_id("example-org/example-repo", 21);
        let claimed_at = Utc.with_ymd_and_hms(2026, 12, 13, 15, 0, 0).unwrap();

        let original = format_pr_body(
            21,
            &trace_id,
            claimed_at,
            &impl_out,
            Some("./tools/check"),
            Some(&gate),
            0,
            &[],
        )
        .unwrap();

        let refreshed = refresh_pr_body_summary(
            &original,
            &[
                "- Add ADR 0014 visual review spec".to_string(),
                "  ".to_string(),
                "* Defer checks.gates[] to a follow-up ADR".to_string(),
            ],
        )
        .expect("should refresh non-empty bullets");

        assert!(refreshed.starts_with("## Summary\n\n- Add ADR 0014 visual review spec\n- Defer checks.gates[] to a follow-up ADR\n\n## Validation\n"));
        assert!(!refreshed.contains("Old summary mentioning"));
        assert!(!refreshed.contains("Add checks.gates[] section"));

        // Everything from `## Validation` onward must remain byte-for-byte identical.
        let orig_val = &original[original.find("## Validation").unwrap()..];
        let new_val = &refreshed[refreshed.find("## Validation").unwrap()..];
        assert_eq!(new_val, orig_val);
        assert!(refreshed.contains("Closes #21"));
        assert!(refreshed.contains(&format!("trace_id={trace_id}")));
    }

    #[test]
    fn refresh_pr_body_summary_handles_edge_cases_and_preserves_footers_and_fences() {
        // Empty / whitespace-only bullets return None so caller skips body mutation.
        assert_eq!(
            refresh_pr_body_summary("## Summary\n\nKeep me\n", &[]),
            None
        );
        assert_eq!(
            refresh_pr_body_summary(
                "## Summary\n\nKeep me\n",
                &["  ".to_string(), "-   ".to_string()]
            ),
            None
        );

        // No `## Validation` heading, fenced code inside `## Summary` containing `## Validation`,
        // followed by standalone `Closes #42` and trace anchor.
        let fenced_body = "\
## Summary

Example snippet:
```markdown
## Validation
Closes #999
```

Closes #42

<!-- fabrica:trace v=1 issue=42 trace_id=abc claimed_at=2026-12-13T00:00:00Z -->
";
        let refreshed =
            refresh_pr_body_summary(fenced_body, &["Updated concise summary".to_string()]).unwrap();
        assert_eq!(
            refreshed,
            "\
## Summary

- Updated concise summary

Closes #42

<!-- fabrica:trace v=1 issue=42 trace_id=abc claimed_at=2026-12-13T00:00:00Z -->
"
        );

        // Body without `## Summary` prepends it while preserving existing validation & footer.
        let no_summary = "## Validation\n\n- Passed\n\nCloses #7\n";
        let prepended =
            refresh_pr_body_summary(no_summary, &["Clarify PR scope".to_string()]).unwrap();
        assert_eq!(
            prepended,
            "## Summary\n\n- Clarify PR scope\n\n## Validation\n\n- Passed\n\nCloses #7\n"
        );

        // CRLF preservation and extra human section after `## Summary`.
        let crlf = "## Summary\r\n\r\nOld\r\n\r\n## Notes\r\n\r\nHuman note\r\n\r\n## Validation\r\n\r\nCloses #8\r\n";
        let crlf_refreshed = refresh_pr_body_summary(crlf, &["New bullet".to_string()]).unwrap();
        assert_eq!(
            crlf_refreshed,
            "## Summary\r\n\r\n- New bullet\r\n\r\n## Notes\r\n\r\nHuman note\r\n\r\n## Validation\r\n\r\nCloses #8\r\n"
        );
    }

    #[test]
    fn refresh_pr_body_summary_preserves_sections_after_inline_triple_backtick_and_indented_fences()
    {
        let trace_id = compute_issue_trace_id("example-org/example-repo", 316);
        let inline_span_body = format!(
            "## Summary\n\n\
             ```json``` blocks are rendered inline without opening a code fence.\n\n\
             ## Validation\n\n\
             - **Runner local gate (`runner_gate`):** `./tools/check` — **PASSED**\n\n\
             Closes #316\n\n\
             <!-- fabrica:trace v=1 issue=316 trace_id={trace_id} claimed_at=2026-12-14T00:00:00Z -->\n"
        );
        let refreshed_inline = refresh_pr_body_summary(
            &inline_span_body,
            &["Fix CommonMark fence handling".to_string()],
        )
        .unwrap();
        assert!(refreshed_inline.contains("## Validation"));
        assert!(refreshed_inline.contains("Closes #316"));
        assert!(refreshed_inline.contains(&format!("trace_id={trace_id}")));
        assert!(!refreshed_inline.contains("```json``` blocks"));

        let indented_fence_body = format!(
            "## Summary\n\n\
             Indented code block example:\n\n\
             {indented_block}\n\n\
             ## Validation\n\n\
             - **Runner local gate (`runner_gate`):** `./tools/check` — **PASSED**\n\n\
             Closes #316\n\n\
             <!-- fabrica:trace v=1 issue=316 trace_id={trace_id} claimed_at=2026-12-14T00:00:00Z -->\n",
            indented_block = "    ```rust\n    let x = 1;",
        );
        let refreshed_indented = refresh_pr_body_summary(
            &indented_fence_body,
            &["Preserve runner-managed footers".to_string()],
        )
        .unwrap();
        assert!(refreshed_indented.contains("## Validation"));
        assert!(refreshed_indented.contains("Closes #316"));
        assert!(refreshed_indented.contains(&format!("trace_id={trace_id}")));
        assert!(!refreshed_indented.contains("let x = 1;"));
    }

    #[test]
    fn refresh_pr_body_summary_normalizes_embedded_newlines_in_bullets() {
        let trace_id = compute_issue_trace_id("example-org/example-repo", 316);
        let original = format!(
            "## Summary\n\n\
             - Initial bullet\n\n\
             ## Validation\n\n\
             - PASSED\n\n\
             Closes #316\n\n\
             <!-- fabrica:trace v=1 issue=316 trace_id={trace_id} claimed_at=2026-12-14T00:00:00Z -->\n"
        );

        let refreshed = refresh_pr_body_summary(
            &original,
            &[
                "- First line\n## Fake Heading\r\n  continued detail".to_string(),
                "Second bullet\rthird part".to_string(),
            ],
        )
        .unwrap();

        assert!(refreshed.starts_with(
            "## Summary\n\n- First line ## Fake Heading continued detail\n- Second bullet third part\n\n## Validation\n"
        ));

        // Subsequent Stage 5a round must still replace the entire summary cleanly without
        // getting split on a synthetic `## Fake Heading` boundary.
        let refreshed_again =
            refresh_pr_body_summary(&refreshed, &["Final clean summary".to_string()]).unwrap();
        assert!(!refreshed_again.contains("Fake Heading"));
        assert!(refreshed_again.contains("## Validation"));
        assert!(refreshed_again.contains("Closes #316"));
        assert!(refreshed_again.contains(&format!("trace_id={trace_id}")));
    }

    #[test]
    fn clean_pr_title_and_resolve_pr_title_normalize_embedded_newlines() {
        assert_eq!(clean_pr_title("  \r\n \n  "), None);
        assert_eq!(
            clean_pr_title("  feat(core): fix fence\r\n  handling\n\nproperly  "),
            Some("feat(core): fix fence handling properly".to_string())
        );

        let impl_out = ImplementationOutput {
            schema_version: 1,
            stage: Stage::Implementation,
            summary: "Summary".to_string(),
            status: ImplementationStatus::Completed,
            commit_summary: Some("fix(core): fallback\ntitle".to_string()),
            pr_title: Some("fix(core): primary\r\ntitle".to_string()),
            pr_summary_bullets: vec![],
            tests_run: vec![],
            blocking_reason: None,
        };
        assert_eq!(
            resolve_pr_title(&impl_out, 316, "Issue\ntitle"),
            "fix(core): primary title"
        );
    }

    #[test]
    fn is_transient_local_gate_crash_classifies_signals_and_crash_signatures_precisely() {
        let make = |passed: bool,
                    cancelled: bool,
                    timed_out: bool,
                    exit_code: Option<i32>,
                    output_tail: &str| LocalGateCommandResult {
            command: "./tools/check".to_string(),
            category: CommandCategory::Check,
            command_fingerprint: "cmd:tools_check".to_string(),
            cache_state: CacheState::Cold,
            exit_code,
            passed,
            timed_out,
            cancelled,
            duration_ms: 100,
            output_tail: output_tail.to_string(),
        };

        // Passed, cancelled, and timed-out results are never classified as transient crashes.
        assert!(!is_transient_local_gate_crash(&make(
            true,
            false,
            false,
            Some(0),
            "SIGBUS"
        )));
        assert!(!is_transient_local_gate_crash(&make(
            false, true, false, None, "SIGBUS"
        )));
        assert!(!is_transient_local_gate_crash(&make(
            false, false, true, None, "SIGSEGV"
        )));

        // Direct OS signal termination (exit_code: None) -> transient crash.
        assert!(is_transient_local_gate_crash(&make(
            false, false, false, None, ""
        )));

        // POSIX shell signal exit codes 129..=192 -> transient crash.
        for sig_exit in [129, 134, 135, 137, 138, 139, 192] {
            assert!(
                is_transient_local_gate_crash(&make(false, false, false, Some(sig_exit), "")),
                "expected exit code {sig_exit} to classify as transient crash"
            );
        }

        // Non-signal exit codes without crash signatures -> NOT a transient crash.
        for normal_exit in [1, 2, 126, 127, 128, 193] {
            assert!(
                !is_transient_local_gate_crash(&make(
                    false,
                    false,
                    false,
                    Some(normal_exit),
                    "error[E0308]: mismatched types"
                )),
                "expected exit code {normal_exit} to NOT classify as transient crash"
            );
        }

        // Crash signatures in output_tail even when wrapped by a parent script returning exit 1.
        for tail in [
            "Process terminated with SIGBUS while running webapp tests",
            "fatal: received sigsegv in worker",
            "Abort trap: 6 (SIGABRT)",
            "Illegal instruction: SIGILL",
            "zsh: bus error  npx vitest run",
            "Segmentation fault (core dumped)",
            "Error: Worker exited unexpectedly",
            "Vitest worker fork exited with signal 10",
            "Child process killed by signal 11",
        ] {
            assert!(
                is_transient_local_gate_crash(&make(false, false, false, Some(1), tail)),
                "expected output tail `{tail}` to classify as transient crash"
            );
        }

        // Word-boundary check: normal identifiers containing signal substrings must not match.
        assert!(!is_transient_local_gate_crash(&make(
            false,
            false,
            false,
            Some(1),
            "test my_sigbus_handler ... FAILED\nassertion `left == right` failed"
        )));
    }
}
