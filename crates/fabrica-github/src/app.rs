use chrono::{DateTime, Utc};
use fabrica_core::agent::WorkflowPushCapability;
use fabrica_core::copilot::{
    BoxFuture, CredentialLeaseError, ReadOnlyCredentialProvider, ReadOnlyTokenLease,
};
use fabrica_core::diagnostics::{
    ALLOWED_READ_ONLY_APP_PERMISSIONS, AgentAppPermissionError, ReadOnlyCredentialError,
    validate_agent_app_permissions, validate_read_only_app_permissions, validate_read_only_token,
};
use fabrica_core::routing::Actor;
use fabrica_core::secret::{SecretRedactor, SecretString};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex as AsyncMutex;

pub const DEFAULT_GITHUB_API_BASE_URL: &str = "https://api.github.com";
const AGENT_TOKEN_REFRESH_MARGIN_SECS: i64 = 300;

#[derive(Debug, Serialize)]
struct AppJwtClaims {
    iat: i64,
    exp: i64,
    iss: String,
}

#[derive(Debug, Deserialize)]
pub struct InstallationResponse {
    id: u64,
    suspended_at: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    permissions: BTreeMap<String, String>,
}

impl InstallationResponse {
    pub(crate) fn is_suspended(&self) -> bool {
        self.suspended_at.is_some()
    }

    pub fn administration_warning(&self) -> Option<&'static str> {
        let can_administer = self.permissions.iter().any(|(scope, level)| {
            scope.eq_ignore_ascii_case("administration")
                && (level.eq_ignore_ascii_case("write") || level.eq_ignore_ascii_case("admin"))
        });
        can_administer.then_some(
            "remove administration: write from the agent App; agents must not be able to change repository rules",
        )
    }

    pub fn verify_agent(self) -> Result<(u64, BTreeMap<String, String>), GitHubAppError> {
        validate_agent_app_permissions(&self.permissions)?;
        Ok((self.id, self.permissions))
    }

    pub(crate) fn verify_read_only(
        self,
    ) -> Result<(u64, BTreeMap<String, String>), GitHubAppError> {
        validate_read_only_app_permissions(&self.permissions)?;
        Ok((self.id, self.permissions))
    }
}

#[derive(Debug, Serialize)]
struct AccessTokenRequest {
    repositories: Vec<String>,
    permissions: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct AccessTokenResponse {
    token: String,
    #[serde(default)]
    expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    permissions: BTreeMap<String, String>,
}

/// A short-lived read-only GitHub App installation token minted for a single stage.
#[derive(Debug, Clone)]
pub struct MintedReadOnlyToken {
    pub token: SecretString,
    pub installation_id: u64,
    pub expires_at: Option<DateTime<Utc>>,
    pub permissions: BTreeMap<String, String>,
}

#[derive(Debug, thiserror::Error)]
pub enum GitHubAppError {
    #[error("failed to read GitHub App private key file '{path}': {message}")]
    KeyFileRead { path: String, message: String },

    #[error("invalid RSA PEM private key in '{path}': {message}")]
    InvalidPem { path: String, message: String },

    #[error("failed to sign GitHub App JWT: {0}")]
    JwtSign(String),

    #[error("GitHub App API request failed: {0}")]
    Http(String),

    #[error("GitHub App API request failed: {0}")]
    InstallationNotFound(String),

    #[error("GitHub App installation is suspended; ask an administrator to restore it")]
    Suspended,

    #[error("incomplete GitHub App installation response; retry before changing grants")]
    IncompleteInstallation,

    #[error("invalid repository identifier '{0}' (expected <owner>/<name>)")]
    InvalidRepo(String),

    #[error("{0}")]
    InvalidPermissions(#[from] ReadOnlyCredentialError),

    #[error("{0}")]
    MissingAgentPermissions(#[from] AgentAppPermissionError),
}

/// Authenticated GitHub App metadata returned by `GET /app`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AgentAppInfo {
    pub id: u64,
    pub slug: String,
    #[serde(default)]
    pub name: String,
    pub(crate) permissions: Option<BTreeMap<String, String>>,
    owner: Option<AppOwner>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct AppOwner {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    login: String,
}

impl AgentAppInfo {
    pub(crate) fn permissions_settings(&self) -> Option<String> {
        let owner = self.owner.as_ref()?;
        let path = match owner.kind.as_str() {
            "User" => String::new(),
            "Organization"
                if !owner.login.is_empty()
                    && owner
                        .login
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-') =>
            {
                format!("/organizations/{}", owner.login)
            }
            _ => return None,
        };
        Some(format!(
            "https://github.com{path}/settings/apps/{}/permissions",
            self.slug
        ))
    }

    /// Returns the canonical GitHub bot actor login (`<slug>[bot]`).
    pub fn bot_login(&self) -> String {
        format!("{}[bot]", self.slug.trim())
    }

    pub fn to_actor(&self) -> Actor {
        Actor {
            login: self.bot_login(),
            is_bot: true,
        }
    }
}

#[derive(Debug, Serialize)]
struct AgentAccessTokenRequest {
    repositories: Vec<String>,
}

/// Optional ADR 0020 permissions granted to the agent App installation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentAppCapabilities {
    pub checks_write: bool,
    pub statuses_read: bool,
}

impl AgentAppCapabilities {
    pub fn from_permissions(permissions: &BTreeMap<String, String>) -> Self {
        let mut capabilities = Self::default();
        for (scope, level) in permissions {
            let write = level.eq_ignore_ascii_case("write") || level.eq_ignore_ascii_case("admin");
            if scope.eq_ignore_ascii_case("checks") {
                capabilities.checks_write = write;
            } else if scope.eq_ignore_ascii_case("statuses") {
                capabilities.statuses_read = write || level.eq_ignore_ascii_case("read");
            }
        }
        capabilities
    }

