use fabrica_core::secret::{SecretRedactor, SecretString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub const DEFAULT_MAX_RETAINED_FAILED_LOGS: usize = 50;

#[derive(Debug, thiserror::Error)]
pub enum EphemeralDirError {
    #[error("failed to create ephemeral stage directory: {0}")]
    CreateDir(std::io::Error),

    #[error("failed to set restrictive permissions on '{path}': {source}")]
    Permissions {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to write ephemeral prompt file: {0}")]
    WritePrompt(std::io::Error),

    #[error("failed to provision isolated GH_CONFIG_DIR via gh auth login: {0}")]
    GhAuthLogin(String),

    #[error("failed to retain redacted copilot-logs: {0}")]
    RetainLogs(String),
}

/// RAII per-invocation mode-`0700` ephemeral directory holding `prompt.md` (`0600`),
/// isolated `gh-config/` (`0700`), `copilot-home/` (`0700`), `copilot-logs/` (`0700`), and `usage.json`.
///
/// Dropping this struct unconditionally purges `gh-config/` and removes the entire directory.
#[derive(Debug)]
pub struct EphemeralStageDir {
    dir: TempDir,
    prompt_path: PathBuf,
    gh_config_dir: PathBuf,
    copilot_home_dir: PathBuf,
    copilot_logs_dir: PathBuf,
    usage_file: PathBuf,
}

impl EphemeralStageDir {
    pub fn create() -> Result<Self, EphemeralDirError> {
        let dir = tempfile::Builder::new()
            .prefix("fabrica-stage-")
            .tempdir()
            .map_err(EphemeralDirError::CreateDir)?;

        set_mode_0700(dir.path())?;

        let gh_config_dir = dir.path().join("gh-config");
        fs::create_dir_all(&gh_config_dir).map_err(EphemeralDirError::CreateDir)?;
        set_mode_0700(&gh_config_dir)?;

        let copilot_home_dir = dir.path().join("copilot-home");
        fs::create_dir_all(&copilot_home_dir).map_err(EphemeralDirError::CreateDir)?;
        set_mode_0700(&copilot_home_dir)?;

        let copilot_logs_dir = dir.path().join("copilot-logs");
        fs::create_dir_all(&copilot_logs_dir).map_err(EphemeralDirError::CreateDir)?;
        set_mode_0700(&copilot_logs_dir)?;

        let prompt_path = dir.path().join("prompt.md");
        let usage_file = dir.path().join("usage.json");

        Ok(Self {
            dir,
            prompt_path,
            gh_config_dir,
            copilot_home_dir,
            copilot_logs_dir,
            usage_file,
        })
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn prompt_path(&self) -> &Path {
        &self.prompt_path
    }

    pub fn gh_config_dir(&self) -> &Path {
        &self.gh_config_dir
    }

    pub fn copilot_home_dir(&self) -> &Path {
        &self.copilot_home_dir
    }

    pub fn copilot_logs_dir(&self) -> &Path {
        &self.copilot_logs_dir
    }

    pub fn usage_file(&self) -> &Path {
        &self.usage_file
    }

    /// Writes `prompt.md` with restrictive `0600` permissions on Unix.
    pub fn write_prompt(&self, content: &str) -> Result<(), EphemeralDirError> {
        fs::write(&self.prompt_path, content).map_err(EphemeralDirError::WritePrompt)?;
        set_mode_0600(&self.prompt_path)?;
        Ok(())
    }

    /// Provisions a short-lived read-only GitHub token into this invocation's isolated
    /// `GH_CONFIG_DIR` via `gh auth login --with-token --insecure-storage` (token on stdin only).
    pub async fn provision_gh_config_dir(
        &self,
        gh_bin: &str,
        token: &SecretString,
        redactor: &SecretRedactor,
    ) -> Result<(), EphemeralDirError> {
        if !self.gh_config_dir.exists() {
            fs::create_dir_all(&self.gh_config_dir).map_err(EphemeralDirError::CreateDir)?;
            set_mode_0700(&self.gh_config_dir)?;
        }

        let mut cmd = Command::new(gh_bin);
        cmd.args(["auth", "login", "--with-token", "--insecure-storage"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GH_CONFIG_DIR", &self.gh_config_dir)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_ENTERPRISE_TOKEN")
            .env_remove(fabrica_core::secret::TELEMETRY_READ_TOKEN_ENV)
            .env_remove("COPILOT_GITHUB_TOKEN");

        for (k, _) in std::env::vars() {
            if k.starts_with("COPILOT_PROVIDER_") {
                cmd.env_remove(&k);
            }
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| EphemeralDirError::GhAuthLogin(redactor.redact(&e.to_string())))?;

        if let Some(mut stdin) = child.stdin.take() {
            let payload = format!("{}\n", token.expose());
            stdin
                .write_all(payload.as_bytes())
                .await
                .map_err(|e| EphemeralDirError::GhAuthLogin(redactor.redact(&e.to_string())))?;
            drop(stdin);
        }

        let output = child
            .wait_with_output()
            .await
            .map_err(|e| EphemeralDirError::GhAuthLogin(redactor.redact(&e.to_string())))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(EphemeralDirError::GhAuthLogin(format!(
                "exit {}: {}",
                output.status.code().unwrap_or(-1),
                redactor.redact(stderr.trim())
            )));
        }

        Ok(())
    }

    /// Unconditionally deletes `gh-config/` (idempotent; safe to call multiple times).
    pub fn purge_gh_config_dir(&self) {
        if self.gh_config_dir.exists() {
            let _ = fs::remove_dir_all(&self.gh_config_dir);
        }
    }

    /// Retains a redacted copy of `copilot-logs/` under `<failed_log_dir>/<session_id>/`
    /// with bounded retention across failed sessions. Never copies `gh-config/`.
    pub fn retain_redacted_logs(
        &self,
        failed_log_dir: &Path,
        session_id: &str,
        redactor: &SecretRedactor,
        max_retained_sessions: usize,
    ) -> Result<PathBuf, EphemeralDirError> {
        // Ensure credentials are always purged before retaining anything.
        self.purge_gh_config_dir();

        fs::create_dir_all(failed_log_dir)
            .map_err(|e| EphemeralDirError::RetainLogs(e.to_string()))?;

        let safe_session: String = session_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let dest_dir = failed_log_dir.join(safe_session);
        fs::create_dir_all(&dest_dir).map_err(|e| EphemeralDirError::RetainLogs(e.to_string()))?;
        let _ = set_mode_0700(&dest_dir);

        if self.copilot_logs_dir.exists() {
            copy_dir_redacted(&self.copilot_logs_dir, &dest_dir, redactor)?;
        }

        if max_retained_sessions > 0 {
            prune_old_session_dirs(failed_log_dir, max_retained_sessions);
        }

        Ok(dest_dir)
    }
}

impl Drop for EphemeralStageDir {
    fn drop(&mut self) {
        self.purge_gh_config_dir();
    }
}

fn copy_dir_redacted(
    src: &Path,
    dst: &Path,
    redactor: &SecretRedactor,
) -> Result<(), EphemeralDirError> {
    let entries = fs::read_dir(src).map_err(|e| EphemeralDirError::RetainLogs(e.to_string()))?;
    for entry in entries {
        let entry = entry.map_err(|e| EphemeralDirError::RetainLogs(e.to_string()))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let file_type = entry
            .file_type()
            .map_err(|e| EphemeralDirError::RetainLogs(e.to_string()))?;

        if file_type.is_dir() {
            fs::create_dir_all(&dst_path)
                .map_err(|e| EphemeralDirError::RetainLogs(e.to_string()))?;
            copy_dir_redacted(&src_path, &dst_path, redactor)?;
        } else if file_type.is_file() {
            let bytes =
                fs::read(&src_path).map_err(|e| EphemeralDirError::RetainLogs(e.to_string()))?;
            let text = String::from_utf8_lossy(&bytes);
            let scrubbed = redactor.redact(&text);
            fs::write(&dst_path, scrubbed.as_bytes())
                .map_err(|e| EphemeralDirError::RetainLogs(e.to_string()))?;
            let _ = set_mode_0600(&dst_path);
        }
    }
    Ok(())
}

fn prune_old_session_dirs(failed_log_dir: &Path, max_keep: usize) {
    let Ok(entries) = fs::read_dir(failed_log_dir) else {
        return;
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| {
            let modified = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            (modified, e.path())
        })
        .collect();

    if dirs.len() <= max_keep {
        return;
    }
    // Sort oldest first and remove excess.
    dirs.sort_by_key(|(ts, _)| *ts);
    let to_remove = dirs.len() - max_keep;
    for (_, path) in dirs.into_iter().take(to_remove) {
        let _ = fs::remove_dir_all(path);
    }
}

#[cfg(unix)]
fn set_mode_0700(path: &Path) -> Result<(), EphemeralDirError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|source| {
        EphemeralDirError::Permissions {
            path: path.display().to_string(),
            source,
        }
    })
}

#[cfg(not(unix))]
fn set_mode_0700(_path: &Path) -> Result<(), EphemeralDirError> {
    Ok(())
}

#[cfg(unix)]
fn set_mode_0600(path: &Path) -> Result<(), EphemeralDirError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|source| {
        EphemeralDirError::Permissions {
            path: path.display().to_string(),
            source,
        }
    })
}

