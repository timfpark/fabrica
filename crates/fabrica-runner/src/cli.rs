use clap::{Args, Parser, Subcommand};
use fabrica_core::config::{CliOverrides, LogFormat, ReasoningEffort};
use fabrica_core::stage::Stage;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "fabrica",
    version = env!("CARGO_PKG_VERSION"),
    about = "Deterministic outer Issue Agent runner for Fabrica (ADRs 0002-0005)"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start the deterministic seven-stage Issue Agent loop against the resolved target repository.
    Run(RunArgs),

    /// Idempotently provision ADR 0002 labels, central Backlog Issue, templates, and starter config.
    Init(InitArgs),

    /// Run startup health checks (tool versions, Copilot flags, auth decoupling, config, Backlog discovery).
    Doctor(DoctorArgs),

    /// Dry-run render and validate a stage prompt template with `origin/main` overrides (ADR 0003).
    RenderPrompt(RenderPromptArgs),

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

    /// Override per-session Copilot credit ceiling (--max-ai-credits).
    #[arg(long)]
    pub max_ai_credits: Option<f64>,

    /// Override cumulative per-issue Copilot credit ceiling.
    #[arg(long)]
    pub max_credits_per_issue: Option<f64>,

    /// Override structured log output format (json|pretty).
    #[arg(long)]
    pub log_format: Option<LogFormat>,
}

impl SharedOverrides {
    pub fn to_cli_overrides(&self) -> CliOverrides {
        CliOverrides {
            repo: self.repo.clone(),
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort,
            max_ai_credits: self.max_ai_credits,
            max_credits_per_issue: self.max_credits_per_issue,
            log_format: self.log_format,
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

    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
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
}

#[derive(Debug, Args)]
pub struct VersionArgs {
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct RenderPromptArgs {
    #[command(flatten)]
    pub overrides: SharedOverrides,

    /// Canonical stage key (`readiness`, `implementation`, `review`, `feedback`, `ci_fix`, `conflict_resolution`, `followup`).
    #[arg(long)]
    pub stage: Stage,

    /// Synthetic or target GitHub issue number.
    #[arg(long, default_value_t = 1)]
    pub issue: u64,

    /// Optional pull request number for PR-scoped stages.
    #[arg(long)]
    pub pr: Option<u64>,

    /// Optional changed file paths for assembling Stage 4 `scoped_guides` from `origin/main`.
    #[arg(long = "changed-file")]
    pub changed_files: Vec<String>,
}
