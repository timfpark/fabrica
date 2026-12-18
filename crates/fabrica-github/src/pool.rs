use crate::app::{
    AgentAppCapabilities, DEFAULT_GITHUB_API_BASE_URL, GitHubAppError, InstallationResponse,
    fetch_authenticated_app_info_with_base_url, inspect_agent_app_installation,
    mint_agent_installation_token_with_base_url, mint_read_only_installation_token_with_base_url,
    verify_agent_app_installation_with_base_url, verify_read_only_app_installation_with_base_url,
};
use chrono::Utc;
use fabrica_core::config::{ChecksConfig, GitHubCheckRunsMode};
use fabrica_core::pool::{
    DEFAULT_GITHUB_WEB_BASE_URL, GitHubAppManifest, PoolAppRecord, PoolAppStatus, PoolError,
    PoolFile, PoolStatusReport, PoolTelemetryConfig, ProvisionAppPlan, ProvisionPlan,
    ProvisionPlanRequest, READ_ONLY_APP_SLUG_KEY, SPANISH_ROSTER, app_installation_url,
    build_agent_app_manifest, build_provision_plan, format_provision_dry_run,
    manifest_creation_action_url, pool_json_path, render_manifest_error_html,
    render_manifest_start_html, sanitize_slug_segment, validate_github_api_base_url,
    validate_repo_slug,
};
use fabrica_core::secret::{SecretRedactor, SecretString};
use rand::RngCore;
use serde::Deserialize;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub mod onboard;
mod registration;

const DEFAULT_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_INSTALL_WAIT_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_INSTALL_POLL_INTERVAL: Duration = Duration::from_secs(2);
const LOOPBACK_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LOOPBACK_REQUEST_BYTES: usize = 16 * 1024;

/// Errors returned by GitHub App pool inspection, provisioning, and token-minting services.
#[derive(Debug, thiserror::Error)]
pub enum PoolServiceError {
    #[error("failed to read or write '{path}': {message}")]
    Io { path: String, message: String },

    #[error("invalid pool file at '{path}': {message}")]
    InvalidPoolFile { path: String, message: String },

    #[error("agent '{name}' is not in {path}")]
    AgentNotFound { name: String, path: String },

    #[error("shared read-only App is not configured in {path}")]
    ReadOnlyNotConfigured { path: String },

    #[error("private key missing at {path}")]
    MissingKeyFile { path: String },

    #[error("{0}")]
    Registration(&'static str),

    #[error(
        "{0}; disable the webhook in GitHub App settings until repaired; do not re-register the App"
    )]
    WebhookSetup(Box<PoolServiceError>),

    #[error("loopback manifest server error: {0}")]
    LoopbackServer(String),

    #[error("GitHub App manifest conversion failed (HTTP {status}): {message}")]
    ManifestConversion { status: u16, message: String },

    #[error("timed out waiting for GitHub App creation callback for '{app_name}'")]
    CallbackTimeout { app_name: String },

    #[error("timed out waiting for '{app_name}' to be installed on {repo}")]
    InstallTimeout { app_name: String, repo: String },

    #[error("{0}")]
    Pool(#[from] PoolError),

    #[error("{0}")]
    GitHubApp(#[from] GitHubAppError),
}

/// Loads `pool.json` from `pool_dir`, returning an empty [`PoolFile`] when the file does not exist yet.
pub fn load_pool_file(pool_dir: &Path, default_repo: &str) -> Result<PoolFile, PoolServiceError> {
    let file_path = pool_json_path(pool_dir);
    if !file_path.exists() {
        return Ok(PoolFile::empty(default_repo));
    }

    let raw = std::fs::read_to_string(&file_path).map_err(|e| PoolServiceError::Io {
        path: file_path.display().to_string(),
        message: e.to_string(),
    })?;

    serde_json::from_str::<PoolFile>(&raw).map_err(|e| PoolServiceError::InvalidPoolFile {
        path: file_path.display().to_string(),
        message: e.to_string(),
    })
}

async fn check_app_status(
    api_base_url: &str,
    record: &PoolAppRecord,
    repo: &str,
    is_read_only: bool,
    checks: &ChecksConfig,
    redactor: &SecretRedactor,
) -> PoolAppStatus {
    let key_path = Path::new(&record.key_file);
    if !key_path.exists() {
        return PoolAppStatus {
            name: record.display_name.clone(),
            slug: record.slug_key.clone(),
            app_id: record.app_id.clone(),
            bot_login: record.bot_login.clone(),
            installation_id: None,
            statuses_read: None,
            checks_write: None,
            administration_write: None,
            ok: false,
            detail: format!("private key missing at {}", record.key_file),
        };
    }

    let app_info = match fetch_authenticated_app_info_with_base_url(
        api_base_url,
        &record.app_id,
        key_path,
        redactor,
    )
    .await
    {
        Ok(info) => info,
        Err(err) => {
            return PoolAppStatus {
                name: record.display_name.clone(),
                slug: record.slug_key.clone(),
                app_id: record.app_id.clone(),
                bot_login: record.bot_login.clone(),
                installation_id: None,
                statuses_read: None,
                checks_write: None,
                administration_write: None,
                ok: false,
                detail: format!("GET /app failed: {err}"),
            };
        }
    };

    let bot_login = app_info.bot_login();
    let app_slug = app_info.slug;

    let (installation, admin_warning) = if is_read_only {
        (
            verify_read_only_app_installation_with_base_url(
                api_base_url,
                &record.app_id,
                key_path,
                repo,
                redactor,
            )
            .await,
            None,
        )
    } else {
        let inspected =
            inspect_agent_app_installation(api_base_url, &record.app_id, key_path, repo, redactor)
                .await;
        let warning = inspected
            .as_ref()
            .ok()
            .and_then(InstallationResponse::administration_warning);
        (
            inspected.and_then(InstallationResponse::verify_agent),
            warning,
        )
    };
    let mut status = PoolAppStatus {
        name: record.display_name.clone(),
        slug: record.slug_key.clone(),
        app_id: record.app_id.clone(),
        bot_login,
        installation_id: None,
        statuses_read: None,
        checks_write: None,
        administration_write: admin_warning.map(|_| true),
        ok: installation.is_ok(),
        detail: String::new(),
    };
    status.detail = match installation {
        Ok((installation_id, permissions)) => {
            let capabilities = AgentAppCapabilities::from_permissions(&permissions);
            status.installation_id = Some(installation_id);
            let statuses_detail = if checks.include_commit_statuses {
                status.statuses_read = Some(capabilities.statuses_read);
                capabilities.statuses_read_detail(&app_slug)
            } else {
                "Commit Status polling disabled (checks.include_commit_statuses: false)".into()
            };
            let access = if is_read_only {
                "strictly read-only"
            } else {
                "write"
            };
            let mut detail = format!(
                "installed on {repo} (installation {installation_id}, {access} permissions verified); {statuses_detail}"
            );
            let mode = checks.github_check_runs.mode;
            if !is_read_only && mode != GitHubCheckRunsMode::Off {
                status.checks_write = Some(capabilities.checks_write);
                status.ok = capabilities.checks_write || mode != GitHubCheckRunsMode::Enforce;
                detail.push_str("; ");
                detail.push_str(&capabilities.checks_write_detail(&app_slug));
            }
            detail
        }
        Err(GitHubAppError::InvalidPermissions(err)) => {
            format!("invalid non-read-only permissions: {err}")
        }
        Err(GitHubAppError::MissingAgentPermissions(err)) => {
            format!("missing write permissions: {err}")
        }
        Err(err @ (GitHubAppError::Suspended | GitHubAppError::IncompleteInstallation)) => {
            err.to_string()
        }
        Err(err) => format!(
            "not installed on {repo} or verification failed ({err}); open https://github.com/apps/{app_slug}/installations/new"
        ),
    };
    if let Some(warning) = admin_warning {
        let _ = write!(status.detail, " [WARN] {warning}");
    }
    status
}

/// Verifies all configured write agent Apps and the optional shared read-only App against `repo`.
pub async fn check_pool_status(
    pool_dir: &Path,
    repo: &str,
    redactor: &SecretRedactor,
) -> Result<PoolStatusReport, PoolServiceError> {
    check_pool_status_with_base_url(DEFAULT_GITHUB_API_BASE_URL, pool_dir, repo, redactor).await
}

/// Verifies all configured pool Apps against `repo` using an explicit GitHub API base URL.
pub async fn check_pool_status_with_base_url(
    api_base_url: &str,
    pool_dir: &Path,
    repo: &str,
    redactor: &SecretRedactor,
) -> Result<PoolStatusReport, PoolServiceError> {
    check_pool_status_with_mode(
        api_base_url,
        pool_dir,
        repo,
        GitHubCheckRunsMode::Auto,
        redactor,
    )
    .await
}

/// Applies the repository's Check Run permission policy to each write App.
pub async fn check_pool_status_with_mode(
    api_base_url: &str,
    pool_dir: &Path,
    repo: &str,
    mode: GitHubCheckRunsMode,
    redactor: &SecretRedactor,
) -> Result<PoolStatusReport, PoolServiceError> {
    let mut checks = ChecksConfig::default();
    checks.github_check_runs.mode = mode;
    check_pool_status_with_checks(api_base_url, pool_dir, repo, &checks, redactor).await
}

/// Applies the repository's Check Run and Commit Status policies to pool diagnostics.
pub async fn check_pool_status_with_checks(
    api_base_url: &str,
    pool_dir: &Path,
    repo: &str,
    checks: &ChecksConfig,
    redactor: &SecretRedactor,
) -> Result<PoolStatusReport, PoolServiceError> {
    validate_github_api_base_url(api_base_url)?;
    validate_repo_slug(repo)?;
    let pool = load_pool_file(pool_dir, repo)?;

    let telemetry = pool
        .telemetry
        .as_ref()
        .and_then(PoolTelemetryConfig::to_status);

    if pool.agents.is_empty() && pool.read_only_app.is_none() {
        return Ok(PoolStatusReport {
            repo: repo.to_string(),
            pool_dir: pool_dir.display().to_string(),
            ok: false,
            read_only_app: None,
            agents: Vec::new(),
            telemetry,
        });
    }

    let mut agents = Vec::with_capacity(pool.agents.len());
    let mut all_ok = true;

    for record in pool.agents.values() {
        let status = check_app_status(api_base_url, record, repo, false, checks, redactor).await;
        if !status.ok {
            all_ok = false;
        }
        agents.push(status);
    }

    let read_only_app = if let Some(ro_record) = &pool.read_only_app {
        let status = check_app_status(api_base_url, ro_record, repo, true, checks, redactor).await;
        if !status.ok {
            all_ok = false;
        }
        Some(status)
    } else {
        None
    };

    Ok(PoolStatusReport {
        repo: repo.to_string(),
        pool_dir: pool_dir.display().to_string(),
        ok: all_ok,
        read_only_app,
        agents,
        telemetry,
    })
}

/// Mints a short-lived repository-scoped installation token for `--name <agent|readonly>`.
pub async fn mint_pool_token(
    pool_dir: &Path,
    repo: &str,
    name: &str,
    redactor: &SecretRedactor,
) -> Result<SecretString, PoolServiceError> {
    mint_pool_token_with_base_url(DEFAULT_GITHUB_API_BASE_URL, pool_dir, repo, name, redactor).await
}

/// Mints a short-lived repository-scoped installation token using an explicit GitHub API base URL.
pub async fn mint_pool_token_with_base_url(
    api_base_url: &str,
    pool_dir: &Path,
    repo: &str,
    name: &str,
    redactor: &SecretRedactor,
) -> Result<SecretString, PoolServiceError> {
    validate_github_api_base_url(api_base_url)?;
    validate_repo_slug(repo)?;
    let pool = load_pool_file(pool_dir, repo)?;
    let file_path = pool_json_path(pool_dir).display().to_string();
    let slug_key = sanitize_slug_segment(name);

    if slug_key == READ_ONLY_APP_SLUG_KEY {
        let record =
            pool.read_only_app
                .as_ref()
                .ok_or_else(|| PoolServiceError::ReadOnlyNotConfigured {
                    path: file_path.clone(),
                })?;
        let key_path = Path::new(&record.key_file);
        if !key_path.exists() {
            return Err(PoolServiceError::MissingKeyFile {
                path: record.key_file.clone(),
            });
        }
        let minted = mint_read_only_installation_token_with_base_url(
            api_base_url,
            &record.app_id,
            key_path,
            repo,
            redactor,
        )
        .await?;
        return Ok(minted.token);
    }

    let record = pool
        .agents
        .get(&slug_key)
        .ok_or_else(|| PoolServiceError::AgentNotFound {
            name: name.to_string(),
            path: file_path,
        })?;
    let key_path = Path::new(&record.key_file);
    if !key_path.exists() {
        return Err(PoolServiceError::MissingKeyFile {
            path: record.key_file.clone(),
        });
    }
    let minted = mint_agent_installation_token_with_base_url(
        api_base_url,
        &record.app_id,
        key_path,
        repo,
        redactor,
    )
    .await?;
    Ok(minted.token)
}

/// Configuration options for `fabrica pool provision`.
#[derive(Debug, Clone)]
pub struct ProvisionOptions {
    pub repo: String,
    pub org: Option<String>,
    pub per_repo: bool,
    pub prefix: Option<String>,
    pub pool_dir: PathBuf,
    pub count: Option<usize>,
    pub name: Option<String>,
    pub readonly_only: bool,
    pub skip_readonly: bool,
    pub webhook_url: Option<String>,
    pub webhook_secret_file: Option<PathBuf>,
    pub dry_run: bool,
    pub open_browser: bool,
    pub skip_install_wait: bool,
    pub api_base_url: String,
    pub web_base_url: String,
    pub callback_timeout: Duration,
    pub install_wait_timeout: Duration,
    pub install_poll_interval: Duration,
}

impl ProvisionOptions {
    /// Creates options with standard GitHub endpoints and default 5-minute timeouts.
    pub fn new(repo: impl Into<String>, pool_dir: impl Into<PathBuf>) -> Self {
        Self {
            repo: repo.into(),
            org: None,
            per_repo: false,
            prefix: None,
            pool_dir: pool_dir.into(),
            count: None,
            name: None,
            readonly_only: false,
            skip_readonly: false,
            webhook_url: None,
            webhook_secret_file: None,
            dry_run: false,
            open_browser: false,
            skip_install_wait: false,
            api_base_url: DEFAULT_GITHUB_API_BASE_URL.to_string(),
            web_base_url: DEFAULT_GITHUB_WEB_BASE_URL.to_string(),
            callback_timeout: DEFAULT_CALLBACK_TIMEOUT,
            install_wait_timeout: DEFAULT_INSTALL_WAIT_TIMEOUT,
            install_poll_interval: DEFAULT_INSTALL_POLL_INTERVAL,
        }
    }
}

/// Result of exchanging a temporary GitHub App Manifest `code` via `POST /app-manifests/{code}/conversions`.
#[derive(Debug)]
pub struct ManifestConversionResult {
    pub id: u64,
    pub slug: String,
    pub name: String,
    pub pem: SecretString,
    pub html_url: String,
    webhook_secret: Option<SecretString>,
}

impl ManifestConversionResult {
    fn into_registration(self, plan: &ProvisionAppPlan) -> (PoolAppRecord, SecretString) {
        let record = PoolAppRecord {
            letter: plan.letter.clone(),
            display_name: plan.display_name.clone(),
            slug_key: plan.slug_key.clone(),
            gender: plan.gender.clone(),
            app_id: self.id.to_string(),
            bot_login: format!("{}[bot]", self.slug),
            app_slug: self.slug,
            app_name: self.name,
            key_file: plan.key_path.display().to_string(),
            html_url: self.html_url,
            created_at: Utc::now().to_rfc3339(),
        };
        (record, self.pem)
    }
}

/// Summary returned after [`provision_pool`] completes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionOutcome {
    pub dry_run: bool,
    pub plan: ProvisionPlan,
    pub registered_agents: Vec<String>,
    pub skipped_agents: Vec<String>,
    pub registered_read_only: bool,
    pub skipped_read_only: bool,
}

