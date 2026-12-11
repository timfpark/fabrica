use chrono::{DateTime, Utc};
use fabrica_core::agent::{AssignmentEventType, IssueAssignmentEvent};
use fabrica_core::diagnostics::{BacklogDiscoveryError, resolve_backlog_issue_number};
use fabrica_core::http::{
    HttpParseError, RateLimitInfo, compute_rate_limit_backoff, parse_gh_api_include_output,
};
use fabrica_core::routing::{Actor, TimelineUnlabelEvent};
use fabrica_core::secret::{SecretRedactor, SecretString};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::Command;

const MAX_RATE_LIMIT_RETRIES: u32 = 3;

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
}

#[derive(Debug, Clone, Deserialize)]
pub struct GhIssueComment {
    pub id: u64,
    #[serde(default)]
    pub user: Option<GhUser>,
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
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CheckRunsEnvelope {
    check_runs: Vec<GhCheckRun>,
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

/// Deterministic `gh` CLI client enforcing per-agent `GH_TOKEN` identity,
/// conditional `ETag`/`If-None-Match` requests, adaptive jittered rate-limit backoff,
/// and exposure of HTTP `Date` headers for ADR 0004 server-clock lock expiry.
pub struct GhClient<E: GhExecutor = SystemGhExecutor> {
    executor: E,
    gh_token: Option<SecretString>,
    redactor: SecretRedactor,
    etag_cache: Arc<Mutex<HashMap<String, CachedEntry>>>,
    sleep_enabled: bool,
}

impl GhClient<SystemGhExecutor> {
    pub fn new(gh_token: Option<SecretString>, redactor: SecretRedactor) -> Self {
        Self::with_executor(SystemGhExecutor, gh_token, redactor)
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
            gh_token,
            redactor,
            etag_cache: Arc::new(Mutex::new(HashMap::new())),
            sleep_enabled: true,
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
        let env_keys: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
        let (overrides, removals) = build_gh_subprocess_env(self.gh_token.as_ref(), &env_keys);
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
}
