use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet};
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

/// Default GitHub web base URL used for App manifest registration and installation redirects.
pub const DEFAULT_GITHUB_WEB_BASE_URL: &str = "https://github.com";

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

    #[error("{0}")]
    ConflictingFlags(String),

    #[error("invalid GitHub API base URL: {0}")]
    InvalidGitHubApiBaseUrl(String),

    #[error(
        "invalid --webhook-url: use an HTTPS URL with a host and no credentials, query or fragment"
    )]
    InvalidWebhookUrl,

    #[error("invalid telemetry API URL: {0}")]
    InvalidTelemetryApiUrl(String),

    #[error("invalid telemetry ingest token: {0}")]
    InvalidTelemetryIngestToken(String),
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

/// Optional local telemetry API shipping configuration stored in `pool.json` (mode `0600`).
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PoolTelemetryConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingest_token: Option<String>,
}

impl PoolTelemetryConfig {
    /// Returns `true` when neither `api_url` nor `ingest_token` has a non-empty value.
    pub fn is_empty(&self) -> bool {
        self.api_url
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
            && self
                .ingest_token
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
    }

    /// Converts this configuration into a redacted [`PoolTelemetryStatus`] summary,
    /// returning `None` when no telemetry settings are configured.
    pub fn to_status(&self) -> Option<PoolTelemetryStatus> {
        let api_url = self
            .api_url
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToString::to_string);
        let ingest_token_configured = self
            .ingest_token
            .as_deref()
            .map(str::trim)
            .is_some_and(|v| !v.is_empty());

        if api_url.is_none() && !ingest_token_configured {
            return None;
        }

        Some(PoolTelemetryStatus {
            api_url,
            ingest_token_configured,
        })
    }
}

impl std::fmt::Debug for PoolTelemetryConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolTelemetryConfig")
            .field("api_url", &self.api_url)
            .field(
                "ingest_token",
                &self.ingest_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Redacted summary of optional local telemetry shipping configuration in `fabrica pool status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolTelemetryStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_url: Option<String>,
    pub ingest_token_configured: bool,
}

/// Resolved optional telemetry shipping environment values for `fabrica pool env`.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct PoolTelemetryEnv {
    pub api_url: Option<String>,
    pub ingest_token: Option<String>,
}

impl PoolTelemetryEnv {
    /// Returns `true` when neither `api_url` nor `ingest_token` is set.
    pub fn is_empty(&self) -> bool {
        self.api_url.is_none() && self.ingest_token.is_none()
    }
}

impl std::fmt::Debug for PoolTelemetryEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolTelemetryEnv")
            .field("api_url", &self.api_url)
            .field(
                "ingest_token",
                &self.ingest_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<PoolTelemetryConfig>,
}

impl PoolFile {
    pub fn empty(repo: impl Into<String>) -> Self {
        Self {
            version: POOL_FILE_VERSION,
            repo: repo.into(),
            read_only_app: None,
            agents: BTreeMap::new(),
            telemetry: None,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statuses_read: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_write: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub administration_write: Option<bool>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<PoolTelemetryStatus>,
}

/// Output format for `fabrica pool env`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PoolEnvFormat {
    #[default]
    Shell,
    Dotenv,
}

/// Pure input parameters for computing a [`ProvisionPlan`].
#[derive(Debug, Clone)]
pub struct ProvisionPlanRequest<'a> {
    pub repo: &'a str,
    pub org: Option<&'a str>,
    pub per_repo: bool,
    pub prefix: Option<&'a str>,
    pub pool_dir: &'a Path,
    pub count: Option<usize>,
    pub name: Option<&'a str>,
    pub readonly_only: bool,
    pub skip_readonly: bool,
    pub webhook_url: Option<&'a str>,
    pub webhook_secret_file: Option<&'a Path>,
}

/// Registration settings for a new shared context App, never the generated secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadOnlyWebhook {
    pub url: String,
    pub secret_file: PathBuf,
}

/// Planned GitHub App entry within a [`ProvisionPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvisionAppPlan {
    pub display_name: String,
    pub slug_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub letter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gender: Option<String>,
    pub is_read_only: bool,
    pub app_name: String,
    pub key_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub already_provisioned_app_id: Option<String>,
}

/// Complete dry-run and execution plan for `fabrica pool provision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvisionPlan {
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    pub prefix: String,
    pub pool_dir: PathBuf,
    pub pool_json_path: PathBuf,
    pub registration_host: String,
    pub browser_identity_hint: String,
    pub agents: Vec<ProvisionAppPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_app: Option<ProvisionAppPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook: Option<ReadOnlyWebhook>,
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

/// Validates a GitHub API base URL (for example from `FABRICA_GITHUB_API_BASE_URL`).
///
/// Permits `https://` URLs (GitHub.com and GitHub Enterprise Server) and plaintext
/// `http://` URLs only when the host is strictly loopback (`127.0.0.1`, `[::1]`, or
/// `localhost`). Rejects malformed URLs, non-HTTP(S) schemes, embedded credentials,
/// query strings, and fragments.
pub fn validate_github_api_base_url(raw: &str) -> Result<String, PoolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PoolError::InvalidGitHubApiBaseUrl(
            "URL must not be empty".to_string(),
        ));
    }

    let parsed = url::Url::parse(trimmed)
        .map_err(|err| PoolError::InvalidGitHubApiBaseUrl(format!("malformed URL ({err})")))?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(PoolError::InvalidGitHubApiBaseUrl(
            "URL must not contain embedded credentials".to_string(),
        ));
    }

    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(PoolError::InvalidGitHubApiBaseUrl(
            "URL must not contain a query string or fragment".to_string(),
        ));
    }

    let Some(host) = parsed.host() else {
        return Err(PoolError::InvalidGitHubApiBaseUrl(
            "URL must include a host".to_string(),
        ));
    };

    match parsed.scheme() {
        "https" => Ok(trimmed.to_string()),
        "http" => {
            let is_loopback = match host {
                url::Host::Ipv4(ip) => ip == std::net::Ipv4Addr::LOCALHOST,
                url::Host::Ipv6(ip) => ip == std::net::Ipv6Addr::LOCALHOST,
                url::Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
            };
            if is_loopback {
                Ok(trimmed.to_string())
            } else {
                Err(PoolError::InvalidGitHubApiBaseUrl(
                    "plaintext http:// is only allowed for loopback hosts (127.0.0.1, [::1], or localhost); use https://".to_string(),
                ))
            }
        }
        scheme => Err(PoolError::InvalidGitHubApiBaseUrl(format!(
            "unsupported scheme '{scheme}' (expected https:// or loopback http://)"
        ))),
    }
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