#[derive(Deserialize)]
struct ManifestConversionResponse {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    pem: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    message: Option<String>,
    webhook_secret: Option<serde_json::Value>,
}

/// Ephemeral `127.0.0.1` loopback HTTP server executing one GitHub App Manifest registration.
pub struct ManifestLoopbackSession {
    listener: TcpListener,
    app_name: String,
    start_url: String,
    callback_url: String,
    state: String,
    start_html: String,
    api_base_url: String,
    web_base_url: String,
    callback_timeout: Duration,
}

impl ManifestLoopbackSession {
    /// Returns the local `http://127.0.0.1:<port>/start` URL to open in a browser.
    pub fn start_url(&self) -> &str {
        &self.start_url
    }

    /// Returns the local `http://127.0.0.1:<port>/callback` URL embedded in the manifest.
    pub fn callback_url(&self) -> &str {
        &self.callback_url
    }

    /// Returns the cryptographic CSRF `state` token expected on `/callback`.
    pub fn state(&self) -> &str {
        &self.state
    }

    /// Serves `/start` and waits for a verified `/callback?code=...&state=...`, exchanges the code
    /// unauthenticated, redirects the browser tab to the App installation page, and shuts down.
    pub async fn wait_for_conversion(
        self,
        redactor: &mut SecretRedactor,
    ) -> Result<(ManifestConversionResult, String), PoolServiceError> {
        let deadline = tokio::time::Instant::now() + self.callback_timeout;

        loop {
            let accept_res = tokio::time::timeout_at(deadline, self.listener.accept()).await;
            let (mut stream, _) = match accept_res {
                Ok(Ok(pair)) => pair,
                Ok(Err(err)) => {
                    return Err(PoolServiceError::LoopbackServer(format!(
                        "accept failed: {err}"
                    )));
                }
                Err(_) => {
                    return Err(PoolServiceError::CallbackTimeout {
                        app_name: self.app_name,
                    });
                }
            };

            let Some((method, target)) = read_http_request_target(&mut stream).await else {
                let _ = write_http_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "text/plain; charset=utf-8",
                    None,
                    "Malformed HTTP request.",
                )
                .await;
                continue;
            };

            if method != "GET" {
                let _ = write_http_response(
                    &mut stream,
                    405,
                    "Method Not Allowed",
                    "text/plain; charset=utf-8",
                    None,
                    "Method not allowed.",
                )
                .await;
                continue;
            }

            let Ok(parsed_url) = url::Url::parse(&format!("http://127.0.0.1{target}")) else {
                let _ = write_http_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "text/plain; charset=utf-8",
                    None,
                    "Invalid request target.",
                )
                .await;
                continue;
            };

            match parsed_url.path() {
                "/start" => {
                    let _ = write_http_response(
                        &mut stream,
                        200,
                        "OK",
                        "text/html; charset=utf-8",
                        None,
                        &self.start_html,
                    )
                    .await;
                }
                "/callback" => {
                    let mut code: Option<String> = None;
                    let mut got_state: Option<String> = None;
                    for (k, v) in parsed_url.query_pairs() {
                        if k == "code" {
                            code = Some(v.into_owned());
                        } else if k == "state" {
                            got_state = Some(v.into_owned());
                        }
                    }

                    let code_valid = code.as_deref().is_some_and(|c| !c.trim().is_empty());
                    let state_valid = got_state
                        .as_deref()
                        .is_some_and(|s| constant_time_eq(s.as_bytes(), self.state.as_bytes()));

                    if !code_valid || !state_valid {
                        let _ = write_http_response(
                            &mut stream,
                            400,
                            "Bad Request",
                            "text/plain; charset=utf-8",
                            None,
                            "Invalid or mismatched GitHub App manifest callback.",
                        )
                        .await;
                        continue;
                    }

                    let code = code.expect("checked non-empty");
                    match exchange_manifest_code_with_base_url(
                        &self.api_base_url,
                        &self.app_name,
                        &code,
                        redactor,
                    )
                    .await
                    {
                        Ok(converted) => {
                            let install_url =
                                app_installation_url(&self.web_base_url, &converted.slug);
                            let _ = write_http_response(
                                &mut stream,
                                302,
                                "Found",
                                "text/plain; charset=utf-8",
                                Some(&install_url),
                                "",
                            )
                            .await;
                            return Ok((converted, install_url));
                        }
                        Err(err) => {
                            let safe_message = redactor.redact(&err.to_string());
                            let html = render_manifest_error_html(&self.app_name, &safe_message);
                            let _ = write_http_response(
                                &mut stream,
                                500,
                                "Internal Server Error",
                                "text/html; charset=utf-8",
                                None,
                                &html,
                            )
                            .await;
                            return Err(err);
                        }
                    }
                }
                _ => {
                    let _ = write_http_response(
                        &mut stream,
                        404,
                        "Not Found",
                        "text/plain; charset=utf-8",
                        None,
                        "Not found",
                    )
                    .await;
                }
            }
        }
    }
}

fn generate_csrf_state_hex() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(32);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn read_http_request_target(stream: &mut tokio::net::TcpStream) -> Option<(String, String)> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];

    let read_result = tokio::time::timeout(LOOPBACK_READ_TIMEOUT, async {
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_LOOPBACK_REQUEST_BYTES {
                break;
            }
        }
        Some(())
    })
    .await;

    read_result.ok()??;
    let raw = std::str::from_utf8(&buf).ok()?;
    let first_line = raw.lines().next()?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    if !target.starts_with('/') {
        return None;
    }
    Some((method, target))
}

async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status_code: u16,
    reason: &str,
    content_type: &str,
    location: Option<&str>,
    body: &str,
) -> std::io::Result<()> {
    let mut header = format!(
        "HTTP/1.1 {status_code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(loc) = location {
        let _ = write!(header, "Location: {loc}\r\n");
    }
    header.push_str("\r\n");
    stream.write_all(header.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body.as_bytes()).await?;
    }
    stream.flush().await
}

/// Starts an ephemeral `127.0.0.1` loopback HTTP server for one GitHub App Manifest registration.
pub async fn start_manifest_loopback_server<F>(
    app_name: &str,
    repo: &str,
    org: Option<&str>,
    api_base_url: &str,
    web_base_url: &str,
    callback_timeout: Duration,
    manifest_builder: F,
) -> Result<ManifestLoopbackSession, PoolServiceError>
where
    F: FnOnce(&str, &str, &str) -> GitHubAppManifest,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
        PoolServiceError::LoopbackServer(format!("failed to bind 127.0.0.1:0: {e}"))
    })?;
    let port = listener
        .local_addr()
        .map_err(|e| PoolServiceError::LoopbackServer(format!("failed to read local addr: {e}")))?
        .port();

    let state = generate_csrf_state_hex();
    let callback_url = format!("http://127.0.0.1:{port}/callback");
    let start_url = format!("http://127.0.0.1:{port}/start");
    let action_url = manifest_creation_action_url(web_base_url, org, &state);
    let manifest = manifest_builder(app_name, repo, &callback_url);
    let start_html = render_manifest_start_html(app_name, &action_url, &manifest);

    Ok(ManifestLoopbackSession {
        listener,
        app_name: app_name.to_string(),
        start_url,
        callback_url,
        state,
        start_html,
        api_base_url: api_base_url.to_string(),
        web_base_url: web_base_url.to_string(),
        callback_timeout,
    })
}

