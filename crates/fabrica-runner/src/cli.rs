use clap::{Args, Parser, Subcommand, ValueEnum};
use fabrica_core::backlog_lock::LockPurpose;
use fabrica_core::config::{
    CliOverrides, ContextTier, DecompositionMode, LogFormat, ReasoningEffort,
};
use fabrica_core::pool::PoolEnvFormat;
use fabrica_core::stage::ReasoningStage;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "fabrica",
    version = env!("CARGO_PKG_VERSION"),
    about = "Deterministic outer Issue Agent runner and pool CLI for Fabrica"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start the deterministic seven-stage Issue Agent loop against the resolved target repository.
    Run(RunArgs),

    /// Prepare a setup PR, verify governance and selected Apps, and print isolated launch commands.
    Onboard {
        /// Read explicit answers from redirected stdin instead of requiring a terminal.
        #[arg(long)]
        stdin: bool,
    },

    /// Provision labels, Backlog Issue, templates, starter config, and optional branch rules.
    Init(InitArgs),

    /// Run startup health checks (tool versions, Copilot flags, auth decoupling, config, Backlog discovery).
    Doctor(DoctorArgs),

    /// Preview a stage prompt from origin/<default>, the worktree or an offline fixture.
    RenderPrompt(RenderPromptArgs),

    /// Manage per-agent GitHub App identity pools and the shared read-only context App (ADR 0006).
    Pool(PoolArgs),

    /// Inspect backlog capacity, manage leases and migrate work-graph dependencies.
    Backlog(BacklogArgs),

    /// Print `SemVer`, commit SHA, target triple, and supported schema versions.
    Version(VersionArgs),
}

#[derive(Debug, Clone, Args)]
pub struct SharedOverrides {
    /// Target GitHub repository in `<owner>/<name>` form (overrides `FABRICA_REPO` and `.fabrica/config.yml`).
    #[arg(long)]
    pub repo: Option<String>,

    /// Path to an explicit `.fabrica/config.yml` file (bypasses origin/main lookup).
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Override model for all stages (highest precedence).
    #[arg(long)]
    pub model: Option<String>,

    /// Override reasoning effort for all stages (none|minimal|low|medium|high|xhigh|max).
    #[arg(long)]
    pub reasoning_effort: Option<ReasoningEffort>,

    /// Override context window tier for all stages (`default|long_context`).
    #[arg(long)]
    pub context_tier: Option<ContextTier>,

    /// Override per-session Copilot credit ceiling (--max-ai-credits).
    #[arg(long)]
    pub max_ai_credits: Option<f64>,

    /// Override cumulative per-issue Copilot credit ceiling.
    #[arg(long)]
    pub max_credits_per_issue: Option<f64>,

    /// Override decomposition policy (off|manual|auto).
    #[arg(long)]
    pub decomposition_mode: Option<DecompositionMode>,

    /// Override the decomposition planning timeout.
    #[arg(long)]
    pub decomposition_seconds: Option<u64>,

    /// Override the independent critique timeout.
    #[arg(long)]
    pub decomposition_critique_seconds: Option<u64>,

    /// Override the combined planning and critique credit ceiling.
    #[arg(long)]
    pub decomposition_max_credits: Option<f64>,

    /// Override structured log output format (json|pretty).
    #[arg(long)]
    pub log_format: Option<LogFormat>,

    /// Repeat for every automated pool login, including `GH_TOKEN` machine users, never human reviewers.
    /// Replaces `FABRICA_TRUSTED_AGENT_LOGINS` and `agents.trusted_logins`.
    #[arg(long = "trusted-agent-login", value_name = "LOGIN")]
    pub trusted_agent_logins: Vec<String>,
}

impl SharedOverrides {
    pub fn to_cli_overrides(&self) -> CliOverrides {
        CliOverrides {
            decomposition_mode: self.decomposition_mode,
            decomposition_seconds: self.decomposition_seconds,
            decomposition_critique_seconds: self.decomposition_critique_seconds,
            decomposition_max_credits: self.decomposition_max_credits,
            repo: self.repo.clone(),
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort,
            context_tier: self.context_tier,
            max_ai_credits: self.max_ai_credits,
            max_credits_per_issue: self.max_credits_per_issue,
            log_format: self.log_format,
            trusted_agent_logins: (!self.trusted_agent_logins.is_empty())
                .then(|| self.trusted_agent_logins.clone()),
        }
    }
}