#[cfg(not(unix))]
fn set_mode_0600(_path: &Path) -> Result<(), EphemeralDirError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn ephemeral_dir_sets_0700_and_0600_and_cleans_up_on_drop() {
        let root_path = {
            let eph = EphemeralStageDir::create().unwrap();
            eph.write_prompt("secret-free prompt").unwrap();

            #[cfg(unix)]
            {
                let dir_mode = fs::metadata(eph.root()).unwrap().permissions().mode() & 0o777;
                let prompt_mode = fs::metadata(eph.prompt_path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                let gh_mode = fs::metadata(eph.gh_config_dir())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(dir_mode, 0o700);
                assert_eq!(prompt_mode, 0o600);
                assert_eq!(gh_mode, 0o700);
            }

            eph.root().to_path_buf()
        };
        assert!(!root_path.exists());
    }

    #[test]
    fn retain_redacted_logs_scrubs_secrets_and_purges_gh_config_dir() {
        let eph = EphemeralStageDir::create().unwrap();
        let failed_base = tempfile::tempdir().unwrap();

        fs::write(
            eph.gh_config_dir().join("hosts.yml"),
            "oauth_token: ghs_secret123456",
        )
        .unwrap();
        fs::write(
            eph.copilot_logs_dir().join("session.log"),
            "debug line with ghs_secret123456 and my-extra-secret",
        )
        .unwrap();

        let mut redactor = SecretRedactor::new();
        redactor.register(&SecretString::new("my-extra-secret"));

        let retained = eph
            .retain_redacted_logs(failed_base.path(), "sess-1", &redactor, 5)
            .unwrap();

        assert!(
            !eph.gh_config_dir().exists(),
            "gh-config must be purged unconditionally"
        );
        let log_content = fs::read_to_string(retained.join("session.log")).unwrap();
        assert!(!log_content.contains("ghs_secret123456"));
        assert!(!log_content.contains("my-extra-secret"));
        assert!(log_content.contains("[REDACTED]"));
    }
}
