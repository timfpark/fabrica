use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Maximum GitHub App name length enforced by GitHub.
pub const MAX_GITHUB_APP_NAME_LEN: usize = 34;

/// Canonical slug key for the shared strictly read-only context GitHub App (ADR 0006).
pub const READ_ONLY_APP_SLUG_KEY: &str = "readonly";

/// Default number of agents displayed or provisioned from the Spanish A–Z roster.
pub const DEFAULT_POOL_ROSTER_COUNT: usize = 3;

/// Schema version for `pool.json` files compatible with `tools/agent-pool`.
pub const POOL_FILE_VERSION: u32 = 1;

/// One entry in the deterministic Spanish alternating male/female A–Z roster (ADR 0006).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RosterEntry {
    pub letter: &'static str,
    pub name: &'static str,
    pub slug: &'static str,
    pub gender: &'static str,
}

/// Deterministic Spanish alternating male/female A–Z roster (ADR 0006).
pub const SPANISH_ROSTER: [RosterEntry; 26] = [
    RosterEntry {
        letter: "A",
        name: "Alejandro",
        slug: "alejandro",
        gender: "M",
    },
    RosterEntry {
        letter: "B",
        name: "Beatriz",
        slug: "beatriz",
        gender: "F",
    },
    RosterEntry {
        letter: "C",
        name: "Carlos",
        slug: "carlos",
        gender: "M",
    },
    RosterEntry {
        letter: "D",
        name: "Daniela",
        slug: "daniela",
        gender: "F",
    },
    RosterEntry {
        letter: "E",
        name: "Eduardo",
        slug: "eduardo",
        gender: "M",
    },
    RosterEntry {
        letter: "F",
        name: "Fernanda",
        slug: "fernanda",
        gender: "F",
    },
    RosterEntry {
        letter: "G",
        name: "Gabriel",
        slug: "gabriel",
        gender: "M",
    },
    RosterEntry {
        letter: "H",
        name: "Helena",
        slug: "helena",
        gender: "F",
    },
    RosterEntry {
        letter: "I",
        name: "Ignacio",
        slug: "ignacio",
        gender: "M",
    },
    RosterEntry {
        letter: "J",
        name: "Julia",
        slug: "julia",
        gender: "F",
    },
    RosterEntry {
        letter: "K",
        name: "Kiko",
        slug: "kiko",
        gender: "M",
    },
    RosterEntry {
        letter: "L",
        name: "Lucia",
        slug: "lucia",
        gender: "F",
    },
    RosterEntry {
        letter: "M",
        name: "Mateo",
        slug: "mateo",
        gender: "M",
    },
    RosterEntry {
        letter: "N",
        name: "Natalia",
        slug: "natalia",
        gender: "F",
    },
    RosterEntry {
        letter: "O",
        name: "Oscar",
        slug: "oscar",
        gender: "M",
    },
    RosterEntry {
        letter: "P",
        name: "Paula",
        slug: "paula",
        gender: "F",
    },
    RosterEntry {
        letter: "Q",
        name: "Quique",
        slug: "quique",
        gender: "M",
    },
    RosterEntry {
        letter: "R",
        name: "Rosa",
        slug: "rosa",
        gender: "F",
    },
    RosterEntry {
        letter: "S",
        name: "Santiago",
        slug: "santiago",
        gender: "M",
    },
    RosterEntry {
        letter: "T",
        name: "Teresa",
        slug: "teresa",
        gender: "F",
    },
    RosterEntry {
        letter: "U",
        name: "Ulises",
        slug: "ulises",
        gender: "M",
    },
    RosterEntry {
        letter: "V",
        name: "Valeria",
        slug: "valeria",
        gender: "F",
    },
    RosterEntry {
        letter: "W",
        name: "Walter",
        slug: "walter",
        gender: "M",
    },
    RosterEntry {
        letter: "X",
        name: "Ximena",
        slug: "ximena",
        gender: "F",
    },
    RosterEntry {
        letter: "Y",
        name: "Yago",
        slug: "yago",
        gender: "M",
    },
    RosterEntry {
        letter: "Z",
        name: "Zoe",
        slug: "zoe",
        gender: "F",
    },
];