#[derive(Debug, Args)]
pub struct RunArgs {
    #[command(flatten)]
    pub overrides: SharedOverrides,

    /// Base directory for ephemeral Git worktrees (must be outside repo root and trusted folders).
    #[arg(long)]
    pub workdir: Option<PathBuf>,

    /// Run a single poll/preflight cycle and exit.
    #[arg(long)]
    pub once: bool,

    /// Private HTTPS origin for idle and CI wakeups (requires `FABRICA_TELEMETRY_READ_TOKEN`; ignored with `--once`).
    #[arg(long, value_name = "ORIGIN")]
    pub wakeup_url: Option<String>,

    /// Check `origin/main` at each safe phase/idle boundary and exit with code 75 when
    /// `origin/main` advances ahead of the running binary's baseline commit (used by `tools/run-agent`).
    #[arg(long, conflicts_with = "once")]
    pub exit_on_main_update: bool,

    /// Baseline commit SHA to compare `origin/main` against when `--exit-on-main-update` is set.
    #[arg(long, requires = "exit_on_main_update", hide = true)]
    pub update_baseline_sha: Option<String>,

    /// Git repository root to fetch `origin/main` from when `--exit-on-main-update` is set
    /// (defaults to the target repository root).
    #[arg(long, requires = "exit_on_main_update", hide = true)]
    pub update_repo_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Target GitHub repository in `<owner>/<name>` form (overrides `FABRICA_REPO` and git origin).
    #[arg(long)]
    pub repo: Option<String>,

    /// Target local directory for starter repository files (defaults to git root or cwd).
    #[arg(long)]
    pub dir: Option<PathBuf>,

    /// Preview planned GitHub and local mutations without modifying GitHub or writing files.
    #[arg(long)]
    pub dry_run: bool,

    /// Skip GitHub label and Backlog Issue provisioning (scaffold local files only).
    #[arg(long)]
    pub skip_github: bool,

    /// Print only the default-branch Ruleset JSON without contacting GitHub or writing files.
    #[arg(long, group = "ruleset")]
    pub print_ruleset: bool,

    /// Create or replace the repository's fabrica-default-branch Ruleset as a human admin.
    #[arg(long, group = "ruleset", conflicts_with = "skip_github")]
    pub provision_ruleset: bool,

    /// Require Conventional Commits (Enterprise, squash or rebase only).
    #[arg(long, requires = "ruleset")]
    pub include_conventional_commits: bool,

    /// Require this status check in the Ruleset (repeatable).
    #[arg(long, requires = "ruleset", value_name = "CONTEXT")]
    pub required_check: Vec<String>,

    /// Enforce the Ruleset or evaluate it without enforcing (Enterprise).
    #[arg(long, requires = "ruleset", value_enum, default_value = "active")]
    pub ruleset_enforcement: RulesetEnforcementArg,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum RulesetEnforcementArg {
    Active,
    Evaluate,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    #[command(flatten)]
    pub overrides: SharedOverrides,

    /// Emit machine-readable JSON output regardless of `log_format`.
    #[arg(long)]
    pub json: bool,

    /// Fetch `origin/main` before loading `.fabrica/config.yml`.
    #[arg(long)]
    pub refresh_remote: bool,

    /// Check local configuration and tools only, without GitHub requests.
    #[arg(long, conflicts_with = "refresh_remote")]
    pub offline: bool,
}

#[derive(Debug, Args)]
pub struct VersionArgs {
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PromptSource {
    Origin,
    Worktree,
}

#[derive(Debug, Args)]
pub struct RenderPromptArgs {
    #[command(flatten)]
    pub overrides: SharedOverrides,

    /// Canonical delivery stage key, `decomposition` or `decomposition_critique`.
    #[arg(long)]
    pub stage: ReasoningStage,

    /// Synthetic or target GitHub issue number.
    #[arg(long, default_value_t = 1)]
    pub issue: u64,

    /// Optional pull request number for PR-scoped stages.
    #[arg(long)]
    pub pr: Option<u64>,

    /// Read guides and prompt overrides from origin/<default> or the local worktree (non-production).
    #[arg(long, value_enum, default_value = "origin", conflicts_with = "fixture")]
    pub source: PromptSource,

    /// Non-production preview: read issue JSON and local guides/ADRs with built-in templates.
    #[arg(long, value_name = "PATH")]
    pub fixture: Option<PathBuf>,

