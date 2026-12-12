use crate::app::{
    DEFAULT_GITHUB_API_BASE_URL, GitHubAppError, fetch_authenticated_app_info_with_base_url,
    mint_agent_installation_token_with_base_url, mint_read_only_installation_token_with_base_url,
    verify_agent_app_installation_with_base_url, verify_read_only_app_installation_with_base_url,
};
use fabrica_core::pool::{
    PoolAppRecord, PoolAppStatus, PoolError, PoolFile, PoolStatusReport, READ_ONLY_APP_SLUG_KEY,
    pool_json_path, sanitize_slug_segment, validate_repo_slug,
};
use fabrica_core::secret::{SecretRedactor, SecretString};
use std::path::Path;

/// Errors returned by GitHub App pool inspection and token-minting services.
#[derive(Debug, thiserror::Error)]
pub enum PoolServiceError {
    #[error("failed to read pool file '{path}': {message}")]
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
                ok: false,
                detail: format!("GET /app failed: {err}"),
            };
        }
    };

    let bot_login = app_info.bot_login();
    let app_slug = app_info.slug;

    if is_read_only {
        match verify_read_only_app_installation_with_base_url(
            api_base_url,
            &record.app_id,
            key_path,
            repo,
            redactor,
        )
        .await
        {
            Ok((installation_id, _)) => PoolAppStatus {
                name: record.display_name.clone(),
                slug: record.slug_key.clone(),
                app_id: record.app_id.clone(),
                bot_login,
                installation_id: Some(installation_id),
                ok: true,
                detail: format!(
                    "installed on {repo} (installation {installation_id}, strictly read-only permissions verified)"
                ),
            },
            Err(GitHubAppError::InvalidPermissions(err)) => PoolAppStatus {
                name: record.display_name.clone(),
                slug: record.slug_key.clone(),
                app_id: record.app_id.clone(),
                bot_login,
                installation_id: None,
                ok: false,
                detail: format!("invalid non-read-only permissions: {err}"),
            },
            Err(err) => PoolAppStatus {
                name: record.display_name.clone(),
                slug: record.slug_key.clone(),
                app_id: record.app_id.clone(),
                bot_login,
                installation_id: None,
                ok: false,
                detail: format!(
                    "not installed on {repo} or verification failed ({err}); open https://github.com/apps/{app_slug}/installations/new"
                ),
            },
        }
    } else {
        match verify_agent_app_installation_with_base_url(
            api_base_url,
            &record.app_id,
            key_path,
            repo,
            redactor,
        )
        .await
        {
            Ok((installation_id, _)) => PoolAppStatus {
                name: record.display_name.clone(),
                slug: record.slug_key.clone(),
                app_id: record.app_id.clone(),
                bot_login,
                installation_id: Some(installation_id),
                ok: true,
                detail: format!(
                    "installed on {repo} (installation {installation_id}, write permissions verified)"
                ),
            },
            Err(GitHubAppError::MissingAgentPermissions(err)) => PoolAppStatus {
                name: record.display_name.clone(),
                slug: record.slug_key.clone(),
                app_id: record.app_id.clone(),
                bot_login,
                installation_id: None,
                ok: false,
                detail: format!("missing write permissions: {err}"),
            },
            Err(err) => PoolAppStatus {
                name: record.display_name.clone(),
                slug: record.slug_key.clone(),
                app_id: record.app_id.clone(),
                bot_login,
                installation_id: None,
                ok: false,
                detail: format!(
                    "not installed on {repo} or verification failed ({err}); open https://github.com/apps/{app_slug}/installations/new"
                ),
            },
        }
    }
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
    validate_repo_slug(repo)?;
    let pool = load_pool_file(pool_dir, repo)?;

    if pool.agents.is_empty() && pool.read_only_app.is_none() {
        return Ok(PoolStatusReport {
            repo: repo.to_string(),
            pool_dir: pool_dir.display().to_string(),
            ok: false,
            read_only_app: None,
            agents: Vec::new(),
        });
    }

    let mut agents = Vec::with_capacity(pool.agents.len());
    let mut all_ok = true;

    for record in pool.agents.values() {
        let status = check_app_status(api_base_url, record, repo, false, redactor).await;
        if !status.ok {
            all_ok = false;
        }
        agents.push(status);
    }

    let read_only_app = if let Some(ro_record) = &pool.read_only_app {
        let status = check_app_status(api_base_url, ro_record, repo, true, redactor).await;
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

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

    async fn serve_requests(
        listener: TcpListener,
        responses: Vec<(&'static str, u16, &'static str)>,
    ) {
        for (expected_prefix, status_code, body) in responses {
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
                    r#"{"id":501,"permissions":{"metadata":"read","contents":"write","issues":"write","pull_requests":"write","actions":"write"}}"#,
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
        let ro = report.read_only_app.expect("read_only_app status");
        assert!(!ro.ok);
        assert!(ro.detail.contains("invalid non-read-only permissions"));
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
}