fn agent_app_permissions() -> BTreeMap<String, String> {
    let mut default_permissions = BTreeMap::new();
    default_permissions.insert("metadata".to_string(), "read".to_string());
    default_permissions.insert("contents".to_string(), "write".to_string());
    default_permissions.insert("issues".to_string(), "write".to_string());
    default_permissions.insert("pull_requests".to_string(), "write".to_string());
    default_permissions.insert("actions".to_string(), "write".to_string());
    default_permissions.insert("checks".to_string(), "write".to_string());
    default_permissions.insert("statuses".to_string(), "read".to_string());
    default_permissions
}

/// Builds the GitHub App Manifest payload for a per-agent write GitHub App (ADR 0006).
pub fn build_agent_app_manifest(
    app_name: &str,
    repo: &str,
    callback_url: &str,
) -> GitHubAppManifest {
    GitHubAppManifest {
        name: app_name.to_string(),
        url: format!("https://github.com/{repo}"),
        hook_attributes: AppManifestHookAttributes {
            url: "https://example.invalid/fabrica-webhook".to_string(),
            active: false,
        },
        redirect_url: callback_url.to_string(),
        public: false,
        default_permissions: agent_app_permissions(),
        default_events: Vec::new(),
    }
}

fn read_only_app_permissions() -> BTreeMap<String, String> {
    let mut default_permissions = BTreeMap::new();
    default_permissions.insert("metadata".to_string(), "read".to_string());
    default_permissions.insert("contents".to_string(), "read".to_string());
    default_permissions.insert("issues".to_string(), "read".to_string());
    default_permissions.insert("pull_requests".to_string(), "read".to_string());
    default_permissions.insert("actions".to_string(), "read".to_string());
    default_permissions.insert("checks".to_string(), "read".to_string());
    default_permissions.insert("statuses".to_string(), "read".to_string());
    default_permissions
}

/// Builds the GitHub App Manifest payload for the shared strictly read-only context App (ADR 0006).
pub fn build_read_only_app_manifest(
    app_name: &str,
    repo: &str,
    callback_url: &str,
) -> GitHubAppManifest {
    GitHubAppManifest {
        name: app_name.to_string(),
        url: format!("https://github.com/{repo}"),
        hook_attributes: AppManifestHookAttributes {
            url: "https://example.invalid/fabrica-webhook".to_string(),
            active: false,
        },
        redirect_url: callback_url.to_string(),
        public: false,
        default_permissions: read_only_app_permissions(),
        default_events: Vec::new(),
    }
}

const WEBHOOK_EVENTS: [&str; 7] = [
    "issues",
    "issue_comment",
    "pull_request",
    "pull_request_review",
    "check_run",
    "check_suite",
    "workflow_run",
];

impl ProvisionPlan {
    /// Keep the manifest exchange redirect independent of the persistent webhook.
    pub fn read_only_manifest(&self, name: &str, repo: &str, redirect: &str) -> GitHubAppManifest {
        let mut manifest = build_read_only_app_manifest(name, repo, redirect);
        if let Some(hook) = &self.webhook {
            manifest.hook_attributes = AppManifestHookAttributes {
                active: true,
                url: hook.url.clone(),
            };
            manifest.default_events = WEBHOOK_EVENTS.map(str::to_owned).into();
        }
        manifest
    }
}

fn plan_webhook(
    req: &ProvisionPlanRequest<'_>,
    pool: &PoolFile,
) -> Result<Option<ReadOnlyWebhook>, PoolError> {
    let (raw, file) = match (req.webhook_url, req.webhook_secret_file) {
        (None, None) => return Ok(None),
        (Some(url), Some(file)) => (url, file),
        _ => {
            return Err(PoolError::ConflictingFlags(
                "provide --webhook-url and --webhook-secret-file together".into(),
            ));
        }
    };
    if req.skip_readonly
        || req
            .name
            .is_some_and(|name| sanitize_slug_segment(name) == READ_ONLY_APP_SLUG_KEY)
    {
        return Err(PoolError::ConflictingFlags(
            "webhooks require the shared read-only App; cannot use --skip-readonly or --name readonly".into(),
        ));
    }
    if pool.read_only_app.is_some() {
        return Err(PoolError::ConflictingFlags(
            "the shared read-only App already exists; configure or rotate its webhook in GitHub App settings".into(),
        ));
    }
    let (scheme, rest) = raw.split_once("://").ok_or(PoolError::InvalidWebhookUrl)?;
    if !scheme.eq_ignore_ascii_case("https")
        || rest.starts_with('/')
        || rest
            .split('/')
            .next()
            .is_some_and(|host| host.contains('@'))
        || raw.contains('\\')
        || raw.contains(char::is_whitespace)
        || raw.contains(char::is_control)
        || validate_github_api_base_url(raw).is_err()
    {
        return Err(PoolError::InvalidWebhookUrl);
    }
    Ok(Some(ReadOnlyWebhook {
        url: raw.to_owned(),
        secret_file: file.to_path_buf(),
    }))
}

/// Returns human-readable browser identity guidance for App creation and installation.
pub fn describe_browser_identity(repo: &str, org: Option<&str>) -> String {
    if let Some(org_name) = org.filter(|o| !o.trim().is_empty()) {
        return format!(
            "GitHub account that owns org '{}' and has admin access to {repo} (NOT a separate Copilot-only login)",
            org_name.trim()
        );
    }
    let owner = repo.split('/').next().unwrap_or(repo);
    format!(
        "GitHub account with admin access to {repo} (e.g., '{owner}', who will own these Apps — NOT a separate Copilot-only login)"
    )
}

/// Builds the GitHub App Manifest creation form action URL for a personal account or organization.
pub fn manifest_creation_action_url(web_base_url: &str, org: Option<&str>, state: &str) -> String {
    let base = web_base_url.trim_end_matches('/');
    if let Ok(mut parsed) = url::Url::parse(base) {
        let pushed = parsed
            .path_segments_mut()
            .map(|mut segments| {
                if let Some(org_name) = org.filter(|o| !o.trim().is_empty()) {
                    segments.push("organizations");
                    segments.push(org_name.trim());
                }
                segments.push("settings");
                segments.push("apps");
                segments.push("new");
            })
            .is_ok();
        if pushed {
            parsed.query_pairs_mut().append_pair("state", state);
            return parsed.into();
        }
    }
    if let Some(org_name) = org.filter(|o| !o.trim().is_empty()) {
        format!(
            "{base}/organizations/{}/settings/apps/new?state={state}",
            org_name.trim()
        )
    } else {
        format!("{base}/settings/apps/new?state={state}")
    }
}

/// Builds the GitHub App repository installation page URL for `app_slug`.
pub fn app_installation_url(web_base_url: &str, app_slug: &str) -> String {
    let base = web_base_url.trim_end_matches('/');
    if let Ok(mut parsed) = url::Url::parse(base) {
        let pushed = parsed
            .path_segments_mut()
            .map(|mut segments| {
                segments.push("apps");
                segments.push(app_slug.trim());
                segments.push("installations");
                segments.push("new");
            })
            .is_ok();
        if pushed {
            return parsed.into();
        }
    }
    format!("{base}/apps/{}/installations/new", app_slug.trim())
}