    /// Repeatable repository-relative path for scoped guides; appended to fixture `changed_files`.
    #[arg(long = "changed-file")]
    pub changed_files: Vec<String>,
}

#[derive(Debug, Args)]
pub struct PoolArgs {
    #[command(subcommand)]
    pub command: PoolCommand,
}

#[derive(Debug, Subcommand)]
pub enum PoolCommand {
    /// List the Spanish A-Z agent roster and derived GitHub App names.
    Roster(PoolRosterArgs),

    /// Provision per-agent GitHub Apps and the shared read-only context App via the Manifest flow.
    Provision(PoolProvisionArgs),

    /// Verify installed GitHub Apps (write agents + shared read-only App) on the target repository.
    Status(PoolStatusArgs),

    /// Mint a short-lived repository-scoped installation token (`GH_TOKEN`) for one agent or `readonly`.
    Mint(PoolMintArgs),

    /// Emit shell or `.env` exports for agent and shared read-only GitHub App credentials.
    Env(PoolEnvArgs),
}

#[derive(Debug, Args)]
pub struct PoolProvisionArgs {
    /// Target GitHub repository in `<owner>/<repo>` form (default: resolved from git `origin`).
    #[arg(long)]
    pub repo: Option<String>,

    /// Number of agents to provision from the A-Z roster (1-26, default: 3).
    #[arg(long)]
    pub count: Option<usize>,

    /// Target a single agent name (for example: `alejandro`, `beatriz`, or a custom name).
    #[arg(long)]
    pub name: Option<String>,

    /// Provision or install only the shared read-only context App (upgrades an existing pool).
    #[arg(long, conflicts_with_all = ["skip_readonly", "name"])]
    pub readonly_only: bool,

    /// Skip provisioning the shared read-only context App for live read-only `gh` in Copilot stages.
    #[arg(long)]
    pub skip_readonly: bool,

    /// HTTPS delivery URL for a new shared read-only App (requires --webhook-secret-file).
    #[arg(long)]
    pub webhook_url: Option<String>,

    /// New absolute output path outside Git for the generated mode-0600 webhook secret.
    #[arg(long)]
    pub webhook_secret_file: Option<PathBuf>,

    /// Register GitHub Apps under an organization instead of your personal account.
    #[arg(long)]
    pub org: Option<String>,

    /// Use a dedicated per-repository pool (`~/.config/fabrica/pools/<owner>-<repo>`, prefix `<owner>-<repo>`).
    #[arg(long)]
    pub per_repo: bool,

    /// Explicit GitHub App name prefix override.
    #[arg(long)]
    pub prefix: Option<String>,

    /// Explicit directory storing `pool.json` and mode-0400 `*.pem` keys.
    #[arg(long)]
    pub pool_dir: Option<PathBuf>,

    /// Preview planned agent Apps, shared read-only App, permissions, and paths without mutating GitHub or disk.
    #[arg(long)]
    pub dry_run: bool,

    /// Automatically launch printed URLs in your default system browser.
    #[arg(long, conflicts_with = "no_browser")]
    pub open_browser: bool,

    /// Do not launch a browser automatically (default; accepted for compatibility).
    #[arg(long)]
    pub no_browser: bool,

    /// Do not poll waiting for repository installation during provisioning.
    #[arg(long)]
    pub skip_install_wait: bool,
}

#[derive(Debug, Args)]
pub struct PoolRosterArgs {
    /// Target GitHub repository in `<owner>/<repo>` form (default: resolved from git `origin`).
    #[arg(long)]
    pub repo: Option<String>,

    /// Organization owner for GitHub App name prefix derivation.
    #[arg(long)]
    pub org: Option<String>,

    /// Use a dedicated per-repository pool prefix (`<owner>-<repo>`) instead of the shared pool prefix.
    #[arg(long)]
    pub per_repo: bool,

    /// Explicit GitHub App name prefix override.
    #[arg(long)]
    pub prefix: Option<String>,

    /// Number of agents to display from the A-Z roster (1-26, default: 3).
    #[arg(long)]
    pub count: Option<usize>,