/// Pure validation and formatting errors for Fabrica identity pool operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PoolError {
    #[error("invalid repository '{0}' (expected <owner>/<repo>)")]
    InvalidRepo(String),

    #[error("prefix must contain at least one ASCII letter or digit")]
    EmptyPrefix,

    #[error("agent name '{0}' must contain at least one ASCII letter or digit")]
    InvalidAgentName(String),

    #[error("--count must be an integer between 1 and {max} (got '{got}')")]
    InvalidCount { got: usize, max: usize },

    #[error("could not determine default pool directory (neither XDG_CONFIG_HOME nor HOME is set)")]
    MissingConfigBaseDir,

    #[error("agent '{name}' is not in pool")]
    AgentNotFound { name: String },

    #[error("no provisioned agents found in pool")]
    NoAgentsProvisioned,
}

/// A resolved agent target from either the built-in Spanish roster or a custom `--name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestedAgent {
    pub letter: String,
    pub name: String,
    pub slug: String,
    pub gender: String,
}

/// One row in `fabrica pool roster` output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterAgentPreview {
    pub letter: String,
    pub name: String,
    pub slug: String,
    pub gender: String,
    pub app_name: String,
    pub expected_bot_login: String,
}

/// JSON payload for `fabrica pool roster --json` (compatible with `tools/agent-pool`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RosterOutput {
    pub repo: String,
    pub prefix: String,
    pub agents: Vec<RosterAgentPreview>,
}

/// Backward-compatible `pool.json` file schema matching `tools/agent-pool`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolFile {
    #[serde(default = "default_pool_version")]
    pub version: u32,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub read_only_app: Option<PoolAppRecord>,
    #[serde(default)]
    pub agents: BTreeMap<String, PoolAppRecord>,
}

impl PoolFile {
    pub fn empty(repo: impl Into<String>) -> Self {
        Self {
            version: POOL_FILE_VERSION,
            repo: repo.into(),
            read_only_app: None,
            agents: BTreeMap::new(),
        }
    }
}

const fn default_pool_version() -> u32 {
    POOL_FILE_VERSION
}

/// One GitHub App entry stored in `pool.json` (agent write App or shared read-only App).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolAppRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub letter: Option<String>,
    pub display_name: String,
    pub slug_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gender: Option<String>,
    #[serde(deserialize_with = "deserialize_app_id")]
    pub app_id: String,
    pub app_slug: String,
    pub app_name: String,
    pub bot_login: String,
    pub key_file: String,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub created_at: String,
}

fn deserialize_app_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrInt {
        Str(String),
        Int(u64),
    }

    match StringOrInt::deserialize(deserializer)? {
        StringOrInt::Str(s) => Ok(s),
        StringOrInt::Int(n) => Ok(n.to_string()),
    }
}

/// Webhook attributes block in a GitHub App Manifest payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppManifestHookAttributes {
    pub url: String,
    pub active: bool,
}

/// GitHub App Manifest payload for automated App creation (ADR 0006).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubAppManifest {
    pub name: String,
    pub url: String,
    pub hook_attributes: AppManifestHookAttributes,
    pub redirect_url: String,
    pub public: bool,
    pub default_permissions: BTreeMap<String, String>,
    pub default_events: Vec<String>,
}

/// Verification status for one App in `fabrica pool status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolAppStatus {
    pub name: String,
    pub slug: String,
    pub app_id: String,
    pub bot_login: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation_id: Option<u64>,
    pub ok: bool,
    pub detail: String,
}

/// Aggregate status report for `fabrica pool status` (compatible with `tools/agent-pool`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolStatusReport {
    pub repo: String,
    pub pool_dir: String,
    pub ok: bool,
    pub read_only_app: Option<PoolAppStatus>,
    pub agents: Vec<PoolAppStatus>,
}

/// Output format for `fabrica pool env`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PoolEnvFormat {
    #[default]
    Shell,
    Dotenv,
}

fn is_valid_repo_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validates a `<owner>/<repo>` slug and returns `(owner, repo)`.
pub fn validate_repo_slug(repo: &str) -> Result<(&str, &str), PoolError> {
    let Some((owner, name)) = repo.split_once('/') else {
        return Err(PoolError::InvalidRepo(repo.to_string()));
    };
    if name.contains('/') || !is_valid_repo_segment(owner) || !is_valid_repo_segment(name) {
        return Err(PoolError::InvalidRepo(repo.to_string()));
    }
    Ok((owner, name))
}