    pub fn checks_write_detail(self, app_slug: &str) -> String {
        if self.checks_write {
            "checks: write granted".to_string()
        } else {
            format!(
                "checks: write missing; enable Checks (Read & write) at https://github.com/settings/apps/{app_slug}/permissions and accept the updated permissions on the repository installation"
            )
        }
    }

    pub fn statuses_read_detail(self, app_slug: &str) -> String {
        if self.statuses_read {
            "statuses: read granted".to_string()
        } else {
            format!(
                "statuses: read missing; enable Commit statuses (Read-only) at https://github.com/settings/apps/{app_slug}/permissions and accept the updated permissions on the repository installation"
            )
        }
    }
}

/// A short-lived repository-scoped GitHub App installation token minted for an agent actor.
#[derive(Debug, Clone)]
pub struct MintedAgentToken {
    pub token: SecretString,
    pub installation_id: u64,
    pub expires_at: Option<DateTime<Utc>>,
    pub permissions: BTreeMap<String, String>,
    pub capabilities: AgentAppCapabilities,
}

/// Validates a GitHub App PEM private key and generates a short-lived RS256 App JWT.
pub fn build_app_jwt(app_id: &str, key_file: &Path) -> Result<String, GitHubAppError> {
    let pem_bytes = std::fs::read(key_file).map_err(|e| GitHubAppError::KeyFileRead {
        path: key_file.display().to_string(),
        message: e.to_string(),
    })?;
    let encoding_key =
        EncodingKey::from_rsa_pem(&pem_bytes).map_err(|e| GitHubAppError::InvalidPem {
            path: key_file.display().to_string(),
            message: e.to_string(),
        })?;

    let now = Utc::now().timestamp();
    let claims = AppJwtClaims {
        iat: now - 60,
        exp: now + 300,
        iss: app_id.trim().to_string(),
    };

    jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &encoding_key)
        .map_err(|e| GitHubAppError::JwtSign(e.to_string()))
}

fn build_http_client(redactor: &SecretRedactor) -> Result<reqwest::Client, GitHubAppError> {
    reqwest::Client::builder()
        .user_agent(format!("fabrica-github/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))
}

/// Verifies a configured read-only GitHub App against the target repository via pure-Rust `rustls`,
/// confirming the App installation exists and holds strictly read-only permissions (no `write` or `admin`).
pub async fn verify_read_only_app_installation(
    app_id: &str,
    key_file: &Path,
    repo: &str,
    redactor: &SecretRedactor,
) -> Result<(u64, BTreeMap<String, String>), GitHubAppError> {
    verify_read_only_app_installation_with_base_url(
        DEFAULT_GITHUB_API_BASE_URL,
        app_id,
        key_file,
        repo,
        redactor,
    )
    .await
}

pub async fn verify_read_only_app_installation_with_base_url(
    api_base_url: &str,
    app_id: &str,
    key_file: &Path,
    repo: &str,
    redactor: &SecretRedactor,
) -> Result<(u64, BTreeMap<String, String>), GitHubAppError> {
    inspect_agent_app_installation(api_base_url, app_id, key_file, repo, redactor)
        .await?
        .verify_read_only()
}

/// Mints a short-lived, repository-scoped, strictly read-only GitHub App installation token
/// via `rustls` and verifies the returned permissions map contains zero `write`/`admin` scopes.
pub async fn mint_read_only_installation_token(
    app_id: &str,
    key_file: &Path,
    repo: &str,
    redactor: &SecretRedactor,
) -> Result<MintedReadOnlyToken, GitHubAppError> {
    mint_read_only_installation_token_with_base_url(
        DEFAULT_GITHUB_API_BASE_URL,
        app_id,
        key_file,
        repo,
        redactor,
    )
    .await
}

pub async fn mint_read_only_installation_token_with_base_url(
    api_base_url: &str,
    app_id: &str,
    key_file: &Path,
    repo: &str,
    redactor: &SecretRedactor,
) -> Result<MintedReadOnlyToken, GitHubAppError> {
    let (_, repo_name) = repo
        .split_once('/')
        .filter(|(owner, name)| !owner.is_empty() && !name.is_empty() && !name.contains('/'))
        .ok_or_else(|| GitHubAppError::InvalidRepo(repo.to_string()))?;

    let (installation_id, installation_perms) = verify_read_only_app_installation_with_base_url(
        api_base_url,
        app_id,
        key_file,
        repo,
        redactor,
    )
    .await?;

    let mut requested_perms = BTreeMap::new();
    for &allowed in ALLOWED_READ_ONLY_APP_PERMISSIONS {
        if installation_perms
            .keys()
            .any(|k| k.eq_ignore_ascii_case(allowed))
        {
            requested_perms.insert(allowed.to_string(), "read".to_string());
        }
    }

    let jwt = build_app_jwt(app_id, key_file)?;
    let client = build_http_client(redactor)?;
    let url = format!(
        "{}/app/installations/{installation_id}/access_tokens",
        api_base_url.trim_end_matches('/')
    );
    let body = AccessTokenRequest {
        repositories: vec![repo_name.to_string()],
        permissions: requested_perms,
    };

    let resp = client
        .post(&url)
        .header("Accept", "application/vnd.github+json")
        .header("Authorization", format!("Bearer {jwt}"))
        .json(&body)
        .send()
        .await
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;

    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;

    if !status.is_success() {
        return Err(GitHubAppError::Http(format!(
            "POST {url} returned HTTP {status}: {}",
            redactor.redact(text.trim())
        )));
    }

    let minted: AccessTokenResponse = serde_json::from_str(&text)
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;

    validate_read_only_token(&minted.token, None)?;
    validate_read_only_app_permissions(&minted.permissions)?;

    Ok(MintedReadOnlyToken {
        token: SecretString::new(minted.token),
        installation_id,
        expires_at: minted.expires_at,
        permissions: minted.permissions,
    })
}

/// Revokes a minted GitHub App installation token (`DELETE /installation/token`) on stage exit.
pub async fn revoke_installation_token(
    token: &SecretString,
    redactor: &SecretRedactor,
) -> Result<(), GitHubAppError> {
    revoke_installation_token_with_base_url(DEFAULT_GITHUB_API_BASE_URL, token, redactor).await
}

pub async fn revoke_installation_token_with_base_url(
    api_base_url: &str,
    token: &SecretString,
    redactor: &SecretRedactor,
) -> Result<(), GitHubAppError> {
    let client = build_http_client(redactor)?;
    let url = format!("{}/installation/token", api_base_url.trim_end_matches('/'));
    let resp = client
        .delete(&url)
        .header("Accept", "application/vnd.github+json")
        .header("Authorization", format!("Bearer {}", token.expose()))
        .send()
        .await
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;

    let status = resp.status();
    if status.is_success() || status.as_u16() == 401 || status.as_u16() == 404 {
        return Ok(());
    }

    let text = resp.text().await.unwrap_or_default();
    Err(GitHubAppError::Http(format!(
        "DELETE {url} returned HTTP {status}: {}",
        redactor.redact(text.trim())
    )))
}

/// Resolves the authenticated GitHub App's slug and ID via `GET /app` using an RS256 App JWT.
pub async fn fetch_authenticated_app_info(
    app_id: &str,
    key_file: &Path,
    redactor: &SecretRedactor,
) -> Result<AgentAppInfo, GitHubAppError> {
    fetch_authenticated_app_info_with_base_url(
        DEFAULT_GITHUB_API_BASE_URL,
        app_id,
        key_file,
        redactor,
    )
    .await
}

pub async fn fetch_authenticated_app_info_with_base_url(
    api_base_url: &str,
    app_id: &str,
    key_file: &Path,
    redactor: &SecretRedactor,
) -> Result<AgentAppInfo, GitHubAppError> {
    let jwt = build_app_jwt(app_id, key_file)?;
    let client = build_http_client(redactor)?;
    let url = format!("{}/app", api_base_url.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("Authorization", format!("Bearer {jwt}"))
        .send()
        .await
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;

    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;

    if !status.is_success() {
        return Err(GitHubAppError::Http(format!(
            "GET {url} returned HTTP {status}: {}",
            redactor.redact(text.trim())
        )));
    }

    serde_json::from_str(&text).map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))
}

/// Verifies a per-agent GitHub App installation on `repo` holds all required write permissions
/// (`contents: write`, `issues: write`, `pull_requests: write`, `actions: write`) per ADR 0006.
pub async fn verify_agent_app_installation(
    app_id: &str,
    key_file: &Path,
    repo: &str,
    redactor: &SecretRedactor,
) -> Result<(u64, BTreeMap<String, String>), GitHubAppError> {
    verify_agent_app_installation_with_base_url(
        DEFAULT_GITHUB_API_BASE_URL,
        app_id,
        key_file,
        repo,
        redactor,
    )
    .await
}

pub async fn verify_agent_app_installation_with_base_url(
    api_base_url: &str,
    app_id: &str,
    key_file: &Path,
    repo: &str,
    redactor: &SecretRedactor,
) -> Result<(u64, BTreeMap<String, String>), GitHubAppError> {
    inspect_agent_app_installation(api_base_url, app_id, key_file, repo, redactor)
        .await?
        .verify_agent()
}

/// Inspect excess privileges even when a required grant is also missing.
pub async fn inspect_agent_app_installation(
    api_base_url: &str,
    app_id: &str,
    key_file: &Path,
    repo: &str,
    redactor: &SecretRedactor,
) -> Result<InstallationResponse, GitHubAppError> {
    let jwt = build_app_jwt(app_id, key_file)?;
    let client = build_http_client(redactor)?;
    let url = format!(
        "{}/repos/{repo}/installation",
        api_base_url.trim_end_matches('/')
    );
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("Authorization", format!("Bearer {jwt}"))
        .send()
        .await
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;

    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;

    if !status.is_success() {
        let message = format!(
            "GET {url} returned HTTP {status}: {}",
            redactor.redact(text.trim())
        );
        return Err(if status == reqwest::StatusCode::NOT_FOUND {
            GitHubAppError::InstallationNotFound(message)
        } else {
            GitHubAppError::Http(message)
        });
    }

    let installation: InstallationResponse = serde_json::from_str(&text)
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;
    if installation.suspended_at.is_some() {
        return Err(GitHubAppError::Suspended);
    }
    if installation.id == 0 || installation.permissions.is_empty() {
        return Err(GitHubAppError::IncompleteInstallation);
    }
    Ok(installation)
}

/// Mints a repository-scoped installation access token for a per-agent GitHub App (ADR 0006).
pub async fn mint_agent_installation_token(
    app_id: &str,
    key_file: &Path,
    repo: &str,
    redactor: &SecretRedactor,
) -> Result<MintedAgentToken, GitHubAppError> {
    mint_agent_installation_token_with_base_url(
        DEFAULT_GITHUB_API_BASE_URL,
        app_id,
        key_file,
        repo,
        redactor,
    )
    .await
}

pub async fn mint_agent_installation_token_with_base_url(
    api_base_url: &str,
    app_id: &str,
    key_file: &Path,
    repo: &str,
    redactor: &SecretRedactor,
) -> Result<MintedAgentToken, GitHubAppError> {
    let (_, repo_name) = repo
        .split_once('/')
        .filter(|(owner, name)| !owner.is_empty() && !name.is_empty() && !name.contains('/'))
        .ok_or_else(|| GitHubAppError::InvalidRepo(repo.to_string()))?;

    let (installation_id, installation_permissions) =
        verify_agent_app_installation_with_base_url(api_base_url, app_id, key_file, repo, redactor)
            .await?;

    let jwt = build_app_jwt(app_id, key_file)?;
    let client = build_http_client(redactor)?;
    let url = format!(
        "{}/app/installations/{installation_id}/access_tokens",
        api_base_url.trim_end_matches('/')
    );
    let body = AgentAccessTokenRequest {
        repositories: vec![repo_name.to_string()],
    };

    let resp = client
        .post(&url)
        .header("Accept", "application/vnd.github+json")
        .header("Authorization", format!("Bearer {jwt}"))
        .json(&body)
        .send()
        .await
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;

    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;

    if !status.is_success() {
        return Err(GitHubAppError::Http(format!(
            "POST {url} returned HTTP {status}: {}",
            redactor.redact(text.trim())
        )));
    }

    let minted: AccessTokenResponse = serde_json::from_str(&text)
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;

    validate_agent_app_permissions(&minted.permissions)?;

    Ok(MintedAgentToken {
        token: SecretString::new(minted.token),
        installation_id,
        expires_at: minted.expires_at,
        permissions: minted.permissions,
        capabilities: AgentAppCapabilities::from_permissions(&installation_permissions),
    })
}

#[derive(Debug, Clone)]
struct CachedAgentToken {
    token: SecretString,
    installation_id: u64,
    workflow_push: WorkflowPushCapability,
    expires_at: DateTime<Utc>,
    capabilities: AgentAppCapabilities,
    generation: u64,
}

// Both maps have already passed baseline validation, including contents: write.
fn workflow_grant(permissions: &BTreeMap<String, String>) -> WorkflowPushCapability {
    match permissions.get("workflows").map(String::as_str) {
        Some("write") => WorkflowPushCapability::Verified,
        None | Some("read" | "none") => WorkflowPushCapability::Missing,
        Some(_) => WorkflowPushCapability::Unknown,
    }
}

/// Auto-refreshing per-agent GitHub App installation token provider (ADR 0006).
///
/// Caches the minted installation token and refreshes it proactively five minutes before
/// GitHub's one-hour expiry, registering each new token into the shared [`SecretRedactor`].
#[derive(Debug)]
pub struct AgentAppTokenProvider {
    app_id: String,
    key_file: PathBuf,
    repo: String,
    api_base_url: String,
    redactor: Arc<RwLock<SecretRedactor>>,
    cached_token: AsyncMutex<Option<CachedAgentToken>>,
    cached_app: AsyncMutex<Option<AgentAppInfo>>,
}

impl AgentAppTokenProvider {
    pub fn new(
        app_id: impl Into<String>,
        key_file: impl Into<PathBuf>,
        repo: impl Into<String>,
        redactor: Arc<RwLock<SecretRedactor>>,
    ) -> Self {
        Self {
            app_id: app_id.into(),
            key_file: key_file.into(),
            repo: repo.into(),
            api_base_url: DEFAULT_GITHUB_API_BASE_URL.to_string(),
            redactor,
            cached_token: AsyncMutex::new(None),
            cached_app: AsyncMutex::new(None),
        }
    }

    #[must_use]
    pub fn with_api_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.api_base_url = base_url.into();
        self
    }

    pub(crate) fn redactor_snapshot(&self) -> SecretRedactor {
        self.redactor
            .read()
            .map_or_else(|e| e.into_inner().clone(), |r| r.clone())
    }

    /// Recheck the live installation even while the current token is still valid.
    pub(crate) async fn verify_delivery_grants(
        &self,
        repo: &str,
    ) -> Result<(u64, BTreeMap<String, String>), GitHubAppError> {
        if !self.repo.eq_ignore_ascii_case(repo) {
            return Err(GitHubAppError::InvalidRepo(repo.into()));
        }
        let installation = inspect_agent_app_installation(
            &self.api_base_url,
            &self.app_id,
            &self.key_file,
            repo,
            &self.redactor_snapshot(),
        )
        .await?;
        if installation.is_suspended() {
            return Err(GitHubAppError::Http(
                "agent installation is suspended".into(),
            ));
        }
        installation.verify_agent()
    }

    pub(crate) async fn workflow_push_capability(&self, repo: &str) -> WorkflowPushCapability {
        use WorkflowPushCapability::{Missing, Unknown, Verified};
        if !self.repo.eq_ignore_ascii_case(repo) || self.current_token().await.is_err() {
            return Unknown;
        }
        let Ok((id, permissions)) = self.verify_delivery_grants(repo).await else {
            return Unknown;
        };
        let cache = self.cached_token.lock().await;
        let Some(token) = cache.as_ref() else {
            return Unknown;
        };
        if token.installation_id != id
            || token.token.is_empty()
            || token.expires_at
                <= Utc::now() + chrono::Duration::seconds(AGENT_TOKEN_REFRESH_MARGIN_SECS)
        {
            return Unknown;
        }
        match (token.workflow_push, workflow_grant(&permissions)) {
            (Verified, Verified) => Verified,
            (Missing, _) | (_, Missing) => Missing,
            _ => Unknown,
        }
    }

    /// Resolves and caches the `<slug>[bot]` actor identity via `GET /app`.
    pub async fn resolve_actor(&self) -> Result<Actor, GitHubAppError> {
        Ok(self.resolve_app_info().await?.to_actor())
    }

    pub(crate) async fn resolve_app_info(&self) -> Result<AgentAppInfo, GitHubAppError> {
        let mut guard = self.cached_app.lock().await;
        if let Some(info) = guard.as_ref() {
            return Ok(info.clone());
        }
        let redactor = self.redactor_snapshot();
        let info = fetch_authenticated_app_info_with_base_url(
            &self.api_base_url,
            &self.app_id,
            &self.key_file,
            &redactor,
        )
        .await?;
        *guard = Some(info.clone());
        Ok(info)
    }

    /// Returns the last verified installation capabilities without minting or refreshing a token.
    pub async fn capabilities(&self) -> Option<AgentAppCapabilities> {
        self.cached_token
            .lock()
            .await
            .as_ref()
            .map(|cached| cached.capabilities)
    }

    /// Capabilities are replaced with the token, even when the grants haven't changed.
    pub(crate) async fn token_generation(&self) -> u64 {
        self.cached_token
            .lock()
            .await
            .as_ref()
            .map_or(0, |cached| cached.generation)
    }

    /// Optional reads must neither contend with renewal nor initiate a token mint.
    pub(crate) fn observation_token(&self) -> Option<SecretString> {
        let cache = self.cached_token.try_lock().ok()?;
        let cached = cache.as_ref()?;
        (cached.expires_at
            > Utc::now() + chrono::Duration::seconds(AGENT_TOKEN_REFRESH_MARGIN_SECS))
        .then(|| cached.token.clone())
    }

    /// Returns a valid installation token, minting or refreshing proactively before expiry.
    pub async fn current_token(&self) -> Result<SecretString, GitHubAppError> {
        let mut guard = self.cached_token.lock().await;
        let now = Utc::now();
        let margin = chrono::Duration::seconds(AGENT_TOKEN_REFRESH_MARGIN_SECS);
        if let Some(cached) = guard.as_ref()
            && cached.expires_at > now + margin
        {
            return Ok(cached.token.clone());
        }

        let redactor = self.redactor_snapshot();
        let minted = mint_agent_installation_token_with_base_url(
            &self.api_base_url,
            &self.app_id,
            &self.key_file,
            &self.repo,
            &redactor,
        )
        .await?;

        let expires_at = minted
            .expires_at
            .unwrap_or_else(|| now + chrono::Duration::minutes(55));
        Ok(self.install_token(&mut guard, minted, expires_at))
    }

    fn install_token(
        &self,
        cache: &mut Option<CachedAgentToken>,
        minted: MintedAgentToken,
        expires_at: DateTime<Utc>,
    ) -> SecretString {
        let token = minted.token;
        if let Ok(mut w) = self.redactor.write() {
            w.register(&token);
        }
        *cache = Some(CachedAgentToken {
            token: token.clone(),
            installation_id: minted.installation_id,
            workflow_push: workflow_grant(&minted.permissions),
            expires_at,
            capabilities: minted.capabilities,
            generation: cache.as_ref().map_or(1, |cached| cached.generation + 1),
        });
        token
    }

    #[cfg(test)]
    pub(crate) async fn install_test_token(&self, statuses_read: bool) {
        let mut cache = self.cached_token.lock().await;
        self.install_token(
            &mut cache,
            MintedAgentToken {
                token: SecretString::new("synthetic-installation-token"),
                installation_id: 1,
                expires_at: None,
                permissions: BTreeMap::new(),
                capabilities: AgentAppCapabilities {
                    statuses_read,
                    ..Default::default()
                },
            },
            Utc::now() + chrono::Duration::hours(1),
        );
    }
}

/// Configured source for read-only GitHub credentials inside Copilot CLI stages (ADR 0003).
#[derive(Debug, Clone)]
pub enum ReadOnlyCredentialSource {
    None,
    GitHubApp {
        app_id: String,
        key_file: PathBuf,
    },
    FineGrainedToken {
        token: SecretString,
        agent_gh_token: Option<SecretString>,
    },
}

/// Production [`ReadOnlyCredentialProvider`] backed by GitHub App minting/revocation or static fine-grained PAT.
#[derive(Debug, Clone)]
pub struct GitHubReadOnlyCredentialProvider {
    source: ReadOnlyCredentialSource,
    api_base_url: String,
    redactor: SecretRedactor,
}

impl GitHubReadOnlyCredentialProvider {
    pub fn new(source: ReadOnlyCredentialSource, redactor: SecretRedactor) -> Self {
        Self {
            source,
            api_base_url: DEFAULT_GITHUB_API_BASE_URL.to_string(),
            redactor,
        }
    }