    /// Target a single agent name (for example: `alejandro`, `beatriz`, or a custom name).
    #[arg(long)]
    pub name: Option<String>,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct PoolStatusArgs {
    /// Explicit repository configuration for the Check Run permission policy.
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Target GitHub repository in `<owner>/<repo>` form (default: resolved from git `origin`).
    #[arg(long)]
    pub repo: Option<String>,

    /// Use the per-repository pool directory (`~/.config/fabrica/pools/<owner>-<repo>`).
    #[arg(long)]
    pub per_repo: bool,

    /// Explicit directory storing `pool.json` and mode-0400 `*.pem` keys.
    #[arg(long)]
    pub pool_dir: Option<PathBuf>,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct PoolMintArgs {
    /// Agent name (for example: `alejandro`) or `readonly` for the shared read-only App.
    #[arg(long)]
    pub name: String,

    /// Target GitHub repository in `<owner>/<repo>` form (default: resolved from git `origin`).
    #[arg(long)]
    pub repo: Option<String>,

    /// Use the per-repository pool directory (`~/.config/fabrica/pools/<owner>-<repo>`).
    #[arg(long)]
    pub per_repo: bool,

    /// Explicit directory storing `pool.json` and mode-0400 `*.pem` keys.
    #[arg(long)]
    pub pool_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PoolEnvFormatArg {
    Shell,
    Dotenv,
}

impl From<PoolEnvFormatArg> for PoolEnvFormat {
    fn from(value: PoolEnvFormatArg) -> Self {
        match value {
            PoolEnvFormatArg::Shell => Self::Shell,
            PoolEnvFormatArg::Dotenv => Self::Dotenv,
        }
    }
}

#[derive(Debug, Args)]
pub struct PoolEnvArgs {
    /// Target a single agent name (for example: `alejandro`).
    #[arg(long)]
    pub name: Option<String>,

    /// Output format: `shell` (default) or `dotenv`.
    #[arg(long, value_enum, default_value_t = PoolEnvFormatArg::Shell)]
    pub format: PoolEnvFormatArg,

    /// Target GitHub repository in `<owner>/<repo>` form (default: resolved from git `origin`).
    #[arg(long)]
    pub repo: Option<String>,

    /// Use the per-repository pool directory (`~/.config/fabrica/pools/<owner>-<repo>`).
    #[arg(long)]
    pub per_repo: bool,

    /// Explicit directory storing `pool.json` and mode-0400 `*.pem` keys.
    #[arg(long)]
    pub pool_dir: Option<PathBuf>,

    /// Optional `fabrica-telemetry-api` base URL override (`FABRICA_TELEMETRY_API_URL`).
    #[arg(long, conflicts_with = "no_telemetry")]
    pub telemetry_api_url: Option<String>,

    /// Optional bearer token override for `FABRICA_TELEMETRY_INGEST_TOKEN` (prefer environment
    /// variable or mode-0600 `pool.json` to avoid shell history exposure).
    #[arg(long, conflicts_with = "no_telemetry")]
    pub telemetry_ingest_token: Option<String>,

    /// Suppress emitting `FABRICA_TELEMETRY_API_URL` and `FABRICA_TELEMETRY_INGEST_TOKEN`
    /// even when configured in `pool.json` or the operator environment.
    #[arg(long)]
    pub no_telemetry: bool,
}

#[derive(Debug, Args)]
pub struct BacklogArgs {
    #[command(subcommand)]
    pub command: BacklogCommand,
}

#[derive(Debug, Subcommand)]
pub enum BacklogCommand {
    /// Report live Tier 3 supply, repository slots and human unblock scenarios (read-only).
    Capacity {
        #[command(flatten)]
        target: BacklogTargetArgs,

        /// Inspect the first N table rows, including malformed rows (1-100).
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u8).range(1..=100))]
        window: u8,
    },

    /// Guard manual Backlog Issue edits with the ADR 0004 Git-ref lease.
    Lock(BacklogLockArgs),