/// Escapes special HTML characters for safe interpolation inside HTML text and attribute values.
pub fn escape_html_attr(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

/// Renders the auto-submitting HTML manifest form served at `GET /start`.
pub fn render_manifest_start_html(
    app_name: &str,
    action_url: &str,
    manifest: &GitHubAppManifest,
) -> String {
    let manifest_json = serde_json::to_string(manifest).expect("manifest JSON serialization");
    let escaped_name = escape_html_attr(app_name);
    let escaped_action = escape_html_attr(action_url);
    let escaped_manifest = escape_html_attr(&manifest_json);
    format!(
        "<!doctype html>\n\
<html lang=\"en\">\n\
<head><meta charset=\"utf-8\"><title>Create Fabrica Agent App: {escaped_name}</title></head>\n\
<body style=\"font-family: -apple-system, BlinkMacSystemFont, sans-serif; padding: 2rem;\">\n\
  <h2>Creating GitHub App <code>{escaped_name}</code>…</h2>\n\
  <p>Redirecting to GitHub's App confirmation page.</p>\n\
  <form id=\"manifest-form\" method=\"post\" action=\"{escaped_action}\">\n\
    <input type=\"hidden\" name=\"manifest\" value=\"{escaped_manifest}\" />\n\
    <noscript><button type=\"submit\">Continue to GitHub</button></noscript>\n\
  </form>\n\
  <script>document.getElementById(\"manifest-form\").submit();</script>\n\
</body>\n\
</html>"
    )
}

/// Renders the HTML error page returned if manifest code conversion fails.
pub fn render_manifest_error_html(app_name: &str, error_message: &str) -> String {
    let escaped_name = escape_html_attr(app_name);
    let escaped_msg = escape_html_attr(error_message);
    format!(
        "<!doctype html>\n\
<html lang=\"en\">\n\
<head><meta charset=\"utf-8\"><title>Fabrica Agent Registration Failed</title></head>\n\
<body style=\"font-family: -apple-system, BlinkMacSystemFont, sans-serif; padding: 2rem;\">\n\
  <h2>Failed to register <code>{escaped_name}</code></h2>\n\
  <p><code>{escaped_msg}</code></p>\n\
  <p>Return to your terminal for details.</p>\n\
</body>\n\
</html>"
    )
}

/// Computes the deterministic [`ProvisionPlan`] for `fabrica pool provision`.
pub fn build_provision_plan<F>(
    req: &ProvisionPlanRequest<'_>,
    existing_pool: &PoolFile,
    key_exists: F,
) -> Result<ProvisionPlan, PoolError>
where
    F: Fn(&str) -> bool,
{
    if req.readonly_only && req.skip_readonly {
        return Err(PoolError::ConflictingFlags(
            "cannot combine --readonly-only and --skip-readonly".to_string(),
        ));
    }
    if req.readonly_only && req.name.is_some() {
        return Err(PoolError::ConflictingFlags(
            "cannot combine --readonly-only and --name".to_string(),
        ));
    }

    validate_repo_slug(req.repo)?;
    let webhook = plan_webhook(req, existing_pool)?;
    let normalized_org = req.org.map(str::trim).filter(|o| !o.is_empty());
    let prefix = derive_prefix(req.repo, normalized_org, req.per_repo, req.prefix)?;

    let requested_agents = if req.readonly_only {
        Vec::new()
    } else {
        resolve_requested_agents(req.name, req.count)?
    };

    let agents = requested_agents
        .into_iter()
        .map(|entry| {
            let app_name = build_app_name(&prefix, &entry.slug);
            let existing = existing_pool
                .agents
                .get(&entry.slug)
                .filter(|rec| key_exists(&rec.key_file));
            let key_path = existing.map_or_else(
                || req.pool_dir.join(format!("{}.pem", entry.slug)),
                |rec| PathBuf::from(&rec.key_file),
            );
            ProvisionAppPlan {
                display_name: entry.name,
                slug_key: entry.slug,
                letter: Some(entry.letter),
                gender: Some(entry.gender),
                is_read_only: false,
                app_name,
                key_path,
                already_provisioned_app_id: existing.map(|rec| rec.app_id.clone()),
            }
        })
        .collect();

    let read_only_app = if req.skip_readonly {
        None
    } else {
        let app_name = build_app_name(&prefix, READ_ONLY_APP_SLUG_KEY);
        let existing = existing_pool
            .read_only_app
            .as_ref()
            .filter(|rec| key_exists(&rec.key_file));
        let key_path = existing.map_or_else(
            || req.pool_dir.join(format!("{READ_ONLY_APP_SLUG_KEY}.pem")),
            |rec| PathBuf::from(&rec.key_file),
        );
        Some(ProvisionAppPlan {
            display_name: "Read-only".to_string(),
            slug_key: READ_ONLY_APP_SLUG_KEY.to_string(),
            letter: None,
            gender: None,
            is_read_only: true,
            app_name,
            key_path,
            already_provisioned_app_id: existing.map(|rec| rec.app_id.clone()),
        })
    };

    let registration_host = normalized_org.map_or_else(
        || "personal account".to_string(),
        |org| format!("org '{org}'"),
    );

    Ok(ProvisionPlan {
        repo: req.repo.to_string(),
        org: normalized_org.map(ToString::to_string),
        prefix,
        pool_dir: req.pool_dir.to_path_buf(),
        pool_json_path: pool_json_path(req.pool_dir),
        registration_host,
        browser_identity_hint: describe_browser_identity(req.repo, normalized_org),
        agents,
        read_only_app,
        webhook,
    })
}

/// Render the grants a new pool App would request, using the live manifest defaults.
pub fn format_manifest_permissions(read_only: bool) -> String {
    let permissions = if read_only {
        read_only_app_permissions()
    } else {
        agent_app_permissions()
    };
    permissions
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Renders the human-readable `fabrica pool provision --dry-run` preview.
pub fn format_provision_dry_run(plan: &ProvisionPlan) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "[dry-run] Target repository: {}", plan.repo);
    let _ = writeln!(
        out,
        "[dry-run] Pool directory:    {}",
        plan.pool_dir.display()
    );
    let _ = writeln!(
        out,
        "[dry-run] Pool manifest:     {}",
        plan.pool_json_path.display()
    );
    let _ = writeln!(
        out,
        "[dry-run] Registration host: {}",
        plan.registration_host
    );
    let _ = writeln!(
        out,
        "[dry-run] Browser identity:  {}\n",
        plan.browser_identity_hint
    );

    for agent in &plan.agents {
        let status = agent.already_provisioned_app_id.as_ref().map_or_else(
            || "would register via GitHub App Manifest flow".to_string(),
            |app_id| format!("already provisioned (app_id={app_id})"),
        );
        let gender = agent.gender.as_deref().unwrap_or("custom");
        let _ = writeln!(
            out,
            "  - {} ({gender}): app='{}' key='{}' -> {status}",
            agent.display_name,
            agent.app_name,
            agent.key_path.display()
        );
    }

    if let Some(ro) = &plan.read_only_app {
        let status = ro.already_provisioned_app_id.as_ref().map_or_else(
            || "would register via GitHub App Manifest flow".to_string(),
            |app_id| format!("already provisioned (app_id={app_id})"),
        );
        let _ = writeln!(
            out,
            "  - Read-only (shared): app='{}' key='{}' -> {status}",
            ro.app_name,
            ro.key_path.display()
        );
    }

    if !plan.agents.is_empty() {
        let _ = writeln!(
            out,
            "\n[dry-run] Agent write permissions:     {}",
            format_manifest_permissions(false)
        );
    }
    if plan.read_only_app.is_some() {
        if plan.agents.is_empty() {
            out.push('\n');
        }
        let _ = writeln!(
            out,
            "[dry-run] Read-only App permissions:   {}",
            format_manifest_permissions(true)
        );
        if plan.webhook.is_some() {
            let _ = writeln!(
                out,
                "[dry-run] Read-only App webhook: HTTPS; events: {}",
                WEBHOOK_EVENTS.join(", ")
            );
        }
    }
    out
}

