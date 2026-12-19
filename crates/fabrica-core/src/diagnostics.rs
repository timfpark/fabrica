use crate::config::FabricaConfig;
use regex::Regex;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

pub const MIN_GIT_VERSION: (u64, u64, u64) = (2, 38, 0);
pub const MIN_GH_VERSION: (u64, u64, u64) = (2, 50, 0);
pub const MIN_COPILOT_VERSION: (u64, u64, u64) = (1, 0, 0);

pub const REQUIRED_COPILOT_FLAGS: &[&str] = &[
    "--output-format",
    "--usage-output-file",
    "--disable-builtin-mcps",
    "--add-dir",
    "--no-custom-instructions",
    "--allow-tool",
    "--deny-tool",
    "--secret-env-vars",
    "--sync-session",
];

pub const COPILOT_SANDBOX_FLAG: &str = "--sandbox";
pub const COPILOT_REASONING_EFFORT_FLAG: &str = "--reasoning-effort";
pub const COPILOT_CONTEXT_FLAG: &str = "--context";

/// Allowed read-only GitHub App repository permissions per ADRs 0003, 0005 and 0020.
pub const ALLOWED_READ_ONLY_APP_PERMISSIONS: &[&str] = &[
    "metadata",
    "contents",
    "issues",
    "pull_requests",
    "actions",
    "checks",
    "statuses",
];

/// Required write permissions for a per-agent GitHub App installation per ADR 0006.
pub const REQUIRED_AGENT_APP_WRITE_PERMISSIONS: &[&str] =
    &["contents", "issues", "pull_requests", "actions"];

/// Returns `true` if `login` is a GitHub App bot identity (`<slug>[bot]`).
pub fn is_bot_login(login: &str) -> bool {
    login.trim().to_ascii_lowercase().ends_with("[bot]")
}

