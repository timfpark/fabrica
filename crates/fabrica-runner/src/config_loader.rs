use fabrica_core::config::{
    CliOverrides, ConfigError, EnvOverrides, FabricaConfig, ModelDiversityWarning,
};
use fabrica_git::worktree::{read_file_from_origin_main, refresh_origin_main};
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
                let _ = refresh_origin_main(root);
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