/// Parses `<owner>/<repo>` from a Git remote URL (`https://`, `http://`, `ssh://`, or `git@host:owner/repo.git`).
pub fn parse_owner_repo_from_git_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);

    let rest = if let Some(scheme_idx) = trimmed.find("://") {
        let after_scheme = &trimmed[scheme_idx + 3..];
        let slash_idx = after_scheme.find('/')?;
        &after_scheme[slash_idx + 1..]
    } else if let Some((_, path)) = trimmed.split_once(':') {
        path
    } else {
        return None;
    };

    let (owner, name) = validate_repo_slug(rest).ok()?;
    Some(format!("{owner}/{name}"))
}

/// Normalizes an arbitrary identifier into a lowercase hyphenated ASCII slug segment.
pub fn sanitize_slug_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_hyphen = true;

    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            out.push(lower);
            prev_hyphen = false;
        } else if !prev_hyphen {
            out.push('-');
            prev_hyphen = true;
        }
    }

    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Derives the GitHub App name prefix for a pool (`<org-or-owner>-agent` for shared pools;
/// `<owner>-<repo>` when `per_repo` is true; or explicit sanitized override).
pub fn derive_prefix(
    repo: &str,
    org: Option<&str>,
    per_repo: bool,
    explicit_prefix: Option<&str>,
) -> Result<String, PoolError> {
    if let Some(raw_prefix) = explicit_prefix {
        let cleaned = sanitize_slug_segment(raw_prefix);
        if cleaned.is_empty() {
            return Err(PoolError::EmptyPrefix);
        }
        return Ok(cleaned);
    }

    let (owner, _) = validate_repo_slug(repo)?;
    let base = if per_repo {
        repo.replace('/', "-")
    } else {
        format!("{}-agent", org.unwrap_or(owner))
    };
    let cleaned = sanitize_slug_segment(&base);
    if cleaned.is_empty() {
        return Err(PoolError::EmptyPrefix);
    }
    Ok(cleaned)
}

/// Builds a GitHub App name respecting GitHub's 34-character limit (`<clipped-prefix>-<slug>`).
pub fn build_app_name(prefix: &str, agent_slug: &str) -> String {
    let suffix = format!("-{agent_slug}");
    let max_prefix_len = MAX_GITHUB_APP_NAME_LEN.saturating_sub(suffix.len()).max(1);
    let clipped: String = prefix.chars().take(max_prefix_len).collect();
    let clipped = clipped.trim_end_matches('-');
    format!("{clipped}{suffix}")
}

/// Computes the default pool directory (`~/.config/fabrica/pools/shared` or
/// `~/.config/fabrica/pools/<owner>-<repo>` when `per_repo` is true).
pub fn default_pool_dir(
    repo: &str,
    per_repo: bool,
    xdg_config_home: Option<&Path>,
    home_dir: Option<&Path>,
) -> Result<PathBuf, PoolError> {
    let base = xdg_config_home
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| {
            home_dir
                .filter(|p| !p.as_os_str().is_empty())
                .map(|h| h.join(".config"))
        })
        .ok_or(PoolError::MissingConfigBaseDir)?;

    if per_repo {
        validate_repo_slug(repo)?;
        let dir_key = sanitize_slug_segment(&repo.replace('/', "-"));
        Ok(base.join("fabrica").join("pools").join(dir_key))
    } else {
        Ok(base.join("fabrica").join("pools").join("shared"))
    }
}

/// Returns the canonical `pool.json` path within `pool_dir`.
pub fn pool_json_path(pool_dir: &Path) -> PathBuf {
    pool_dir.join("pool.json")
}