    /// Idempotently backfill native GitHub `blocked_by` links from valid Markdown `Prerequisite` cells (dry-run by default).
    SyncDependencies {
        #[command(flatten)]
        target: BacklogTargetArgs,

        /// Apply changes to GitHub by creating missing native `blocked_by` links (defaults to dry-run).
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum LockAction {
    /// Inspect the current lease and server-clock expiry.
    Status,
    /// Acquire the lease and save its SHA.
    #[command(visible_alias = "lock")]
    Acquire,
    /// Check the expected SHA and remaining TTL immediately before writing.
    Verify,
    /// Release only the matching lease.
    #[command(visible_alias = "unlock")]
    Release,
    /// Acquire, fence, run a command with the selected identity, then release.
    #[command(visible_alias = "with-lock")]
    Exec {
        #[arg(last = true, required = true, num_args = 1..)]
        command: Vec<std::ffi::OsString>,
    },
}

#[derive(Debug, Args)]
pub struct BacklogLockArgs {
    #[command(subcommand)]
    pub action: LockAction,
    /// Target [HOST/]OWNER/REPO instead of the Git remote.
    #[arg(short = 'R', long, global = true)]
    pub repo: Option<String>,
    /// Git remote used when --repo is omitted.
    #[arg(short, long, global = true, default_value = "origin")]
    pub remote: String,
    /// Select an authorized gh keyring profile instead of ambient tokens.
    #[arg(
        short = 'u',
        long,
        global = true,
        env = "FABRICA_BACKLOG_GH_USER",
        hide_env_values = true
    )]
    pub gh_user: Option<String>,
    /// Use the active gh keyring account instead of ambient tokens.
    #[arg(long, global = true)]
    pub use_keyring: bool,
    /// Purpose recorded by acquire or exec.
    #[arg(short, long, global = true, default_value = "complete", value_parser = lock_purposes())]
    pub purpose: LockPurpose,
    /// Record a target issue in the lock commit.
    #[arg(short, long, global = true, value_parser = clap::value_parser!(u64).range(1..))]
    pub issue: Option<u64>,
    /// Lease duration in seconds.
    #[arg(short, long, global = true, default_value_t = 60, value_parser = clap::value_parser!(u64).range(10..=300))]
    pub ttl: u64,
    /// Maximum acquisition attempts on live contention.
    #[arg(long, global = true, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..))]
    pub max_attempts: u32,
    /// Minimum seconds remaining for verify or exec.
    #[arg(long, global = true, default_value_t = 10, value_parser = clap::value_parser!(u64).range(0..=300))]
    pub min_remaining_ttl: u64,
    /// Expected full commit SHA for verify or release, overriding saved state.
    #[arg(short, long, global = true)]
    pub sha: Option<String>,
    /// Lease JSON (default: <git-common-dir>/fabrica-backlog-lock.json).
    #[arg(long, global = true)]
    pub state_file: Option<PathBuf>,
    /// Preview without mutations or child execution.
    #[arg(short = 'n', long, global = true)]
    pub dry_run: bool,
    /// Emit a single JSON result.
    #[arg(long, global = true)]
    pub json: bool,
}

fn lock_purposes()
-> impl clap::builder::TypedValueParser<Value = fabrica_core::backlog_lock::LockPurpose> {
    use clap::builder::{PossibleValuesParser, TypedValueParser};
    use fabrica_core::backlog_lock::LockPurpose::{
        Claim, Complete, Decompose, Groom, Outcome, Release,
    };
    PossibleValuesParser::new(
        [Claim, Outcome, Release, Complete, Decompose, Groom].map(LockPurpose::as_str),
    )
    .try_map(|value| value.parse())
}

#[derive(Debug, Args)]
pub struct BacklogTargetArgs {
    /// Target GitHub repository in `<owner>/<name>` form (overrides `FABRICA_REPO`, `.fabrica/config.yml`, and git `origin`).
    #[arg(long)]
    pub repo: Option<String>,

    /// Path to an explicit `.fabrica/config.yml` file (bypasses `origin/<default>` lookup).
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Explicit central Backlog Issue number (overrides `backlog.issue` and label discovery).
    #[arg(long)]
    pub backlog_issue: Option<u64>,

    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_has_a_bounded_window_and_no_write_mode() {
        let parse = |arg| Cli::try_parse_from(["fabrica", "backlog", "capacity", arg]);
        assert!(parse("--window=100").is_ok());
        assert!(parse("--window=101").is_err());
        assert!(parse("--window=0").is_err());
        assert!(parse("--apply").is_err());
    }

