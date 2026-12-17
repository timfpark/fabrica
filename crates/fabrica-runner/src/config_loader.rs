use fabrica_core::config::{
    CliOverrides, ConfigError, ConfigTrustSource, EnvOverrides, FabricaConfig,
    ModelDiversityWarning,
};
use fabrica_git::worktree::{
    GitTokenProvider, read_file_from_origin_branch, refresh_origin_branch_with_token,
    resolve_local_default_branch, resolve_origin_repo, resolve_repo_root,
};
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG_REL_PATH: &str = ".fabrica/config.yml";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    ExplicitFile(PathBuf),
    OriginBranch(String),
    GitHubCommit(String),
    LocalFile(PathBuf),
    BuiltInDefaults,
}

impl std::fmt::Display for ConfigSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExplicitFile(p) | Self::LocalFile(p) => write!(f, "{}", p.display()),
            Self::OriginBranch(branch) => write!(f, "origin/{branch}:{DEFAULT_CONFIG_REL_PATH}"),
            Self::GitHubCommit(sha) => write!(f, "{sha}:{DEFAULT_CONFIG_REL_PATH}"),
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

/// Only use implicit checkout configuration for a target that matches its origin.
pub fn resolve_matching_repo_root(
    cwd: &Path,
    explicit_config: Option<&Path>,
    target_repo: &str,
) -> Option<PathBuf> {
    if explicit_config.is_some() {
        return None;
    }
    let origin_repo = resolve_origin_repo(cwd).ok()?;
    if !origin_repo.eq_ignore_ascii_case(target_repo) {
        return None;
    }
    resolve_repo_root(cwd).ok()
}

/// Loads `.fabrica/config.yml` from `--config`, `origin/<default_branch>` (when `prefer_origin_main` is true),
/// local repository file, or built-in defaults, applying strict override precedence.
///
/// Per ADR 0016 branch isolation, implicit local-file fallback (`ConfigSource::LocalFile`) never
/// supplies `agents.trusted_logins`; only `origin/<default_branch>`, an explicit `--config` path,
/// `FABRICA_TRUSTED_AGENT_LOGINS`, or `--trusted-agent-login` may populate trusted peers.
pub fn load_config(
    repo_root: Option<&Path>,
    explicit_path: Option<&Path>,
    default_branch: Option<&str>,
    prefer_origin_main: bool,
    refresh_remote: bool,
    cli: &CliOverrides,
    git_token_provider: Option<&GitTokenProvider>,
) -> Result<LoadedConfig, ConfigLoadError> {
    load_config_with_env(
        repo_root,
        explicit_path,
        default_branch,
        prefer_origin_main,
        refresh_remote,
        cli,
        git_token_provider,
        |key| std::env::var(key).ok(),
    )
}

/// Same as [`load_config`] but reads environment overrides through `env_lookup` for deterministic
/// testing and injected environments.
#[allow(clippy::too_many_arguments)]
pub fn load_config_with_env<F>(
    repo_root: Option<&Path>,
    explicit_path: Option<&Path>,
    default_branch: Option<&str>,
    prefer_origin_main: bool,
    refresh_remote: bool,
    cli: &CliOverrides,
    git_token_provider: Option<&GitTokenProvider>,
    env_lookup: F,
) -> Result<LoadedConfig, ConfigLoadError>
where
    F: Fn(&str) -> Option<String>,
{
    let env = EnvOverrides::from_lookup(env_lookup)?;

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
            let branch = default_branch
                .map(str::trim)
                .filter(|b| !b.is_empty())
                .map_or_else(|| resolve_local_default_branch(root), ToString::to_string);
            if refresh_remote {
                let token = git_token_provider.and_then(|provider| provider().ok().flatten());
                let _ = refresh_origin_branch_with_token(root, &branch, token.as_ref());
            }
            if let Ok(content) =
                read_file_from_origin_branch(root, &branch, DEFAULT_CONFIG_REL_PATH)
            {
                (Some(content), ConfigSource::OriginBranch(branch))
            } else {
                load_local_or_default(root)?
            }
        } else {
            load_local_or_default(root)?
        }
    } else {
        (None, ConfigSource::BuiltInDefaults)
    };

    load_yaml(yaml_opt.as_deref(), source, &env, cli)
}