static SEMVER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d+)\.(\d+)(?:\.(\d+))?").expect("valid regex"));

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VersionParseError {
    #[error("could not parse {tool} version from output: {output}")]
    Unrecognized { tool: &'static str, output: String },
}

pub fn parse_tool_version(tool: &'static str, output: &str) -> Result<Version, VersionParseError> {
    let caps = SEMVER_RE
        .captures(output)
        .ok_or_else(|| VersionParseError::Unrecognized {
            tool,
            output: output.trim().to_string(),
        })?;
    let major: u64 = caps[1]
        .parse()
        .map_err(|_| VersionParseError::Unrecognized {
            tool,
            output: output.trim().to_string(),
        })?;
    let minor: u64 = caps[2]
        .parse()
        .map_err(|_| VersionParseError::Unrecognized {
            tool,
            output: output.trim().to_string(),
        })?;
    let patch: u64 = caps
        .get(3)
        .map(|m| m.as_str().parse::<u64>())
        .transpose()
        .map_err(|_| VersionParseError::Unrecognized {
            tool,
            output: output.trim().to_string(),
        })?
        .unwrap_or(0);
    Ok(Version::new(major, minor, patch))
}

pub fn min_version(tuple: (u64, u64, u64)) -> Version {
    Version::new(tuple.0, tuple.1, tuple.2)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopilotProbeResult {
    pub required_flags: Vec<String>,
    pub missing_flags: Vec<String>,
}

impl CopilotProbeResult {
    pub fn is_ok(&self) -> bool {
        self.missing_flags.is_empty()
    }
}

/// Optional `copilot --help` flags to verify based on resolved [`FabricaConfig`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CopilotProbeOptions {
    pub sandbox: bool,
    pub reasoning_effort: bool,
    pub context_tier: bool,
}

impl CopilotProbeOptions {
    pub fn from_config(config: &FabricaConfig) -> Self {
        Self {
            sandbox: config.copilot.sandbox,
            reasoning_effort: config.reasoning_effort.has_any_configured(),
            context_tier: config.context_tier.has_any_configured(),
        }
    }
}

/// Probes `copilot --help` output to confirm every required non-interactive flag is present.
pub fn probe_copilot_help(help_output: &str, options: CopilotProbeOptions) -> CopilotProbeResult {
    let mut required: Vec<String> = REQUIRED_COPILOT_FLAGS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    if options.sandbox {
        required.push(COPILOT_SANDBOX_FLAG.to_string());
    }
    if options.reasoning_effort {
        required.push(COPILOT_REASONING_EFFORT_FLAG.to_string());
    }
    if options.context_tier {
        required.push(COPILOT_CONTEXT_FLAG.to_string());
    }

    let missing_flags = required
        .iter()
        .filter(|flag| !help_contains_flag(help_output, flag))
        .cloned()
        .collect();

    CopilotProbeResult {
        required_flags: required,
        missing_flags,
    }
}

fn help_contains_flag(help_output: &str, flag: &str) -> bool {
    help_output.lines().any(|line| {
        let mut search_from = 0;
        while let Some(rel_idx) = line[search_from..].find(flag) {
            let start = search_from + rel_idx;
            let end = start + flag.len();
            let before_ok = start == 0
                || matches!(
                    line.as_bytes()[start - 1],
                    b' ' | b'\t' | b',' | b'[' | b'('
                );
            let after_ok = end == line.len()
                || matches!(
                    line.as_bytes()[end],
                    b' ' | b'\t' | b',' | b'=' | b'[' | b']' | b')' | b'\r'
                );
            if before_ok && after_ok {
                return true;
            }
            search_from = end;
        }
        false
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxSettingsStatus {
    pub gh_disabled: bool,
    pub git_disabled: bool,
}

impl SandboxSettingsStatus {
    pub const fn is_compliant(&self) -> bool {
        self.gh_disabled && self.git_disabled
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SandboxSettingsError {
    #[error("failed to parse COPILOT_HOME/settings.json: {0}")]
    InvalidJson(#[from] serde_json::Error),
}

/// Returns `true` when `copilot_home` lexically points at `<home_dir>/.copilot`,
/// the user's personal default GitHub Copilot CLI directory.
pub fn is_default_personal_copilot_home(copilot_home: &Path, home_dir: Option<&Path>) -> bool {
    let Some(home) = home_dir else {
        return false;
    };
    if home.as_os_str().is_empty() {
        return false;
    }
    normalize_path_lexically(copilot_home) == normalize_path_lexically(&home.join(".copilot"))
}

fn normalize_path_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Checks `COPILOT_HOME/settings.json` for `sandbox.auth.gh: false` and `sandbox.auth.git: false`.
pub fn parse_copilot_sandbox_settings(
    json_str: &str,
) -> Result<SandboxSettingsStatus, SandboxSettingsError> {
    let value: Value = serde_json::from_str(json_str)?;
    let gh_disabled = value
        .pointer("/sandbox/auth/gh")
        .and_then(Value::as_bool)
        .is_some_and(|v| !v);
    let git_disabled = value
        .pointer("/sandbox/auth/git")
        .and_then(Value::as_bool)
        .is_some_and(|v| !v);
    Ok(SandboxSettingsStatus {
        gh_disabled,
        git_disabled,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadOnlyTokenKind {
    AppInstallation,
    FineGrainedPat,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadOnlyCredentialError {
    #[error(
        "classic personal access tokens (ghp_) are rejected for read-only stage access; use a read-only GitHub App or fine-grained token (github_pat_)"
    )]
    ClassicPatRejected,

    #[error(
        "OAuth tokens (gho_) are rejected for read-only stage access; use a read-only GitHub App or fine-grained token (github_pat_)"
    )]
    OAuthTokenRejected,

    #[error(
        "unrecognized read-only token prefix; only GitHub App installation tokens (ghs_) and fine-grained PATs (github_pat_) are accepted"
    )]
    UnsupportedPrefix,

    #[error("read-only GitHub credential must be distinct from the agent's GH_TOKEN")]
    MatchesAgentToken,

    #[error("GitHub App installation holds non-read permission '{permission}: {level}'")]
    NonReadPermission { permission: String, level: String },

    #[error(
        "GitHub App installation holds unexpected permission '{permission}' outside ADR 0003 read-only set"
    )]
    UnexpectedPermission { permission: String },

    #[error("GitHub App installation permissions map is empty")]
    EmptyPermissions,
}

/// Validates a static read-only GitHub token (`FABRICA_GITHUB_READ_TOKEN`) per ADR 0003.
pub fn validate_read_only_token(
    token: &str,
    agent_gh_token: Option<&str>,
) -> Result<ReadOnlyTokenKind, ReadOnlyCredentialError> {
    let trimmed = token.trim();
    if let Some(agent_tok) = agent_gh_token
        && !agent_tok.trim().is_empty()
        && trimmed == agent_tok.trim()
    {
        return Err(ReadOnlyCredentialError::MatchesAgentToken);
    }

    if trimmed.starts_with("ghp_") {
        Err(ReadOnlyCredentialError::ClassicPatRejected)
    } else if trimmed.starts_with("gho_") {
        Err(ReadOnlyCredentialError::OAuthTokenRejected)
    } else if trimmed.starts_with("ghs_") {
        Ok(ReadOnlyTokenKind::AppInstallation)
    } else if trimmed.starts_with("github_pat_") {
        Ok(ReadOnlyTokenKind::FineGrainedPat)
    } else {
        Err(ReadOnlyCredentialError::UnsupportedPrefix)
    }
}

/// Validates that a GitHub App or installation token's permissions map contains strictly
/// read-only permissions (no `write` or `admin`) per ADR 0003 & ADR 0005.
pub fn validate_read_only_app_permissions(
    permissions: &BTreeMap<String, String>,
) -> Result<(), ReadOnlyCredentialError> {
    if permissions.is_empty() {
        return Err(ReadOnlyCredentialError::EmptyPermissions);
    }
    for (perm, level) in permissions {
        if !level.eq_ignore_ascii_case("read") {
            return Err(ReadOnlyCredentialError::NonReadPermission {
                permission: perm.clone(),
                level: level.clone(),
            });
        }
        if !ALLOWED_READ_ONLY_APP_PERMISSIONS
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(perm))
        {
            return Err(ReadOnlyCredentialError::UnexpectedPermission {
                permission: perm.clone(),
            });
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentAppPermissionError {
    #[error(
        "agent GitHub App installation is missing required write permission(s): {}",
        missing.join(", ")
    )]
    MissingWritePermissions { missing: Vec<String> },
}

/// Validates that a per-agent GitHub App installation grants `write` (or `admin`)
/// for every permission in [`REQUIRED_AGENT_APP_WRITE_PERMISSIONS`] per ADR 0006.
pub fn validate_agent_app_permissions(
    permissions: &BTreeMap<String, String>,
) -> Result<(), AgentAppPermissionError> {
    let mut missing = Vec::new();
    for &required in REQUIRED_AGENT_APP_WRITE_PERMISSIONS {
        let granted = permissions
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(required))
            .map(|(_, v)| v.as_str());
        let has_write = granted.is_some_and(|lvl| {
            lvl.eq_ignore_ascii_case("write") || lvl.eq_ignore_ascii_case("admin")
        });
        if !has_write {
            missing.push(format!(
                "{required} (got: {})",
                granted.unwrap_or("missing")
            ));
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(AgentAppPermissionError::MissingWritePermissions { missing })
    }
}

fn missing_backlog_guidance(label: &str) -> &'static str {
    if label == crate::init::BACKLOG_ISSUE_LABEL {
        "for an existing backlog, set backlog.issue or correct backlog.label in .fabrica/config.yml; \
         only if no backlog exists, run 'fabrica onboard' or preview with 'fabrica init --dry-run'"
    } else {
        "check the existing Backlog Issue is open and has this label, or correct backlog.label \
         or set backlog.issue in .fabrica/config.yml"
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BacklogDiscoveryError {
    #[error(
        "configured backlog.issue must be >= 1; set it to the existing Backlog Issue number in .fabrica/config.yml"
    )]
    InvalidConfiguredIssue,

    #[error(
        "fatal configuration error: found 0 open issues with label '{label}' and backlog.issue is unset; {}",
        missing_backlog_guidance(.label)
    )]
    NotFound { label: String },

    #[error(
        "fatal configuration error: found {count} open issues with label '{label}' ({issues:?}) and backlog.issue is unset; close duplicates or set backlog.issue explicitly"
    )]
    Ambiguous {
        label: String,
        count: usize,
        issues: Vec<u64>,
    },
}

