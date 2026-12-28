use crate::app::{AgentAppTokenProvider, DEFAULT_GITHUB_API_BASE_URL};
use chrono::{DateTime, Utc};
use fabrica_core::agent::{
    AssignmentEventType, CreatedIssue, DraftTransitionOutcome, IssueAssignmentEvent,
    LABEL_NEEDS_REVIEW, LabelApplication, MergePullRequestResult, NeedsHumanEvent,
    ReviewRequestOutcome, ReviewWaitHistory, TriageObservation, WorkflowPushCapability,
};
use fabrica_core::attempt::{
    AuthorAssociation, NEEDS_HUMAN_LABEL, NeedsHumanUnlabelEvent, PrConversationComment,
};
use fabrica_core::backlog::{IssueStateReason, LiveIssueState, WorkGraphCapabilities};
use fabrica_core::check_run::{CheckAnnotation, CheckRunRequest, CheckRunResult, PreparedCheckRun};
use fabrica_core::config::{LogLevel, MergeStrategy};
use fabrica_core::convergence::{
    CheckRunInfo, CiCheckKind, CiReadMode, PrReview, PrReviewThread, PrReviewThreadComment,
    ReviewCommentSource, ReviewDismissalOutcome, ReviewDismissalRequest, ReviewDismissalState,
    ReviewSubmissionOutcome, ReviewSubmissionRequest, is_check_passing_conclusion,
};
use fabrica_core::diagnostics::{BacklogDiscoveryError, resolve_backlog_issue_number};
use fabrica_core::governance::{
    DEFAULT_BRANCH_RULESET_NAME, RepoRuleset, RepositoryRule, RulesetPayload, RulesetSummary,
};
use fabrica_core::http::{
    HttpParseError, RateLimitInfo, compute_rate_limit_backoff, link_header_has_next_rel,
    parse_gh_api_include_output, parse_next_link_endpoint, requested_per_page,
};
use fabrica_core::init::InitActionStatus;
use fabrica_core::marker::{ActorUserType, TrustedActorPolicy};
use fabrica_core::output::DiffSide;
use fabrica_core::routing::{Actor, NEEDS_TRIAGE_LABEL, TimelineUnlabelEvent};
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_core::telemetry::{
    BacklogCapability, BacklogCapabilityUnavailableFields, CorrelationContext, LogRecord,
    RepoOwnerType, TelemetrySink, events,
};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, OnceCell};

pub mod capacity;
mod delivery;
mod ejection;
mod observation;
mod pending;

const MAX_RATE_LIMIT_RETRIES: u32 = 3;

/// Default safety cap on the number of REST or GraphQL pages followed per paginated read.
pub const DEFAULT_MAX_PAGINATION_PAGES: usize = 50;

/// Maximum number of issue/PR aliases requested in a single GraphQL batch query.
pub const ISSUE_STATE_BATCH_CHUNK_SIZE: usize = 50;

fn queryable_issue_number(number: u64) -> bool {
    // GitHub's GraphQL Int is signed 32-bit, and issue numbers start at one.
    number > 0 && i32::try_from(number).is_ok()
}

const CLOSING_ISSUES_BATCH_SIZE: usize = 20;
const CLOSING_ISSUES_FIELD: &str = "closingIssuesReferences(first: 100) {
    totalCount pageInfo { hasNextPage } nodes { number repository { nameWithOwner } }
}";

const REVIEW_COMMENTS_FRAGMENT: &str = "
fragment ReviewComments on PullRequestReviewCommentConnection {
  totalCount
  pageInfo { hasNextPage endCursor }
  nodes {
    id
    databaseId
    commit { oid }
    author { __typename login }
    authorAssociation
    body
    createdAt
  }
}";

/// Page size for GraphQL `Issue.blockedBy(first: ...)` hydration (ADR 0019 Section 3).
pub const BLOCKED_BY_PAGE_SIZE: usize = 25;

/// A single visible native GitHub `blockedBy` issue returned by GraphQL (ADR 0019 Section 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeBlockedByNode {
    pub number: u64,
    pub state: LiveIssueState,
    /// `owner/name` of the blocker's repository, when reported by GraphQL.
    pub repo_name_with_owner: Option<String>,
}

/// Complete hydrated `blockedBy` snapshot for a single GitHub issue (ADR 0019 Section 3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeBlockedBySnapshot {
    /// Total blocker count reported by GitHub (`blockedBy.totalCount`), including any redacted
    /// private cross-repository blockers invisible to the runner's token.
    pub total_count: usize,
    /// All visible blocker nodes collected across all pages.
    pub nodes: Vec<NativeBlockedByNode>,
    /// Whether `pageInfo.hasNextPage` remained `true` (always `false` after full pagination).
    pub has_next_page: bool,
}

impl NativeBlockedBySnapshot {
    /// Number of redacted private cross-repository blockers inferred from
    /// `!pageInfo.hasNextPage && totalCount > nodes.len()`.
    #[must_use]
    pub const fn inaccessible_cross_repo_count(&self) -> usize {
        if self.has_next_page {
            0
        } else {
            self.total_count.saturating_sub(self.nodes.len())
        }
    }
}

/// Result entry returned by [`GhClient::get_issue_states_batch`] for a single issue/PR number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydratedIssueState {
    pub state: LiveIssueState,
    /// Present when `include_blocked_by` was `true` and the item is a GitHub `Issue`.
    pub blocked_by: Option<NativeBlockedBySnapshot>,
}

/// Raw subprocess result from invoking `gh`.
#[derive(Debug, Clone)]
pub struct GhCommandOutput {
    pub status_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl GhCommandOutput {
    pub const fn success(&self) -> bool {
        self.status_code == 0
    }
}

/// Abstract executor for `gh` commands so rate limiting, `ETag` caching, and env isolation
/// can be verified deterministically in unit tests without live network calls.
pub trait GhExecutor: Send + Sync {
    fn exec(
        &self,
        args: &[String],
        cwd: Option<&Path>,
        env_overrides: &[(String, String)],
        env_removals: &[String],
    ) -> impl std::future::Future<Output = Result<GhCommandOutput, GhError>> + Send;
}

/// Production `gh` CLI executor backed by `tokio::process::Command`.
#[derive(Debug, Default, Clone)]
pub struct SystemGhExecutor;

impl GhExecutor for SystemGhExecutor {
    async fn exec(
        &self,
        args: &[String],
        cwd: Option<&Path>,
        env_overrides: &[(String, String)],
        env_removals: &[String],
    ) -> Result<GhCommandOutput, GhError> {
        let mut cmd = Command::new("gh");
        cmd.args(args)
            .env_remove(fabrica_core::secret::TELEMETRY_READ_TOKEN_ENV)
            .kill_on_drop(true);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }

        // Explicitly scrub all Copilot credentials from every `gh` child process (ADR 0003).
        for key in env_removals {
            cmd.env_remove(key);
        }
        for (k, _) in std::env::vars() {
            if k == "COPILOT_GITHUB_TOKEN" || k.starts_with("COPILOT_PROVIDER_") {
                cmd.env_remove(&k);
            }
        }
        for (k, v) in env_overrides {
            cmd.env(k, v);
        }

        let output = cmd
            .output()
            .await
            .map_err(|e| GhError::SpawnFailed(e.to_string()))?;

        Ok(GhCommandOutput {
            status_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// Computes the exact environment overrides and removals for `gh` subprocesses per ADR 0003.
pub fn build_gh_subprocess_env(
    gh_token: Option<&SecretString>,
    inherited_env_keys: &[String],
) -> (Vec<(String, String)>, Vec<String>) {
    let mut overrides = vec![
        ("GH_PROMPT_DISABLED".to_string(), "1".to_string()),
        ("GH_NO_UPDATE_NOTIFIER".to_string(), "1".to_string()),
    ];
    if let Some(token) = gh_token
        && !token.is_empty()
    {
        overrides.push(("GH_TOKEN".to_string(), token.expose().to_string()));
    }

    let mut removals = vec!["COPILOT_GITHUB_TOKEN".to_string()];
    for key in inherited_env_keys {
        if key.starts_with("COPILOT_PROVIDER_") && !removals.contains(key) {
            removals.push(key.clone());
        }
    }

    (overrides, removals)
}

#[derive(Debug, Clone)]
pub struct GhApiResponse {
    pub status_code: u16,
    pub body: String,
    pub etag: Option<String>,
    /// Raw HTTP `Link` response header when returned by GitHub REST endpoints.
    pub link: Option<String>,
    /// Server-side `Date` response header exposed for ADR 0004 server-clock lock expiry.
    pub server_date: Option<DateTime<Utc>>,
    pub rate_limit: RateLimitInfo,
    pub from_cache: bool,
}

#[derive(Debug, Clone)]
struct CachedEntry {
    etag: String,
    body: String,
}

#[derive(Debug, thiserror::Error)]
pub enum GhError {
    #[error("failed to spawn gh CLI: {0}")]
    SpawnFailed(String),

    #[error("gh command failed (exit {exit_code}): {message}")]
    CommandFailed { exit_code: i32, message: String },

    #[error("failed to parse gh HTTP response: {0}")]
    HttpParse(#[from] HttpParseError),

    #[error("failed to parse GitHub JSON payload: {0}")]
    Json(String),

    #[error("GitHub API returned HTTP {status_code}: {message}")]
    ApiStatus { status_code: u16, message: String },

    #[error("GitHub rate pressure: backoff {0:?}")]
    DeferralBackoff(Duration),

    #[error("GitHub API pagination error: {0}")]
    Pagination(String),

    #[error("incomplete native dependency graph: {0}")]
    DependencyGraph(String),

    #[error("cannot publish Check Run: {0}")]
    CheckRun(String),

    #[error("invalid review dismissal: {0}")]
    InvalidReviewDismissal(&'static str),

    #[error("cannot provision Repository Ruleset: {0}")]
    RulesetProvisioning(&'static str),

    #[error("{0}")]
    BacklogDiscovery(#[from] BacklogDiscoveryError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulesetForbidden {
    PlanRestriction,
    Permission,
}

impl GhError {
    pub(crate) fn is_ambiguous_write(&self) -> bool {
        matches!(
            self,
            Self::CommandFailed { .. }
                | Self::SpawnFailed(_)
                | Self::HttpParse(_)
                | Self::Json(_)
                | Self::ApiStatus {
                    status_code: 408 | 500 | 502..=599,
                    ..
                }
        )
    }

    /// Classify Rulesets endpoint failures without losing the original HTTP diagnostic.
    pub fn ruleset_forbidden(&self) -> Option<RulesetForbidden> {
        let Self::ApiStatus {
            status_code: 403,
            message,
        } = self
        else {
            return None;
        };
        let message = api_error_message(message).unwrap_or_else(|| message.to_ascii_lowercase());
        if is_github_plan_upgrade_message(&message) {
            Some(RulesetForbidden::PlanRestriction)
        } else {
            Some(RulesetForbidden::Permission)
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhIssue {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(rename = "type", default)]
    pub issue_type: Option<GhIssueType>,
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    pub state: String,
    #[serde(default)]
    pub state_reason: Option<String>,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    pub user: Option<GhUser>,
    #[serde(default)]
    pub labels: Vec<GhLabel>,
    #[serde(default)]
    pub assignees: Vec<GhUser>,
    /// Present on GitHub `/issues` responses when the item is actually a pull request.
    #[serde(default)]
    pub pull_request: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhIssueType {
    pub name: String,
}

impl GhIssue {
    pub fn author(&self) -> Option<Actor> {
        self.user.as_ref().map(GhUser::to_actor)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhUser {
    pub login: String,
    #[serde(rename = "type", default)]
    pub user_type: Option<String>,
}

impl GhUser {
    pub fn to_actor(&self) -> Actor {
        let is_bot = self
            .user_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("Bot"))
            || self.login.to_ascii_lowercase().ends_with("[bot]");
        Actor {
            login: self.login.clone(),
            is_bot,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhLabel {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhPullRequest {
    pub number: u64,
    pub node_id: Option<String>,
    #[serde(default)]
    pub draft: bool,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    pub state: String,
    pub user: Option<GhUser>,
    pub head: GhGitRef,
    pub base: GhGitRef,
    #[serde(default)]
    pub labels: Vec<GhLabel>,
    #[serde(default)]
    pub assignees: Vec<GhUser>,
    #[serde(default)]
    pub mergeable: Option<bool>,
    #[serde(default)]
    pub mergeable_state: Option<String>,
    // Only GraphQL exposes this field; REST list and detail responses omit it.
    #[serde(skip)]
    pub review_decision: Option<String>,
    #[serde(skip)]
    pub head_pusher: Option<String>,
    #[serde(skip)]
    pub closing_issues: Option<Vec<u64>>,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhIssueComment {
    pub id: u64,
    #[serde(default)]
    pub user: Option<GhUser>,
    #[serde(default)]
    pub author_association: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhCreatedPullRequest {
    pub number: u64,
    pub node_id: Option<String>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub html_url: String,
    pub head: GhGitRef,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhGitRefRepo {
    pub full_name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhGitRef {
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub sha: String,
    #[serde(default)]
    pub repo: Option<GhGitRefRepo>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhCheckRun {
    #[serde(default)]
    pub id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub details_url: Option<String>,
    #[serde(default)]
    pub workflow_name: Option<String>,
    #[serde(default)]
    pub run_id: Option<u64>,
    #[serde(default)]
    pub run_attempt: Option<u32>,
    #[serde(default)]
    pub runner_label: Option<String>,
}

impl GhCheckRun {
    pub fn into_check_run_info(self) -> CheckRunInfo {
        let extracted_run_id = self
            .run_id
            .or_else(|| self.details_url.as_deref().and_then(extract_actions_run_id));
        CheckRunInfo {
            id: self.id,
            name: self.name,
            kind: CiCheckKind::CheckRun,
            workflow_name: self.workflow_name,
            status: self.status,
            conclusion: self.conclusion,
            started_at: self.started_at,
            completed_at: self.completed_at,
            run_id: extracted_run_id,
            run_attempt: self.run_attempt.unwrap_or(1),
            runner_label: self.runner_label,
            details_url: self.details_url,
            description: None,
            app_slug: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct CheckRunsEnvelope<T = GhCheckRun> {
    total_count: Option<usize>,
    check_runs: Vec<T>,
}

#[derive(Deserialize)]
struct GitHubId {
    id: u64,
}

#[derive(Deserialize)]
struct CheckRunIdentity {
    id: u64,
    name: String,
    head_sha: String,
    app: Option<GitHubId>,
}

#[derive(Debug, Deserialize)]
struct CombinedCommitStatus {
    total_count: Option<usize>,
    statuses: Vec<GhCommitStatus>,
}

#[derive(Debug, Deserialize)]
struct GhCommitStatus {
    id: u64,
    context: String,
    state: String,
    created_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
    target_url: Option<String>,
    description: Option<String>,
}

impl GhCommitStatus {
    fn into_check_run_info(self) -> CheckRunInfo {
        let state = self.state.to_ascii_lowercase();
        let pending = state == "pending";
        let conclusion = if pending {
            None
        } else if state != "success" && is_check_passing_conclusion(Some(&state)) {
            // Check Run-only conclusions like "neutral" must not pass as Commit Statuses.
            Some(format!("unknown:{state}"))
        } else {
            Some(state)
        };
        CheckRunInfo {
            id: self.id,
            name: self.context,
            kind: CiCheckKind::CommitStatus,
            workflow_name: None,
            status: if pending { "in_progress" } else { "completed" }.into(),
            conclusion,
            started_at: self.created_at,
            completed_at: if pending { None } else { self.updated_at },
            run_id: None,
            run_attempt: 1,
            runner_label: None,
            details_url: self.target_url,
            description: self.description,
            app_slug: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct WorkflowRunAttemptResponse {
    #[serde(default)]
    run_attempt: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct RawPrReview {
    id: u64,
    #[serde(default)]
    user: Option<GhUser>,
    #[serde(default)]
    author_association: Option<String>,
    state: String,
    #[serde(default)]
    commit_id: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    submitted_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize)]
struct CollaboratorPermissionResponse {
    #[serde(default)]
    permission: String,
}

#[derive(Debug, Deserialize)]
struct GraphqlPullRequestResponse<T> {
    data: Option<GraphqlRepoData<T>>,
    #[serde(default)]
    errors: Vec<GraphqlErrorItem>,
}

#[derive(Debug, Deserialize)]
struct GraphqlRepoData<T> {
    repository: Option<GraphqlPrData<T>>,
}

#[derive(Debug, Deserialize)]
struct GraphqlPrData<T> {
    #[serde(rename = "pullRequest")]
    pull_request: Option<T>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphqlReviewDecision {
    head_ref_oid: String,
    review_decision: Option<String>,
    #[serde(default)]
    commits: Option<GraphqlHeadCommitConnection>,
    #[serde(default)]
    closing_issues_references: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct GraphqlHeadCommitConnection {
    #[serde(default)]
    nodes: Vec<GraphqlPullRequestCommitNode>,
}

#[derive(Debug, Deserialize)]
struct GraphqlPullRequestCommitNode {
    commit: Option<GraphqlHeadCommit>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphqlHeadCommit {
    oid: String,
    #[serde(default)]
    committed_via_web: bool,
    #[serde(default)]
    committer: Option<GraphqlGitActor>,
    #[serde(default)]
    author: Option<GraphqlGitActor>,
}

#[derive(Debug, Deserialize)]
struct GraphqlGitActor {
    user: Option<GraphqlActorLogin>,
}

#[derive(Debug, Deserialize)]
struct GraphqlActorLogin {
    login: String,
}

#[derive(Debug, Deserialize)]
struct GhRepoActivity {
    #[serde(default)]
    activity_type: String,
    #[serde(default)]
    after: String,
    #[serde(default)]
    actor: Option<GhUser>,
}

fn extract_head_commit_actor(
    commits: Option<&GraphqlHeadCommitConnection>,
    head_sha: &str,
) -> Option<String> {
    let commit = commits?.nodes.last()?.commit.as_ref()?;
    if !commit.oid.eq_ignore_ascii_case(head_sha) {
        return None;
    }
    let actor_login = |actor: Option<&GraphqlGitActor>| {
        actor
            .and_then(|a| a.user.as_ref())
            .map(|u| u.login.trim())
            .filter(|login| !login.is_empty())
            .map(ToString::to_string)
    };
    if commit.committed_via_web {
        return actor_login(commit.author.as_ref());
    }
    actor_login(commit.committer.as_ref())
        .filter(|login| !login.eq_ignore_ascii_case("web-flow"))
        .or_else(|| actor_login(commit.author.as_ref()))
}

#[derive(Debug, Deserialize)]
struct GraphqlReviewThreadsNode {
    #[serde(rename = "reviewThreads")]
    review_threads: GraphqlReviewThreadNodes,
}

#[derive(Debug, Deserialize)]
struct GraphqlPageInfo {
    #[serde(rename = "hasNextPage")]
    has_next_page: bool,
    #[serde(rename = "endCursor")]
    end_cursor: Option<String>,
}

impl GraphqlPageInfo {
    fn next_cursor(
        self,
        connection: &str,
        seen: &mut HashSet<String>,
        max_pages: usize,
    ) -> Result<Option<String>, GhError> {
        if !self.has_next_page {
            return Ok(None);
        }
        let cursor = self
            .end_cursor
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| {
                GhError::Pagination(format!(
                    "GraphQL {connection} returned hasNextPage=true without an endCursor"
                ))
            })?;
        if !seen.insert(cursor.clone()) {
            return Err(GhError::Pagination(format!(
                "GraphQL {connection} pagination loop detected: repeated cursor"
            )));
        }
        if seen.len() >= max_pages {
            return Err(GhError::Pagination(format!(
                "pagination safety limit of {max_pages} pages exceeded for GraphQL {connection}"
            )));
        }
        Ok(Some(cursor))
    }
}

#[derive(Debug, Deserialize)]
struct GraphqlReviewThreadNodes {
    #[serde(rename = "pageInfo")]
    page_info: GraphqlPageInfo,
    nodes: Vec<GraphqlReviewThread>,
}

#[derive(Debug, Deserialize)]
struct GraphqlThreadResponse {
    data: Option<GraphqlThreadData>,
    #[serde(default)]
    errors: Vec<GraphqlErrorItem>,
}

#[derive(Debug, Deserialize)]
struct GraphqlThreadData {
    node: Option<GraphqlReviewThread>,
}

#[derive(Debug, Deserialize)]
struct GraphqlReviewThread {
    id: String,
    #[serde(rename = "isResolved", default)]
    is_resolved: bool,
    #[serde(rename = "isOutdated", default)]
    is_outdated: bool,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    line: Option<u32>,
    #[serde(rename = "startLine")]
    start_line: Option<u32>,
    #[serde(rename = "diffSide")]
    diff_side: Option<DiffSide>,
    #[serde(rename = "startDiffSide")]
    start_diff_side: Option<DiffSide>,
    comments: GraphqlThreadCommentNodes,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphqlThreadCommentNodes {
    total_count: usize,
    page_info: GraphqlPageInfo,
    nodes: Vec<GraphqlThreadComment>,
}

#[derive(Debug, Deserialize)]
struct GraphqlThreadComment {
    id: String,
    commit: Option<GraphqlCommit>,
    #[serde(rename = "databaseId", default)]
    database_id: Option<u64>,
    #[serde(default)]
    author: Option<GraphqlActor>,
    #[serde(rename = "authorAssociation", default)]
    author_association: Option<String>,
    #[serde(default)]
    body: String,
    #[serde(rename = "createdAt", default)]
    created_at: Option<DateTime<Utc>>,
}

impl From<GraphqlThreadComment> for PrReviewThreadComment {
    fn from(c: GraphqlThreadComment) -> Self {
        Self {
            id: c.id,
            database_id: c.database_id,
            commit_id: c.commit.map(|commit| commit.oid),
            author: c
                .author
                .map_or_else(|| "unknown".to_string(), GraphqlActor::into_login),
            author_association: parse_author_association(c.author_association.as_deref()),
            body: c.body,
            created_at: c.created_at,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GraphqlCommit {
    oid: String,
}

#[derive(Debug, Deserialize)]
struct GraphqlActor {
    #[serde(rename = "__typename", default)]
    typename: Option<String>,
    login: String,
}

impl GraphqlActor {
    fn into_login(self) -> String {
        if self.typename.as_deref() == Some("Bot")
            && !self.login.to_ascii_lowercase().ends_with("[bot]")
        {
            format!("{}[bot]", self.login)
        } else {
            self.login
        }
    }
}

#[derive(Debug, Deserialize)]
struct GraphqlErrorItem {
    #[serde(rename = "type", default)]
    error_type: Option<String>,
    #[serde(default)]
    message: String,
    #[serde(default)]
    path: Vec<serde_json::Value>,
}

impl GraphqlErrorItem {
    fn missing_repository_alias(&self) -> Option<&str> {
        if self.error_type.as_deref() == Some("NOT_FOUND") && self.path.len() == 2 {
            self.repository_alias()
        } else {
            None
        }
    }

    fn repository_alias(&self) -> Option<&str> {
        match self.path.as_slice() {
            [root, alias, ..] if root == "repository" => alias.as_str(),
            _ => None,
        }
    }

    fn is_closing_issues_error(&self) -> bool {
        (self.repository_alias() == Some("pullRequest")
            && self
                .path
                .get(2)
                .is_some_and(|field| field == "closingIssuesReferences"))
            || (self.repository_alias().is_none()
                && self.message.contains("closingIssuesReferences"))
    }

    fn is_unsupported_parent_field(&self) -> bool {
        let message = self.message.to_ascii_lowercase();
        if self.error_type.as_deref() == Some("undefinedField") {
            return self.path.last().is_some_and(|field| field == "parent")
                || message.contains("parent");
        }
        // A missing parent issue is not evidence that the schema lacks Issue.parent.
        matches!(
            self.error_type.as_deref(),
            None | Some("GRAPHQL_VALIDATION_FAILED")
        ) && message.contains("field")
            && message.contains("parent")
            && [
                "doesn't exist",
                "does not exist",
                "cannot query field",
                "unknown field",
                "not supported",
            ]
            .iter()
            .any(|needle| message.contains(needle))
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct GraphqlResponse {
    #[serde(default)]
    data: serde_json::Value,
    #[serde(default)]
    errors: Vec<GraphqlErrorItem>,
}

impl GraphqlResponse {
    pub(crate) fn is_rate_limited(&self) -> bool {
        self.errors.iter().any(|error| {
            error
                .error_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case("RATE_LIMITED"))
        })
    }
}

#[derive(Debug, Deserialize)]
struct GraphqlBlockedByRepo {
    #[serde(rename = "nameWithOwner", default)]
    name_with_owner: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphqlBlockedByIssueNode {
    number: u64,
    #[serde(default)]
    state: Option<String>,
    #[serde(rename = "stateReason", default)]
    state_reason: Option<String>,
    #[serde(default)]
    repository: Option<GraphqlBlockedByRepo>,
}

#[derive(Debug, Deserialize)]
struct GraphqlBlockedByPageInfo {
    #[serde(rename = "hasNextPage")]
    has_next_page: bool,
    #[serde(rename = "endCursor", default)]
    end_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphqlBlockedByConnection {
    #[serde(rename = "totalCount")]
    total_count: usize,
    #[serde(rename = "pageInfo")]
    page_info: GraphqlBlockedByPageInfo,
    nodes: Vec<Option<GraphqlBlockedByIssueNode>>,
}

#[derive(Debug, Deserialize)]
struct GraphqlIssueStateNode {
    #[serde(rename = "__typename", default)]
    typename: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(rename = "stateReason", default)]
    state_reason: Option<String>,
    #[serde(rename = "blockedBy", default)]
    blocked_by: Option<GraphqlBlockedByConnection>,
}

#[derive(Debug, Deserialize)]
struct GraphqlBatchIssueStatesData {
    repository: Option<HashMap<String, Option<GraphqlIssueStateNode>>>,
}

#[derive(Debug, Deserialize)]
struct GraphqlBatchIssueStatesResponse {
    #[serde(default)]
    data: Option<GraphqlBatchIssueStatesData>,
    #[serde(default)]
    errors: Vec<GraphqlErrorItem>,
}

#[derive(Debug, Deserialize)]
struct GraphqlSingleIssueBlockedByNode {
    #[serde(rename = "blockedBy", default)]
    blocked_by: Option<GraphqlBlockedByConnection>,
}

#[derive(Debug, Deserialize)]
struct GraphqlSingleIssueBlockedByRepo {
    #[serde(default)]
    issue: Option<GraphqlSingleIssueBlockedByNode>,
}

#[derive(Debug, Deserialize)]
struct GraphqlSingleIssueBlockedByData {
    #[serde(default)]
    repository: Option<GraphqlSingleIssueBlockedByRepo>,
}

#[derive(Debug, Deserialize)]
struct GraphqlSingleIssueBlockedByResponse {
    #[serde(default)]
    data: Option<GraphqlSingleIssueBlockedByData>,
    #[serde(default)]
    errors: Vec<GraphqlErrorItem>,
}

#[derive(Debug, Deserialize)]
struct GraphqlWorkGraphOwner {
    #[serde(rename = "__typename", default)]
    typename: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphqlWorkGraphBlockedByProbe {
    #[serde(rename = "totalCount", default)]
    _total_count: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct GraphqlWorkGraphIssueProbe {
    #[serde(rename = "blockedBy", default)]
    blocked_by: Option<GraphqlWorkGraphBlockedByProbe>,
}

#[derive(Debug, Deserialize)]
struct GraphqlWorkGraphIssuesConnection {
    #[serde(default)]
    nodes: Vec<Option<GraphqlWorkGraphIssueProbe>>,
}

#[derive(Debug, Deserialize)]
struct GraphqlWorkGraphRepository {
    #[serde(default)]
    owner: Option<GraphqlWorkGraphOwner>,
    #[serde(default)]
    issues: Option<GraphqlWorkGraphIssuesConnection>,
}

#[derive(Debug, Deserialize)]
struct GraphqlWorkGraphProbeData {
    #[serde(default)]
    repository: Option<GraphqlWorkGraphRepository>,
}

#[derive(Debug, Deserialize)]
struct GraphqlWorkGraphProbeResponse {
    #[serde(default)]
    data: Option<GraphqlWorkGraphProbeData>,
    #[serde(default)]
    errors: Vec<GraphqlErrorItem>,
}

#[derive(Debug, Deserialize)]
struct RawTimelineEvent {
    #[serde(default)]
    id: serde_json::Value,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    actor: Option<GhUser>,
    #[serde(default)]
    assignee: Option<GhUser>,
    #[serde(default)]
    label: Option<GhLabel>,
    #[serde(default)]
    created_at: Option<DateTime<Utc>>,
}

/// GitHub timelines are oldest first. Select the last transition before
/// inspecting its timestamp so an undated removal cannot revive an older one.
fn latest_triage_removal(events: &[RawTimelineEvent]) -> Option<DateTime<Utc>> {
    for event in events.iter().rev() {
        let kind = event
            .event
            .as_deref()
            .filter(|kind| !kind.trim().is_empty())?;
        if !matches!(kind, "labeled" | "unlabeled") {
            continue;
        }
        let name = &event.label.as_ref()?.name;
        if name.trim().is_empty() || name.trim() != name {
            return None;
        }
        if name.eq_ignore_ascii_case(NEEDS_TRIAGE_LABEL) {
            if kind == "labeled" || event.actor.as_ref()?.login.trim().is_empty() {
                return None;
            }
            return event.created_at;
        }
    }
    None
}

/// Ignore unrelated activity, but never skip a malformed transition and use an older interval.
fn review_eligible_since(
    events: &[RawTimelineEvent],
    number: u64,
    is_pr: bool,
) -> Result<Option<DateTime<Utc>>, GhError> {
    let invalid = || {
        GhError::Json(format!(
            "ambiguous review eligibility timeline on #{number}"
        ))
    };
    let mut ids = HashSet::new();
    let mut queued = Some(false);
    let mut unheld = Some(true);
    let mut open = Some(true);
    // A PR may have been opened either Ready or Draft.
    let mut ready = None;
    let mut since = None;
    for event in events {
        let kind = event
            .event
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid)?;
        let (gate, eligible) = match kind {
            "labeled" | "unlabeled" => {
                let name = &event.label.as_ref().ok_or_else(invalid)?.name;
                if name.trim().is_empty() {
                    return Err(invalid());
                }
                if is_pr && name.eq_ignore_ascii_case(LABEL_NEEDS_REVIEW) {
                    (&mut queued, kind == "labeled")
                } else if name.eq_ignore_ascii_case(NEEDS_HUMAN_LABEL) {
                    (&mut unheld, kind == "unlabeled")
                } else {
                    continue;
                }
            }
            "closed" | "reopened" => (&mut open, kind == "reopened"),
            "convert_to_draft" | "ready_for_review" if is_pr => {
                (&mut ready, kind == "ready_for_review")
            }
            _ => continue,
        };
        let at = event.created_at.ok_or_else(invalid)?;
        let id = event
            .id
            .as_u64()
            .filter(|id| *id != 0)
            .ok_or_else(invalid)?;
        if gate.replace(eligible) == Some(eligible)
            || !ids.insert(id)
            || since.is_some_and(|last| last > at)
        {
            return Err(invalid());
        }
        since = Some(at);
    }
    if [unheld, open, ready].contains(&Some(false)) {
        return Err(GhError::Json(format!(
            "review eligibility paused on #{number}"
        )));
    }
    if is_pr && queued != Some(true) {
        return Ok(None);
    }
    Ok(since)
}

#[derive(Debug, Deserialize)]
struct RepoOwnerInfo {
    #[serde(rename = "type", default)]
    owner_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RepoInfoResponse {
    default_branch: String,
    #[serde(default)]
    has_issues: Option<bool>,
    #[serde(default)]
    owner: Option<RepoOwnerInfo>,
}

#[derive(Debug, Deserialize)]
struct MergePrResponse {
    #[serde(default)]
    sha: String,
    merged: bool,
    #[serde(default)]
    message: String,
}

#[derive(Debug, Deserialize)]
struct CreatedIssueResponse {
    number: u64,
    id: Option<u64>,
    #[serde(default)]
    html_url: String,
}

#[derive(Default)]
pub(crate) struct IssueCreation<'a> {
    pub assignees: &'a [String],
    pub issue_type: Option<&'a str>,
    pub retry_server_errors: bool,
}

#[derive(Debug, Deserialize)]
struct GraphqlIssuePinResponse {
    #[serde(default)]
    data: Option<GraphqlIssuePinData>,
}

#[derive(Debug, Deserialize)]
struct GraphqlIssuePinData {
    #[serde(default)]
    repository: Option<GraphqlIssuePinRepo>,
}

#[derive(Debug, Deserialize)]
struct GraphqlIssuePinRepo {
    #[serde(default)]
    issue: Option<GraphqlIssuePinNode>,
}

#[derive(Debug, Deserialize)]
struct GraphqlIssuePinNode {
    #[serde(rename = "isPinned", default)]
    is_pinned: bool,
}

#[derive(Debug, Deserialize)]
struct BranchCommitResponse {
    commit: BranchCommitInner,
}

#[derive(Debug, Deserialize)]
struct BranchCommitInner {
    tree: TreeShaRef,
}

#[derive(Debug, Deserialize)]
struct TreeShaRef {
    sha: String,
}

#[derive(Debug, Deserialize)]
struct RawGitCommitResponse {
    sha: String,
    message: String,
    committer: RawGitCommitter,
}

#[derive(Debug, Deserialize)]
struct RawGitCommitter {
    date: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
struct RawGitRefResponse {
    object: RawGitRefObject,
}

#[derive(Debug, Deserialize)]
struct RawGitRefObject {
    sha: String,
}

/// Commit metadata returned by GitHub's Git Data API (`/git/commits`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommitInfo {
    pub sha: String,
    pub message: String,
    pub committer_date: DateTime<Utc>,
    pub server_date: Option<DateTime<Utc>>,
}

/// Result of `GET /repos/{owner}/{repo}/git/ref/{ref_path}` exposing server `Date`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRefLookup {
    pub sha: Option<String>,
    pub server_date: Option<DateTime<Utc>>,
}

/// Result of atomic `POST /repos/{owner}/{repo}/git/refs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateGitRefResult {
    Created {
        server_date: Option<DateTime<Utc>>,
    },
    AlreadyExists {
        server_date: Option<DateTime<Utc>>,
        message: String,
    },
}

enum GhAuth {
    StaticToken(Option<SecretString>),
    AgentApp(Arc<AgentAppTokenProvider>),
}

type StatusDenials = Mutex<HashMap<String, Arc<AsyncMutex<Option<u64>>>>>;

enum RequestPolicy<'a> {
    Standard { allowed_statuses: &'a [u16] },
    AppendOnly,
    CheckRunWrite,
    SingleAttempt,
    Deferral,
    Observation,
}

fn api_error_message(body: &str) -> Option<String> {
    let error = serde_json::from_str::<serde_json::Value>(body).ok()?;
    Some(error.get("message")?.as_str()?.trim().to_ascii_lowercase())
}

fn is_github_plan_upgrade_message(lowercase: &str) -> bool {
    lowercase.contains("upgrade to github pro")
        || lowercase.contains("upgrade to github team")
        || (lowercase.contains("upgrade") && lowercase.contains("make this repository public"))
}

pub(crate) fn is_rate_limit_message(body: &str) -> bool {
    api_error_message(body).is_some_and(|message| {
        message.contains("api rate limit exceeded")
            || message.contains("secondary rate limit")
            || message.contains("abuse detection")
    })
}

fn is_missing_statuses_access(body: &str) -> bool {
    matches!(
        api_error_message(body).as_deref(),
        Some(
            "resource not accessible by integration"
                | "resource not accessible by personal access token"
        )
    )
}

fn transient_backoff(attempt: u32) -> Duration {
    let cap_ms = 500u64.saturating_mul(1u64 << attempt.min(6)).min(8_000);
    Duration::from_millis(rand::random_range(cap_ms / 2..cap_ms))
}

/// Deterministic `gh` CLI client enforcing per-agent `GH_TOKEN` or auto-refreshing GitHub App
/// identity, conditional `ETag`/`If-None-Match` requests, adaptive jittered rate-limit backoff,
/// and exposure of HTTP `Date` headers for ADR 0004 server-clock lock expiry.
pub struct GhClient<E: GhExecutor = SystemGhExecutor> {
    executor: E,
    lease_lost: Option<Arc<AtomicBool>>,
    auth: GhAuth,
    redactor: SecretRedactor,
    etag_cache: Arc<Mutex<HashMap<String, CachedEntry>>>,
    observation_quota: Mutex<observation::Quota>,
    status_denials: StatusDenials,
    statuses_warning: Once,
    sub_issues_warning: OnceCell<()>,
    api_base_url: String,
    max_pagination_pages: usize,
    sleep_enabled: bool,
    telemetry: Option<(Arc<dyn TelemetrySink>, CorrelationContext)>,
}

impl GhClient<SystemGhExecutor> {
    pub fn new(gh_token: Option<SecretString>, redactor: SecretRedactor) -> Self {
        Self::with_executor(SystemGhExecutor, gh_token, redactor)
    }

    pub fn with_agent_app(provider: Arc<AgentAppTokenProvider>, redactor: SecretRedactor) -> Self {
        Self::with_executor_and_agent_app(SystemGhExecutor, provider, redactor)
    }
}

impl<E: GhExecutor> GhClient<E> {
    pub fn with_executor(
        executor: E,
        gh_token: Option<SecretString>,
        mut redactor: SecretRedactor,
    ) -> Self {
        if let Some(tok) = &gh_token {
            redactor.register(tok);
        }
        Self {
            executor,
            auth: GhAuth::StaticToken(gh_token),
            lease_lost: None,
            redactor,
            etag_cache: Arc::new(Mutex::new(HashMap::new())),
            observation_quota: Mutex::default(),
            status_denials: Mutex::default(),
            statuses_warning: Once::new(),
            sub_issues_warning: OnceCell::new(),
            api_base_url: DEFAULT_GITHUB_API_BASE_URL.to_string(),
            max_pagination_pages: DEFAULT_MAX_PAGINATION_PAGES,
            sleep_enabled: true,
            telemetry: None,
        }
    }

    pub fn with_executor_and_agent_app(
        executor: E,
        provider: Arc<AgentAppTokenProvider>,
        redactor: SecretRedactor,
    ) -> Self {
        Self {
            executor,
            auth: GhAuth::AgentApp(provider),
            lease_lost: None,
            redactor,
            etag_cache: Arc::new(Mutex::new(HashMap::new())),
            observation_quota: Mutex::default(),
            status_denials: Mutex::default(),
            statuses_warning: Once::new(),
            sub_issues_warning: OnceCell::new(),
            api_base_url: DEFAULT_GITHUB_API_BASE_URL.to_string(),
            max_pagination_pages: DEFAULT_MAX_PAGINATION_PAGES,
            sleep_enabled: true,
            telemetry: None,
        }
    }

    #[must_use]
    pub fn with_lease_fence(mut self, lost: Arc<AtomicBool>) -> Self {
        self.lease_lost = Some(lost);
        self
    }

    pub(crate) fn report_stale_runner_lease(&self, path: &str, reason: &str) {
        if let Some((sink, corr)) = &self.telemetry {
            sink.emit(LogRecord::new(
                LogLevel::Info,
                events::LOCK_STALE_DELETED,
                corr,
                Utc::now(),
                serde_json::Map::from_iter([
                    ("scope".into(), serde_json::json!("runner")),
                    ("lock_ref".into(), serde_json::json!(format!("refs/{path}"))),
                    ("reason".into(), serde_json::json!(reason)),
                ]),
            ));
        }
    }

    #[must_use]
    pub fn with_telemetry(
        mut self,
        sink: Arc<dyn TelemetrySink>,
        corr: CorrelationContext,
    ) -> Self {
        self.telemetry = Some((sink, corr));
        self
    }

    /// Overrides the expected GitHub REST API base URL used to validate same-host `Link`
    /// pagination headers (defaults to `https://api.github.com`).
    #[must_use]
    pub fn with_api_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.api_base_url = base_url.into();
        self
    }

    /// Overrides the deterministic safety cap on pages followed per paginated read (minimum `1`).
    #[must_use]
    pub fn with_max_pagination_pages(mut self, max_pages: usize) -> Self {
        self.max_pagination_pages = max_pages.max(1);
        self
    }

    pub(crate) async fn workflow_push_capability(&self, repo: &str) -> WorkflowPushCapability {
        match &self.auth {
            GhAuth::AgentApp(provider) => provider.workflow_push_capability(repo).await,
            GhAuth::StaticToken(_) => WorkflowPushCapability::Unknown,
        }
    }

    /// Resolves the active `GH_TOKEN` (minting/refreshing when backed by an Agent GitHub App).
    pub async fn current_token(&self) -> Result<Option<SecretString>, GhError> {
        let token = match &self.auth {
            GhAuth::StaticToken(tok) => Ok(tok.clone()),
            GhAuth::AgentApp(provider) => provider
                .current_token()
                .await
                .map(Some)
                .map_err(|e| GhError::SpawnFailed(self.redact(&e.to_string()))),
        }?;
        // Fence every request (including retries) and Git push credentials after token refresh.
        self.ensure_lease_owned()?;
        Ok(token)
    }

    fn ensure_lease_owned(&self) -> Result<(), GhError> {
        if self
            .lease_lost
            .as_ref()
            .is_some_and(|lost| lost.load(Ordering::Acquire))
        {
            return Err(GhError::CommandFailed {
                exit_code: 1,
                message: "runner lease ownership lost".into(),
            });
        }
        Ok(())
    }

    /// Disables backoff sleeps for deterministic testing.
    #[must_use]
    pub fn without_sleep(mut self) -> Self {
        self.sleep_enabled = false;
        self
    }

    #[cfg(test)]
    pub(crate) const fn executor_for_test(&self) -> &E {
        &self.executor
    }

    fn redact(&self, text: &str) -> String {
        self.redactor.redact(text)
    }

    async fn run_raw(
        &self,
        args: &[String],
        cwd: Option<&Path>,
    ) -> Result<GhCommandOutput, GhError> {
        let token = self.current_token().await?;
        self.run_with_token(args, cwd, token.as_ref()).await
    }

    async fn run_with_token(
        &self,
        args: &[String],
        cwd: Option<&Path>,
        token: Option<&SecretString>,
    ) -> Result<GhCommandOutput, GhError> {
        let env_keys: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
        let (overrides, removals) = build_gh_subprocess_env(token, &env_keys);
        self.executor
            .exec(args, cwd, &overrides, &removals)
            .await
            .map_err(|e| GhError::SpawnFailed(self.redact(&e.to_string())))
    }

    /// Executes a `gh api --include` request with optional `ETag` conditional caching (for GETs),
    /// exposing HTTP `Date` headers and applying adaptive jittered backoff on rate limits and 5xx errors.
    pub async fn api_request(
        &self,
        method: &str,
        endpoint: &str,
        body_json: Option<&serde_json::Value>,
        use_etag_cache: bool,
    ) -> Result<GhApiResponse, GhError> {
        self.api_request_allowing_statuses(method, endpoint, body_json, use_etag_cache, &[])
            .await
    }

    fn etag_cache_key(method: &str, endpoint: &str) -> String {
        format!("{}:{endpoint}", method.to_ascii_uppercase())
    }

    fn evict_etag_cache(&self, method: &str, endpoint: &str) {
        let key = Self::etag_cache_key(method, endpoint);
        self.etag_cache
            .lock()
            .expect("etag cache mutex poisoned")
            .remove(&key);
    }

    /// Executes a `gh api --include` request, returning non-2xx responses whose status code is
    /// listed in `allowed_statuses` instead of converting them into `GhError::ApiStatus`.
    pub async fn api_request_allowing_statuses(
        &self,
        method: &str,
        endpoint: &str,
        body_json: Option<&serde_json::Value>,
        use_etag_cache: bool,
        allowed_statuses: &[u16],
    ) -> Result<GhApiResponse, GhError> {
        self.request(
            method,
            endpoint,
            body_json,
            use_etag_cache,
            RequestPolicy::Standard { allowed_statuses },
        )
        .await
    }

    async fn request(
        &self,
        method: &str,
        endpoint: &str,
        body_json: Option<&serde_json::Value>,
        use_etag_cache: bool,
        policy: RequestPolicy<'_>,
    ) -> Result<GhApiResponse, GhError> {
        let allowed_statuses = match policy {
            RequestPolicy::Standard { allowed_statuses } => allowed_statuses,
            RequestPolicy::CheckRunWrite
            | RequestPolicy::AppendOnly
            | RequestPolicy::Deferral
            | RequestPolicy::Observation
            | RequestPolicy::SingleAttempt => &[],
        };
        let is_get = method.eq_ignore_ascii_case("GET");
        let cache_key = Self::etag_cache_key(method, endpoint);

        for attempt in 0..=MAX_RATE_LIMIT_RETRIES {
            let mut args = vec![
                "api".to_string(),
                "--include".to_string(),
                "--method".to_string(),
                method.to_ascii_uppercase(),
                endpoint.to_string(),
                "-H".to_string(),
                "Accept: application/vnd.github+json".to_string(),
            ];

            let cached = if is_get && use_etag_cache {
                self.etag_cache
                    .lock()
                    .expect("etag cache mutex poisoned")
                    .get(&cache_key)
                    .cloned()
            } else {
                None
            };

            if let Some(entry) = &cached {
                args.push("-H".to_string());
                args.push(format!("If-None-Match: {}", entry.etag));
            }

            let mut _temp_body_file: Option<tempfile::NamedTempFile> = None;
            if let Some(payload) = body_json {
                let mut tmp = tempfile::NamedTempFile::new()
                    .map_err(|e| GhError::SpawnFailed(e.to_string()))?;
                let serialized = serde_json::to_string(payload)
                    .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
                // Check Runs redact fields before budgeting and deduplication. Rewriting
                // serialized JSON could alter the tuple persisted by GitHub or break escaping.
                let redacted_payload = match policy {
                    RequestPolicy::Standard { .. }
                    | RequestPolicy::AppendOnly
                    | RequestPolicy::Deferral
                    | RequestPolicy::Observation
                    | RequestPolicy::SingleAttempt => self.redact(&serialized),
                    RequestPolicy::CheckRunWrite => serialized,
                };
                std::io::Write::write_all(&mut tmp, redacted_payload.as_bytes())
                    .map_err(|e| GhError::SpawnFailed(e.to_string()))?;
                args.push("--input".to_string());
                args.push(tmp.path().display().to_string());
                _temp_body_file = Some(tmp);
            }

            let output = if matches!(policy, RequestPolicy::Observation) {
                // Observation uses cached credentials instead of calling current_token.
                self.ensure_lease_owned()?;
                self.run_observation(&args).await?
            } else {
                self.run_raw(&args, None).await?
            };
            let fallback_now = Utc::now();
            let parsed = match parse_gh_api_include_output(&output.stdout, Some(fallback_now)) {
                Ok(p) => p,
                Err(_) if !output.success() => {
                    return Err(GhError::CommandFailed {
                        exit_code: output.status_code,
                        message: self.redact(output.stderr.trim()),
                    });
                }
                Err(e) => return Err(GhError::HttpParse(e)),
            };

            let now = parsed.server_date.unwrap_or(fallback_now);
            let is_rate_limited = parsed.status_code == 429
                || (parsed.status_code == 403
                    && (parsed.rate_limit.remaining == Some(0)
                        || parsed.rate_limit.retry_after_seconds.is_some()
                        || is_rate_limit_message(&parsed.body)));
            self.observation_quota.lock().expect("quota lock").record(
                &parsed.rate_limit,
                now,
                is_rate_limited,
                endpoint == "graphql" || endpoint == "/graphql",
            );
            // Append-only writes must reconcile even when a 5xx looks transient.
            let is_transient_5xx = (500..600).contains(&parsed.status_code)
                && !(parsed.status_code == 501 && allowed_statuses.contains(&501))
                && matches!(policy, RequestPolicy::Standard { .. });

            if (is_rate_limited || is_transient_5xx)
                && !matches!(
                    policy,
                    RequestPolicy::SingleAttempt | RequestPolicy::Observation
                )
                && attempt < MAX_RATE_LIMIT_RETRIES
            {
                let delay = if is_rate_limited {
                    // Message-only 403s need the same backoff as a headerless 429.
                    compute_rate_limit_backoff(
                        429,
                        &parsed.rate_limit,
                        now,
                        attempt,
                        rand::random(),
                    )
                } else {
                    Some(transient_backoff(attempt))
                };
                if let Some(d) = delay {
                    if matches!(policy, RequestPolicy::Deferral) {
                        return Err(GhError::DeferralBackoff(d));
                    }
                    self.sleep(d).await;
                }
                continue;
            }

            if parsed.status_code == 304
                && let Some(entry) = cached
            {
                let link = parsed.headers.get("link").cloned();
                let has_next_link = link.as_deref().is_some_and(link_header_has_next_rel);
                if has_next_link {
                    self.etag_cache
                        .lock()
                        .expect("etag cache mutex poisoned")
                        .remove(&cache_key);
                }
                return Ok(GhApiResponse {
                    status_code: 304,
                    body: entry.body,
                    etag: parsed.etag.or(Some(entry.etag)),
                    link,
                    server_date: parsed.server_date,
                    rate_limit: parsed.rate_limit,
                    from_cache: true,
                });
            }

            // An exhausted rate-limit 403 is not a permission denial.
            if parsed.status_code == 403 && is_rate_limited {
                break;
            }

            if parsed.status_code >= 400 && !allowed_statuses.contains(&parsed.status_code) {
                return Err(GhError::ApiStatus {
                    status_code: parsed.status_code,
                    message: self.redact(parsed.body.trim()),
                });
            }

            let link = parsed.headers.get("link").cloned();
            let has_next_link = link.as_deref().is_some_and(link_header_has_next_rel);

            if is_get && use_etag_cache && parsed.status_code < 400 {
                let mut cache = self.etag_cache.lock().expect("etag cache mutex poisoned");
                if has_next_link {
                    // Never cache page 1 of a multi-page collection: a subsequent 304 on page 1
                    // would hide items appended to later pages and drop the `Link` header.
                    cache.remove(&cache_key);
                } else if let Some(etag) = &parsed.etag {
                    cache.insert(
                        cache_key.clone(),
                        CachedEntry {
                            etag: etag.clone(),
                            body: parsed.body.clone(),
                        },
                    );
                }
            }

            // Proactive adaptive pacing when remaining quota drops low.
            let jitter = rand::random::<f64>();
            if let Some(delay) = compute_rate_limit_backoff(
                parsed.status_code,
                &parsed.rate_limit,
                now,
                attempt,
                jitter,
            ) {
                if matches!(policy, RequestPolicy::Deferral) {
                    return Err(GhError::DeferralBackoff(delay));
                }
                self.sleep(delay).await;
            }

            return Ok(GhApiResponse {
                status_code: parsed.status_code,
                body: parsed.body,
                etag: parsed.etag,
                link,
                server_date: parsed.server_date,
                rate_limit: parsed.rate_limit,
                from_cache: false,
            });
        }

        Err(GhError::ApiStatus {
            status_code: 429,
            message: "GitHub API rate-limit retry budget exhausted".to_string(),
        })
    }

    /// Executes a paginated REST `GET` request following validated same-host `Link` `rel="next"`
    /// headers up to `self.max_pagination_pages`, extracting items from each page via
    /// `extract_page`.
    ///
    /// Conditional `ETag` caching (`use_etag_cache`) applies only to strictly partial single-page
    /// responses (`page_items.len() < per_page`); full-page (`>= per_page`) and multi-page reads
    /// evict page 1's cache entry and fetch subsequent pages uncached so newly appended items on
    /// later pages are never masked by a page-1 `304 Not Modified`.
    async fn get_paginated<P, T>(
        &self,
        initial_endpoint: &str,
        use_etag_cache: bool,
        mut extract_page: impl FnMut(P) -> Vec<T>,
    ) -> Result<(Vec<T>, GhApiResponse), GhError>
    where
        P: serde::de::DeserializeOwned,
    {
        let mut items = Vec::new();
        let mut current_endpoint = initial_endpoint.to_string();
        let mut visited_endpoints = HashSet::new();
        visited_endpoints.insert(current_endpoint.clone());
        let per_page = requested_per_page(initial_endpoint);

        for page_index in 0..self.max_pagination_pages {
            let page_use_etag = use_etag_cache && page_index == 0;
            let mut resp = self
                .api_request("GET", &current_endpoint, None, page_use_etag)
                .await?;
            let parsed_page: P = serde_json::from_str(&resp.body)
                .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
            let mut page_items = extract_page(parsed_page);

            let mut next_endpoint = match resp.link.as_deref() {
                Some(link) => parse_next_link_endpoint(link, &self.api_base_url)
                    .map_err(|e| GhError::Pagination(self.redact(&e.to_string())))?,
                None => None,
            };

            if page_index == 0 && use_etag_cache && page_items.len() >= per_page {
                // A full first page (>= per_page items) can spill newly appended items onto
                // page 2 without changing page 1's body/ETag. Evict its cache entry, and if
                // this response came from a 304 without a `rel="next"` Link header, re-fetch
                // page 1 uncached so any newly created page 2 is discovered immediately.
                self.evict_etag_cache("GET", &current_endpoint);
                if resp.from_cache && next_endpoint.is_none() {
                    resp = self
                        .api_request("GET", &current_endpoint, None, false)
                        .await?;
                    let fresh_page: P = serde_json::from_str(&resp.body)
                        .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
                    page_items = extract_page(fresh_page);
                    next_endpoint = match resp.link.as_deref() {
                        Some(link) => parse_next_link_endpoint(link, &self.api_base_url)
                            .map_err(|e| GhError::Pagination(self.redact(&e.to_string())))?,
                        None => None,
                    };
                }
            }

            items.extend(page_items);

            let Some(next) = next_endpoint else {
                return Ok((items, resp));
            };

            if !visited_endpoints.insert(next.clone()) {
                return Err(GhError::Pagination(self.redact(&format!(
                    "pagination loop detected: repeated next endpoint '{next}'"
                ))));
            }

            if page_index + 1 >= self.max_pagination_pages {
                return Err(GhError::Pagination(self.redact(&format!(
                    "pagination safety limit of {} pages exceeded for '{initial_endpoint}'",
                    self.max_pagination_pages
                ))));
            }

            current_endpoint = next;
        }

        Err(GhError::Pagination(self.redact(&format!(
            "pagination safety limit of {} pages exceeded for '{initial_endpoint}'",
            self.max_pagination_pages
        ))))
    }

    async fn get_paginated_list<T>(
        &self,
        initial_endpoint: &str,
        use_etag_cache: bool,
    ) -> Result<(Vec<T>, GhApiResponse), GhError>
    where
        T: serde::de::DeserializeOwned,
    {
        self.get_paginated::<Vec<T>, T>(initial_endpoint, use_etag_cache, |page| page)
            .await
    }

    async fn sleep(&self, delay: Duration) {
        if self.sleep_enabled {
            tokio::time::sleep(delay).await;
        }
    }

    /// Resolves `@me` via `GET /user`.
    pub async fn whoami(&self) -> Result<(Actor, Option<DateTime<Utc>>), GhError> {
        if let GhAuth::AgentApp(provider) = &self.auth {
            let actor = provider
                .resolve_actor()
                .await
                .map_err(|e| GhError::SpawnFailed(self.redact(&e.to_string())))?;
            return Ok((actor, None));
        }
        let resp = self.api_request("GET", "/user", None, false).await?;
        let user: GhUser = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok((user.to_actor(), resp.server_date))
    }

    /// Resolves the target repository `owner/name` from the local clone via `gh repo view`.
    pub async fn resolve_repo_from_cwd(&self, repo_dir: &Path) -> Result<String, GhError> {
        let args = vec![
            "repo".to_string(),
            "view".to_string(),
            "--json".to_string(),
            "nameWithOwner".to_string(),
            "--jq".to_string(),
            ".nameWithOwner".to_string(),
        ];
        let output = self.run_raw(&args, Some(repo_dir)).await?;
        if !output.success() {
            return Err(GhError::CommandFailed {
                exit_code: output.status_code,
                message: self.redact(output.stderr.trim()),
            });
        }
        let repo = output.stdout.trim().to_string();
        if repo.is_empty() {
            return Err(GhError::Json(
                "gh repo view returned empty nameWithOwner".to_string(),
            ));
        }
        Ok(repo)
    }

    /// Lists open issues (excluding pull requests) matching `label` using conditional `ETag`
    /// polling on single-page responses and following all `Link` `rel="next"` pages.
    pub async fn list_open_issues_by_label(
        &self,
        repo: &str,
        label: &str,
    ) -> Result<(Vec<GhIssue>, GhApiResponse), GhError> {
        let encoded_label: String = url_encode_query_component(label);
        let endpoint =
            format!("/repos/{repo}/issues?state=open&labels={encoded_label}&per_page=100");
        let (items, resp) = self.get_paginated_list::<GhIssue>(&endpoint, true).await?;
        let issues_only = items
            .into_iter()
            .filter(|item| item.pull_request.is_none())
            .collect();
        Ok((issues_only, resp))
    }

    /// The repository issues collection also includes open PRs, including drafts.
    pub(crate) async fn followup_open_work(&self, repo: &str) -> Result<Vec<GhIssue>, GhError> {
        let limit = self.max_pagination_pages.min(3);
        let mut endpoint = format!("/repos/{repo}/issues?state=open&per_page=100");
        let mut work = Vec::new();
        let mut seen = HashSet::new();
        for _ in 0..limit {
            let response = self
                .request("GET", &endpoint, None, false, RequestPolicy::SingleAttempt)
                .await?;
            let page: Vec<GhIssue> = serde_json::from_str(&response.body)
                .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
            if response.status_code != 200
                || page.len() > 100
                || page.iter().any(|item| {
                    !item.state.eq_ignore_ascii_case("open") || !seen.insert(item.number)
                })
            {
                return Err(GhError::Pagination("inconsistent open work page".into()));
            }
            work.extend(page);
            let Some(link) = response.link else {
                return Ok(work);
            };
            let Some(next) = parse_next_link_endpoint(&link, &self.api_base_url)
                .map_err(|e| GhError::Pagination(self.redact(&e.to_string())))?
            else {
                return Ok(work);
            };
            endpoint = next;
        }
        Err(GhError::Pagination(format!(
            "open work exceeds the {limit}-page limit"
        )))
    }

    pub(crate) async fn list_issues_updated_since(
        &self,
        repo: &str,
        posted: DateTime<Utc>,
    ) -> Result<Vec<GhIssue>, GhError> {
        // REST `since` is exclusive. Include the posting second and avoid search index lag.
        let since = url_encode_query_component(
            &(posted - chrono::Duration::seconds(1))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        );
        let endpoint = format!("/repos/{repo}/issues?state=all&since={since}&per_page=100");
        let (mut issues, _) = self.get_paginated_list::<GhIssue>(&endpoint, false).await?;
        issues.retain(|issue| issue.pull_request.is_none());
        Ok(issues)
    }

    /// Discovers the central Backlog Issue per ADR 0002 & ADR 0005.
    pub async fn discover_backlog_issue(
        &self,
        repo: &str,
        configured_issue: Option<u64>,
        label: &str,
    ) -> Result<u64, GhError> {
        if let Some(num) = configured_issue {
            return Ok(resolve_backlog_issue_number(Some(num), &[], label)?);
        }
        let (issues, _) = self.list_open_issues_by_label(repo, label).await?;
        let numbers: Vec<u64> = issues.iter().map(|i| i.number).collect();
        Ok(resolve_backlog_issue_number(None, &numbers, label)?)
    }

    pub async fn get_issue(&self, repo: &str, issue_number: u64) -> Result<GhIssue, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}");
        let resp = self.api_request("GET", &endpoint, None, true).await?;
        serde_json::from_str(&resp.body).map_err(|e| GhError::Json(self.redact(&e.to_string())))
    }

    /// Fetches an issue bypassing conditional `ETag`/`If-None-Match` caching (required for
    /// lock-held Backlog Issue reads and ADR 0004 post-write verification).
    pub async fn get_issue_uncached(
        &self,
        repo: &str,
        issue_number: u64,
    ) -> Result<(GhIssue, GhApiResponse), GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}");
        let resp = self.api_request("GET", &endpoint, None, false).await?;
        let issue: GhIssue = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok((issue, resp))
    }

    /// Fetches an issue, returning `Ok(None)` when GitHub responds with `404` or `410`.
    pub async fn get_issue_optional(
        &self,
        repo: &str,
        issue_number: u64,
    ) -> Result<Option<GhIssue>, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}");
        let resp = self
            .api_request_allowing_statuses("GET", &endpoint, None, true, &[404, 410])
            .await?;
        if resp.status_code == 404 || resp.status_code == 410 {
            return Ok(None);
        }
        let issue: GhIssue = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(Some(issue))
    }

    /// Resolves live GitHub state for many issue/PR numbers in chunked GraphQL alias queries
    /// (`ISSUE_STATE_BATCH_CHUNK_SIZE` aliases per request), preserving ADR 0004 classification
    /// semantics for `OPEN`, `CLOSED` (`COMPLETED`, `NOT_PLANNED`, `DUPLICATE`, `null`), missing
    /// or deleted items, and pull requests.
    ///
    /// When `include_blocked_by` is `true` (ADR 0019 Section 3), each issue alias also hydrates
    /// `blockedBy(first: 25)` inside the same batch request and follows bounded cursor pagination
    /// (`self.max_pagination_pages`, defaulting to `DEFAULT_MAX_PAGINATION_PAGES`) for any issue
    /// with `pageInfo.hasNextPage == true` so >25 blockers are never silently dropped.
    pub async fn get_issue_states_batch(
        &self,
        repo: &str,
        issue_numbers: &[u64],
        include_blocked_by: bool,
    ) -> Result<HashMap<u64, HydratedIssueState>, GhError> {
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| GhError::Json(format!("invalid repo '{repo}', expected owner/name")))?;

        let unique: BTreeSet<u64> = issue_numbers.iter().copied().collect();
        if unique.is_empty() {
            return Ok(HashMap::new());
        }

        let mut results = HashMap::with_capacity(unique.len());
        let mut queryable = Vec::with_capacity(unique.len());
        for num in unique {
            if queryable_issue_number(num) {
                queryable.push(num);
            } else {
                results.insert(
                    num,
                    HydratedIssueState {
                        state: LiveIssueState::Missing,
                        blocked_by: None,
                    },
                );
            }
        }

        for chunk in queryable.chunks(ISSUE_STATE_BATCH_CHUNK_SIZE) {
            let mut aliases = Vec::with_capacity(chunk.len());
            let mut alias_set = HashSet::with_capacity(chunk.len());
            let mut fields = String::new();
            for &num in chunk {
                let alias = format!("i{num}");
                if include_blocked_by {
                    let _ = writeln!(
                        fields,
                        "    {alias}: issueOrPullRequest(number: {num}) {{ __typename ... on Issue {{ state stateReason blockedBy(first: {BLOCKED_BY_PAGE_SIZE}) {{ totalCount pageInfo {{ hasNextPage endCursor }} nodes {{ number state stateReason repository {{ nameWithOwner }} }} }} }} }}"
                    );
                } else {
                    let _ = writeln!(
                        fields,
                        "    {alias}: issueOrPullRequest(number: {num}) {{ __typename ... on Issue {{ state stateReason }} }}"
                    );
                }
                alias_set.insert(alias.clone());
                aliases.push((num, alias));
            }

            let query = format!(
                "query($owner: String!, $name: String!) {{\n  repository(owner: $owner, name: $name) {{\n{fields}  }}\n}}"
            );
            let payload = serde_json::json!({
                "query": query,
                "variables": {
                    "owner": owner,
                    "name": name,
                }
            });

            let resp = self
                .api_request("POST", "/graphql", Some(&payload), false)
                .await?;
            let parsed: GraphqlBatchIssueStatesResponse = serde_json::from_str(&resp.body)
                .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;

            let fatal_errors: Vec<&GraphqlErrorItem> = parsed
                .errors
                .iter()
                .filter(|err| {
                    !err.missing_repository_alias()
                        .is_some_and(|alias| alias_set.contains(alias))
                })
                .collect();

            if !fatal_errors.is_empty() {
                let is_forbidden = fatal_errors
                    .iter()
                    .any(|e| e.error_type.as_deref() == Some("FORBIDDEN"));
                let messages: Vec<&str> = fatal_errors
                    .iter()
                    .map(|e| e.message.as_str())
                    .filter(|m| !m.is_empty())
                    .collect();
                let combined = if messages.is_empty() {
                    "GraphQL issue state batch query returned errors".to_string()
                } else {
                    messages.join("; ")
                };
                return Err(GhError::ApiStatus {
                    status_code: if is_forbidden { 403 } else { 422 },
                    message: self.redact(&combined),
                });
            }

            let repo_map =
                parsed
                    .data
                    .and_then(|d| d.repository)
                    .ok_or_else(|| GhError::ApiStatus {
                        status_code: 404,
                        message: self.redact(&format!(
                            "repository '{repo}' not found in GraphQL batch response"
                        )),
                    })?;

            for (num, alias) in aliases {
                let entry = match repo_map.get(&alias).and_then(Option::as_ref) {
                    None => HydratedIssueState {
                        state: LiveIssueState::Missing,
                        blocked_by: None,
                    },
                    Some(node) => match node.typename.as_deref() {
                        Some("PullRequest") => HydratedIssueState {
                            state: LiveIssueState::PullRequest,
                            blocked_by: None,
                        },
                        Some("Issue") => {
                            let state = self.parse_graphql_issue_state(
                                node.state.as_deref(),
                                node.state_reason.as_deref(),
                                num,
                            )?;
                            let blocked_by = if include_blocked_by {
                                match &node.blocked_by {
                                    Some(conn) => {
                                        let mut seen_nodes = HashSet::new();
                                        let (snapshot, end_cursor) =
                                            self.parse_blocked_by_page(conn, &mut seen_nodes)?;
                                        let hydrated = if snapshot.has_next_page {
                                            self.paginate_issue_blocked_by(
                                                owner, name, repo, num, snapshot, seen_nodes,
                                                end_cursor,
                                            )
                                            .await?
                                        } else {
                                            snapshot
                                        };
                                        Some(hydrated)
                                    }
                                    None => {
                                        return Err(GhError::Json(self.redact(&format!(
                                            "missing or null GraphQL blockedBy connection for '{repo}#{num}'"
                                        ))));
                                    }
                                }
                            } else {
                                None
                            };
                            HydratedIssueState { state, blocked_by }
                        }
                        other => {
                            return Err(GhError::Json(self.redact(&format!(
                                "unexpected GraphQL __typename {other:?} for #{num}"
                            ))));
                        }
                    },
                };
                results.insert(num, entry);
            }
        }

        Ok(results)
    }

    fn parse_graphql_issue_state(
        &self,
        state: Option<&str>,
        state_reason: Option<&str>,
        issue_number: u64,
    ) -> Result<LiveIssueState, GhError> {
        match state {
            Some(s) if s.eq_ignore_ascii_case("closed") => Ok(LiveIssueState::Closed {
                state_reason: IssueStateReason::from_github_str(state_reason),
            }),
            Some(s) if s.eq_ignore_ascii_case("open") => Ok(LiveIssueState::Open),
            other => Err(GhError::Json(self.redact(&format!(
                "unexpected GraphQL Issue state {other:?} for #{issue_number}"
            )))),
        }
    }

    fn parse_blocked_by_page(
        &self,
        conn: &GraphqlBlockedByConnection,
        seen_nodes: &mut HashSet<(String, u64)>,
    ) -> Result<(NativeBlockedBySnapshot, Option<String>), GhError> {
        let mut nodes = Vec::with_capacity(conn.nodes.len());
        for raw_node in conn.nodes.iter().flatten() {
            let repo_name_with_owner = raw_node
                .repository
                .as_ref()
                .and_then(|r| r.name_with_owner.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let dedup_key = (
                repo_name_with_owner
                    .as_deref()
                    .unwrap_or("")
                    .to_ascii_lowercase(),
                raw_node.number,
            );
            if !seen_nodes.insert(dedup_key) {
                continue;
            }
            let state = self.parse_graphql_issue_state(
                raw_node.state.as_deref(),
                raw_node.state_reason.as_deref(),
                raw_node.number,
            )?;
            nodes.push(NativeBlockedByNode {
                number: raw_node.number,
                state,
                repo_name_with_owner,
            });
        }
        let has_next_page = conn.page_info.has_next_page;
        let end_cursor = conn
            .page_info
            .end_cursor
            .clone()
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty());
        Ok((
            NativeBlockedBySnapshot {
                total_count: conn.total_count,
                nodes,
                has_next_page,
            },
            end_cursor,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn paginate_issue_blocked_by(
        &self,
        owner: &str,
        name: &str,
        repo: &str,
        issue_number: u64,
        mut snapshot: NativeBlockedBySnapshot,
        mut seen_nodes: HashSet<(String, u64)>,
        initial_cursor: Option<String>,
    ) -> Result<NativeBlockedBySnapshot, GhError> {
        let query = format!(
            "query($owner: String!, $name: String!, $number: Int!, $after: String) {{
  repository(owner: $owner, name: $name) {{
    issue(number: $number) {{
      blockedBy(first: {BLOCKED_BY_PAGE_SIZE}, after: $after) {{
        totalCount
        pageInfo {{
          hasNextPage
          endCursor
        }}
        nodes {{
          number
          state
          stateReason
          repository {{
            nameWithOwner
          }}
        }}
      }}
    }}
  }}
}}"
        );

        let mut cursor = initial_cursor.ok_or_else(|| {
            GhError::Pagination(format!(
                "GraphQL blockedBy returned hasNextPage=true without an endCursor for '{repo}#{issue_number}'"
            ))
        })?;
        let mut seen_cursors = HashSet::new();
        seen_cursors.insert(cursor.clone());
        // The initial batch query already fetched page 1.
        let mut pages_fetched: usize = 1;

        while snapshot.has_next_page {
            if pages_fetched >= self.max_pagination_pages {
                return Err(GhError::Pagination(format!(
                    "pagination safety limit of {} pages exceeded for GraphQL blockedBy on '{repo}#{issue_number}'",
                    self.max_pagination_pages
                )));
            }

            let payload = serde_json::json!({
                "query": query,
                "variables": {
                    "owner": owner,
                    "name": name,
                    "number": issue_number,
                    "after": cursor,
                }
            });

            let resp = self
                .api_request("POST", "/graphql", Some(&payload), false)
                .await?;
            let parsed: GraphqlSingleIssueBlockedByResponse = serde_json::from_str(&resp.body)
                .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;

            if !parsed.errors.is_empty() {
                let is_forbidden = parsed
                    .errors
                    .iter()
                    .any(|e| e.error_type.as_deref() == Some("FORBIDDEN"));
                let messages: Vec<&str> = parsed
                    .errors
                    .iter()
                    .map(|e| e.message.as_str())
                    .filter(|m| !m.is_empty())
                    .collect();
                let combined = if messages.is_empty() {
                    format!(
                        "GraphQL blockedBy pagination query returned errors for '{repo}#{issue_number}'"
                    )
                } else {
                    messages.join("; ")
                };
                return Err(GhError::ApiStatus {
                    status_code: if is_forbidden { 403 } else { 422 },
                    message: self.redact(&combined),
                });
            }

            let conn = parsed
                .data
                .and_then(|d| d.repository)
                .and_then(|r| r.issue)
                .and_then(|i| i.blocked_by)
                .ok_or_else(|| GhError::ApiStatus {
                    status_code: 404,
                    message: self.redact(&format!(
                        "issue '{repo}#{issue_number}' not found while paginating GraphQL blockedBy"
                    )),
                })?;

            let (page_snapshot, next_cursor) =
                self.parse_blocked_by_page(&conn, &mut seen_nodes)?;
            snapshot.total_count = page_snapshot.total_count;
            snapshot.nodes.extend(page_snapshot.nodes);
            snapshot.has_next_page = page_snapshot.has_next_page;
            pages_fetched += 1;

            if !snapshot.has_next_page {
                break;
            }

            let next = next_cursor.ok_or_else(|| {
                GhError::Pagination(format!(
                    "GraphQL blockedBy returned hasNextPage=true without an endCursor for '{repo}#{issue_number}'"
                ))
            })?;
            if !seen_cursors.insert(next.clone()) {
                return Err(GhError::Pagination(self.redact(&format!(
                    "GraphQL blockedBy pagination loop detected for '{repo}#{issue_number}': repeated cursor '{next}'"
                ))));
            }
            cursor = next;
        }

        Ok(snapshot)
    }

    /// Attaches a child by database ID, returning `true` only for a new attachment.
    /// A duplicate on this parent or an unsupported host leaves lineage markers intact.
    pub async fn add_sub_issue(
        &self,
        repo: &str,
        parent_number: u64,
        child_database_id: u64,
    ) -> Result<bool, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{parent_number}/sub_issues");
        let body = serde_json::json!({ "sub_issue_id": child_database_id });
        let resp = self
            .api_request_allowing_statuses(
                "POST",
                &endpoint,
                Some(&body),
                false,
                &[404, 410, 422, 501],
            )
            .await?;
        match resp.status_code {
            404 | 410 | 501 => {
                self.warn_sub_issues_unavailable(
                    repo,
                    format!("Sub-issues API returned HTTP {}", resp.status_code),
                )
                .await;
                Ok(false)
            }
            422 if api_error_matches(&resp.body, is_existing_sub_issue) => Ok(false),
            422 => Err(GhError::ApiStatus {
                status_code: 422,
                message: self.redact(resp.body.trim()),
            }),
            _ => Ok(true),
        }
    }

    /// Returns up to three native ancestor numbers, nearest first (ADR 0019 Section 2).
    /// Only an explicit null parent ends the chain early. Hosts without `Issue.parent`
    /// fall back to marker-only depth; other GraphQL failures propagate.
    pub async fn get_parent_chain(
        &self,
        repo: &str,
        issue_number: u64,
    ) -> Result<Vec<u64>, GhError> {
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| GhError::Json(format!("invalid repo '{repo}', expected owner/name")))?;
        let payload = serde_json::json!({
            "query": "query($owner: String!, $name: String!, $number: Int!) {
                repository(owner: $owner, name: $name) {
                    issue(number: $number) {
                        parent { number parent { number parent { number } } }
                    }
                }
            }",
            "variables": { "owner": owner, "name": name, "number": issue_number }
        });
        let response: GraphqlResponse = self.query_graphql(&payload).await?;
        if !response.errors.is_empty() {
            if response
                .errors
                .iter()
                .all(GraphqlErrorItem::is_unsupported_parent_field)
            {
                self.warn_sub_issues_unavailable(
                    repo,
                    "GraphQL Issue.parent is unsupported".into(),
                )
                .await;
                return Ok(Vec::new());
            }
            return Err(self.graphql_error(&response.errors, "Issue.parent query"));
        }
        let mut issue = &response.data["repository"]["issue"];
        let mut chain = Vec::new();
        for _ in 0..3 {
            let parent = issue.get("parent").ok_or_else(|| {
                GhError::Json("GraphQL Issue.parent query omitted the issue or parent field".into())
            })?;
            if parent.is_null() {
                break;
            }
            let number = parent["number"]
                .as_u64()
                .filter(|&n| n > 0)
                .ok_or_else(|| {
                    GhError::Json("GraphQL Issue.parent returned an invalid issue number".into())
                })?;
            chain.push(number);
            issue = parent;
        }
        Ok(chain)
    }

    async fn warn_sub_issues_unavailable(&self, repo: &str, details: String) {
        if let Some((sink, corr)) = &self.telemetry {
            self.sub_issues_warning
                .get_or_init(|| async {
                    let mut corr = corr.clone();
                    corr.repo = repo.to_string();
                    let fields = BacklogCapabilityUnavailableFields {
                        capability: BacklogCapability::SubIssues,
                        repo_owner_type: self.resolve_repo_owner_type_best_effort(repo).await,
                        fallback: "fabrica:lineage".into(),
                        details,
                    };
                    sink.emit(LogRecord::new(
                        LogLevel::Warn,
                        events::BACKLOG_CAPABILITY_UNAVAILABLE,
                        &corr,
                        Utc::now(),
                        fields.into_fields_map(),
                    ));
                })
                .await;
        }
    }

    /// Adds a native GitHub `blocked_by` dependency edge via
    /// `POST /repos/{owner}/{repo}/issues/{issue_number}/dependencies/blocked_by`
    /// with payload `{"issue_id": blocker_issue_id}` (ADR 0019 Section 3).
    ///
    /// Returns `Ok(true)` when the edge was newly created, `Ok(false)` when GitHub reports
    /// an idempotent duplicate-edge HTTP `422`, and surfaces non-duplicate `422` errors
    /// (such as cycle rejection or invalid issue IDs).
    pub async fn add_blocked_by(
        &self,
        repo: &str,
        issue_number: u64,
        blocker_issue_id: u64,
    ) -> Result<bool, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/dependencies/blocked_by");
        let body = serde_json::json!({ "issue_id": blocker_issue_id });
        let resp = self
            .api_request_allowing_statuses("POST", &endpoint, Some(&body), false, &[422])
            .await?;
        if resp.status_code == 422 {
            let lower = resp.body.to_ascii_lowercase();
            if lower.contains("already exists")
                || lower.contains("already_exists")
                || lower.contains("already a dependency")
                || lower.contains("already blocked by this issue")
                || lower.contains("duplicate")
            {
                return Ok(false);
            }
            return Err(GhError::ApiStatus {
                status_code: 422,
                message: self.redact(&format!(
                    "GitHub API POST {endpoint} returned HTTP 422: {}",
                    resp.body.trim()
                )),
            });
        }
        Ok(true)
    }

    /// Removes a native GitHub `blocked_by` dependency edge via
    /// `DELETE /repos/{owner}/{repo}/issues/{issue_number}/dependencies/blocked_by/{blocker_issue_id}`
    /// (ADR 0019 Section 3), treating HTTP `404` idempotently as success (`Ok(false)`).
    pub async fn remove_blocked_by(
        &self,
        repo: &str,
        issue_number: u64,
        blocker_issue_id: u64,
    ) -> Result<bool, GhError> {
        let endpoint = format!(
            "/repos/{repo}/issues/{issue_number}/dependencies/blocked_by/{blocker_issue_id}"
        );
        let resp = self
            .api_request_allowing_statuses("DELETE", &endpoint, None, false, &[404])
            .await?;
        Ok(resp.status_code != 404)
    }

    /// Probes the target repository's GitHub host for native work-graph capabilities
    /// (currently `Issue.blockedBy` availability and repository owner type per ADR 0019 Section 6).
    ///
    /// Returns `Ok(WorkGraphCapabilities { blocked_by: false, .. })` when the host reports that
    /// GraphQL `Issue.blockedBy` is unsupported or unavailable, while propagating genuine
    /// transport, authentication, repository-missing, or server errors as `Err(GhError)`.
    pub async fn probe_work_graph_capabilities(
        &self,
        repo: &str,
    ) -> Result<WorkGraphCapabilities, GhError> {
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| GhError::Json(format!("invalid repo '{repo}', expected owner/name")))?;

        let query = "query($owner: String!, $name: String!) {\n  repository(owner: $owner, name: $name) {\n    owner { __typename }\n    issues(first: 1) {\n      nodes {\n        blockedBy(first: 1) { totalCount }\n      }\n    }\n  }\n}";
        let payload = serde_json::json!({
            "query": query,
            "variables": {
                "owner": owner,
                "name": name,
            }
        });

        let resp = self
            .api_request("POST", "/graphql", Some(&payload), false)
            .await?;
        let parsed: GraphqlWorkGraphProbeResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;

        let graphql_owner_type = parsed
            .data
            .as_ref()
            .and_then(|d| d.repository.as_ref())
            .and_then(|r| r.owner.as_ref())
            .and_then(|o| o.typename.as_deref())
            .and_then(parse_repo_owner_type);

        if !parsed.errors.is_empty() {
            if is_blocked_by_capability_error(&parsed.errors) {
                let messages: Vec<&str> = parsed
                    .errors
                    .iter()
                    .map(|e| e.message.as_str())
                    .filter(|m| !m.is_empty())
                    .collect();
                let reason = if messages.is_empty() {
                    "GraphQL Issue.blockedBy is not supported by the target GitHub host".to_string()
                } else {
                    self.redact(&messages.join("; "))
                };
                let repo_owner_type = match graphql_owner_type {
                    Some(t) => t,
                    None => self.resolve_repo_owner_type_best_effort(repo).await,
                };
                return Ok(WorkGraphCapabilities {
                    repo_owner_type,
                    blocked_by: false,
                    blocked_by_unavailable_reason: Some(reason),
                });
            }

            let is_forbidden = parsed
                .errors
                .iter()
                .any(|e| e.error_type.as_deref() == Some("FORBIDDEN"));
            let is_not_found = parsed
                .errors
                .iter()
                .any(|e| e.error_type.as_deref() == Some("NOT_FOUND"));
            let messages: Vec<&str> = parsed
                .errors
                .iter()
                .map(|e| e.message.as_str())
                .filter(|m| !m.is_empty())
                .collect();
            let combined = if messages.is_empty() {
                "GraphQL work-graph capability probe returned errors".to_string()
            } else {
                messages.join("; ")
            };
            return Err(GhError::ApiStatus {
                status_code: if is_forbidden {
                    403
                } else if is_not_found {
                    404
                } else {
                    422
                },
                message: self.redact(&combined),
            });
        }

        let repo_data =
            parsed
                .data
                .and_then(|d| d.repository)
                .ok_or_else(|| GhError::ApiStatus {
                    status_code: 404,
                    message: self.redact(&format!(
                        "repository '{repo}' not found in GraphQL capability probe response"
                    )),
                })?;

        let repo_owner_type = match graphql_owner_type {
            Some(t) => t,
            None => self.resolve_repo_owner_type_best_effort(repo).await,
        };

        let has_null_blocked_by = repo_data
            .issues
            .as_ref()
            .is_some_and(|conn| conn.nodes.iter().flatten().any(|n| n.blocked_by.is_none()));
        if has_null_blocked_by {
            return Ok(WorkGraphCapabilities {
                repo_owner_type,
                blocked_by: false,
                blocked_by_unavailable_reason: Some(
                    "GraphQL Issue.blockedBy returned null on the target repository".to_string(),
                ),
            });
        }

        Ok(WorkGraphCapabilities {
            repo_owner_type,
            blocked_by: true,
            blocked_by_unavailable_reason: None,
        })
    }

    async fn resolve_repo_owner_type_best_effort(&self, repo: &str) -> RepoOwnerType {
        let endpoint = format!("/repos/{repo}");
        if let Ok(resp) = self.api_request("GET", &endpoint, None, true).await
            && let Ok(parsed) = serde_json::from_str::<RepoInfoResponse>(&resp.body)
            && let Some(owner_type) = parsed
                .owner
                .as_ref()
                .and_then(|o| o.owner_type.as_deref())
                .and_then(parse_repo_owner_type)
        {
            return owner_type;
        }
        RepoOwnerType::User
    }

    /// Replaces an issue's Markdown body via `PATCH /repos/{owner}/{repo}/issues/{issue_number}`.
    pub async fn update_issue_body(
        &self,
        repo: &str,
        issue_number: u64,
        body_markdown: &str,
    ) -> Result<GhApiResponse, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}");
        let body = serde_json::json!({ "body": body_markdown });
        self.api_request("PATCH", &endpoint, Some(&body), false)
            .await
    }

    /// Only the lease coordinator may retry after checking a fresh write fence.
    pub(crate) async fn update_issue_body_once(
        &self,
        repo: &str,
        issue_number: u64,
        body_markdown: &str,
    ) -> Result<GhApiResponse, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}");
        let body = serde_json::json!({ "body": self.redact(body_markdown) });
        self.request(
            "PATCH",
            &endpoint,
            Some(&body),
            false,
            RequestPolicy::SingleAttempt,
        )
        .await
    }

    /// Resolves the repository's default branch name via `GET /repos/{owner}/{repo}`.
    pub async fn get_repo_default_branch(&self, repo: &str) -> Result<String, GhError> {
        let endpoint = format!("/repos/{repo}");
        let resp = self.api_request("GET", &endpoint, None, true).await?;
        let parsed: RepoInfoResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(parsed.default_branch)
    }

    /// Resolve an App slug to the integration ID used by Ruleset bypass actors.
    pub async fn get_app_id(&self, slug: &str) -> Result<u64, GhError> {
        #[derive(Deserialize)]
        struct AppId {
            id: u64,
        }
        let endpoint = format!("/apps/{}", url_encode_query_component(slug));
        let response = self.api_request("GET", &endpoint, None, false).await?;
        serde_json::from_str::<AppId>(&response.body)
            .map(|app| app.id)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))
    }

    /// All active rules applying to a branch, including inherited rules (ADR 0021 Tier 1).
    pub async fn get_branch_rules(
        &self,
        repo: &str,
        branch: &str,
    ) -> Result<Vec<RepositoryRule>, GhError> {
        let branch = url_encode_query_component(branch);
        let endpoint = format!("/repos/{repo}/rules/branches/{branch}?per_page=100");
        let (rules, _) = self.get_paginated_list(&endpoint, false).await?;
        Ok(rules)
    }

    /// Use `includes_parents` for audit but never for provisioning.
    pub async fn list_repo_rulesets(
        &self,
        repo: &str,
        includes_parents: bool,
    ) -> Result<Vec<RulesetSummary>, GhError> {
        let endpoint =
            format!("/repos/{repo}/rulesets?includes_parents={includes_parents}&per_page=100");
        let (summaries, _) = self.get_paginated_list(&endpoint, false).await?;
        Ok(summaries)
    }

    /// Retrieve Tier 2 detail, preserving omitted `bypass_actors` for read-only callers.
    pub async fn get_repo_ruleset(
        &self,
        repo: &str,
        ruleset_id: u64,
    ) -> Result<RepoRuleset, GhError> {
        let endpoint = format!("/repos/{repo}/rulesets/{ruleset_id}?includes_parents=true");
        let response = self.api_request("GET", &endpoint, None, false).await?;
        serde_json::from_str(&response.body).map_err(|e| GhError::Json(self.redact(&e.to_string())))
    }

    fn require_ruleset_operator(&self) -> Result<(), GhError> {
        if matches!(self.auth, GhAuth::AgentApp(_)) {
            return Err(GhError::RulesetProvisioning(
                "use a human administrator, not an agent App",
            ));
        }
        Ok(())
    }

    /// Onboarding authorizes only creation, never a concurrent upsert or a blind POST retry.
    pub(crate) async fn create_repo_ruleset(
        &self,
        repo: &str,
        payload: &RulesetPayload,
    ) -> Result<(), GhError> {
        self.require_ruleset_operator()?;
        self.request(
            "POST",
            &format!("/repos/{repo}/rulesets"),
            Some(payload.as_json()),
            false,
            RequestPolicy::AppendOnly,
        )
        .await?;
        Ok(())
    }

    /// Operator only: GitHub requires `administration: write` for POST and PUT.
    pub async fn upsert_repo_ruleset(
        &self,
        repo: &str,
        payload: &RulesetPayload,
        dry_run: bool,
    ) -> Result<InitActionStatus, GhError> {
        self.require_ruleset_operator()?;
        let mut matches = self
            .list_repo_rulesets(repo, false)
            .await?
            .into_iter()
            .filter(|s| s.source_type == "Repository" && s.name == DEFAULT_BRANCH_RULESET_NAME);
        let existing = matches.next();
        if matches.next().is_some() {
            return Err(GhError::RulesetProvisioning(
                "multiple repository rulesets named fabrica-default-branch",
            ));
        }
        let endpoint = format!("/repos/{repo}/rulesets");
        let (method, endpoint, status) = match existing {
            Some(_) if dry_run => return Ok(InitActionStatus::WouldUpdate),
            None if dry_run => return Ok(InitActionStatus::WouldCreate),
            Some(rule) => (
                "PUT",
                format!("{endpoint}/{}", rule.id),
                InitActionStatus::Updated,
            ),
            None => ("POST", endpoint, InitActionStatus::Created),
        };
        self.api_request(method, &endpoint, Some(payload.as_json()), false)
            .await?;
        Ok(status)
    }

    /// Resolves a branch or commit ref's tree SHA via `GET /repos/{owner}/{repo}/commits/{git_ref}`.
    pub async fn get_commit_tree_sha(&self, repo: &str, git_ref: &str) -> Result<String, GhError> {
        let encoded = url_encode_query_component(git_ref);
        let endpoint = format!("/repos/{repo}/commits/{encoded}");
        let resp = self.api_request("GET", &endpoint, None, false).await?;
        let parsed: BranchCommitResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(parsed.commit.tree.sha)
    }

    /// Creates an orphan commit (`parents: []`, omitting `author`/`committer` so GitHub stamps
    /// `committer.date` authoritatively) via `POST /repos/{owner}/{repo}/git/commits`.
    pub async fn create_orphan_commit(
        &self,
        repo: &str,
        tree_sha: &str,
        message: &str,
    ) -> Result<GitCommitInfo, GhError> {
        self.create_git_commit(repo, tree_sha, message, &[]).await
    }

    pub(crate) async fn create_git_commit(
        &self,
        repo: &str,
        tree_sha: &str,
        message: &str,
        parents: &[&str],
    ) -> Result<GitCommitInfo, GhError> {
        let endpoint = format!("/repos/{repo}/git/commits");
        let body = serde_json::json!({
            "tree": tree_sha,
            "parents": parents,
            "message": message,
        });
        let resp = self
            .api_request("POST", &endpoint, Some(&body), false)
            .await?;
        let parsed: RawGitCommitResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(GitCommitInfo {
            sha: parsed.sha,
            message: parsed.message,
            committer_date: parsed.committer.date,
            server_date: resp.server_date,
        })
    }

    /// Never replay a ref mutation after an ambiguous response: its fence may have changed.
    pub(crate) async fn write_git_ref_once(
        &self,
        method: &str,
        endpoint: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<u16, GhError> {
        match self
            .request(method, endpoint, body, false, RequestPolicy::SingleAttempt)
            .await
        {
            Ok(response) => Ok(response.status_code),
            Err(GhError::ApiStatus {
                status_code: code @ (404 | 422),
                ..
            }) => Ok(code),
            Err(error) => Err(error),
        }
    }

    /// Publish an orphan (create only) or a direct child of the expected tip.
    /// A conflicting create or rejected fast-forward returns `false`, never a force update.
    pub(crate) async fn publish_git_ref_once(
        &self,
        repo: &str,
        ref_name: &str,
        sha: &str,
        create_only: bool,
    ) -> Result<bool, GhError> {
        let (method, endpoint, body, success) = if create_only {
            (
                "POST",
                format!("/repos/{repo}/git/refs"),
                serde_json::json!({"ref": ref_name, "sha": sha}),
                201,
            )
        } else {
            (
                "PATCH",
                format!("/repos/{repo}/git/{ref_name}"),
                serde_json::json!({"sha": sha, "force": false}),
                200,
            )
        };
        match self
            .write_git_ref_once(method, &endpoint, Some(&body))
            .await
        {
            Ok(status) if status == success => Ok(true),
            Ok(422)
            | Err(GhError::ApiStatus {
                status_code: 409, ..
            }) => Ok(false),
            Ok(404) if !create_only => Ok(false),
            Ok(status_code) => Err(GhError::ApiStatus {
                status_code,
                message: "unexpected Git ref response".into(),
            }),
            Err(error) => Err(error),
        }
    }

    /// Atomically attempts to create a Git ref via `POST /repos/{owner}/{repo}/git/refs`,
    /// distinguishing HTTP `201 Created` from HTTP `422 Unprocessable Entity` contention.
    pub async fn create_git_ref(
        &self,
        repo: &str,
        ref_name: &str,
        sha: &str,
    ) -> Result<CreateGitRefResult, GhError> {
        let endpoint = format!("/repos/{repo}/git/refs");
        let body = serde_json::json!({
            "ref": ref_name,
            "sha": sha,
        });
        let resp = self
            .api_request_allowing_statuses("POST", &endpoint, Some(&body), false, &[422])
            .await?;
        if resp.status_code == 422 {
            return Ok(CreateGitRefResult::AlreadyExists {
                server_date: resp.server_date,
                message: self.redact(resp.body.trim()),
            });
        }
        Ok(CreateGitRefResult::Created {
            server_date: resp.server_date,
        })
    }

    /// Fetches a Git ref uncached via `GET /repos/{owner}/{repo}/git/ref/{ref_path}`,
    /// returning `sha: None` on HTTP `404` while always exposing the server `Date` header.
    pub async fn get_git_ref(&self, repo: &str, ref_path: &str) -> Result<GitRefLookup, GhError> {
        let endpoint = format!("/repos/{repo}/git/ref/{ref_path}");
        let resp = self
            .api_request_allowing_statuses("GET", &endpoint, None, false, &[404])
            .await?;
        if resp.status_code == 404 {
            return Ok(GitRefLookup {
                sha: None,
                server_date: resp.server_date,
            });
        }
        let parsed: RawGitRefResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(GitRefLookup {
            sha: Some(parsed.object.sha),
            server_date: resp.server_date,
        })
    }

    /// Fetches a Git commit object uncached via `GET /repos/{owner}/{repo}/git/commits/{sha}`.
    pub async fn get_git_commit(&self, repo: &str, sha: &str) -> Result<GitCommitInfo, GhError> {
        let endpoint = format!("/repos/{repo}/git/commits/{sha}");
        let resp = self.api_request("GET", &endpoint, None, false).await?;
        let parsed: RawGitCommitResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(GitCommitInfo {
            sha: parsed.sha,
            message: parsed.message,
            committer_date: parsed.committer.date,
            server_date: resp.server_date,
        })
    }

    /// Deletes a Git ref via `DELETE /repos/{owner}/{repo}/git/refs/{ref_path}`,
    /// treating HTTP `404`/`422` as benign (`Ok(false)`).
    pub async fn delete_git_ref(&self, repo: &str, ref_path: &str) -> Result<bool, GhError> {
        let endpoint = format!("/repos/{repo}/git/refs/{ref_path}");
        let resp = self
            .api_request_allowing_statuses("DELETE", &endpoint, None, false, &[404, 422])
            .await?;
        Ok(resp.status_code != 404 && resp.status_code != 422)
    }

    pub async fn latest_label_application(
        &self,
        repo: &str,
        issue_number: u64,
        label: &str,
    ) -> Result<Option<LabelApplication>, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/timeline?per_page=100");
        let (events, _) = self
            .get_paginated_list::<RawTimelineEvent>(&endpoint, false)
            .await?;
        Ok(events
            .into_iter()
            .rev()
            .find(|event| {
                matches!(event.event.as_deref(), Some("labeled" | "unlabeled"))
                    && event
                        .label
                        .as_ref()
                        .is_some_and(|l| l.name.eq_ignore_ascii_case(label))
            })
            .filter(|event| event.event.as_deref() == Some("labeled"))
            .and_then(|event| {
                let actor = event.actor?;
                actor
                    .user_type
                    .as_deref()
                    .is_none_or(|kind| kind == "User" || kind == "Bot")
                    .then(|| LabelApplication {
                        actor: actor.to_actor(),
                        created_at: event.created_at,
                    })
            }))
    }

    pub(crate) async fn issue_triage_timestamp(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<Option<DateTime<Utc>>, GhError> {
        Ok(latest_triage_removal(
            &self.uncached_timeline(repo, number).await?,
        ))
    }

    /// One request per bypassed issue. A second page could contain a newer
    /// removal, so never use the first page of a paginated timeline alone.
    pub(crate) async fn deferral_triage(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<Option<TriageObservation>, GhError> {
        if self
            .observation_quota
            .lock()
            .expect("quota lock")
            .under_pressure()
        {
            return Err(GhError::ApiStatus {
                status_code: 429,
                message: "deferral lookup deferred under GitHub rate pressure".into(),
            });
        }
        let endpoint = format!("/repos/{repo}/issues/{number}/timeline?per_page=100");
        let response = self
            .request("GET", &endpoint, None, false, RequestPolicy::Deferral)
            .await?;
        if response.status_code != 200 || response.link.is_some() {
            return Err(GhError::Pagination("incomplete triage history".into()));
        }
        let Some(server_date) = response.server_date else {
            return Ok(None);
        };
        let events: Vec<RawTimelineEvent> = serde_json::from_str(&response.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(
            latest_triage_removal(&events).map(|triaged_at| TriageObservation {
                triaged_at,
                server_date,
            }),
        )
    }

    /// Fetches all `unlabeled` timeline events across all pages uncached so oldest-first
    /// timeline growth past page 1 is never masked by a page-1 `304 Not Modified`.
    pub async fn get_issue_unlabel_events(
        &self,
        repo: &str,
        issue_number: u64,
    ) -> Result<Vec<TimelineUnlabelEvent>, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/timeline?per_page=100");
        let (raw_events, _) = self
            .get_paginated_list::<RawTimelineEvent>(&endpoint, false)
            .await?;

        let events = raw_events
            .into_iter()
            .filter(|ev| ev.event.as_deref() == Some("unlabeled"))
            .filter_map(|ev| {
                let label = ev.label?.name;
                let actor = ev.actor?.to_actor();
                Some(TimelineUnlabelEvent {
                    label,
                    actor,
                    created_at: ev.created_at,
                })
            })
            .collect();
        Ok(events)
    }

    pub async fn get_pr(&self, repo: &str, pr_number: u64) -> Result<GhPullRequest, GhError> {
        let endpoint = format!("/repos/{repo}/pulls/{pr_number}");
        let resp = self.api_request("GET", &endpoint, None, true).await?;
        serde_json::from_str(&resp.body).map_err(|e| GhError::Json(self.redact(&e.to_string())))
    }

    pub async fn get_pr_checks(
        &self,
        repo: &str,
        head_sha: &str,
    ) -> Result<Vec<GhCheckRun>, GhError> {
        self.get_pr_checks_with_mode(repo, head_sha, CiReadMode::Poll)
            .await
    }

    async fn get_pr_checks_with_mode(
        &self,
        repo: &str,
        head_sha: &str,
        mode: CiReadMode,
    ) -> Result<Vec<GhCheckRun>, GhError> {
        let endpoint = format!("/repos/{repo}/commits/{head_sha}/check-runs?per_page=100");
        let mut expected = 0;
        let (check_runs, _) = self
            .get_paginated::<CheckRunsEnvelope, GhCheckRun>(
                &endpoint,
                mode == CiReadMode::Poll,
                |env| {
                    expected = expected.max(env.total_count.unwrap_or_default());
                    env.check_runs
                },
            )
            .await?;
        if check_runs.len() < expected {
            return Err(GhError::Pagination("Incomplete Check Runs response".into()));
        }
        Ok(check_runs)
    }

    pub async fn add_labels(
        &self,
        repo: &str,
        issue_number: u64,
        labels: &[String],
    ) -> Result<GhApiResponse, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/labels");
        let body = serde_json::json!({ "labels": labels });
        self.api_request("POST", &endpoint, Some(&body), false)
            .await
    }

    pub async fn remove_label(
        &self,
        repo: &str,
        issue_number: u64,
        label: &str,
    ) -> Result<GhApiResponse, GhError> {
        let encoded = url_encode_query_component(label);
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/labels/{encoded}");
        self.api_request("DELETE", &endpoint, None, false).await
    }

    pub async fn add_assignees(
        &self,
        repo: &str,
        issue_number: u64,
        assignees: &[String],
    ) -> Result<GhApiResponse, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/assignees");
        let body = serde_json::json!({ "assignees": assignees });
        self.api_request("POST", &endpoint, Some(&body), false)
            .await
    }

    pub async fn remove_assignees(
        &self,
        repo: &str,
        issue_number: u64,
        assignees: &[String],
    ) -> Result<GhApiResponse, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/assignees");
        let body = serde_json::json!({ "assignees": assignees });
        self.api_request("DELETE", &endpoint, Some(&body), false)
            .await
    }

    pub async fn comment_issue(
        &self,
        repo: &str,
        issue_number: u64,
        body_markdown: &str,
    ) -> Result<GhApiResponse, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/comments");
        let body = serde_json::json!({ "body": self.redact(body_markdown) });
        self.api_request("POST", &endpoint, Some(&body), false)
            .await
    }

    pub(crate) async fn comment_issue_once(
        &self,
        repo: &str,
        issue_number: u64,
        body_markdown: &str,
    ) -> Result<(), GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/comments");
        let body = serde_json::json!({ "body": self.redact(body_markdown) });
        self.request(
            "POST",
            &endpoint,
            Some(&body),
            false,
            RequestPolicy::SingleAttempt,
        )
        .await?;
        Ok(())
    }

    /// Lists open issues (excluding pull requests) assigned to `assignee` using conditional
    /// `ETag` polling on single-page responses and following all `Link` `rel="next"` pages.
    pub async fn list_assigned_open_issues(
        &self,
        repo: &str,
        assignee: &str,
    ) -> Result<(Vec<GhIssue>, GhApiResponse), GhError> {
        let encoded = url_encode_query_component(assignee);
        let endpoint = format!("/repos/{repo}/issues?state=open&assignee={encoded}&per_page=100");
        let (items, resp) = self.get_paginated_list::<GhIssue>(&endpoint, true).await?;
        let issues_only = items
            .into_iter()
            .filter(|item| item.pull_request.is_none())
            .collect();
        Ok((issues_only, resp))
    }

    /// Lists open pull requests in `repo` using conditional `ETag` polling on single-page
    /// responses and following all `Link` `rel="next"` pages. Refresh closing references
    /// once per discovery pass, even when REST returned a cached list.
    pub async fn list_open_pull_requests(
        &self,
        repo: &str,
    ) -> Result<(Vec<GhPullRequest>, GhApiResponse), GhError> {
        let endpoint = format!("/repos/{repo}/pulls?state=open&per_page=100");
        let (mut prs, response) = self
            .get_paginated_list::<GhPullRequest>(&endpoint, true)
            .await?;
        let numbers: Vec<_> = prs.iter().map(|pr| pr.number).collect();
        let results = read_closing_issues(repo, &numbers, |payload| async move {
            Ok::<_, GhError>(self.query_graphql(&payload).await.ok())
        })
        .await?;
        for (pr, result) in prs.iter_mut().zip(results) {
            self.set_closing_issues(repo, pr, result);
        }
        Ok((prs, response))
    }

    fn set_closing_issues(
        &self,
        repo: &str,
        pr: &mut GhPullRequest,
        result: Result<Vec<u64>, &'static str>,
    ) {
        if let Err(reason) = &result
            && let Some((sink, corr)) = &self.telemetry
        {
            let mut corr = corr.clone();
            corr.repo = repo.to_string();
            corr.pr_number = Some(pr.number);
            let mut fields = serde_json::Map::new();
            fields.insert("reason_code".into(), (*reason).into());
            fields.insert("fallback".into(), "markdown".into());
            sink.emit(LogRecord::new(
                LogLevel::Warn,
                events::PR_CLOSING_ISSUES_UNAVAILABLE,
                &corr,
                Utc::now(),
                fields,
            ));
        }
        pr.closing_issues = result.ok();
    }

    /// Fetches all issue conversation comments in chronological order across all pages.
    pub async fn get_issue_comments(
        &self,
        repo: &str,
        issue_number: u64,
    ) -> Result<Vec<GhIssueComment>, GhError> {
        self.conversation_comments(repo, issue_number, true).await
    }

    async fn conversation_comments(
        &self,
        repo: &str,
        issue_number: u64,
        use_etag_cache: bool,
    ) -> Result<Vec<GhIssueComment>, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/comments?per_page=100");
        let (comments, _) = self
            .get_paginated_list::<GhIssueComment>(&endpoint, use_etag_cache)
            .await?;
        Ok(comments)
    }

    /// Fetches live uncached `assigned` / `unassigned` timeline events across all pages for
    /// ADR 0002 claim verification.
    pub async fn get_issue_assignment_events(
        &self,
        repo: &str,
        issue_number: u64,
    ) -> Result<Vec<IssueAssignmentEvent>, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/timeline?per_page=100");
        let (raw_events, _) = self
            .get_paginated_list::<RawTimelineEvent>(&endpoint, false)
            .await?;

        let events = raw_events
            .into_iter()
            .filter_map(|ev| {
                let event_type = match ev.event.as_deref()? {
                    "assigned" => AssignmentEventType::Assigned,
                    "unassigned" => AssignmentEventType::Unassigned,
                    _ => return None,
                };
                let assignee = ev.assignee.or(ev.actor)?.login;
                Some(IssueAssignmentEvent {
                    event_type,
                    assignee,
                    created_at: ev.created_at,
                })
            })
            .collect();
        Ok(events)
    }

    pub(crate) async fn open_prs_for_head_uncached(
        &self,
        repo: &str,
        head: &str,
    ) -> Result<Vec<GhPullRequest>, GhError> {
        let (owner, _) = repo
            .split_once('/')
            .ok_or_else(|| GhError::Json(format!("invalid repo '{repo}', expected owner/name")))?;
        // Two results already disprove uniqueness. Never infer it from a partial page.
        let head = url_encode_query_component(&format!("{owner}:{head}"));
        let endpoint = format!("/repos/{repo}/pulls?state=open&head={head}&per_page=2");
        let response = self
            .request("GET", &endpoint, None, false, RequestPolicy::SingleAttempt)
            .await?;
        if response.status_code != 200 || response.link.is_some() {
            return Err(GhError::Pagination("incomplete PR head lookup".into()));
        }
        serde_json::from_str(&response.body).map_err(|e| GhError::Json(self.redact(&e.to_string())))
    }

    /// Opens a pull request via `POST /repos/{owner}/{repo}/pulls` with redacted title and body.
    pub async fn create_pull_request(
        &self,
        repo: &str,
        title: &str,
        body_markdown: &str,
        head: &str,
        base: &str,
        draft: bool,
    ) -> Result<GhCreatedPullRequest, GhError> {
        let endpoint = format!("/repos/{repo}/pulls");
        let mut body = serde_json::json!({
            "title": self.redact(title),
            "body": self.redact(body_markdown),
            "head": head,
            "base": base,
            "draft": draft,
        });
        let resp = match self
            .request(
                "POST",
                &endpoint,
                Some(&body),
                false,
                RequestPolicy::SingleAttempt,
            )
            .await
        {
            Err(GhError::ApiStatus {
                status_code,
                message,
            }) if draft && is_draft_creation_unsupported(status_code, &message) => {
                body["draft"] = false.into();
                self.request(
                    "POST",
                    &endpoint,
                    Some(&body),
                    false,
                    RequestPolicy::SingleAttempt,
                )
                .await?
            }
            result => result?,
        };
        serde_json::from_str(&resp.body).map_err(|e| GhError::Json(self.redact(&e.to_string())))
    }

    pub async fn request_pr_reviewers(
        &self,
        repo: &str,
        pr_number: u64,
        reviewer: &str,
    ) -> Result<ReviewRequestOutcome, GhError> {
        let endpoint = format!("/repos/{repo}/pulls/{pr_number}/requested_reviewers");
        let body = serde_json::json!({"reviewers": [reviewer]});
        let response = self
            .api_request_allowing_statuses("POST", &endpoint, Some(&body), false, &[403, 404, 422])
            .await?;
        match response.status_code {
            200 | 201 => Ok(ReviewRequestOutcome::Requested),
            status_code => Ok(ReviewRequestOutcome::Rejected { status_code }),
        }
    }

    pub async fn mark_pr_ready_for_review(
        &self,
        node_id: Option<&str>,
    ) -> Result<DraftTransitionOutcome, GhError> {
        self.transition_draft(node_id, false, RequestPolicy::SingleAttempt)
            .await
    }

    pub async fn convert_pr_to_draft(
        &self,
        node_id: Option<&str>,
    ) -> Result<DraftTransitionOutcome, GhError> {
        self.transition_draft(node_id, true, RequestPolicy::SingleAttempt)
            .await
    }

    async fn transition_draft(
        &self,
        node_id: Option<&str>,
        draft: bool,
        policy: RequestPolicy<'_>,
    ) -> Result<DraftTransitionOutcome, GhError> {
        let Some(id) = node_id.filter(|id| !id.trim().is_empty()) else {
            return Ok(DraftTransitionOutcome::UnsupportedPlan {
                details: "Pull request node_id unavailable".into(),
            });
        };
        let field = if draft {
            "convertPullRequestToDraft"
        } else {
            "markPullRequestReadyForReview"
        };
        let query = format!(
            "mutation($id: ID!) {{ {field}(input: {{ pullRequestId: $id }}) {{ pullRequest {{ isDraft }} }} }}"
        );
        let payload = serde_json::json!({ "query": query, "variables": { "id": id } });
        let resp = self
            .request("POST", "/graphql", Some(&payload), false, policy)
            .await?;
        let parsed: GraphqlResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        if !parsed.errors.is_empty() {
            if parsed
                .errors
                .iter()
                .all(|e| is_draft_target_state(e, draft))
            {
                return Ok(DraftTransitionOutcome::NoOp);
            }
            if parsed.errors.iter().all(|e| {
                matches!(
                    e.error_type.as_deref(),
                    None | Some("FORBIDDEN" | "UNPROCESSABLE")
                ) && is_draft_plan_error(&e.message)
            }) {
                return Ok(DraftTransitionOutcome::UnsupportedPlan {
                    details: self.redact(&parsed.errors[0].message),
                });
            }
            return Err(self.graphql_error(&parsed.errors, field));
        }
        if parsed.data[field]["pullRequest"]["isDraft"].as_bool() != Some(draft) {
            return Err(GhError::Json(format!(
                "GraphQL {field} did not confirm isDraft={draft}"
            )));
        }
        Ok(DraftTransitionOutcome::Changed)
    }

    /// Updates a pull request's title and/or Markdown body via
    /// `PATCH /repos/{owner}/{repo}/pulls/{pr_number}` with credential redaction.
    ///
    /// Returns `Ok(())` without making an API request when both `title` and `body_markdown` are `None`.
    pub async fn update_pull_request(
        &self,
        repo: &str,
        pr_number: u64,
        title: Option<&str>,
        body_markdown: Option<&str>,
    ) -> Result<(), GhError> {
        let mut payload = serde_json::Map::new();
        if let Some(t) = title {
            payload.insert(
                "title".to_string(),
                serde_json::Value::String(self.redact(t)),
            );
        }
        if let Some(b) = body_markdown {
            payload.insert(
                "body".to_string(),
                serde_json::Value::String(self.redact(b)),
            );
        }
        if payload.is_empty() {
            return Ok(());
        }
        let endpoint = format!("/repos/{repo}/pulls/{pr_number}");
        let body = serde_json::Value::Object(payload);
        self.api_request("PATCH", &endpoint, Some(&body), false)
            .await?;
        Ok(())
    }

    fn graphql_error(&self, errors: &[GraphqlErrorItem], operation: &str) -> GhError {
        let is_forbidden = errors
            .iter()
            .any(|e| e.error_type.as_deref() == Some("FORBIDDEN"));
        let messages: Vec<&str> = errors
            .iter()
            .map(|e| e.message.as_str())
            .filter(|m| !m.is_empty())
            .collect();
        let combined = if messages.is_empty() {
            format!("GraphQL {operation} returned errors")
        } else {
            messages.join("; ")
        };
        GhError::ApiStatus {
            status_code: if is_forbidden { 403 } else { 422 },
            message: self.redact(&combined),
        }
    }

    async fn query_graphql<T: serde::de::DeserializeOwned>(
        &self,
        payload: &serde_json::Value,
    ) -> Result<T, GhError> {
        let resp = self
            .api_request("POST", "/graphql", Some(payload), false)
            .await?;
        serde_json::from_str(&resp.body).map_err(|e| GhError::Json(self.redact(&e.to_string())))
    }

    async fn query_pull_request<T: serde::de::DeserializeOwned>(
        &self,
        payload: &serde_json::Value,
        field: &str,
    ) -> Result<Option<T>, GhError> {
        let parsed: GraphqlPullRequestResponse<T> = self.query_graphql(payload).await?;
        if !parsed.errors.is_empty() {
            return Err(self.graphql_error(&parsed.errors, &format!("{field} query")));
        }
        Ok(parsed
            .data
            .and_then(|d| d.repository)
            .and_then(|r| r.pull_request))
    }

    async fn get_pr_rest(&self, repo: &str, pr_number: u64) -> Result<GhPullRequest, GhError> {
        let endpoint = format!("/repos/{repo}/pulls/{pr_number}");
        let resp = self.api_request("GET", &endpoint, None, false).await?;
        serde_json::from_str(&resp.body).map_err(|e| GhError::Json(self.redact(&e.to_string())))
    }

    async fn get_branch_head_pusher(
        &self,
        repo: &str,
        head_ref: &str,
        head_sha: &str,
    ) -> Option<String> {
        let encoded_ref = url_encode_query_component(head_ref);
        let endpoint = format!("/repos/{repo}/activity?ref={encoded_ref}&per_page=10");
        let resp = self.api_request("GET", &endpoint, None, false).await.ok()?;
        let entries: Vec<GhRepoActivity> = serde_json::from_str(&resp.body).ok()?;
        entries.into_iter().find_map(|entry| {
            if matches!(
                entry.activity_type.as_str(),
                "push" | "force_push" | "branch_creation"
            ) && entry.after.eq_ignore_ascii_case(head_sha)
            {
                entry
                    .actor
                    .map(|actor| actor.login.trim().to_string())
                    .filter(|login| !login.is_empty())
            } else {
                None
            }
        })
    }

    /// Fetches uncached REST mergeability and GraphQL review and closing data for the same head.
    pub async fn get_pr_uncached(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> Result<GhPullRequest, GhError> {
        const HEAD_COMMIT_FIELD: &str = "commits(last: 1) { nodes { commit { oid committedViaWeb committer { user { login } } author { user { login } } } } }";
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| GhError::Json(format!("invalid repo '{repo}', expected owner/name")))?;
        let mut pr = self.get_pr_rest(repo, pr_number).await?;
        let payload = |extra: &str| {
            serde_json::json!({
                "query": format!("query($owner: String!, $name: String!, $number: Int!) {{
                    repository(owner: $owner, name: $name) {{
                        pullRequest(number: $number) {{ headRefOid reviewDecision {HEAD_COMMIT_FIELD} {extra} }}
                    }}
                }}"),
                "variables": { "owner": owner, "name": name, "number": pr_number }
            })
        };
        let parsed: GraphqlPullRequestResponse<GraphqlReviewDecision> =
            self.query_graphql(&payload(CLOSING_ISSUES_FIELD)).await?;
        if !parsed
            .errors
            .iter()
            .all(GraphqlErrorItem::is_closing_issues_error)
        {
            return Err(self.graphql_error(&parsed.errors, "reviewDecision query"));
        }
        let linkage_error = !parsed.errors.is_empty();
        let mut decision = parsed
            .data
            .and_then(|d| d.repository)
            .and_then(|r| r.pull_request);
        // Older schemas can reject the entire query before returning any PR data.
        if linkage_error && decision.is_none() {
            decision = self
                .query_pull_request(&payload(""), "reviewDecision")
                .await?;
        }
        let decision = decision.ok_or_else(|| {
            GhError::Json(format!("missing GraphQL pull request '{repo}#{pr_number}'"))
        })?;
        let linkage = if decision.head_ref_oid.eq_ignore_ascii_case(&pr.head.sha) {
            pr.review_decision = decision.review_decision;
            pr.head_pusher = extract_head_commit_actor(decision.commits.as_ref(), &pr.head.sha);
            if linkage_error {
                Err("graphql_error")
            } else {
                parse_closing_issues(repo, &decision.closing_issues_references)
            }
        } else {
            Err("head_mismatch")
        };
        let is_fork = pr
            .head
            .repo
            .as_ref()
            .is_some_and(|r| !r.full_name.eq_ignore_ascii_case(repo));
        if !is_fork
            && pr.review_decision.as_deref().is_some_and(|d| {
                d.eq_ignore_ascii_case("REVIEW_REQUIRED")
                    || d.eq_ignore_ascii_case("CHANGES_REQUESTED")
            })
            && let Some(actor) = self
                .get_branch_head_pusher(repo, &pr.head.ref_name, &pr.head.sha)
                .await
        {
            pr.head_pusher = Some(actor);
        }
        self.set_closing_issues(repo, &mut pr, linkage);
        Ok(pr)
    }

    /// Removes a label from an issue or PR, treating HTTP `404` as a benign no-op.
    pub async fn remove_label_optional(
        &self,
        repo: &str,
        issue_number: u64,
        label: &str,
    ) -> Result<(), GhError> {
        let encoded = url_encode_query_component(label);
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/labels/{encoded}");
        // A retry after a lost response could remove a newly applied human pause.
        if label.eq_ignore_ascii_case(NEEDS_HUMAN_LABEL) {
            return match self
                .request(
                    "DELETE",
                    &endpoint,
                    None,
                    false,
                    RequestPolicy::SingleAttempt,
                )
                .await
            {
                Ok(_)
                | Err(GhError::ApiStatus {
                    status_code: 404, ..
                }) => Ok(()),
                Err(err) => Err(err),
            };
        }
        let _ = self
            .api_request_allowing_statuses("DELETE", &endpoint, None, false, &[404])
            .await?;
        Ok(())
    }

    /// Lists all pull request reviews uncached via `GET /repos/{owner}/{repo}/pulls/{pr}/reviews`.
    pub async fn get_pr_reviews(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<PrReview>, GhError> {
        let endpoint = format!("/repos/{repo}/pulls/{pr_number}/reviews?per_page=100");
        let (raw, _) = self
            .get_paginated_list::<RawPrReview>(&endpoint, false)
            .await?;
        Ok(raw
            .into_iter()
            .map(|r| PrReview {
                id: r.id,
                author: r.user.map_or_else(String::new, |u| u.login),
                author_association: parse_author_association(r.author_association.as_deref()),
                state: r.state,
                commit_id: r.commit_id,
                body: r.body.unwrap_or_default(),
                submitted_at: r.submitted_at,
            })
            .collect())
    }

    pub async fn get_pr_review_comments(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<ReviewCommentSource>, GhError> {
        let endpoint = format!("/repos/{repo}/pulls/{pr_number}/comments?per_page=100");
        let (comments, _) = self.get_paginated_list(&endpoint, false).await?;
        Ok(comments)
    }

    async fn dismissal_state(
        &self,
        repo: &str,
        pr_number: u64,
        request: &ReviewDismissalRequest,
    ) -> Result<ReviewDismissalState, GhError> {
        let reviews = self.get_pr_reviews(repo, pr_number).await?;
        // GitHub's dismissal endpoint has no expected-head parameter. Check it last.
        let pr = self.get_pr_rest(repo, pr_number).await?;
        if pr.number != pr_number
            || pr.state != "open"
            || !pr
                .base
                .repo
                .is_some_and(|base| base.full_name.eq_ignore_ascii_case(repo))
        {
            return Ok(ReviewDismissalState::Stale);
        }
        let author = pr.user.as_ref().map_or("", |user| &user.login);
        Ok(request.inspect(author, &pr.head.sha, &reviews))
    }

    /// Never replay the PUT, even on a rate limit. Only live state can confirm dismissal.
    pub async fn dismiss_pr_review(
        &self,
        repo: &str,
        pr_number: u64,
        request: &ReviewDismissalRequest,
        policy: &TrustedActorPolicy,
    ) -> Result<ReviewDismissalOutcome, GhError> {
        use ReviewDismissalOutcome::{
            AlreadySuperseded, DeniedOrUnsupported, Stale, Unknown, Verified,
        };
        use ReviewDismissalState as State;

        if pr_number == 0
            || fabrica_core::pool::validate_repo_slug(repo).is_err()
            || repo.split('/').any(|part| matches!(part, "." | ".."))
        {
            return Err(GhError::InvalidReviewDismissal(
                "expected a repository and positive PR number",
            ));
        }
        let message = request
            .audit_message(policy)
            .map_err(GhError::InvalidReviewDismissal)?;
        match self.dismissal_state(repo, pr_number, request).await {
            Ok(State::Actionable) => {}
            Ok(State::Dismissed | State::Superseded) => return Ok(AlreadySuperseded),
            Ok(State::Stale) => return Ok(Stale),
            Err(GhError::ApiStatus {
                status_code: code @ (401 | 403 | 404 | 405 | 501),
                ..
            }) => {
                return Ok(DeniedOrUnsupported {
                    status_code: Some(code),
                });
            }
            Err(error) => return Err(error),
        }

        let endpoint = format!(
            "/repos/{repo}/pulls/{pr_number}/reviews/{}/dismissals",
            request.review_id
        );
        let payload = serde_json::json!({"event": "DISMISS", "message": self.redact(&message)});
        let result = self
            .request(
                "PUT",
                &endpoint,
                Some(&payload),
                false,
                RequestPolicy::SingleAttempt,
            )
            .await;
        let after = self.dismissal_state(repo, pr_number, request).await;
        if let Err(GhError::ApiStatus {
            status_code: code @ (401 | 403 | 404 | 405 | 422 | 501),
            ..
        }) = result
        {
            return Ok(match after {
                Ok(State::Dismissed | State::Superseded) => AlreadySuperseded,
                _ => DeniedOrUnsupported {
                    status_code: Some(code),
                },
            });
        }
        Ok(match after {
            Ok(State::Dismissed) => Verified,
            Ok(State::Superseded) => AlreadySuperseded,
            Ok(State::Actionable | State::Stale) | Err(_) => Unknown,
        })
    }

    /// Submits a `commit_id`-pinned pull request review via
    /// `POST /repos/{owner}/{repo}/pulls/{pr}/reviews` (never `gh pr review`), returning
    /// `ReviewSubmissionOutcome::UnprocessableEntity` on HTTP `422` so callers can fold inline
    /// findings into `## Findings` deterministically.
    pub async fn submit_pr_review(
        &self,
        repo: &str,
        pr_number: u64,
        request: &ReviewSubmissionRequest,
    ) -> Result<ReviewSubmissionOutcome, GhError> {
        let endpoint = format!("/repos/{repo}/pulls/{pr_number}/reviews");
        let comments: Vec<serde_json::Value> = request
            .comments
            .iter()
            .map(|c| {
                let mut obj = serde_json::Map::new();
                obj.insert("path".to_string(), serde_json::json!(c.path));
                obj.insert("line".to_string(), serde_json::json!(c.line));
                obj.insert("side".to_string(), serde_json::json!(diff_side_str(c.side)));
                if let Some(start_line) = c.start_line {
                    obj.insert("start_line".to_string(), serde_json::json!(start_line));
                    obj.insert(
                        "start_side".to_string(),
                        serde_json::json!(diff_side_str(c.start_side.unwrap_or(c.side))),
                    );
                }
                obj.insert("body".to_string(), serde_json::json!(self.redact(&c.body)));
                serde_json::Value::Object(obj)
            })
            .collect();

        let payload = serde_json::json!({
            "commit_id": request.commit_id,
            "event": request.event.as_str(),
            "body": self.redact(&request.body),
            "comments": comments,
        });

        let resp = self
            .api_request_allowing_statuses("POST", &endpoint, Some(&payload), false, &[422])
            .await?;

        if resp.status_code == 422 {
            return Ok(ReviewSubmissionOutcome::UnprocessableEntity {
                message: self.redact(resp.body.trim()),
            });
        }
        let review: GitHubId = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(ReviewSubmissionOutcome::Submitted {
            review_id: review.id,
        })
    }

    async fn complete_thread_comments(
        &self,
        thread_id: &str,
        first: GraphqlThreadCommentNodes,
    ) -> Result<Vec<PrReviewThreadComment>, GhError> {
        let query = "
query($threadId: ID!, $after: String!) {
  node(id: $threadId) {
    ... on PullRequestReviewThread {
      id
      comments(first: 50, after: $after) { ...ReviewComments }
    }
  }
}";
        let mut comments = first.nodes;
        let mut page_info = first.page_info;
        let mut seen_cursors = HashSet::new();
        while let Some(after) = page_info.next_cursor(
            "review thread comments",
            &mut seen_cursors,
            self.max_pagination_pages,
        )? {
            let payload = serde_json::json!({
                "query": format!("{query}\n{REVIEW_COMMENTS_FRAGMENT}"),
                "variables": { "threadId": thread_id, "after": after }
            });
            let response: GraphqlThreadResponse = self.query_graphql(&payload).await?;
            if !response.errors.is_empty() {
                return Err(self.graphql_error(&response.errors, "review thread comments query"));
            }
            let page = response
                .data
                .and_then(|d| d.node)
                .filter(|t| t.id == thread_id)
                .ok_or_else(|| {
                    GhError::Pagination("Missing or mismatched GraphQL review thread".into())
                })?
                .comments;
            if page.total_count != first.total_count || page.nodes.is_empty() {
                return Err(GhError::Pagination(
                    "GraphQL review thread comments changed or missing during pagination".into(),
                ));
            }
            comments.extend(page.nodes);
            page_info = page.page_info;
        }
        if comments.len() != first.total_count {
            return Err(GhError::Pagination(format!(
                "Incomplete GraphQL review thread: expected {} comments, received {}",
                first.total_count,
                comments.len()
            )));
        }
        if !seen_cursors.is_empty() {
            let mut ids = HashSet::new();
            if comments.iter().any(|c| !ids.insert(&c.id)) {
                return Err(GhError::Pagination(
                    "Overlapping GraphQL review thread comment pages".into(),
                ));
            }
        }
        Ok(comments.into_iter().map(Into::into).collect())
    }

    /// Lists review threads and their complete, ordered discussions with independent cursor limits.
    pub async fn get_pr_review_threads(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<PrReviewThread>, GhError> {
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| GhError::Json(format!("invalid repo '{repo}', expected owner/name")))?;
        let query = "
query($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $after) {
        pageInfo {
          hasNextPage
          endCursor
        }
        nodes {
          id
          isResolved
          isOutdated
          path
          line
          startLine
          diffSide
          startDiffSide
          comments(first: 50) { ...ReviewComments }
        }
      }
    }
  }
}
";
        let query = format!("{query}\n{REVIEW_COMMENTS_FRAGMENT}");
        let mut all_threads = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();

        loop {
            let payload = serde_json::json!({
                "query": query,
                "variables": {
                    "owner": owner,
                    "name": name,
                    "number": pr_number,
                    "after": cursor,
                }
            });

            let review_threads = self
                .query_pull_request::<GraphqlReviewThreadsNode>(&payload, "reviewThreads")
                .await?
                .ok_or_else(|| GhError::Pagination("Missing GraphQL reviewThreads page".into()))?
                .review_threads;

            for t in review_threads.nodes {
                let comments = self.complete_thread_comments(&t.id, t.comments).await?;
                all_threads.push(PrReviewThread {
                    id: t.id,
                    is_resolved: t.is_resolved,
                    is_outdated: t.is_outdated,
                    path: t.path,
                    line: t.line,
                    start_line: t.start_line,
                    diff_side: t.diff_side,
                    start_diff_side: t.start_diff_side,
                    comments,
                });
            }

            cursor = review_threads.page_info.next_cursor(
                "reviewThreads",
                &mut seen_cursors,
                self.max_pagination_pages,
            )?;
            if cursor.is_none() {
                return Ok(all_threads);
            }
        }
    }

    /// Posts a reply to a pull request review thread via GraphQL `addPullRequestReviewThreadReply`.
    pub async fn reply_to_review_thread(
        &self,
        thread_id: &str,
        body_markdown: &str,
    ) -> Result<(), GhError> {
        let mutation = "
mutation($threadId: ID!, $body: String!) {
  addPullRequestReviewThreadReply(input: { pullRequestReviewThreadId: $threadId, body: $body }) {
    comment { id }
  }
}
";
        let payload = serde_json::json!({
            "query": mutation,
            "variables": {
                "threadId": thread_id,
                "body": self.redact(body_markdown),
            }
        });
        let _ = self
            .api_request("POST", "/graphql", Some(&payload), false)
            .await?;
        Ok(())
    }

    /// Resolves a pull request review thread via GraphQL `resolveReviewThread`.
    pub async fn resolve_review_thread(&self, thread_id: &str) -> Result<(), GhError> {
        let mutation = "
mutation($threadId: ID!) {
  resolveReviewThread(input: { threadId: $threadId }) {
    thread { id isResolved }
  }
}
";
        let payload = serde_json::json!({
            "query": mutation,
            "variables": {
                "threadId": thread_id,
            }
        });
        let resp = self
            .api_request("POST", "/graphql", Some(&payload), false)
            .await?;
        if let Ok(envelope) = serde_json::from_str::<GraphqlResponse>(&resp.body)
            && !envelope.errors.is_empty()
        {
            return Err(self.graphql_error(&envelope.errors, "resolveReviewThread"));
        }
        Ok(())
    }

    /// Fetches top-level PR conversation comments with `user.type` and `authorAssociation` for
    /// ADR 0003 / ADR 0016 marker evaluation.
    pub async fn get_pr_conversation_comments(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<PrConversationComment>, GhError> {
        let raw = self.conversation_comments(repo, pr_number, false).await?;
        raw.into_iter()
            .map(|c| {
                let created_at = c.created_at.ok_or_else(|| {
                    GhError::Json("missing PR conversation comment creation time".into())
                })?;
                let (author_login, author_user_type) = match c.user {
                    Some(u) => (
                        u.login,
                        u.user_type.as_deref().map(ActorUserType::from_github_str),
                    ),
                    None => ("unknown".to_string(), None),
                };
                Ok(PrConversationComment {
                    id: c.id.to_string(),
                    author_login,
                    author_user_type,
                    author_association: parse_author_association(c.author_association.as_deref()),
                    created_at,
                    body: c.body.unwrap_or_default(),
                })
            })
            .collect()
    }

    pub async fn needs_human_history(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<Vec<NeedsHumanEvent>, GhError> {
        let events = self.uncached_timeline(repo, number).await?;
        let invalid = || GhError::Json(format!("ambiguous needs-human timeline on #{number}"));
        let mut history = Vec::new();
        let mut ids = HashSet::new();
        for event in events {
            let applied = match event.event.as_deref() {
                Some("labeled") => true,
                Some("unlabeled") => false,
                Some(_) => continue,
                None => return Err(invalid()),
            };
            let label = event.label.ok_or_else(invalid)?;
            if !label.name.eq_ignore_ascii_case(NEEDS_HUMAN_LABEL) {
                continue;
            }
            let id = event
                .id
                .as_u64()
                .filter(|id| *id != 0)
                .ok_or_else(invalid)?;
            let actor = event.actor.ok_or_else(invalid)?;
            let created_at = event.created_at.ok_or_else(invalid)?;
            if !ids.insert(id)
                || actor.login.trim().is_empty()
                || !matches!(actor.user_type.as_deref(), Some("User" | "Bot"))
                || history.last().is_some_and(|last: &NeedsHumanEvent| {
                    last.applied == applied || last.created_at > created_at
                })
            {
                return Err(invalid());
            }
            history.push(NeedsHumanEvent {
                id,
                applied,
                actor: actor.to_actor(),
                created_at,
            });
        }
        Ok(history)
    }

    pub(crate) async fn review_wait_history(
        &self,
        repo: &str,
        pr: u64,
        issue: u64,
    ) -> Result<ReviewWaitHistory, GhError> {
        let pr_events = self.uncached_timeline(repo, pr).await?;
        let pr_eligible_since = review_eligible_since(&pr_events, pr, true)?
            .ok_or_else(|| GhError::Json(format!("missing needs-review application on #{pr}")))?;
        let issue_events = self.uncached_timeline(repo, issue).await?;
        Ok(ReviewWaitHistory {
            pr_eligible_since,
            issue_eligible_since: review_eligible_since(&issue_events, issue, false)?,
            pr_unlabels: self.verified_pr_unlabels(repo, pr_events).await?,
        })
    }

    async fn uncached_timeline(
        &self,
        repo: &str,
        number: u64,
    ) -> Result<Vec<RawTimelineEvent>, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{number}/timeline?per_page=100");
        let (events, _) = self.get_paginated_list(&endpoint, false).await?;
        Ok(events)
    }

    /// Fetches all `needs-human` `unlabeled` timeline events on a PR across all pages and
    /// verifies each actor's repository write/maintain/admin permission per ADR 0003 Section 4.
    pub async fn get_needs_human_unlabel_events(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<NeedsHumanUnlabelEvent>, GhError> {
        let raw_events = self.uncached_timeline(repo, pr_number).await?;
        self.verified_pr_unlabels(repo, raw_events).await
    }

    async fn verified_pr_unlabels(
        &self,
        repo: &str,
        raw_events: Vec<RawTimelineEvent>,
    ) -> Result<Vec<NeedsHumanUnlabelEvent>, GhError> {
        let matching: Vec<(String, String, DateTime<Utc>)> = raw_events
            .into_iter()
            .filter(|ev| ev.event.as_deref() == Some("unlabeled"))
            .filter_map(|ev| {
                let label = ev.label?.name;
                if !label.eq_ignore_ascii_case(NEEDS_HUMAN_LABEL) {
                    return None;
                }
                let actor = ev.actor?.login;
                let created_at = ev.created_at?;
                Some((label, actor, created_at))
            })
            .collect();

        let mut perm_cache: HashMap<String, bool> = HashMap::new();
        let unique_actors: HashSet<String> = matching.iter().map(|(_, a, _)| a.clone()).collect();
        for actor in unique_actors {
            let has_write = self.user_has_write_permission(repo, &actor).await?;
            perm_cache.insert(actor, has_write);
        }

        Ok(matching
            .into_iter()
            .map(|(label, actor_login, created_at)| {
                let actor_has_write_permission =
                    perm_cache.get(&actor_login).copied().unwrap_or(false);
                NeedsHumanUnlabelEvent {
                    label,
                    actor_login,
                    actor_has_write_permission,
                    created_at,
                }
            })
            .collect())
    }

    /// Checks whether `username` holds `write`, `maintain`, or `admin` permission on `repo`.
    pub async fn user_has_write_permission(
        &self,
        repo: &str,
        username: &str,
    ) -> Result<bool, GhError> {
        let encoded = url_encode_query_component(username);
        let endpoint = format!("/repos/{repo}/collaborators/{encoded}/permission");
        let resp = self
            .api_request_allowing_statuses("GET", &endpoint, None, false, &[403, 404])
            .await?;
        if resp.status_code == 403 || resp.status_code == 404 {
            return Ok(false);
        }
        let parsed: CollaboratorPermissionResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(matches!(
            parsed.permission.trim().to_ascii_lowercase().as_str(),
            "admin" | "maintain" | "write"
        ))
    }

    /// Derive ownership from the authenticated App, never from a caller-supplied ID.
    pub async fn upsert_check_run(
        &self,
        repo: &str,
        request: &CheckRunRequest<'_>,
    ) -> Result<CheckRunResult, GhError> {
        let GhAuth::AgentApp(provider) = &self.auth else {
            return Err(GhError::CheckRun("a GitHub App is required".into()));
        };
        let run = request
            .prepare(repo, &provider.redactor_snapshot())
            .map_err(GhError::CheckRun)?;
        let app = provider
            .resolve_app_info()
            .await
            .map_err(|e| GhError::CheckRun(self.redact(&e.to_string())))?;
        self.upsert_check_run_for_app(repo, app.id, &run).await
    }

    async fn find_check_run(
        &self,
        repo: &str,
        app_id: u64,
        run: &PreparedCheckRun,
    ) -> Result<Option<u64>, GhError> {
        let endpoint = format!(
            "/repos/{repo}/commits/{}/check-runs?per_page=100&filter=all&app_id={app_id}&check_name={}",
            run.head_sha,
            url_encode_query_component(&run.name)
        );
        let (runs, _) = self
            .get_paginated::<CheckRunsEnvelope<CheckRunIdentity>, _>(&endpoint, false, |page| {
                page.check_runs
            })
            .await?;
        Ok(runs
            .into_iter()
            .filter(|r| {
                r.name == run.name
                    && r.head_sha == run.head_sha
                    && r.app.as_ref().is_some_and(|a| a.id == app_id)
            })
            .map(|r| r.id)
            .max())
    }

    async fn write_check_run(
        &self,
        repo: &str,
        id: Option<u64>,
        payload: &serde_json::Value,
    ) -> Result<u64, GhError> {
        let (method, endpoint) = match id {
            Some(id) => ("PATCH", format!("/repos/{repo}/check-runs/{id}")),
            None => ("POST", format!("/repos/{repo}/check-runs")),
        };
        let response = self
            .request(
                method,
                &endpoint,
                Some(payload),
                false,
                RequestPolicy::CheckRunWrite,
            )
            .await?;
        if let Some(id) = id {
            return Ok(id);
        }
        serde_json::from_str::<GitHubId>(&response.body)
            .map(|created| created.id)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))
    }

    async fn upsert_check_run_for_app(
        &self,
        repo: &str,
        app_id: u64,
        run: &PreparedCheckRun,
    ) -> Result<CheckRunResult, GhError> {
        let mut id = self.find_check_run(repo, app_id, run).await?;
        let updated = id.is_some();
        let mut retries = 0;
        'reconcile: loop {
            let persisted = if let Some(id) = id
                && run.has_annotations()
            {
                let endpoint = format!("/repos/{repo}/check-runs/{id}/annotations?per_page=100");
                self.get_paginated_list::<CheckAnnotation>(&endpoint, false)
                    .await?
                    .0
            } else {
                Vec::new()
            };
            let plan = run.plan(id.map(|_| persisted.as_slice()));
            for payload in &plan.payloads {
                match self.write_check_run(repo, id, payload).await {
                    Ok(confirmed) => id = Some(confirmed),
                    Err(err) => {
                        if !err.is_ambiguous_write() || retries >= MAX_RATE_LIMIT_RETRIES {
                            return Err(err);
                        }
                        self.sleep(transient_backoff(retries)).await;
                        retries += 1;
                        if id.is_none() {
                            id = self.find_check_run(repo, app_id, run).await?;
                        }
                        continue 'reconcile;
                    }
                }
            }
            return Ok(CheckRunResult {
                check_run_id: id.expect("plan always writes at least one payload"),
                updated,
                annotations_count: plan.annotations_count,
            });
        }
    }

    /// Fetches Check Runs and optionally legacy Commit Statuses for a SHA or branch ref.
    pub async fn get_check_runs_info(
        &self,
        repo: &str,
        git_ref: &str,
        include_commit_statuses: bool,
    ) -> Result<Vec<CheckRunInfo>, GhError> {
        self.get_check_runs_info_with_mode(repo, git_ref, include_commit_statuses, CiReadMode::Poll)
            .await
    }

    pub(crate) async fn get_check_runs_info_with_mode(
        &self,
        repo: &str,
        git_ref: &str,
        include_commit_statuses: bool,
        mode: CiReadMode,
    ) -> Result<Vec<CheckRunInfo>, GhError> {
        let encoded = url_encode_query_component(git_ref);
        let mut checks: Vec<_> = self
            .get_pr_checks_with_mode(repo, &encoded, mode)
            .await?
            .into_iter()
            .map(GhCheckRun::into_check_run_info)
            .collect();
        if !include_commit_statuses {
            return Ok(checks);
        }

        // Serialize probes only within a repo. The Check Runs request above already
        // refreshed the App token if needed; missing advertised grants aren't a denial.
        let denial = self
            .status_denials
            .lock()
            .expect("status denials mutex poisoned")
            .entry(repo.to_ascii_lowercase())
            .or_default()
            .clone();
        let mut denied_generation = denial.lock().await;
        let generation = match &self.auth {
            GhAuth::StaticToken(_) => 0,
            GhAuth::AgentApp(provider) => provider.token_generation().await,
        };
        if mode == CiReadMode::Poll && *denied_generation == Some(generation) {
            return Ok(checks);
        }

        let endpoint = format!("/repos/{repo}/commits/{encoded}/status?per_page=100");
        let mut expected = 0;
        match self
            .get_paginated::<CombinedCommitStatus, _>(&endpoint, mode == CiReadMode::Poll, |env| {
                expected = expected.max(env.total_count.unwrap_or_default());
                env.statuses
            })
            .await
        {
            Ok((statuses, _)) => {
                if statuses.len() < expected {
                    return Err(GhError::Pagination(
                        "Incomplete Commit Status response".into(),
                    ));
                }
                *denied_generation = None;
                checks.extend(
                    statuses
                        .into_iter()
                        .map(GhCommitStatus::into_check_run_info),
                );
            }
            Err(GhError::ApiStatus {
                status_code: 403,
                message,
            }) if is_missing_statuses_access(&message) => {
                // Never attribute an in-flight denial to a later token renewal.
                *denied_generation = Some(generation);
                self.warn_statuses_permission_missing(repo);
                if mode == CiReadMode::RequireComplete {
                    return Err(GhError::ApiStatus {
                        status_code: 403,
                        message,
                    });
                }
            }
            Err(err) => return Err(err),
        }
        Ok(checks)
    }

    fn warn_statuses_permission_missing(&self, repo: &str) {
        if let Some((sink, corr)) = &self.telemetry {
            self.statuses_warning.call_once(|| {
                let mut corr = corr.clone();
                corr.repo = repo.to_string();
                let mut fields = serde_json::Map::new();
                fields.insert("actor".into(), corr.agent.clone().into());
                fields.insert("fallback".into(), "check_runs_only".into());
                sink.emit(LogRecord::new(
                    LogLevel::Warn,
                    events::CI_STATUSES_PERMISSION_MISSING,
                    &corr,
                    Utc::now(),
                    fields,
                ));
            });
        }
    }

    /// Fetches failed workflow run logs via `gh run view <run_id> --repo <repo> --log-failed`.
    pub async fn get_failed_run_logs(&self, repo: &str, run_id: u64) -> Result<String, GhError> {
        let args = vec![
            "run".to_string(),
            "view".to_string(),
            run_id.to_string(),
            "--repo".to_string(),
            repo.to_string(),
            "--log-failed".to_string(),
        ];
        let output = self.run_raw(&args, None).await?;
        if !output.success() {
            return Err(GhError::CommandFailed {
                exit_code: output.status_code,
                message: self.redact(output.stderr.trim()),
            });
        }
        Ok(self.redact(&output.stdout))
    }

    /// Fetches the authoritative 1-based Actions workflow `run_attempt` count via
    /// `GET /repos/{repo}/actions/runs/{run_id}` (uncached so post-rerun attempts are never stale).
    pub async fn get_workflow_run_attempt(&self, repo: &str, run_id: u64) -> Result<u32, GhError> {
        let endpoint = format!("/repos/{repo}/actions/runs/{run_id}");
        let resp = self.api_request("GET", &endpoint, None, false).await?;
        let parsed: WorkflowRunAttemptResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        match parsed.run_attempt {
            Some(attempt) if attempt >= 1 => Ok(attempt),
            _ => Err(GhError::Json(self.redact(&format!(
                "workflow run {run_id} response missing positive run_attempt"
            )))),
        }
    }

    /// Re-runs failed jobs in a workflow run via `gh run rerun <run_id> --repo <repo> --failed`.
    pub async fn rerun_failed_workflow(&self, repo: &str, run_id: u64) -> Result<(), GhError> {
        let args = vec![
            "run".to_string(),
            "rerun".to_string(),
            run_id.to_string(),
            "--repo".to_string(),
            repo.to_string(),
            "--failed".to_string(),
        ];
        let output = self.run_raw(&args, None).await?;
        if !output.success() {
            return Err(GhError::CommandFailed {
                exit_code: output.status_code,
                message: self.redact(output.stderr.trim()),
            });
        }
        Ok(())
    }

    /// Merges a pull request via `PUT /repos/{owner}/{repo}/pulls/{pr}/merge` pinned to
    /// `expected_head_sha`. Completion independently verifies GitHub's merge and cleans up.
    pub async fn merge_pull_request(
        &self,
        repo: &str,
        pr_number: u64,
        strategy: MergeStrategy,
        expected_head_sha: &str,
    ) -> Result<MergePullRequestResult, GhError> {
        let merge_method = match strategy {
            MergeStrategy::Squash => "squash",
            MergeStrategy::Merge => "merge",
            MergeStrategy::Rebase => "rebase",
        };
        let endpoint = format!("/repos/{repo}/pulls/{pr_number}/merge");
        let payload = serde_json::json!({
            "merge_method": merge_method,
            "sha": expected_head_sha,
        });
        let resp = self
            .request(
                "PUT",
                &endpoint,
                Some(&payload),
                false,
                RequestPolicy::SingleAttempt,
            )
            .await?;
        let parsed: MergePrResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        if !parsed.merged {
            return Err(GhError::ApiStatus {
                status_code: resp.status_code,
                message: self.redact(&format!(
                    "pull request merge did not complete: {}",
                    parsed.message
                )),
            });
        }
        if parsed.sha.trim().is_empty() {
            return Err(GhError::Json("missing SHA in merge response".into()));
        }

        Ok(MergePullRequestResult {
            merge_commit_sha: parsed.sha,
        })
    }

    /// Explicitly closes a GitHub issue as `completed` via `PATCH /repos/{owner}/{repo}/issues/{n}`.
    pub async fn close_issue(&self, repo: &str, issue_number: u64) -> Result<(), GhError> {
        self.close_issue_with_reason(repo, issue_number, "completed")
            .await
    }

    pub(crate) async fn close_issue_with_reason(
        &self,
        repo: &str,
        issue_number: u64,
        reason: &str,
    ) -> Result<(), GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}");
        let payload = serde_json::json!({
            "state": "closed",
            "state_reason": reason,
        });
        let policy = if reason == "completed" {
            RequestPolicy::SingleAttempt
        } else {
            RequestPolicy::Standard {
                allowed_statuses: &[],
            }
        };
        self.request("PATCH", &endpoint, Some(&payload), false, policy)
            .await?;
        Ok(())
    }

    /// Creates a new GitHub issue via `POST /repos/{owner}/{repo}/issues` with redacted content.
    pub async fn create_issue(
        &self,
        repo: &str,
        title: &str,
        body_markdown: &str,
        labels: &[String],
        assignees: &[String],
    ) -> Result<CreatedIssue, GhError> {
        self.create_issue_with_options(
            repo,
            title,
            body_markdown,
            labels,
            IssueCreation {
                assignees,
                retry_server_errors: true,
                ..Default::default()
            },
        )
        .await
    }

    pub(crate) async fn create_issue_with_options(
        &self,
        repo: &str,
        title: &str,
        body_markdown: &str,
        labels: &[String],
        creation: IssueCreation<'_>,
    ) -> Result<CreatedIssue, GhError> {
        let endpoint = format!("/repos/{repo}/issues");
        let mut obj = serde_json::Map::new();
        obj.insert("title".to_string(), serde_json::json!(self.redact(title)));
        obj.insert(
            "body".to_string(),
            serde_json::json!(self.redact(body_markdown)),
        );
        if !labels.is_empty() {
            obj.insert("labels".to_string(), serde_json::json!(labels));
        }
        if !creation.assignees.is_empty() {
            obj.insert(
                "assignees".to_string(),
                serde_json::json!(creation.assignees),
            );
        }
        if let Some(name) = creation.issue_type {
            obj.insert("type".into(), serde_json::json!(name));
        }
        let payload = serde_json::Value::Object(obj);
        // A lost response may already have created the issue. Reconcile by
        // discovery on the next run rather than blindly replaying a POST.
        let policy = if creation.retry_server_errors {
            RequestPolicy::Standard {
                allowed_statuses: &[],
            }
        } else {
            RequestPolicy::AppendOnly
        };
        let resp = self
            .request("POST", &endpoint, Some(&payload), false, policy)
            .await?;
        let parsed: CreatedIssueResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(CreatedIssue {
            number: parsed.number,
            database_id: parsed.id,
            url: parsed.html_url,
        })
    }

    /// Checks whether GitHub Issues is enabled on `repo` (`GET /repos/{owner}/{repo}`).
    pub async fn verify_repo_issues_enabled(&self, repo: &str) -> Result<bool, GhError> {
        let endpoint = format!("/repos/{repo}");
        let resp = self.api_request("GET", &endpoint, None, false).await?;
        let parsed: RepoInfoResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(parsed.has_issues.unwrap_or(true))
    }

    /// Lists all label names defined on `repo` following `Link` `rel="next"` pagination.
    pub async fn list_labels(&self, repo: &str) -> Result<Vec<String>, GhError> {
        let endpoint = format!("/repos/{repo}/labels?per_page=100");
        let (labels, _) = self.get_paginated_list::<GhLabel>(&endpoint, false).await?;
        Ok(labels.into_iter().map(|l| l.name).collect())
    }

    /// Creates a repository label via `POST /repos/{owner}/{repo}/labels`.
    pub async fn create_label(
        &self,
        repo: &str,
        name: &str,
        color: &str,
        description: &str,
    ) -> Result<(), GhError> {
        let endpoint = format!("/repos/{repo}/labels");
        let payload = serde_json::json!({
            "name": name,
            "color": color,
            "description": description,
        });
        let _ = self
            .api_request("POST", &endpoint, Some(&payload), false)
            .await?;
        Ok(())
    }

    /// Checks whether `issue_number` is currently pinned on `repo` via GraphQL.
    pub async fn is_issue_pinned(&self, repo: &str, issue_number: u64) -> Result<bool, GhError> {
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| GhError::Json(format!("invalid repo '{repo}', expected owner/name")))?;
        let query = "
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    issue(number: $number) {
      isPinned
    }
  }
}
";
        let payload = serde_json::json!({
            "query": query,
            "variables": {
                "owner": owner,
                "name": name,
                "number": issue_number,
            }
        });
        let resp = self
            .api_request("POST", "/graphql", Some(&payload), false)
            .await?;
        let parsed: GraphqlIssuePinResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(parsed
            .data
            .and_then(|d| d.repository)
            .and_then(|r| r.issue)
            .is_some_and(|i| i.is_pinned))
    }

    /// Pins an issue in `repo` via `gh issue pin <number> --repo <repo>`.
    pub async fn pin_issue(&self, repo: &str, issue_number: u64) -> Result<(), GhError> {
        let args = vec![
            "issue".to_string(),
            "pin".to_string(),
            issue_number.to_string(),
            "--repo".to_string(),
            repo.to_string(),
        ];
        let output = self.run_raw(&args, None).await?;
        if !output.success() {
            return Err(GhError::CommandFailed {
                exit_code: output.status_code,
                message: self.redact(output.stderr.trim()),
            });
        }
        Ok(())
    }
}

fn diff_side_str(side: DiffSide) -> &'static str {
    match side {
        DiffSide::Right => "RIGHT",
        DiffSide::Left => "LEFT",
    }
}

fn parse_author_association(raw: Option<&str>) -> AuthorAssociation {
    match raw.map_or("", str::trim).to_ascii_uppercase().as_str() {
        "OWNER" => AuthorAssociation::Owner,
        "MEMBER" => AuthorAssociation::Member,
        "COLLABORATOR" => AuthorAssociation::Collaborator,
        "CONTRIBUTOR" => AuthorAssociation::Contributor,
        "FIRST_TIME_CONTRIBUTOR" => AuthorAssociation::FirstTimeContributor,
        "FIRST_TIMER" => AuthorAssociation::FirstTimer,
        "MANNEQUIN" => AuthorAssociation::Mannequin,
        _ => AuthorAssociation::None,
    }
}

fn extract_actions_run_id(details_url: &str) -> Option<u64> {
    let after = details_url.split("/actions/runs/").nth(1)?;
    let digits = after.split(['/', '?', '#']).next()?;
    digits.parse::<u64>().ok()
}

pub(crate) fn url_encode_query_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Returns one complete local connection or fallback reason per PR, in input order.
/// A missing batch permits fallback; a query error stops all remaining batches.
pub(crate) async fn read_closing_issues<E, F>(
    repo: &str,
    numbers: &[u64],
    query: impl Fn(serde_json::Value) -> F,
) -> Result<Vec<Result<Vec<u64>, &'static str>>, E>
where
    F: Future<Output = Result<Option<GraphqlResponse>, E>>,
{
    let Some((owner, name)) = repo.split_once('/') else {
        return Ok(vec![Err("request_failed"); numbers.len()]);
    };
    let mut results = Vec::with_capacity(numbers.len());
    for chunk in numbers.chunks(CLOSING_ISSUES_BATCH_SIZE) {
        let mut fields = String::new();
        for number in chunk {
            let _ = writeln!(
                fields,
                "pr{number}: pullRequest(number: {number}) {{ {CLOSING_ISSUES_FIELD} }}"
            );
        }
        let Some(batch) = query(serde_json::json!({
            "query": format!("query($owner: String!, $name: String!) {{
                repository(owner: $owner, name: $name) {{ {fields} }}
            }}"),
            "variables": { "owner": owner, "name": name }
        }))
        .await?
        else {
            results.extend(std::iter::repeat_n(Err("request_failed"), chunk.len()));
            continue;
        };
        for number in chunk {
            let alias = format!("pr{number}");
            // An error without a path cannot be isolated to a single PR.
            if batch
                .errors
                .iter()
                .any(|err| err.repository_alias().is_none_or(|a| a == alias))
            {
                results.push(Err("graphql_error"));
            } else {
                results.push(parse_closing_issues(
                    repo,
                    &batch.data["repository"][&alias]["closingIssuesReferences"],
                ));
            }
        }
    }
    Ok(results)
}

fn parse_closing_issues(
    repo: &str,
    connection: &serde_json::Value,
) -> Result<Vec<u64>, &'static str> {
    let nodes = connection["nodes"].as_array().ok_or("unavailable")?;
    if connection["pageInfo"]["hasNextPage"] != false
        || connection["totalCount"] != nodes.len()
        || nodes.len() > 100
    {
        return Err("incomplete");
    }
    let mut local = BTreeSet::new();
    for node in nodes {
        let number = node["number"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or("invalid_node")?;
        let full_name = node["repository"]["nameWithOwner"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("invalid_node")?;
        if full_name.eq_ignore_ascii_case(repo) {
            local.insert(number);
        }
    }
    Ok(local.into_iter().collect())
}

fn parse_repo_owner_type(raw: &str) -> Option<RepoOwnerType> {
    match raw.trim() {
        s if s.eq_ignore_ascii_case("Organization") => Some(RepoOwnerType::Organization),
        s if s.eq_ignore_ascii_case("User") => Some(RepoOwnerType::User),
        _ => None,
    }
}

fn is_draft_creation_unsupported(status: u16, body: &str) -> bool {
    let matches_plan = match status {
        403 => |message: &str| is_github_plan_upgrade_message(&message.to_ascii_lowercase()),
        422 => is_draft_plan_error,
        _ => return false,
    };
    api_error_matches(body, matches_plan)
}

fn is_existing_sub_issue(message: &str) -> bool {
    let message = message
        .to_ascii_lowercase()
        .replace("sub-issue", "sub issue");
    message.contains("duplicate sub issue")
        || message.contains("already a sub issue of this parent")
        || message.contains("already a sub issue of this issue")
        || message.contains("already attached to this parent")
        || message.contains("already has this sub issue")
}

fn api_error_matches(body: &str, matches: fn(&str) -> bool) -> bool {
    let Ok(error) = serde_json::from_str::<serde_json::Value>(body) else {
        return matches(body);
    };
    error["message"].as_str().is_some_and(matches)
        || error["errors"].as_array().is_some_and(|errors| {
            errors.iter().any(|e| {
                e.as_str()
                    .or_else(|| e["message"].as_str())
                    .is_some_and(matches)
            })
        })
}

fn is_draft_plan_error(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    if is_github_plan_upgrade_message(&message) {
        return true;
    }
    (message.contains("draft pull request")
        || message.contains("draft pr")
        || message.contains("drafts")
        || message.contains("to draft"))
        && [
            "not supported",
            "unsupported",
            "does not support",
            "doesn't support",
            "not available",
            "unavailable",
            "not enabled",
            "upgrade your plan",
            "require github pro",
            "requires github pro",
            "require github team",
            "requires github team",
        ]
        .iter()
        .any(|s| message.contains(s))
}

fn is_draft_target_state(error: &GraphqlErrorItem, draft: bool) -> bool {
    if !matches!(error.error_type.as_deref(), None | Some("UNPROCESSABLE")) {
        return false;
    }
    let message = error.message.to_ascii_lowercase();
    if draft {
        message.contains("already a draft")
            || message.contains("already draft")
            || message.contains("already in draft")
    } else {
        message.contains("not a draft")
            || message.contains("not in draft")
            || message.contains("already ready for review")
            || message.contains("already marked as ready for review")
    }
}

fn is_blocked_by_capability_error(errors: &[GraphqlErrorItem]) -> bool {
    !errors.is_empty()
        && errors.iter().all(|err| {
            let msg_lower = err.message.to_ascii_lowercase();
            let mentions_blocked_by = msg_lower.contains("blockedby")
                || msg_lower.contains("blocked_by")
                || msg_lower.contains("blocked by");
            let path_mentions_blocked_by = err.path.iter().any(|seg| {
                seg.as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("blockedBy"))
            });
            if !(path_mentions_blocked_by || mentions_blocked_by) {
                return false;
            }

            let err_type = err.error_type.as_deref();
            if err_type.is_some_and(|t| t.eq_ignore_ascii_case("undefinedField")) {
                return true;
            }

            let is_non_capability_type = err_type.is_some_and(|t| {
                t.eq_ignore_ascii_case("INTERNAL")
                    || t.eq_ignore_ascii_case("SERVICE_UNAVAILABLE")
                    || t.eq_ignore_ascii_case("RATE_LIMITED")
                    || t.eq_ignore_ascii_case("TIMEOUT")
                    || t.eq_ignore_ascii_case("FORBIDDEN")
                    || t.eq_ignore_ascii_case("UNAUTHORIZED")
                    || t.eq_ignore_ascii_case("NOT_FOUND")
                    || t.eq_ignore_ascii_case("INSUFFICIENT_SCOPES")
            });
            if is_non_capability_type {
                return false;
            }

            [
                "doesn't exist",
                "does not exist",
                "cannot query field",
                "unknown field",
                "not supported",
                "unsupported",
                "not implemented",
                "not enabled",
            ]
            .iter()
            .any(|needle| msg_lower.contains(needle))
        })
}

#[cfg(test)]
mod tests {
    mod capacity;
    mod delivery;
    mod dismissal;
    mod ejection;
    mod pending;
    mod runner_lease;

    use super::*;
    use std::collections::VecDeque;

    struct MockCall {
        args: Vec<String>,
        env_removals: Vec<String>,
        input_body: Option<String>,
    }

    struct MockGhExecutor {
        responses: Mutex<VecDeque<GhCommandOutput>>,
        calls: Mutex<Vec<MockCall>>,
    }

    impl MockGhExecutor {
        fn new(responses: Vec<GhCommandOutput>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn status_requests(&self) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call.args[4].ends_with("/status?per_page=100"))
                .count()
        }
    }

    impl GhExecutor for MockGhExecutor {
        fn exec(
            &self,
            args: &[String],
            _cwd: Option<&Path>,
            _env_overrides: &[(String, String)],
            env_removals: &[String],
        ) -> impl std::future::Future<Output = Result<GhCommandOutput, GhError>> + Send {
            let input_body = args
                .windows(2)
                .find(|pair| pair[0] == "--input")
                .and_then(|pair| std::fs::read_to_string(&pair[1]).ok());
            self.calls.lock().unwrap().push(MockCall {
                args: args.to_vec(),
                env_removals: env_removals.to_vec(),
                input_body,
            });
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("mock response queued");
            std::future::ready(Ok(next))
        }
    }

    #[tokio::test]
    async fn observation_ready_never_retries_an_ambiguous_write() {
        use fabrica_core::agent::ObservationPort;
        let client = check_client(vec![GhCommandOutput {
            status_code: 1,
            stdout: "HTTP/2.0 503 Service Unavailable\r\n\r\n{}".into(),
            stderr: String::new(),
        }]);
        assert!(client.promote("PR_2").await.is_err());
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let payload: serde_json::Value =
            serde_json::from_str(calls[0].input_body.as_ref().unwrap()).unwrap();
        assert_eq!(payload["variables"], serde_json::json!({"id": "PR_2"}));
        assert!(
            payload["query"]
                .as_str()
                .unwrap()
                .contains("markPullRequestReadyForReview")
        );
    }

    #[tokio::test]
    async fn observation_stops_before_dispatch_after_runner_lease_loss() {
        use fabrica_core::agent::ObservationPort;

        let lost = Arc::new(AtomicBool::new(false));
        let client =
            check_client(vec![http_200_with_headers("", "[]")]).with_lease_fence(lost.clone());
        lost.store(true, Ordering::Release);

        let error = client.open_page("example/demo", 1).await.unwrap_err();
        assert!(error.to_string().contains("runner lease ownership lost"));
        assert!(client.executor.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn observation_rejects_truncated_ci_without_a_next_link() {
        use fabrica_core::agent::ObservationPort;

        let client = check_client(vec![
            http_200_with_headers("", r#"{"total_count":1,"check_runs":[]}"#),
            http_200_with_headers("", r#"{"total_count":1,"statuses":[]}"#),
        ]);
        for kind in [CiCheckKind::CheckRun, CiCheckKind::CommitStatus] {
            assert!(
                client
                    .checks("example/demo", "abc", kind, CiReadMode::Poll)
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn observation_reuses_poll_etags_and_respects_shared_throttling_without_retry() {
        use fabrica_core::agent::ObservationPort;
        let client = GhClient::with_executor(
            MockGhExecutor::new(vec![
                http_200_with_headers(
                    "X-RateLimit-Remaining: 100\r\nETag: \"ci\"\r\n",
                    r#"{"check_runs":[]}"#,
                ),
                GhCommandOutput {
                    status_code: 0,
                    stdout: "HTTP/2.0 304 Not Modified\r\nX-RateLimit-Remaining: 99\r\n\r\n".into(),
                    stderr: String::new(),
                },
                GhCommandOutput {
                    status_code: 1,
                    stdout: "HTTP/2.0 429 Too Many Requests\r\nRetry-After: 600\r\n\r\n{}".into(),
                    stderr: String::new(),
                },
            ]),
            None,
            SecretRedactor::default(),
        )
        .without_sleep();
        let repo = "example/demo";
        assert!(!client.retry_after().is_zero());
        client
            .get_check_runs_info(repo, "abc", false)
            .await
            .unwrap();
        assert_eq!(
            client
                .checks(repo, "abc", CiCheckKind::CheckRun, CiReadMode::Poll)
                .await
                .unwrap(),
            Vec::<CheckRunInfo>::new()
        );
        assert!(client.open_page(repo, 2).await.is_err());
        assert!(client.retry_after() > Duration::from_secs(590));
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(
            calls[1]
                .args
                .iter()
                .any(|arg| arg == "If-None-Match: \"ci\"")
        );
        assert!(calls[2].args[4].ends_with("&page=2"));
        assert!(calls.iter().all(|call| call.args[3] == "GET"));
    }

    #[tokio::test]
    async fn diagnostic_comment_id_comes_only_from_the_successful_post() {
        use crate::agent_adapter::GitHubAgentAdapter;
        use fabrica_core::agent::GitHubAgentPort;

        for (body, expected) in [
            (r#"{"id":9876543210,"user":{"id":42}}"#, Some(9_876_543_210)),
            (r#"{"user":{"id":42}}"#, None),
            (r#"{"id":0}"#, None),
            (r#"{"id":"invalid"}"#, None),
            ("", None),
        ] {
            let mock = MockGhExecutor::new(vec![GhCommandOutput {
                status_code: 0,
                stdout: format!("HTTP/2.0 201 Created\r\n\r\n{body}"),
                stderr: String::new(),
            }]);
            let mut redactor = SecretRedactor::new();
            redactor.register_str("synthetic-private-value");
            let client = Arc::new(GhClient::with_executor(mock, None, redactor));
            let adapter = GitHubAgentAdapter::new(client.clone());
            let id = adapter
                .comment_issue_with_id("example/repo", 45, "detail: synthetic-private-value")
                .await
                .unwrap();
            assert_eq!(id.map(std::num::NonZeroU64::get), expected);
            let calls = client.executor_for_test().calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert!(calls[0].args.iter().any(|a| a == "POST"));
            assert!(
                calls[0]
                    .args
                    .iter()
                    .any(|a| a == "/repos/example/repo/issues/45/comments")
            );
            assert!(
                calls[0]
                    .input_body
                    .as_ref()
                    .unwrap()
                    .contains("detail: [REDACTED]")
            );
        }
    }

    #[test]
    fn gh_env_strips_copilot_credentials_and_sets_gh_token() {
        let inherited = vec![
            "PATH".to_string(),
            "COPILOT_GITHUB_TOKEN".to_string(),
            "COPILOT_PROVIDER_API_KEY".to_string(),
            "COPILOT_PROVIDER_BEARER_TOKEN".to_string(),
        ];
        let token = SecretString::new("ghs_synthetic_agent_token_0001");
        let (overrides, removals) = build_gh_subprocess_env(Some(&token), &inherited);

        assert!(overrides.contains(&(
            "GH_TOKEN".to_string(),
            "ghs_synthetic_agent_token_0001".to_string()
        )));
        assert!(removals.contains(&"COPILOT_GITHUB_TOKEN".to_string()));
        assert!(removals.contains(&"COPILOT_PROVIDER_API_KEY".to_string()));
        assert!(removals.contains(&"COPILOT_PROVIDER_BEARER_TOKEN".to_string()));
    }

    #[tokio::test]
    async fn etag_caching_handles_304_not_modified_and_exposes_server_date() {
        let first_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\n\
Date: Thu, 10 Dec 2026 21:00:00 GMT\r\n\
ETag: W/\"v1\"\r\n\
X-RateLimit-Remaining: 4999\r\n\
\r\n\
[{\"number\":1,\"title\":\"Backlog\",\"state\":\"open\",\"labels\":[{\"name\":\"fabrica:backlog\"}],\"assignees\":[]}]"
                .to_string(),
            stderr: String::new(),
        };
        let second_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 304 Not Modified\r\n\
Date: Thu, 10 Dec 2026 21:01:00 GMT\r\n\
ETag: W/\"v1\"\r\n\
X-RateLimit-Remaining: 4999\r\n\
\r\n"
                .to_string(),
            stderr: String::new(),
        };

        let mock = MockGhExecutor::new(vec![first_resp, second_resp]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let (issues1, resp1) = client
            .list_open_issues_by_label("example-org/example-repo", "fabrica:backlog")
            .await
            .unwrap();
        assert_eq!(issues1.len(), 1);
        assert_eq!(issues1[0].number, 1);
        assert!(!resp1.from_cache);
        assert_eq!(
            resp1.server_date.unwrap().to_rfc3339(),
            "2026-12-10T21:00:00+00:00"
        );

        let (issues2, resp2) = client
            .list_open_issues_by_label("example-org/example-repo", "fabrica:backlog")
            .await
            .unwrap();
        assert_eq!(issues2.len(), 1);
        assert_eq!(issues2[0].number, 1);
        assert!(resp2.from_cache);
        assert_eq!(resp2.status_code, 304);
        assert_eq!(
            resp2.server_date.unwrap().to_rfc3339(),
            "2026-12-10T21:01:00+00:00"
        );

        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(
            calls[1]
                .args
                .contains(&"If-None-Match: W/\"v1\"".to_string())
        );
        assert!(
            calls[0]
                .env_removals
                .contains(&"COPILOT_GITHUB_TOKEN".to_string())
        );
    }

    #[tokio::test]
    async fn retries_on_429_rate_limit_and_succeeds() {
        let rate_limited = GhCommandOutput {
            status_code: 1,
            stdout: "HTTP/2.0 429 Too Many Requests\r\n\
Date: Thu, 10 Dec 2026 21:05:00 GMT\r\n\
Retry-After: 1\r\n\
X-RateLimit-Remaining: 0\r\n\
\r\n\
{\"message\":\"secondary rate limit\"}"
                .to_string(),
            stderr: "gh: HTTP 429".to_string(),
        };
        let ok_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\n\
Date: Thu, 10 Dec 2026 21:05:02 GMT\r\n\
X-RateLimit-Remaining: 4990\r\n\
\r\n\
{\"login\":\"agent-alpha\",\"type\":\"User\"}"
                .to_string(),
            stderr: String::new(),
        };

        let mock = MockGhExecutor::new(vec![rate_limited, ok_resp]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let (actor, server_date) = client.whoami().await.unwrap();
        assert_eq!(actor.login, "agent-alpha");
        assert!(!actor.is_bot);
        assert!(server_date.is_some());
        assert_eq!(client.executor.calls.lock().unwrap().len(), 2);
    }

    fn forbidden_response(headers: &str, body: &str) -> GhCommandOutput {
        GhCommandOutput {
            status_code: 1,
            stdout: format!("HTTP/2.0 403 Forbidden\r\n{headers}\r\n{body}"),
            stderr: String::new(),
        }
    }

    fn message_only_limits() -> [GhCommandOutput; 3] {
        [
            r#"{"message":"API rate limit exceeded"}"#,
            r#"{"message":"API Rate Limit Exceeded for installation ID 12345."}"#,
            r#"{"message":"You have exceeded a secondary rate limit. Please wait."}"#,
        ]
        .map(|body| {
            forbidden_response(
                "Date: Thu, 10 Dec 2026 21:00:00 GMT\r\n\
                 X-RateLimit-Remaining: 4990\r\n\
                 X-RateLimit-Reset: 1796940000\r\n",
                body,
            )
        })
    }

    #[tokio::test(start_paused = true)]
    async fn message_only_limits_wait_at_least_the_minimum_429_backoff() {
        for limited in message_only_limits() {
            let mock = MockGhExecutor::new(vec![
                limited,
                http_200_with_headers("", r#"{"login":"agent-alpha","type":"User"}"#),
            ]);
            let client = GhClient::with_executor(mock, None, SecretRedactor::new());
            let start = tokio::time::Instant::now();
            assert_eq!(client.whoami().await.unwrap().0.login, "agent-alpha");
            let elapsed = start.elapsed();
            assert!(
                (Duration::from_millis(250)..=Duration::from_millis(500)).contains(&elapsed),
                "unexpected first retry delay: {elapsed:?}"
            );
            assert_eq!(client.executor.calls.lock().unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn message_only_limits_retry_with_positive_remaining_quota() {
        for limited in message_only_limits() {
            let client = check_client(vec![limited.clone(), http_200_with_headers("", "{}")]);
            assert!(matches!(
                client
                    .request_pr_reviewers("example/demo", 42, "owner")
                    .await,
                Ok(ReviewRequestOutcome::Requested)
            ));

            let client = check_client(vec![
                limited.clone(),
                http_200_with_headers("", r#"{"permission":"write"}"#),
            ]);
            assert!(
                client
                    .user_has_write_permission("example/demo", "owner")
                    .await
                    .unwrap()
            );

            let client = check_client(vec![
                http_200_with_headers("", r#"{"check_runs":[]}"#),
                limited,
                http_200_with_headers(
                    "",
                    r#"{"statuses":[{"id":2,"context":"lint","state":"failure"}]}"#,
                ),
            ]);
            let checks = client
                .get_check_runs_info("example/demo", "main", true)
                .await
                .unwrap();
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].kind, CiCheckKind::CommitStatus);
            assert_eq!(checks[0].conclusion.as_deref(), Some("failure"));
        }
    }

    #[tokio::test]
    async fn message_only_limits_exhaust_as_429_before_permission_handling() {
        for limited in message_only_limits() {
            let attempts = vec![limited; MAX_RATE_LIMIT_RETRIES as usize + 1];
            let reviewers = check_client(attempts.clone());
            let permission = check_client(attempts.clone());
            let user = check_client(attempts.clone());
            let mut responses = vec![http_200_with_headers("", r#"{"check_runs":[]}"#)];
            responses.extend(attempts);
            let statuses = check_client(responses);

            for err in [
                reviewers
                    .request_pr_reviewers("example/demo", 42, "owner")
                    .await
                    .unwrap_err(),
                permission
                    .user_has_write_permission("example/demo", "owner")
                    .await
                    .unwrap_err(),
                statuses
                    .get_check_runs_info("example/demo", "main", true)
                    .await
                    .unwrap_err(),
                user.whoami().await.unwrap_err(),
            ] {
                assert!(matches!(
                    err,
                    GhError::ApiStatus {
                        status_code: 429,
                        ..
                    }
                ));
            }
            for client in [reviewers, permission, statuses, user] {
                assert!(client.executor.responses.lock().unwrap().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn unrelated_or_malformed_messages_preserve_forbidden_status() {
        for body in [
            r#"{"message":"API rate limit exceeded""#,
            r#"{"message":"Forbidden","detail":"API rate limit exceeded"}"#,
            r#"{"message":{"message":"API rate limit exceeded"}}"#,
            r#"{"message":"API rate limit information is unavailable"}"#,
            r#"{"message":"Resource not accessible by integration"}"#,
        ] {
            let client = check_client(vec![forbidden_response(
                "X-RateLimit-Remaining: 4990\r\n",
                body,
            )]);
            assert!(matches!(
                client.whoami().await,
                Err(GhError::ApiStatus { status_code: 403, message }) if message == body
            ));
        }
    }

    #[tokio::test]
    async fn review_request_distinguishes_rejection_from_exhausted_rate_limit() {
        let client = check_client(vec![forbidden_response("", "{}")]);
        assert!(matches!(
            client
                .request_pr_reviewers("example/demo", 42, "owner")
                .await,
            Ok(ReviewRequestOutcome::Rejected { status_code: 403 })
        ));

        for limited in [
            forbidden_response("X-RateLimit-Remaining: 0\r\n", "{}"),
            forbidden_response(
                "",
                r#"{"message":"You have triggered an ABUSE Detection mechanism."}"#,
            ),
        ] {
            let client = check_client(vec![limited; MAX_RATE_LIMIT_RETRIES as usize + 1]);
            assert!(matches!(
                client
                    .request_pr_reviewers("example/demo", 42, "owner")
                    .await,
                Err(GhError::ApiStatus {
                    status_code: 429,
                    ..
                })
            ));
            assert!(client.executor.responses.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn write_permission_distinguishes_denial_from_exhausted_rate_limit() {
        let client = check_client(vec![forbidden_response("", "{}")]);
        assert!(matches!(
            client
                .user_has_write_permission("example/demo", "owner")
                .await,
            Ok(false)
        ));

        let limited = forbidden_response("Retry-After: 1\r\n", "{}");
        let client = check_client(vec![limited; MAX_RATE_LIMIT_RETRIES as usize + 1]);
        assert!(matches!(
            client
                .user_has_write_permission("example/demo", "owner")
                .await,
            Err(GhError::ApiStatus {
                status_code: 429,
                ..
            })
        ));
        assert!(client.executor.responses.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn backlog_discovery_fails_on_zero_or_multiple_open_issues() {
        let zero_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:00:00 GMT\r\n\r\n[]".to_string(),
            stderr: String::new(),
        };
        let mock_zero = MockGhExecutor::new(vec![zero_resp]);
        let client_zero =
            GhClient::with_executor(mock_zero, None, SecretRedactor::new()).without_sleep();
        let err = client_zero
            .discover_backlog_issue("example-org/example-repo", None, "fabrica:backlog")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            GhError::BacklogDiscovery(BacklogDiscoveryError::NotFound { .. })
        ));

        let multi_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:00:00 GMT\r\n\r\n\
[{\"number\":1,\"title\":\"Backlog\",\"state\":\"open\",\"labels\":[],\"assignees\":[]},\
{\"number\":5,\"title\":\"Backlog 2\",\"state\":\"open\",\"labels\":[],\"assignees\":[]}]"
                .to_string(),
            stderr: String::new(),
        };
        let mock_multi = MockGhExecutor::new(vec![multi_resp]);
        let client_multi =
            GhClient::with_executor(mock_multi, None, SecretRedactor::new()).without_sleep();
        let err = client_multi
            .discover_backlog_issue("example-org/example-repo", None, "fabrica:backlog")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            GhError::BacklogDiscovery(BacklogDiscoveryError::Ambiguous { count: 2, .. })
        ));
    }

    #[tokio::test]
    async fn submit_pr_review_pins_commit_id_and_returns_422_outcome() {
        use fabrica_core::convergence::{ReviewInlineComment, ReviewSubmissionEvent};

        let ok_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:00:00 GMT\r\n\r\n{\"id\":1}"
                .to_string(),
            stderr: String::new(),
        };
        let err_422 = GhCommandOutput {
            status_code: 1,
            stdout: "HTTP/2.0 422 Unprocessable Entity\r\nDate: Thu, 10 Dec 2026 21:00:01 GMT\r\n\r\n{\"message\":\"Line could not be resolved\"}"
                .to_string(),
            stderr: String::new(),
        };
        let mock = MockGhExecutor::new(vec![ok_resp, err_422]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let req = ReviewSubmissionRequest {
            commit_id: "a".repeat(40),
            event: ReviewSubmissionEvent::RequestChanges,
            body: "Please fix".to_string(),
            comments: vec![ReviewInlineComment {
                path: "src/lib.rs".to_string(),
                line: 12,
                side: DiffSide::Right,
                start_line: None,
                start_side: None,
                body: "Fix this".to_string(),
            }],
        };

        let res1 = client
            .submit_pr_review("example-org/example-repo", 42, &req)
            .await
            .unwrap();
        assert_eq!(res1, ReviewSubmissionOutcome::Submitted { review_id: 1 });

        let res2 = client
            .submit_pr_review("example-org/example-repo", 42, &req)
            .await
            .unwrap();
        assert!(matches!(
            res2,
            ReviewSubmissionOutcome::UnprocessableEntity { .. }
        ));

        let calls = client.executor.calls.lock().unwrap();
        assert!(
            calls[0]
                .args
                .iter()
                .any(|a| a == "/repos/example-org/example-repo/pulls/42/reviews")
        );
    }

    #[tokio::test]
    async fn check_runs_extract_run_id_and_workflow_cli_wrappers_work() {
        let check_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:00:00 GMT\r\n\r\n\
{\"check_runs\":[{\"id\":99,\"name\":\"Rust CI\",\"status\":\"completed\",\"conclusion\":\"failure\",\
\"details_url\":\"https://github.com/example-org/example-repo/actions/runs/555123/job/99\"}]}"
                .to_string(),
            stderr: String::new(),
        };
        let log_resp = GhCommandOutput {
            status_code: 0,
            stdout: "test failed: assertion".to_string(),
            stderr: String::new(),
        };
        let rerun_resp = GhCommandOutput {
            status_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        };
        let mock = MockGhExecutor::new(vec![check_resp, log_resp, rerun_resp]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let checks = client
            .get_check_runs_info("example-org/example-repo", &"a".repeat(40), false)
            .await
            .unwrap();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].run_id, Some(555_123));

        let logs = client
            .get_failed_run_logs("example-org/example-repo", 555_123)
            .await
            .unwrap();
        assert!(logs.contains("assertion"));

        client
            .rerun_failed_workflow("example-org/example-repo", 555_123)
            .await
            .unwrap();

        let calls = client.executor.calls.lock().unwrap();
        assert!(calls[1].args.contains(&"--log-failed".to_string()));
        assert!(calls[2].args.contains(&"--failed".to_string()));
    }

    #[tokio::test]
    async fn workflow_run_attempt_reads_actions_endpoint_uncached_and_fails_closed() {
        // Realistic check-run payload from GitHub's `/commits/{sha}/check-runs` omits `run_attempt`.
        let check_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:00:00 GMT\r\n\r\n\
{\"check_runs\":[{\"id\":99,\"name\":\"Rust CI\",\"status\":\"completed\",\"conclusion\":\"failure\",\
\"details_url\":\"https://github.com/example-org/example-repo/actions/runs/555123/job/99\"}]}"
                .to_string(),
            stderr: String::new(),
        };
        let attempt_1_resp = GhCommandOutput {
            status_code: 0,
            stdout:
                "HTTP/2.0 200 OK\r\nETag: \"etag-1\"\r\nDate: Thu, 10 Dec 2026 21:00:01 GMT\r\n\r\n\
{\"id\":555123,\"run_attempt\":1}"
                    .to_string(),
            stderr: String::new(),
        };
        let attempt_2_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:00:05 GMT\r\n\r\n\
{\"id\":555123,\"run_attempt\":2}"
                .to_string(),
            stderr: String::new(),
        };
        let missing_attempt_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:00:06 GMT\r\n\r\n{\"id\":555123}"
                .to_string(),
            stderr: String::new(),
        };
        let zero_attempt_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:00:07 GMT\r\n\r\n\
{\"id\":555123,\"run_attempt\":0}"
                .to_string(),
            stderr: String::new(),
        };

        let mock = MockGhExecutor::new(vec![
            check_resp,
            attempt_1_resp,
            attempt_2_resp,
            missing_attempt_resp,
            zero_attempt_resp,
        ]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let checks = client
            .get_check_runs_info("example-org/example-repo", &"a".repeat(40), false)
            .await
            .unwrap();
        assert_eq!(checks[0].run_id, Some(555_123));
        assert_eq!(checks[0].run_attempt, 1);

        let a1 = client
            .get_workflow_run_attempt("example-org/example-repo", 555_123)
            .await
            .unwrap();
        assert_eq!(a1, 1);

        let a2 = client
            .get_workflow_run_attempt("example-org/example-repo", 555_123)
            .await
            .unwrap();
        assert_eq!(a2, 2);

        // Missing or zero `run_attempt` must fail closed instead of defaulting to 1.
        assert!(matches!(
            client
                .get_workflow_run_attempt("example-org/example-repo", 555_123)
                .await,
            Err(GhError::Json(_))
        ));
        assert!(matches!(
            client
                .get_workflow_run_attempt("example-org/example-repo", 555_123)
                .await,
            Err(GhError::Json(_))
        ));

        let calls = client.executor.calls.lock().unwrap();
        assert!(
            calls[1]
                .args
                .iter()
                .any(|a| a == "/repos/example-org/example-repo/actions/runs/555123")
        );
        // Second call must NOT send `If-None-Match` (must stay uncached).
        assert!(
            !calls[2]
                .args
                .iter()
                .any(|a| a.starts_with("If-None-Match:")),
            "get_workflow_run_attempt must stay uncached across reruns"
        );
    }

    #[tokio::test]
    async fn merge_pr_close_issue_and_create_issue_use_expected_endpoints() {
        let merge_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:30:00 GMT\r\n\r\n\
{\"sha\":\"9999999999999999999999999999999999999999\",\"merged\":true,\"message\":\"Pull Request successfully merged\"}"
                .to_string(),
            stderr: String::new(),
        };
        let close_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:30:02 GMT\r\n\r\n{\"number\":13,\"state\":\"closed\"}"
                .to_string(),
            stderr: String::new(),
        };
        let create_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 201 Created\r\nDate: Thu, 10 Dec 2026 21:30:03 GMT\r\n\r\n\
{\"number\":99,\"html_url\":\"https://github.com/example-org/example-repo/issues/99\"}"
                .to_string(),
            stderr: String::new(),
        };

        let mock = MockGhExecutor::new(vec![merge_resp, close_resp, create_resp]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let merged = client
            .merge_pull_request(
                "example-org/example-repo",
                42,
                MergeStrategy::Squash,
                &"a".repeat(40),
            )
            .await
            .unwrap();
        assert_eq!(merged.merge_commit_sha, "9".repeat(40));

        client
            .close_issue("example-org/example-repo", 13)
            .await
            .unwrap();

        let created = client
            .create_issue(
                "example-org/example-repo",
                "Follow-up convention update",
                "Update AGENTS.md",
                &["needs-triage".to_string()],
                &["alice".to_string()],
            )
            .await
            .unwrap();
        assert_eq!(created.number, 99);

        let calls = client.executor.calls.lock().unwrap();
        assert!(
            calls[0]
                .args
                .contains(&"/repos/example-org/example-repo/pulls/42/merge".to_string())
        );
        assert!(
            calls[1]
                .args
                .contains(&"/repos/example-org/example-repo/issues/13".to_string())
        );
        assert!(
            calls[2]
                .args
                .contains(&"/repos/example-org/example-repo/issues".to_string())
        );
    }

    fn pr_rejected(status: u16, message: &str) -> GhCommandOutput {
        GhCommandOutput {
            status_code: 1,
            stdout: format!("HTTP/2.0 {status} Error\r\n\r\n{{\"message\":\"{message}\"}}"),
            stderr: String::new(),
        }
    }

    #[tokio::test]
    async fn stage6_adapter_distinguishes_ambiguous_merge_from_policy_rejection() {
        use crate::agent_adapter::GitHubAgentAdapter;
        use fabrica_core::agent::{AgentPortError, GitHubAgentPort};

        let client = Arc::new(check_client(vec![
            pr_rejected(500, "server error"),
            GhCommandOutput {
                status_code: 0,
                stdout: "HTTP/2.0 200 OK\r\n\r\n{\"merged\":true}".into(),
                stderr: String::new(),
            },
            pr_rejected(405, "squash merges not allowed"),
        ]));
        let adapter = GitHubAgentAdapter::new(client.clone());
        let head = "a".repeat(40);
        let submit = || adapter.merge_pull_request("org/repo", 42, MergeStrategy::Squash, &head);
        assert!(
            matches!(submit().await, Err(AgentPortError::AmbiguousMerge(detail)) if detail.contains("HTTP 500"))
        );
        assert!(matches!(
            submit().await,
            Err(AgentPortError::AmbiguousMerge(_))
        ));
        assert!(
            matches!(submit().await, Err(AgentPortError::GitHub(detail)) if detail.contains("HTTP 405"))
        );
        assert_eq!(client.executor.calls.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn stage6_never_replays_ambiguous_merge_or_close_requests() {
        let client = check_client(vec![
            pr_rejected(503, "merge response lost"),
            pr_rejected(503, "close response lost"),
        ]);
        assert!(
            client
                .merge_pull_request("org/repo", 42, MergeStrategy::Squash, &"a".repeat(40))
                .await
                .is_err()
        );
        assert!(client.close_issue("org/repo", 13).await.is_err());
        assert_eq!(client.executor.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn delegated_followup_does_not_retry_an_ambiguous_issue_creation() {
        use crate::agent_adapter::GitHubAgentAdapter;
        use fabrica_core::agent::GitHubAgentPort;

        let client = Arc::new(check_client(vec![pr_rejected(502, "lost response")]));
        let adapter = GitHubAgentAdapter::new(client.clone());
        assert!(
            adapter
                .create_issue_once(
                    "example/demo",
                    "Follow-up",
                    "Evidence",
                    &["needs-triage".into()],
                    &["owner".into()]
                )
                .await
                .is_err()
        );
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let body = check_body(&calls[0]);
        assert_eq!(body["assignees"], serde_json::json!(["owner"]));
        assert_eq!(body["labels"], serde_json::json!(["needs-triage"]));
    }

    #[tokio::test]
    async fn decomposition_scans_all_issue_pages_and_never_replays_ambiguous_creates() {
        use crate::agent_adapter::GitHubAgentAdapter;
        use fabrica_core::agent::GitHubAgentPort;

        let client = Arc::new(check_client(vec![
            http_200_with_headers(
                "Link: <https://api.github.com/repos/example/demo/issues?state=all&page=2>; rel=\"next\"\r\n",
                r#"[{"number":50,"title":"PR","state":"open","pull_request":{}}]"#,
            ),
            http_200_with_headers(
                "",
                r#"[{"number":51,"title":"Child","state":"closed","body":"marker","user":{"login":"alpha[bot]","type":"Bot"}}]"#,
            ),
            pr_rejected(502, "lost response"),
            http_200_with_headers("", "{}"),
        ]));
        let adapter = GitHubAgentAdapter::new(client.clone());
        let issues = adapter
            .list_issues_updated_since("example/demo", DateTime::UNIX_EPOCH)
            .await
            .unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].author.as_ref().unwrap().login, "alpha[bot]");
        assert_eq!(issues[0].body, "marker");
        assert!(
            adapter
                .create_decomposition_child("example/demo", "Child", "marker", &[], None)
                .await
                .is_err()
        );
        adapter
            .close_superseded_issue("example/demo", 42)
            .await
            .unwrap();
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 4);
        assert!(calls[0].args[4].contains("state=all&since="));
        assert_eq!(calls[3].args[4], "/repos/example/demo/issues/42");
        assert_eq!(
            check_body(&calls[3]),
            serde_json::json!({"state":"closed","state_reason":"not_planned"})
        );
    }

    #[tokio::test]
    async fn decomposition_adapter_links_typed_child_by_database_id_across_retries() {
        use crate::agent_adapter::GitHubAgentAdapter;
        use fabrica_core::agent::{GitHubAgentPort, IssueLinkMutation::*};

        let client = Arc::new(check_client(vec![
            http_200_with_headers(
                "",
                r#"{"id":7042,"number":42,"title":"Parent","state":"open","type":{"name":"Story"}}"#,
            ),
            http_200_with_headers("", r#"{"id":8051,"number":51}"#),
            pr_rejected(501, "Not Implemented"),
            http_200_with_headers("", "{}"),
            pr_rejected(422, "Blocked by issue already exists"),
            pr_rejected(404, "Not Found"),
            pr_rejected(422, "Cannot add circular dependency"),
            pr_rejected(422, "Issue already has the maximum number of dependencies"),
        ]));
        let adapter = GitHubAgentAdapter::new(client.clone());
        let repo = "example/demo";
        let parent = adapter.get_issue_uncached(repo, 42).await.unwrap();
        let child = adapter
            .create_decomposition_child(
                repo,
                "Child",
                "marker",
                &["review".into()],
                parent.issue_type.as_deref(),
            )
            .await
            .unwrap();
        let child_id = child.database_id.unwrap();
        let blocker = AddBlockedBy {
            issue: 42,
            blocker_id: child_id,
        };
        for link in [
            AddSubIssue {
                parent: 42,
                child_id,
            },
            blocker,
            blocker,
            RemoveBlockedBy {
                issue: 60,
                blocker_id: parent.database_id.unwrap(),
            },
        ] {
            adapter.apply_issue_link(repo, link).await.unwrap();
        }
        assert!(adapter.apply_issue_link(repo, blocker).await.is_err());
        assert!(adapter.apply_issue_link(repo, blocker).await.is_err());
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(
            check_body(&calls[1]),
            serde_json::json!({"title":"Child","body":"marker","labels":["review"],"type":"Story"})
        );
        assert_eq!(
            check_body(&calls[2]),
            serde_json::json!({"sub_issue_id":8051})
        );
        assert_eq!(
            calls[3].args[4],
            "/repos/example/demo/issues/42/dependencies/blocked_by"
        );
        assert_eq!(check_body(&calls[3]), serde_json::json!({"issue_id":8051}));
        assert_eq!(
            calls[5].args[4],
            "/repos/example/demo/issues/60/dependencies/blocked_by/7042"
        );
    }

    #[tokio::test]
    async fn human_review_request_posts_one_reviewer_and_preserves_rejection_status() {
        use crate::agent_adapter::GitHubAgentAdapter;
        use fabrica_core::agent::GitHubAgentPort;

        for status_code in [200, 201, 403, 404, 422] {
            let client = Arc::new(check_client(vec![GhCommandOutput {
                status_code: i32::from(status_code >= 400),
                stdout: format!("HTTP/2.0 {status_code} Response\r\n\r\n{{}}"),
                stderr: String::new(),
            }]));
            let adapter = GitHubAgentAdapter::new(client.clone());
            let outcome = adapter
                .request_pr_reviewers("example/demo", 42, "owner")
                .await
                .unwrap();
            assert_eq!(
                outcome,
                if status_code < 400 {
                    ReviewRequestOutcome::Requested
                } else {
                    ReviewRequestOutcome::Rejected { status_code }
                }
            );
            let calls = client.executor.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(
                &calls[0].args[2..5],
                [
                    "--method",
                    "POST",
                    "/repos/example/demo/pulls/42/requested_reviewers"
                ]
            );
            assert_eq!(
                check_body(&calls[0]),
                serde_json::json!({"reviewers":["owner"]})
            );
        }

        let client = check_client(vec![GhCommandOutput {
            status_code: 1,
            stdout: String::new(),
            stderr: "connection lost".to_string(),
        }]);
        assert!(matches!(
            client
                .request_pr_reviewers("example/demo", 42, "owner")
                .await,
            Err(GhError::CommandFailed { .. })
        ));
    }

    #[tokio::test]
    async fn draft_creation_hydrates_state_and_retries_plan_rejection_as_ready() {
        use crate::agent_adapter::GitHubAgentAdapter;
        use fabrica_core::agent::GitHubAgentPort;

        let client = Arc::new(check_client(vec![
            http_200_with_headers(
                "",
                r#"{"number":1,"node_id":"PR_1","draft":true,"head":{"ref":"topic","sha":"abc"}}"#,
            ),
            pr_rejected(
                422,
                "Draft pull requests are not supported in this repository",
            ),
            http_200_with_headers("", r#"{"number":2,"head":{"ref":"topic","sha":"abc"}}"#),
        ]));
        let adapter = GitHubAgentAdapter::new(client.clone());
        let create =
            || adapter.create_pull_request("example/demo", "title", "body", "topic", "main", true);
        let draft = create().await.unwrap();
        assert!(draft.is_draft);
        assert_eq!(draft.node_id.as_deref(), Some("PR_1"));
        let ready = create().await.unwrap();
        assert!(!ready.is_draft);
        assert_eq!(ready.node_id, None);

        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        for (call, draft) in calls.iter().zip([true, true, false]) {
            assert_eq!(
                check_body(call),
                serde_json::json!({
                    "title":"title", "body":"body", "head":"topic", "base":"main", "draft":draft
                })
            );
        }
    }

    #[tokio::test]
    async fn draft_creation_retries_explicit_plan_upgrades_as_ready() {
        let upgrade =
            "Upgrade to GitHub Pro or make this repository public to enable this feature.";
        for (status, message) in [
            (422, upgrade),
            (403, upgrade),
            (422, "Draft pull requests require GitHub Pro"),
        ] {
            let client = check_client(vec![
                pr_rejected(status, message),
                http_200_with_headers("", r#"{"number":1,"head":{"ref":"topic","sha":"abc"}}"#),
            ]);
            let ready = client
                .create_pull_request("example/demo", "title", "body", "topic", "main", true)
                .await
                .unwrap();
            assert!(!ready.draft);
            let calls = client.executor.calls.lock().unwrap();
            assert_eq!(calls.len(), 2);
            assert_eq!(check_body(&calls[0])["draft"], true);
            assert_eq!(check_body(&calls[1])["draft"], false);
        }
    }

    #[tokio::test]
    async fn stage3_head_lookup_is_uncached_and_rejects_partial_or_foreign_evidence() {
        use crate::agent_adapter::GitHubAgentAdapter;
        use fabrica_core::agent::GitHubAgentPort;

        let mut pr = serde_json::json!({
            "number": 73, "state": "open", "title": "Example",
            "head": {"ref": "issue/11", "sha": "abc", "repo": {"full_name":"Example/Demo"}},
            "base": {"ref": "main", "sha": "def", "repo": {"full_name":"example/demo"}}
        });
        let page =
            |pr: &serde_json::Value| http_200_with_headers("ETag: \"v1\"\r\n", &format!("[{pr}]"));
        let local = page(&pr);
        pr["head"]["repo"] = serde_json::Value::Null;
        let missing = page(&pr);
        pr["head"]["repo"] = serde_json::json!({"full_name":"other/demo"});
        pr["base"]["repo"] = pr["head"]["repo"].clone();
        let client = Arc::new(check_client(vec![
            local,
            missing,
            page(&pr),
            http_200_with_headers(
                "Link: <https://api.github.com/repos/example/demo/pulls?page=2>; rel=\"next\"\r\n",
                "[]",
            ),
            pr_rejected(503, "unavailable"),
        ]));
        let adapter = GitHubAgentAdapter::new(client.clone());
        let lookup = || adapter.open_prs_for_head_uncached("example/demo", "issue/11");
        assert!(!lookup().await.unwrap()[0].is_fork);
        assert!(lookup().await.unwrap()[0].is_fork);
        assert!(lookup().await.unwrap()[0].is_fork);
        assert!(lookup().await.is_err());
        assert!(lookup().await.is_err());
        for call in client.executor.calls.lock().unwrap().iter() {
            assert_eq!(call.args[3], "GET");
            assert_eq!(
                call.args[4],
                "/repos/example/demo/pulls?state=open&head=example%3Aissue%2F11&per_page=2"
            );
            assert!(
                !call
                    .args
                    .iter()
                    .any(|arg| arg.starts_with("If-None-Match:"))
            );
        }
    }

    #[tokio::test]
    async fn stage3_never_replays_ambiguous_pr_creation_even_after_draft_fallback() {
        for fallback in [false, true] {
            let mut responses = Vec::new();
            if fallback {
                responses.push(pr_rejected(422, "Draft pull requests are not supported"));
            }
            responses.push(pr_rejected(503, "response lost"));
            responses.push(pr_rejected(422, "A pull request already exists"));
            let client = check_client(responses);
            let result = client
                .create_pull_request("example/demo", "title", "body", "topic", "main", true)
                .await;
            assert!(matches!(
                result,
                Err(GhError::ApiStatus {
                    status_code: 503,
                    ..
                })
            ));
            assert_eq!(
                client.executor.calls.lock().unwrap().len(),
                1 + usize::from(fallback)
            );
        }
    }

    #[tokio::test]
    async fn draft_creation_does_not_retry_other_validation_errors_or_retry_twice() {
        let unsupported = "Draft pull requests are not supported";
        for (draft, status, message, attempts) in [
            (true, 422, "A pull request already exists", 1),
            (true, 422, "Unsupported base branch: draft", 1),
            (false, 422, unsupported, 1),
            (true, 422, unsupported, 2),
            (true, 403, "Resource not accessible by integration", 1),
            (true, 403, unsupported, 1),
            (false, 403, "Upgrade to GitHub Team", 1),
            (true, 403, "Upgrade to GitHub Team", 2),
        ] {
            let client = check_client(
                (0..attempts)
                    .map(|_| pr_rejected(status, message))
                    .collect(),
            );
            let result = client
                .create_pull_request("example/demo", "title", "body", "topic", "main", draft)
                .await;
            assert!(matches!(
                result,
                Err(GhError::ApiStatus { status_code, .. }) if status_code == status
            ));
            assert_eq!(client.executor.calls.lock().unwrap().len(), attempts);
        }
    }

    #[tokio::test]
    async fn draft_transitions_use_node_id_and_handle_only_target_state_as_noop() {
        let client = check_client(vec![
            http_200_with_headers(
                "",
                r#"{"data":{"convertPullRequestToDraft":{"pullRequest":{"isDraft":true}}}}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"data":{"markPullRequestReadyForReview":{"pullRequest":{"isDraft":false}}}}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"errors":[{"type":"UNPROCESSABLE","message":"Pull request is already a draft"}]}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"errors":[{"message":"Pull request is not a draft"}]}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"errors":[{"type":"UNPROCESSABLE","message":"Pull request is already in draft state"}]}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"errors":[{"message":"Pull request is not a draft"}]}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"data":{"markPullRequestReadyForReview":{"pullRequest":{"isDraft":true}}}}"#,
            ),
        ]);
        let id = Some("PR_42");
        assert_eq!(
            client.convert_pr_to_draft(id).await.unwrap(),
            DraftTransitionOutcome::Changed
        );
        assert_eq!(
            client.mark_pr_ready_for_review(id).await.unwrap(),
            DraftTransitionOutcome::Changed
        );
        assert_eq!(
            client.convert_pr_to_draft(id).await.unwrap(),
            DraftTransitionOutcome::NoOp
        );
        assert_eq!(
            client.mark_pr_ready_for_review(id).await.unwrap(),
            DraftTransitionOutcome::NoOp
        );
        assert_eq!(
            client.convert_pr_to_draft(id).await.unwrap(),
            DraftTransitionOutcome::NoOp
        );
        assert!(client.convert_pr_to_draft(id).await.is_err());
        assert!(client.mark_pr_ready_for_review(id).await.is_err());
        let calls = client.executor.calls.lock().unwrap();
        for (call, field) in calls
            .iter()
            .zip(["convertPullRequestToDraft", "markPullRequestReadyForReview"])
        {
            assert!(call.args.iter().any(|arg| arg == "/graphql"));
            let body = check_body(call);
            assert!(body["query"].as_str().unwrap().contains(field));
            assert_eq!(body["variables"]["id"], "PR_42");
        }
    }

    #[tokio::test]
    async fn draft_transitions_recognize_upgrades_and_untyped_plan_errors() {
        for error in [
            r#"{"type":"FORBIDDEN","message":"Upgrade to GitHub Pro"}"#,
            r#"{"type":"UNPROCESSABLE","message":"Upgrade to GitHub Team"}"#,
            r#"{"message":"Upgrade your account or make this repository public"}"#,
            r#"{"message":"Draft pull requests are unavailable on this plan"}"#,
            r#"{"message":"Draft pull requests require GitHub Pro"}"#,
        ] {
            let response = || http_200_with_headers("", &format!(r#"{{"errors":[{error}]}}"#));
            let client = check_client(vec![response(), response()]);
            for result in [
                client.convert_pr_to_draft(Some("PR_1")).await,
                client.mark_pr_ready_for_review(Some("PR_1")).await,
            ] {
                assert!(matches!(
                    result,
                    Ok(DraftTransitionOutcome::UnsupportedPlan { .. })
                ));
            }
        }
    }

    #[tokio::test]
    async fn draft_transitions_distinguish_plan_limits_from_permission_and_mixed_errors() {
        let client = check_client(vec![
            http_200_with_headers(
                "",
                r#"{"errors":[{"type":"FORBIDDEN","message":"Draft pull requests are not supported on this plan"}]}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"errors":[{"type":"UNPROCESSABLE","message":"Draft pull requests are not available for this repository"}]}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"errors":[{"type":"FORBIDDEN","message":"Resource not accessible by integration"}]}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"errors":[{"message":"Already draft"},{"type":"INTERNAL","message":"Unexpected failure"}]}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"errors":[{"message":"Upgrade to GitHub Team"},{"type":"FORBIDDEN","message":"Resource not accessible by integration"}]}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"errors":[{"type":"INTERNAL","message":"Upgrade to GitHub Pro"}]}"#,
            ),
        ]);
        for result in [
            client.convert_pr_to_draft(None).await,
            client.convert_pr_to_draft(Some("PR_1")).await,
            client.mark_pr_ready_for_review(Some("PR_2")).await,
        ] {
            assert!(
                matches!(result, Ok(DraftTransitionOutcome::UnsupportedPlan { details }) if !details.is_empty())
            );
        }
        assert!(matches!(
            client.convert_pr_to_draft(Some("PR_1")).await,
            Err(GhError::ApiStatus {
                status_code: 403,
                ..
            })
        ));
        assert!(client.convert_pr_to_draft(Some("PR_1")).await.is_err());
        for result in [
            client.mark_pr_ready_for_review(Some("PR_1")).await,
            client.convert_pr_to_draft(Some("PR_1")).await,
        ] {
            assert!(matches!(result, Err(GhError::ApiStatus { .. })));
        }
    }

    #[tokio::test]
    async fn closing_linkage_batches_once_per_list_and_isolates_incomplete_connections() {
        use serde_json::json;

        let prs: Vec<_> = (1..=21)
            .map(|number| {
                json!({
                    "number": number, "title": "Topic", "state": "open", "body": "Fixes #88",
                    "head": {"ref":"topic","sha":"abc"}, "base": {"ref":"main","sha":"def"}
                })
            })
            .collect();
        let local = json!({"number":42,"repository":{"nameWithOwner":"OCTO/Demo"}});
        let foreign = json!({"number":43,"repository":{"nameWithOwner":"other/demo"}});
        let connection = |nodes: Vec<serde_json::Value>| {
            json!({
                "closingIssuesReferences": {
                    "totalCount": nodes.len(), "pageInfo": {"hasNextPage": false}, "nodes": nodes
                }
            })
        };
        let mut repo = json!({});
        for n in 1..=20 {
            repo[format!("pr{n}")] = connection(vec![]);
        }
        repo["pr1"] = connection(vec![local.clone(), foreign.clone(), local.clone()]);
        repo["pr2"] = connection(vec![foreign]);
        repo["pr3"] = connection(vec![local.clone()]);
        repo["pr3"]["closingIssuesReferences"]["pageInfo"]["hasNextPage"] = json!(true);
        repo["pr4"] = connection(vec![local.clone()]);
        repo["pr5"] = connection(vec![local.clone(), json!(null)]);
        repo["pr6"]["closingIssuesReferences"]["totalCount"] = json!(1);
        repo["pr7"] = json!(null);
        let first = json!({
            "data": {"repository": repo},
            "errors": [{"path":["repository","pr4","closingIssuesReferences","nodes",0],
                        "message":"private diagnostic"}]
        });
        let second = json!({"data":{"repository":{"pr21":connection(vec![local])}}});
        let telemetry = Arc::new(Recorder::default());
        let client = check_client(vec![
            http_200_with_headers("", &json!(prs).to_string()),
            http_200_with_headers("", &first.to_string()),
            http_200_with_headers("", &second.to_string()),
        ])
        .with_telemetry(telemetry.clone(), CorrelationContext::default());
        let (prs, _) = client.list_open_pull_requests("octo/demo").await.unwrap();
        let prs: Vec<_> = prs.into_iter().map(crate::agent_adapter::map_pr).collect();
        assert_eq!(prs[0].closing_issues, Some(vec![42]));
        assert_eq!(prs[1].closing_issues, Some(vec![]));
        assert!(prs[2..7].iter().all(|p| p.closing_issues.is_none()));
        assert_eq!(prs[7].closing_issues, Some(vec![]));
        assert_eq!(prs[20].closing_issues, Some(vec![42]));
        let policy = fabrica_core::marker::TrustedActorPolicy::new("agent", Vec::<&str>::new());
        for (issue, expected) in [(42, Some(1)), (43, None), (88, Some(3))] {
            let found =
                fabrica_core::agent::find_open_linked_pr(&prs, issue, "octo/demo", None, &policy);
            assert_eq!(found.map(|pr| pr.number), expected);
        }
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        for (call, count) in calls[1..].iter().zip([20, 1]) {
            let payload = check_body(call);
            assert_eq!(payload["variables"], json!({"owner":"octo","name":"demo"}));
            let query = payload["query"].as_str().unwrap();
            assert_eq!(query.matches("pullRequest(number:").count(), count);
            assert!(query.contains("closingIssuesReferences(first: 100)"));
        }
        let warnings = telemetry.0.lock().unwrap();
        assert_eq!(warnings.len(), 5);
        assert!(!format!("{warnings:?}").contains("private diagnostic"));
    }

    #[tokio::test]
    async fn closing_linkage_unsupported_on_detail_retries_only_required_review_fields() {
        let client = check_client(vec![
            http_200_with_headers(
                "",
                r#"{"number":7,"title":"Topic","state":"open",
                "head":{"ref":"topic","sha":"abc"},"base":{"ref":"main","sha":"def"}}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"errors":[{"message":"Unknown field closingIssuesReferences"}]}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"data":{"repository":{"pullRequest":{
                "headRefOid":"abc","reviewDecision":"CHANGES_REQUESTED"
            }}}}"#,
            ),
            http_200_with_headers("", "[]"),
        ]);
        let pr = client.get_pr_uncached("octo/demo", 7).await.unwrap();
        assert_eq!(pr.review_decision.as_deref(), Some("CHANGES_REQUESTED"));
        assert_eq!(pr.closing_issues, None);
        let calls = client.executor.calls.lock().unwrap();
        let retry = check_body(&calls[2]);
        let query = retry["query"].as_str().unwrap();
        assert!(query.contains("reviewDecision"));
        assert!(!query.contains("closingIssuesReferences"));
    }

    #[tokio::test]
    async fn get_pr_uncached_combines_rest_mergeability_with_graphql_decision_for_same_head() {
        let rest = || {
            http_200_with_headers(
                "",
                r#"{"number":42,"node_id":"PR_42","draft":true,"title":"Example","state":"open",
                    "head":{"ref":"topic","sha":"abc"},"base":{"ref":"main","sha":"def"},
                    "mergeable":true,"mergeable_state":"behind"}"#,
            )
        };
        let graphql = |head: &str, decision: Option<&str>| {
            http_200_with_headers(
                "",
                &serde_json::json!({"data":{"repository":{"pullRequest":{
                    "headRefOid":head,"reviewDecision":decision,
                    "closingIssuesReferences":{"totalCount":1,"pageInfo":{"hasNextPage":false},
                        "nodes":[{"number":7,"repository":{"nameWithOwner":"example-org/example-repo"}}]}
                }}}})
                .to_string(),
            )
        };
        let mock = MockGhExecutor::new(vec![
            rest(),
            graphql("abc", Some("APPROVED")),
            rest(),
            graphql("abc", None),
            rest(),
            graphql("old", Some("APPROVED")),
            rest(),
            http_200_with_headers(
                "",
                r#"{
                "data":{"repository":{"pullRequest":{"headRefOid":"abc","reviewDecision":"APPROVED"}}},
                "errors":[{"path":["repository","pullRequest","closingIssuesReferences"],"message":"Denied"}]
            }"#,
            ),
            rest(),
            http_200_with_headers(
                "",
                r#"{"errors":[{"type":"FORBIDDEN","message":"Denied"}]}"#,
            ),
        ]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();
        let repo = "example-org/example-repo";
        let pr = client.get_pr_uncached(repo, 42).await.unwrap();
        assert!(pr.draft);
        assert_eq!(pr.node_id.as_deref(), Some("PR_42"));
        assert_eq!(pr.review_decision.as_deref(), Some("APPROVED"));
        assert_eq!(pr.closing_issues, Some(vec![7]));
        assert_eq!(pr.mergeable, Some(true));
        assert_eq!(pr.mergeable_state.as_deref(), Some("behind"));
        let undecided = client.get_pr_uncached(repo, 42).await.unwrap();
        assert_eq!(undecided.review_decision, None);
        assert_eq!(undecided.closing_issues, Some(vec![7]));
        let stale = client.get_pr_uncached(repo, 42).await.unwrap();
        assert_eq!(stale.review_decision, None);
        assert_eq!(stale.closing_issues, None);
        let partial = client.get_pr_uncached(repo, 42).await.unwrap();
        assert_eq!(partial.review_decision.as_deref(), Some("APPROVED"));
        assert_eq!(partial.closing_issues, None);
        assert!(matches!(
            client.get_pr_uncached(repo, 42).await,
            Err(GhError::ApiStatus {
                status_code: 403,
                ..
            })
        ));
        let calls = client.executor.calls.lock().unwrap();
        assert!(calls[1].args.contains(&"/graphql".to_string()));
        let payload: serde_json::Value =
            serde_json::from_str(calls[1].input_body.as_deref().unwrap()).unwrap();
        assert_eq!(
            payload["variables"],
            serde_json::json!({"owner":"example-org","name":"example-repo","number":42})
        );
        let query = payload["query"].as_str().unwrap();
        assert!(query.contains("reviewDecision") && query.contains("headRefOid"));
        assert!(query.contains("commits(last: 1)"));
        assert!(query.contains("closingIssuesReferences(first: 100)"));
    }

    #[tokio::test]
    async fn get_pr_uncached_resolves_head_pusher_from_activity_and_graphql_commits() {
        let rest = || {
            http_200_with_headers(
                "",
                r#"{"number":321,"node_id":"PR_321","draft":false,"title":"ADR","state":"open",
                    "head":{"ref":"issue/305-adr","sha":"ee9ff019c35fd823a2d8a41e54494ef828aa229a",
                            "repo":{"full_name":"example-org/example-repo"}},
                    "base":{"ref":"main","sha":"1c640cd059642831f2b330baa6a8c328a02125ba"},
                    "mergeable":true,"mergeable_state":"blocked"}"#,
            )
        };
        let graphql_commit = |decision: &str,
                              oid: &str,
                              web: bool,
                              committer: Option<&str>,
                              author: Option<&str>| {
            let actor = |login: Option<&str>| {
                login.map_or_else(
                    || serde_json::json!({"user": null}),
                    |l| serde_json::json!({"user": {"login": l}}),
                )
            };
            http_200_with_headers(
                "",
                &serde_json::json!({"data":{"repository":{"pullRequest":{
                    "headRefOid":"ee9ff019c35fd823a2d8a41e54494ef828aa229a",
                    "reviewDecision":decision,
                    "commits":{"nodes":[{"commit":{
                        "oid":oid,
                        "committedViaWeb":web,
                        "committer":actor(committer),
                        "author":actor(author)
                    }}]},
                    "closingIssuesReferences":{"totalCount":0,"pageInfo":{"hasNextPage":false},"nodes":[]}
                }}}})
                .to_string(),
            )
        };
        let mock = MockGhExecutor::new(vec![
            // 1. REVIEW_REQUIRED: /activity actor overrides commit committer (e.g. pushing another author's commit).
            rest(),
            graphql_commit(
                "REVIEW_REQUIRED",
                "ee9ff019c35fd823a2d8a41e54494ef828aa229a",
                false,
                Some("agent-beatriz[bot]"),
                Some("agent-beatriz[bot]"),
            ),
            http_200_with_headers(
                "",
                r#"[{"activity_type":"push","after":"ee9ff019c35fd823a2d8a41e54494ef828aa229a","actor":{"login":"human-owner"}}]"#,
            ),
            // 2. REVIEW_REQUIRED with 404 /activity: falls back to GraphQL commit author when committedViaWeb=true.
            rest(),
            graphql_commit(
                "REVIEW_REQUIRED",
                "ee9ff019c35fd823a2d8a41e54494ef828aa229a",
                true,
                Some("web-flow"),
                Some("human-owner"),
            ),
            GhCommandOutput {
                status_code: 1,
                stdout: "HTTP/2 404\r\n\r\n{\"message\":\"Not Found\"}".to_string(),
                stderr: String::new(),
            },
            // 3. APPROVED: does not call /activity, populates head_pusher from GraphQL committer.
            rest(),
            graphql_commit(
                "APPROVED",
                "ee9ff019c35fd823a2d8a41e54494ef828aa229a",
                false,
                Some("human-owner"),
                Some("agent-beatriz[bot]"),
            ),
            // 4. Mismatched commit OID is ignored.
            rest(),
            graphql_commit(
                "APPROVED",
                "0000000000000000000000000000000000000000",
                false,
                Some("human-owner"),
                Some("human-owner"),
            ),
            // 5. CHANGES_REQUESTED: /activity still resolves bot/human pusher even when GraphQL user is null.
            rest(),
            graphql_commit(
                "CHANGES_REQUESTED",
                "ee9ff019c35fd823a2d8a41e54494ef828aa229a",
                false,
                None,
                None,
            ),
            http_200_with_headers(
                "",
                r#"[{"activity_type":"push","after":"ee9ff019c35fd823a2d8a41e54494ef828aa229a","actor":{"login":"agent-carlos[bot]"}}]"#,
            ),
        ]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();
        let repo = "example-org/example-repo";

        let pr1 = client.get_pr_uncached(repo, 321).await.unwrap();
        assert_eq!(pr1.head_pusher.as_deref(), Some("human-owner"));

        let pr2 = client.get_pr_uncached(repo, 321).await.unwrap();
        assert_eq!(pr2.head_pusher.as_deref(), Some("human-owner"));

        let pr3 = client.get_pr_uncached(repo, 321).await.unwrap();
        assert_eq!(pr3.head_pusher.as_deref(), Some("human-owner"));

        let pr4 = client.get_pr_uncached(repo, 321).await.unwrap();
        assert_eq!(pr4.head_pusher, None);

        let pr5 = client.get_pr_uncached(repo, 321).await.unwrap();
        assert_eq!(pr5.head_pusher.as_deref(), Some("agent-carlos[bot]"));

        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 13);
        assert!(
            calls[2].args.iter().any(|arg| arg
                == "/repos/example-org/example-repo/activity?ref=issue%2F305-adr&per_page=10")
        );
        assert!(
            calls[12].args.iter().any(|arg| arg
                == "/repos/example-org/example-repo/activity?ref=issue%2F305-adr&per_page=10")
        );
    }

    #[tokio::test]
    async fn resolve_review_thread_sends_graphql_mutation_and_surfaces_graphql_errors() {
        let ok_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:40:00 GMT\r\n\r\n\
{\"data\":{\"resolveReviewThread\":{\"thread\":{\"id\":\"PRRT_1\",\"isResolved\":true}}}}"
                .to_string(),
            stderr: String::new(),
        };
        let forbidden_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:40:01 GMT\r\n\r\n\
{\"data\":{\"resolveReviewThread\":null},\"errors\":[{\"type\":\"FORBIDDEN\",\"message\":\"Viewer not authorized to resolve thread\"}]}"
                .to_string(),
            stderr: String::new(),
        };

        let mock = MockGhExecutor::new(vec![ok_resp, forbidden_resp]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        client.resolve_review_thread("PRRT_1").await.unwrap();

        let err = client.resolve_review_thread("PRRT_2").await.unwrap_err();
        match err {
            GhError::ApiStatus {
                status_code,
                message,
            } => {
                assert_eq!(status_code, 403);
                assert!(message.contains("Viewer not authorized"));
            }
            other => panic!("expected ApiStatus 403, got {other:?}"),
        }

        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].args.contains(&"/graphql".to_string()));
        assert!(calls[1].args.contains(&"/graphql".to_string()));
    }

    #[tokio::test]
    async fn stage4_verification_paginates_review_sources_with_64_bit_review_ids() {
        let first = http_200_with_headers(
            "Link: <https://api.github.com/repos/example/repo/pulls/1/comments?per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"id":1,"node_id":"C1","pull_request_review_id":5000000001,"path":"a.rs","original_line":4,"original_commit_id":"abc","body":"request"}]"#,
        );
        let second = http_200_with_headers(
            "",
            r#"[{"id":2,"node_id":"C2","pull_request_review_id":5000000002,"path":"a.rs","original_line":4,"original_commit_id":"abc","body":"reply","in_reply_to_id":1}]"#,
        );
        let client = GhClient::with_executor(
            MockGhExecutor::new(vec![first, second]),
            None,
            SecretRedactor::new(),
        )
        .without_sleep();
        let sources = client
            .get_pr_review_comments("example/repo", 1)
            .await
            .unwrap();
        assert_eq!(sources[0].pull_request_review_id, 5_000_000_001);
        assert_eq!(sources[1].in_reply_to_id, Some(sources[0].id));
        assert_eq!(client.executor.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn review_threads_hydrate_suggestion_scope_in_one_query() {
        let resp = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[
            {"id":"t","line":4,"startLine":2,"diffSide":"RIGHT","startDiffSide":"LEFT",
             "comments":{"pageInfo":{"hasNextPage":false},"totalCount":2,"nodes":[{"id":"a","commit":{"oid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}},{"id":"b","commit":null}]}},
            {"id":"single","line":1,"diffSide":"RIGHT","startLine":null,"startDiffSide":null,
             "comments":{"pageInfo":{"hasNextPage":false},"totalCount":0,"nodes":[]}}
        ]}}}}}"#,
        );
        let client =
            GhClient::with_executor(MockGhExecutor::new(vec![resp]), None, SecretRedactor::new())
                .without_sleep();
        let threads = client
            .get_pr_review_threads("example/repo", 1)
            .await
            .unwrap();
        assert_eq!(threads[0].start_line, Some(2));
        assert_eq!(threads[0].diff_side, Some(DiffSide::Right));
        assert_eq!(threads[0].start_diff_side, Some(DiffSide::Left));
        assert_eq!(
            threads[0].comments[0].commit_id.as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(threads[0].comments[1].commit_id, None);
        assert_eq!(threads[1].start_line, None);
        assert_eq!(threads[1].start_diff_side, None);
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let request: serde_json::Value =
            serde_json::from_str(calls[0].input_body.as_deref().unwrap()).unwrap();
        let query = request["query"].as_str().unwrap();
        for field in ["startLine", "diffSide", "startDiffSide", "commit { oid }"] {
            assert!(query.contains(field));
        }
    }

    #[tokio::test]
    async fn get_pr_review_threads_normalizes_graphql_bot_actor_logins() {
        let resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:45:00 GMT\r\n\r\n\
{\"data\":{\"repository\":{\"pullRequest\":{\"reviewThreads\":{\"pageInfo\":{\"hasNextPage\":false},\"nodes\":[{\"id\":\"PRRT_1\",\"isResolved\":false,\"isOutdated\":false,\"path\":\"src/lib.rs\",\"line\":10,\"comments\":{\"pageInfo\":{\"hasNextPage\":false},\"totalCount\":2,\"nodes\":[{\"id\":\"PRRC_1\",\"databaseId\":1,\"author\":{\"__typename\":\"Bot\",\"login\":\"fabrica-alejandro\"},\"authorAssociation\":\"NONE\",\"body\":\"Addressed\",\"createdAt\":\"2026-12-10T21:44:00Z\"},{\"id\":\"PRRC_2\",\"databaseId\":2,\"author\":{\"__typename\":\"User\",\"login\":\"alice\"},\"authorAssociation\":\"MEMBER\",\"body\":\"Thanks\",\"createdAt\":\"2026-12-10T21:44:30Z\"}]}}]}}}}}"
                .to_string(),
            stderr: String::new(),
        };
        let mock = MockGhExecutor::new(vec![resp]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let threads = client
            .get_pr_review_threads("example-org/example-repo", 40)
            .await
            .unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].comments[0].author, "fabrica-alejandro[bot]");
        assert_eq!(threads[0].comments[1].author, "alice");
    }

    #[tokio::test]
    async fn get_issue_states_batch_classifies_all_states_deduplicates_and_handles_item_not_found()
    {
        let resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:50:00 GMT\r\n\r\n\
{\"data\":{\"repository\":{\
\"i10\":{\"__typename\":\"Issue\",\"state\":\"OPEN\",\"stateReason\":null},\
\"i11\":{\"__typename\":\"Issue\",\"state\":\"CLOSED\",\"stateReason\":\"COMPLETED\"},\
\"i12\":{\"__typename\":\"Issue\",\"state\":\"CLOSED\",\"stateReason\":null},\
\"i13\":{\"__typename\":\"Issue\",\"state\":\"CLOSED\",\"stateReason\":\"NOT_PLANNED\"},\
\"i14\":{\"__typename\":\"Issue\",\"state\":\"CLOSED\",\"stateReason\":\"DUPLICATE\"},\
\"i15\":{\"__typename\":\"PullRequest\"},\
\"i16\":null,\
\"i17\":null\
}},\"errors\":[{\"type\":\"NOT_FOUND\",\"path\":[\"repository\",\"i17\"],\"message\":\"Could not resolve to an issue or pull request with the number of 17.\"}]}"
                .to_string(),
            stderr: String::new(),
        };
        let mock = MockGhExecutor::new(vec![resp]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let states = client
            .get_issue_states_batch(
                "example-org/example-repo",
                &[10, 11, 10, 12, 13, 14, 15, 16, 17, 0, u64::MAX],
                false,
            )
            .await
            .unwrap();

        assert_eq!(
            states.get(&10).map(|e| &e.state),
            Some(&LiveIssueState::Open)
        );
        assert_eq!(
            states.get(&11).map(|e| &e.state),
            Some(&LiveIssueState::Closed {
                state_reason: Some(IssueStateReason::Completed),
            })
        );
        assert_eq!(
            states.get(&12).map(|e| &e.state),
            Some(&LiveIssueState::Closed { state_reason: None })
        );
        assert_eq!(
            states.get(&13).map(|e| &e.state),
            Some(&LiveIssueState::Closed {
                state_reason: Some(IssueStateReason::NotPlanned),
            })
        );
        assert_eq!(
            states.get(&14).map(|e| &e.state),
            Some(&LiveIssueState::Closed {
                state_reason: Some(IssueStateReason::Duplicate),
            })
        );
        assert_eq!(
            states.get(&15).map(|e| &e.state),
            Some(&LiveIssueState::PullRequest)
        );
        assert_eq!(
            states.get(&16).map(|e| &e.state),
            Some(&LiveIssueState::Missing)
        );
        assert_eq!(
            states.get(&17).map(|e| &e.state),
            Some(&LiveIssueState::Missing)
        );
        assert_eq!(
            states.get(&0).map(|e| &e.state),
            Some(&LiveIssueState::Missing)
        );
        assert_eq!(
            states.get(&u64::MAX).map(|e| &e.state),
            Some(&LiveIssueState::Missing)
        );
        assert!(states.values().all(|e| e.blocked_by.is_none()));

        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].args.contains(&"/graphql".to_string()));
    }

    #[tokio::test]
    async fn get_issue_states_batch_chunks_large_lists_and_skips_empty() {
        let total = ISSUE_STATE_BATCH_CHUNK_SIZE + 5;
        let numbers: Vec<u64> = (1..=total as u64).collect();

        let build_chunk_resp = |range: std::ops::RangeInclusive<u64>| {
            let mut repo_obj = serde_json::Map::new();
            for n in range {
                repo_obj.insert(
                    format!("i{n}"),
                    serde_json::json!({
                        "__typename": "Issue",
                        "state": if n % 2 == 0 { "CLOSED" } else { "OPEN" },
                        "stateReason": if n % 2 == 0 { serde_json::json!("COMPLETED") } else { serde_json::Value::Null }
                    }),
                );
            }
            let body = serde_json::json!({ "data": { "repository": repo_obj } });
            GhCommandOutput {
                status_code: 0,
                stdout: format!(
                    "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:51:00 GMT\r\n\r\n{body}"
                ),
                stderr: String::new(),
            }
        };

        let mock = MockGhExecutor::new(vec![
            build_chunk_resp(1..=ISSUE_STATE_BATCH_CHUNK_SIZE as u64),
            build_chunk_resp((ISSUE_STATE_BATCH_CHUNK_SIZE as u64 + 1)..=total as u64),
        ]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        // Empty list makes zero calls.
        let empty = client
            .get_issue_states_batch("example-org/example-repo", &[], false)
            .await
            .unwrap();
        assert!(empty.is_empty());
        assert_eq!(client.executor.calls.lock().unwrap().len(), 0);

        let states = client
            .get_issue_states_batch("example-org/example-repo", &numbers, false)
            .await
            .unwrap();
        assert_eq!(states.len(), total);
        assert_eq!(
            states.get(&1).map(|e| &e.state),
            Some(&LiveIssueState::Open)
        );
        assert_eq!(
            states.get(&(total as u64)).map(|e| &e.state),
            Some(&LiveIssueState::Open)
        );
        assert_eq!(
            states.get(&2).map(|e| &e.state),
            Some(&LiveIssueState::Closed {
                state_reason: Some(IssueStateReason::Completed),
            })
        );

        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(
            calls
                .iter()
                .all(|c| c.args.contains(&"/graphql".to_string()))
        );
    }

    #[tokio::test]
    async fn get_issue_states_batch_surfaces_fatal_graphql_and_repo_errors() {
        let forbidden_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:52:00 GMT\r\n\r\n\
{\"data\":null,\"errors\":[{\"type\":\"FORBIDDEN\",\"message\":\"Resource not accessible by integration\"}]}"
                .to_string(),
            stderr: String::new(),
        };
        let missing_repo_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:52:01 GMT\r\n\r\n\
{\"data\":{\"repository\":null},\"errors\":[{\"type\":\"NOT_FOUND\",\"path\":[\"repository\"],\"message\":\"Could not resolve to a Repository\"}]}"
                .to_string(),
            stderr: String::new(),
        };
        let null_repo_no_errors = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:52:02 GMT\r\n\r\n\
{\"data\":{\"repository\":null}}"
                .to_string(),
            stderr: String::new(),
        };
        let bad_typename_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:52:03 GMT\r\n\r\n\
{\"data\":{\"repository\":{\"i10\":{\"__typename\":\"Discussion\"}}}}"
                .to_string(),
            stderr: String::new(),
        };

        let mock = MockGhExecutor::new(vec![
            forbidden_resp,
            missing_repo_resp,
            null_repo_no_errors,
            bad_typename_resp,
        ]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let err = client
            .get_issue_states_batch("example-org/example-repo", &[10], false)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            GhError::ApiStatus {
                status_code: 403,
                ..
            }
        ));

        let err = client
            .get_issue_states_batch("example-org/example-repo", &[10], false)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            GhError::ApiStatus {
                status_code: 422,
                ..
            }
        ));

        let err = client
            .get_issue_states_batch("example-org/example-repo", &[10], false)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            GhError::ApiStatus {
                status_code: 404,
                ..
            }
        ));

        let err = client
            .get_issue_states_batch("example-org/example-repo", &[10], false)
            .await
            .unwrap_err();
        assert!(matches!(err, GhError::Json(_)));
    }

    fn http_200_with_headers(headers: &str, body: &str) -> GhCommandOutput {
        GhCommandOutput {
            status_code: 0,
            stdout: format!(
                "HTTP/2.0 200 OK\r\nDate: Sun, 13 Dec 2026 19:00:00 GMT\r\n{headers}\r\n{body}"
            ),
            stderr: String::new(),
        }
    }

    #[tokio::test]
    async fn check_run_create_batches_and_never_updates_another_app_or_head() {
        let other = serde_json::json!({"check_runs":[
            {"id":1,"name":"fabrica/local-check","head_sha":CHECK_SHA,"app":{"id":18}},
            {"id":2,"name":"fabrica/local-check","head_sha":"other","app":{"id":17}},
            {"id":3,"name":"fabrica/test-validity","head_sha":CHECK_SHA,"app":{"id":17}}
        ]});
        let client = check_client(vec![
            http_200_with_headers("", &other.to_string()),
            http_200_with_headers("", r#"{"id":42}"#),
            http_200_with_headers("", r#"{"id":42}"#),
        ]);
        let run = check_run(101, 100);
        let result = client
            .upsert_check_run_for_app("example/demo", 17, &run)
            .await
            .unwrap();
        assert!(!result.updated);
        assert_eq!(result.check_run_id, 42);
        assert_eq!(result.annotations_count, 100);
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[1].args[3], "POST");
        assert_eq!(calls[1].args[4], "/repos/example/demo/check-runs");
        assert_eq!(calls[2].args[3], "PATCH");
        assert_eq!(calls[2].args[4], "/repos/example/demo/check-runs/42");
        for (index, call) in calls[1..].iter().enumerate() {
            let body = check_body(call);
            assert_eq!(body.get("head_sha").is_some(), index == 0);
            assert!(body.get("actions").is_none());
            let batch = body["output"]["annotations"].as_array().unwrap();
            assert_eq!(batch.len(), 50);
            assert_eq!(batch[0]["start_line"], index * 50 + 1);
            assert!(
                body["output"]["summary"]
                    .as_str()
                    .unwrap()
                    .contains("+1 additional")
            );
        }
    }

    const CHECK_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn check_run(count: usize, max_annotations: usize) -> PreparedCheckRun {
        use fabrica_core::check_run::{
            CheckConclusion, CheckGate, CheckRunRequest, parse_check_annotations,
        };
        use fabrica_core::config::GitHubCheckRunsConfig;
        let log = (1..=count).fold(String::new(), |mut log, i| {
            writeln!(log, "::error file=src/a.rs,line={i}::failed").unwrap();
            log
        });
        CheckRunRequest {
            gate: CheckGate::LocalCheck,
            issue_number: 5,
            pr_number: 8,
            head_sha: CHECK_SHA,
            conclusion: Some(CheckConclusion::Failure),
            title: "Checks",
            summary: "Results",
            text: None,
            annotations: parse_check_annotations(&log, &[]),
            config: GitHubCheckRunsConfig {
                max_annotations,
                ..Default::default()
            },
        }
        .prepare("example/demo", &SecretRedactor::new())
        .unwrap()
    }

    fn check_client(responses: Vec<GhCommandOutput>) -> GhClient<MockGhExecutor> {
        GhClient::with_executor(MockGhExecutor::new(responses), None, SecretRedactor::new())
            .without_sleep()
    }

    #[tokio::test]
    async fn static_push_credentials_cannot_prove_workflow_write_access() {
        let client = GhClient::with_executor(
            MockGhExecutor::new(vec![]),
            Some(SecretString::new("synthetic-writer")),
            SecretRedactor::new(),
        );
        assert_eq!(
            client.workflow_push_capability("octo/demo").await,
            WorkflowPushCapability::Unknown
        );
    }

    #[tokio::test]
    async fn deferral_uses_the_latest_removal_and_never_falls_back_to_an_older_one() {
        use crate::agent_adapter::GitHubAgentAdapter;
        use fabrica_core::agent::GitHubAgentPort;

        let events = serde_json::json!([
            {"event":"unlabeled","label":{"name":"needs-triage"},"actor":{"login":"one"},"created_at":"2026-12-13T10:00:00Z"},
            {"event":"labeled","label":{"name":"needs-triage"},"created_at":"2026-12-13T11:00:00Z"},
            {"event":"unlabeled","label":{"name":"Needs-Triage"},"actor":{"login":"two"},"created_at":"2026-12-13T18:59:59Z"},
            {"event":"unlabeled","label":{"name":"other"},"created_at":"2026-12-13T19:00:00Z"}
        ]);
        let mut missing = events.clone();
        missing[2]["created_at"] = serde_json::Value::Null;
        let valid = http_200_with_headers("", &events.to_string());
        let invalid = http_200_with_headers("", &missing.to_string());
        let client = Arc::new(check_client(vec![
            valid.clone(),
            invalid.clone(),
            valid,
            invalid,
        ]));
        let adapter = GitHubAgentAdapter::new(client.clone());
        let reading = adapter
            .deferral_triage("example/demo", 7)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reading.server_date.to_rfc3339(),
            "2026-12-13T19:00:00+00:00"
        );
        assert_eq!(reading.triaged_at.to_rfc3339(), "2026-12-13T18:59:59+00:00");
        assert_eq!(
            adapter.deferral_triage("example/demo", 7).await.unwrap(),
            None
        );
        assert_eq!(
            adapter
                .get_issue_triage_timestamp("example/demo", 7)
                .await
                .unwrap(),
            Some(reading.triaged_at)
        );
        assert_eq!(
            adapter
                .get_issue_triage_timestamp("example/demo", 7)
                .await
                .unwrap(),
            None
        );
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 4);
        assert!(calls.iter().all(|call| call.args[3] == "GET"
            && !call.args.iter().any(|arg| arg.starts_with("If-None-Match"))));
    }

    #[tokio::test]
    async fn deferral_never_retries_or_uses_partial_undated_or_throttled_history() {
        use crate::agent_adapter::GitHubAgentAdapter;
        use fabrica_core::agent::{AgentPortError, GitHubAgentPort};

        let body = r#"[{"event":"unlabeled","label":{"name":"needs-triage"},"actor":{"login":"one"},"created_at":"2026-12-13T10:00:00Z"}]"#;
        for response in [
            http_200_with_headers(
                "Link: <https://api.github.com/repos/example/demo/issues/7/timeline?page=2>; rel=\"next\"\r\n",
                body,
            ),
            http_200_with_headers("X-RateLimit-Remaining: 1\r\n", body),
            GhCommandOutput {
                status_code: 0,
                stdout: format!("HTTP/2.0 200 OK\r\n\r\n{body}"),
                stderr: String::new(),
            },
        ] {
            let client = check_client(vec![response]);
            assert!(!matches!(
                client.deferral_triage("example/demo", 7).await,
                Ok(Some(_))
            ));
            assert_eq!(client.executor.calls.lock().unwrap().len(), 1);
        }
        let client = Arc::new(check_client(vec![GhCommandOutput {
            status_code: 1,
            stdout: "HTTP/2.0 429 Too Many Requests\r\nRetry-After: 60\r\n\r\n{}".into(),
            stderr: String::new(),
        }]));
        let adapter = GitHubAgentAdapter::new(client.clone());
        assert!(matches!(
            adapter.deferral_triage("example/demo", 7).await,
            Err(AgentPortError::GitHubBackoff(delay)) if delay >= Duration::from_secs(60)
        ));
        assert!(adapter.deferral_triage("example/demo", 8).await.is_err());
        assert_eq!(client.executor.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn followup_reads_unfiltered_open_issues_and_draft_prs_across_pages() {
        let client = check_client(vec![
            http_200_with_headers(
                "Link: <https://api.github.com/repos/example/demo/issues?state=open&per_page=100&page=2>; rel=\"next\"\r\n",
                r#"[{"number":8,"title":"Meter","state":"open","body":"Lost on restart","labels":[{"name":"needs-human"}]},
                    {"number":7,"title":"Queue","state":"open","body":"Already prioritized"}]"#,
            ),
            http_200_with_headers(
                "",
                r#"[{"number":6,"title":"Persist","state":"open","body":"Store before exit","pull_request":{},"draft":true}]"#,
            ),
        ]);
        let work = client.followup_open_work("example/demo").await.unwrap();
        assert_eq!(work.len(), 3);
        assert_eq!(work[0].labels[0].name, "needs-human");
        assert_eq!(work[1].number, 7);
        assert!(work[2].pull_request.is_some());
        assert_eq!(work[2].body.as_deref(), Some("Store before exit"));
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].args[4],
            "/repos/example/demo/issues?state=open&per_page=100"
        );
        assert!(calls.iter().all(|call| call.args[3] == "GET"));
    }

    #[tokio::test]
    async fn followup_never_returns_partial_or_rate_limited_results() {
        let first = http_200_with_headers(
            "Link: <https://api.github.com/repos/example/demo/issues?state=open&per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"number":8,"title":"Meter","state":"open","body":"Lost on restart"}]"#,
        );
        let capped = check_client(vec![first.clone()]).with_max_pagination_pages(1);
        assert!(matches!(
            capped.followup_open_work("example/demo").await,
            Err(GhError::Pagination(_))
        ));
        let limited = check_client(vec![
            first,
            GhCommandOutput {
                status_code: 1,
                stdout: "HTTP/2.0 429 Too Many Requests\r\n\r\n{}".into(),
                stderr: String::new(),
            },
        ]);
        assert!(matches!(
            limited.followup_open_work("example/demo").await,
            Err(GhError::ApiStatus {
                status_code: 429,
                ..
            })
        ));
    }

    fn existing_run() -> GhCommandOutput {
        http_200_with_headers(
            "",
            &serde_json::json!({"check_runs":[
                {"id":42,"name":"fabrica/local-check","head_sha":CHECK_SHA,"app":{"id":17}}
            ]})
            .to_string(),
        )
    }

    fn check_body(call: &MockCall) -> serde_json::Value {
        serde_json::from_str(call.input_body.as_deref().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn check_run_existing_counts_duplicate_rows_across_pages_and_omits_empty_batches() {
        let row = r#"[{"path":"./src/a.rs","start_line":1,"end_line":1,"title":"old","annotation_level":"failure","message":"failed"}]"#;
        for (count, cap) in [(4, 3), (4, 1), (1, 5), (0, 5)] {
            let mut responses = vec![existing_run()];
            if count > 0 {
                responses.push(http_200_with_headers(
                    "Link: <https://api.github.com/repos/example/demo/check-runs/42/annotations?per_page=100&page=2>; rel=\"next\"\r\n",row));
                responses.push(http_200_with_headers("", row));
            }
            responses.push(http_200_with_headers("", r#"{"id":42}"#));
            let client = check_client(responses);
            let result = client
                .upsert_check_run_for_app("example/demo", 17, &check_run(count, cap))
                .await
                .unwrap();
            assert!(result.updated);
            let calls = client.executor.calls.lock().unwrap();
            let last = calls.last().unwrap();
            assert_eq!(last.args[3], "PATCH");
            let output = &check_body(last)["output"];
            if cap == 3 {
                assert_eq!(output["annotations"].as_array().unwrap().len(), 1);
                assert_eq!(output["annotations"][0]["start_line"], 2);
                assert!(
                    output["summary"]
                        .as_str()
                        .unwrap()
                        .contains("+2 additional")
                );
            } else {
                assert!(output.get("annotations").is_none());
            }
        }
    }

    #[tokio::test]
    async fn check_run_ambiguous_post_and_patch_reconcile_before_each_retry() {
        let first = r#"{"path":"src/a.rs","start_line":1,"end_line":1,"annotation_level":"failure","message":"failed"}"#;
        let second = first.replace(":1", ":2");
        let client = check_client(vec![
            http_200_with_headers("", r#"{"check_runs":[]}"#),
            GhCommandOutput {
                status_code: 1,
                stdout: String::new(),
                stderr: "connection reset".into(),
            },
            existing_run(),
            http_200_with_headers("", &format!("[{first}]")),
            GhCommandOutput {
                status_code: 1,
                stdout: "HTTP/2.0 502 Bad Gateway\r\n\r\n{}".into(),
                stderr: String::new(),
            },
            http_200_with_headers("", &format!("[{first},{second}]")),
            http_200_with_headers("", r#"{"id":42}"#),
        ]);
        client
            .upsert_check_run_for_app("example/demo", 17, &check_run(2, 2))
            .await
            .unwrap();
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls[0].args[4], calls[2].args[4]);
        for index in [3, 5] {
            assert_eq!(calls[index].args[3], "GET");
            assert_eq!(
                calls[index].args[4],
                "/repos/example/demo/check-runs/42/annotations?per_page=100"
            );
        }
        let patch = check_body(&calls[4]);
        assert_eq!(patch["output"]["annotations"].as_array().unwrap().len(), 1);
        assert_eq!(patch["output"]["annotations"][0]["start_line"], 2);
        assert!(check_body(&calls[6])["output"].get("annotations").is_none());
    }

    #[tokio::test]
    async fn check_run_lost_second_batch_response_does_not_replay_confirmed_rows() {
        let run = check_run(52, 52);
        let first = run.plan(None).payloads[0]["output"]["annotations"].clone();
        let client = check_client(vec![
            http_200_with_headers("", r#"{"check_runs":[]}"#),
            http_200_with_headers("", r#"{"id":42}"#),
            GhCommandOutput {
                status_code: 1,
                stdout: String::new(),
                stderr: "connection reset".into(),
            },
            http_200_with_headers("", &first.to_string()),
            http_200_with_headers("", r#"{"id":42}"#),
        ]);
        let result = client
            .upsert_check_run_for_app("example/demo", 17, &run)
            .await
            .unwrap();
        assert_eq!(result.annotations_count, 52);
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(
            calls[3].args[4],
            "/repos/example/demo/check-runs/42/annotations?per_page=100"
        );
        let retried = &check_body(&calls[4])["output"]["annotations"];
        assert_eq!(retried.as_array().unwrap().len(), 2);
        assert_eq!(retried[0]["start_line"], 51);
    }

    #[tokio::test]
    async fn check_run_permission_denial_is_not_an_ambiguous_write() {
        let client = check_client(vec![
            http_200_with_headers("", r#"{"check_runs":[]}"#),
            GhCommandOutput {
                status_code: 1,
                stdout: "HTTP/2.0 403 Forbidden\r\n\r\n{}".into(),
                stderr: String::new(),
            },
        ]);
        assert!(matches!(
            client
                .upsert_check_run_for_app("example/demo", 17, &check_run(1, 1))
                .await,
            Err(GhError::ApiStatus {
                status_code: 403,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn rulesets_paginate_effective_rules_and_summaries_and_fetch_inherited_details() {
        let branch = "/repos/example/demo/rules/branches/release%2Fstable?per_page=100";
        let list = "/repos/example/demo/rulesets?includes_parents=true&per_page=100";
        let next = |endpoint: &str| {
            format!("Link: <https://api.github.com{endpoint}&page=2>; rel=\"next\"\r\n")
        };
        let inherited = serde_json::json!({"id":8,"name":"shared","source_type":"Organization",
            "target":"branch","enforcement":"active","rules":[{"type":"deletion"}]});
        let mock = MockGhExecutor::new(vec![
            http_200_with_headers(&next(branch), r#"[{"type":"creation","ruleset_id":2}]"#),
            http_200_with_headers("", r#"[{"type":"deletion","ruleset_id":8}]"#),
            http_200_with_headers(
                &next(list),
                r#"[{"id":2,"name":"local","source_type":"Repository","target":"push","enforcement":"active"}]"#,
            ),
            http_200_with_headers("", &serde_json::json!([inherited]).to_string()),
            http_200_with_headers("", &inherited.to_string()),
        ]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();
        let rules = client
            .get_branch_rules("example/demo", "release/stable")
            .await
            .unwrap();
        assert_eq!(rules.len(), 2);
        assert!(matches!(rules[1], RepositoryRule::Deletion));
        let summaries = client
            .list_repo_rulesets("example/demo", true)
            .await
            .unwrap();
        assert_eq!(summaries.len(), 2);
        let detail = client
            .get_repo_ruleset("example/demo", summaries[1].id)
            .await
            .unwrap();
        assert!(detail.bypass_actors.is_none());
        assert!(matches!(
            detail.rules.as_slice(),
            [RepositoryRule::Deletion]
        ));
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls[0].args[4], branch);
        assert_eq!(calls[2].args[4], list);
        assert_eq!(
            calls[4].args[4],
            "/repos/example/demo/rulesets/8?includes_parents=true"
        );
    }

    fn ruleset_payload() -> RulesetPayload {
        use fabrica_core::config::FabricaConfig;
        use fabrica_core::governance::{RulesetOptions, build_default_branch_ruleset};
        build_default_branch_ruleset(&FabricaConfig::default(), &RulesetOptions::default()).unwrap()
    }

    #[tokio::test]
    async fn rulesets_upsert_rejects_agent_apps_before_any_request() {
        let provider = AgentAppTokenProvider::new(
            "42",
            "unused.pem",
            "example/demo",
            Arc::new(std::sync::RwLock::new(SecretRedactor::new())),
        );
        let client = GhClient::with_executor_and_agent_app(
            MockGhExecutor::new(vec![]),
            Arc::new(provider),
            SecretRedactor::new(),
        );
        assert!(matches!(
            client
                .upsert_repo_ruleset("example/demo", &ruleset_payload(), false)
                .await,
            Err(GhError::RulesetProvisioning(_))
        ));
    }

    #[tokio::test]
    async fn rulesets_upsert_only_exact_repository_matches_and_respect_dry_run() {
        let payload = ruleset_payload();
        let list = "/repos/example/demo/rulesets?includes_parents=false&per_page=100";
        for (update, dry_run, expected) in [
            (true, false, InitActionStatus::Updated),
            (false, false, InitActionStatus::Created),
            (true, true, InitActionStatus::WouldUpdate),
            (false, true, InitActionStatus::WouldCreate),
        ] {
            let mut responses = vec![
                http_200_with_headers(
                    &format!("Link: <https://api.github.com{list}&page=2>; rel=\"next\"\r\n"),
                    r#"[{"id":2,"name":"fabrica-default-branch","target":"branch","source_type":"Organization","enforcement":"active"},
                        {"id":3,"name":"fabrica-default-branch-old","target":"branch","source_type":"Repository","enforcement":"active"}]"#,
                ),
                http_200_with_headers(
                    "",
                    if update {
                        r#"[{"id":9,"name":"fabrica-default-branch","target":"branch","source_type":"Repository","enforcement":"evaluate"}]"#
                    } else {
                        "[]"
                    },
                ),
            ];
            if !dry_run {
                responses.push(http_200_with_headers("", r#"{"id":9}"#));
            }
            let mock = MockGhExecutor::new(responses);
            let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();
            assert_eq!(
                client
                    .upsert_repo_ruleset("example/demo", &payload, dry_run)
                    .await
                    .unwrap(),
                expected
            );
            let calls = client.executor.calls.lock().unwrap();
            assert_eq!(calls[0].args[4], list);
            if !dry_run {
                let write = &calls[2];
                let expected_request = if update {
                    ["PUT", "/repos/example/demo/rulesets/9"]
                } else {
                    ["POST", "/repos/example/demo/rulesets"]
                };
                assert_eq!(write.args[3..5], expected_request);
                let body: serde_json::Value =
                    serde_json::from_str(write.input_body.as_deref().unwrap()).unwrap();
                assert_eq!(&body, payload.as_json());
            }
        }
    }

    #[tokio::test]
    async fn rulesets_distinguish_plan_upgrade_from_permission_and_not_found() {
        for (code, message, expected) in [
            (
                403,
                "Upgrade to GitHub Pro or make this repository public to enable this feature.",
                Some(RulesetForbidden::PlanRestriction),
            ),
            (
                403,
                "Upgrade to GitHub Team",
                Some(RulesetForbidden::PlanRestriction),
            ),
            (
                403,
                "Upgrade your account or make this repository public",
                Some(RulesetForbidden::PlanRestriction),
            ),
            (
                403,
                "Resource not accessible by integration",
                Some(RulesetForbidden::Permission),
            ),
            (404, "Not Found", None),
        ] {
            let mock = MockGhExecutor::new(vec![GhCommandOutput {
                status_code: 1,
                stdout: format!("HTTP/2.0 {code} Error\r\n\r\n{{\"message\":\"{message}\"}}"),
                stderr: String::new(),
            }]);
            let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();
            let err = client
                .get_branch_rules("example/demo", "trunk")
                .await
                .unwrap_err();
            assert_eq!(err.ruleset_forbidden(), expected);
        }
    }

    #[tokio::test]
    async fn review_wait_history_uses_latest_queue_entry_and_later_issue_release() {
        let first = http_200_with_headers(
            "Link: <https://api.github.com/repos/example/demo/issues/85/timeline?per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[
                {"id":1,"event":"labeled","label":{"name":"needs-review"},"created_at":"2026-12-10T13:00:00Z"},
                {"id":2,"event":"unlabeled","label":{"name":"needs-review"},"created_at":"2026-12-10T13:30:00Z"}
            ]"#,
        );
        let last = http_200_with_headers(
            "",
            r#"[{"id":3,"event":"labeled","label":{"name":"Needs-Review"},"created_at":"2026-12-10T16:47:19Z"}]"#,
        );
        let issue = http_200_with_headers(
            "",
            r#"[
                {"id":4,"event":"labeled","label":{"name":"needs-human"},"created_at":"2026-12-10T13:31:00Z"},
                {"id":5,"event":"unlabeled","label":{"name":"Needs-Human"},"created_at":"2026-12-10T16:47:22Z"},
                {"event":"commented","created_at":"2026-12-10T16:48:00Z"}
            ]"#,
        );
        let mock = MockGhExecutor::new(vec![first, last, issue]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();
        let history = client
            .review_wait_history("example/demo", 85, 45)
            .await
            .unwrap();
        assert_eq!(
            history.pr_eligible_since,
            "2026-12-10T16:47:19Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert_eq!(
            history.issue_eligible_since,
            Some("2026-12-10T16:47:22Z".parse().unwrap())
        );
        assert_eq!(history.pr_unlabels, []);
    }

    #[tokio::test]
    async fn review_wait_history_rejects_missing_or_inconsistent_transitions() {
        let queued = r#"{"id":1,"event":"labeled","label":{"name":"needs-review"},"created_at":"2026-12-10T13:00:00Z"}"#;
        let held = r#"{"id":2,"event":"labeled","label":{"name":"needs-human"},"created_at":"2026-12-10T13:30:00Z"}"#;
        for (pr, issue) in [
            (String::new(), ""),
            (format!("{queued},{queued}"), ""),
            (
                format!(
                    r#"{queued},{{"id":3,"event":"unlabeled","label":{{"name":"needs-review"}},"created_at":"2026-12-10T14:00:00Z"}}"#
                ),
                "",
            ),
            (queued.into(), held),
            (
                queued.into(),
                r#"{"id":3,"event":"unlabeled","label":{"name":"needs-human"}}"#,
            ),
        ] {
            let mock = MockGhExecutor::new(vec![
                http_200_with_headers("", &format!("[{pr}]")),
                http_200_with_headers("", &format!("[{issue}]")),
            ]);
            let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();
            assert!(
                client
                    .review_wait_history("example/demo", 85, 45)
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn paired_hold_history_paginates_and_refuses_incomplete_newer_evidence() {
        let first = http_200_with_headers(
            "Link: <https://api.github.com/repos/example/demo/issues/42/timeline?per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"event":"commented"},{"event":"labeled","id":501,"label":{"name":"needs-human"},"actor":{"login":"agent[bot]","type":"Bot"},"created_at":"2026-12-13T16:32:29Z"}]"#,
        );
        let last = http_200_with_headers(
            "",
            r#"[{"event":"unlabeled","id":502,"label":{"name":"needs-human"},"actor":{"login":"maintainer","type":"User"},"created_at":"2026-12-13T16:32:30Z"}]"#,
        );
        let incomplete = http_200_with_headers(
            "",
            r#"[{"event":"unlabeled","label":{"name":"needs-human"},"actor":null}]"#,
        );
        let mock = MockGhExecutor::new(vec![first.clone(), last, first, incomplete]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();
        let history = client
            .needs_human_history("example/demo", 42)
            .await
            .unwrap();
        assert_eq!(history.len(), 2);
        assert!(history[0].applied && history[0].actor.is_bot);
        assert_eq!(history[1].id, 502);
        assert!(!history[1].applied);
        assert!(
            client
                .needs_human_history("example/demo", 42)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn paired_hold_delete_does_not_retry_an_ambiguous_write() {
        let mock = MockGhExecutor::new(vec![
            GhCommandOutput {
                status_code: 1,
                stdout: "HTTP/2.0 503 Unavailable\r\n\r\n{}".into(),
                stderr: String::new(),
            },
            http_200_with_headers("", "[]"),
        ]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();
        assert!(
            client
                .remove_label_optional("example/demo", 42, "needs-human")
                .await
                .is_err()
        );
        assert_eq!(client.executor.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn needs_human_unlabel_on_page_2_resets_compute_pr_attempt_counts() {
        use fabrica_core::attempt::{AttemptMarker, AttemptType, compute_pr_attempt_counts};

        let page1 = http_200_with_headers(
            "Link: <https://api.github.com/repos/example-org/example-repo/issues/189/timeline?per_page=100&page=2>; rel=\"next\", <https://api.github.com/repos/example-org/example-repo/issues/189/timeline?per_page=100&page=2>; rel=\"last\"\r\n",
            r#"[{"event":"unlabeled","label":{"name":"needs-human"},"actor":{"login":"maintainer-a","type":"User"},"created_at":"2026-12-13T16:32:29Z"}]"#,
        );
        let page2 = http_200_with_headers(
            "Link: <https://api.github.com/repos/example-org/example-repo/issues/189/timeline?per_page=100&page=1>; rel=\"prev\"\r\n",
            r#"[{"event":"unlabeled","label":{"name":"needs-human"},"actor":{"login":"maintainer-a","type":"User"},"created_at":"2026-12-13T18:45:15Z"}]"#,
        );
        let perm_resp = http_200_with_headers("", r#"{"permission":"admin"}"#);

        let mock = MockGhExecutor::new(vec![page1, page2, perm_resp]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let unlabel_events = client
            .get_needs_human_unlabel_events("example-org/example-repo", 189)
            .await
            .unwrap();
        assert_eq!(unlabel_events.len(), 2);
        assert!(unlabel_events[1].actor_has_write_permission);

        let head_sha = "a".repeat(40);
        let make_comment = |id: &str, count: u32, ts: &str| {
            let marker = AttemptMarker {
                v: 1,
                attempt_type: AttemptType::Feedback,
                count,
                head: head_sha.clone(),
                from: None,
                agent: Some("agent-author".to_string()),
                at: None,
                credits: None,
            }
            .format_comment_line()
            .unwrap();
            PrConversationComment {
                id: id.to_string(),
                author_login: "agent-author".to_string(),
                author_user_type: None,
                author_association: AuthorAssociation::None,
                created_at: DateTime::parse_from_rfc3339(ts)
                    .unwrap()
                    .with_timezone(&Utc),
                body: marker,
            }
        };

        // Feedback attempts recorded between the page-1 unlabel (16:32:29Z) and page-2 unlabel
        // (18:45:15Z) must be reset to 0 once page 2's reset event is observed.
        let comments = vec![
            make_comment("1", 1, "2026-12-13T17:00:00Z"),
            make_comment("2", 2, "2026-12-13T17:30:00Z"),
            make_comment("3", 3, "2026-12-13T18:00:00Z"),
            make_comment("4", 4, "2026-12-13T18:30:00Z"),
        ];

        let policy =
            fabrica_core::marker::TrustedActorPolicy::new("agent-author", ["agent-author"]);
        let counts = compute_pr_attempt_counts(
            "agent-author",
            &head_sha,
            &comments,
            &unlabel_events,
            &[],
            &policy,
        );
        assert_eq!(
            counts.reset_at,
            Some(
                DateTime::parse_from_rfc3339("2026-12-13T18:45:15Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );
        assert_eq!(counts.feedback_attempts, 0);

        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls[0].args.contains(
            &"/repos/example-org/example-repo/issues/189/timeline?per_page=100".to_string()
        ));
        assert!(calls[1].args.contains(
            &"/repos/example-org/example-repo/issues/189/timeline?per_page=100&page=2".to_string()
        ));
        assert!(calls[2].args.contains(
            &"/repos/example-org/example-repo/collaborators/maintainer-a/permission".to_string()
        ));
    }

    #[tokio::test]
    async fn decomposition_label_uses_only_the_latest_application_across_pages() {
        let first = http_200_with_headers(
            "Link: <https://api.github.com/repos/example-org/example-repo/issues/77/timeline?per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"event":"labeled","label":{"name":"needs-decomposition"},"actor":{"login":"alice","type":"User"}}]"#,
        );
        let second = http_200_with_headers(
            "",
            r#"[
            {"event":"unlabeled","label":{"name":"needs-decomposition"}},
            {"event":"labeled","label":{"name":"Needs-Decomposition"},"actor":{"login":"peer","type":"Bot"},"created_at":"2026-12-10T15:00:00Z"},
            {"event":"labeled","label":{"name":"other"},"actor":{"login":"alice","type":"User"}}
        ]"#,
        );
        let removed = http_200_with_headers(
            "",
            r#"[
            {"event":"labeled","label":{"name":"needs-decomposition"},"actor":{"login":"alice","type":"User"}},
            {"event":"unlabeled","label":{"name":"needs-decomposition"}}
        ]"#,
        );
        let client = check_client(vec![first, second, removed]);
        for expected in [
            Some(LabelApplication {
                actor: Actor::bot("peer"),
                created_at: Some("2026-12-10T15:00:00Z".parse().unwrap()),
            }),
            None,
        ] {
            assert_eq!(
                client
                    .latest_label_application("example-org/example-repo", 77, "needs-decomposition")
                    .await
                    .unwrap(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn timeline_unlabel_and_assignment_events_follow_link_pagination() {
        let unlabel_p1 = http_200_with_headers(
            "ETag: W/\"u1\"\r\nLink: <https://api.github.com/repositories/42/issues/77/timeline?per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"event":"unlabeled","label":{"name":"needs-triage"},"actor":{"login":"human-1","type":"User"},"created_at":"2026-12-13T10:00:00Z"}]"#,
        );
        let unlabel_p2 = http_200_with_headers(
            "",
            r#"[{"event":"unlabeled","label":{"name":"needs-triage"},"actor":{"login":"human-2","type":"User"},"created_at":"2026-12-13T11:00:00Z"}]"#,
        );
        let assign_p1 = http_200_with_headers(
            "Link: <https://api.github.com/repos/example-org/example-repo/issues/77/timeline?per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"event":"assigned","assignee":{"login":"agent-a","type":"User"},"created_at":"2026-12-13T10:05:00Z"}]"#,
        );
        let assign_p2 = http_200_with_headers(
            "",
            r#"[{"event":"unassigned","assignee":{"login":"agent-a","type":"User"},"created_at":"2026-12-13T10:15:00Z"},{"event":"assigned","assignee":{"login":"agent-b","type":"User"},"created_at":"2026-12-13T10:20:00Z"}]"#,
        );

        let mock = MockGhExecutor::new(vec![unlabel_p1, unlabel_p2, assign_p1, assign_p2]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let unlabels = client
            .get_issue_unlabel_events("example-org/example-repo", 77)
            .await
            .unwrap();
        assert_eq!(unlabels.len(), 2);
        assert_eq!(unlabels[0].actor.login, "human-1");
        assert_eq!(unlabels[1].actor.login, "human-2");

        let assigns = client
            .get_issue_assignment_events("example-org/example-repo", 77)
            .await
            .unwrap();
        assert_eq!(assigns.len(), 3);
        assert_eq!(assigns[0].event_type, AssignmentEventType::Assigned);
        assert_eq!(assigns[1].event_type, AssignmentEventType::Unassigned);
        assert_eq!(assigns[2].assignee, "agent-b");

        let calls = client.executor.calls.lock().unwrap();
        assert!(
            calls[1]
                .args
                .contains(&"/repositories/42/issues/77/timeline?per_page=100&page=2".to_string())
        );
    }

    #[tokio::test]
    async fn delivery_history_cannot_silently_omit_an_undated_comment() {
        let mock = MockGhExecutor::new(vec![http_200_with_headers(
            "",
            r#"[{"id":1,"user":{"login":"agent-a"},"body":"<!-- fabrica:idempotency v=1 key=delivery:23:17:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb:merge_queue:intent -->"}]"#,
        )]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();
        assert!(matches!(
            client
                .get_pr_conversation_comments("example-org/example-repo", 23)
                .await,
            Err(GhError::Json(_))
        ));
    }

    #[tokio::test]
    async fn comments_reviews_and_open_work_discovery_endpoints_paginate_all_pages() {
        let comments_p1 = http_200_with_headers(
            "Link: <https://api.github.com/repos/example-org/example-repo/issues/12/comments?per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"id":1,"user":{"login":"agent-a"},"author_association":"MEMBER","body":"c1","created_at":"2026-12-13T10:00:00Z"}]"#,
        );
        let comments_p2 = http_200_with_headers(
            "",
            r#"[{"id":2,"user":{"login":"agent-b"},"author_association":"COLLABORATOR","body":"c2","created_at":"2026-12-13T10:01:00Z"}]"#,
        );
        let reviews_p1 = http_200_with_headers(
            "Link: <https://api.github.com/repos/example-org/example-repo/pulls/12/reviews?per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"id":10,"user":{"login":"rev-1"},"state":"CHANGES_REQUESTED","body":"fix"}]"#,
        );
        let reviews_p2 = http_200_with_headers(
            "",
            r#"[{"id":11,"user":{"login":"rev-2"},"state":"APPROVED","body":"lgtm"}]"#,
        );
        let label_issues_p1 = http_200_with_headers(
            "Link: <https://api.github.com/repos/example-org/example-repo/issues?state=open&labels=bug&per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"number":1,"title":"Issue 1","state":"open"},{"number":2,"title":"PR 2","state":"open","pull_request":{"url":"https://api.github.com/repos/example-org/example-repo/pulls/2"}}]"#,
        );
        let label_issues_p2 =
            http_200_with_headers("", r#"[{"number":3,"title":"Issue 3","state":"open"}]"#);
        let assigned_p1 = http_200_with_headers(
            "Link: <https://api.github.com/repos/example-org/example-repo/issues?state=open&assignee=agent-a&per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"number":10,"title":"Assigned 10","state":"open"}]"#,
        );
        let assigned_p2 = http_200_with_headers(
            "",
            r#"[{"number":11,"title":"Assigned PR 11","state":"open","pull_request":{}},{"number":12,"title":"Assigned 12","state":"open"}]"#,
        );
        let prs_p1 = http_200_with_headers(
            "Link: <https://api.github.com/repos/example-org/example-repo/pulls?state=open&per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"number":100,"title":"PR 100","state":"open","head":{"ref":"b1","sha":"1111111111111111111111111111111111111111"},"base":{"ref":"main","sha":"0000000000000000000000000000000000000000"}}]"#,
        );
        let prs_p2 = http_200_with_headers(
            "",
            r#"[{"number":101,"title":"PR 101","state":"open","head":{"ref":"b2","sha":"2222222222222222222222222222222222222222"},"base":{"ref":"main","sha":"0000000000000000000000000000000000000000"}}]"#,
        );
        let labels_p1 = http_200_with_headers(
            "Link: <https://api.github.com/repos/example-org/example-repo/labels?per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"name":"label-1"}]"#,
        );
        let labels_p2 = http_200_with_headers("", r#"[{"name":"label-2"}]"#);

        let mock = MockGhExecutor::new(vec![
            comments_p1,
            comments_p2,
            reviews_p1,
            reviews_p2,
            label_issues_p1,
            label_issues_p2,
            assigned_p1,
            assigned_p2,
            prs_p1,
            prs_p2,
            http_200_with_headers("", r#"{"errors":[{"message":"unsupported"}]}"#),
            labels_p1,
            labels_p2,
        ]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let comments = client
            .get_pr_conversation_comments("example-org/example-repo", 12)
            .await
            .unwrap();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[1].body, "c2");

        let reviews = client
            .get_pr_reviews("example-org/example-repo", 12)
            .await
            .unwrap();
        assert_eq!(reviews.len(), 2);
        assert_eq!(reviews[1].state, "APPROVED");

        let (labeled, _) = client
            .list_open_issues_by_label("example-org/example-repo", "bug")
            .await
            .unwrap();
        assert_eq!(
            labeled.iter().map(|i| i.number).collect::<Vec<_>>(),
            vec![1, 3]
        );

        let (assigned, _) = client
            .list_assigned_open_issues("example-org/example-repo", "agent-a")
            .await
            .unwrap();
        assert_eq!(
            assigned.iter().map(|i| i.number).collect::<Vec<_>>(),
            vec![10, 12]
        );

        let (prs, _) = client
            .list_open_pull_requests("example-org/example-repo")
            .await
            .unwrap();
        assert_eq!(
            prs.iter().map(|p| p.number).collect::<Vec<_>>(),
            vec![100, 101]
        );

        let labels = client
            .list_labels("example-org/example-repo")
            .await
            .unwrap();
        assert_eq!(labels, vec!["label-1".to_string(), "label-2".to_string()]);
    }

    #[tokio::test]
    async fn commit_status_pages_map_states_and_keep_same_named_check_runs() {
        use fabrica_core::convergence::summarize_check_runs;

        let mock = MockGhExecutor::new(vec![
            http_200_with_headers(
                "",
                r#"{"check_runs":[{"id":1,"name":"build","status":"completed","conclusion":"success"}]}"#,
            ),
            http_200_with_headers(
                "Link: <https://api.github.com/repos/octo/demo/commits/release%2Fv1/status?per_page=100&page=2>; rel=\"next\"\r\n",
                r#"{"statuses":[
                    {"id":1,"context":"build","state":"pending","created_at":"2026-12-12T00:00:00Z","updated_at":"2026-12-12T00:01:00Z"},
                    {"id":2,"context":"lint","state":"success"},
                    {"id":3,"context":"test","state":"failure","target_url":"https://example.org/actions/runs/42","description":"failed","updated_at":"2026-12-12T00:02:00Z"}
                ]}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"statuses":[
                    {"id":4,"context":"deploy","state":"error"},
                    {"id":5,"context":"other","state":"NEW_STATE"},
                    {"id":6,"context":"preview","state":"skipped"}
                ]}"#,
            ),
        ]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();
        let checks = client
            .get_check_runs_info("octo/demo", "release/v1", true)
            .await
            .unwrap();
        assert_eq!(checks.len(), 7);
        assert_eq!(checks[0].kind, CiCheckKind::CheckRun);
        let pending = &checks[1];
        assert_eq!(pending.name, "build");
        assert_eq!(pending.status, "in_progress");
        assert_eq!(pending.conclusion, None);
        assert_eq!(
            pending.started_at,
            Some("2026-12-12T00:00:00Z".parse().unwrap())
        );
        assert_eq!(pending.completed_at, None);
        for check in &checks[1..] {
            assert_eq!(check.kind, CiCheckKind::CommitStatus);
            assert_eq!(check.run_id, None);
            assert_eq!(check.run_attempt, 1);
        }
        for (check, conclusion) in
            checks[2..]
                .iter()
                .zip(["success", "failure", "error", "new_state"])
        {
            assert_eq!(check.status, "completed");
            assert_eq!(check.conclusion.as_deref(), Some(conclusion));
        }
        assert_eq!(checks[3].id, 3);
        assert_eq!(checks[3].description.as_deref(), Some("failed"));
        assert_eq!(
            checks[3].details_url.as_deref(),
            Some("https://example.org/actions/runs/42")
        );
        assert_eq!(
            checks[3].completed_at,
            Some("2026-12-12T00:02:00Z".parse().unwrap())
        );
        let summary = summarize_check_runs(&checks);
        assert!(!summary.all_terminal);
        assert_eq!(summary.failed_checks.len(), 4);
        let calls = client.executor.calls.lock().unwrap();
        assert!(
            calls[1]
                .args
                .iter()
                .any(|arg| arg == "/repos/octo/demo/commits/release%2Fv1/status?per_page=100")
        );
        assert!(calls[2].args.iter().any(|arg| arg.ends_with("&page=2")));
    }

    #[tokio::test]
    async fn merge_reads_bypass_polling_etags_and_refresh_permissions() {
        let mut responses = Vec::new();
        for permission in ["write", "read"] {
            responses.extend([
                http_200_with_headers("ETag: \"runs\"\r\n", r#"{"check_runs":[]}"#),
                http_200_with_headers("ETag: \"statuses\"\r\n", r#"{"statuses":[]}"#),
                http_200_with_headers(
                    "ETag: \"permission\"\r\n",
                    &format!(r#"{{"permission":"{permission}"}}"#),
                ),
            ]);
        }
        let client = check_client(responses);
        for mode in [CiReadMode::Poll, CiReadMode::Uncached] {
            client
                .get_check_runs_info_with_mode("octo/demo", "abc", true, mode)
                .await
                .unwrap();
            assert_eq!(
                client
                    .user_has_write_permission("octo/demo", "reviewer")
                    .await
                    .unwrap(),
                mode == CiReadMode::Poll
            );
        }
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 6);
        assert!(calls[3..].iter().all(|call| {
            !call
                .args
                .iter()
                .any(|arg| arg.starts_with("If-None-Match:"))
        }));
    }

    #[tokio::test]
    async fn review_ci_rejects_truncated_pages_and_denied_required_statuses() {
        let empty = http_200_with_headers("", r#"{"check_runs":[]}"#);
        let client = check_client(vec![
            http_200_with_headers("", r#"{"total_count":1,"check_runs":[]}"#),
            empty.clone(),
            http_200_with_headers("", r#"{"total_count":1,"statuses":[]}"#),
            empty,
            forbidden_response(
                "",
                r#"{"message":"Resource not accessible by integration"}"#,
            ),
        ]);
        let read = || {
            client.get_check_runs_info_with_mode(
                "octo/demo",
                "abc",
                true,
                CiReadMode::RequireComplete,
            )
        };
        assert!(matches!(read().await, Err(GhError::Pagination(_))));
        assert!(matches!(read().await, Err(GhError::Pagination(_))));
        assert!(matches!(
            read().await,
            Err(GhError::ApiStatus {
                status_code: 403,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn merge_reads_reprobe_commit_statuses_and_only_fall_back_on_missing_access() {
        let runs = http_200_with_headers(
            "",
            r#"{"check_runs":[{"id":1,"name":"ci","status":"completed","conclusion":"success"}]}"#,
        );
        let statuses = http_200_with_headers(
            "",
            r#"{"statuses":[{"id":2,"context":"lint","state":"failure"}]}"#,
        );
        let saml = r#"{"message":"Resource protected by organization SAML enforcement."}"#;
        let telemetry = Arc::new(Recorder::default());
        let client = check_client(vec![
            runs.clone(),
            forbidden_response(
                "",
                r#"{"message":"Resource not accessible by integration"}"#,
            ),
            runs.clone(),
            runs.clone(),
            forbidden_response("", saml),
            runs.clone(),
            statuses.clone(),
            runs,
            statuses,
        ])
        .with_telemetry(telemetry.clone(), CorrelationContext::default());
        let read =
            || client.get_check_runs_info_with_mode("octo/demo", "abc", true, CiReadMode::Uncached);

        let checks = read().await.unwrap();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "ci");
        assert_eq!(
            telemetry.0.lock().unwrap()[0].event,
            events::CI_STATUSES_PERMISSION_MISSING
        );
        assert_eq!(
            client
                .get_check_runs_info("octo/demo", "abc", true)
                .await
                .unwrap(),
            checks
        );
        assert_eq!(client.executor.status_requests(), 1);
        assert!(matches!(
            read().await,
            Err(GhError::ApiStatus { status_code: 403, message }) if message == saml
        ));
        let restored = read().await.unwrap();
        assert_eq!(restored[1].kind, CiCheckKind::CommitStatus);
        assert_eq!(restored[1].conclusion.as_deref(), Some("failure"));
        let polled = client
            .get_check_runs_info("octo/demo", "abc", true)
            .await
            .unwrap();
        assert_eq!(polled, restored);
        assert_eq!(client.executor.status_requests(), 4);
    }

    #[tokio::test]
    async fn commit_status_poll_reuses_independent_etags_on_304() {
        let not_modified = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 304 Not Modified\r\n\r\n".into(),
            stderr: String::new(),
        };
        let mock = MockGhExecutor::new(vec![
            http_200_with_headers("ETag: \"runs\"\r\n", r#"{"check_runs":[]}"#),
            http_200_with_headers(
                "ETag: \"statuses\"\r\n",
                r#"{"statuses":[{"id":1,"context":"ci","state":"failure"}]}"#,
            ),
            not_modified.clone(),
            not_modified.clone(),
            not_modified,
        ]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();
        let sha = "a".repeat(40);
        let first = client
            .get_check_runs_info("octo/demo", &sha, true)
            .await
            .unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(
            client
                .get_check_runs_info("octo/demo", &sha, true)
                .await
                .unwrap(),
            first
        );
        let runs_only = client
            .get_check_runs_info("octo/demo", &sha, false)
            .await
            .unwrap();
        assert_eq!(runs_only, []);
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 5);
        assert!(
            calls[2]
                .args
                .iter()
                .any(|arg| arg == "If-None-Match: \"runs\"")
        );
        assert!(
            calls[3]
                .args
                .iter()
                .any(|arg| arg == "If-None-Match: \"statuses\"")
        );
    }

    #[tokio::test]
    async fn commit_status_retries_secondary_limit_without_hiding_failure() {
        let client = check_client(vec![
            http_200_with_headers("", r#"{"check_runs":[]}"#),
            forbidden_response(
                "",
                r#"{"message":"You have exceeded a Secondary Rate LIMIT. Please wait."}"#,
            ),
            http_200_with_headers(
                "",
                r#"{"statuses":[{"id":2,"context":"lint","state":"failure"}]}"#,
            ),
        ]);
        let checks = client
            .get_check_runs_info("octo/demo", "main", true)
            .await
            .unwrap();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].kind, CiCheckKind::CommitStatus);
        assert_eq!(checks[0].conclusion.as_deref(), Some("failure"));
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<LogRecord>>);
    impl TelemetrySink for Recorder {
        fn emit(&self, record: LogRecord) {
            self.0.lock().unwrap().push(record);
        }
    }

    #[tokio::test]
    async fn commit_status_forbidden_warns_once_per_client_and_only_for_statuses() {
        let telemetry = Arc::new(Recorder::default());
        let corr = CorrelationContext {
            repo: "octo/demo".into(),
            agent: "example[bot]".into(),
            ..Default::default()
        };
        let runs = http_200_with_headers(
            "",
            r#"{"check_runs":[{"id":1,"name":"ci","status":"completed","conclusion":"success"}]}"#,
        );
        for body in [
            r#"{"message":"Resource protected by organization SAML enforcement."}"#,
            r#"{"message":"This installation has been suspended."}"#,
            r#"{"message":"Forbidden","detail":"Resource not accessible by integration"}"#,
            r#"{"message":false}"#,
            "{}",
            "Resource not accessible by integration",
        ] {
            let client = check_client(vec![runs.clone(), forbidden_response("", body)])
                .with_telemetry(telemetry.clone(), corr.clone());
            assert!(matches!(
                client.get_check_runs_info(&corr.repo, "main", true).await,
                Err(GhError::ApiStatus { status_code: 403, message }) if message == body
            ));
        }
        let mut responses = vec![runs.clone()];
        let limited = forbidden_response("", r#"{"message":"Secondary rate limit exceeded"}"#);
        responses.extend((0..=MAX_RATE_LIMIT_RETRIES).map(|_| limited.clone()));
        let client = check_client(responses).with_telemetry(telemetry.clone(), corr.clone());
        assert!(matches!(
            client.get_check_runs_info(&corr.repo, "main", true).await,
            Err(GhError::ApiStatus {
                status_code: 429,
                ..
            })
        ));
        assert!(client.executor.responses.lock().unwrap().is_empty());
        assert!(telemetry.0.lock().unwrap().is_empty());

        for body in [
            r#"{"message":"Resource not accessible by integration"}"#,
            r#"{"message":"Resource not accessible by personal access token"}"#,
        ] {
            let forbidden = forbidden_response("", body);
            let client = check_client(vec![
                forbidden.clone(),
                runs.clone(),
                forbidden.clone(),
                runs.clone(),
                runs.clone(),
                forbidden,
                runs.clone(),
            ])
            .with_telemetry(telemetry.clone(), corr.clone());
            let warnings = telemetry.0.lock().unwrap().len();
            assert!(matches!(
                client.get_check_runs_info(&corr.repo, "main", true).await,
                Err(GhError::ApiStatus {
                    status_code: 403,
                    ..
                })
            ));
            assert_eq!(telemetry.0.lock().unwrap().len(), warnings);
            let checks = client
                .get_check_runs_info(&corr.repo, "main", true)
                .await
                .unwrap();
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].name, "ci");
            assert_eq!(telemetry.0.lock().unwrap().len(), warnings + 1);
            for (repo, git_ref, probes) in [
                ("OCTO/Demo", "topic", 1),
                ("octo/other", "main", 2),
                ("octo/demo", "main", 2),
            ] {
                assert_eq!(
                    client
                        .get_check_runs_info(repo, git_ref, true)
                        .await
                        .unwrap(),
                    checks
                );
                assert_eq!(client.executor.status_requests(), probes);
            }
            assert_eq!(client.executor.calls.lock().unwrap().len(), 7);
            assert_eq!(telemetry.0.lock().unwrap().len(), warnings + 1);
        }
        let records = telemetry.0.lock().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].event, events::CI_STATUSES_PERMISSION_MISSING);
        assert_eq!(records[0].level, LogLevel::Warn);
        assert_eq!(records[0].repo, corr.repo);
        assert_eq!(records[0].fields["actor"], corr.agent);
        assert_eq!(records[0].fields["fallback"], "check_runs_only");
    }

    #[tokio::test]
    async fn commit_status_app_probes_without_advertised_access_and_after_each_renewal() {
        let provider = Arc::new(AgentAppTokenProvider::new(
            "42",
            "unused.pem",
            "octo/demo",
            Arc::new(std::sync::RwLock::new(SecretRedactor::new())),
        ));
        let runs = http_200_with_headers("", r#"{"check_runs":[]}"#);
        let statuses = http_200_with_headers(
            "",
            r#"{"statuses":[{"id":2,"context":"lint","state":"failure"}]}"#,
        );
        let denied = forbidden_response(
            "",
            r#"{"message":"Resource not accessible by integration"}"#,
        );
        let client = GhClient::with_executor_and_agent_app(
            MockGhExecutor::new(vec![
                runs.clone(),
                statuses.clone(),
                runs.clone(),
                denied.clone(),
                runs.clone(),
                runs.clone(),
                denied,
                runs.clone(),
                runs,
                statuses,
            ]),
            provider.clone(),
            SecretRedactor::new(),
        );
        let poll = || client.get_check_runs_info("octo/demo", "main", true);
        provider.install_test_token(false).await;
        let public = poll().await.unwrap();
        assert_eq!(public[0].conclusion.as_deref(), Some("failure"));
        for (probes, restored_access) in [(2, false), (3, true)] {
            for _ in 0..2 {
                assert_eq!(poll().await.unwrap(), []);
                assert_eq!(client.executor.status_requests(), probes);
            }
            provider.install_test_token(restored_access).await;
        }
        assert_eq!(poll().await.unwrap(), public);
        assert_eq!(client.executor.status_requests(), 4);
        assert_eq!(client.executor.calls.lock().unwrap().len(), 10);
    }

    #[tokio::test]
    async fn commit_status_errors_other_than_permission_denial_fail_closed() {
        let runs = http_200_with_headers("", r#"{"check_runs":[]}"#);
        let rate_limited = forbidden_response(
            "X-RateLimit-Remaining: 0\r\n",
            r#"{"message":"Resource not accessible by integration"}"#,
        );
        let mut responses = vec![
            runs.clone(),
            GhCommandOutput {
                status_code: 1,
                stdout: "HTTP/2.0 404 Not Found\r\n\r\n{}".into(),
                stderr: String::new(),
            },
            runs.clone(),
            http_200_with_headers("", "{}"),
            runs.clone(),
        ];
        responses.extend((0..=MAX_RATE_LIMIT_RETRIES).map(|_| rate_limited.clone()));
        responses.push(runs.clone());
        responses.extend((0..=MAX_RATE_LIMIT_RETRIES).map(|_| GhCommandOutput {
            status_code: 1,
            stdout: "HTTP/2.0 503 Service Unavailable\r\n\r\n{}".into(),
            stderr: String::new(),
        }));
        responses.extend([
            runs.clone(),
            forbidden_response("", r#"{"message":"Forbidden"}"#),
            runs,
            http_200_with_headers(
                "",
                r#"{"statuses":[{"id":2,"context":"lint","state":"failure"}]}"#,
            ),
        ]);
        let client =
            GhClient::with_executor(MockGhExecutor::new(responses), None, SecretRedactor::new())
                .without_sleep();
        assert!(matches!(
            client.get_check_runs_info("octo/demo", "main", true).await,
            Err(GhError::ApiStatus {
                status_code: 404,
                ..
            })
        ));
        assert!(matches!(
            client.get_check_runs_info("octo/demo", "main", true).await,
            Err(GhError::Json(_))
        ));
        for expected in [429, 503, 403] {
            assert!(matches!(
                client.get_check_runs_info("octo/demo", "main", true).await,
                Err(GhError::ApiStatus { status_code, .. }) if status_code == expected
            ));
        }
        let recovered = client
            .get_check_runs_info("octo/demo", "main", true)
            .await
            .unwrap();
        assert_eq!(recovered[0].conclusion.as_deref(), Some("failure"));
        assert_eq!(
            client.executor.status_requests(),
            6 + 2 * MAX_RATE_LIMIT_RETRIES as usize
        );
    }

    #[tokio::test]
    async fn check_runs_envelope_pagination_aggregates_all_pages() {
        let sha = "a".repeat(40);
        let p1 = http_200_with_headers(
            &format!(
                "Link: <https://api.github.com/repos/example-org/example-repo/commits/{sha}/check-runs?per_page=100&page=2>; rel=\"next\"\r\n"
            ),
            r#"{"total_count":2,"check_runs":[{"id":1,"name":"CI Page 1","status":"completed","conclusion":"success"}]}"#,
        );
        let p2 = http_200_with_headers(
            "",
            r#"{"total_count":2,"check_runs":[{"id":2,"name":"CI Page 2","status":"completed","conclusion":"failure","details_url":"https://github.com/example-org/example-repo/actions/runs/98765/job/2"}]}"#,
        );
        let p1_info = p1.clone();
        let p2_info = p2.clone();

        let mock = MockGhExecutor::new(vec![p1, p2, p1_info, p2_info]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let checks = client
            .get_pr_checks("example-org/example-repo", &sha)
            .await
            .unwrap();
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].name, "CI Page 1");
        assert_eq!(checks[1].name, "CI Page 2");

        let infos = client
            .get_check_runs_info("example-org/example-repo", &sha, false)
            .await
            .unwrap();
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[1].run_id, Some(98_765));
    }

    #[tokio::test]
    async fn review_threads_use_comment_51_for_feedback_in_both_reply_orders() {
        use fabrica_core::convergence::{
            actionable_unresolved_review_threads, build_stage5a_feedback_entries,
        };
        use serde_json::json;

        let thread = |id: &str, author: &str| {
            let nodes: Vec<_> = (1..=50)
                .map(|n| {
                    json!({
                        "id": format!("{id}-{n}"), "databaseId": n,
                        "author": {"login": author}, "body": format!("comment {n}")
                    })
                })
                .collect();
            json!({"id": id, "isResolved": false, "comments": {
                "totalCount": 51, "nodes": nodes,
                "pageInfo": {"hasNextPage": true, "endCursor": format!("{id}-cursor")}
            }})
        };
        let first = json!({"data": {"repository": {"pullRequest": {"reviewThreads": {
            "pageInfo": {"hasNextPage": false},
            "nodes": [thread("correction", "writer[bot]"), thread("answered", "peer")]
        }}}}});
        let reply = |id: &str, author: &str| {
            let page = json!({"data": {"node": {"id": id, "comments": {
                "totalCount": 51, "pageInfo": {"hasNextPage": false},
                "nodes": [{
                    "id": format!("{id}-51"), "databaseId": 51, "commit": {"oid": "abc"},
                    "author": {"__typename": "Bot", "login": author}, "body": "latest reply"
                }]
            }}}});
            http_200_with_headers("", &page.to_string())
        };
        let mock = MockGhExecutor::new(vec![
            http_200_with_headers("", &first.to_string()),
            reply("correction", "peer"),
            reply("answered", "writer"),
        ]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();
        let threads = client
            .get_pr_review_threads("example/repo", 1)
            .await
            .unwrap();
        let actionable = actionable_unresolved_review_threads("writer[bot]", &threads);
        let feedback = build_stage5a_feedback_entries(&actionable, &[]);
        assert_eq!(feedback.expected_ids, ["correction"]);
        assert!(
            feedback.thread_entries[0]
                .body
                .ends_with("comment 50\n- @peer[bot]:\nlatest reply\n")
        );
        assert_eq!(threads.len(), 2);
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        for (thread, call) in threads.iter().zip(&calls[1..]) {
            assert!(
                thread
                    .comments
                    .iter()
                    .map(|c| c.database_id)
                    .eq((1..=51).map(Some))
            );
            assert_eq!(thread.comments[50].commit_id.as_deref(), Some("abc"));
            let body: serde_json::Value =
                serde_json::from_str(call.input_body.as_deref().unwrap()).unwrap();
            let query = body["query"].as_str().unwrap();
            assert!(query.contains("node(id: $threadId)"));
            assert!(query.contains("comments(first: 50, after: $after)"));
            assert_eq!(body["variables"]["threadId"], thread.id);
            assert_eq!(body["variables"]["after"], format!("{}-cursor", thread.id));
        }
    }

    #[tokio::test]
    async fn review_threads_reject_incomplete_comment_pages() {
        use serde_json::json;

        let first = |page_info: serde_json::Value| {
            let page = json!({"data": {"repository": {"pullRequest": {"reviewThreads": {
                "pageInfo": {"hasNextPage": false},
                "nodes": [{"id": "t", "comments": {
                    "totalCount": 3, "nodes": [{"id": "a"}], "pageInfo": page_info
                }}]
            }}}}});
            http_200_with_headers("", &page.to_string())
        };
        let more = json!({"hasNextPage": true, "endCursor": "next"});
        let continued = |info: &serde_json::Value, nodes: serde_json::Value| {
            let page = json!({"data": {"node": {"id": "t", "comments": {
                "totalCount": 3, "nodes": nodes, "pageInfo": info
            }}}});
            http_200_with_headers("", &page.to_string())
        };
        let done = json!({"hasNextPage": false});
        let one = json!([{"id": "b"}]);
        for (pages, cap) in [
            (vec![first(json!(null))], 2),
            (vec![first(json!({"hasNextPage": true}))], 2),
            (vec![first(more.clone())], 1),
            (vec![first(more.clone()), continued(&more, one.clone())], 3),
            (vec![first(more.clone()), continued(&done, one)], 2),
            (
                vec![
                    first(more.clone()),
                    continued(&done, json!([{"id": "a"}, {"id": "b"}])),
                ],
                2,
            ),
            (
                vec![
                    first(more),
                    http_200_with_headers("", r#"{"data":{"node":null}}"#),
                ],
                2,
            ),
        ] {
            let expected_calls = pages.len();
            let client =
                GhClient::with_executor(MockGhExecutor::new(pages), None, SecretRedactor::new())
                    .without_sleep()
                    .with_max_pagination_pages(cap);
            let result = client.get_pr_review_threads("example/repo", 1).await;
            assert!(
                matches!(result, Err(GhError::Pagination(_) | GhError::Json(_))),
                "{result:?}"
            );
            assert_eq!(client.executor.calls.lock().unwrap().len(), expected_calls);
        }
    }

    #[tokio::test]
    async fn get_pr_review_threads_paginates_via_graphql_cursor_and_enforces_page_cap() {
        let page1 = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":true,"endCursor":"CURSOR_1"},"nodes":[{"id":"PRRT_1","isResolved":false,"isOutdated":false,"path":"a.rs","line":1,"comments":{"pageInfo":{"hasNextPage":false},"totalCount":0,"nodes":[]}}]}}}}}"#,
        );
        let page2 = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":true,"endCursor":"CURSOR_2"},"nodes":[{"id":"PRRT_2","isResolved":true,"isOutdated":false,"path":"b.rs","line":2,"comments":{"pageInfo":{"hasNextPage":false},"totalCount":0,"nodes":[]}}]}}}}}"#,
        );
        let page3 = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":"CURSOR_3"},"nodes":[{"id":"PRRT_3","isResolved":false,"isOutdated":true,"path":"c.rs","line":3,"comments":{"pageInfo":{"hasNextPage":false},"totalCount":0,"nodes":[]}}]}}}}}"#,
        );

        let mock = MockGhExecutor::new(vec![page1, page2, page3]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let threads = client
            .get_pr_review_threads("example-org/example-repo", 55)
            .await
            .unwrap();
        assert_eq!(
            threads.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["PRRT_1", "PRRT_2", "PRRT_3"]
        );

        {
            let calls = client.executor.calls.lock().unwrap();
            assert_eq!(calls.len(), 3);
            let cursors: Vec<serde_json::Value> = calls
                .iter()
                .map(|c| {
                    let body: serde_json::Value =
                        serde_json::from_str(c.input_body.as_deref().unwrap()).unwrap();
                    body["variables"]["after"].clone()
                })
                .collect();
            assert_eq!(
                cursors,
                vec![
                    serde_json::Value::Null,
                    serde_json::json!("CURSOR_1"),
                    serde_json::json!("CURSOR_2"),
                ]
            );
        }

        // Enforce deterministic safety page cap on GraphQL reviewThreads.
        let cap_p1 = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":true,"endCursor":"C1"},"nodes":[]}}}}}"#,
        );
        let cap_p2 = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":true,"endCursor":"C2"},"nodes":[]}}}}}"#,
        );
        let capped_client = GhClient::with_executor(
            MockGhExecutor::new(vec![cap_p1, cap_p2]),
            None,
            SecretRedactor::new(),
        )
        .without_sleep()
        .with_max_pagination_pages(2);
        let err = capped_client
            .get_pr_review_threads("example-org/example-repo", 55)
            .await
            .unwrap_err();
        assert!(matches!(err, GhError::Pagination(_)));
        assert_eq!(capped_client.executor.calls.lock().unwrap().len(), 2);

        // Reject missing endCursor when hasNextPage is true.
        let missing_cursor = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":true,"endCursor":null},"nodes":[]}}}}}"#,
        );
        let bad_client = GhClient::with_executor(
            MockGhExecutor::new(vec![missing_cursor]),
            None,
            SecretRedactor::new(),
        )
        .without_sleep();
        let err = bad_client
            .get_pr_review_threads("example-org/example-repo", 55)
            .await
            .unwrap_err();
        assert!(matches!(err, GhError::Pagination(_)));
    }

    #[tokio::test]
    async fn rest_pagination_rejects_cross_host_links_loops_and_enforces_page_cap() {
        // 1. Cross-host Link URL rejected without issuing a second request.
        let cross_host = http_200_with_headers(
            "Link: <https://evil.example.com/repos/example-org/example-repo/pulls?page=2>; rel=\"next\"\r\n",
            "[]",
        );
        let client_cross = GhClient::with_executor(
            MockGhExecutor::new(vec![cross_host]),
            None,
            SecretRedactor::new(),
        )
        .without_sleep();
        let err = client_cross
            .list_open_pull_requests("example-org/example-repo")
            .await
            .unwrap_err();
        assert!(matches!(err, GhError::Pagination(_)));
        assert_eq!(client_cross.executor.calls.lock().unwrap().len(), 1);

        // 2. Unit-check scheme downgrade, port mismatch, protocol-relative, userinfo, and GHE base path.
        assert!(
            parse_next_link_endpoint(
                "<http://api.github.com/repos/o/r/issues?page=2>; rel=\"next\"",
                DEFAULT_GITHUB_API_BASE_URL
            )
            .is_err()
        );
        assert!(
            parse_next_link_endpoint(
                "<https://api.github.com:8443/repos/o/r/issues?page=2>; rel=\"next\"",
                DEFAULT_GITHUB_API_BASE_URL
            )
            .is_err()
        );
        assert!(
            parse_next_link_endpoint(
                "<//evil.example.com/repos/o/r/issues?page=2>; rel=\"next\"",
                DEFAULT_GITHUB_API_BASE_URL
            )
            .is_err()
        );
        assert!(
            parse_next_link_endpoint(
                "<https://attacker@api.github.com/repos/o/r/issues?page=2>; rel=\"next\"",
                DEFAULT_GITHUB_API_BASE_URL
            )
            .is_err()
        );
        assert_eq!(
            parse_next_link_endpoint(
                "<https://ghe.example.com/api/v3/repos/o/r/issues?labels=a,b&page=2>; rel=\"next\"",
                "https://ghe.example.com/api/v3"
            )
            .unwrap()
            .as_deref(),
            Some("/repos/o/r/issues?labels=a,b&page=2")
        );

        // 3. Self-looping next link rejected immediately.
        let looping = http_200_with_headers(
            "Link: <https://api.github.com/repos/example-org/example-repo/pulls?state=open&per_page=100>; rel=\"next\"\r\n",
            "[]",
        );
        let client_loop = GhClient::with_executor(
            MockGhExecutor::new(vec![looping]),
            None,
            SecretRedactor::new(),
        )
        .without_sleep();
        let err = client_loop
            .list_open_pull_requests("example-org/example-repo")
            .await
            .unwrap_err();
        assert!(matches!(err, GhError::Pagination(_)));
        assert_eq!(client_loop.executor.calls.lock().unwrap().len(), 1);

        // 4. Deterministic safety page cap halts without fetching page max+1.
        let p1 = http_200_with_headers(
            "Link: <https://api.github.com/repos/example-org/example-repo/pulls?state=open&per_page=100&page=2>; rel=\"next\"\r\n",
            "[]",
        );
        let p2 = http_200_with_headers(
            "Link: <https://api.github.com/repos/example-org/example-repo/pulls?state=open&per_page=100&page=3>; rel=\"next\"\r\n",
            "[]",
        );
        let client_cap = GhClient::with_executor(
            MockGhExecutor::new(vec![p1, p2]),
            None,
            SecretRedactor::new(),
        )
        .without_sleep()
        .with_max_pagination_pages(2);
        let err = client_cap
            .list_open_pull_requests("example-org/example-repo")
            .await
            .unwrap_err();
        assert!(matches!(err, GhError::Pagination(_)));
        assert_eq!(client_cap.executor.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn multipage_read_evicts_etag_cache_while_single_page_retains_304_caching() {
        let single_p1 = http_200_with_headers(
            "ETag: W/\"single-v1\"\r\n",
            r#"[{"number":1,"title":"PR 1","state":"open","head":{"ref":"b1","sha":"1111111111111111111111111111111111111111"},"base":{"ref":"main","sha":"0000000000000000000000000000000000000000"}}]"#,
        );
        let single_304 = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 304 Not Modified\r\nDate: Sun, 13 Dec 2026 19:01:00 GMT\r\nETag: W/\"single-v1\"\r\n\r\n".to_string(),
            stderr: String::new(),
        };
        let multi_p1 = http_200_with_headers(
            "ETag: W/\"multi-v2\"\r\nLink: <https://api.github.com/repos/example-org/example-repo/pulls?state=open&per_page=100&page=2>; rel=\"next\"\r\n",
            r#"[{"number":1,"title":"PR 1","state":"open","head":{"ref":"b1","sha":"1111111111111111111111111111111111111111"},"base":{"ref":"main","sha":"0000000000000000000000000000000000000000"}}]"#,
        );
        let multi_p2 = http_200_with_headers(
            "",
            r#"[{"number":2,"title":"PR 2","state":"open","head":{"ref":"b2","sha":"2222222222222222222222222222222222222222"},"base":{"ref":"main","sha":"0000000000000000000000000000000000000000"}}]"#,
        );
        let multi_next_p1 = multi_p1.clone();
        let multi_next_p2 = http_200_with_headers(
            "",
            r#"[{"number":2,"title":"PR 2","state":"open","head":{"ref":"b2","sha":"2222222222222222222222222222222222222222"},"base":{"ref":"main","sha":"0000000000000000000000000000000000000000"}},{"number":3,"title":"PR 3","state":"open","head":{"ref":"b3","sha":"3333333333333333333333333333333333333333"},"base":{"ref":"main","sha":"0000000000000000000000000000000000000000"}}]"#,
        );

        let empty_links = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"pr1":{
            "closingIssuesReferences":{"totalCount":0,"nodes":[],"pageInfo":{"hasNextPage":false}}
        }}}}"#,
        );
        let mock = MockGhExecutor::new(vec![
            single_p1,
            empty_links.clone(),
            single_304,
            forbidden_response("", r#"{"message":"unavailable"}"#),
            multi_p1,
            multi_p2,
            empty_links.clone(),
            multi_next_p1,
            multi_next_p2,
            empty_links,
        ]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        // Call 1: single page cached.
        let (prs1, r1) = client
            .list_open_pull_requests("example-org/example-repo")
            .await
            .unwrap();
        assert_eq!(prs1.len(), 1);
        assert!(!r1.from_cache);
        assert_eq!(prs1[0].closing_issues, Some(vec![]));

        // Call 2: hits 304 cache cleanly.
        let (prs2, r2) = client
            .list_open_pull_requests("example-org/example-repo")
            .await
            .unwrap();
        assert_eq!(prs2.len(), 1);
        assert!(r2.from_cache);
        assert_eq!(prs2[0].closing_issues, None);

        // Call 3: grows to 2 pages -> returns both pages and evicts ETag cache.
        let (prs3, r3) = client
            .list_open_pull_requests("example-org/example-repo")
            .await
            .unwrap();
        assert_eq!(prs3.len(), 2);
        assert!(!r3.from_cache);

        // Call 4: must NOT send If-None-Match on page 1 so PR #3 appended to page 2 is visible.
        let (prs4, _) = client
            .list_open_pull_requests("example-org/example-repo")
            .await
            .unwrap();
        assert_eq!(prs4.len(), 3);

        let calls = client.executor.calls.lock().unwrap();
        let calls: Vec<_> = calls
            .iter()
            .filter(|c| !c.args.contains(&"/graphql".to_string()))
            .collect();
        assert_eq!(calls.len(), 6);
        assert!(
            calls[1]
                .args
                .contains(&"If-None-Match: W/\"single-v1\"".to_string())
        );
        assert!(
            !calls[4]
                .args
                .iter()
                .any(|a| a.starts_with("If-None-Match:"))
        );
    }

    #[tokio::test]
    async fn full_100_item_page_boundary_does_not_mask_page_2_on_304_or_next_poll() {
        let endpoint = "/repos/example-org/example-repo/issues/249/timeline?per_page=100";
        let next_link = "Link: <https://api.github.com/repos/example-org/example-repo/issues/249/timeline?per_page=100&page=2>; rel=\"next\"\r\n";

        let full_page_1_events: Vec<serde_json::Value> = (0..100)
            .map(|idx| {
                if idx == 0 {
                    serde_json::json!({
                        "event": "unlabeled",
                        "label": { "name": "needs-triage" },
                        "actor": { "login": "human-1", "type": "User" },
                        "created_at": "2026-12-13T10:00:00Z"
                    })
                } else {
                    serde_json::json!({
                        "event": "labeled",
                        "label": { "name": format!("tag-{idx}") },
                        "actor": { "login": "agent-a", "type": "User" },
                        "created_at": "2026-12-13T10:01:00Z"
                    })
                }
            })
            .collect();
        let full_page_1_body = serde_json::to_string(&full_page_1_events).unwrap();
        let page_2_body = r#"[{"event":"unlabeled","label":{"name":"needs-triage"},"actor":{"login":"human-2","type":"User"},"created_at":"2026-12-13T12:00:00Z"}]"#;

        // 1. A full 100-item single page on get_paginated_list(..., true) must not be retained
        //    in the ETag cache, so the next poll fetches uncached and sees event 101 on page 2.
        {
            let poll1_p1 = http_200_with_headers("ETag: W/\"full-100\"\r\n", &full_page_1_body);
            let poll2_p1 = http_200_with_headers(next_link, &full_page_1_body);
            let poll2_p2 = http_200_with_headers("", page_2_body);

            let client = GhClient::with_executor(
                MockGhExecutor::new(vec![poll1_p1, poll2_p1, poll2_p2]),
                None,
                SecretRedactor::new(),
            )
            .without_sleep();

            let (first, _) = client
                .get_paginated_list::<RawTimelineEvent>(endpoint, true)
                .await
                .unwrap();
            assert_eq!(first.len(), 100);

            let (second, _) = client
                .get_paginated_list::<RawTimelineEvent>(endpoint, true)
                .await
                .unwrap();
            assert_eq!(second.len(), 101);
            assert_eq!(
                second[100].actor.as_ref().map(|a| a.login.as_str()),
                Some("human-2")
            );

            let calls = client.executor.calls.lock().unwrap();
            assert_eq!(calls.len(), 3);
            assert!(
                !calls[1]
                    .args
                    .iter()
                    .any(|a| a.starts_with("If-None-Match:")),
                "full 100-item page must not be retained in the ETag cache"
            );
        }

        // 2. If a 100-item single-page entry is already cached and page 1 returns 304 without a
        //    Link header, get_paginated must evict, re-fetch page 1 uncached, and return page 2.
        {
            let seed_100 = http_200_with_headers("ETag: W/\"cached-100\"\r\n", &full_page_1_body);
            let resp_304_no_link = GhCommandOutput {
                status_code: 0,
                stdout: "HTTP/2.0 304 Not Modified\r\nDate: Sun, 13 Dec 2026 19:02:00 GMT\r\nETag: W/\"cached-100\"\r\n\r\n".to_string(),
                stderr: String::new(),
            };
            let refetch_p1 = http_200_with_headers(next_link, &full_page_1_body);
            let refetch_p2 = http_200_with_headers("", page_2_body);

            let client = GhClient::with_executor(
                MockGhExecutor::new(vec![seed_100, resp_304_no_link, refetch_p1, refetch_p2]),
                None,
                SecretRedactor::new(),
            )
            .without_sleep();

            let _ = client
                .api_request("GET", endpoint, None, true)
                .await
                .unwrap();

            let (items, _) = client
                .get_paginated_list::<RawTimelineEvent>(endpoint, true)
                .await
                .unwrap();
            assert_eq!(items.len(), 101);
            assert_eq!(
                items[100].actor.as_ref().map(|a| a.login.as_str()),
                Some("human-2")
            );

            let calls = client.executor.calls.lock().unwrap();
            assert_eq!(calls.len(), 4);
            assert!(
                calls[1]
                    .args
                    .contains(&"If-None-Match: W/\"cached-100\"".to_string())
            );
            assert!(
                !calls[2]
                    .args
                    .iter()
                    .any(|a| a.starts_with("If-None-Match:"))
            );
        }

        // 3. If a 100-item cached entry returns 304 WITH a rel="next" Link header, the 304 branch
        //    must propagate the Link header, evict the cache entry, and fetch page 2 directly.
        {
            let seed_100 =
                http_200_with_headers("ETag: W/\"cached-100-link\"\r\n", &full_page_1_body);
            let resp_304_with_link = GhCommandOutput {
                status_code: 0,
                stdout: format!(
                    "HTTP/2.0 304 Not Modified\r\nDate: Sun, 13 Dec 2026 19:03:00 GMT\r\nETag: W/\"cached-100-link\"\r\n{next_link}\r\n"
                ),
                stderr: String::new(),
            };
            let page2 = http_200_with_headers("", page_2_body);
            let subsequent_p1 = http_200_with_headers("", "[]");

            let client = GhClient::with_executor(
                MockGhExecutor::new(vec![seed_100, resp_304_with_link, page2, subsequent_p1]),
                None,
                SecretRedactor::new(),
            )
            .without_sleep();

            let _ = client
                .api_request("GET", endpoint, None, true)
                .await
                .unwrap();

            let (items, _) = client
                .get_paginated_list::<RawTimelineEvent>(endpoint, true)
                .await
                .unwrap();
            assert_eq!(items.len(), 101);
            assert_eq!(
                items[100].actor.as_ref().map(|a| a.login.as_str()),
                Some("human-2")
            );

            // Confirm cache entry was evicted so the subsequent request omits If-None-Match.
            let _ = client
                .api_request("GET", endpoint, None, true)
                .await
                .unwrap();

            let calls = client.executor.calls.lock().unwrap();
            assert_eq!(calls.len(), 4);
            assert!(
                calls[1]
                    .args
                    .contains(&"If-None-Match: W/\"cached-100-link\"".to_string())
            );
            assert!(
                calls[2].args.contains(
                    &"/repos/example-org/example-repo/issues/249/timeline?per_page=100&page=2"
                        .to_string()
                )
            );
            assert!(
                !calls[3]
                    .args
                    .iter()
                    .any(|a| a.starts_with("If-None-Match:"))
            );
        }

        // 4. get_issue_unlabel_events never uses ETag caching, so a 100-event timeline followed
        //    by event 101 on page 2 always observes the new unlabel event without If-None-Match.
        {
            let poll1_p1 = http_200_with_headers("ETag: W/\"tl-100\"\r\n", &full_page_1_body);
            let poll2_p1 = http_200_with_headers(next_link, &full_page_1_body);
            let poll2_p2 = http_200_with_headers("", page_2_body);

            let client = GhClient::with_executor(
                MockGhExecutor::new(vec![poll1_p1, poll2_p1, poll2_p2]),
                None,
                SecretRedactor::new(),
            )
            .without_sleep();

            let first = client
                .get_issue_unlabel_events("example-org/example-repo", 249)
                .await
                .unwrap();
            assert_eq!(first.len(), 1);

            let second = client
                .get_issue_unlabel_events("example-org/example-repo", 249)
                .await
                .unwrap();
            assert_eq!(second.len(), 2);
            assert_eq!(second[1].actor.login, "human-2");

            let calls = client.executor.calls.lock().unwrap();
            assert_eq!(calls.len(), 3);
            assert!(
                !calls
                    .iter()
                    .any(|c| c.args.iter().any(|a| a.starts_with("If-None-Match:")))
            );
        }
    }

    #[tokio::test]
    async fn update_pull_request_patches_selected_fields_with_redaction_and_skips_noop() {
        let secret = "ghp_synthetic_pr_patch_secret_123456";
        let mut redactor = SecretRedactor::new();
        redactor.register(&SecretString::new(secret));

        let mock = MockGhExecutor::new(vec![
            http_200_with_headers("", r#"{"number":223}"#),
            http_200_with_headers("", r#"{"number":223}"#),
        ]);
        let client = GhClient::with_executor(mock, None, redactor).without_sleep();

        // Both None -> no API call issued.
        client
            .update_pull_request("example-org/example-repo", 223, None, None)
            .await
            .unwrap();
        assert_eq!(client.executor.calls.lock().unwrap().len(), 0);

        // Title-only PATCH omits "body" and redacts secrets.
        client
            .update_pull_request(
                "example-org/example-repo",
                223,
                Some(&format!("feat(adr): add ADR 0014 ({secret})")),
                None,
            )
            .await
            .unwrap();

        // Title + body PATCH sends both redacted fields to PATCH /repos/{repo}/pulls/{pr}.
        client
            .update_pull_request(
                "example-org/example-repo",
                223,
                Some("feat(adr): add ADR 0014"),
                Some(&format!("## Summary\n\n- Clean bullet ({secret})\n")),
            )
            .await
            .unwrap();

        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);

        for call in calls.iter() {
            assert!(call.args.contains(&"PATCH".to_string()));
            assert!(
                call.args
                    .contains(&"/repos/example-org/example-repo/pulls/223".to_string())
            );
        }

        let p1: serde_json::Value =
            serde_json::from_str(calls[0].input_body.as_deref().unwrap()).unwrap();
        assert!(p1.get("body").is_none());
        let p1_title = p1["title"].as_str().unwrap();
        assert!(p1_title.contains("ADR 0014"));
        assert!(!p1_title.contains(secret));
        assert!(p1_title.contains("[REDACTED]"));

        let p2: serde_json::Value =
            serde_json::from_str(calls[1].input_body.as_deref().unwrap()).unwrap();
        assert_eq!(p2["title"].as_str(), Some("feat(adr): add ADR 0014"));
        let p2_body = p2["body"].as_str().unwrap();
        assert!(p2_body.contains("- Clean bullet"));
        assert!(!p2_body.contains(secret));
        assert!(p2_body.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn get_issue_states_batch_hydrates_blocked_by_and_paginates_over_25_blockers() {
        // Issue #10 has 27 blockers spanning 2 pages (25 on initial batch page + 2 on page 2,
        // including 1 duplicate node shifted across pages). Issue #11 has 3 total blockers with
        // only 1 visible node and 1 redacted null node -> 2 inaccessible cross-repo blockers.
        let page1_nodes: Vec<serde_json::Value> = (100..125)
            .map(|n| {
                serde_json::json!({
                    "number": n,
                    "state": "CLOSED",
                    "stateReason": "COMPLETED",
                    "repository": { "nameWithOwner": "example-org/example-repo" }
                })
            })
            .collect();
        let batch_body = serde_json::json!({
            "data": {
                "repository": {
                    "i10": {
                        "__typename": "Issue",
                        "state": "OPEN",
                        "stateReason": null,
                        "blockedBy": {
                            "totalCount": 27,
                            "pageInfo": { "hasNextPage": true, "endCursor": "CURSOR_P1" },
                            "nodes": page1_nodes
                        }
                    },
                    "i11": {
                        "__typename": "Issue",
                        "state": "OPEN",
                        "stateReason": null,
                        "blockedBy": {
                            "totalCount": 3,
                            "pageInfo": { "hasNextPage": false, "endCursor": null },
                            "nodes": [
                                {
                                    "number": 5,
                                    "state": "OPEN",
                                    "stateReason": null,
                                    "repository": { "nameWithOwner": "other-org/shared-lib" }
                                },
                                null
                            ]
                        }
                    }
                }
            }
        });
        let page2_body = serde_json::json!({
            "data": {
                "repository": {
                    "issue": {
                        "blockedBy": {
                            "totalCount": 27,
                            "pageInfo": { "hasNextPage": false, "endCursor": "CURSOR_P2" },
                            "nodes": [
                                // Duplicate shifted from page 1 must be deduplicated cleanly.
                                {
                                    "number": 124,
                                    "state": "CLOSED",
                                    "stateReason": "COMPLETED",
                                    "repository": { "nameWithOwner": "example-org/example-repo" }
                                },
                                {
                                    "number": 125,
                                    "state": "OPEN",
                                    "stateReason": null,
                                    "repository": { "nameWithOwner": "example-org/example-repo" }
                                },
                                {
                                    "number": 126,
                                    "state": "CLOSED",
                                    "stateReason": "NOT_PLANNED",
                                    "repository": { "nameWithOwner": "other-org/shared-lib" }
                                }
                            ]
                        }
                    }
                }
            }
        });

        let mock = MockGhExecutor::new(vec![
            http_200_with_headers("", &batch_body.to_string()),
            http_200_with_headers("", &page2_body.to_string()),
        ]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let states = client
            .get_issue_states_batch("example-org/example-repo", &[10, 11], true)
            .await
            .unwrap();

        let entry10 = states.get(&10).expect("issue #10");
        assert_eq!(entry10.state, LiveIssueState::Open);
        let bb10 = entry10.blocked_by.as_ref().expect("blocked_by for #10");
        assert_eq!(bb10.total_count, 27);
        assert!(!bb10.has_next_page);
        assert_eq!(bb10.nodes.len(), 27);
        assert_eq!(bb10.inaccessible_cross_repo_count(), 0);
        assert_eq!(bb10.nodes[25].number, 125);
        assert_eq!(bb10.nodes[25].state, LiveIssueState::Open);
        assert_eq!(bb10.nodes[26].number, 126);
        assert_eq!(
            bb10.nodes[26].repo_name_with_owner.as_deref(),
            Some("other-org/shared-lib")
        );
        assert_eq!(
            bb10.nodes[26].state,
            LiveIssueState::Closed {
                state_reason: Some(IssueStateReason::NotPlanned)
            }
        );

        let entry11 = states.get(&11).expect("issue #11");
        let bb11 = entry11.blocked_by.as_ref().expect("blocked_by for #11");
        assert_eq!(bb11.total_count, 3);
        assert_eq!(bb11.nodes.len(), 1);
        assert_eq!(bb11.inaccessible_cross_repo_count(), 2);

        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        let first_payload: serde_json::Value =
            serde_json::from_str(calls[0].input_body.as_deref().unwrap()).unwrap();
        let first_query = first_payload["query"].as_str().unwrap();
        assert!(first_query.contains("blockedBy(first: 25)"));
        assert!(first_query.contains("totalCount"));
        assert!(first_query.contains("nameWithOwner"));

        let second_payload: serde_json::Value =
            serde_json::from_str(calls[1].input_body.as_deref().unwrap()).unwrap();
        assert_eq!(second_payload["variables"]["number"], serde_json::json!(10));
        assert_eq!(
            second_payload["variables"]["after"],
            serde_json::json!("CURSOR_P1")
        );
    }

    #[tokio::test]
    async fn get_issue_states_batch_blocked_by_pagination_enforces_cap_and_cursor_guards() {
        // 1. Page cap enforced (max_pagination_pages = 2: batch page 1 + follow-up page 2 still hasNextPage).
        let batch_has_next = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"i10":{"__typename":"Issue","state":"OPEN","stateReason":null,"blockedBy":{"totalCount":60,"pageInfo":{"hasNextPage":true,"endCursor":"C1"},"nodes":[]}}}}}"#,
        );
        let follow_has_next = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"issue":{"blockedBy":{"totalCount":60,"pageInfo":{"hasNextPage":true,"endCursor":"C2"},"nodes":[]}}}}}"#,
        );
        let capped = GhClient::with_executor(
            MockGhExecutor::new(vec![batch_has_next.clone(), follow_has_next]),
            None,
            SecretRedactor::new(),
        )
        .without_sleep()
        .with_max_pagination_pages(2);
        let err = capped
            .get_issue_states_batch("example-org/example-repo", &[10], true)
            .await
            .unwrap_err();
        assert!(matches!(err, GhError::Pagination(_)));
        assert_eq!(capped.executor.calls.lock().unwrap().len(), 2);

        // 2. Repeated cursor loop rejected immediately.
        let follow_loop = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"issue":{"blockedBy":{"totalCount":60,"pageInfo":{"hasNextPage":true,"endCursor":"C1"},"nodes":[]}}}}}"#,
        );
        let looped = GhClient::with_executor(
            MockGhExecutor::new(vec![batch_has_next, follow_loop]),
            None,
            SecretRedactor::new(),
        )
        .without_sleep();
        let err = looped
            .get_issue_states_batch("example-org/example-repo", &[10], true)
            .await
            .unwrap_err();
        assert!(matches!(err, GhError::Pagination(_)));

        // 3. Missing endCursor when hasNextPage is true rejected.
        let missing_cursor = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"i10":{"__typename":"Issue","state":"OPEN","stateReason":null,"blockedBy":{"totalCount":30,"pageInfo":{"hasNextPage":true,"endCursor":null},"nodes":[]}}}}}"#,
        );
        let missing = GhClient::with_executor(
            MockGhExecutor::new(vec![missing_cursor]),
            None,
            SecretRedactor::new(),
        )
        .without_sleep();
        let err = missing
            .get_issue_states_batch("example-org/example-repo", &[10], true)
            .await
            .unwrap_err();
        assert!(matches!(err, GhError::Pagination(_)));
    }

    #[tokio::test]
    async fn get_issue_states_batch_rejects_missing_or_null_blocked_by_connection() {
        let missing_conn = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"i10":{"__typename":"Issue","state":"OPEN","stateReason":null}}}}"#,
        );
        let null_conn = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"i10":{"__typename":"Issue","state":"OPEN","stateReason":null,"blockedBy":null}}}}"#,
        );
        let partial_conn = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"i10":{"__typename":"Issue","state":"OPEN","stateReason":null,"blockedBy":{"nodes":[]}}}}}"#,
        );

        for (label, resp) in [
            ("missing blockedBy", missing_conn.clone()),
            ("null blockedBy", null_conn),
            (
                "partial blockedBy missing totalCount/pageInfo",
                partial_conn,
            ),
        ] {
            let client = GhClient::with_executor(
                MockGhExecutor::new(vec![resp]),
                None,
                SecretRedactor::new(),
            )
            .without_sleep();
            let err = client
                .get_issue_states_batch("example-org/example-repo", &[10], true)
                .await
                .expect_err(&format!(
                    "{label} must fail closed when include_blocked_by=true"
                ));
            assert!(
                matches!(err, GhError::Json(_)),
                "{label}: expected GhError::Json, got {err:?}"
            );
        }

        // When include_blocked_by=false, omitting blockedBy remains valid.
        let table_only = GhClient::with_executor(
            MockGhExecutor::new(vec![missing_conn]),
            None,
            SecretRedactor::new(),
        )
        .without_sleep();
        let hydrated = table_only
            .get_issue_states_batch("example-org/example-repo", &[10], false)
            .await
            .unwrap();
        assert_eq!(hydrated[&10].state, LiveIssueState::Open);
        assert!(hydrated[&10].blocked_by.is_none());
    }

    #[tokio::test]
    async fn sub_issue_attachment_uses_database_id_and_only_accepts_same_parent_duplicates() {
        let client = check_client(vec![http_200_with_headers("", "{}")]);
        assert!(
            client
                .add_sub_issue("example/demo", 42, 9001)
                .await
                .unwrap()
        );
        for message in [
            "Issue is already a sub-issue of this parent",
            "Issue may not contain duplicate sub-issues",
            "Issue may not contain duplicate sub-issues and Sub issue may only have one parent",
        ] {
            let client = check_client(vec![pr_rejected(422, message)]);
            let result = client.add_sub_issue("example/demo", 42, 9001).await;
            assert!(matches!(result, Ok(false)), "{message}: {result:?}");
        }
        for (expected, message) in [
            (422, "Issue is already a sub-issue of another parent"),
            (422, "Sub issue may only have one parent"),
            (422, "Invalid sub_issue_id"),
            (403, "Forbidden"),
        ] {
            let client = check_client(vec![pr_rejected(expected, message)]);
            let result = client.add_sub_issue("example/demo", 42, 9002).await;
            assert!(
                matches!(result, Err(GhError::ApiStatus { status_code, .. }) if status_code == expected),
                "{message}: {result:?}"
            );
        }
        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls[0].args[3], "POST");
        assert_eq!(calls[0].args[4], "/repos/example/demo/issues/42/sub_issues");
        assert_eq!(
            check_body(&calls[0]),
            serde_json::json!({"sub_issue_id": 9001})
        );
    }

    #[tokio::test]
    async fn sub_issues_unavailable_warns_once_across_reads_and_writes() {
        let telemetry = Arc::new(Recorder::default());
        let client = check_client(vec![
            pr_rejected(501, "Not Implemented"),
            http_200_with_headers(
                "",
                r#"{"default_branch":"main","owner":{"type":"Organization"}}"#,
            ),
            pr_rejected(404, "Not Found"),
            pr_rejected(410, "Gone"),
            http_200_with_headers(
                "",
                r#"{"errors":[{"message":"Field 'parent' doesn't exist on type 'Issue'"}]}"#,
            ),
        ])
        .with_telemetry(telemetry.clone(), CorrelationContext::default());
        for child in 9001..=9003 {
            assert!(
                !client
                    .add_sub_issue("example/demo", 42, child)
                    .await
                    .unwrap()
            );
        }
        assert_eq!(
            client.get_parent_chain("example/demo", 42).await.unwrap(),
            Vec::<u64>::new()
        );
        let records = telemetry.0.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].event, events::BACKLOG_CAPABILITY_UNAVAILABLE);
        assert_eq!(records[0].level, LogLevel::Warn);
        assert_eq!(records[0].repo, "example/demo");
        assert_eq!(records[0].fields["capability"], "sub_issues");
        assert_eq!(records[0].fields["repo_owner_type"], "Organization");
        assert_eq!(records[0].fields["fallback"], "fabrica:lineage");
        assert!(
            records[0].fields["details"]
                .as_str()
                .unwrap()
                .contains("501")
        );
    }

    #[tokio::test]
    async fn sub_issue_parent_chain_reads_at_most_three_ancestors_in_one_query() {
        for (issue, expected) in [
            (r#"{"parent":null}"#, vec![]),
            (r#"{"parent":{"number":7,"parent":null}}"#, vec![7]),
            (
                r#"{"parent":{"number":7,"parent":{"number":5,"parent":{"number":2}}}}"#,
                vec![7, 5, 2],
            ),
        ] {
            let body = format!(r#"{{"data":{{"repository":{{"issue":{issue}}}}}}}"#);
            let client = check_client(vec![http_200_with_headers("", &body)]);
            assert_eq!(
                client.get_parent_chain("example/demo", 42).await.unwrap(),
                expected
            );
            let calls = client.executor.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].args[3], "POST");
            assert_eq!(calls[0].args[4], "/graphql");
            let payload = check_body(&calls[0]);
            assert_eq!(
                payload["variables"],
                serde_json::json!({"owner":"example","name":"demo","number":42})
            );
            let query = payload["query"].as_str().unwrap();
            assert!(query.contains("parent { number parent { number parent { number } } }"));
            assert_eq!(query.matches("parent").count(), 3);
        }
    }

    #[tokio::test]
    async fn sub_issue_parent_chain_does_not_count_partial_or_denied_data_as_a_root() {
        for body in [
            r#"{"data":{"repository":{"issue":null}}}"#,
            r#"{"data":{"repository":{"issue":{"parent":{"number":7}}}}}"#,
            r#"{"data":{"repository":{"issue":{"parent":{"number":0,"parent":null}}}}}"#,
            r#"{"data":{"repository":{"issue":{"parent":null}}},"errors":[{"type":"FORBIDDEN","message":"parent not supported"}]}"#,
            r#"{"errors":[{"path":["repository","issue","parent"],"message":"Parent issue does not exist"}]}"#,
        ] {
            let client = check_client(vec![http_200_with_headers("", body)]);
            assert!(
                client.get_parent_chain("example/demo", 42).await.is_err(),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn add_blocked_by_and_remove_blocked_by_handle_idempotent_and_error_statuses() {
        let created = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 201 Created\r\nDate: Mon, 14 Dec 2026 20:00:00 GMT\r\n\r\n{}"
                .to_string(),
            stderr: String::new(),
        };
        let dup_422 = GhCommandOutput {
            status_code: 1,
            stdout: "HTTP/2.0 422 Unprocessable Entity\r\nDate: Mon, 14 Dec 2026 20:00:01 GMT\r\n\r\n{\"message\":\"Blocked by issue already exists\"}"
                .to_string(),
            stderr: String::new(),
        };
        let cycle_422 = GhCommandOutput {
            status_code: 1,
            stdout: "HTTP/2.0 422 Unprocessable Entity\r\nDate: Mon, 14 Dec 2026 20:00:02 GMT\r\n\r\n{\"message\":\"Cannot add circular dependency\"}"
                .to_string(),
            stderr: String::new(),
        };
        let removed = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Mon, 14 Dec 2026 20:00:03 GMT\r\n\r\n{}".to_string(),
            stderr: String::new(),
        };
        let missing_404 = GhCommandOutput {
            status_code: 1,
            stdout: "HTTP/2.0 404 Not Found\r\nDate: Mon, 14 Dec 2026 20:00:04 GMT\r\n\r\n{\"message\":\"Not Found\"}"
                .to_string(),
            stderr: String::new(),
        };

        let mock = MockGhExecutor::new(vec![created, dup_422, cycle_422, removed, missing_404]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        assert!(
            client
                .add_blocked_by("example-org/example-repo", 42, 9001)
                .await
                .unwrap()
        );
        assert!(
            !client
                .add_blocked_by("example-org/example-repo", 42, 9001)
                .await
                .unwrap()
        );
        let err = client
            .add_blocked_by("example-org/example-repo", 42, 9002)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            GhError::ApiStatus {
                status_code: 422,
                ..
            }
        ));

        assert!(
            client
                .remove_blocked_by("example-org/example-repo", 42, 9001)
                .await
                .unwrap()
        );
        assert!(
            !client
                .remove_blocked_by("example-org/example-repo", 42, 9001)
                .await
                .unwrap()
        );

        let calls = client.executor.calls.lock().unwrap();
        assert_eq!(calls.len(), 5);
        assert!(calls[0].args.contains(&"POST".to_string()));
        assert!(calls[0].args.contains(
            &"/repos/example-org/example-repo/issues/42/dependencies/blocked_by".to_string()
        ));
        let add_body: serde_json::Value =
            serde_json::from_str(calls[0].input_body.as_deref().unwrap()).unwrap();
        assert_eq!(add_body, serde_json::json!({ "issue_id": 9001 }));

        assert!(calls[3].args.contains(&"DELETE".to_string()));
        assert!(calls[3].args.contains(
            &"/repos/example-org/example-repo/issues/42/dependencies/blocked_by/9001".to_string()
        ));
    }

    #[tokio::test]
    async fn probe_work_graph_capabilities_detects_supported_and_owner_types() {
        let user_with_issue = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"owner":{"__typename":"User"},"issues":{"nodes":[{"blockedBy":{"totalCount":2}}]}}}}"#,
        );
        let org_empty_repo = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"owner":{"__typename":"Organization"},"issues":{"nodes":[]}}}}"#,
        );

        let client = GhClient::with_executor(
            MockGhExecutor::new(vec![user_with_issue, org_empty_repo]),
            None,
            SecretRedactor::new(),
        )
        .without_sleep();

        let caps_user = client
            .probe_work_graph_capabilities("alice/personal-repo")
            .await
            .unwrap();
        assert_eq!(caps_user.repo_owner_type, RepoOwnerType::User);
        assert!(caps_user.blocked_by);
        assert!(caps_user.blocked_by_unavailable_reason.is_none());

        let caps_org = client
            .probe_work_graph_capabilities("acme/org-repo")
            .await
            .unwrap();
        assert_eq!(caps_org.repo_owner_type, RepoOwnerType::Organization);
        assert!(caps_org.blocked_by);
        assert!(caps_org.blocked_by_unavailable_reason.is_none());
        assert_eq!(client.executor.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn probe_work_graph_capabilities_classifies_unsupported_blocked_by_and_resolves_owner() {
        let undefined_field = http_200_with_headers(
            "",
            r#"{"errors":[{"type":"undefinedField","path":["query","repository","issues","nodes","blockedBy"],"message":"Field 'blockedBy' doesn't exist on type 'Issue'"}]}"#,
        );
        let rest_repo_org = http_200_with_headers(
            "",
            r#"{"default_branch":"main","owner":{"type":"Organization"}}"#,
        );
        let null_blocked_by = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"owner":{"__typename":"User"},"issues":{"nodes":[{"blockedBy":null}]}}}}"#,
        );
        let feature_not_enabled = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"owner":{"__typename":"Organization"},"issues":{"nodes":[{"blockedBy":null}]}}},"errors":[{"path":["repository","issues","nodes",0,"blockedBy"],"message":"Issue dependencies are not enabled on this host"}]}"#,
        );

        let client = GhClient::with_executor(
            MockGhExecutor::new(vec![
                undefined_field,
                rest_repo_org,
                null_blocked_by,
                feature_not_enabled,
            ]),
            None,
            SecretRedactor::new(),
        )
        .without_sleep();

        let caps = client
            .probe_work_graph_capabilities("acme/legacy-ghes")
            .await
            .unwrap();
        assert_eq!(caps.repo_owner_type, RepoOwnerType::Organization);
        assert!(!caps.blocked_by);
        assert!(
            caps.blocked_by_unavailable_reason
                .as_deref()
                .is_some_and(|r| r.contains("blockedBy"))
        );

        let null_caps = client
            .probe_work_graph_capabilities("alice/null-host")
            .await
            .unwrap();
        assert_eq!(null_caps.repo_owner_type, RepoOwnerType::User);
        assert!(!null_caps.blocked_by);
        assert!(
            null_caps
                .blocked_by_unavailable_reason
                .as_deref()
                .is_some_and(|r| r.contains("null"))
        );

        let disabled_caps = client
            .probe_work_graph_capabilities("acme/disabled-host")
            .await
            .unwrap();
        assert_eq!(disabled_caps.repo_owner_type, RepoOwnerType::Organization);
        assert!(!disabled_caps.blocked_by);
        assert!(
            disabled_caps
                .blocked_by_unavailable_reason
                .as_deref()
                .is_some_and(|r| r.contains("not enabled"))
        );
    }

    #[tokio::test]
    async fn probe_work_graph_capabilities_propagates_non_capability_errors() {
        let repo_forbidden = http_200_with_headers(
            "",
            r#"{"data":null,"errors":[{"type":"FORBIDDEN","message":"Resource not accessible by integration"}]}"#,
        );
        let repo_not_found = http_200_with_headers(
            "",
            r#"{"data":{"repository":null},"errors":[{"type":"NOT_FOUND","path":["repository"],"message":"Could not resolve to a Repository"}]}"#,
        );
        let field_timeout = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"owner":{"__typename":"Organization"},"issues":{"nodes":[{"blockedBy":null}]}}},"errors":[{"type":"TIMEOUT","path":["repository","issues","nodes",0,"blockedBy"],"message":"Resolver timed out"}]}"#,
        );
        let field_rate_limited = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"owner":{"__typename":"Organization"},"issues":{"nodes":[{"blockedBy":null}]}}},"errors":[{"type":"RATE_LIMITED","path":["repository","issues","nodes",0,"blockedBy"],"message":"API rate limit exceeded"}]}"#,
        );
        let field_untyped_operational = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"owner":{"__typename":"Organization"},"issues":{"nodes":[{"blockedBy":null}]}}},"errors":[{"path":["repository","issues","nodes",0,"blockedBy"],"message":"Something went wrong while executing your query"}]}"#,
        );
        let field_service_unavailable = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"owner":{"__typename":"Organization"},"issues":{"nodes":[{"blockedBy":null}]}}},"errors":[{"type":"SERVICE_UNAVAILABLE","path":["repository","issues","nodes",0,"blockedBy"],"message":"blockedBy backend is not available"}]}"#,
        );
        let field_untyped_service_unavailable = http_200_with_headers(
            "",
            r#"{"data":{"repository":{"owner":{"__typename":"Organization"},"issues":{"nodes":[{"blockedBy":null}]}}},"errors":[{"path":["repository","issues","nodes",0,"blockedBy"],"message":"blockedBy backend is not available"}]}"#,
        );

        let client = GhClient::with_executor(
            MockGhExecutor::new(vec![
                repo_forbidden,
                repo_not_found,
                field_timeout,
                field_rate_limited,
                field_untyped_operational,
                field_service_unavailable,
                field_untyped_service_unavailable,
            ]),
            None,
            SecretRedactor::new(),
        )
        .without_sleep();

        let err = client
            .probe_work_graph_capabilities("acme/private")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            GhError::ApiStatus {
                status_code: 403,
                ..
            }
        ));

        let err = client
            .probe_work_graph_capabilities("acme/missing")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            GhError::ApiStatus {
                status_code: 404,
                ..
            }
        ));

        for repo in [
            "acme/timeout",
            "acme/rate-limited",
            "acme/untyped-operational",
            "acme/service-unavailable",
            "acme/untyped-service-unavailable",
        ] {
            let err = client
                .probe_work_graph_capabilities(repo)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    GhError::ApiStatus {
                        status_code: 422,
                        ..
                    }
                ),
                "field-scoped operational error on '{repo}' must propagate, got {err:?}"
            );
        }
    }
}