/// Exchanges a single-use manifest `code` via an **unauthenticated**
/// `POST /app-manifests/{code}/conversions` request (omitting any `Authorization` header).
pub async fn exchange_manifest_code_with_base_url(
    api_base_url: &str,
    app_name: &str,
    code: &str,
    redactor: &mut SecretRedactor,
) -> Result<ManifestConversionResult, PoolServiceError> {
    let mut url = url::Url::parse(api_base_url.trim_end_matches('/')).map_err(|e| {
        PoolServiceError::ManifestConversion {
            status: 0,
            message: format!("invalid GitHub API base URL: {e}"),
        }
    })?;
    {
        let mut segments =
            url.path_segments_mut()
                .map_err(|()| PoolServiceError::ManifestConversion {
                    status: 0,
                    message: "GitHub API base URL cannot be a base".to_string(),
                })?;
        segments.push("app-manifests");
        segments.push(code);
        segments.push("conversions");
    }

    // Explicitly build a clean client with no Authorization header: GitHub's manifest
    // conversion endpoint is authorized solely by the temporary single-use `code` and
    // returns HTTP 404 when a fine-grained PAT or App token is sent in Authorization.
    let client = reqwest::Client::builder()
        .user_agent(format!("fabrica-github/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| PoolServiceError::ManifestConversion {
            status: 0,
            message: redactor.redact(&e.to_string()),
        })?;

    let resp = client
        .post(url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|e| PoolServiceError::ManifestConversion {
            status: 0,
            message: redactor.redact(&e.to_string()),
        })?;

    let status = resp.status().as_u16();
    let text = resp
        .text()
        .await
        .map_err(|e| PoolServiceError::ManifestConversion {
            status,
            message: redactor.redact(&e.to_string()),
        })?;

    let mut parsed: Option<ManifestConversionResponse> = serde_json::from_str(&text).ok();
    let webhook_secret = match parsed.as_mut().and_then(|body| body.webhook_secret.take()) {
        Some(serde_json::Value::String(raw)) if !raw.trim().is_empty() => {
            let secret = SecretString::new(raw);
            redactor.register(&secret);
            Some(secret)
        }
        _ => None,
    };

    if !(200..300).contains(&status) {
        // An unparseable or message-less response can still contain credentials.
        let detail = parsed
            .and_then(|p| p.message)
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| format!("HTTP {status}"));
        return Err(PoolServiceError::ManifestConversion {
            status,
            message: redactor.redact(&detail),
        });
    }

    let Some(body) = parsed else {
        return Err(PoolServiceError::ManifestConversion {
            status,
            message: format!("unexpected non-JSON manifest conversion response for '{app_name}'"),
        });
    };

    let Some(id) = body.id.filter(|&v| v > 0) else {
        return Err(PoolServiceError::ManifestConversion {
            status,
            message: format!("missing App id in manifest conversion response for '{app_name}'"),
        });
    };
    let Some(slug) = body.slug.filter(|s| !s.trim().is_empty()) else {
        return Err(PoolServiceError::ManifestConversion {
            status,
            message: format!("missing App slug in manifest conversion response for '{app_name}'"),
        });
    };
    let Some(pem_raw) = body.pem.filter(|p| !p.trim().is_empty()) else {
        return Err(PoolServiceError::ManifestConversion {
            status,
            message: format!(
                "missing private key PEM in manifest conversion response for '{app_name}'"
            ),
        });
    };

    let name = body
        .name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| app_name.to_string());
    let html_url = body
        .html_url
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| format!("{DEFAULT_GITHUB_WEB_BASE_URL}/apps/{slug}"));

    Ok(ManifestConversionResult {
        id,
        slug,
        name,
        pem: SecretString::new(pem_raw),
        html_url,
        webhook_secret,
    })
}

fn ensure_pool_dir_secure(pool_dir: &Path) -> Result<(), PoolServiceError> {
    std::fs::create_dir_all(pool_dir).map_err(|e| PoolServiceError::Io {
        path: pool_dir.display().to_string(),
        message: e.to_string(),
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(pool_dir, std::fs::Permissions::from_mode(0o700)).map_err(
            |e| PoolServiceError::Io {
                path: pool_dir.display().to_string(),
                message: e.to_string(),
            },
        )?;
    }
    Ok(())
}

// Lock the stable directory, not pool.json: atomic replacement changes its inode.
fn lock_pool(pool_dir: &Path) -> Result<std::fs::File, PoolServiceError> {
    ensure_pool_dir_secure(pool_dir)?;
    let io_err = |e: std::io::Error| PoolServiceError::Io {
        path: pool_dir.display().to_string(),
        message: e.to_string(),
    };
    let dir = std::fs::File::open(pool_dir).map_err(io_err)?;
    dir.lock().map_err(io_err)?;
    Ok(dir)
}

fn write_file_atomically(
    dir: &Path,
    file_name: &str,
    bytes: &[u8],
    unix_mode: u32,
) -> Result<PathBuf, PoolServiceError> {
    write_file_atomically_with(dir, file_name, unix_mode, true, |file| {
        file.write_all(bytes)
    })
}

fn write_file_atomically_with<F>(
    dir: &Path,
    file_name: &str,
    unix_mode: u32,
    replace: bool,
    writer: F,
) -> Result<PathBuf, PoolServiceError>
where
    F: FnOnce(&mut std::fs::File) -> std::io::Result<()>,
{
    #[cfg(not(unix))]
    let _ = unix_mode;

    let target_path = dir.join(file_name);
    let io_err = |e: std::io::Error| PoolServiceError::Io {
        path: target_path.display().to_string(),
        message: e.to_string(),
    };

    let prefix = format!(".{file_name}.");
    let mut temp_file = tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(".tmp")
        .tempfile_in(dir)
        .map_err(io_err)?;

    writer(temp_file.as_file_mut()).map_err(io_err)?;
    temp_file.as_file().sync_all().map_err(io_err)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp_file
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(unix_mode))
            .map_err(io_err)?;
    }

    if replace {
        temp_file.persist(&target_path)
    } else {
        temp_file.persist_noclobber(&target_path)
    }
    .map_err(|e| io_err(e.error))?;

    #[cfg(unix)]
    if let Ok(dir_handle) = std::fs::File::open(dir) {
        let _ = dir_handle.sync_all();
    }

    Ok(target_path)
}

/// Persists a GitHub App private key to `<pool_dir>/<slug_key>.pem` with Unix mode `0400`.
pub fn write_private_key_file(
    pool_dir: &Path,
    slug_key: &str,
    pem: &SecretString,
) -> Result<PathBuf, PoolServiceError> {
    let _lock = lock_pool(pool_dir)?;
    let file_name = format!("{slug_key}.pem");
    write_file_atomically(pool_dir, &file_name, pem.expose().as_bytes(), 0o400)
}

/// Persists `pool.json` inside `pool_dir` with Unix mode `0600`, preserving `tools/agent-pool`
/// JSON compatibility.
pub fn save_pool_file(pool_dir: &Path, pool: &PoolFile) -> Result<PathBuf, PoolServiceError> {
    let _lock = lock_pool(pool_dir)?;
    save_pool_json(pool_dir, pool)
}

fn save_pool_json(
    pool_dir: &Path,
    pool: &impl serde::Serialize,
) -> Result<PathBuf, PoolServiceError> {
    ensure_pool_dir_secure(pool_dir)?;
    let file_path = pool_json_path(pool_dir);
    let mut rendered =
        serde_json::to_string_pretty(pool).map_err(|e| PoolServiceError::InvalidPoolFile {
            path: file_path.display().to_string(),
            message: e.to_string(),
        })?;
    rendered.push('\n');

    write_file_atomically(pool_dir, "pool.json", rendered.as_bytes(), 0o600)
}

fn launch_system_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let (cmd, args) = ("open", vec![url]);
    #[cfg(target_os = "windows")]
    let (cmd, args) = ("cmd", vec!["/c", "start", "", url]);
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let (cmd, args) = ("xdg-open", vec![url]);

    let _ = std::process::Command::new(cmd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

async fn verify_installation_once(
    api_base_url: &str,
    record: &PoolAppRecord,
    repo: &str,
    is_read_only: bool,
    redactor: &SecretRedactor,
) -> Result<u64, GitHubAppError> {
    let key_path = Path::new(&record.key_file);
    if is_read_only {
        verify_read_only_app_installation_with_base_url(
            api_base_url,
            &record.app_id,
            key_path,
            repo,
            redactor,
        )
        .await
        .map(|(id, _)| id)
    } else {
        verify_agent_app_installation_with_base_url(
            api_base_url,
            &record.app_id,
            key_path,
            repo,
            redactor,
        )
        .await
        .map(|(id, _)| id)
    }
}

async fn ensure_app_installed_on_repo<W: std::io::Write>(
    record: &PoolAppRecord,
    is_read_only: bool,
    just_registered: bool,
    identity_hint: &str,
    opts: &ProvisionOptions,
    redactor: &SecretRedactor,
    output: &mut W,
) -> Result<(), PoolServiceError> {
    let verified_label = if is_read_only {
        "strictly read-only permissions verified"
    } else {
        "write permissions verified"
    };

    match verify_installation_once(
        &opts.api_base_url,
        record,
        &opts.repo,
        is_read_only,
        redactor,
    )
    .await
    {
        Ok(install_id) => {
            let _ = writeln!(
                output,
                "  Installed on {} (installation {install_id}, {verified_label}).\n",
                opts.repo
            );
            return Ok(());
        }
        Err(
            err @ (GitHubAppError::InvalidPermissions(_)
            | GitHubAppError::Suspended
            | GitHubAppError::IncompleteInstallation
            | GitHubAppError::MissingAgentPermissions(_)),
        ) => {
            return Err(PoolServiceError::GitHubApp(err));
        }
        Err(_) => {}
    }

    let install_url = app_installation_url(&opts.web_base_url, &record.app_slug);
    if just_registered {
        let _ = writeln!(
            output,
            "  Install URL (your browser tab was redirected here; open manually if needed):\n    {install_url}"
        );
    } else {
        let _ = writeln!(
            output,
            "  Open this URL in a browser signed in as your {identity_hint}:\n    {install_url}"
        );
        let _ = writeln!(
            output,
            "  Select {} (or All repositories) and click Install.",
            opts.repo
        );
        if opts.open_browser {
            launch_system_browser(&install_url);
        }
    }

    if opts.skip_install_wait {
        let _ = writeln!(
            output,
            "  Skipped waiting for installation (--skip-install-wait).\n"
        );
        return Ok(());
    }

    let _ = writeln!(output, "  Waiting for installation on {}…", opts.repo);
    let _ = output.flush();
    let deadline = tokio::time::Instant::now() + opts.install_wait_timeout;

    loop {
        match verify_installation_once(
            &opts.api_base_url,
            record,
            &opts.repo,
            is_read_only,
            redactor,
        )
        .await
        {
            Ok(install_id) => {
                let _ = writeln!(
                    output,
                    "  Verified installation {install_id} on {} for @{} ({verified_label}).\n",
                    opts.repo, record.bot_login
                );
                return Ok(());
            }
            Err(
                err @ (GitHubAppError::InvalidPermissions(_)
                | GitHubAppError::Suspended
                | GitHubAppError::IncompleteInstallation
                | GitHubAppError::MissingAgentPermissions(_)),
            ) => {
                return Err(PoolServiceError::GitHubApp(err));
            }
            Err(_) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(PoolServiceError::InstallTimeout {
                        app_name: record.app_name.clone(),
                        repo: opts.repo.clone(),
                    });
                }
                tokio::time::sleep(opts.install_poll_interval).await;
            }
        }
    }
}