/// Renders the human-readable `fabrica pool status` report.
pub fn format_pool_status_text(report: &PoolStatusReport) -> String {
    let mut out = String::new();
    if report.agents.is_empty() && report.read_only_app.is_none() {
        let _ = writeln!(out, "No provisioned agents found in {}.", report.pool_dir);
        let _ = writeln!(
            out,
            "Run 'fabrica pool provision --count 3 --repo {}' to create a pool.",
            report.repo
        );
        return out;
    }

    let _ = writeln!(
        out,
        "Agent pool status for {} ({}):\n",
        report.repo, report.pool_dir
    );
    for agent in report.agents.iter().chain(&report.read_only_app) {
        let mark = if !agent.ok {
            "FAIL"
        } else if agent.statuses_read == Some(false)
            || agent.checks_write == Some(false)
            || agent.administration_write == Some(true)
        {
            "WARN"
        } else {
            "PASS"
        };
        let _ = writeln!(
            out,
            "  [{mark}] {} (@{}, app_id={}): {}",
            agent.name, agent.bot_login, agent.app_id, agent.detail
        );
    }
    if report.read_only_app.is_none() {
        out.push_str(
            "  [INFO] Read-only context App: not configured (run 'fabrica pool provision --readonly-only' to enable live read-only gh inside Copilot stages)\n",
        );
    }
    if let Some(telemetry) = &report.telemetry {
        let url_label = telemetry.api_url.as_deref().unwrap_or("<unset>");
        let token_label = if telemetry.ingest_token_configured {
            "configured"
        } else {
            "not configured"
        };
        let _ = writeln!(
            out,
            "  [INFO] Telemetry API: {url_label} (ingest token: {token_label})"
        );
    }
    out
}

/// Validates a `FABRICA_TELEMETRY_API_URL` value (`http://` or `https://` with host,
/// no embedded credentials, query string, or fragment).
pub fn validate_telemetry_api_url(raw: &str) -> Result<String, PoolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PoolError::InvalidTelemetryApiUrl(
            "URL must not be empty".to_string(),
        ));
    }

    let parsed = url::Url::parse(trimmed)
        .map_err(|err| PoolError::InvalidTelemetryApiUrl(format!("malformed URL ({err})")))?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(PoolError::InvalidTelemetryApiUrl(format!(
            "unsupported scheme '{}' (expected http:// or https://)",
            parsed.scheme()
        )));
    }

    if parsed.host_str().is_none() {
        return Err(PoolError::InvalidTelemetryApiUrl(
            "URL must include a host".to_string(),
        ));
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(PoolError::InvalidTelemetryApiUrl(
            "URL must not contain embedded credentials".to_string(),
        ));
    }

    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(PoolError::InvalidTelemetryApiUrl(
            "URL must not contain a query string or fragment".to_string(),
        ));
    }

    Ok(trimmed.to_string())
}