    #[must_use]
    pub fn with_api_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.api_base_url = base_url.into();
        self
    }

    /// Resolves read-only credential settings from ADR 0003 environment variables.
    pub fn from_env<F>(
        mut lookup: F,
        redactor: SecretRedactor,
    ) -> Result<Self, CredentialLeaseError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let non_empty =
            |k: &str, f: &mut F| f(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());

        let app_id = non_empty("FABRICA_GITHUB_READ_APP_ID", &mut lookup);
        let key_file = non_empty("FABRICA_GITHUB_READ_APP_KEY_FILE", &mut lookup);
        let read_token = non_empty("FABRICA_GITHUB_READ_TOKEN", &mut lookup);
        let agent_gh_token = non_empty("GH_TOKEN", &mut lookup).map(SecretString::new);

        let source = match (app_id, key_file, read_token) {
            (Some(id), Some(key), _) => ReadOnlyCredentialSource::GitHubApp {
                app_id: id,
                key_file: PathBuf::from(key),
            },
            (Some(_), None, _) | (None, Some(_), _) => {
                return Err(CredentialLeaseError::Acquire(
                    "both FABRICA_GITHUB_READ_APP_ID and FABRICA_GITHUB_READ_APP_KEY_FILE must be set together".to_string(),
                ));
            }
            (None, None, Some(tok)) => ReadOnlyCredentialSource::FineGrainedToken {
                token: SecretString::new(tok),
                agent_gh_token,
            },
            (None, None, None) => ReadOnlyCredentialSource::None,
        };

