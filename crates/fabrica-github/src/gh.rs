use crate::app::AgentAppTokenProvider;
use chrono::{DateTime, Utc};
use fabrica_core::agent::{
    AssignmentEventType, CreatedIssue, IssueAssignmentEvent, MergePullRequestResult,
};
use fabrica_core::attempt::{
    AuthorAssociation, NEEDS_HUMAN_LABEL, NeedsHumanUnlabelEvent, PrConversationComment,
};
use fabrica_core::backlog::{IssueStateReason, LiveIssueState};
use fabrica_core::config::MergeStrategy;
use fabrica_core::convergence::{
    CheckRunInfo, PrReview, PrReviewThread, PrReviewThreadComment, ReviewSubmissionOutcome,
    ReviewSubmissionRequest,
};
use fabrica_core::diagnostics::{BacklogDiscoveryError, resolve_backlog_issue_number};
use fabrica_core::http::{
    HttpParseError, RateLimitInfo, compute_rate_limit_backoff, parse_gh_api_include_output,
};
use fabrica_core::output::DiffSide;
use fabrica_core::routing::{Actor, TimelineUnlabelEvent};
use fabrica_core::secret::{SecretRedactor, SecretString};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::Command;

const MAX_RATE_LIMIT_RETRIES: u32 = 3;

/// Maximum number of issue/PR aliases requested in a single GraphQL batch query.
pub const ISSUE_STATE_BATCH_CHUNK_SIZE: usize = 50;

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
        cmd.args(args);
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

    #[error("{0}")]
    BacklogDiscovery(#[from] BacklogDiscoveryError),
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhIssue {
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
    #[serde(default)]
    pub review_decision: Option<String>,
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
    #[serde(default)]
    pub html_url: String,
    pub head: GhGitRef,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhGitRef {
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub sha: String,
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
            workflow_name: self.workflow_name,
            status: self.status,
            conclusion: self.conclusion,
            started_at: self.started_at,
            completed_at: self.completed_at,
            run_id: extracted_run_id,
            run_attempt: self.run_attempt.unwrap_or(1),
            runner_label: self.runner_label,
        }
    }
}

#[derive(Debug, Deserialize)]
struct CheckRunsEnvelope {
    check_runs: Vec<GhCheckRun>,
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
struct GraphqlReviewThreadsResponse {
    #[serde(default)]
    data: Option<GraphqlRepoData>,
}

#[derive(Debug, Deserialize)]
struct GraphqlRepoData {
    #[serde(default)]
    repository: Option<GraphqlPrData>,
}

#[derive(Debug, Deserialize)]
struct GraphqlPrData {
    #[serde(rename = "pullRequest", default)]
    pull_request: Option<GraphqlReviewThreadsNode>,
}

#[derive(Debug, Deserialize)]
struct GraphqlReviewThreadsNode {
    #[serde(rename = "reviewThreads", default)]
    review_threads: Option<GraphqlReviewThreadNodes>,
}

#[derive(Debug, Deserialize)]
struct GraphqlReviewThreadNodes {
    #[serde(default)]
    nodes: Vec<GraphqlReviewThread>,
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
    #[serde(default)]
    comments: Option<GraphqlThreadCommentNodes>,
}

#[derive(Debug, Deserialize)]
struct GraphqlThreadCommentNodes {
    #[serde(default)]
    nodes: Vec<GraphqlThreadComment>,
}

#[derive(Debug, Deserialize)]
struct GraphqlThreadComment {
    id: String,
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

#[derive(Debug, Deserialize)]
struct GraphqlActor {
    #[serde(rename = "__typename", default)]
    typename: Option<String>,
    login: String,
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

#[derive(Debug, Deserialize)]
struct GraphqlErrorEnvelope {
    #[serde(default)]
    errors: Vec<GraphqlErrorItem>,
}

#[derive(Debug, Deserialize)]
struct GraphqlIssueStateNode {
    #[serde(rename = "__typename", default)]
    typename: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(rename = "stateReason", default)]
    state_reason: Option<String>,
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
struct RawTimelineEvent {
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

#[derive(Debug, Deserialize)]
struct RepoInfoResponse {
    default_branch: String,
    #[serde(default)]
    has_issues: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct MergePrResponse {
    #[serde(default)]
    sha: String,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    message: String,
}

#[derive(Debug, Deserialize)]
struct CreatedIssueResponse {
    number: u64,
    #[serde(default)]
    html_url: String,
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

/// Deterministic `gh` CLI client enforcing per-agent `GH_TOKEN` or auto-refreshing GitHub App
/// identity, conditional `ETag`/`If-None-Match` requests, adaptive jittered rate-limit backoff,
/// and exposure of HTTP `Date` headers for ADR 0004 server-clock lock expiry.
pub struct GhClient<E: GhExecutor = SystemGhExecutor> {
    executor: E,
    auth: GhAuth,
    redactor: SecretRedactor,
    etag_cache: Arc<Mutex<HashMap<String, CachedEntry>>>,
    sleep_enabled: bool,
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
            redactor,
            etag_cache: Arc::new(Mutex::new(HashMap::new())),
            sleep_enabled: true,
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
            redactor,
            etag_cache: Arc::new(Mutex::new(HashMap::new())),
            sleep_enabled: true,
        }
    }