    #[test]
    fn parses_backlog_sync_dependencies_defaults_to_dry_run_and_supports_apply() {
        let dry = Cli::try_parse_from(["fabrica", "backlog", "sync-dependencies"])
            .expect("backlog sync-dependencies parses");
        let Command::Backlog(BacklogArgs {
            command:
                BacklogCommand::SyncDependencies {
                    target: args,
                    apply,
                },
        }) = dry.command
        else {
            panic!("expected Backlog SyncDependencies command");
        };
        assert!(!apply);
        assert!(!args.json);
        assert!(args.repo.is_none());
        assert!(args.backlog_issue.is_none());

        let apply = Cli::try_parse_from([
            "fabrica",
            "backlog",
            "sync-dependencies",
            "--apply",
            "--json",
            "--repo",
            "acme/demo",
            "--backlog-issue",
            "7",
        ])
        .expect("backlog sync-dependencies --apply parses");
        let Command::Backlog(BacklogArgs {
            command:
                BacklogCommand::SyncDependencies {
                    target: args,
                    apply,
                },
        }) = apply.command
        else {
            panic!("expected Backlog SyncDependencies command");
        };
        assert!(apply);
        assert!(args.json);
        assert_eq!(args.repo.as_deref(), Some("acme/demo"));
        assert_eq!(args.backlog_issue, Some(7));
    }

    #[test]
    fn ruleset_modes_are_exclusive_and_modifiers_require_a_mode() {
        for flags in [
            ["--print-ruleset", "--provision-ruleset"],
            ["--provision-ruleset", "--skip-github"],
            ["--required-check", "ci"],
            ["--ruleset-enforcement", "evaluate"],
        ] {
            assert!(Cli::try_parse_from(["fabrica", "init"].into_iter().chain(flags)).is_err());
        }
    }

    #[test]
    fn parses_context_tier_shared_override_across_subcommands() {
        let cli = Cli::try_parse_from(["fabrica", "run", "--context-tier", "long_context"])
            .expect("run --context-tier parses");
        let Command::Run(run) = cli.command else {
            panic!("expected Run command");
        };
        assert_eq!(run.overrides.context_tier, Some(ContextTier::LongContext));
        assert_eq!(
            run.overrides.to_cli_overrides().context_tier,
            Some(ContextTier::LongContext)
        );

        let cli = Cli::try_parse_from(["fabrica", "doctor", "--context-tier", "default"])
            .expect("doctor --context-tier parses");
        let Command::Doctor(doc) = cli.command else {
            panic!("expected Doctor command");
        };
        assert_eq!(doc.overrides.context_tier, Some(ContextTier::Default));

        let cli = Cli::try_parse_from([
            "fabrica",
            "render-prompt",
            "--stage",
            "review",
            "--context-tier",
            "long_context",
        ])
        .expect("render-prompt --context-tier parses");
        let Command::RenderPrompt(rp) = cli.command else {
            panic!("expected RenderPrompt command");
        };
        assert_eq!(rp.overrides.context_tier, Some(ContextTier::LongContext));

        assert!(
            Cli::try_parse_from(["fabrica", "doctor", "--context-tier", "invalid"]).is_err(),
            "invalid context tier must fail CLI parsing"
        );
    }

    #[test]
    fn parses_repeatable_trusted_agent_login_flag_on_run_and_doctor() {
        let omitted = Cli::try_parse_from(["fabrica", "run"]).expect("run without flag parses");
        let Command::Run(run_omitted) = omitted.command else {
            panic!("expected Run command");
        };
        assert_eq!(
            run_omitted
                .overrides
                .to_cli_overrides()
                .trusted_agent_logins,
            None
        );

        let cli = Cli::try_parse_from([
            "fabrica",
            "run",
            "--trusted-agent-login",
            "octo-agent-alejandro[bot]",
            "--trusted-agent-login",
            "octo-agent-beatriz[bot]",
        ])
        .expect("run --trusted-agent-login parses");
        let Command::Run(run) = cli.command else {
            panic!("expected Run command");
        };
        assert_eq!(
            run.overrides.to_cli_overrides().trusted_agent_logins,
            Some(vec![
                "octo-agent-alejandro[bot]".to_string(),
                "octo-agent-beatriz[bot]".to_string(),
            ])
        );

        let doc_cli = Cli::try_parse_from([
            "fabrica",
            "doctor",
            "--trusted-agent-login",
            "octo-agent-carlos[bot]",
        ])
        .expect("doctor --trusted-agent-login parses");
        let Command::Doctor(doc) = doc_cli.command else {
            panic!("expected Doctor command");
        };
        assert_eq!(
            doc.overrides.to_cli_overrides().trusted_agent_logins,
            Some(vec!["octo-agent-carlos[bot]".to_string()])
        );
    }
}
