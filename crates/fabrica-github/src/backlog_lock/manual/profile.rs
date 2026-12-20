use crate::gh::{GhCommandOutput, GhError, GhExecutor, SystemGhExecutor};
use fabrica_core::pool::{parse_owner_repo_from_git_url, validate_repo_slug};
use fabrica_core::secret::{SecretString, TELEMETRY_READ_TOKEN_ENV};
use std::path::Path;
use tokio::process::Command;

use super::Result;

const TOKEN_KEYS: [&str; 4] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
];

pub(super) struct Profile {
    pub host: String,
    pub repo: String,
    pub token: SecretString,
    token_key: &'static str,
}

impl Profile {
    pub async fn resolve(
        repo: Option<&str>,
        remote: &str,
        user: Option<&str>,
        keyring: bool,
    ) -> Result<Self> {
        let (host, repo) = if let Some(spec) = repo {
            let (host, slug) = if spec.matches('/').count() == 2 {
                spec.split_once('/').ok_or("invalid --repo")?
            } else {
                ("github.com", spec)
            };
            (host.to_ascii_lowercase(), slug.to_owned())
        } else {
            let output = Command::new("git")
                .args(["remote", "get-url", "--", remote])
                .env_remove(TELEMETRY_READ_TOKEN_ENV)
                .output()
                .await?;
            if !output.status.success() {
                return Err("cannot resolve Git remote; pass --repo [HOST/]OWNER/REPO".into());
            }
            let url = std::str::from_utf8(&output.stdout)?.trim();
            let slug = parse_owner_repo_from_git_url(url).ok_or("invalid remote; pass --repo")?;
            let authority = url.split_once("://").map_or(url, |(_, rest)| rest);
            let host = authority
                .split('/')
                .next()
                .unwrap_or_default()
                .rsplit('@')
                .next()
                .unwrap_or_default()
                .split(':')
                .next()
                .unwrap_or_default();
            (host.to_ascii_lowercase(), slug)
        };
        if validate_repo_slug(&repo).is_err()
            || repo.split('/').any(|s| matches!(s, "." | ".."))
            || host.split('.').any(|label| {
                label.is_empty()
                    || !label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return Err("invalid repository; expected [HOST/]OWNER/REPO".into());
        }
        let keys = if host == "github.com" || host.ends_with(".ghe.com") {
            &TOKEN_KEYS[..2]
        } else {
            &TOKEN_KEYS[2..]
        };
        let ambient = || {
            keys.iter()
                .find_map(|key| std::env::var(key).ok().filter(|s| !s.trim().is_empty()))
        };
        let token = if user.is_none()
            && !keyring
            && let Some(value) = ambient()
        {
            SecretString::new(value)
        } else {
            let mut args = vec![
                "auth".into(),
                "token".into(),
                "--hostname".into(),
                host.clone(),
            ];
            if let Some(login) = user {
                if login.trim().is_empty() {
                    return Err("--gh-user must name a profile".into());
                }
                args.extend(["--user".into(), login.into()]);
            }
            let output = SystemGhExecutor
                .exec(&args, None, &[], &TOKEN_KEYS.map(String::from))
                .await?;
            if !output.success() || output.stdout.trim().is_empty() {
                return Err("cannot resolve gh keyring profile; check gh auth status".into());
            }
            SecretString::new(output.stdout.trim())
        };
        Ok(Self {
            host,
            repo,
            token,
            token_key: keys[0],
        })
    }

    pub fn configure_child(&self, cmd: &mut Command) {
        for key in TOKEN_KEYS {
            cmd.env_remove(key);
        }
        for key in std::env::vars_os().map(|(k, _)| k) {
            if key.to_string_lossy().starts_with("COPILOT_") {
                cmd.env_remove(key);
            }
        }
        cmd.env_remove(TELEMETRY_READ_TOKEN_ENV)
            .env_remove("FABRICA_BACKLOG_GH_USER")
            .env(self.token_key, self.token.expose())
            .env("GH_HOST", &self.host)
            .env("GH_REPO", format!("{}/{}", self.host, self.repo));
    }
}

impl GhExecutor for &Profile {
    async fn exec(
        &self,
        args: &[String],
        cwd: Option<&Path>,
        overrides: &[(String, String)],
        removals: &[String],
    ) -> std::result::Result<GhCommandOutput, GhError> {
        let mut args = args.to_vec();
        args.extend(["--hostname".into(), self.host.clone()]);
        let mut removals = removals.to_vec();
        removals.extend(TOKEN_KEYS.map(String::from));
        let mut overrides = overrides.to_vec();
        overrides.push((self.token_key.into(), self.token.expose().into()));
        SystemGhExecutor
            .exec(&args, cwd, &overrides, &removals)
            .await
    }
}