        Ok(Self::new(source, redactor))
    }
}

impl ReadOnlyCredentialProvider for GitHubReadOnlyCredentialProvider {
    fn acquire_for_repo<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<ReadOnlyTokenLease>, CredentialLeaseError>> {
        Box::pin(async move {
            match &self.source {
                ReadOnlyCredentialSource::None => Ok(None),
                ReadOnlyCredentialSource::FineGrainedToken {
                    token,
                    agent_gh_token,
                } => {
                    validate_read_only_token(
                        token.expose(),
                        agent_gh_token.as_ref().map(SecretString::expose),
                    )
                    .map_err(|e| CredentialLeaseError::Acquire(e.to_string()))?;

                    Ok(Some(ReadOnlyTokenLease {
                        token: token.clone(),
                        revocable: false,
                    }))
                }
                ReadOnlyCredentialSource::GitHubApp { app_id, key_file } => {
                    let minted = mint_read_only_installation_token_with_base_url(
                        &self.api_base_url,
                        app_id,
                        key_file,
                        repo,
                        &self.redactor,
                    )
                    .await
                    .map_err(|e| CredentialLeaseError::Acquire(e.to_string()))?;

                    Ok(Some(ReadOnlyTokenLease {
                        token: minted.token,
                        revocable: true,
                    }))
                }
            }
        })
    }