    /// Resolves the active `GH_TOKEN` (minting/refreshing when backed by an Agent GitHub App).
    pub async fn current_token(&self) -> Result<Option<SecretString>, GhError> {
        match &self.auth {
            GhAuth::StaticToken(tok) => Ok(tok.clone()),
            GhAuth::AgentApp(provider) => provider
                .current_token()
                .await
                .map(Some)
                .map_err(|e| GhError::SpawnFailed(self.redact(&e.to_string()))),
        }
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
        let env_keys: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
        let (overrides, removals) = build_gh_subprocess_env(token.as_ref(), &env_keys);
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
        let is_get = method.eq_ignore_ascii_case("GET");
        let cache_key = format!("{method}:{endpoint}");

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
                let redacted_payload = self.redact(&serialized);
                std::io::Write::write_all(&mut tmp, redacted_payload.as_bytes())
                    .map_err(|e| GhError::SpawnFailed(e.to_string()))?;
                args.push("--input".to_string());
                args.push(tmp.path().display().to_string());
                _temp_body_file = Some(tmp);
            }

            let output = self.run_raw(&args, None).await?;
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
                        || parsed.rate_limit.retry_after_seconds.is_some()));
            let is_transient_5xx = (500..600).contains(&parsed.status_code);

            if (is_rate_limited || is_transient_5xx) && attempt < MAX_RATE_LIMIT_RETRIES {
                let jitter = rand::random::<f64>();
                let delay = if is_rate_limited {
                    compute_rate_limit_backoff(
                        parsed.status_code,
                        &parsed.rate_limit,
                        now,
                        attempt,
                        jitter,
                    )
                } else {
                    let cap_ms = 500u64.saturating_mul(1u64 << attempt.min(6)).min(8_000);
                    let half = cap_ms / 2;
                    #[allow(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        clippy::cast_precision_loss
                    )]
                    let extra = ((jitter.clamp(0.0, 0.999_999)) * (half as f64)).floor() as u64;
                    Some(Duration::from_millis(half + extra))
                };
                if let Some(d) = delay {
                    self.sleep(d).await;
                }
                continue;
            }

            if parsed.status_code == 304
                && let Some(entry) = cached
            {
                return Ok(GhApiResponse {
                    status_code: 304,
                    body: entry.body,
                    etag: parsed.etag.or(Some(entry.etag)),
                    server_date: parsed.server_date,
                    rate_limit: parsed.rate_limit,
                    from_cache: true,
                });
            }

            if parsed.status_code >= 400 && !allowed_statuses.contains(&parsed.status_code) {
                return Err(GhError::ApiStatus {
                    status_code: parsed.status_code,
                    message: self.redact(parsed.body.trim()),
                });
            }

            if is_get
                && use_etag_cache
                && parsed.status_code < 400
                && let Some(etag) = &parsed.etag
            {
                self.etag_cache
                    .lock()
                    .expect("etag cache mutex poisoned")
                    .insert(
                        cache_key.clone(),
                        CachedEntry {
                            etag: etag.clone(),
                            body: parsed.body.clone(),
                        },
                    );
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
                self.sleep(delay).await;
            }