/// Validates a `FABRICA_TELEMETRY_INGEST_TOKEN` value (non-empty and free of ASCII control characters).
pub fn validate_telemetry_ingest_token(raw: &str) -> Result<String, PoolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PoolError::InvalidTelemetryIngestToken(
            "token must not be empty".to_string(),
        ));
    }
    if trimmed.chars().any(|ch| ch.is_ascii_control()) {
        return Err(PoolError::InvalidTelemetryIngestToken(
            "token must not contain control characters or newlines".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

fn first_non_empty_trimmed(candidates: [Option<&str>; 3]) -> Option<&str> {
    candidates
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|v| !v.is_empty())
}

/// Resolves optional telemetry shipping settings for `fabrica pool env` with precedence:
/// CLI flags > operator environment (`FABRICA_TELEMETRY_*`) > `pool.json` `telemetry` section.
///
/// Returns `Ok(None)` when `no_telemetry` is true or when no telemetry setting is configured.
pub fn resolve_pool_telemetry_env(
    cli_api_url: Option<&str>,
    cli_ingest_token: Option<&str>,
    env_api_url: Option<&str>,
    env_ingest_token: Option<&str>,
    pool_telemetry: Option<&PoolTelemetryConfig>,
    no_telemetry: bool,
) -> Result<Option<PoolTelemetryEnv>, PoolError> {
    if no_telemetry {
        return Ok(None);
    }

    let raw_api_url = first_non_empty_trimmed([
        cli_api_url,
        env_api_url,
        pool_telemetry.and_then(|t| t.api_url.as_deref()),
    ]);
    let raw_ingest_token = first_non_empty_trimmed([
        cli_ingest_token,
        env_ingest_token,
        pool_telemetry.and_then(|t| t.ingest_token.as_deref()),
    ]);

    let api_url = raw_api_url.map(validate_telemetry_api_url).transpose()?;
    let ingest_token = raw_ingest_token
        .map(validate_telemetry_ingest_token)
        .transpose()?;

    let resolved = PoolTelemetryEnv {
        api_url,
        ingest_token,
    };
    if resolved.is_empty() {
        Ok(None)
    } else {
        Ok(Some(resolved))
    }
}

/// Quote a literal as a single POSIX shell word, including embedded apostrophes.
pub fn shell_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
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

/// Returns the deterministic, normalized, deduplicated write-agent GitHub logins recorded in
/// `pool.json` for `FABRICA_TRUSTED_AGENT_LOGINS` (ADR 0016). Excludes `read_only_app`.
pub fn pool_trusted_agent_logins(pool: &PoolFile) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(pool.agents.len());
    for record in pool.agents.values() {
        let raw = record.bot_login.trim();
        let fallback;
        let candidate = if raw.is_empty() {
            let slug = record.app_slug.trim();
            if slug.is_empty() {
                continue;
            }
            fallback = format!("{slug}[bot]");
            fallback.as_str()
        } else {
            raw
        };
        let normalized = candidate
            .strip_prefix('@')
            .unwrap_or(candidate)
            .to_ascii_lowercase();
        if !normalized.is_empty() && seen.insert(normalized.clone()) {
            out.push(normalized);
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
    telemetry: Option<&PoolTelemetryEnv>,
) -> Result<String, PoolError> {
    validate_repo_slug(repo)?;
    let ro = if read_only_available {
        pool.read_only_app.as_ref()
    } else {
        None
    };

    let trusted_logins = pool_trusted_agent_logins(pool);
    let trusted_logins_csv = (!trusted_logins.is_empty()).then(|| trusted_logins.join(","));

    let telemetry_api_url = telemetry
        .and_then(|t| t.api_url.as_deref())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(validate_telemetry_api_url)
        .transpose()?;
    let telemetry_ingest_token = telemetry
        .and_then(|t| t.ingest_token.as_deref())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(validate_telemetry_ingest_token)
        .transpose()?;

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
                if let Some(logins) = &trusted_logins_csv {
                    let _ = writeln!(out, "FABRICA_TRUSTED_AGENT_LOGINS={logins}");
                }
                if let Some(url) = &telemetry_api_url {
                    let _ = writeln!(out, "FABRICA_TELEMETRY_API_URL={url}");
                }
                if let Some(token) = &telemetry_ingest_token {
                    let _ = writeln!(out, "FABRICA_TELEMETRY_INGEST_TOKEN={token}");
                }
            }
            PoolEnvFormat::Shell => {
                let _ = writeln!(out, "export FABRICA_REPO={}", shell_quote(repo));
                let _ = writeln!(
                    out,
                    "export FABRICA_AGENT_APP_ID={}",
                    shell_quote(&record.app_id)
                );
                let _ = writeln!(
                    out,
                    "export FABRICA_AGENT_APP_KEY_FILE={}",
                    shell_quote(&record.key_file)
                );
                if let Some(ro_record) = ro {
                    let _ = writeln!(
                        out,
                        "export FABRICA_GITHUB_READ_APP_ID={}",
                        shell_quote(&ro_record.app_id)
                    );
                    let _ = writeln!(
                        out,
                        "export FABRICA_GITHUB_READ_APP_KEY_FILE={}",
                        shell_quote(&ro_record.key_file)
                    );
                }
                if let Some(logins) = &trusted_logins_csv {
                    let _ = writeln!(
                        out,
                        "export FABRICA_TRUSTED_AGENT_LOGINS={}",
                        shell_quote(logins)
                    );
                }
                if let Some(url) = &telemetry_api_url {
                    let _ = writeln!(out, "export FABRICA_TELEMETRY_API_URL={}", shell_quote(url));
                }
                if let Some(token) = &telemetry_ingest_token {
                    let _ = writeln!(
                        out,
                        "export FABRICA_TELEMETRY_INGEST_TOKEN={}",
                        shell_quote(token)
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
            if let Some(logins) = &trusted_logins_csv {
                let _ = writeln!(out, "FABRICA_TRUSTED_AGENT_LOGINS={logins}");
            }
            if let Some(url) = &telemetry_api_url {
                let _ = writeln!(out, "FABRICA_TELEMETRY_API_URL={url}");
            }
            if let Some(token) = &telemetry_ingest_token {
                let _ = writeln!(out, "FABRICA_TELEMETRY_INGEST_TOKEN={token}");
            }
            for record in pool.agents.values() {
                let upper = env_var_segment(&record.slug_key);
                let _ = writeln!(out, "FABRICA_{upper}_APP_ID={}", record.app_id);
                let _ = writeln!(out, "FABRICA_{upper}_APP_KEY_PATH={}", record.key_file);
            }
        }
        PoolEnvFormat::Shell => {
            let mut prefix = String::new();
            if let Some(ro_record) = ro {
                let _ = write!(
                    prefix,
                    "FABRICA_GITHUB_READ_APP_ID={} FABRICA_GITHUB_READ_APP_KEY_FILE={} ",
                    shell_quote(&ro_record.app_id),
                    shell_quote(&ro_record.key_file)
                );
            }
            if let Some(logins) = &trusted_logins_csv {
                let _ = write!(
                    prefix,
                    "FABRICA_TRUSTED_AGENT_LOGINS={} ",
                    shell_quote(logins)
                );
            }
            if let Some(url) = &telemetry_api_url {
                let _ = write!(prefix, "FABRICA_TELEMETRY_API_URL={} ", shell_quote(url));
            }
            if let Some(token) = &telemetry_ingest_token {
                let _ = write!(
                    prefix,
                    "FABRICA_TELEMETRY_INGEST_TOKEN={} ",
                    shell_quote(token)
                );
            }
            for record in pool.agents.values() {
                let _ = writeln!(
                    out,
                    "{prefix}FABRICA_AGENT_APP_ID={} FABRICA_AGENT_APP_KEY_FILE={} fabrica doctor",
                    shell_quote(&record.app_id),
                    shell_quote(&record.key_file)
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
    fn pool_status_warns_for_administration_write_unless_verification_failed() {
        let mut report: PoolStatusReport = serde_json::from_value(serde_json::json!({
            "repo": "acme/demo",
            "pool_dir": "pool",
            "ok": true,
            "agents": [{
                "name": "Alejandro",
                "slug": "alejandro",
                "app_id": "20001",
                "bot_login": "acme-agent-alejandro[bot]",
                "statuses_read": true,
                "checks_write": true,
                "administration_write": true,
                "ok": true,
                "detail": "installed"
            }]
        }))
        .unwrap();

        assert!(format_pool_status_text(&report).contains("  [WARN] Alejandro"));
        assert_eq!(
            serde_json::to_value(&report).unwrap()["agents"][0]["administration_write"],
            true
        );

        report.agents[0].ok = false;
        report.ok = false;
        assert!(format_pool_status_text(&report).contains("  [FAIL] Alejandro"));
    }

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
        assert!(!write.hook_attributes.active);
        assert_eq!(write.default_events, Vec::<String>::new());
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
        assert_eq!(write.default_permissions["statuses"], "read");
        assert_eq!(write.default_permissions["checks"], "write");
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
        assert!(!ro.hook_attributes.active);
        assert_eq!(ro.default_events, Vec::<String>::new());
        assert_eq!(ro.default_permissions.len(), 7);
        assert_eq!(ro.default_permissions["statuses"], "read");
        crate::diagnostics::validate_read_only_app_permissions(&ro.default_permissions).unwrap();
        let reference: serde_json::Value = serde_json::from_str(include_str!(
            "../../../deploy/github-app-manifest.readonly.json"
        ))
        .unwrap();
        assert_eq!(
            reference["default_permissions"],
            serde_json::json!(ro.default_permissions)
        );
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
            None,
        )
        .unwrap();
        assert!(single_shell.contains("export FABRICA_REPO='acme/demo'\n"));
        assert!(single_shell.contains("export FABRICA_AGENT_APP_ID='20001'\n"));
        assert!(single_shell.contains("export FABRICA_AGENT_APP_KEY_FILE='/keys/alejandro.pem'\n"));
        assert!(single_shell.contains("export FABRICA_GITHUB_READ_APP_ID='10001'\n"));
        assert!(
            single_shell.contains("export FABRICA_GITHUB_READ_APP_KEY_FILE='/keys/readonly.pem'\n")
        );
        assert!(
            single_shell
                .contains("export FABRICA_TRUSTED_AGENT_LOGINS='acme-agent-alejandro[bot]'\n")
        );
        assert!(!single_shell.contains("FABRICA_TELEMETRY_"));
        assert!(single_shell.ends_with("unset GH_TOKEN\n"));

        let single_dotenv = format_pool_env(
            &pool,
            "acme/demo",
            Some("alejandro"),
            PoolEnvFormat::Dotenv,
            false,
            None,
        )
        .unwrap();
        assert_eq!(
            single_dotenv,
            "FABRICA_REPO=acme/demo\nFABRICA_AGENT_APP_ID=20001\nFABRICA_AGENT_APP_KEY_FILE=/keys/alejandro.pem\nFABRICA_TRUSTED_AGENT_LOGINS=acme-agent-alejandro[bot]\n"
        );

        let full_dotenv =
            format_pool_env(&pool, "acme/demo", None, PoolEnvFormat::Dotenv, true, None).unwrap();
        assert!(full_dotenv.contains("FABRICA_REPO=acme/demo\n"));
        assert!(full_dotenv.contains("FABRICA_GITHUB_READ_APP_ID=10001\n"));
        assert!(full_dotenv.contains("FABRICA_RO_APP_KEY_PATH=/keys/readonly.pem\n"));
        assert!(full_dotenv.contains("FABRICA_TRUSTED_AGENT_LOGINS=acme-agent-alejandro[bot]\n"));
        assert!(!full_dotenv.contains("FABRICA_TELEMETRY_"));
        assert!(full_dotenv.contains("FABRICA_ALEJANDRO_APP_ID=20001\n"));
        assert!(full_dotenv.contains("FABRICA_ALEJANDRO_APP_KEY_PATH=/keys/alejandro.pem\n"));

        let full_shell =
            format_pool_env(&pool, "acme/demo", None, PoolEnvFormat::Shell, true, None).unwrap();
        assert!(full_shell.contains("FABRICA_GITHUB_READ_APP_ID='10001'"));
        assert!(full_shell.contains("FABRICA_GITHUB_READ_APP_KEY_FILE='/keys/readonly.pem'"));
        assert!(full_shell.contains("FABRICA_TRUSTED_AGENT_LOGINS='acme-agent-alejandro[bot]'"));
        assert!(!full_shell.contains("FABRICA_TELEMETRY_"));
        assert!(full_shell.contains("FABRICA_AGENT_APP_ID='20001'"));
        assert!(full_shell.contains("FABRICA_AGENT_APP_KEY_FILE='/keys/alejandro.pem'"));
        assert!(full_shell.contains("fabrica doctor\n"));
    }

    #[test]
    fn pool_env_emits_all_write_agent_logins_normalized_and_excludes_readonly_app() {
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
            "carlos".to_string(),
            PoolAppRecord {
                letter: Some("C".to_string()),
                display_name: "Carlos".to_string(),
                slug_key: "carlos".to_string(),
                gender: Some("M".to_string()),
                app_id: "20003".to_string(),
                app_slug: "acme-agent-carlos".to_string(),
                app_name: "acme-agent-carlos".to_string(),
                bot_login: String::new(), // Falls back to `<app_slug>[bot]`
                key_file: "/keys/carlos.pem".to_string(),
                html_url: String::new(),
                created_at: String::new(),
            },
        );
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
                bot_login: "Acme-Agent-Alejandro[BOT]".to_string(),
                key_file: "/keys/alejandro.pem".to_string(),
                html_url: String::new(),
                created_at: String::new(),
            },
        );
        pool.agents.insert(
            "beatriz".to_string(),
            PoolAppRecord {
                letter: Some("B".to_string()),
                display_name: "Beatriz".to_string(),
                slug_key: "beatriz".to_string(),
                gender: Some("F".to_string()),
                app_id: "20002".to_string(),
                app_slug: "acme-agent-beatriz".to_string(),
                app_name: "acme-agent-beatriz".to_string(),
                bot_login: "acme-agent-beatriz[bot]".to_string(),
                key_file: "/keys/beatriz.pem".to_string(),
                html_url: String::new(),
                created_at: String::new(),
            },
        );

        let expected = "acme-agent-alejandro[bot],acme-agent-beatriz[bot],acme-agent-carlos[bot]";
        assert_eq!(
            pool_trusted_agent_logins(&pool),
            vec![
                "acme-agent-alejandro[bot]",
                "acme-agent-beatriz[bot]",
                "acme-agent-carlos[bot]",
            ]
        );

        let single_shell = format_pool_env(
            &pool,
            "acme/demo",
            Some("alejandro"),
            PoolEnvFormat::Shell,
            true,
            None,
        )
        .unwrap();
        assert!(single_shell.contains(&format!(
            "export FABRICA_TRUSTED_AGENT_LOGINS='{expected}'\n"
        )));
        assert!(!single_shell.contains("acme-agent-readonly[bot]"));

        let single_dotenv = format_pool_env(
            &pool,
            "acme/demo",
            Some("beatriz"),
            PoolEnvFormat::Dotenv,
            true,
            None,
        )
        .unwrap();
        assert!(single_dotenv.contains(&format!("FABRICA_TRUSTED_AGENT_LOGINS={expected}\n")));
        assert!(!single_dotenv.contains("acme-agent-readonly[bot]"));

        let full_dotenv =
            format_pool_env(&pool, "acme/demo", None, PoolEnvFormat::Dotenv, true, None).unwrap();
        assert!(full_dotenv.contains(&format!("FABRICA_TRUSTED_AGENT_LOGINS={expected}\n")));
        assert!(!full_dotenv.contains("acme-agent-readonly[bot]"));

        let full_shell =
            format_pool_env(&pool, "acme/demo", None, PoolEnvFormat::Shell, true, None).unwrap();
        for line in full_shell.lines() {
            assert!(
                line.contains(&format!("FABRICA_TRUSTED_AGENT_LOGINS='{expected}' ")),
                "missing trusted logins on line: {line}"
            );
            assert!(!line.contains("acme-agent-readonly[bot]"));
        }
    }

    #[test]
    fn telemetry_validation_resolution_redaction_and_env_formatting() {
        assert_eq!(
            validate_telemetry_api_url(" http://127.0.0.1:8080 ").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            validate_telemetry_api_url("https://telemetry.internal.example").unwrap(),
            "https://telemetry.internal.example"
        );
        assert!(validate_telemetry_api_url("ftp://127.0.0.1:8080").is_err());
        assert!(validate_telemetry_api_url("http://user:pass@127.0.0.1:8080").is_err());
        assert!(validate_telemetry_api_url("http://127.0.0.1:8080?x=1").is_err());
        assert!(validate_telemetry_api_url("http://127.0.0.1:8080#frag").is_err());

        assert_eq!(
            validate_telemetry_ingest_token(" tok-123 ").unwrap(),
            "tok-123"
        );
        assert!(validate_telemetry_ingest_token("   ").is_err());
        assert!(validate_telemetry_ingest_token("tok\ninjected").is_err());

        let pool_cfg = PoolTelemetryConfig {
            api_url: Some("http://127.0.0.1:8080".to_string()),
            ingest_token: Some("pool-secret-token".to_string()),
        };
        assert!(!format!("{pool_cfg:?}").contains("pool-secret-token"));
        assert!(format!("{pool_cfg:?}").contains("[REDACTED]"));

        let status = pool_cfg.to_status().expect("status present");
        assert_eq!(status.api_url.as_deref(), Some("http://127.0.0.1:8080"));
        assert!(status.ingest_token_configured);

        let resolved_pool =
            resolve_pool_telemetry_env(None, None, None, None, Some(&pool_cfg), false)
                .unwrap()
                .expect("telemetry resolved from pool");
        assert_eq!(
            resolved_pool.api_url.as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(
            resolved_pool.ingest_token.as_deref(),
            Some("pool-secret-token")
        );
        assert!(!format!("{resolved_pool:?}").contains("pool-secret-token"));

        let resolved_env_override = resolve_pool_telemetry_env(
            None,
            None,
            Some("http://127.0.0.1:9090"),
            Some("env-token"),
            Some(&pool_cfg),
            false,
        )
        .unwrap()
        .expect("telemetry resolved from env");
        assert_eq!(
            resolved_env_override.api_url.as_deref(),
            Some("http://127.0.0.1:9090")
        );
        assert_eq!(
            resolved_env_override.ingest_token.as_deref(),
            Some("env-token")
        );

        let resolved_cli_override = resolve_pool_telemetry_env(
            Some("https://telemetry.example.com"),
            Some("cli-token"),
            Some("http://127.0.0.1:9090"),
            Some("env-token"),
            Some(&pool_cfg),
            false,
        )
        .unwrap()
        .expect("telemetry resolved from cli");
        assert_eq!(
            resolved_cli_override.api_url.as_deref(),
            Some("https://telemetry.example.com")
        );
        assert_eq!(
            resolved_cli_override.ingest_token.as_deref(),
            Some("cli-token")
        );

        assert_eq!(
            resolve_pool_telemetry_env(
                Some("https://telemetry.example.com"),
                Some("cli-token"),
                Some("http://127.0.0.1:9090"),
                Some("env-token"),
                Some(&pool_cfg),
                true,
            )
            .unwrap(),
            None
        );

        let mut pool = PoolFile::empty("acme/demo");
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
        let telemetry = PoolTelemetryEnv {
            api_url: Some("http://127.0.0.1:8080".to_string()),
            ingest_token: Some("tok'with$meta".to_string()),
        };

        let single_shell = format_pool_env(
            &pool,
            "acme/demo",
            Some("alejandro"),
            PoolEnvFormat::Shell,
            false,
            Some(&telemetry),
        )
        .unwrap();
        assert!(
            single_shell.contains("export FABRICA_TELEMETRY_API_URL='http://127.0.0.1:8080'\n")
        );
        assert!(
            single_shell.contains("export FABRICA_TELEMETRY_INGEST_TOKEN='tok'\\''with$meta'\n")
        );
        assert!(single_shell.ends_with("unset GH_TOKEN\n"));

        let single_dotenv = format_pool_env(
            &pool,
            "acme/demo",
            Some("alejandro"),
            PoolEnvFormat::Dotenv,
            false,
            Some(&telemetry),
        )
        .unwrap();
        assert!(single_dotenv.contains("FABRICA_TELEMETRY_API_URL=http://127.0.0.1:8080\n"));
        assert!(single_dotenv.contains("FABRICA_TELEMETRY_INGEST_TOKEN=tok'with$meta\n"));

        let full_dotenv = format_pool_env(
            &pool,
            "acme/demo",
            None,
            PoolEnvFormat::Dotenv,
            false,
            Some(&telemetry),
        )
        .unwrap();
        assert!(full_dotenv.contains("FABRICA_TELEMETRY_API_URL=http://127.0.0.1:8080\n"));
        assert!(full_dotenv.contains("FABRICA_TELEMETRY_INGEST_TOKEN=tok'with$meta\n"));

        let full_shell = format_pool_env(
            &pool,
            "acme/demo",
            None,
            PoolEnvFormat::Shell,
            false,
            Some(&telemetry),
        )
        .unwrap();
        assert!(full_shell.contains(
            "FABRICA_TELEMETRY_API_URL='http://127.0.0.1:8080' FABRICA_TELEMETRY_INGEST_TOKEN='tok'\\''with$meta' FABRICA_AGENT_APP_ID='20001'"
        ));
    }

    #[test]
    fn shell_quote_handles_metacharacters_single_quotes_and_empty_string() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("'"), "''\\'''");
        assert_eq!(
            shell_quote("a $VAR $(cmd) `cmd` \"q\" \\b\nline2"),
            "'a $VAR $(cmd) `cmd` \"q\" \\b\nline2'"
        );
    }

    #[test]
    fn builds_manifest_urls_and_escaped_auto_submit_html() {
        let personal_url =
            manifest_creation_action_url(DEFAULT_GITHUB_WEB_BASE_URL, None, "abc123");
        assert_eq!(
            personal_url,
            "https://github.com/settings/apps/new?state=abc123"
        );

        let org_url =
            manifest_creation_action_url(DEFAULT_GITHUB_WEB_BASE_URL, Some("my-org"), "xyz789");
        assert_eq!(
            org_url,
            "https://github.com/organizations/my-org/settings/apps/new?state=xyz789"
        );

        let install_url = app_installation_url(DEFAULT_GITHUB_WEB_BASE_URL, "acme-agent-alejandro");
        assert_eq!(
            install_url,
            "https://github.com/apps/acme-agent-alejandro/installations/new"
        );

        let manifest = build_agent_app_manifest(
            "acme-agent-alejandro",
            "acme/demo",
            "http://127.0.0.1:4321/callback",
        );
        let html = render_manifest_start_html("acme-agent-alejandro", &org_url, &manifest);
        assert!(html.contains(
            "action=\"https://github.com/organizations/my-org/settings/apps/new?state=xyz789\""
        ));
        assert!(html.contains("name=\"manifest\""));
        assert!(html.contains("&quot;contents&quot;:&quot;write&quot;"));
        assert!(html.contains("document.getElementById(\"manifest-form\").submit()"));
    }

    #[test]
    fn builds_provision_plan_and_dry_run_output_and_rejects_flag_conflicts() {
        let mut pool = PoolFile::empty("acme/demo");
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

        let plan = build_provision_plan(
            &ProvisionPlanRequest {
                repo: "acme/demo",
                org: Some("acme-org"),
                per_repo: false,
                prefix: None,
                pool_dir: Path::new("/keys"),
                count: Some(2),
                name: None,
                readonly_only: false,
                skip_readonly: false,
                webhook_url: None,
                webhook_secret_file: None,
            },
            &pool,
            |p| p == "/keys/alejandro.pem",
        )
        .unwrap();

        assert_eq!(plan.registration_host, "org 'acme-org'");
        assert_eq!(plan.agents.len(), 2);
        assert_eq!(
            plan.agents[0].already_provisioned_app_id.as_deref(),
            Some("20001")
        );
        assert_eq!(plan.agents[1].already_provisioned_app_id, None);
        assert!(plan.read_only_app.is_some());

        let preview = format_provision_dry_run(&plan);
        assert!(preview.contains("[dry-run] Target repository: acme/demo"));
        assert!(preview.contains("[dry-run] Registration host: org 'acme-org'"));
        assert!(preview.contains("already provisioned (app_id=20001)"));
        assert!(preview.contains("would register via GitHub App Manifest flow"));
        assert!(preview.contains("Agent write permissions:"));
        assert!(preview.contains("Read-only App permissions:"));

        let conflict = build_provision_plan(
            &ProvisionPlanRequest {
                repo: "acme/demo",
                org: None,
                per_repo: false,
                prefix: None,
                pool_dir: Path::new("/keys"),
                count: None,
                name: None,
                readonly_only: true,
                skip_readonly: true,
                webhook_url: None,
                webhook_secret_file: None,
            },
            &pool,
            |_| false,
        );
        assert!(matches!(conflict, Err(PoolError::ConflictingFlags(_))));
    }

    #[test]
    fn webhook_plan_only_changes_the_read_only_hook_and_events() {
        let repo = "acme/demo";
        let callback = "http://127.0.0.1:4321/callback";
        let url = "https://receiver.example/hook";
        let req = ProvisionPlanRequest {
            repo,
            org: None,
            per_repo: false,
            prefix: None,
            pool_dir: Path::new("/keys"),
            count: Some(1),
            name: None,
            readonly_only: false,
            skip_readonly: false,
            webhook_url: Some(url),
            webhook_secret_file: Some(Path::new("/keys/hook.key")),
        };
        let plan = build_provision_plan(&req, &PoolFile::empty(repo), |_| false).unwrap();
        let mut expected = build_read_only_app_manifest("readonly", repo, callback);
        expected.hook_attributes.active = true;
        expected.hook_attributes.url = url.to_owned();
        expected.default_events = [
            "issues",
            "issue_comment",
            "pull_request",
            "pull_request_review",
            "check_run",
            "check_suite",
            "workflow_run",
        ]
        .map(str::to_owned)
        .into();
        assert_eq!(
            plan.read_only_manifest("readonly", repo, callback),
            expected
        );
        assert!(!format_provision_dry_run(&plan).contains("hook.key"));
    }

    #[test]
    fn provision_dry_run_matches_manifest_permissions_for_planned_roles() {
        let repo = "acme/demo";
        let callback = "http://127.0.0.1:4321/callback";
        let agent = build_agent_app_manifest("acme-agent-alejandro", repo, callback);
        let read_only = build_read_only_app_manifest("acme-agent-readonly", repo, callback);
        let write_line = ("[dry-run] Agent write", &agent.default_permissions);
        let read_line = ("[dry-run] Read-only App", &read_only.default_permissions);

        for (readonly_only, skip_readonly, expected) in [
            (false, true, vec![write_line]),
            (true, false, vec![read_line]),
            (false, false, vec![write_line, read_line]),
        ] {
            let plan = build_provision_plan(
                &ProvisionPlanRequest {
                    repo,
                    org: None,
                    per_repo: false,
                    prefix: None,
                    pool_dir: Path::new("/keys"),
                    count: Some(2),
                    name: None,
                    readonly_only,
                    skip_readonly,
                    webhook_url: None,
                    webhook_secret_file: None,
                },
                &PoolFile::empty(repo),
                |_| false,
            )
            .unwrap();
            let preview = format_provision_dry_run(&plan);
            let mut lines = preview
                .lines()
                .filter_map(|line| line.split_once(" permissions:"));
            for (role, permissions) in expected {
                let (label, summary) = lines.next().expect("missing permission summary");
                assert_eq!(label, role);
                let mut pairs = summary
                    .trim()
                    .split(", ")
                    .map(|pair| pair.split_once('=').unwrap());
                for (key, value) in permissions {
                    assert_eq!(pairs.next(), Some((key.as_str(), value.as_str())));
                }
                assert_eq!(pairs.next(), None);
            }
            assert_eq!(lines.next(), None);
        }
    }

    #[test]
    fn validates_github_api_base_url_scheme_loopback_and_credentials() {
        for valid in [
            "https://api.github.com",
            "https://github.enterprise.example/api/v3",
            "https://127.0.0.1:8443/api/v3",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
            "http://localhost:8080",
            "http://LOCALHOST:3000/api/v3",
            "  https://api.github.com  ",
        ] {
            let normalized = validate_github_api_base_url(valid)
                .unwrap_or_else(|e| panic!("expected '{valid}' to be valid, got: {e}"));
            assert_eq!(normalized, valid.trim());
        }

        for invalid in [
            "",
            "   ",
            "not-a-url",
            "http://api.github.com",
            "http://example.com:8080",
            "http://127.0.0.2:8080",
            "http://0.0.0.0:8080",
            "http://localhost.evil.com:8080",
            "ftp://api.github.com",
            "file:///etc/passwd",
            "https://api.github.com?foo=bar",
            "https://api.github.com#frag",
        ] {
            let err = validate_github_api_base_url(invalid)
                .expect_err(&format!("expected '{invalid}' to be rejected"));
            assert!(
                matches!(err, PoolError::InvalidGitHubApiBaseUrl(_)),
                "unexpected error variant for '{invalid}': {err}"
            );
        }

        for cred_url in [
            "https://alice:supersecret@api.github.com",
            "https://alice@api.github.com",
            "https://:supersecret@api.github.com",
            "http://alice:supersecret@127.0.0.1:8080",
        ] {
            let err = validate_github_api_base_url(cred_url)
                .expect_err(&format!("expected '{cred_url}' to be rejected"));
            let msg = err.to_string();
            assert!(
                msg.contains("embedded credentials"),
                "expected embedded credentials message for '{cred_url}', got: {msg}"
            );
            assert!(
                !msg.contains("supersecret") && !msg.contains("alice"),
                "error message must not echo embedded credentials: {msg}"
            );
        }
    }
}