/// Resolves the requested agents from `--name` or `--count` (defaulting to 3).
pub fn resolve_requested_agents(
    name: Option<&str>,
    count: Option<usize>,
) -> Result<Vec<RequestedAgent>, PoolError> {
    if let Some(raw_name) = name {
        let want = sanitize_slug_segment(raw_name);
        if want.is_empty() {
            return Err(PoolError::InvalidAgentName(raw_name.to_string()));
        }
        if let Some(entry) = SPANISH_ROSTER
            .iter()
            .find(|r| r.slug == want || r.name.eq_ignore_ascii_case(&want))
        {
            return Ok(vec![RequestedAgent {
                letter: entry.letter.to_string(),
                name: entry.name.to_string(),
                slug: entry.slug.to_string(),
                gender: entry.gender.to_string(),
            }]);
        }
        let letter = want
            .chars()
            .next()
            .map_or_default(|c| c.to_ascii_uppercase().to_string());
        return Ok(vec![RequestedAgent {
            letter,
            name: raw_name.trim().to_string(),
            slug: want,
            gender: "custom".to_string(),
        }]);
    }

    let count = count.unwrap_or(DEFAULT_POOL_ROSTER_COUNT);
    if count == 0 || count > SPANISH_ROSTER.len() {
        return Err(PoolError::InvalidCount {
            got: count,
            max: SPANISH_ROSTER.len(),
        });
    }

    Ok(SPANISH_ROSTER[..count]
        .iter()
        .map(|entry| RequestedAgent {
            letter: entry.letter.to_string(),
            name: entry.name.to_string(),
            slug: entry.slug.to_string(),
            gender: entry.gender.to_string(),
        })
        .collect())
}

/// Computes the complete `fabrica pool roster` output preview.
pub fn build_roster_output(
    repo: &str,
    org: Option<&str>,
    per_repo: bool,
    explicit_prefix: Option<&str>,
    name: Option<&str>,
    count: Option<usize>,
) -> Result<RosterOutput, PoolError> {
    validate_repo_slug(repo)?;
    let prefix = derive_prefix(repo, org, per_repo, explicit_prefix)?;
    let agents = resolve_requested_agents(name, count)?
        .into_iter()
        .map(|entry| {
            let app_name = build_app_name(&prefix, &entry.slug);
            let expected_bot_login = format!("{app_name}[bot]");
            RosterAgentPreview {
                letter: entry.letter,
                name: entry.name,
                slug: entry.slug,
                gender: entry.gender,
                app_name,
                expected_bot_login,
            }
        })
        .collect();

    Ok(RosterOutput {
        repo: repo.to_string(),
        prefix,
        agents,
    })
}

/// Renders the human-readable `fabrica pool roster` table.
pub fn format_roster_table(output: &RosterOutput) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Target repository: {}", output.repo);
    let _ = writeln!(out, "App name prefix:   {}\n", output.prefix);
    out.push_str("  #  Name        Sex  GitHub App Name                    Bot Login\n");
    out.push_str(
        "  -  ----------  ---  ---------------------------------  --------------------------------------\n",
    );
    for a in &output.agents {
        let _ = writeln!(
            out,
            "  {}  {:<10}  {:<3}  {:<33}  @{}",
            a.letter, a.name, a.gender, a.app_name, a.expected_bot_login
        );
    }
    out
}

/// Builds the GitHub App Manifest payload for a per-agent write GitHub App (ADR 0006).
pub fn build_agent_app_manifest(
    app_name: &str,
    repo: &str,
    callback_url: &str,
) -> GitHubAppManifest {
    let mut default_permissions = BTreeMap::new();
    default_permissions.insert("metadata".to_string(), "read".to_string());
    default_permissions.insert("contents".to_string(), "write".to_string());
    default_permissions.insert("issues".to_string(), "write".to_string());
    default_permissions.insert("pull_requests".to_string(), "write".to_string());
    default_permissions.insert("actions".to_string(), "write".to_string());

    GitHubAppManifest {
        name: app_name.to_string(),
        url: format!("https://github.com/{repo}"),
        hook_attributes: AppManifestHookAttributes {
            url: "https://example.invalid/fabrica-webhook".to_string(),
            active: false,
        },
        redirect_url: callback_url.to_string(),
        public: false,
        default_permissions,
        default_events: Vec::new(),
    }
}