            return Ok(GhApiResponse {
                status_code: parsed.status_code,
                body: parsed.body,
                etag: parsed.etag,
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

    /// Lists open issues (excluding pull requests) matching `label` using conditional `ETag` polling.
    pub async fn list_open_issues_by_label(
        &self,
        repo: &str,
        label: &str,
    ) -> Result<(Vec<GhIssue>, GhApiResponse), GhError> {
        let encoded_label: String = url_encode_query_component(label);
        let endpoint =
            format!("/repos/{repo}/issues?state=open&labels={encoded_label}&per_page=100");
        let resp = self.api_request("GET", &endpoint, None, true).await?;
        let items: Vec<GhIssue> = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        let issues_only = items
            .into_iter()
            .filter(|item| item.pull_request.is_none())
            .collect();
        Ok((issues_only, resp))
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
    pub async fn get_issue_states_batch(
        &self,
        repo: &str,
        issue_numbers: &[u64],
    ) -> Result<HashMap<u64, LiveIssueState>, GhError> {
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
            // GitHub GraphQL `Int` is a signed 32-bit positive issue number; out-of-range
            // numbers cannot exist and would cause a GraphQL input validation error.
            if num == 0 || i32::try_from(num).is_err() {
                results.insert(num, LiveIssueState::Missing);
            } else {
                queryable.push(num);
            }
        }

        for chunk in queryable.chunks(ISSUE_STATE_BATCH_CHUNK_SIZE) {
            let mut aliases = Vec::with_capacity(chunk.len());
            let mut alias_set = HashSet::with_capacity(chunk.len());
            let mut fields = String::new();
            for &num in chunk {
                let alias = format!("i{num}");
                let _ = writeln!(
                    fields,
                    "    {alias}: issueOrPullRequest(number: {num}) {{ __typename ... on Issue {{ state stateReason }} }}"
                );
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
                    let is_item_not_found = err.error_type.as_deref() == Some("NOT_FOUND")
                        && err.path.len() == 2
                        && err.path[0].as_str() == Some("repository")
                        && err.path[1]
                            .as_str()
                            .is_some_and(|alias| alias_set.contains(alias));
                    !is_item_not_found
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
                let live_state = match repo_map.get(&alias).and_then(Option::as_ref) {
                    None => LiveIssueState::Missing,
                    Some(node) => match node.typename.as_deref() {
                        Some("PullRequest") => LiveIssueState::PullRequest,
                        Some("Issue") => match node.state.as_deref() {
                            Some(s) if s.eq_ignore_ascii_case("closed") => LiveIssueState::Closed {
                                state_reason: IssueStateReason::from_github_str(
                                    node.state_reason.as_deref(),
                                ),
                            },
                            Some(s) if s.eq_ignore_ascii_case("open") => LiveIssueState::Open,
                            other => {
                                return Err(GhError::Json(self.redact(&format!(
                                    "unexpected GraphQL Issue state {other:?} for #{num}"
                                ))));
                            }
                        },
                        other => {
                            return Err(GhError::Json(self.redact(&format!(
                                "unexpected GraphQL __typename {other:?} for #{num}"
                            ))));
                        }
                    },
                };
                results.insert(num, live_state);
            }
        }

        Ok(results)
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

    /// Resolves the repository's default branch name via `GET /repos/{owner}/{repo}`.
    pub async fn get_repo_default_branch(&self, repo: &str) -> Result<String, GhError> {
        let endpoint = format!("/repos/{repo}");
        let resp = self.api_request("GET", &endpoint, None, true).await?;
        let parsed: RepoInfoResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(parsed.default_branch)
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
        let endpoint = format!("/repos/{repo}/git/commits");
        let body = serde_json::json!({
            "tree": tree_sha,
            "parents": [],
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

    pub async fn get_issue_unlabel_events(
        &self,
        repo: &str,
        issue_number: u64,
    ) -> Result<Vec<TimelineUnlabelEvent>, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/timeline?per_page=100");
        let resp = self.api_request("GET", &endpoint, None, true).await?;
        let raw_events: Vec<RawTimelineEvent> = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;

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
        let endpoint = format!("/repos/{repo}/commits/{head_sha}/check-runs?per_page=100");
        let resp = self.api_request("GET", &endpoint, None, true).await?;
        let envelope: CheckRunsEnvelope = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(envelope.check_runs)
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

    /// Lists open issues (excluding pull requests) assigned to `assignee` using conditional `ETag` polling.
    pub async fn list_assigned_open_issues(
        &self,
        repo: &str,
        assignee: &str,
    ) -> Result<(Vec<GhIssue>, GhApiResponse), GhError> {
        let encoded = url_encode_query_component(assignee);
        let endpoint = format!("/repos/{repo}/issues?state=open&assignee={encoded}&per_page=100");
        let resp = self.api_request("GET", &endpoint, None, true).await?;
        let items: Vec<GhIssue> = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        let issues_only = items
            .into_iter()
            .filter(|item| item.pull_request.is_none())
            .collect();
        Ok((issues_only, resp))
    }

    /// Lists open pull requests in `repo` using conditional `ETag` polling.
    pub async fn list_open_pull_requests(
        &self,
        repo: &str,
    ) -> Result<(Vec<GhPullRequest>, GhApiResponse), GhError> {
        let endpoint = format!("/repos/{repo}/pulls?state=open&per_page=100");
        let resp = self.api_request("GET", &endpoint, None, true).await?;
        let prs: Vec<GhPullRequest> = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok((prs, resp))
    }

    /// Fetches issue conversation comments in chronological order.
    pub async fn get_issue_comments(
        &self,
        repo: &str,
        issue_number: u64,
    ) -> Result<Vec<GhIssueComment>, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/comments?per_page=100");
        let resp = self.api_request("GET", &endpoint, None, false).await?;
        serde_json::from_str(&resp.body).map_err(|e| GhError::Json(self.redact(&e.to_string())))
    }

    /// Fetches live uncached `assigned` / `unassigned` timeline events for ADR 0002 claim verification.
    pub async fn get_issue_assignment_events(
        &self,
        repo: &str,
        issue_number: u64,
    ) -> Result<Vec<IssueAssignmentEvent>, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}/timeline?per_page=100");
        let resp = self.api_request("GET", &endpoint, None, false).await?;
        let raw_events: Vec<RawTimelineEvent> = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;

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

    /// Opens a pull request via `POST /repos/{owner}/{repo}/pulls` with redacted title and body.
    pub async fn create_pull_request(
        &self,
        repo: &str,
        title: &str,
        body_markdown: &str,
        head: &str,
        base: &str,
    ) -> Result<GhCreatedPullRequest, GhError> {
        let endpoint = format!("/repos/{repo}/pulls");
        let body = serde_json::json!({
            "title": self.redact(title),
            "body": self.redact(body_markdown),
            "head": head,
            "base": base,
        });
        let resp = self
            .api_request("POST", &endpoint, Some(&body), false)
            .await?;
        serde_json::from_str(&resp.body).map_err(|e| GhError::Json(self.redact(&e.to_string())))
    }

    /// Fetches a pull request bypassing conditional `ETag` caching (for Stage 4 freshness checks
    /// and Stage 5c mergeability inspection).
    pub async fn get_pr_uncached(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> Result<GhPullRequest, GhError> {
        let endpoint = format!("/repos/{repo}/pulls/{pr_number}");
        let resp = self.api_request("GET", &endpoint, None, false).await?;
        serde_json::from_str(&resp.body).map_err(|e| GhError::Json(self.redact(&e.to_string())))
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
        let _ = self
            .api_request_allowing_statuses("DELETE", &endpoint, None, false, &[404])
            .await?;
        Ok(())
    }

    /// Lists pull request reviews uncached via `GET /repos/{owner}/{repo}/pulls/{pr}/reviews`.
    pub async fn get_pr_reviews(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<PrReview>, GhError> {
        let endpoint = format!("/repos/{repo}/pulls/{pr_number}/reviews?per_page=100");
        let resp = self.api_request("GET", &endpoint, None, false).await?;
        let raw: Vec<RawPrReview> = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(raw
            .into_iter()
            .map(|r| PrReview {
                id: r.id,
                author: r.user.map_or_else(|| "unknown".to_string(), |u| u.login),
                author_association: parse_author_association(r.author_association.as_deref()),
                state: r.state,
                commit_id: r.commit_id,
                body: r.body.unwrap_or_default(),
                submitted_at: r.submitted_at,
            })
            .collect())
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
        Ok(ReviewSubmissionOutcome::Submitted)
    }

    /// Lists pull request review threads (with resolution state and comments) via GraphQL.
    pub async fn get_pr_review_threads(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<PrReviewThread>, GhError> {
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| GhError::Json(format!("invalid repo '{repo}', expected owner/name")))?;
        let query = "
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100) {
        nodes {
          id
          isResolved
          isOutdated
          path
          line
          comments(first: 50) {
            nodes {
              id
              databaseId
              author { __typename login }
              authorAssociation
              body
              createdAt
            }
          }
        }
      }
    }
  }
}
";
        let payload = serde_json::json!({
            "query": query,
            "variables": {
                "owner": owner,
                "name": name,
                "number": pr_number,
            }
        });

        let resp = self
            .api_request("POST", "/graphql", Some(&payload), false)
            .await?;
        let parsed: GraphqlReviewThreadsResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;

        let nodes = parsed
            .data
            .and_then(|d| d.repository)
            .and_then(|r| r.pull_request)
            .and_then(|pr| pr.review_threads)
            .map_or_else(Vec::new, |rt| rt.nodes);

        Ok(nodes
            .into_iter()
            .map(|t| PrReviewThread {
                id: t.id,
                is_resolved: t.is_resolved,
                is_outdated: t.is_outdated,
                path: t.path,
                line: t.line,
                comments: t
                    .comments
                    .map_or_else(Vec::new, |c| c.nodes)
                    .into_iter()
                    .map(|c| PrReviewThreadComment {
                        id: c.id,
                        database_id: c.database_id,
                        author: c.author.map_or_else(
                            || "unknown".to_string(),
                            |a| {
                                if a.typename.as_deref() == Some("Bot")
                                    && !a.login.to_ascii_lowercase().ends_with("[bot]")
                                {
                                    format!("{}[bot]", a.login)
                                } else {
                                    a.login
                                }
                            },
                        ),
                        author_association: parse_author_association(
                            c.author_association.as_deref(),
                        ),
                        body: c.body,
                        created_at: c.created_at,
                    })
                    .collect(),
            })
            .collect())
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
        if let Ok(envelope) = serde_json::from_str::<GraphqlErrorEnvelope>(&resp.body)
            && !envelope.errors.is_empty()
        {
            let is_forbidden = envelope
                .errors
                .iter()
                .any(|e| e.error_type.as_deref() == Some("FORBIDDEN"));
            let messages: Vec<&str> = envelope
                .errors
                .iter()
                .map(|e| e.message.as_str())
                .filter(|m| !m.is_empty())
                .collect();
            let combined = if messages.is_empty() {
                "GraphQL resolveReviewThread returned errors".to_string()
            } else {
                messages.join("; ")
            };
            return Err(GhError::ApiStatus {
                status_code: if is_forbidden { 403 } else { 422 },
                message: self.redact(&combined),
            });
        }
        Ok(())
    }

    /// Fetches top-level PR conversation comments with `authorAssociation` for ADR 0003 attempt counting.
    pub async fn get_pr_conversation_comments(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<PrConversationComment>, GhError> {
        let raw = self.get_issue_comments(repo, pr_number).await?;
        Ok(raw
            .into_iter()
            .filter_map(|c| {
                let created_at = c.created_at?;
                Some(PrConversationComment {
                    id: c.id.to_string(),
                    author_login: c.user.map_or_else(|| "unknown".to_string(), |u| u.login),
                    author_association: parse_author_association(c.author_association.as_deref()),
                    created_at,
                    body: c.body.unwrap_or_default(),
                })
            })
            .collect())
    }

    /// Fetches `needs-human` `unlabeled` timeline events on a PR and verifies each actor's
    /// repository write/maintain/admin permission per ADR 0003 Section 4.
    pub async fn get_needs_human_unlabel_events(
        &self,
        repo: &str,
        pr_number: u64,
    ) -> Result<Vec<NeedsHumanUnlabelEvent>, GhError> {
        let endpoint = format!("/repos/{repo}/issues/{pr_number}/timeline?per_page=100");
        let resp = self.api_request("GET", &endpoint, None, false).await?;
        let raw_events: Vec<RawTimelineEvent> = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;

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
            .api_request_allowing_statuses("GET", &endpoint, None, true, &[403, 404])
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

    /// Fetches check runs for a commit SHA or branch ref as [`CheckRunInfo`] records.
    pub async fn get_check_runs_info(
        &self,
        repo: &str,
        git_ref: &str,
    ) -> Result<Vec<CheckRunInfo>, GhError> {
        let encoded = url_encode_query_component(git_ref);
        let endpoint = format!("/repos/{repo}/commits/{encoded}/check-runs?per_page=100");
        let resp = self.api_request("GET", &endpoint, None, true).await?;
        let envelope: CheckRunsEnvelope = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(envelope
            .check_runs
            .into_iter()
            .map(GhCheckRun::into_check_run_info)
            .collect())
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
    /// `expected_head_sha` and honoring `merge.strategy` and `merge.delete_branch` (ADR 0002).
    pub async fn merge_pull_request(
        &self,
        repo: &str,
        pr_number: u64,
        strategy: MergeStrategy,
        expected_head_sha: &str,
        head_branch: &str,
        delete_branch: bool,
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
            .api_request("PUT", &endpoint, Some(&payload), false)
            .await?;
        let parsed: MergePrResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        if !parsed.merged || parsed.sha.trim().is_empty() {
            return Err(GhError::ApiStatus {
                status_code: resp.status_code,
                message: self.redact(&format!(
                    "pull request merge did not complete: {}",
                    parsed.message
                )),
            });
        }

        let mut branch_deleted = false;
        if delete_branch && !head_branch.trim().is_empty() {
            let ref_path = format!("heads/{head_branch}");
            // 404/422 is benign (e.g., GitHub repo auto-delete already removed the head branch).
            let _ = self.delete_git_ref(repo, &ref_path).await?;
            branch_deleted = true;
        }

        Ok(MergePullRequestResult {
            merge_commit_sha: parsed.sha,
            merged_at: resp.server_date,
            branch_deleted,
        })
    }

    /// Explicitly closes a GitHub issue as `completed` via `PATCH /repos/{owner}/{repo}/issues/{n}`.
    pub async fn close_issue(&self, repo: &str, issue_number: u64) -> Result<(), GhError> {
        let endpoint = format!("/repos/{repo}/issues/{issue_number}");
        let payload = serde_json::json!({
            "state": "closed",
            "state_reason": "completed",
        });
        let _ = self
            .api_request("PATCH", &endpoint, Some(&payload), false)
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
        if !assignees.is_empty() {
            obj.insert("assignees".to_string(), serde_json::json!(assignees));
        }
        let payload = serde_json::Value::Object(obj);
        let resp = self
            .api_request("POST", &endpoint, Some(&payload), false)
            .await?;
        let parsed: CreatedIssueResponse = serde_json::from_str(&resp.body)
            .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
        Ok(CreatedIssue {
            number: parsed.number,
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

    /// Lists label names defined on `repo` (paginating up to 10 pages of 100 labels).
    pub async fn list_labels(&self, repo: &str) -> Result<Vec<String>, GhError> {
        let mut names = Vec::new();
        for page in 1..=10u32 {
            let endpoint = format!("/repos/{repo}/labels?per_page=100&page={page}");
            let resp = self.api_request("GET", &endpoint, None, false).await?;
            let batch: Vec<GhLabel> = serde_json::from_str(&resp.body)
                .map_err(|e| GhError::Json(self.redact(&e.to_string())))?;
            let count = batch.len();
            names.extend(batch.into_iter().map(|l| l.name));
            if count < 100 {
                break;
            }
        }
        Ok(names)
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

fn url_encode_query_component(raw: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct MockCall {
        args: Vec<String>,
        env_removals: Vec<String>,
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
    }

    impl GhExecutor for MockGhExecutor {
        fn exec(
            &self,
            args: &[String],
            _cwd: Option<&Path>,
            _env_overrides: &[(String, String)],
            env_removals: &[String],
        ) -> impl std::future::Future<Output = Result<GhCommandOutput, GhError>> + Send {
            self.calls.lock().unwrap().push(MockCall {
                args: args.to_vec(),
                env_removals: env_removals.to_vec(),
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
        assert_eq!(res1, ReviewSubmissionOutcome::Submitted);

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
            .get_check_runs_info("example-org/example-repo", &"a".repeat(40))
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
    async fn merge_pr_close_issue_and_create_issue_use_expected_endpoints() {
        let merge_resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:30:00 GMT\r\n\r\n\
{\"sha\":\"9999999999999999999999999999999999999999\",\"merged\":true,\"message\":\"Pull Request successfully merged\"}"
                .to_string(),
            stderr: String::new(),
        };
        let delete_ref_404 = GhCommandOutput {
            status_code: 1,
            stdout: "HTTP/2.0 404 Not Found\r\nDate: Thu, 10 Dec 2026 21:30:01 GMT\r\n\r\n{\"message\":\"Reference does not exist\"}"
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

        let mock = MockGhExecutor::new(vec![merge_resp, delete_ref_404, close_resp, create_resp]);
        let client = GhClient::with_executor(mock, None, SecretRedactor::new()).without_sleep();

        let merged = client
            .merge_pull_request(
                "example-org/example-repo",
                42,
                MergeStrategy::Squash,
                &"a".repeat(40),
                "issue/13-test",
                true,
            )
            .await
            .unwrap();
        assert_eq!(merged.merge_commit_sha, "9".repeat(40));
        assert!(merged.branch_deleted);
        assert!(merged.merged_at.is_some());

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
            calls[1].args.contains(
                &"/repos/example-org/example-repo/git/refs/heads/issue/13-test".to_string()
            )
        );
        assert!(
            calls[2]
                .args
                .contains(&"/repos/example-org/example-repo/issues/13".to_string())
        );
        assert!(
            calls[3]
                .args
                .contains(&"/repos/example-org/example-repo/issues".to_string())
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
    async fn get_pr_review_threads_normalizes_graphql_bot_actor_logins() {
        let resp = GhCommandOutput {
            status_code: 0,
            stdout: "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:45:00 GMT\r\n\r\n\
{\"data\":{\"repository\":{\"pullRequest\":{\"reviewThreads\":{\"nodes\":[{\"id\":\"PRRT_1\",\"isResolved\":false,\"isOutdated\":false,\"path\":\"src/lib.rs\",\"line\":10,\"comments\":{\"nodes\":[{\"id\":\"PRRC_1\",\"databaseId\":1,\"author\":{\"__typename\":\"Bot\",\"login\":\"fabrica-alejandro\"},\"authorAssociation\":\"NONE\",\"body\":\"Addressed\",\"createdAt\":\"2026-12-10T21:44:00Z\"},{\"id\":\"PRRC_2\",\"databaseId\":2,\"author\":{\"__typename\":\"User\",\"login\":\"alice\"},\"authorAssociation\":\"MEMBER\",\"body\":\"Thanks\",\"createdAt\":\"2026-12-10T21:44:30Z\"}]}}]}}}}}"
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
            )
            .await
            .unwrap();

        assert_eq!(states.get(&10), Some(&LiveIssueState::Open));
        assert_eq!(
            states.get(&11),
            Some(&LiveIssueState::Closed {
                state_reason: Some(IssueStateReason::Completed),
            })
        );
        assert_eq!(
            states.get(&12),
            Some(&LiveIssueState::Closed { state_reason: None })
        );
        assert_eq!(
            states.get(&13),
            Some(&LiveIssueState::Closed {
                state_reason: Some(IssueStateReason::NotPlanned),
            })
        );
        assert_eq!(
            states.get(&14),
            Some(&LiveIssueState::Closed {
                state_reason: Some(IssueStateReason::Duplicate),
            })
        );
        assert_eq!(states.get(&15), Some(&LiveIssueState::PullRequest));
        assert_eq!(states.get(&16), Some(&LiveIssueState::Missing));
        assert_eq!(states.get(&17), Some(&LiveIssueState::Missing));
        assert_eq!(states.get(&0), Some(&LiveIssueState::Missing));
        assert_eq!(states.get(&u64::MAX), Some(&LiveIssueState::Missing));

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
            .get_issue_states_batch("example-org/example-repo", &[])
            .await
            .unwrap();
        assert!(empty.is_empty());
        assert_eq!(client.executor.calls.lock().unwrap().len(), 0);

        let states = client
            .get_issue_states_batch("example-org/example-repo", &numbers)
            .await
            .unwrap();
        assert_eq!(states.len(), total);
        assert_eq!(states.get(&1), Some(&LiveIssueState::Open));
        assert_eq!(states.get(&(total as u64)), Some(&LiveIssueState::Open));
        assert_eq!(
            states.get(&2),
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
            .get_issue_states_batch("example-org/example-repo", &[10])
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
            .get_issue_states_batch("example-org/example-repo", &[10])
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
            .get_issue_states_batch("example-org/example-repo", &[10])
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
            .get_issue_states_batch("example-org/example-repo", &[10])
            .await
            .unwrap_err();
        assert!(matches!(err, GhError::Json(_)));
    }
}
