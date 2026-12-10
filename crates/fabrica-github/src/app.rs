use chrono::Utc;
use fabrica_core::diagnostics::{ReadOnlyCredentialError, validate_read_only_app_permissions};
use fabrica_core::secret::SecretRedactor;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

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

/// Verifies a configured read-only GitHub App against the target repository via pure-Rust `rustls`,
/// confirming the App installation exists and holds strictly read-only permissions (no `write` or `admin`).
pub async fn verify_read_only_app_installation(
    app_id: &str,
    key_file: &Path,
    repo: &str,
    redactor: &SecretRedactor,
) -> Result<(u64, BTreeMap<String, String>), GitHubAppError> {
    let jwt = build_app_jwt(app_id, key_file)?;

    let client = reqwest::Client::builder()
        .user_agent(format!("fabrica-github/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| GitHubAppError::Http(redactor.redact(&e.to_string())))?;

    let url = format!("https://api.github.com/repos/{repo}/installation");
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