/// Builds the GitHub App Manifest payload for the shared strictly read-only context App (ADR 0006).
pub fn build_read_only_app_manifest(
    app_name: &str,
    repo: &str,
    callback_url: &str,
) -> GitHubAppManifest {
    let mut default_permissions = BTreeMap::new();
    default_permissions.insert("metadata".to_string(), "read".to_string());
    default_permissions.insert("contents".to_string(), "read".to_string());
    default_permissions.insert("issues".to_string(), "read".to_string());
    default_permissions.insert("pull_requests".to_string(), "read".to_string());
    default_permissions.insert("actions".to_string(), "read".to_string());
    default_permissions.insert("checks".to_string(), "read".to_string());

    GitHubAppManifest {
        name: app_name.to_string(),
        url: format!("https://github.com/{repo}"),
        hook_attributes: AppManifestHookAttributes {
            url: "https://example.invalid/fabrica-webhook".to_string(),
            active: false,
        },
        redirect_url: callback_url.to_string(),
        public: false,
        default_permissions,
        default_events: Vec::new(),
    }
}

/// Renders the human-readable `fabrica pool status` report.
pub fn format_pool_status_text(report: &PoolStatusReport) -> String {
    let mut out = String::new();
    if report.agents.is_empty() && report.read_only_app.is_none() {
        let _ = writeln!(out, "No provisioned agents found in {}.", report.pool_dir);
        let _ = writeln!(
            out,
            "Run './tools/agent-pool provision --count 3 --repo {}' to create a pool.",
            report.repo
        );
        return out;
    }

    let _ = writeln!(
        out,
        "Agent pool status for {} ({}):\n",
        report.repo, report.pool_dir
    );
    for agent in &report.agents {
        let mark = if agent.ok { "PASS" } else { "FAIL" };
        let _ = writeln!(
            out,
            "  [{mark}] {} (@{}, app_id={}): {}",
            agent.name, agent.bot_login, agent.app_id, agent.detail
        );
    }
    if let Some(ro) = &report.read_only_app {
        let mark = if ro.ok { "PASS" } else { "FAIL" };
        let _ = writeln!(
            out,
            "  [{mark}] {} (@{}, app_id={}): {}",
            ro.name, ro.bot_login, ro.app_id, ro.detail
        );
    } else {
        out.push_str(
            "  [INFO] Read-only context App: not configured (run './tools/agent-pool provision --readonly-only' to enable live read-only gh inside Copilot stages)\n",
        );
    }
    out
}

fn json_quote(value: &str) -> String {
    serde_json::to_string(value).expect("string serialization")
}

