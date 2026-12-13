use fabrica_core::config::{
    CliOverrides, ConfigError, EnvOverrides, FabricaConfig, ModelDiversityWarning,
};
use fabrica_git::worktree::{
    GitTokenProvider, read_file_from_origin_main, refresh_origin_main_with_token,
};
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG_REL_PATH: &str = ".fabrica/config.yml";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    ExplicitFile(PathBuf),
    OriginMain,
    LocalFile(PathBuf),
    BuiltInDefaults,
}

impl std::fmt::Display for ConfigSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExplicitFile(p) | Self::LocalFile(p) => write!(f, "{}", p.display()),
            Self::OriginMain => write!(f, "origin/main:{DEFAULT_CONFIG_REL_PATH}"),
            Self::BuiltInDefaults => write!(f, "built-in defaults"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigLoadError {
    #[error("failed to read config file '{path}': {message}")]
    ReadFile { path: String, message: String },

    #[error("{0}")]
    Config(#[from] ConfigError),
}

pub struct LoadedConfig {
    pub config: FabricaConfig,
    pub source: ConfigSource,
    pub diversity_warning: Option<ModelDiversityWarning>,
}

/// Loads `.fabrica/config.yml` from `--config`, `origin/main` (when `prefer_origin_main` is true),
/// local repository file, or built-in defaults, applying strict override precedence.
pub fn load_config(
    repo_root: Option<&Path>,
    explicit_path: Option<&Path>,
    prefer_origin_main: bool,
    refresh_remote: bool,
    cli: &CliOverrides,
    git_token_provider: Option<&GitTokenProvider>,
) -> Result<LoadedConfig, ConfigLoadError> {
    let env = EnvOverrides::from_lookup(|key| std::env::var(key).ok())?;

    let (yaml_opt, source) = if let Some(path) = explicit_path {
        let content = std::fs::read_to_string(path).map_err(|e| ConfigLoadError::ReadFile {
            path: path.display().to_string(),
            message: e.to_string(),
        })?;
        (
            Some(content),
            ConfigSource::ExplicitFile(path.to_path_buf()),
        )
    } else if let Some(root) = repo_root {
        if prefer_origin_main {
            if refresh_remote {
                let token = git_token_provider.and_then(|provider| provider().ok().flatten());
                let _ = refresh_origin_main_with_token(root, token.as_ref());
            }
            if let Ok(content) = read_file_from_origin_main(root, DEFAULT_CONFIG_REL_PATH) {
                (Some(content), ConfigSource::OriginMain)
            } else {
                load_local_or_default(root)?
            }
        } else {
            load_local_or_default(root)?
        }
    } else {
        (None, ConfigSource::BuiltInDefaults)
    };

    let config = FabricaConfig::load_from_yaml_str(yaml_opt.as_deref(), &env, cli)?;
    let diversity_warning = config.check_model_diversity();

    Ok(LoadedConfig {
        config,
        source,
        diversity_warning,
    })
}

fn load_local_or_default(root: &Path) -> Result<(Option<String>, ConfigSource), ConfigLoadError> {
    let local = root.join(DEFAULT_CONFIG_REL_PATH);
    if local.is_file() {
        let content = std::fs::read_to_string(&local).map_err(|e| ConfigLoadError::ReadFile {
            path: local.display().to_string(),
            message: e.to_string(),
        })?;
        Ok((Some(content), ConfigSource::LocalFile(local)))
    } else {
        Ok((None, ConfigSource::BuiltInDefaults))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabrica_core::secret::SecretString;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;

    fn run_git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn load_config_invokes_git_token_provider_only_when_refresh_remote_enabled() {
        let tmp = tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        let seed = tmp.path().join("seed");
        let clone = tmp.path().join("clone");

        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&seed).unwrap();
        run_git_ok(&origin, &["init", "--bare", "--initial-branch=main"]);
        run_git_ok(&seed, &["init", "--initial-branch=main"]);
        run_git_ok(&seed, &["config", "user.name", "Synthetic Test Bot"]);
        run_git_ok(&seed, &["config", "user.email", "test-bot@example.invalid"]);
        std::fs::create_dir_all(seed.join(".fabrica")).unwrap();
        std::fs::write(seed.join(".fabrica/config.yml"), "version: 1\n").unwrap();
        run_git_ok(&seed, &["add", "."]);
        run_git_ok(&seed, &["commit", "-m", "chore: initial config"]);
        run_git_ok(
            &seed,
            &["remote", "add", "origin", &origin.display().to_string()],
        );
        run_git_ok(&seed, &["push", "-u", "origin", "main"]);
        run_git_ok(
            tmp.path(),
            &[
                "clone",
                &origin.display().to_string(),
                &clone.display().to_string(),
            ],
        );

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let provider: GitTokenProvider = Arc::new(move || {
            calls_clone.fetch_add(1, Ordering::SeqCst);
            Ok(Some(SecretString::new("ghs_config_refresh_token")))
        });

        let cli = CliOverrides::default();
        let loaded_no_refresh =
            load_config(Some(&clone), None, true, false, &cli, Some(&provider)).unwrap();
        assert_eq!(loaded_no_refresh.source, ConfigSource::OriginMain);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let loaded_refresh =
            load_config(Some(&clone), None, true, true, &cli, Some(&provider)).unwrap();
        assert_eq!(loaded_refresh.source, ConfigSource::OriginMain);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
