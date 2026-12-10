use chrono::{DateTime, Utc};
use fabrica_core::copilot::{
    BoxFuture, CredentialLeaseError, ReadOnlyCredentialProvider, ReadOnlyTokenLease,
};
use fabrica_core::diagnostics::{
    ALLOWED_READ_ONLY_APP_PERMISSIONS, ReadOnlyCredentialError, validate_read_only_app_permissions,
    validate_read_only_token,
};
use fabrica_core::secret::{SecretRedactor, SecretString};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_GITHUB_API_BASE_URL: &str = "https://api.github.com";

#[derive(Debug, Serialize)]
struct AppJwtClaims {
    iat: i64,
    exp: i64,
    iss: String,
}

#[derive(Debug, Deserialize)]
struct InstallationResponse {
    id: u64,
    #[serde(default)]
    permissions: BTreeMap<String, String>,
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

    #[error("invalid repository identifier '{0}' (expected <owner>/<name>)")]
    InvalidRepo(String),

    #[error("{0}")]
    InvalidPermissions(#[from] ReadOnlyCredentialError),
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
        return Err(GitHubAppError::Http(format!(
            "GET {url} returned HTTP {status}: {}",
            redactor.redact(text.trim())
        )));
    }

    let installation: InstallationResponse = serde_json::from_str(&text)
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;

    validate_read_only_app_permissions(&installation.permissions)?;
    Ok((installation.id, installation.permissions))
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
}