fn env_var_segment(slug_key: &str) -> String {
    let mut out = String::with_capacity(slug_key.len());
    let mut prev_underscore = false;

    for ch in slug_key.chars() {
        let upper = ch.to_ascii_uppercase();
        if upper.is_ascii_uppercase() || upper.is_ascii_digit() {
            out.push(upper);
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    out
}

/// Formats `fabrica pool env` output in `shell` or `dotenv` format for one agent or the full pool.
pub fn format_pool_env(
    pool: &PoolFile,
    repo: &str,
    name: Option<&str>,
    format: PoolEnvFormat,
    read_only_available: bool,
) -> Result<String, PoolError> {
    validate_repo_slug(repo)?;
    let ro = if read_only_available {
        pool.read_only_app.as_ref()
    } else {
        None
    };

    let mut out = String::new();

    if let Some(raw_name) = name {
        let slug_key = sanitize_slug_segment(raw_name);
        let record = pool
            .agents
            .get(&slug_key)
            .ok_or_else(|| PoolError::AgentNotFound {
                name: raw_name.to_string(),
            })?;

        match format {
            PoolEnvFormat::Dotenv => {
                let _ = writeln!(out, "FABRICA_REPO={repo}");
                let _ = writeln!(out, "FABRICA_AGENT_APP_ID={}", record.app_id);
                let _ = writeln!(out, "FABRICA_AGENT_APP_KEY_FILE={}", record.key_file);
                if let Some(ro_record) = ro {
                    let _ = writeln!(out, "FABRICA_GITHUB_READ_APP_ID={}", ro_record.app_id);
                    let _ = writeln!(
                        out,
                        "FABRICA_GITHUB_READ_APP_KEY_FILE={}",
                        ro_record.key_file
                    );
                }
            }
            PoolEnvFormat::Shell => {
                let _ = writeln!(out, "export FABRICA_REPO={}", json_quote(repo));
                let _ = writeln!(
                    out,
                    "export FABRICA_AGENT_APP_ID={}",
                    json_quote(&record.app_id)
                );
                let _ = writeln!(
                    out,
                    "export FABRICA_AGENT_APP_KEY_FILE={}",
                    json_quote(&record.key_file)
                );
                if let Some(ro_record) = ro {
                    let _ = writeln!(
                        out,
                        "export FABRICA_GITHUB_READ_APP_ID={}",
                        json_quote(&ro_record.app_id)
                    );
                    let _ = writeln!(
                        out,
                        "export FABRICA_GITHUB_READ_APP_KEY_FILE={}",
                        json_quote(&ro_record.key_file)
                    );
                }
                out.push_str("unset GH_TOKEN\n");
            }
        }
        return Ok(out);
    }

    if pool.agents.is_empty() {
        return Err(PoolError::NoAgentsProvisioned);
    }

    match format {
        PoolEnvFormat::Dotenv => {
            let _ = writeln!(out, "FABRICA_REPO={repo}");
            if let Some(ro_record) = ro {
                let _ = writeln!(out, "FABRICA_GITHUB_READ_APP_ID={}", ro_record.app_id);
                let _ = writeln!(out, "FABRICA_RO_APP_KEY_PATH={}", ro_record.key_file);
            }
            for record in pool.agents.values() {
                let upper = env_var_segment(&record.slug_key);
                let _ = writeln!(out, "FABRICA_{upper}_APP_ID={}", record.app_id);
                let _ = writeln!(out, "FABRICA_{upper}_APP_KEY_PATH={}", record.key_file);
            }
        }
        PoolEnvFormat::Shell => {
            let ro_prefix = ro.map_or_else(String::new, |ro_record| {
                format!(
                    "FABRICA_GITHUB_READ_APP_ID={} FABRICA_GITHUB_READ_APP_KEY_FILE={} ",
                    json_quote(&ro_record.app_id),
                    json_quote(&ro_record.key_file)
                )
            });
            for record in pool.agents.values() {
                let _ = writeln!(
                    out,
                    "{ro_prefix}FABRICA_AGENT_APP_ID={} FABRICA_AGENT_APP_KEY_FILE={} fabrica doctor",
                    json_quote(&record.app_id),
                    json_quote(&record.key_file)
                );
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spanish_roster_has_26_alternating_a_to_z_entries() {
        assert_eq!(SPANISH_ROSTER.len(), 26);
        assert_eq!(SPANISH_ROSTER[0].name, "Alejandro");
        assert_eq!(SPANISH_ROSTER[0].gender, "M");
        assert_eq!(SPANISH_ROSTER[1].name, "Beatriz");
        assert_eq!(SPANISH_ROSTER[1].gender, "F");
        assert_eq!(SPANISH_ROSTER[25].name, "Zoe");
        assert_eq!(SPANISH_ROSTER[25].gender, "F");

        for (idx, entry) in SPANISH_ROSTER.iter().enumerate() {
            let expected_letter = ((b'A' + u8::try_from(idx).unwrap()) as char).to_string();
            assert_eq!(entry.letter, expected_letter);
            let expected_gender = if idx % 2 == 0 { "M" } else { "F" };
            assert_eq!(entry.gender, expected_gender);
        }
    }

    #[test]
    fn slug_sanitization_prefix_derivation_and_34_char_app_names() {
        assert_eq!(sanitize_slug_segment("  My_Org/Repo!!  "), "my-org-repo");
        assert_eq!(sanitize_slug_segment("---"), "");

        assert_eq!(
            derive_prefix("acme/widget", None, false, None).unwrap(),
            "acme-agent"
        );
        assert_eq!(
            derive_prefix("acme/widget", Some("MyOrg"), false, None).unwrap(),
            "myorg-agent"
        );
        assert_eq!(
            derive_prefix("acme/widget", Some("MyOrg"), true, None).unwrap(),
            "acme-widget"
        );
        assert_eq!(
            derive_prefix("acme/widget", None, false, Some("Custom_Prefix")).unwrap(),
            "custom-prefix"
        );
        assert_eq!(
            derive_prefix("acme/widget", None, false, Some("!!!")),
            Err(PoolError::EmptyPrefix)
        );

        let long_name = build_app_name("very-long-organization-prefix-name", "alejandro");
        assert!(long_name.len() <= MAX_GITHUB_APP_NAME_LEN);
        assert!(long_name.ends_with("-alejandro"));
        assert!(!long_name.contains("--alejandro"));
    }

    #[test]
    fn default_pool_dir_uses_xdg_or_home_and_handles_per_repo() {
        let xdg = Path::new("/tmp/xdg-config");
        let home = Path::new("/home/alice");

        assert_eq!(
            default_pool_dir("acme/widget", false, Some(xdg), Some(home)).unwrap(),
            PathBuf::from("/tmp/xdg-config/fabrica/pools/shared")
        );
        assert_eq!(
            default_pool_dir("acme/widget", true, Some(xdg), Some(home)).unwrap(),
            PathBuf::from("/tmp/xdg-config/fabrica/pools/acme-widget")
        );
        assert_eq!(
            default_pool_dir("acme/widget", false, None, Some(home)).unwrap(),
            PathBuf::from("/home/alice/.config/fabrica/pools/shared")
        );
        assert_eq!(
            default_pool_dir("acme/widget", false, None, None),
            Err(PoolError::MissingConfigBaseDir)
        );
    }

    #[test]
    fn parses_owner_repo_from_https_and_ssh_git_urls() {
        assert_eq!(
            parse_owner_repo_from_git_url("https://github.com/acme/widget.git"),
            Some("acme/widget".to_string())
        );
        assert_eq!(
            parse_owner_repo_from_git_url("git@github.com:acme/widget.git\n"),
            Some("acme/widget".to_string())
        );
        assert_eq!(
            parse_owner_repo_from_git_url("ssh://git@github.com/acme/widget/"),
            Some("acme/widget".to_string())
        );
        assert_eq!(parse_owner_repo_from_git_url("not-a-url"), None);
    }

    #[test]
    fn deserializes_tools_agent_pool_json_without_migration() {
        let legacy_json = r#"{
  "version": 1,
  "repo": "acme/demo",
  "read_only_app": {
    "display_name": "Read-only",
    "slug_key": "readonly",
    "app_id": "10001",
    "app_slug": "acme-agent-readonly",
    "app_name": "acme-agent-readonly",
    "bot_login": "acme-agent-readonly[bot]",
    "key_file": "/home/alice/.config/fabrica/pools/shared/readonly.pem",
    "html_url": "https://github.com/apps/acme-agent-readonly",
    "created_at": "2026-12-11T00:00:00.000Z"
  },
  "agents": {
    "alejandro": {
      "letter": "A",
      "display_name": "Alejandro",
      "slug_key": "alejandro",
      "gender": "M",
      "app_id": "20001",
      "app_slug": "acme-agent-alejandro",
      "app_name": "acme-agent-alejandro",
      "bot_login": "acme-agent-alejandro[bot]",
      "key_file": "/home/alice/.config/fabrica/pools/shared/alejandro.pem",
      "html_url": "https://github.com/apps/acme-agent-alejandro",
      "created_at": "2026-12-11T00:00:00.000Z"
    }
  }
}"#;
        let parsed: PoolFile = serde_json::from_str(legacy_json).expect("parse legacy pool.json");
        assert_eq!(parsed.version, 1);
        assert_eq!(parsed.repo, "acme/demo");
        let ro = parsed.read_only_app.as_ref().expect("read_only_app");
        assert_eq!(ro.app_id, "10001");
        assert_eq!(ro.letter, None);
        let alejandro = parsed.agents.get("alejandro").expect("alejandro");
        assert_eq!(alejandro.letter.as_deref(), Some("A"));
        assert_eq!(alejandro.gender.as_deref(), Some("M"));
        assert_eq!(alejandro.app_id, "20001");
    }

    #[test]
    fn builds_write_and_read_only_github_app_manifests() {
        let write = build_agent_app_manifest(
            "acme-agent-alejandro",
            "acme/demo",
            "http://127.0.0.1:4321/callback",
        );
        assert!(!write.public);
        assert_eq!(
            write
                .default_permissions
                .get("contents")
                .map(String::as_str),
            Some("write")
        );
        assert_eq!(
            write.default_permissions.get("issues").map(String::as_str),
            Some("write")
        );
        assert_eq!(
            write
                .default_permissions
                .get("pull_requests")
                .map(String::as_str),
            Some("write")
        );
        assert_eq!(
            write.default_permissions.get("actions").map(String::as_str),
            Some("write")
        );
        assert_eq!(
            write
                .default_permissions
                .get("metadata")
                .map(String::as_str),
            Some("read")
        );

        let ro = build_read_only_app_manifest(
            "acme-agent-readonly",
            "acme/demo",
            "http://127.0.0.1:4321/callback",
        );
        assert!(!ro.public);
        assert_eq!(ro.default_permissions.len(), 6);
        assert!(ro.default_permissions.values().all(|v| v == "read"));
        assert_eq!(
            ro.default_permissions.get("checks").map(String::as_str),
            Some("read")
        );
    }

    #[test]
    fn formats_shell_and_dotenv_for_single_agent_and_full_pool() {
        let mut pool = PoolFile::empty("acme/demo");
        pool.read_only_app = Some(PoolAppRecord {
            letter: None,
            display_name: "Read-only".to_string(),
            slug_key: "readonly".to_string(),
            gender: None,
            app_id: "10001".to_string(),
            app_slug: "acme-agent-readonly".to_string(),
            app_name: "acme-agent-readonly".to_string(),
            bot_login: "acme-agent-readonly[bot]".to_string(),
            key_file: "/keys/readonly.pem".to_string(),
            html_url: String::new(),
            created_at: String::new(),
        });
        pool.agents.insert(
            "alejandro".to_string(),
            PoolAppRecord {
                letter: Some("A".to_string()),
                display_name: "Alejandro".to_string(),
                slug_key: "alejandro".to_string(),
                gender: Some("M".to_string()),
                app_id: "20001".to_string(),
                app_slug: "acme-agent-alejandro".to_string(),
                app_name: "acme-agent-alejandro".to_string(),
                bot_login: "acme-agent-alejandro[bot]".to_string(),
                key_file: "/keys/alejandro.pem".to_string(),
                html_url: String::new(),
                created_at: String::new(),
            },
        );

        let single_shell = format_pool_env(
            &pool,
            "acme/demo",
            Some("Alejandro"),
            PoolEnvFormat::Shell,
            true,
        )
        .unwrap();
        assert!(single_shell.contains("export FABRICA_REPO=\"acme/demo\"\n"));
        assert!(single_shell.contains("export FABRICA_AGENT_APP_ID=\"20001\"\n"));
        assert!(
            single_shell.contains("export FABRICA_AGENT_APP_KEY_FILE=\"/keys/alejandro.pem\"\n")
        );
        assert!(single_shell.contains("export FABRICA_GITHUB_READ_APP_ID=\"10001\"\n"));
        assert!(
            single_shell
                .contains("export FABRICA_GITHUB_READ_APP_KEY_FILE=\"/keys/readonly.pem\"\n")
        );
        assert!(single_shell.ends_with("unset GH_TOKEN\n"));

        let single_dotenv = format_pool_env(
            &pool,
            "acme/demo",
            Some("alejandro"),
            PoolEnvFormat::Dotenv,
            false,
        )
        .unwrap();
        assert_eq!(
            single_dotenv,
            "FABRICA_REPO=acme/demo\nFABRICA_AGENT_APP_ID=20001\nFABRICA_AGENT_APP_KEY_FILE=/keys/alejandro.pem\n"
        );

        let full_dotenv =
            format_pool_env(&pool, "acme/demo", None, PoolEnvFormat::Dotenv, true).unwrap();
        assert!(full_dotenv.contains("FABRICA_REPO=acme/demo\n"));
        assert!(full_dotenv.contains("FABRICA_GITHUB_READ_APP_ID=10001\n"));
        assert!(full_dotenv.contains("FABRICA_RO_APP_KEY_PATH=/keys/readonly.pem\n"));
        assert!(full_dotenv.contains("FABRICA_ALEJANDRO_APP_ID=20001\n"));
        assert!(full_dotenv.contains("FABRICA_ALEJANDRO_APP_KEY_PATH=/keys/alejandro.pem\n"));

        let full_shell =
            format_pool_env(&pool, "acme/demo", None, PoolEnvFormat::Shell, true).unwrap();
        assert!(full_shell.contains("FABRICA_GITHUB_READ_APP_ID=\"10001\""));
        assert!(full_shell.contains("FABRICA_AGENT_APP_ID=\"20001\""));
        assert!(full_shell.contains("fabrica doctor\n"));
    }
}