pub fn load_yaml(
    yaml: Option<&str>,
    source: ConfigSource,
    env: &EnvOverrides,
    cli: &CliOverrides,
) -> Result<LoadedConfig, ConfigLoadError> {
    let trust_source = match source {
        ConfigSource::LocalFile(_) => ConfigTrustSource::UntrustedLocalFallback,
        ConfigSource::ExplicitFile(_)
        | ConfigSource::OriginBranch(_)
        | ConfigSource::GitHubCommit(_)
        | ConfigSource::BuiltInDefaults => ConfigTrustSource::TrustedYaml,
    };
    let config = FabricaConfig::load_from_yaml_str_with_trust_source(yaml, trust_source, env, cli)?;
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

    #[test]
    fn decomposition_overrides_resolve_before_validation() {
        use fabrica_core::config::{DecompositionMode, ReasoningEffort};
        use fabrica_core::stage::ReasoningStage;
        let env = EnvOverrides::from_lookup(|key| {
            Some(
                match key {
                    "FABRICA_MODEL_DECOMPOSITION" => "draft",
                    "FABRICA_REASONING_EFFORT_DECOMPOSITION_CRITIQUE" => "high",
                    "FABRICA_DECOMPOSITION_MODE" => "manual",
                    "FABRICA_DECOMPOSITION_SECONDS" => "450",
                    _ => return None,
                }
                .to_string(),
            )
        })
        .unwrap();
        let load = |cli| {
            load_yaml(Some("version: 1\ndecomposition: {mode: off}\nmodels: {decomposition: yaml}\ntimeouts: {decomposition_seconds: 700}"),
            ConfigSource::BuiltInDefaults, &env, &cli).unwrap().config
        };
        let cfg = load(CliOverrides::default());
        assert_eq!(cfg.decomposition.mode, DecompositionMode::Manual);
        assert_eq!(cfg.resolved_model(ReasoningStage::Decomposition), "draft");
        assert_eq!(
            cfg.resolved_reasoning_effort(ReasoningStage::DecompositionCritique),
            Some(ReasoningEffort::High)
        );
        assert_eq!(cfg.timeouts.decomposition_seconds, 450);
        let cfg = load(CliOverrides {
            model: Some("cli".into()),
            reasoning_effort: Some(ReasoningEffort::Low),
            decomposition_seconds: Some(120),
            ..Default::default()
        });
        assert_eq!(cfg.resolved_model(ReasoningStage::Decomposition), "cli");
        assert_eq!(
            cfg.resolved_reasoning_effort(ReasoningStage::DecompositionCritique),
            Some(ReasoningEffort::Low)
        );
        assert_eq!(cfg.timeouts.decomposition_seconds, 120);
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("git command should spawn");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn loads_config_from_origin_master_via_origin_head_and_explicit_branch() {
        let tmp = tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        let seed = tmp.path().join("seed");
        let clone = tmp.path().join("clone");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&seed).unwrap();

        git(&origin, &["init", "--bare", "--initial-branch=master"]);
        git(&seed, &["init", "--initial-branch=master"]);
        git(&seed, &["config", "user.name", "Synthetic Bot"]);
        git(&seed, &["config", "user.email", "bot@example.invalid"]);
        std::fs::create_dir_all(seed.join(".fabrica")).unwrap();
        std::fs::write(
            seed.join(".fabrica/config.yml"),
            "version: 1\nlimits:\n  max_review_rounds: 5\n",
        )
        .unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-m", "chore: seed master config"]);
        git(
            &seed,
            &["remote", "add", "origin", &origin.display().to_string()],
        );
        git(&seed, &["push", "-u", "origin", "master"]);

        git(
            tmp.path(),
            &[
                "clone",
                &origin.display().to_string(),
                &clone.display().to_string(),
            ],
        );

        // 1. Auto-detects origin/master via origin/HEAD when default_branch is None.
        let loaded = load_config_with_env(
            Some(&clone),
            None,
            None,
            true,
            false,
            &CliOverrides::default(),
            None,
            |_| None,
        )
        .unwrap();
        assert_eq!(
            loaded.source,
            ConfigSource::OriginBranch("master".to_string())
        );
        assert_eq!(
            loaded.source.to_string(),
            "origin/master:.fabrica/config.yml"
        );
        assert_eq!(loaded.config.limits.max_review_rounds, 5);

        // 2. When origin/HEAD is absent, explicit default_branch ("master") still loads origin/master.
        git(&clone, &["symbolic-ref", "-d", "refs/remotes/origin/HEAD"]);
        let loaded_explicit = load_config_with_env(
            Some(&clone),
            None,
            Some("master"),
            true,
            false,
            &CliOverrides::default(),
            None,
            |_| None,
        )
        .unwrap();
        assert_eq!(
            loaded_explicit.source,
            ConfigSource::OriginBranch("master".to_string())
        );
        assert_eq!(loaded_explicit.config.limits.max_review_rounds, 5);
    }

    #[test]
    fn load_config_invokes_git_token_provider_only_when_refresh_remote_enabled() {
        let tmp = tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        let seed = tmp.path().join("seed");
        let clone = tmp.path().join("clone");

        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&seed).unwrap();
        git(&origin, &["init", "--bare", "--initial-branch=main"]);
        git(&seed, &["init", "--initial-branch=main"]);
        git(&seed, &["config", "user.name", "Synthetic Test Bot"]);
        git(&seed, &["config", "user.email", "test-bot@example.invalid"]);
        std::fs::create_dir_all(seed.join(".fabrica")).unwrap();
        std::fs::write(seed.join(".fabrica/config.yml"), "version: 1\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-m", "chore: initial config"]);
        git(
            &seed,
            &["remote", "add", "origin", &origin.display().to_string()],
        );
        git(&seed, &["push", "-u", "origin", "main"]);
        git(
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
        let loaded_no_refresh = load_config_with_env(
            Some(&clone),
            None,
            None,
            true,
            false,
            &cli,
            Some(&provider),
            |_| None,
        )
        .unwrap();
        assert_eq!(
            loaded_no_refresh.source,
            ConfigSource::OriginBranch("main".to_string())
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let loaded_refresh = load_config_with_env(
            Some(&clone),
            None,
            None,
            true,
            true,
            &cli,
            Some(&provider),
            |_| None,
        )
        .unwrap();
        assert_eq!(
            loaded_refresh.source,
            ConfigSource::OriginBranch("main".to_string())
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn loads_agents_trusted_logins_strictly_from_origin_branch_and_honors_env_and_cli_overrides() {
        let tmp = tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        let seed = tmp.path().join("seed");
        let clone = tmp.path().join("clone");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&seed).unwrap();

        git(&origin, &["init", "--bare", "--initial-branch=main"]);
        git(&seed, &["init", "--initial-branch=main"]);
        git(&seed, &["config", "user.name", "Synthetic Test Bot"]);
        git(&seed, &["config", "user.email", "test-bot@example.invalid"]);
        std::fs::create_dir_all(seed.join(".fabrica")).unwrap();
        std::fs::write(
            seed.join(".fabrica/config.yml"),
            "version: 1\nagents:\n  trusted_logins:\n    - Octo-Agent-Alejandro[BOT]\n    - octo-agent-beatriz[bot]\n",
        )
        .unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-m", "chore: seed trusted logins"]);
        git(
            &seed,
            &["remote", "add", "origin", &origin.display().to_string()],
        );
        git(&seed, &["push", "-u", "origin", "main"]);
        git(
            tmp.path(),
            &[
                "clone",
                &origin.display().to_string(),
                &clone.display().to_string(),
            ],
        );

        // Tamper with local worktree .fabrica/config.yml; origin/main must remain authoritative.
        std::fs::write(
            clone.join(".fabrica/config.yml"),
            "version: 1\nagents:\n  trusted_logins:\n    - attacker-bot[bot]\n",
        )
        .unwrap();

        // Isolated from ambient process FABRICA_TRUSTED_AGENT_LOGINS.
        let loaded = load_config_with_env(
            Some(&clone),
            None,
            None,
            true,
            false,
            &CliOverrides::default(),
            None,
            |_| None,
        )
        .unwrap();
        assert_eq!(
            loaded.source,
            ConfigSource::OriginBranch("main".to_string())
        );
        assert_eq!(
            loaded.config.agents.trusted_logins,
            vec!["octo-agent-alejandro[bot]", "octo-agent-beatriz[bot]"]
        );

        // Env override takes precedence over origin/main YAML.
        let loaded_env = load_config_with_env(
            Some(&clone),
            None,
            None,
            true,
            false,
            &CliOverrides::default(),
            None,
            |k| {
                (k == "FABRICA_TRUSTED_AGENT_LOGINS")
                    .then(|| "Octo-Agent-Daniela[BOT],octo-agent-eduardo[bot]".to_string())
            },
        )
        .unwrap();
        assert_eq!(
            loaded_env.config.agents.trusted_logins,
            vec!["octo-agent-daniela[bot]", "octo-agent-eduardo[bot]"]
        );

        // CLI override takes highest precedence over both env and origin/main YAML.
        let cli = CliOverrides {
            trusted_agent_logins: Some(vec!["Octo-Agent-Carlos[bot]".to_string()]),
            ..Default::default()
        };
        let loaded_cli =
            load_config_with_env(Some(&clone), None, None, true, false, &cli, None, |k| {
                (k == "FABRICA_TRUSTED_AGENT_LOGINS").then(|| "Octo-Agent-Daniela[BOT]".to_string())
            })
            .unwrap();
        assert_eq!(
            loaded_cli.config.agents.trusted_logins,
            vec!["octo-agent-carlos[bot]"]
        );
    }

    #[test]
    fn local_fallback_ignores_worktree_trusted_logins_when_origin_config_absent_but_honors_env_and_cli()
     {
        let tmp = tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        let seed = tmp.path().join("seed");
        let clone = tmp.path().join("clone");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&seed).unwrap();

        git(&origin, &["init", "--bare", "--initial-branch=main"]);
        git(&seed, &["init", "--initial-branch=main"]);
        git(&seed, &["config", "user.name", "Synthetic Test Bot"]);
        git(&seed, &["config", "user.email", "test-bot@example.invalid"]);
        std::fs::write(seed.join("README.md"), "# demo\n").unwrap();
        git(&seed, &["add", "."]);
        git(
            &seed,
            &["commit", "-m", "chore: seed repo without fabrica config"],
        );
        git(
            &seed,
            &["remote", "add", "origin", &origin.display().to_string()],
        );
        git(&seed, &["push", "-u", "origin", "main"]);
        git(
            tmp.path(),
            &[
                "clone",
                &origin.display().to_string(),
                &clone.display().to_string(),
            ],
        );

        // Worktree-only .fabrica/config.yml supplies a peer allowlist while origin/main has none.
        std::fs::create_dir_all(clone.join(".fabrica")).unwrap();
        std::fs::write(
            clone.join(".fabrica/config.yml"),
            "version: 1\nlimits:\n  max_review_rounds: 6\nagents:\n  trusted_logins:\n    - attacker-bot[bot]\n",
        )
        .unwrap();

        // Implicit local fallback must NOT accept worktree agents.trusted_logins.
        let loaded = load_config_with_env(
            Some(&clone),
            None,
            None,
            true,
            false,
            &CliOverrides::default(),
            None,
            |_| None,
        )
        .unwrap();
        assert_eq!(
            loaded.source,
            ConfigSource::LocalFile(clone.join(".fabrica/config.yml"))
        );
        assert_eq!(loaded.config.limits.max_review_rounds, 6);
        assert_eq!(
            loaded.config.agents.trusted_logins,
            Vec::<String>::new(),
            "implicit local fallback must ignore worktree agents.trusted_logins"
        );

        // Environment override remains honored when falling back to local config.
        let loaded_env = load_config_with_env(
            Some(&clone),
            None,
            None,
            true,
            false,
            &CliOverrides::default(),
            None,
            |k| {
                (k == "FABRICA_TRUSTED_AGENT_LOGINS")
                    .then(|| "Octo-Agent-Alejandro[BOT],octo-agent-beatriz[bot]".to_string())
            },
        )
        .unwrap();
        assert_eq!(
            loaded_env.source,
            ConfigSource::LocalFile(clone.join(".fabrica/config.yml"))
        );
        assert_eq!(
            loaded_env.config.agents.trusted_logins,
            vec!["octo-agent-alejandro[bot]", "octo-agent-beatriz[bot]"]
        );

        // CLI override remains honored over env when falling back to local config.
        let cli = CliOverrides {
            trusted_agent_logins: Some(vec!["Octo-Agent-Carlos[bot]".to_string()]),
            ..Default::default()
        };
        let loaded_cli =
            load_config_with_env(Some(&clone), None, None, true, false, &cli, None, |k| {
                (k == "FABRICA_TRUSTED_AGENT_LOGINS")
                    .then(|| "Octo-Agent-Alejandro[BOT]".to_string())
            })
            .unwrap();
        assert_eq!(
            loaded_cli.config.agents.trusted_logins,
            vec!["octo-agent-carlos[bot]"]
        );

        // Explicit operator `--config` file still honors agents.trusted_logins.
        let explicit_path = clone.join(".fabrica/config.yml");
        let loaded_explicit = load_config_with_env(
            Some(&clone),
            Some(&explicit_path),
            None,
            true,
            false,
            &CliOverrides::default(),
            None,
            |_| None,
        )
        .unwrap();
        assert_eq!(
            loaded_explicit.source,
            ConfigSource::ExplicitFile(explicit_path)
        );
        assert_eq!(
            loaded_explicit.config.agents.trusted_logins,
            vec!["attacker-bot[bot]"]
        );
    }
}