    fn revoke<'a>(
        &'a self,
        lease: &'a ReadOnlyTokenLease,
    ) -> BoxFuture<'a, Result<(), CredentialLeaseError>> {
        Box::pin(async move {
            if !lease.revocable {
                return Ok(());
            }
            revoke_installation_token_with_base_url(
                &self.api_base_url,
                &lease.token,
                &self.redactor,
            )
            .await
            .map_err(|e| CredentialLeaseError::Revoke(e.to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn provider_validates_static_pat_and_rejects_classic_and_agent_match() {
        let ok_provider = GitHubReadOnlyCredentialProvider::new(
            ReadOnlyCredentialSource::FineGrainedToken {
                token: SecretString::new("github_pat_readonly_12345"),
                agent_gh_token: Some(SecretString::new("ghp_agent_identity")),
            },
            SecretRedactor::new(),
        );
        let lease = ok_provider
            .acquire_for_repo("octo/demo")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lease.token.expose(), "github_pat_readonly_12345");
        assert!(!lease.revocable);
        ok_provider.revoke(&lease).await.unwrap();

        let bad_provider = GitHubReadOnlyCredentialProvider::new(
            ReadOnlyCredentialSource::FineGrainedToken {
                token: SecretString::new("ghp_classic_not_allowed"),
                agent_gh_token: None,
            },
            SecretRedactor::new(),
        );
        assert!(bad_provider.acquire_for_repo("octo/demo").await.is_err());
    }

    #[tokio::test]
    async fn revoke_installation_token_sends_delete_request_with_bearer_auth() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.starts_with("DELETE /installation/token HTTP/1.1"));
            assert!(req.contains("authorization: Bearer ghs_test_revoke_token_123"));
            socket
                .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });

        let token = SecretString::new("ghs_test_revoke_token_123");
        revoke_installation_token_with_base_url(
            &format!("http://{addr}"),
            &token,
            &SecretRedactor::new(),
        )
        .await
        .unwrap();

        server.await.unwrap();
    }

    #[tokio::test]
    async fn workflow_push_requires_both_current_token_and_live_installation_grants() {
        use WorkflowPushCapability::{Missing, Unknown, Verified};

        let tmp = tempfile::tempdir().unwrap();
        let key = tmp.path().join("app.pem");
        assert!(
            std::process::Command::new("openssl")
                .args(["genrsa", "-out"])
                .arg(&key)
                .arg("2048")
                .output()
                .unwrap()
                .status
                .success()
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = AgentAppTokenProvider::new(
            "12345",
            key,
            "octo/demo",
            Arc::new(RwLock::new(SecretRedactor::new())),
        )
        .with_api_base_url(format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move {
            for (mint, id, workflow) in [
                (false, 7, true),
                (true, 7, false),
                (false, 7, true),
                (false, 7, true),
                (true, 7, true),
                (false, 7, true),
                (false, 7, false),
                (false, 8, true),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let mut body = serde_json::json!({
                    "id": id, "permissions": {
                        "contents":"write", "actions":"write", "issues":"write", "pull_requests":"write"
                    }
                });
                if workflow {
                    body["permissions"]["workflows"] = "write".into();
                }
                if mint {
                    assert!(req.starts_with("POST /app/installations/7/access_tokens "));
                    body["token"] = "synthetic-installation-token".into();
                    body["expires_at"] = (Utc::now() + chrono::Duration::hours(1))
                        .to_rfc3339()
                        .into();
                } else {
                    assert!(req.starts_with("GET /repos/octo/demo/installation "));
                }
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        assert_eq!(
            provider.workflow_push_capability("octo/other").await,
            Unknown
        );
        assert_eq!(
            provider.workflow_push_capability("octo/demo").await,
            Missing
        );
        *provider.cached_token.lock().await = None;
        assert_eq!(
            provider.workflow_push_capability("octo/demo").await,
            Verified
        );
        assert_eq!(
            provider.workflow_push_capability("octo/demo").await,
            Missing
        );
        assert_eq!(
            provider.workflow_push_capability("octo/demo").await,
            Unknown
        );
        server.await.unwrap();
        assert_eq!(
            provider.workflow_push_capability("octo/demo").await,
            Unknown
        );
    }

    #[tokio::test]
    async fn agent_app_provider_resolves_bot_actor_caches_token_and_refreshes_near_expiry() {
        let tmp = tempfile::tempdir().unwrap();
        let key_path = tmp.path().join("test-app.pem");
        let keygen = std::process::Command::new("openssl")
            .args(["genrsa", "-out", &key_path.display().to_string(), "2048"])
            .output()
            .expect("openssl genrsa should run");
        assert!(keygen.status.success(), "openssl genrsa failed");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut mint_count = 0u32;
            for _ in 0..5 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("");

                let body = if first_line.starts_with("GET /app ") {
                    r#"{"id":12345,"slug":"fabrica-alejandro","name":"Fabrica Alejandro"}"#
                        .to_string()
                } else if first_line.starts_with("GET /repos/octo/demo/installation ") {
                    if mint_count == 0 {
                        r#"{"id":777,"permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write"}}"#
                    } else {
                        r#"{"id":777,"permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write","checks":"write","statuses":"read"}}"#
                    }
                        .to_string()
                } else if first_line.starts_with("POST /app/installations/777/access_tokens ") {
                    mint_count += 1;
                    // First mint expires in 60s (< 300s refresh margin) -> second call must refresh.
                    // Second mint expires in 3600s -> third call reuses cached token.
                    let exp = if mint_count == 1 {
                        Utc::now() + chrono::Duration::seconds(60)
                    } else {
                        Utc::now() + chrono::Duration::hours(1)
                    };
                    format!(
                        r#"{{"token":"ghs_agent_mint_{mint_count}","expires_at":"{}","permissions":{{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write"}}}}"#,
                        exp.to_rfc3339()
                    )
                } else {
                    panic!("unexpected request: {first_line}");
                };

                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let redactor = Arc::new(RwLock::new(SecretRedactor::new()));
        let provider =
            AgentAppTokenProvider::new("12345", &key_path, "octo/demo", redactor.clone())
                .with_api_base_url(format!("http://{addr}"));

        let actor = provider.resolve_actor().await.unwrap();
        assert_eq!(actor.login, "fabrica-alejandro[bot]");
        assert!(actor.is_bot);
        assert_eq!(provider.resolve_app_info().await.unwrap().id, 12345);

        assert_eq!(provider.capabilities().await, None);
        let tok1 = provider.current_token().await.unwrap();
        let first_generation = provider.token_generation().await;
        assert_eq!(tok1.expose(), "ghs_agent_mint_1");
        assert_eq!(
            provider.capabilities().await,
            Some(AgentAppCapabilities::default())
        );

        // Near-expiry token triggers proactive refresh
        let tok2 = provider.current_token().await.unwrap();
        let refreshed_generation = provider.token_generation().await;
        assert_ne!(refreshed_generation, first_generation);
        assert_eq!(tok2.expose(), "ghs_agent_mint_2");
        assert_eq!(
            provider.capabilities().await,
            Some(AgentAppCapabilities {
                checks_write: true,
                statuses_read: true,
            })
        );

        // Fresh 1-hour token is served from cache (no extra HTTP requests)
        let tok3 = provider.current_token().await.unwrap();
        assert_eq!(provider.token_generation().await, refreshed_generation);
        assert_eq!(tok3.expose(), "ghs_agent_mint_2");

        // Minted tokens are registered in shared redactor
        assert_eq!(
            redactor.read().unwrap().redact("token=ghs_agent_mint_2"),
            "token=[REDACTED]"
        );

        server.await.unwrap();
    }

    #[test]
    fn agent_app_capabilities_respect_permission_levels() {
        let permissions = BTreeMap::from([
            ("checks".into(), "read".into()),
            ("statuses".into(), "write".into()),
        ]);
        assert_eq!(
            AgentAppCapabilities::from_permissions(&permissions),
            AgentAppCapabilities {
                checks_write: false,
                statuses_read: true,
            }
        );
        let permissions = BTreeMap::from([
            ("checks".into(), "admin".into()),
            ("statuses".into(), "unknown".into()),
        ]);
        assert_eq!(
            AgentAppCapabilities::from_permissions(&permissions),
            AgentAppCapabilities {
                checks_write: true,
                statuses_read: false,
            }
        );
    }
}