/// Resolves the central Backlog Issue number from `backlog.issue` or open issues matching `backlog.label`.
pub fn resolve_backlog_issue_number(
    configured_issue: Option<u64>,
    open_matching_issues: &[u64],
    label: &str,
) -> Result<u64, BacklogDiscoveryError> {
    if let Some(num) = configured_issue {
        if num == 0 {
            return Err(BacklogDiscoveryError::InvalidConfiguredIssue);
        }
        return Ok(num);
    }

    match open_matching_issues {
        [] => Err(BacklogDiscoveryError::NotFound {
            label: label.to_string(),
        }),
        [single] => Ok(*single),
        many => Err(BacklogDiscoveryError::Ambiguous {
            label: label.to_string(),
            count: many.len(),
            issues: many.to_vec(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_gh_and_copilot_versions() {
        assert_eq!(
            parse_tool_version("git", "git version 2.54.0 (Apple Git-157)").unwrap(),
            Version::new(2, 54, 0)
        );
        assert_eq!(
            parse_tool_version(
                "gh",
                "gh version 2.98.0 (2026-08-20)\nhttps://github.com/cli/cli"
            )
            .unwrap(),
            Version::new(2, 98, 0)
        );
        assert_eq!(
            parse_tool_version("copilot", "GitHub Copilot CLI 1.0.124.\n").unwrap(),
            Version::new(1, 0, 124)
        );
    }

    #[test]
    fn probes_copilot_help_flags_with_optional_sandbox_reasoning_and_context() {
        let help = "\
      --add-dir <directory>
      --allow-tool [<tools>...]
      --deny-tool [<tools>...]
      --disable-builtin-mcps
      --no-custom-instructions
      --output-format <format>
      --secret-env-vars [<vars>...]
      --sync-session[=<on|off>]
      --usage-output-file <file>
";
        let baseline = probe_copilot_help(help, CopilotProbeOptions::default());
        assert!(baseline.is_ok());

        let with_sandbox = probe_copilot_help(
            help,
            CopilotProbeOptions {
                sandbox: true,
                ..Default::default()
            },
        );
        assert!(!with_sandbox.is_ok());
        assert_eq!(with_sandbox.missing_flags, vec!["--sandbox"]);

        let with_optional = probe_copilot_help(
            help,
            CopilotProbeOptions {
                sandbox: true,
                reasoning_effort: true,
                context_tier: true,
            },
        );
        assert!(!with_optional.is_ok());
        assert_eq!(
            with_optional.missing_flags,
            vec!["--sandbox", "--reasoning-effort", "--context"]
        );

        let full_help = format!(
            "{help}      --sandbox\n      --reasoning-effort <level>\n      --context <tier>\n"
        );
        assert!(
            probe_copilot_help(
                &full_help,
                CopilotProbeOptions {
                    sandbox: true,
                    reasoning_effort: true,
                    context_tier: true,
                }
            )
            .is_ok()
        );

        let mut cfg = FabricaConfig::default();
        assert_eq!(
            CopilotProbeOptions::from_config(&cfg),
            CopilotProbeOptions {
                sandbox: true,
                reasoning_effort: false,
                context_tier: false,
            }
        );
        cfg.reasoning_effort.review = Some(crate::config::ReasoningEffort::High);
        cfg.context_tier.implementation = Some(crate::config::ContextTier::LongContext);
        assert_eq!(
            CopilotProbeOptions::from_config(&cfg),
            CopilotProbeOptions {
                sandbox: true,
                reasoning_effort: true,
                context_tier: true,
            }
        );
    }

    #[test]
    fn validates_copilot_sandbox_settings() {
        let compliant = r#"{"sandbox":{"auth":{"gh":false,"git":false}}}"#;
        assert!(
            parse_copilot_sandbox_settings(compliant)
                .unwrap()
                .is_compliant()
        );

        let non_compliant = r#"{"sandbox":{"auth":{"gh":true,"git":false}}}"#;
        let status = parse_copilot_sandbox_settings(non_compliant).unwrap();
        assert!(!status.is_compliant());
        assert!(!status.gh_disabled);
        assert!(status.git_disabled);
    }

    #[test]
    fn detects_default_personal_copilot_home_paths() {
        let home = Path::new("/home/alice");
        assert!(is_default_personal_copilot_home(
            Path::new("/home/alice/.copilot"),
            Some(home)
        ));
        assert!(is_default_personal_copilot_home(
            Path::new("/home/alice/.copilot/"),
            Some(home)
        ));
        assert!(is_default_personal_copilot_home(
            Path::new("/home/alice/subdir/../.copilot/."),
            Some(home)
        ));
        assert!(!is_default_personal_copilot_home(
            Path::new("/home/alice/.copilot-fabrica"),
            Some(home)
        ));
        assert!(!is_default_personal_copilot_home(
            Path::new("/home/alice/.copilot"),
            None
        ));
    }

    #[test]
    fn validates_read_only_tokens_and_app_permissions() {
        assert_eq!(
            validate_read_only_token("ghs_validtoken123", Some("ghp_agent")).unwrap(),
            ReadOnlyTokenKind::AppInstallation
        );
        assert_eq!(
            validate_read_only_token("github_pat_valid123", Some("ghp_agent")).unwrap(),
            ReadOnlyTokenKind::FineGrainedPat
        );
        assert_eq!(
            validate_read_only_token("ghp_classic123", None),
            Err(ReadOnlyCredentialError::ClassicPatRejected)
        );
        assert_eq!(
            validate_read_only_token("gho_oauth123", None),
            Err(ReadOnlyCredentialError::OAuthTokenRejected)
        );
        assert_eq!(
            validate_read_only_token("github_pat_same", Some("github_pat_same")),
            Err(ReadOnlyCredentialError::MatchesAgentToken)
        );

        let mut perms = BTreeMap::new();
        perms.insert("metadata".to_string(), "read".to_string());
        perms.insert("contents".to_string(), "read".to_string());
        perms.insert("issues".to_string(), "read".to_string());
        assert!(validate_read_only_app_permissions(&perms).is_ok());

        perms.insert("issues".to_string(), "write".to_string());
        assert!(matches!(
            validate_read_only_app_permissions(&perms),
            Err(ReadOnlyCredentialError::NonReadPermission { .. })
        ));
    }

    #[test]
    fn validates_agent_app_write_permissions_and_bot_logins() {
        let mut perms = BTreeMap::new();
        perms.insert("metadata".to_string(), "read".to_string());
        perms.insert("contents".to_string(), "write".to_string());
        perms.insert("issues".to_string(), "write".to_string());
        perms.insert("pull_requests".to_string(), "write".to_string());
        perms.insert("actions".to_string(), "write".to_string());
        assert!(validate_agent_app_permissions(&perms).is_ok());

        perms.insert("actions".to_string(), "read".to_string());
        assert!(matches!(
            validate_agent_app_permissions(&perms),
            Err(AgentAppPermissionError::MissingWritePermissions { missing })
                if missing.iter().any(|m| m.starts_with("actions"))
        ));

        assert!(is_bot_login("fabrica-alejandro[bot]"));
        assert!(is_bot_login("Fabrica-Beatriz[BOT]"));
        assert!(!is_bot_login("alejandro"));
    }

    #[test]
    fn missing_default_backlog_distinguishes_existing_issues_from_first_setup() {
        let message = resolve_backlog_issue_number(None, &[], "fabrica:backlog")
            .unwrap_err()
            .to_string();
        assert!(message.contains("fabrica:backlog"));
        assert!(message.contains("backlog.issue") && message.contains("only if no backlog exists"));
        assert!(message.contains("fabrica onboard"));
        assert!(message.contains("fabrica init --dry-run"));
        assert!(!message.contains("tools/"));
    }

    #[test]
    fn invalid_backlog_targets_direct_operators_to_configuration_not_setup() {
        let custom = resolve_backlog_issue_number(None, &[], "team:queue")
            .unwrap_err()
            .to_string();
        assert!(custom.contains("team:queue") && custom.contains("backlog.label"));
        let explicit = resolve_backlog_issue_number(Some(0), &[], "fabrica:backlog")
            .unwrap_err()
            .to_string();
        for message in [custom, explicit] {
            assert!(message.contains("backlog.issue") && message.contains(".fabrica/config.yml"));
            assert!(!message.contains("fabrica onboard") && !message.contains("fabrica init"));
        }
    }

    #[test]
    fn backlog_discovery_fails_fatally_on_zero_or_multiple_matches() {
        assert_eq!(
            resolve_backlog_issue_number(Some(42), &[], "fabrica:backlog").unwrap(),
            42
        );
        assert_eq!(
            resolve_backlog_issue_number(None, &[1], "fabrica:backlog").unwrap(),
            1
        );
        assert!(matches!(
            resolve_backlog_issue_number(None, &[], "fabrica:backlog"),
            Err(BacklogDiscoveryError::NotFound { .. })
        ));
        assert!(matches!(
            resolve_backlog_issue_number(None, &[1, 9], "fabrica:backlog"),
            Err(BacklogDiscoveryError::Ambiguous { count: 2, .. })
        ));
    }
}