/// Runs the complete `fabrica pool provision` workflow (dry-run preview or live manifest flow).
pub async fn provision_pool<W: std::io::Write>(
    opts: &ProvisionOptions,
    redactor: &SecretRedactor,
    output: &mut W,
) -> Result<ProvisionOutcome, PoolServiceError> {
    provision_pool_with_hook(opts, redactor, output, |_| {}).await
}

/// Runs `fabrica pool provision`, invoking `on_start_url` whenever a loopback `/start` URL is ready.
pub async fn provision_pool_with_hook<W, F>(
    opts: &ProvisionOptions,
    redactor: &SecretRedactor,
    output: &mut W,
    mut on_start_url: F,
) -> Result<ProvisionOutcome, PoolServiceError>
where
    W: std::io::Write,
    F: FnMut(&str),
{
    validate_github_api_base_url(&opts.api_base_url)?;
    let pool = load_pool_file(&opts.pool_dir, &opts.repo)?;
    let plan = build_provision_plan(
        &ProvisionPlanRequest {
            repo: &opts.repo,
            org: opts.org.as_deref(),
            per_repo: opts.per_repo,
            prefix: opts.prefix.as_deref(),
            pool_dir: &opts.pool_dir,
            count: opts.count,
            name: opts.name.as_deref(),
            readonly_only: opts.readonly_only,
            skip_readonly: opts.skip_readonly,
            webhook_url: opts.webhook_url.as_deref(),
            webhook_secret_file: opts.webhook_secret_file.as_deref(),
        },
        &pool,
        |key_file| Path::new(key_file).exists(),
    )?;
    registration::check_recovery(
        &opts.pool_dir,
        plan.agents
            .iter()
            .chain(&plan.read_only_app)
            .map(|app| app.slug_key.as_str()),
    )
    .map_err(PoolServiceError::Registration)?;

    let webhook_output = if let (Some(hook), Some(app)) = (&plan.webhook, &plan.read_only_app) {
        registration::check_available(opts, app).map_err(PoolServiceError::Registration)?;
        Some(
            registration::WebhookOutput::prepare(&hook.secret_file, opts, &pool)
                .map_err(PoolServiceError::Registration)?,
        )
    } else {
        None
    };

    if opts.dry_run {
        let _ = write!(output, "{}", format_provision_dry_run(&plan));
        return Ok(ProvisionOutcome {
            dry_run: true,
            plan,
            registered_agents: Vec::new(),
            skipped_agents: Vec::new(),
            registered_read_only: false,
            skipped_read_only: false,
        });
    }

    let redactor = &mut redactor.clone();
    let mut summary_parts = Vec::new();
    if !plan.agents.is_empty() {
        summary_parts.push(format!("{} Fabrica agent App(s)", plan.agents.len()));
    }
    if plan.read_only_app.is_some() {
        summary_parts.push("1 shared read-only context App".to_string());
    }
    let _ = writeln!(
        output,
        "Provisioning {} for {}",
        summary_parts.join(" + "),
        opts.repo
    );
    let _ = writeln!(output, "Pool directory:   {}", opts.pool_dir.display());
    let _ = writeln!(output, "Browser identity: {}", plan.browser_identity_hint);
    let _ = writeln!(
        output,
        "                  (GitHub Copilot CLI uses a separate COPILOT_GITHUB_TOKEN / COPILOT_HOME login.)\n"
    );

    let mut registered_agents = Vec::new();
    let mut skipped_agents = Vec::new();
    let mut registered_read_only = false;
    let mut skipped_read_only = false;

    for agent_plan in &plan.agents {
        let existing = pool
            .agents
            .get(&agent_plan.slug_key)
            .filter(|rec| Path::new(&rec.key_file).exists())
            .cloned();

        let (record, just_registered) = if let Some(rec) = existing {
            let _ = writeln!(
                output,
                "[{}] Already registered: @{} (app_id={})",
                agent_plan.display_name, rec.bot_login, rec.app_id
            );
            skipped_agents.push(agent_plan.slug_key.clone());
            (rec, false)
        } else {
            registration::check_available(opts, agent_plan)
                .map_err(PoolServiceError::Registration)?;
            let _ = writeln!(
                output,
                "[{}] Registering GitHub App '{}'…",
                agent_plan.display_name, agent_plan.app_name
            );
            let session = start_manifest_loopback_server(
                &agent_plan.app_name,
                &opts.repo,
                opts.org.as_deref(),
                &opts.api_base_url,
                &opts.web_base_url,
                opts.callback_timeout,
                build_agent_app_manifest,
            )
            .await?;

            let start_url = session.start_url().to_string();
            let _ = writeln!(
                output,
                "  1. Open this URL in a browser signed in as your {}:",
                plan.browser_identity_hint
            );
            let _ = writeln!(output, "     {start_url}");
            let _ = writeln!(
                output,
                "  2. Confirm creating '{}' — the same tab will redirect to the installation page.",
                agent_plan.app_name
            );
            let _ = writeln!(
                output,
                "  3. Select {} (or All repositories) and click Install.",
                opts.repo
            );
            let _ = output.flush();

            if opts.open_browser {
                launch_system_browser(&start_url);
            }
            on_start_url(&start_url);

            let (converted, _) = session.wait_for_conversion(redactor).await?;
            let (_, rec) = registration::store_registration(opts, agent_plan, converted)
                .map_err(PoolServiceError::Registration)?;
            registered_agents.push(agent_plan.slug_key.clone());

            let _ = writeln!(
                output,
                "  Registered @{} (app_id={}); saved private key (0400) to {}",
                rec.bot_login, rec.app_id, rec.key_file
            );
            (rec, true)
        };

        ensure_app_installed_on_repo(
            &record,
            false,
            just_registered,
            &plan.browser_identity_hint,
            opts,
            redactor,
            output,
        )
        .await?;
    }

    if let Some(ro_plan) = &plan.read_only_app {
        let existing = pool
            .read_only_app
            .as_ref()
            .filter(|rec| Path::new(&rec.key_file).exists())
            .cloned();

        let (ro_record, just_registered) = if let Some(rec) = existing {
            let _ = writeln!(
                output,
                "[Read-only] Already registered: @{} (app_id={})",
                rec.bot_login, rec.app_id
            );
            skipped_read_only = true;
            (rec, false)
        } else {
            registration::check_available(opts, ro_plan).map_err(PoolServiceError::Registration)?;
            let _ = writeln!(
                output,
                "[Read-only] Registering shared read-only GitHub App '{}' (live read-only gh inside Copilot stages)…",
                ro_plan.app_name
            );
            let session = start_manifest_loopback_server(
                &ro_plan.app_name,
                &opts.repo,
                opts.org.as_deref(),
                &opts.api_base_url,
                &opts.web_base_url,
                opts.callback_timeout,
                |name, repo, redirect| plan.read_only_manifest(name, repo, redirect),
            )
            .await?;

            let start_url = session.start_url().to_string();
            let _ = writeln!(
                output,
                "  1. Open this URL in a browser signed in as your {}:",
                plan.browser_identity_hint
            );
            let _ = writeln!(output, "     {start_url}");
            let _ = writeln!(
                output,
                "  2. Confirm creating '{}' — the same tab will redirect to the installation page.",
                ro_plan.app_name
            );
            let _ = writeln!(
                output,
                "  3. Select {} (or All repositories) and click Install.",
                opts.repo
            );
            let _ = output.flush();

            if opts.open_browser {
                launch_system_browser(&start_url);
            }
            on_start_url(&start_url);

            let setup_error = |err| {
                if plan.webhook.is_some() {
                    PoolServiceError::WebhookSetup(Box::new(err))
                } else {
                    err
                }
            };
            let (mut converted, _) = session
                .wait_for_conversion(redactor)
                .await
                .map_err(setup_error)?;
            let secret = converted.webhook_secret.take();
            // Retain the one-shot App registration even when the webhook needs manual repair.
            let (_, rec) = registration::store_registration(opts, ro_plan, converted)
                .map_err(PoolServiceError::Registration)
                .map_err(setup_error)?;
            if let Some(destination) = webhook_output {
                destination.save(secret.as_ref()).map_err(setup_error)?;
            }
            registered_read_only = true;

            let _ = writeln!(
                output,
                "  Registered @{} (app_id={}); saved private key (0400) to {}",
                rec.bot_login, rec.app_id, rec.key_file
            );
            (rec, true)
        };

        ensure_app_installed_on_repo(
            &ro_record,
            true,
            just_registered,
            &plan.browser_identity_hint,
            opts,
            redactor,
            output,
        )
        .await?;
    }

    let example_slug = plan
        .agents
        .first()
        .map(|a| a.slug_key.as_str())
        .or_else(|| pool.agents.keys().next().map(String::as_str))
        .unwrap_or(SPANISH_ROSTER[0].slug);

    let _ = writeln!(output, "Pool provisioning complete. Next steps:");
    let _ = writeln!(output, "  fabrica pool status --repo {}", opts.repo);
    let _ = writeln!(
        output,
        "  eval \"$(fabrica pool env --name {example_slug} --repo {})\"",
        opts.repo
    );
    let _ = writeln!(output, "  fabrica doctor");

    Ok(ProvisionOutcome {
        dry_run: false,
        plan,
        registered_agents,
        skipped_agents,
        registered_read_only,
        skipped_read_only,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabrica_core::pool::build_read_only_app_manifest;

    fn generate_test_rsa_pem(path: &Path) {
        let output = std::process::Command::new("openssl")
            .args(["genrsa", "-out", &path.display().to_string(), "2048"])
            .output()
            .expect("openssl genrsa should run");
        assert!(output.status.success(), "openssl genrsa failed");
    }

    fn write_test_pool(pool_dir: &Path, alejandro_key: &Path, readonly_key: &Path) {
        let pool_json = format!(
            r#"{{
  "version": 1,
  "repo": "octo/demo",
  "read_only_app": {{
    "display_name": "Read-only",
    "slug_key": "readonly",
    "app_id": "10001",
    "app_slug": "octo-agent-readonly",
    "app_name": "octo-agent-readonly",
    "bot_login": "octo-agent-readonly[bot]",
    "key_file": "{}",
    "html_url": "https://github.com/apps/octo-agent-readonly",
    "created_at": "2026-12-11T00:00:00.000Z"
  }},
  "agents": {{
    "alejandro": {{
      "letter": "A",
      "display_name": "Alejandro",
      "slug_key": "alejandro",
      "gender": "M",
      "app_id": "20001",
      "app_slug": "octo-agent-alejandro",
      "app_name": "octo-agent-alejandro",
      "bot_login": "octo-agent-alejandro[bot]",
      "key_file": "{}",
      "html_url": "https://github.com/apps/octo-agent-alejandro",
      "created_at": "2026-12-11T00:00:00.000Z"
    }}
  }}
}}"#,
            readonly_key.display(),
            alejandro_key.display()
        );
        std::fs::write(pool_dir.join("pool.json"), pool_json).unwrap();
    }

    async fn serve_requests<T: AsRef<str>>(
        listener: TcpListener,
        responses: Vec<(&'static str, u16, T)>,
    ) {
        for (expected_prefix, status_code, body) in responses {
            let body = body.as_ref();
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let first_line = req.lines().next().unwrap_or("");
            assert!(
                first_line.starts_with(expected_prefix),
                "expected '{expected_prefix}', got '{first_line}'"
            );
            let reason = if status_code == 200 {
                "OK"
            } else if status_code == 201 {
                "Created"
            } else {
                "Error"
            };
            let response = format!(
                "HTTP/1.1 {status_code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    }

    #[tokio::test]
    async fn onboard_registers_only_missing_apps_and_resumes_pending_installations() {
        use super::onboard::IdentityPlan;

        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut opts = ProvisionOptions::new("octo/demo", dir.path());
        opts.api_base_url = format!("http://{}", listener.local_addr().unwrap());
        opts.callback_timeout = Duration::from_secs(5);
        let cfg = fabrica_core::config::FabricaConfig::default();
        let redactor = SecretRedactor::new();
        let names = "Alejandro,Carlos";
        let plan = IdentityPlan::preview(opts.clone(), names, &cfg, &redactor)
            .await
            .unwrap();
        assert!(plan.needs_changes().unwrap());
        assert!(!pool_json_path(dir.path()).exists());

        let pem = generate_test_rsa_pem_string();
        let mut registrations = vec![];
        let mut installed = vec![];
        for (i, name) in ["alejandro", "carlos", "readonly"].iter().enumerate() {
            let app = serde_json::json!({"id":i+1, "slug":format!("octo-agent-{name}")});
            let mut conversion = app.clone();
            conversion["pem"] = serde_json::json!(pem);
            registrations.push((
                "POST /app-manifests/code/conversions ",
                201,
                conversion.to_string(),
            ));
            installed.push(("GET /app ", 200, app.to_string()));
            let manifest = if *name == "readonly" {
                build_read_only_app_manifest
            } else {
                build_agent_app_manifest
            };
            installed.push((
                "GET /repos/octo/demo/installation ",
                200,
                serde_json::json!({
                    "id":i+10, "permissions":manifest(name, "octo/demo", "").default_permissions
                })
                .to_string(),
            ));
        }
        let mut pending = installed.clone();
        pending[3] = ("GET /repos/octo/demo/installation ", 404, "{}".into());
        registrations.extend(pending);
        registrations.extend(installed);
        let server = tokio::spawn(serve_requests(listener, registrations));
        let mut messages = String::new();
        let mut callbacks = 0;
        let key = dir.path().join("readonly.pem");
        let unrelated = serde_json::json!({
            "display_name": "Beatriz", "slug_key": "beatriz", "app_id": 42,
            "app_slug": "other-beatriz", "app_name": "other-beatriz",
            "bot_login": "other-beatriz[bot]", "key_file": "other.pem", "legacy": true
        });
        let result = plan
            .apply(&cfg, &redactor, |message| {
                messages.push_str(message);
                if let Some(url) = message
                    .split_whitespace()
                    .find(|s| s.starts_with("http://127."))
                {
                    callbacks += 1;
                    if callbacks == 1 {
                        let pool = serde_json::json!({
                            "repo": "octo/other", "agents": {"beatriz": unrelated},
                            "telemetry": {"ingest_token": "private-marker"}, "future": [1, 2]
                        });
                        save_pool_json(dir.path(), &pool).unwrap();
                    } else if callbacks == 3 {
                        // Another writer already saved this exact App and key.
                        let mut pool: serde_json::Value = serde_json::from_slice(
                            &std::fs::read(pool_json_path(dir.path())).unwrap(),
                        )
                        .unwrap();
                        pool["read_only_app"] = serde_json::json!({
                            "display_name": "Read-only", "slug_key": "readonly", "app_id": 3,
                            "app_slug": "octo-agent-readonly", "app_name": "octo-agent-readonly",
                            "bot_login": "octo-agent-readonly[bot]", "key_file": key, "legacy": true
                        });
                        write_private_key_file(dir.path(), "readonly", &SecretString::new(&pem))
                            .unwrap();
                        save_pool_json(dir.path(), &pool).unwrap();
                    }
                    tokio::spawn(drive_loopback_callback(url.to_owned(), "code"));
                }
            })
            .await;
        assert!(result.unwrap_err().contains("pending"));
        assert!(messages.contains("/apps/octo-agent-carlos/installations/new"));
        assert!(!messages.contains("PRIVATE KEY") && !messages.contains("All repositories"));
        assert!(!messages.contains("private-marker"));
        let before = std::fs::read(pool_json_path(dir.path())).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&before).unwrap();
        assert_eq!(saved["agents"]["beatriz"], unrelated);
        assert_eq!(saved["repo"], "octo/other");
        assert_eq!(saved["future"], serde_json::json!([1, 2]));
        assert_eq!(saved["telemetry"]["ingest_token"], "private-marker");
        assert_eq!(saved["read_only_app"]["legacy"], true);
        let plan = IdentityPlan::preview(opts, names, &cfg, &redactor)
            .await
            .unwrap();
        assert!(!plan.needs_changes().unwrap());
        server.await.unwrap();
        assert_eq!(before, std::fs::read(pool_json_path(dir.path())).unwrap());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("alejandro.pem")).unwrap(),
            pem
        );
        assert!(!dir.path().join("beatriz.pem").exists());
    }

    #[tokio::test]
    async fn onboard_stops_for_changed_selection_but_keeps_inflight_registration() {
        use super::onboard::IdentityPlan;

        let cfg = fabrica_core::config::FabricaConfig::default();
        let redactor = SecretRedactor::new();
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut opts = ProvisionOptions::new("octo/demo", dir.path());
        opts.api_base_url = format!("http://{}", listener.local_addr().unwrap());
        opts.callback_timeout = Duration::from_secs(5);
        let preview = || IdentityPlan::preview(opts.clone(), "Carlos,Alejandro", &cfg, &redactor);
        let stale = preview().await.unwrap();
        let plan = preview().await.unwrap();
        let server = tokio::spawn(serve_requests(
            listener,
            vec![(
                "POST /app-manifests/code/conversions ",
                201,
                r#"{"id":77,"slug":"octo-agent-carlos","pem":"converted-marker"}"#,
            )],
        ));
        let result = plan
            .apply(&cfg, &redactor, |message| {
                let url = message
                    .strip_prefix("Open ")
                    .unwrap()
                    .split_whitespace()
                    .next()
                    .unwrap();
                write_test_pool(
                    dir.path(),
                    &dir.path().join("other.pem"),
                    &dir.path().join("readonly.pem"),
                );
                tokio::spawn(drive_loopback_callback(url.to_owned(), "code"));
            })
            .await;
        server.await.unwrap();
        assert!(result.unwrap_err().contains("changed since preview"));
        let pool = load_pool_file(dir.path(), "").unwrap();
        assert_eq!(pool.agents["carlos"].app_id, "77");
        assert_eq!(pool.agents["alejandro"].app_id, "20001");
        assert_eq!(pool.read_only_app.unwrap().app_id, "10001");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("carlos.pem")).unwrap(),
            "converted-marker"
        );
        assert!(
            stale
                .apply(&cfg, &redactor, |_| panic!(
                    "stale preview must not register"
                ))
                .await
                .unwrap_err()
                .contains("changed since preview")
        );
    }

    #[tokio::test]
    async fn onboard_retains_conversion_and_blocks_reregistration_on_slot_or_key_conflict() {
        use super::onboard::IdentityPlan;

        let cfg = fabrica_core::config::FabricaConfig::default();
        let redactor = SecretRedactor::new();
        let names = "Alejandro,Carlos";
        for slot_taken in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut opts = ProvisionOptions::new("octo/demo", dir.path());
            opts.api_base_url = format!("http://{}", listener.local_addr().unwrap());
            opts.callback_timeout = Duration::from_secs(5);
            let plan = IdentityPlan::preview(opts.clone(), names, &cfg, &redactor)
                .await
                .unwrap();
            let server = tokio::spawn(serve_requests(
                listener,
                vec![(
                    "POST /app-manifests/code/conversions ",
                    201,
                    r#"{"id":77,"slug":"octo-agent-alejandro","pem":"converted-marker"}"#,
                )],
            ));
            let key = dir.path().join("alejandro.pem");
            let path = pool_json_path(dir.path());
            let mut messages = String::new();
            let err = plan
                .apply(&cfg, &redactor, |message| {
                    messages.push_str(message);
                    let url = message
                        .strip_prefix("Open ")
                        .unwrap()
                        .split_whitespace()
                        .next()
                        .unwrap();
                    if slot_taken {
                        write_test_pool(dir.path(), &key, &dir.path().join("readonly.pem"));
                    } else {
                        std::fs::write(&key, "original-marker").unwrap();
                    }
                    tokio::spawn(drive_loopback_callback(url.to_owned(), "code"));
                })
                .await
                .unwrap_err();
            server.await.unwrap();
            assert!(err.contains("recovery"), "{err}");
            messages.push_str(err);
            assert!(
                !messages.contains("converted-marker") && !messages.contains("original-marker")
            );
            if slot_taken {
                assert_eq!(
                    load_pool_file(dir.path(), "").unwrap().agents["alejandro"].app_id,
                    "20001"
                );
                assert!(!key.exists());
                std::fs::remove_file(path).unwrap();
            } else {
                assert_eq!(std::fs::read_to_string(&key).unwrap(), "original-marker");
                assert!(!path.exists());
                std::fs::remove_file(key).unwrap();
            }
            let recovery = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("recovery-alejandro-")
                })
                .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    recovery.metadata().unwrap().permissions().mode() & 0o777,
                    0o400
                );
            }
            let data: serde_json::Value =
                serde_json::from_slice(&std::fs::read(recovery).unwrap()).unwrap();
            assert_eq!(data["app"]["app_id"], "77");
            assert_eq!(data["pem"], "converted-marker");
            assert!(matches!(
                IdentityPlan::preview(opts.clone(), names, &cfg, &redactor).await,
                Err(reason) if reason.contains("recovery")
            ));
            opts.dry_run = true;
            assert!(matches!(
                provision_pool(&opts, &redactor, &mut Vec::new()).await,
                Err(PoolServiceError::Registration(reason)) if reason.contains("recovery")
            ));
        }
    }

    fn write_onboarding_pool(dir: &Path) -> PoolFile {
        let key = dir.join("key.pem");
        generate_test_rsa_pem(&key);
        write_test_pool(dir, &key, &key);
        let mut pool = load_pool_file(dir, "octo/demo").unwrap();
        for (i, name) in ["Beatriz", "Carlos", "Daniela"].iter().enumerate() {
            let mut record = pool.agents["alejandro"].clone();
            record.display_name = name.to_string();
            record.slug_key = name.to_ascii_lowercase();
            record.app_id = (i + 2).to_string();
            record.app_slug.clone_from(&record.slug_key);
            record.bot_login = format!("{}[bot]", record.app_slug);
            pool.agents.insert(record.slug_key.clone(), record);
        }
        pool.repo = "octo/other".into();
        save_pool_file(dir, &pool).unwrap();
        pool
    }

    #[tokio::test]
    async fn onboard_blocks_suspended_write_and_read_only_apps_until_restored() {
        use super::onboard::IdentityPlan;

        let dir = tempfile::tempdir().unwrap();
        let pool = write_onboarding_pool(dir.path());
        let cfg = fabrica_core::config::FabricaConfig::default();
        let redactor = SecretRedactor::new();
        let mut opts = ProvisionOptions::new("octo/demo", dir.path());
        for suspended in [Some("alejandro"), Some("readonly"), None] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            opts.api_base_url = format!("http://{}", listener.local_addr().unwrap());
            let mut responses = Vec::new();
            for app in [
                &pool.agents["alejandro"],
                &pool.agents["beatriz"],
                pool.read_only_app.as_ref().unwrap(),
            ] {
                let id = app.app_id.parse::<u64>().unwrap();
                let info = serde_json::json!({"id": id, "slug": app.app_slug});
                let manifest = if app.slug_key == "readonly" {
                    build_read_only_app_manifest
                } else {
                    build_agent_app_manifest
                };
                let suspended_at =
                    (suspended == Some(app.slug_key.as_str())).then_some("2026-12-11T00:00:00Z");
                let installation = serde_json::json!({
                    "id": id + 10,
                    "permissions": manifest(&app.slug_key, &opts.repo, "").default_permissions,
                    "suspended_at": suspended_at
                });
                responses.push(("GET /app ", 200, info.to_string()));
                responses.push((
                    "GET /repos/octo/demo/installation ",
                    200,
                    installation.to_string(),
                ));
            }
            let server = tokio::spawn(serve_requests(listener, responses));
            let plan = IdentityPlan::preview(opts.clone(), "Alejandro,Beatriz", &cfg, &redactor)
                .await
                .unwrap();
            server.await.unwrap();
            if let Some(key) = suspended {
                let reason = plan.needs_changes().unwrap_err();
                assert!(reason.contains("suspended") && reason.contains("administrator"));
                assert!(reason.contains("restore") && reason.contains("existing installation"));
                let mut lines = Vec::new();
                plan.describe(&redactor, |line| lines.push(line.to_owned()));
                assert!(
                    lines
                        .iter()
                        .any(|line| line.contains(key) && line.contains(reason))
                );
            } else {
                assert!(!plan.needs_changes().unwrap());
            }
            let result = plan
                .apply(&cfg, &redactor, |_| panic!("no browser steps"))
                .await;
            assert_eq!(result.is_err(), suspended.is_some());
        }
        assert_eq!(load_pool_file(dir.path(), "octo/demo").unwrap(), pool);
    }

    #[tokio::test]
    async fn onboard_reuses_named_subset_and_rejects_write_access_for_context() {
        use super::onboard::IdentityPlan;

        let dir = tempfile::tempdir().unwrap();
        let pool = write_onboarding_pool(dir.path());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut opts = ProvisionOptions::new("octo/demo", dir.path());
        opts.api_base_url = format!("http://{}", listener.local_addr().unwrap());
        let cfg = fabrica_core::config::FabricaConfig::default();
        let redactor = SecretRedactor::new();
        let write = r#"{"id":5,"permissions":{"contents":"write","issues":"write","pull_requests":"write","actions":"write"}}"#;
        let server = tokio::spawn(serve_requests(
            listener,
            vec![
                (
                    "GET /app ",
                    200,
                    r#"{"id":20001,"slug":"octo-agent-alejandro"}"#,
                ),
                ("GET /repos/octo/demo/installation ", 200, write),
                ("GET /app ", 200, r#"{"id":2,"slug":"beatriz"}"#),
                ("GET /repos/octo/demo/installation ", 200, write),
                ("GET /app ", 200, r#"{"id":3,"slug":"carlos"}"#),
                ("GET /repos/octo/demo/installation ", 200, write),
                (
                    "GET /app ",
                    200,
                    r#"{"id":10001,"slug":"octo-agent-readonly"}"#,
                ),
                ("GET /repos/octo/demo/installation ", 200, write),
            ],
        ));
        let plan = IdentityPlan::preview(opts, "Alejandro, BEATRIZ, Carlos", &cfg, &redactor)
            .await
            .unwrap();
        assert!(plan.needs_changes().unwrap_err().contains("read-only"));
        server.await.unwrap();
        assert_eq!(load_pool_file(dir.path(), "octo/demo").unwrap(), pool);
    }

    #[tokio::test]
    async fn onboard_never_replaces_ambiguous_or_incomplete_identities() {
        use super::onboard::IdentityPlan;

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("lost.pem");
        write_test_pool(dir.path(), &missing, &missing);
        let opts = ProvisionOptions::new("octo/demo", dir.path());
        let cfg = fabrica_core::config::FabricaConfig::default();
        let redactor = SecretRedactor::new();
        let names = "Alejandro,Carlos";
        let plan = IdentityPlan::preview(opts.clone(), names, &cfg, &redactor)
            .await
            .unwrap();
        assert!(
            plan.apply(&cfg, &redactor, |_| panic!("no browser steps"))
                .await
                .unwrap_err()
                .contains("recover")
        );
        let mut pool = load_pool_file(dir.path(), "octo/demo").unwrap();
        let mut alias = pool.agents["alejandro"].clone();
        alias.slug_key = "alias".into();
        pool.agents.insert("alias".into(), alias);
        save_pool_file(dir.path(), &pool).unwrap();
        assert!(matches!(
            IdentityPlan::preview(opts.clone(), names, &cfg, &redactor).await,
            Err(message) if message.contains("ambiguous")
        ));
        pool.agents.get_mut("alias").unwrap().display_name = "Another".into();
        save_pool_file(dir.path(), &pool).unwrap();
        assert!(matches!(
            IdentityPlan::preview(opts, "Alejandro,Another", &cfg, &redactor).await,
            Err(message) if message.contains("duplicate")
        ));
        assert_eq!(load_pool_file(dir.path(), "octo/demo").unwrap(), pool);
        assert!(!dir.path().join("carlos.pem").exists());
    }

    #[tokio::test]
    async fn status_verifies_write_and_read_only_apps_and_flags_bad_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let alejandro_key = tmp.path().join("alejandro.pem");
        let ro_key = tmp.path().join("readonly.pem");
        generate_test_rsa_pem(&alejandro_key);
        generate_test_rsa_pem(&ro_key);
        write_test_pool(tmp.path(), &alejandro_key, &ro_key);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_requests(
            listener,
            vec![
                (
                    "GET /app ",
                    200,
                    r#"{"id":20001,"slug":"octo-agent-alejandro","name":"octo-agent-alejandro"}"#,
                ),
                (
                    "GET /repos/octo/demo/installation ",
                    200,
                    r#"{"id":501,"permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write","statuses":"read","checks":"write","administration":"write"}}"#,
                ),
                (
                    "GET /app ",
                    200,
                    r#"{"id":10001,"slug":"octo-agent-readonly","name":"octo-agent-readonly"}"#,
                ),
                (
                    "GET /repos/octo/demo/installation ",
                    200,
                    r#"{"id":502,"permissions":{"metadata":"read","contents":"write"}}"#,
                ),
            ],
        ));

        let report = check_pool_status_with_base_url(
            &format!("http://{addr}"),
            tmp.path(),
            "octo/demo",
            &SecretRedactor::new(),
        )
        .await
        .unwrap();
        server.await.unwrap();

        assert!(!report.ok);
        assert_eq!(report.agents.len(), 1);
        assert!(report.agents[0].ok);
        assert_eq!(report.agents[0].installation_id, Some(501));
        assert_eq!(report.agents[0].statuses_read, Some(true));
        assert_eq!(report.agents[0].checks_write, Some(true));
        assert_eq!(report.agents[0].administration_write, Some(true));
        assert!(report.agents[0].detail.contains("checks: write granted"));
        assert!(report.agents[0].detail.contains("statuses: read"));
        assert!(report.agents[0].detail.contains("[WARN]"));
        assert!(report.agents[0].detail.contains("administration: write"));
        let ro = report.read_only_app.expect("read_only_app status");
        assert!(!ro.ok);
        assert!(ro.detail.contains("invalid non-read-only permissions"));
    }

    #[tokio::test]
    async fn status_skips_disabled_commit_statuses_but_enforces_checks_write() {
        let tmp = tempfile::tempdir().unwrap();
        let agent_key = tmp.path().join("alejandro.pem");
        let ro_key = tmp.path().join("readonly.pem");
        generate_test_rsa_pem(&agent_key);
        generate_test_rsa_pem(&ro_key);
        write_test_pool(tmp.path(), &agent_key, &ro_key);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_requests(
            listener,
            vec![
                (
                    "GET /app ",
                    200,
                    r#"{"id":20001,"slug":"octo-agent-alejandro","name":"octo-agent-alejandro"}"#,
                ),
                (
                    "GET /repos/octo/demo/installation ",
                    200,
                    r#"{"id":501,"permissions":{"contents":"write","issues":"write","pull_requests":"write","actions":"write","administration":"write"}}"#,
                ),
                (
                    "GET /app ",
                    200,
                    r#"{"id":10001,"slug":"octo-agent-readonly","name":"octo-agent-readonly"}"#,
                ),
                (
                    "GET /repos/octo/demo/installation ",
                    200,
                    r#"{"id":502,"permissions":{"contents":"read","statuses":"read"}}"#,
                ),
            ],
        ));

        let mut checks = ChecksConfig {
            include_commit_statuses: false,
            ..ChecksConfig::default()
        };
        checks.github_check_runs.mode = GitHubCheckRunsMode::Enforce;
        let report = check_pool_status_with_checks(
            &format!("http://{addr}"),
            tmp.path(),
            "octo/demo",
            &checks,
            &SecretRedactor::new(),
        )
        .await
        .unwrap();
        server.await.unwrap();

        assert!(!report.ok);
        let agent = &report.agents[0];
        assert!(!agent.ok);
        assert_eq!(agent.checks_write, Some(false));
        assert_eq!(agent.administration_write, Some(true));
        assert!(agent.detail.contains("checks: write missing"));
        assert!(agent.detail.contains("[WARN]"));
        assert!(agent.detail.contains("administration: write"));
        let ro = report.read_only_app.as_ref().unwrap();
        assert!(ro.ok);
        assert_eq!(ro.checks_write, None);
        for app in [agent, ro] {
            assert_eq!(app.statuses_read, None);
            assert!(app.detail.contains("Commit Status polling disabled"));
            assert!(!app.detail.contains("statuses: read"));
        }
    }

    #[tokio::test]
    async fn mint_returns_agent_and_readonly_tokens_and_rejects_invalid_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let alejandro_key = tmp.path().join("alejandro.pem");
        let ro_key = tmp.path().join("readonly.pem");
        generate_test_rsa_pem(&alejandro_key);
        generate_test_rsa_pem(&ro_key);
        write_test_pool(tmp.path(), &alejandro_key, &ro_key);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_requests(
            listener,
            vec![
                // 1. Valid agent mint
                (
                    "GET /repos/octo/demo/installation ",
                    200,
                    r#"{"id":501,"permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write"}}"#,
                ),
                (
                    "POST /app/installations/501/access_tokens ",
                    201,
                    r#"{"token":"ghs_agent_token_abc","permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write"}}"#,
                ),
                // 2. Valid read-only mint
                (
                    "GET /repos/octo/demo/installation ",
                    200,
                    r#"{"id":502,"permissions":{"metadata":"read","contents":"read","issues":"read"}}"#,
                ),
                (
                    "POST /app/installations/502/access_tokens ",
                    201,
                    r#"{"token":"ghs_readonly_token_xyz","permissions":{"metadata":"read","contents":"read","issues":"read"}}"#,
                ),
                // 3. Agent with missing write permissions -> rejected before minting
                (
                    "GET /repos/octo/demo/installation ",
                    200,
                    r#"{"id":501,"permissions":{"metadata":"read","contents":"read"}}"#,
                ),
            ],
        ));

        let base_url = format!("http://{addr}");
        let redactor = SecretRedactor::new();

        let agent_tok = mint_pool_token_with_base_url(
            &base_url,
            tmp.path(),
            "octo/demo",
            "alejandro",
            &redactor,
        )
        .await
        .unwrap();
        assert_eq!(agent_tok.expose(), "ghs_agent_token_abc");

        let ro_tok = mint_pool_token_with_base_url(
            &base_url,
            tmp.path(),
            "octo/demo",
            "readonly",
            &redactor,
        )
        .await
        .unwrap();
        assert_eq!(ro_tok.expose(), "ghs_readonly_token_xyz");

        let err = mint_pool_token_with_base_url(
            &base_url,
            tmp.path(),
            "octo/demo",
            "alejandro",
            &redactor,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PoolServiceError::GitHubApp(GitHubAppError::MissingAgentPermissions(_))
        ));

        server.await.unwrap();
    }

    fn generate_test_rsa_pem_string() -> String {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("key.pem");
        generate_test_rsa_pem(&path);
        std::fs::read_to_string(&path).unwrap()
    }

    #[tokio::test]
    async fn manifest_errors_never_echo_webhook_credentials() {
        let secret = uuid::Uuid::new_v4().to_string();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(serve_requests(
            listener,
            vec![
                (
                    "POST /app-manifests/code/conversions ",
                    422,
                    serde_json::json!({
                        "webhook_secret": secret, "message": format!("rejected {secret}")
                    })
                    .to_string(),
                ),
                (
                    "POST /app-manifests/code/conversions ",
                    500,
                    format!("invalid response {secret}"),
                ),
            ],
        ));
        for status in [422, 500] {
            let err = exchange_manifest_code_with_base_url(
                &base,
                "readonly",
                "code",
                &mut SecretRedactor::new(),
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains(&status.to_string()));
            assert!(!format!("{err:?} {err}").contains(&secret));
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn loopback_server_serves_manifest_html_rejects_csrf_mismatch_and_exchanges_unauthenticated()
     {
        let pem = generate_test_rsa_pem_string();
        let secret = uuid::Uuid::new_v4().to_string();
        let conversion_body = serde_json::json!({
            "id": 30001,
            "slug": "acme-agent-alejandro",
            "name": "acme-agent-alejandro",
            "pem": pem,
            "webhook_secret": secret,
            "html_url": "https://github.com/apps/acme-agent-alejandro"
        })
        .to_string();

        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let api_server = tokio::spawn(async move {
            let (mut socket, _) = api_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let first_line = req.lines().next().unwrap_or("");
            assert!(
                first_line.starts_with("POST /app-manifests/temp-code-123/conversions "),
                "unexpected request line: {first_line}"
            );
            // Critical requirement: must NOT send Authorization header on manifest conversion.
            assert!(
                !req.to_ascii_lowercase().contains("\r\nauthorization:"),
                "manifest conversion must be unauthenticated, got headers:\n{req}"
            );
            let resp = format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{conversion_body}",
                conversion_body.len()
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });

        let session = start_manifest_loopback_server(
            "acme-agent-alejandro",
            "acme/demo",
            Some("acme-org"),
            &format!("http://{api_addr}"),
            DEFAULT_GITHUB_WEB_BASE_URL,
            Duration::from_secs(10),
            build_agent_app_manifest,
        )
        .await
        .unwrap();

        let start_url = session.start_url().to_string();
        let callback_url = session.callback_url().to_string();
        let state = session.state().to_string();
        let mut redactor = SecretRedactor::new();

        let wait_handle =
            tokio::spawn(async move { session.wait_for_conversion(&mut redactor).await });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // 1. GET /start returns auto-submitting manifest HTML targeting the org URL.
        let start_resp = client.get(&start_url).send().await.unwrap();
        assert_eq!(start_resp.status().as_u16(), 200);
        let html = start_resp.text().await.unwrap();
        assert!(html.contains(&format!(
            "https://github.com/organizations/acme-org/settings/apps/new?state={state}"
        )));
        assert!(html.contains("name=\"manifest\""));
        assert!(html.contains("document.getElementById(\"manifest-form\").submit()"));

        // 2. CSRF state mismatch is rejected with HTTP 400 and server stays alive.
        let bad_state_resp = client
            .get(format!("{callback_url}?code=temp-code-123&state=wrong"))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_state_resp.status().as_u16(), 400);

        // 3. Missing code is also rejected with HTTP 400.
        let missing_code_resp = client
            .get(format!("{callback_url}?state={state}"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_code_resp.status().as_u16(), 400);

        // 4. Valid callback exchanges code unauthenticated and redirects to installation page.
        let ok_resp = client
            .get(format!("{callback_url}?code=temp-code-123&state={state}"))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status().as_u16(), 302);
        assert_eq!(
            ok_resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok()),
            Some("https://github.com/apps/acme-agent-alejandro/installations/new")
        );

        let (converted, install_url) = wait_handle.await.unwrap().unwrap();
        api_server.await.unwrap();
        assert!(!format!("{converted:?}").contains(&secret));
        assert_eq!(converted.id, 30001);
        assert_eq!(converted.slug, "acme-agent-alejandro");
        assert_eq!(
            install_url,
            "https://github.com/apps/acme-agent-alejandro/installations/new"
        );
    }

    async fn drive_loopback_callback(start_url: String, code: &'static str) {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let html = client
            .get(&start_url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let marker = "state=";
        let state_start = html.find(marker).expect("state param in form action") + marker.len();
        let state_end = html[state_start..]
            .find('"')
            .expect("closing quote after state")
            + state_start;
        let state = &html[state_start..state_end];
        let callback_url = start_url.replace("/start", "/callback");
        let resp = client
            .get(format!("{callback_url}?code={code}&state={state}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 302);
    }

    #[tokio::test]
    async fn provision_webhook_retains_app_even_if_secret_is_missing_or_destination_races() {
        use fabrica_core::pool::{PoolEnvFormat, format_pool_env};

        for (missing, race) in [(false, false), (true, false), (false, true)] {
            let tmp = tempfile::tempdir().unwrap();
            let mut pool = write_onboarding_pool(tmp.path());
            pool.read_only_app = None;
            save_pool_file(tmp.path(), &pool).unwrap();
            let file = tmp.path().join("webhook.key");
            let secret = uuid::Uuid::new_v4().to_string();
            let conversion = serde_json::json!({
                "id": 901, "slug": "acme-agent-readonly", "pem": generate_test_rsa_pem_string(),
                "webhook_secret": (!missing).then_some(&secret)
            });
            let mut responses = vec![(
                "POST /app-manifests/hook/conversions ",
                201,
                conversion.to_string(),
            )];
            if !missing && !race {
                responses.push(("GET /repos/acme/demo/installation ", 200,
                    r#"{"id":799,"permissions":{"metadata":"read","contents":"read","issues":"read","pull_requests":"read","actions":"read","checks":"read"}}"#.to_string()));
            }
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut opts = ProvisionOptions::new("acme/demo", tmp.path());
            opts.api_base_url = format!("http://{}", listener.local_addr().unwrap());
            opts.readonly_only = true;
            opts.webhook_url = Some("https://receiver.example/hook".into());
            opts.webhook_secret_file = Some(file.clone());
            opts.callback_timeout = Duration::from_secs(5);
            opts.skip_install_wait = true;
            let server = tokio::spawn(serve_requests(listener, responses));
            let mut out = Vec::new();
            let result =
                provision_pool_with_hook(&opts, &SecretRedactor::new(), &mut out, |start| {
                    if race {
                        std::fs::write(&file, "keep").unwrap();
                    }
                    tokio::spawn(drive_loopback_callback(start.to_string(), "hook"));
                })
                .await;
            let saved = load_pool_file(tmp.path(), "acme/demo").unwrap();
            assert_eq!(saved.read_only_app.as_ref().unwrap().app_id, "901");
            let env = format_pool_env(&saved, &opts.repo, None, PoolEnvFormat::Dotenv, true, None)
                .unwrap();
            let json = std::fs::read_to_string(tmp.path().join("pool.json")).unwrap();
            let output = String::from_utf8(out).unwrap();
            assert!(!format!("{opts:?}{result:?}{output}{env}{json}").contains(&secret));
            if missing || race {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("disable the webhook")
                );
                if race {
                    assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
                } else {
                    assert!(!file.exists());
                }
            } else {
                assert!(result.unwrap().registered_read_only);
                assert!(std::fs::read(&file).unwrap() == secret.as_bytes());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
                }
            }
            opts.webhook_secret_file = Some(tmp.path().join("other.key"));
            let err =
                provision_pool_with_hook(&opts, &SecretRedactor::new(), &mut Vec::new(), |_| {
                    panic!("must not re-register an existing App");
                })
                .await
                .unwrap_err();
            assert!(err.to_string().contains("App settings"));
            assert_eq!(
                std::fs::read_to_string(tmp.path().join("pool.json")).unwrap(),
                json
            );
            assert!(!tmp.path().join("other.key").exists());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn provision_pool_multi_agent_idempotent_skip_readonly_upgrade_and_file_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let pool_dir = tmp.path().join("pool");
        let pem_a = generate_test_rsa_pem_string();
        let pem_b = generate_test_rsa_pem_string();
        let pem_ro = generate_test_rsa_pem_string();

        // Phase 1: Provision 2 agents (--count 2 --skip-readonly) with install polling (404 -> 200).
        let conv_a = serde_json::json!({
            "id": 40001,
            "slug": "acme-agent-alejandro",
            "name": "acme-agent-alejandro",
            "pem": pem_a,
            "html_url": "https://github.com/apps/acme-agent-alejandro"
        })
        .to_string();
        let conv_b = serde_json::json!({
            "id": 40002,
            "slug": "acme-agent-beatriz",
            "name": "acme-agent-beatriz",
            "pem": pem_b,
            "html_url": "https://github.com/apps/acme-agent-beatriz"
        })
        .to_string();
        let conv_ro = serde_json::json!({
            "id": 40099,
            "slug": "acme-agent-readonly",
            "name": "acme-agent-readonly",
            "pem": pem_ro,
            "html_url": "https://github.com/apps/acme-agent-readonly"
        })
        .to_string();

        let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let api_server = tokio::spawn(async move {
            let responses = vec![
                // Alejandro registration + initial 404 + poll 200
                ("POST /app-manifests/code-1/conversions ", 201u16, conv_a),
                (
                    "GET /repos/acme/demo/installation ",
                    404,
                    r#"{"message":"Not Found"}"#.to_string(),
                ),
                (
                    "GET /repos/acme/demo/installation ",
                    200,
                    r#"{"id":701,"permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write"}}"#.to_string(),
                ),
                // Beatriz registration + immediate 200
                ("POST /app-manifests/code-2/conversions ", 201, conv_b),
                (
                    "GET /repos/acme/demo/installation ",
                    200,
                    r#"{"id":702,"permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write"}}"#.to_string(),
                ),
                // Phase 2 (idempotent re-run): no manifest conversions, only installation checks
                (
                    "GET /repos/acme/demo/installation ",
                    200,
                    r#"{"id":701,"permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write"}}"#.to_string(),
                ),
                (
                    "GET /repos/acme/demo/installation ",
                    200,
                    r#"{"id":702,"permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write"}}"#.to_string(),
                ),
                // Phase 3 (--readonly-only upgrade): manifest conversion + read-only verification
                ("POST /app-manifests/code-ro/conversions ", 201, conv_ro),
                (
                    "GET /repos/acme/demo/installation ",
                    200,
                    r#"{"id":799,"permissions":{"metadata":"read","contents":"read","issues":"read","pull_requests":"read","actions":"read","checks":"read"}}"#.to_string(),
                ),
            ];

            for (expected_prefix, status_code, body) in responses {
                let (mut socket, _) = api_listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                assert!(
                    first_line.starts_with(expected_prefix),
                    "expected '{expected_prefix}', got '{first_line}'"
                );
                if expected_prefix.starts_with("POST /app-manifests/") {
                    assert!(!req.to_ascii_lowercase().contains("\r\nauthorization:"));
                }
                let reason = match status_code {
                    200 => "OK",
                    201 => "Created",
                    404 => "Not Found",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status_code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let base_url = format!("http://{api_addr}");
        let redactor = SecretRedactor::new();

        // Phase 1: provision 2 agents
        let mut opts = ProvisionOptions::new("acme/demo", &pool_dir);
        opts.count = Some(2);
        opts.skip_readonly = true;
        opts.api_base_url.clone_from(&base_url);
        opts.callback_timeout = Duration::from_secs(10);
        opts.install_wait_timeout = Duration::from_secs(10);
        opts.install_poll_interval = Duration::from_millis(10);

        let mut out1 = Vec::new();
        let mut step = 0usize;
        let outcome1 = provision_pool_with_hook(&opts, &redactor, &mut out1, |start_url| {
            step += 1;
            let code = if step == 1 { "code-1" } else { "code-2" };
            tokio::spawn(drive_loopback_callback(start_url.to_string(), code));
        })
        .await
        .unwrap();

        assert_eq!(outcome1.registered_agents, vec!["alejandro", "beatriz"]);
        assert_eq!(outcome1.skipped_agents, Vec::<String>::new());
        let out1_text = String::from_utf8(out1).unwrap();
        assert!(!out1_text.contains("BEGIN RSA PRIVATE KEY"));
        assert!(!out1_text.contains("BEGIN PRIVATE KEY"));

        // Verify Unix permissions: 0400 for .pem keys, 0600 for pool.json.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let key_mode = std::fs::metadata(pool_dir.join("alejandro.pem"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(key_mode, 0o400);
            let pool_mode = std::fs::metadata(pool_dir.join("pool.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(pool_mode, 0o600);
        }

        // Phase 2: idempotent re-run skips both agents without invoking loopback server.
        let mut out2 = Vec::new();
        let outcome2 = provision_pool_with_hook(&opts, &redactor, &mut out2, |_| {
            panic!("idempotent re-run must not start loopback registration");
        })
        .await
        .unwrap();
        assert_eq!(outcome2.registered_agents, Vec::<String>::new());
        assert_eq!(outcome2.skipped_agents, vec!["alejandro", "beatriz"]);

        // Phase 3: upgrade existing pool with --readonly-only, preserving existing agents.
        let mut ro_opts = ProvisionOptions::new("acme/demo", &pool_dir);
        ro_opts.readonly_only = true;
        ro_opts.api_base_url = base_url;
        ro_opts.callback_timeout = Duration::from_secs(10);
        ro_opts.install_wait_timeout = Duration::from_secs(10);
        ro_opts.install_poll_interval = Duration::from_millis(10);

        let mut out3 = Vec::new();
        let outcome3 = provision_pool_with_hook(&ro_opts, &redactor, &mut out3, |start_url| {
            tokio::spawn(drive_loopback_callback(start_url.to_string(), "code-ro"));
        })
        .await
        .unwrap();
        assert!(outcome3.registered_read_only);
        assert_eq!(outcome3.registered_agents, Vec::<String>::new());

        let saved_pool = load_pool_file(&pool_dir, "acme/demo").unwrap();
        assert_eq!(saved_pool.agents.len(), 2);
        assert!(saved_pool.agents.contains_key("alejandro"));
        assert!(saved_pool.agents.contains_key("beatriz"));
        assert_eq!(
            saved_pool.read_only_app.as_ref().map(|r| r.app_id.as_str()),
            Some("40099")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro_mode = std::fs::metadata(pool_dir.join("readonly.pem"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(ro_mode, 0o400);
        }

        api_server.await.unwrap();
    }

    #[tokio::test]
    async fn provision_pool_rejects_invalid_write_and_readonly_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let alejandro_key = tmp.path().join("alejandro.pem");
        let ro_key = tmp.path().join("readonly.pem");
        generate_test_rsa_pem(&alejandro_key);
        generate_test_rsa_pem(&ro_key);
        write_test_pool(tmp.path(), &alejandro_key, &ro_key);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve_requests(
            listener,
            vec![
                // Agent missing write permissions
                (
                    "GET /repos/octo/demo/installation ",
                    200,
                    r#"{"id":801,"permissions":{"metadata":"read","contents":"read"}}"#,
                ),
                // Read-only App holding write permission
                (
                    "GET /repos/octo/demo/installation ",
                    200,
                    r#"{"id":802,"permissions":{"metadata":"read","issues":"write"}}"#,
                ),
                (
                    "GET /repos/octo/demo/installation ",
                    200,
                    r#"{"id":802,"suspended_at":"2026-12-11T00:00:00Z"}"#,
                ),
                ("GET /repos/octo/demo/installation ", 200, r#"{"id":801}"#),
            ],
        ));

        let redactor = SecretRedactor::new();

        let mut agent_opts = ProvisionOptions::new("octo/demo", tmp.path());
        agent_opts.name = Some("alejandro".to_string());
        agent_opts.skip_readonly = true;
        agent_opts.api_base_url = format!("http://{addr}");
        let mut out = Vec::new();
        let agent_err = provision_pool(&agent_opts, &redactor, &mut out)
            .await
            .unwrap_err();
        assert!(matches!(
            agent_err,
            PoolServiceError::GitHubApp(GitHubAppError::MissingAgentPermissions(_))
        ));

        let mut ro_opts = ProvisionOptions::new("octo/demo", tmp.path());
        ro_opts.readonly_only = true;
        ro_opts.api_base_url = format!("http://{addr}");
        let ro_err = provision_pool(&ro_opts, &redactor, &mut out)
            .await
            .unwrap_err();
        assert!(matches!(
            ro_err,
            PoolServiceError::GitHubApp(GitHubAppError::InvalidPermissions(_))
        ));

        ro_opts.skip_install_wait = true;
        agent_opts.skip_install_wait = true;
        assert!(matches!(
            provision_pool(&ro_opts, &redactor, &mut out).await,
            Err(PoolServiceError::GitHubApp(GitHubAppError::Suspended))
        ));
        assert!(matches!(
            provision_pool(&agent_opts, &redactor, &mut out).await,
            Err(PoolServiceError::GitHubApp(
                GitHubAppError::IncompleteInstallation
            ))
        ));
        assert!(
            !String::from_utf8(out)
                .unwrap()
                .contains("/installations/new")
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn provision_pool_dry_run_makes_zero_mutations() {
        let tmp = tempfile::tempdir().unwrap();
        let pool_dir = tmp.path().join("never-created");

        let mut opts = ProvisionOptions::new("acme/demo", &pool_dir);
        opts.count = Some(2);
        opts.org = Some("acme-org".to_string());
        opts.dry_run = true;

        let mut out = Vec::new();
        let outcome = provision_pool(&opts, &SecretRedactor::new(), &mut out)
            .await
            .unwrap();
        assert!(outcome.dry_run);
        assert!(!pool_dir.exists(), "dry-run must not create pool_dir");

        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("[dry-run] Target repository: acme/demo"));
        assert!(text.contains("[dry-run] Registration host: org 'acme-org'"));
        assert!(text.contains("Alejandro"));
        assert!(text.contains("Beatriz"));
        assert!(text.contains("Read-only (shared)"));
        assert!(text.contains("Agent write permissions:"));
        assert!(text.contains("Read-only App permissions:"));
    }

    #[cfg(unix)]
    #[test]
    fn save_pool_file_overwrites_atomically_via_rename() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let tmp = tempfile::tempdir().unwrap();
        let pool_dir = tmp.path().join("pool");

        let mut initial = PoolFile::empty("acme/demo");
        initial.repo = "acme/initial".to_string();
        let first_path = save_pool_file(&pool_dir, &initial).unwrap();
        let first_ino = std::fs::metadata(&first_path).unwrap().ino();

        let mut updated = PoolFile::empty("acme/updated");
        updated.repo = "acme/updated".to_string();
        let second_path = save_pool_file(&pool_dir, &updated).unwrap();
        assert_eq!(first_path, second_path);

        let second_meta = std::fs::metadata(&second_path).unwrap();
        assert_ne!(
            first_ino,
            second_meta.ino(),
            "expected pool.json overwrite to replace inode via rename rather than truncate in place"
        );
        assert_eq!(second_meta.permissions().mode() & 0o777, 0o600);

        let raw = std::fs::read_to_string(&second_path).unwrap();
        assert!(
            raw.ends_with('\n'),
            "pool.json must preserve trailing newline"
        );
        let reloaded = load_pool_file(&pool_dir, "acme/fallback").unwrap();
        assert_eq!(reloaded.repo, "acme/updated");

        let mut entries: Vec<String> = std::fs::read_dir(&pool_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["pool.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn write_private_key_file_overwrites_readonly_key_atomically_via_rename() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let tmp = tempfile::tempdir().unwrap();
        let pool_dir = tmp.path().join("pool");

        let first_pem = SecretString::new(
            "-----BEGIN RSA PRIVATE KEY-----\nFIRST\n-----END RSA PRIVATE KEY-----\n",
        );
        let first_path = write_private_key_file(&pool_dir, "alejandro", &first_pem).unwrap();
        let first_meta = std::fs::metadata(&first_path).unwrap();
        assert_eq!(first_meta.permissions().mode() & 0o777, 0o400);
        let first_ino = first_meta.ino();

        let second_pem = SecretString::new(
            "-----BEGIN RSA PRIVATE KEY-----\nSECOND\n-----END RSA PRIVATE KEY-----\n",
        );
        let second_path = write_private_key_file(&pool_dir, "alejandro", &second_pem).unwrap();
        assert_eq!(first_path, second_path);

        let second_meta = std::fs::metadata(&second_path).unwrap();
        assert_ne!(
            first_ino,
            second_meta.ino(),
            "expected .pem overwrite to replace inode via rename rather than truncate in place"
        );
        assert_eq!(second_meta.permissions().mode() & 0o777, 0o400);
        assert_eq!(
            std::fs::read_to_string(&second_path).unwrap(),
            second_pem.expose()
        );

        let mut entries: Vec<String> = std::fs::read_dir(&pool_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["alejandro.pem"]);
    }

    #[test]
    fn write_file_atomically_preserves_original_and_cleans_temp_on_partial_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let pool_dir = tmp.path().join("pool");
        ensure_pool_dir_secure(&pool_dir).unwrap();

        let original_bytes = b"{\"version\":1,\"repo\":\"acme/original\"}\n";
        let target = write_file_atomically(&pool_dir, "pool.json", original_bytes, 0o600).unwrap();

        #[cfg(unix)]
        let original_ino = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&target).unwrap().ino()
        };

        let err = write_file_atomically_with(&pool_dir, "pool.json", 0o600, true, |file| {
            file.write_all(b"{\"version\":1,\"repo\":\"acme/corrupt")?;
            Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "simulated ENOSPC",
            ))
        })
        .unwrap_err();
        assert!(matches!(err, PoolServiceError::Io { .. }));

        assert_eq!(std::fs::read(&target).unwrap(), original_bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&target).unwrap().ino(), original_ino);
        }

        let mut entries: Vec<String> = std::fs::read_dir(&pool_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["pool.json"]);
    }
}
