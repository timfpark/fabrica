mod backlog_cli;
mod cli;
mod config_loader;
mod doctor;
mod git_auth;
mod init;
mod instance_lock;
mod onboard;
mod pool;
mod prompt_fixture;

use chrono::Utc;
use clap::Parser;
use cli::{
    Cli, Command, DoctorArgs, InitArgs, PromptSource, RenderPromptArgs, RunArgs, VersionArgs,
};
use config_loader::load_config;
use doctor::{
    AgentAppEnvConfig, DoctorOptions, effective_log_format, resolve_agent_app_env, run_doctor,
};
use fabrica_agent::local_check::SystemLocalCheckRunner;
use fabrica_agent::runner::{
    AgentError, CycleOutcome, IssueAgentRunner, RunnerContext, RunnerPorts, delivery,
};
use fabrica_agent::runner_lease::RunnerLeaseGuard;
use fabrica_agent::runtime::SystemAgentRuntime;
use fabrica_copilot::agent_adapter::CopilotStageRunner;
use fabrica_copilot::harness::CopilotStageHarness;
use fabrica_copilot::settings::resolve_copilot_home;
use fabrica_core::agent::BacklogTarget;
use fabrica_core::config::{
    BacklogBackend, DependencySource, EnvOverrides, LogFormat, LogLevel, PromptsConfig,
};
use fabrica_core::copilot::OriginMainReader;
use fabrica_core::prompt::{PromptContext, PromptOverrides, RenderedPrompt, render_stage_prompt};
use fabrica_core::runner_lease::{RunnerLeaseError, RunnerLeaseIdentity, runner_lease_ref};
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_core::stage::Stage;
use fabrica_core::telemetry::{
    BacklogCapability, BacklogCapabilityUnavailableFields, CorrelationContext, LogRecord,
    MetricsSinkPort, RunnerRevision, RunnerStopReason, TelemetrySink, UpdateMode, events,
    fields_from_serialize,
};
use fabrica_core::{SUPPORTED_CONFIG_VERSION, TELEMETRY_SCHEMA_VERSION};
use fabrica_git::agent_adapter::GitWorkspaceAdapter;
use fabrica_git::origin_main::{GitWorktreeVerifier, OriginMainPromptLoader};
use fabrica_git::preview::{load_preview_guides, load_preview_overrides};
use fabrica_git::worktree::{self, read_file_from_origin_branch};
use fabrica_github::agent_adapter::{GitHubAgentAdapter, GitHubBacklogAdapter};
use fabrica_github::app::{AgentAppTokenProvider, GitHubReadOnlyCredentialProvider};
use fabrica_github::gh::GhClient;
use fabrica_github::runner_lease::GitHubRunnerLeaseAdapter;
use fabrica_observability::heartbeat::HeartbeatReporter;
use fabrica_observability::host::detect_host_profile;
use fabrica_observability::logger::StructuredLogger;
use fabrica_observability::metrics::build_metrics_sink;
use fabrica_observability::shipper::{
    FanoutMetricsSink, FanoutTelemetrySink, TelemetryShipper, TelemetryShipperConfig,
};
use fabrica_observability::wakeup::WakeupClient;
use git_auth::{build_app_git_token_provider, build_static_git_token_provider};
use serde::Serialize;
use serde_json::{Map, json};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::watch;
use uuid::Uuid;

const UPDATE_AVAILABLE_EXIT_CODE: u8 = 75;
const TELEMETRY_SPOOL_DIR_ENV: &str = "FABRICA_TELEMETRY_SPOOL_DIR";

#[derive(Debug, Serialize)]
struct VersionInfo {
    version: &'static str,
    git_sha: &'static str,
    target: &'static str,
    config_version: u32,
    telemetry_schema_version: u32,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Command::Version(args) => handle_version(&args),
        Command::Doctor(args) => handle_doctor(&args).await,
        Command::RenderPrompt(args) => handle_render_prompt(&args),
        Command::AdrNumber { repo, pr, check } => match adr_number(repo, pr, check).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("ADR allocation failed: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Run(args) => handle_run(args).await,
        Command::Onboard { stdin } => onboard::handle_onboard(stdin).await,
        Command::Init(args) => handle_init(&args).await,
        Command::Pool(args) => pool::handle_pool(&args).await,
        Command::Backlog(args) => backlog_cli::handle_backlog(&args).await,
    }
}

async fn adr_number(repo: Option<String>, pr: Option<u64>, check: bool) -> Result<(), String> {
    let root = worktree::resolve_repo_root(std::path::Path::new(".")).map_err(|e| e.to_string())?;
    let branch = worktree::resolve_local_default_branch(&root);
    let paths = fabrica_git::agent_adapter::new_adrs(&root, &branch).map_err(|e| e.to_string())?;
    if check && paths.is_empty() {
        return Ok(());
    }
    let mut redactor = SecretRedactor::new();
    redactor.register_from_env(&[], |key| std::env::var(key).ok());
    let gh = GhClient::new(
        std::env::var("GH_TOKEN").ok().map(SecretString::new),
        redactor,
    );
    let repo = match repo {
        Some(repo) => repo,
        None => gh
            .resolve_repo_from_cwd(&root)
            .await
            .map_err(|e| e.to_string())?,
    };
    let live = gh
        .adr_allocations(&repo, &branch, pr)
        .await
        .map_err(|e| format!("Check origin/HEAD and GitHub read access, then retry: {e}"))?;
    if check {
        let repairs = live.repairs(&paths, pr)?;
        if !repairs.is_empty() {
            return Err(repairs
                .iter()
                .map(fabrica_core::adr::Repair::instruction)
                .collect::<Vec<_>>()
                .join("\n"));
        }
    } else {
        let reserved = paths
            .iter()
            .filter_map(|p| fabrica_core::adr::number(p))
            .collect();
        println!("{:04}", live.next(&reserved)?);
    }
    Ok(())
}

fn handle_version(args: &VersionArgs) -> ExitCode {
    let info = VersionInfo {
        version: env!("CARGO_PKG_VERSION"),
        git_sha: env!("FABRICA_GIT_SHA"),
        target: env!("FABRICA_TARGET_TRIPLE"),
        config_version: SUPPORTED_CONFIG_VERSION,
        telemetry_schema_version: TELEMETRY_SCHEMA_VERSION,
    };

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&info).expect("version serialization")
        );
    } else {
        println!(
            "fabrica {} ({}, {})\nconfig_version: {}\ntelemetry_schema_version: {}",
            info.version,
            info.git_sha,
            info.target,
            info.config_version,
            info.telemetry_schema_version
        );
    }
    ExitCode::SUCCESS
}

async fn handle_doctor(args: &DoctorArgs) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let outcome = run_doctor(&DoctorOptions {
        repo_dir: cwd,
        explicit_config: args.overrides.config.clone(),
        cli_overrides: args.overrides.to_cli_overrides(),
        prefer_origin_main: true,
        refresh_remote: args.refresh_remote,
        offline: args.offline,
    })
    .await;

    let format = effective_log_format(
        args.json,
        args.overrides.log_format,
        outcome.config.as_ref(),
    );

    // Emit once-per-run `backlog.capability_unavailable` on stderr when `merged` falls back to
    // `table` because native `blocked_by` is unsupported on the target host (ADR 0019 Section 6).
    if let Some(cfg) = outcome.config.as_ref()
        && cfg.backlog.dependency_source == DependencySource::Merged
        && let Some(caps) = outcome.work_graph_capabilities.as_ref()
        && !caps.blocked_by
    {
        let shared_redactor = Arc::new(RwLock::new(outcome.redactor.clone()));
        let logger = StructuredLogger::stderr(format, cfg.observability.log_level, shared_redactor);
        let corr = CorrelationContext {
            agent: outcome
                .report
                .actor_login
                .clone()
                .unwrap_or_else(|| "doctor".to_string()),
            repo: outcome.report.target_repo.clone().unwrap_or_default(),
            run_id: Uuid::new_v4().to_string(),
            ..Default::default()
        };
        let payload = BacklogCapabilityUnavailableFields {
            capability: BacklogCapability::BlockedBy,
            repo_owner_type: caps.repo_owner_type,
            fallback: DependencySource::Table.as_str().to_string(),
            details: outcome.redactor.redact(caps.blocked_by_reason_or_default()),
        };
        logger.emit(LogRecord::new(
            LogLevel::Warn,
            events::BACKLOG_CAPABILITY_UNAVAILABLE,
            &corr,
            Utc::now(),
            payload.into_fields_map(),
        ));
    }

    let rendered = match format {
        LogFormat::Json => outcome.report.render_json(&outcome.redactor),
        LogFormat::Pretty => outcome.report.render_pretty(&outcome.redactor),
    };
    println!("{rendered}");

    outcome.exit_code()
}

fn handle_render_prompt(args: &RenderPromptArgs) -> ExitCode {
    let worktree = args.source == PromptSource::Worktree;
    let diagnostic_prefix = if worktree {
        "local-worktree (non-production): "
    } else {
        ""
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let repo_root = worktree::resolve_repo_root(&cwd).ok();
    let default_branch = repo_root.as_deref().map_or_else(
        || worktree::DEFAULT_BRANCH_NAME.to_string(),
        worktree::resolve_local_default_branch,
    );

    let mut redactor = SecretRedactor::new();
    redactor.register_from_env(&[], |key| std::env::var(key).ok());

    let loaded = match load_config(
        repo_root.as_deref().filter(|_| args.fixture.is_none()),
        args.overrides.config.as_deref(),
        Some(&default_branch),
        true,
        false,
        &args.overrides.to_cli_overrides(),
        None,
    ) {
        Ok(loaded) => loaded,
        Err(e) => {
            eprintln!(
                "{}",
                redactor.redact(&format!("{diagnostic_prefix}fatal_config_error: {e}"))
            );
            return ExitCode::FAILURE;
        }
    };

    redactor.register_from_env(&loaded.config.observability.extra_secret_env_vars, |key| {
        std::env::var(key).ok()
    });
    let repo_name = loaded
        .config
        .repo
        .clone()
        .unwrap_or_else(|| "owner/repo".to_string());
    let ctx = PromptContext {
        repo: repo_name.clone(),
        issue_number: args.issue,
        decomposition: loaded.config.decomposition.clone(),
        issue_title: format!("Dry-run issue #{}", args.issue),
        issue_body: "(dry-run preview body)".to_string(),
        pr_number: args.pr,
        pr_title: args.pr.map(|n| format!("Dry-run PR #{n}")),
        pr_body: args.pr.map(|_| "(dry-run preview PR body)".to_string()),
        changed_files: args.changed_files.clone(),
        base_branch: Some(default_branch.clone()),
        head_branch: Some(format!("issue/{}-dry-run", args.issue)),
        head_sha: Some("0000000000000000000000000000000000000000".to_string()),
        merge_commit_sha: Some("0000000000000000000000000000000000000000".to_string()),
        open_work: Some(Vec::new()),
        ..Default::default()
    };
    if let Some(path) = &args.fixture {
        return match prompt_fixture::render(
            path,
            repo_root.as_deref().unwrap_or(&cwd),
            args.stage,
            ctx,
            &loaded,
            &redactor,
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!(
                    "{}",
                    redactor.redact(&format!("invalid fixture {}: {e}", path.display()))
                );
                ExitCode::FAILURE
            }
        };
    }

    let rendered = match render_preview(
        args,
        repo_root.as_deref(),
        &default_branch,
        &loaded.config.prompts,
        ctx,
    ) {
        Ok(rendered) => rendered,
        Err(e) => {
            eprintln!(
                "{}",
                redactor.redact(&format!("{diagnostic_prefix}prompt validation failed: {e}"))
            );
            return ExitCode::FAILURE;
        }
    };
    let content = if worktree {
        redactor.redact(&rendered.content)
    } else {
        rendered.content
    };
    let log_format = args
        .overrides
        .log_format
        .unwrap_or(loaded.config.observability.log_format);
    let logger = StructuredLogger::stderr(
        log_format,
        if worktree {
            LogLevel::Info
        } else {
            loaded.config.observability.log_level
        },
        Arc::new(RwLock::new(redactor)),
    );
    let corr = CorrelationContext {
        agent: "render-prompt".to_string(),
        repo: repo_name,
        run_id: Uuid::new_v4().to_string(),
        stage: Some(args.stage.into()),
        issue_number: Some(args.issue),
        pr_number: args.pr,
        ..Default::default()
    };
    let emit = |level, event: &str, mut fields: Map<String, serde_json::Value>| {
        if worktree {
            fields.insert("source".into(), json!("local-worktree (non-production)"));
        }
        logger.emit(LogRecord::new(level, event, &corr, Utc::now(), fields));
    };
    for trunc in &rendered.truncations {
        emit(
            LogLevel::Warn,
            events::PROMPT_TRUNCATED,
            fields_from_serialize(trunc),
        );
    }
    let mut fields = Map::new();
    fields.insert("template_source".into(), json!(rendered.template_source));
    fields.insert("append_files".into(), json!(rendered.append_files));
    fields.insert("rendered_bytes".into(), json!(rendered.rendered_bytes));
    fields.insert("truncated".into(), json!(!rendered.truncations.is_empty()));
    emit(
        if worktree {
            LogLevel::Info
        } else {
            LogLevel::Debug
        },
        events::PROMPT_RENDERED,
        fields,
    );
    println!("{content}");
    ExitCode::SUCCESS
}

fn render_preview(
    args: &RenderPromptArgs,
    repo_root: Option<&std::path::Path>,
    default_branch: &str,
    prompts: &PromptsConfig,
    mut ctx: PromptContext,
) -> Result<RenderedPrompt, String> {
    let overrides = match (args.source, repo_root) {
        (PromptSource::Worktree, None) => {
            return Err("--source worktree requires a local Git repository".into());
        }
        (PromptSource::Worktree, Some(root)) => {
            load_preview_guides(root, args.stage, &ctx.issue_body, &ctx.changed_files)?
                .apply_to(&mut ctx);
            load_preview_overrides(root, &prompts.dir, args.stage)?
        }
        (PromptSource::Origin, Some(root)) => {
            let origin_reader =
                OriginMainPromptLoader::new(root).with_default_branch(default_branch);
            if args.stage == Stage::Review {
                ctx.scoped_guide_sources =
                    origin_reader.load_scoped_guides(&args.changed_files).ok();
            }
            ctx.agents_guide = read_file_from_origin_branch(root, default_branch, "AGENTS.md")
                .unwrap_or_else(|_| format!("(no AGENTS.md on origin/{default_branch})"));
            ctx.adr_index =
                read_file_from_origin_branch(root, default_branch, "docs/adrs/README.md")
                    .unwrap_or_else(|_| {
                        format!("(no docs/adrs/README.md on origin/{default_branch})")
                    });
            origin_reader
                .load_prompt_overrides(&prompts.dir, args.stage)
                .unwrap_or_default()
        }
        (PromptSource::Origin, None) => {
            ctx.agents_guide = "(no local git repository)".into();
            ctx.adr_index = "(no local git repository)".into();
            PromptOverrides::default()
        }
    };
    render_stage_prompt(args.stage, &ctx, &overrides, &prompts.budgets).map_err(|e| {
        match args.source {
            PromptSource::Worktree => format!(
                "{} (prompts.dir: {}): {e}",
                args.stage.as_str(),
                prompts.dir
            ),
            PromptSource::Origin => e.to_string(),
        }
    })
}

async fn handle_run(args: RunArgs) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let mut outcome = run_doctor(&DoctorOptions {
        repo_dir: cwd.clone(),
        explicit_config: args.overrides.config.clone(),
        cli_overrides: args.overrides.to_cli_overrides(),
        prefer_origin_main: true,
        refresh_remote: true,
        offline: false,
    })
    .await;

    if let Some(warn) = &outcome.report.model_diversity_warning {
        eprintln!("{}", outcome.redactor.redact(&format!("warning: {warn}")));
    }
    for check in outcome.report.checks.iter().filter(|c| {
        matches!(
            c.name.as_str(),
            "trusted_agent_logins"
                | "agent_app_administration"
                | "rulesets_audit"
                | "decomposition_model_diversity"
        ) && c.status == doctor::CheckStatus::Warn
    }) {
        eprintln!(
            "{}",
            outcome
                .redactor
                .redact(&format!("warning: {}", check.detail))
        );
    }

    if !outcome.report.ok {
        eprintln!("{}", outcome.report.render_pretty(&outcome.redactor));
        return outcome.exit_code();
    }

    let Some(config) = outcome.config.take() else {
        return ExitCode::FAILURE;
    };
    if config.backlog.backend == BacklogBackend::ProjectV2 {
        eprintln!(
            "fatal_config_error: backlog.backend 'project_v2' is configured, but GitHub Projects v2 runtime adapter is not yet enabled; use backlog.backend 'issue'"
        );
        return ExitCode::FAILURE;
    }
    let Some(target_repo) = outcome.report.target_repo.clone() else {
        eprintln!("fatal_config_error: target repository could not be resolved");
        return ExitCode::FAILURE;
    };
    let Some(default_branch) = outcome.report.default_branch.clone() else {
        eprintln!("fatal_config_error: default branch could not be audited");
        return ExitCode::FAILURE;
    };
    let Some(backlog_issue_number) = outcome.report.backlog_issue else {
        eprintln!("fatal_config_error: central Backlog Issue could not be resolved");
        return ExitCode::FAILURE;
    };
    let Some(actor_login) = outcome.report.actor_login.clone() else {
        eprintln!("fatal_config_error: GitHub actor login could not be resolved");
        return ExitCode::FAILURE;
    };

    let repo_root = match worktree::resolve_repo_root(&cwd) {
        Ok(root) => root,
        Err(e) => {
            eprintln!(
                "{}",
                outcome.redactor.redact(&format!("fatal_config_error: {e}"))
            );
            return ExitCode::FAILURE;
        }
    };

    let run_id = Uuid::new_v4().to_string();

    // Acquire the same-host `(repo, agent)` advisory lock before touching worktrees, telemetry, or
    // GitHub state so duplicate instances fail fast without colliding.
    let instance_lock = match instance_lock::acquire(instance_lock::InstanceLockMetadata {
        pid: std::process::id(),
        run_id: run_id.clone(),
        repo: target_repo.clone(),
        agent: actor_login.clone(),
        repo_root: repo_root.clone(),
        started_at: Utc::now(),
    }) {
        Ok(guard) => guard,
        Err(err @ instance_lock::InstanceLockError::AlreadyRunning { .. }) => {
            eprintln!(
                "{}",
                outcome
                    .redactor
                    .redact(&format!("fatal_config_error: {err}"))
            );
            return ExitCode::from(instance_lock::DUPLICATE_INSTANCE_EXIT_CODE);
        }
        Err(err) => {
            eprintln!(
                "{}",
                outcome
                    .redactor
                    .redact(&format!("fatal_config_error: {err}"))
            );
            return ExitCode::FAILURE;
        }
    };

    // Composition root wiring for telemetry, metrics, GitHub, Git, Copilot harness, and local checks.
    let shared_redactor = Arc::new(RwLock::new(outcome.redactor.clone()));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    spawn_shutdown_signal_handler(shutdown_tx.clone());
    let (gh_token, gh_client, lease_client, git_token_provider) = match resolve_agent_app_env() {
        AgentAppEnvConfig::Configured { app_id, key_file } => {
            let provider = Arc::new(AgentAppTokenProvider::new(
                app_id,
                key_file,
                target_repo.clone(),
                shared_redactor.clone(),
            ));
            let client = || GhClient::with_agent_app(provider.clone(), outcome.redactor.clone());
            (
                None,
                client(),
                client(),
                Some(build_app_git_token_provider(provider)),
            )
        }
        AgentAppEnvConfig::Partial(msg) => {
            eprintln!("fatal_config_error: {msg}");
            return ExitCode::FAILURE;
        }
        AgentAppEnvConfig::Unset => {
            let token = std::env::var("GH_TOKEN")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(SecretString::new);
            let client = || GhClient::new(token.clone(), outcome.redactor.clone());
            let git_provider = token.clone().map(build_static_git_token_provider);
            (token.clone(), client(), client(), git_provider)
        }
    };

    let corr = CorrelationContext {
        agent: actor_login.clone(),
        repo: target_repo.clone(),
        run_id: run_id.clone(),
        ..Default::default()
    };
    let log_format = effective_log_format(false, args.overrides.log_format, Some(&config));
    let base_logger: Arc<dyn TelemetrySink> = Arc::new(StructuredLogger::stderr(
        log_format,
        config.observability.log_level,
        shared_redactor.clone(),
    ));
    let lost = Arc::new(AtomicBool::new(false));
    let lease = if config.locks.runner_lease_enabled {
        let mut backend = GitHubRunnerLeaseAdapter::new(
            Arc::new(lease_client.with_telemetry(base_logger.clone(), corr.clone())),
            &default_branch,
            &config.locks,
            config.locks.runner_lease_ttl_seconds,
        );
        if let Some(old) = &instance_lock.previous
            && old.repo.eq_ignore_ascii_case(&target_repo)
            && fabrica_core::worktree::agent_logins_match(&old.agent, &actor_login)
            && !worktree::is_pid_alive(old.pid)
        {
            backend = backend.with_dead_local_holder(old.run_id.clone(), old.pid);
        }
        let holder = RunnerLeaseIdentity {
            repo: target_repo.clone(),
            agent: actor_login.clone(),
            run_id: run_id.clone(),
            holder_host: std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".into()),
            pid: std::process::id(),
        };
        match RunnerLeaseGuard::acquire(
            backend,
            config.locks.clone(),
            holder,
            shutdown_tx,
            lost.clone(),
            base_logger.clone(),
        )
        .await
        {
            Ok(Some(guard)) => Some(guard),
            Ok(None) => return ExitCode::SUCCESS,
            Err(RunnerLeaseError::Contended(active)) => {
                let details = active.metadata.map_or_else(
                    || "run_id=unknown".into(),
                    |m| {
                        format!(
                            "run_id={} host={} pid={}",
                            m.holder.run_id, m.holder.holder_host, m.holder.pid
                        )
                    },
                );
                eprintln!("{}", outcome.redactor.redact(&format!(
                    "fatal_config_error: duplicate runner instance for ({target_repo}, {actor_login}): {details} expires_at={} lease_ref={}",
                    active.expires_at.to_rfc3339(), runner_lease_ref(&actor_login)
                )));
                return ExitCode::from(instance_lock::DUPLICATE_INSTANCE_EXIT_CODE);
            }
            Err(err) => {
                eprintln!(
                    "{}",
                    outcome
                        .redactor
                        .redact(&format!("fatal_config_error: {err}"))
                );
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    // A foreground unwind must still join renewal and release before dropping the OS lock.
    let redactor = outcome.redactor.clone();
    // Keep synchronous Git work off the renewal worker pool, even on a one-CPU host.
    let session = Box::pin(run_session(RunSession {
        args,
        outcome,
        config,
        repo_root,
        default_branch,
        backlog_issue_number,
        corr,
        shared_redactor,
        base_logger,
        gh_token,
        gh_client: gh_client.with_lease_fence(lost.clone()),
        git_token_provider,
        shutdown_rx,
        lost,
    }));
    let result =
        tokio::task::spawn_blocking(move || tokio::runtime::Handle::current().block_on(session))
            .await;
    if let Some(guard) = lease
        && let Err(error) = guard.finish().await
    {
        eprintln!("{}", redactor.redact(&format!("runner error: {error}")));
        return ExitCode::FAILURE;
    }
    result.unwrap_or_else(|_| {
        eprintln!("runner error: foreground task failed");
        ExitCode::FAILURE
    })
}

struct RunSession {
    args: RunArgs,
    outcome: doctor::DoctorOutcome,
    config: fabrica_core::config::FabricaConfig,
    repo_root: std::path::PathBuf,
    default_branch: String,
    backlog_issue_number: u64,
    corr: CorrelationContext,
    shared_redactor: Arc<RwLock<SecretRedactor>>,
    base_logger: Arc<dyn TelemetrySink>,
    gh_token: Option<SecretString>,
    gh_client: GhClient,
    git_token_provider: Option<worktree::GitTokenProvider>,
    shutdown_rx: watch::Receiver<bool>,
    lost: Arc<AtomicBool>,
}

fn wakeup_client(
    args: &RunArgs,
    repo: &str,
    interval: Duration,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<WakeupClient>, &'static str> {
    let Some(origin) = args.wakeup_url.as_deref().filter(|_| !args.once) else {
        return Ok(None);
    };
    let token = lookup(fabrica_core::secret::TELEMETRY_READ_TOKEN_ENV)
        .map(SecretString::new)
        .ok_or("--wakeup-url requires FABRICA_TELEMETRY_READ_TOKEN")?;
    for key in [
        "FABRICA_TELEMETRY_INGEST_TOKEN",
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "GH_ENTERPRISE_TOKEN",
        "GITHUB_ENTERPRISE_TOKEN",
        "FABRICA_GITHUB_READ_TOKEN",
        "COPILOT_GITHUB_TOKEN",
    ] {
        if lookup(key).is_some_and(|value| value.trim() == token.expose()) {
            return Err("wakeups require a separate telemetry read token");
        }
    }
    WakeupClient::new(origin, token, repo, interval).map(Some)
}

async fn run_session(session: RunSession) -> ExitCode {
    let RunSession {
        args,
        outcome,
        config,
        repo_root,
        default_branch,
        backlog_issue_number,
        corr,
        shared_redactor,
        base_logger,
        gh_token,
        gh_client,
        git_token_provider,
        shutdown_rx,
        lost,
    } = session;
    let actor_login = corr.agent.clone();
    let target_repo = corr.repo.clone();
    let run_id = corr.run_id.clone();
    let wakeups = match wakeup_client(
        &args,
        &target_repo,
        Duration::from_secs(config.polling.interval_seconds),
        |key| std::env::var(key).ok(),
    ) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("fatal_config_error: {error}");
            return ExitCode::FAILURE;
        }
    };

    // Validate worktree directory placement early (ADR 0003) and isolate per-agent worktree roots.
    let worktree_root = args
        .workdir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("fabrica-worktrees"));
    let worktree_base =
        fabrica_core::worktree::agent_worktree_base_dir(&worktree_root, &actor_login);
    let worktree_manager = match worktree::WorktreeManager::new(&repo_root, &worktree_base, &[]) {
        Ok(mgr) => mgr.with_default_branch(&default_branch).with_holder(
            fabrica_core::worktree::WorktreeHolder {
                agent_login: actor_login.clone(),
                run_id: run_id.clone(),
                pid: std::process::id(),
            },
        ),
        Err(e) => {
            eprintln!(
                "{}",
                outcome.redactor.redact(&format!("fatal_config_error: {e}"))
            );
            return ExitCode::FAILURE;
        }
    };

    let env_overrides = match EnvOverrides::from_lookup(|k| std::env::var(k).ok()) {
        Ok(ov) => ov,
        Err(e) => {
            eprintln!(
                "{}",
                outcome.redactor.redact(&format!("fatal_config_error: {e}"))
            );
            return ExitCode::FAILURE;
        }
    };

    let host_profile = detect_host_profile();
    let started_at = std::time::Instant::now();
    let base_metrics: Arc<dyn MetricsSinkPort> = match build_metrics_sink(
        &config.observability,
        std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").ok(),
        std::env::var("OTEL_EXPORTER_OTLP_HEADERS").ok().as_deref(),
        shared_redactor.clone(),
    ) {
        Ok(sink) => sink,
        Err(e) => {
            eprintln!(
                "{}",
                outcome.redactor.redact(&format!("fatal_config_error: {e}"))
            );
            return ExitCode::FAILURE;
        }
    };

    let ingest_token = std::env::var("FABRICA_TELEMETRY_INGEST_TOKEN")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(SecretString::new);
    let (shipper, logger, metrics) = if let Some(shipper_cfg) =
        TelemetryShipperConfig::from_observability(&config.observability, ingest_token)
            .map(|cfg| cfg.with_spool_dir(Some(resolve_telemetry_spool_dir())))
    {
        match TelemetryShipper::start(
            &shipper_cfg,
            shared_redactor.clone(),
            base_logger.clone(),
            corr.clone(),
        ) {
            Ok(s) => {
                let fanout_logger: Arc<dyn TelemetrySink> = Arc::new(FanoutTelemetrySink::new(
                    base_logger,
                    Some(s.clone()),
                    config.observability.log_level,
                ));
                let fanout_metrics: Arc<dyn MetricsSinkPort> =
                    Arc::new(FanoutMetricsSink::new(base_metrics, Some(s.clone())));
                (Some(s), fanout_logger, fanout_metrics)
            }
            Err(e) => {
                eprintln!(
                    "{}",
                    outcome.redactor.redact(&format!("fatal_config_error: {e}"))
                );
                return ExitCode::FAILURE;
            }
        }
    } else {
        (None, base_logger, base_metrics)
    };
    let cred_provider = match GitHubReadOnlyCredentialProvider::from_env(
        |k| std::env::var(k).ok(),
        outcome.redactor.clone(),
    ) {
        Ok(p) => Arc::new(p),
        Err(e) => {
            eprintln!(
                "{}",
                outcome.redactor.redact(&format!("fatal_config_error: {e}"))
            );
            return ExitCode::FAILURE;
        }
    };
    let harness = Arc::new(CopilotStageHarness::new(
        shared_redactor.clone(),
        logger.clone(),
        metrics.clone(),
        cred_provider,
        Arc::new(GitWorktreeVerifier::new(&default_branch)),
    ));

    let copilot_home = resolve_copilot_home();

    let mut fields = Map::new();
    fields.insert("version".to_string(), json!(env!("CARGO_PKG_VERSION")));
    fields.insert(
        "config_source".to_string(),
        json!(
            outcome
                .report
                .config_source
                .as_deref()
                .unwrap_or("defaults")
        ),
    );
    fields.insert("backlog_issue".to_string(), json!(backlog_issue_number));
    fields.insert("host_profile".to_string(), json!(host_profile));
    fields.insert(
        "mode".to_string(),
        json!(if args.once {
            "once"
        } else if args.exit_on_main_update {
            "exit_on_main_update"
        } else {
            "continuous"
        }),
    );
    logger.emit(LogRecord::new(
        LogLevel::Info,
        events::RUNNER_STARTED,
        &corr,
        Utc::now(),
        fields,
    ));

    let update_mode = if args.exit_on_main_update && !args.once {
        UpdateMode::Auto
    } else {
        UpdateMode::Pinned
    };
    let heartbeat_reporter = Arc::new(HeartbeatReporter::new(
        logger.clone(),
        shared_redactor.clone(),
        corr.clone(),
        env!("CARGO_PKG_VERSION"),
        RunnerRevision::new(env!("FABRICA_GIT_SHA"), update_mode),
        host_profile.clone(),
        config.polling.interval_seconds,
        config.observability.heartbeat_interval_seconds,
        Some(config.limits.max_active_backlog_items),
    ));
    heartbeat_reporter.emit_periodic_tick(Utc::now());

    let (heartbeat_stop_tx, heartbeat_stop_rx) = watch::channel(false);
    let heartbeat_handle = heartbeat_reporter.spawn_periodic_task(heartbeat_stop_rx);

    let runner_ctx = RunnerContext {
        repo: target_repo,
        default_branch: default_branch.clone(),
        backlog_target: BacklogTarget::Issue {
            issue_number: backlog_issue_number,
        },
        agent_login: actor_login.clone(),
        run_id: run_id.clone(),
        host_profile,
        copilot_home,
        gh_token,
        explicit_config_path: args.overrides.config.clone(),
        cli_overrides: args.overrides.to_cli_overrides(),
        env_overrides,
    };

    let mut git_adapter =
        GitWorkspaceAdapter::new(&repo_root, worktree_manager).with_lease_fence(lost.clone());
    if let Some(git_provider) = git_token_provider {
        git_adapter = git_adapter.with_token_provider(git_provider);
    }
    let update_default_branch = if let Some(update_dir) = &args.update_repo_dir {
        let same_repo = std::fs::canonicalize(update_dir)
            .ok()
            .zip(std::fs::canonicalize(&repo_root).ok())
            .is_some_and(|(a, b)| a == b);
        let branch = if same_repo {
            default_branch.clone()
        } else {
            worktree::resolve_local_default_branch(update_dir)
        };
        git_adapter = git_adapter
            .with_update_repo_root(update_dir)
            .with_update_default_branch(&branch);
        branch
    } else {
        default_branch.clone()
    };

    let gh_client = Arc::new(gh_client.with_telemetry(logger.clone(), corr));
    let runner_ports = RunnerPorts {
        github: Arc::new(GitHubAgentAdapter::new(gh_client.clone())),
        backlog: Arc::new(GitHubBacklogAdapter::new(
            gh_client.clone(),
            logger.clone(),
            metrics.clone(),
            actor_login,
            run_id,
            Some(default_branch),
        )),
        git: Arc::new(git_adapter),
        stage_runner: Arc::new(CopilotStageRunner::new(harness, shutdown_rx.clone())),
        decomposition_planner: Arc::new(fabrica_stage_decomposition::SplitPlanner),
        local_checks: Arc::new(SystemLocalCheckRunner::new(
            shared_redactor.clone(),
            shutdown_rx.clone(),
        )),
        runtime: Arc::new(SystemAgentRuntime::new(shutdown_rx.clone())),
        telemetry: logger,
        metrics,
        redactor: shared_redactor,
    };

    let mut runner = IssueAgentRunner::new(config, runner_ctx, runner_ports)
        .with_observation(gh_client)
        .with_checks_write(outcome.checks_write)
        .with_heartbeat(heartbeat_reporter.clone())
        .with_work_graph_capabilities(outcome.work_graph_capabilities);
    let wakeup_worker = if let Some(client) = wakeups {
        let (receiver, worker) = client.start(shutdown_rx.clone(), |error| {
            eprintln!("warning: {error}; continuing to poll");
        });
        runner = runner.with_wakeups(Box::new(receiver));
        Some(worker)
    } else {
        None
    };
    let mode = if args.once {
        delivery::Mode::Once
    } else if args.exit_on_main_update {
        delivery::Mode::UntilMainUpdate {
            baseline_sha: args.update_baseline_sha,
        }
    } else {
        delivery::Mode::Continuous
    };
    let run_result = delivery::run(&mut runner, mode)
        .await
        .map(|summary| summary.last_outcome);
    drop(runner);
    if let Some(worker) = wakeup_worker
        && worker.await.is_err()
    {
        eprintln!("warning: wakeup subscription worker failed");
    }

    let _ = heartbeat_stop_tx.send(true);
    if let Some(handle) = heartbeat_handle {
        let _ = handle.await;
    }

    let (stop_reason, exit_code) = if lost.load(Ordering::Acquire) {
        (RunnerStopReason::FatalError, 1)
    } else {
        classify_run_exit(&run_result, *shutdown_rx.borrow(), args.once)
    };
    let uptime_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    heartbeat_reporter.emit_stopped(stop_reason, i32::from(exit_code), uptime_ms, Utc::now());

    if let Some(shipper) = shipper {
        shipper.shutdown_and_flush(Duration::from_secs(5)).await;
    }

    match run_result {
        Ok(CycleOutcome::UpdateAvailable {
            baseline_sha,
            remote_sha,
        }) => {
            let short_base = &baseline_sha[..baseline_sha.len().min(12)];
            let short_remote = &remote_sha[..remote_sha.len().min(12)];
            eprintln!(
                "origin/{update_default_branch} updated ({short_base} -> {short_remote}); exiting with code {UPDATE_AVAILABLE_EXIT_CODE} for restart."
            );
            ExitCode::from(exit_code)
        }
        Ok(_) => ExitCode::from(exit_code),
        Err(err @ AgentError::UnsupportedCapability(_)) => {
            eprintln!(
                "{}",
                outcome
                    .redactor
                    .redact(&format!("fatal_config_error: {err}"))
            );
            ExitCode::from(exit_code)
        }
        Err(err) => {
            eprintln!(
                "{}",
                outcome.redactor.redact(&format!("runner error: {err}"))
            );
            ExitCode::from(exit_code)
        }
    }
}

fn resolve_telemetry_spool_dir() -> std::path::PathBuf {
    resolve_telemetry_spool_dir_with(|key| std::env::var(key).ok())
}

fn resolve_telemetry_spool_dir_with<F>(env_lookup: F) -> std::path::PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    let non_empty = |key: &str| {
        env_lookup(key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };

    if let Some(override_dir) = non_empty(TELEMETRY_SPOOL_DIR_ENV) {
        return std::path::PathBuf::from(override_dir);
    }
    if let Some(state_home) = non_empty("XDG_STATE_HOME") {
        return std::path::PathBuf::from(state_home)
            .join("fabrica")
            .join("telemetry-spool");
    }
    if let Some(home) = non_empty("HOME") {
        return std::path::PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("fabrica")
            .join("telemetry-spool");
    }
    std::env::temp_dir().join("fabrica-telemetry-spool")
}

fn classify_run_exit(
    run_result: &Result<CycleOutcome, AgentError>,
    shutdown_requested: bool,
    once: bool,
) -> (RunnerStopReason, u8) {
    match run_result {
        Err(_) => (RunnerStopReason::FatalError, 1),
        Ok(_) if shutdown_requested => (RunnerStopReason::Signal, 0),
        Ok(CycleOutcome::UpdateAvailable { .. }) => {
            (RunnerStopReason::CompletedOnce, UPDATE_AVAILABLE_EXIT_CODE)
        }
        Ok(_) if once => (RunnerStopReason::CompletedOnce, 0),
        Ok(_) => (RunnerStopReason::Signal, 0),
    }
}

fn spawn_shutdown_signal_handler(shutdown_tx: watch::Sender<bool>) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                () = async {
                    if let Some(ref mut s) = sigterm {
                        let _ = s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        let _ = shutdown_tx.send(true);
    });
}

async fn handle_init(args: &InitArgs) -> ExitCode {
    let (report, redactor) = match init::run_init(args).await {
        Ok(init::InitOutcome::Ruleset(payload)) => {
            println!("{:#}", payload.as_json());
            return ExitCode::SUCCESS;
        }
        Ok(init::InitOutcome::Report(report, redactor)) => (report, redactor),
        Err(err) => {
            eprintln!("fabrica init: {err}");
            return ExitCode::FAILURE;
        }
    };
    let rendered = if args.json {
        report.render_json(&redactor)
    } else {
        report.render_pretty(&redactor)
    };
    println!("{rendered}");

    if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabrica_core::agent::AgentPortError;
    use std::sync::Mutex;

    #[test]
    fn wakeup_requires_an_explicit_origin_and_separate_read_token_only_for_continuous_runs() {
        let parse = |flags: &[&str]| {
            let cli = Cli::try_parse_from(["fabrica", "run"].iter().chain(flags)).unwrap();
            let Command::Run(args) = cli.command else {
                unreachable!()
            };
            args
        };
        let client = |args: &RunArgs, secret: Option<&str>| {
            wakeup_client(args, "acme/demo", Duration::from_secs(60), |key| {
                match key {
                    "FABRICA_TELEMETRY_READ_TOKEN" => secret,
                    "FABRICA_TELEMETRY_INGEST_TOKEN" => Some("synthetic-ingest"),
                    "GH_TOKEN" => Some("synthetic-writer"),
                    "FABRICA_GITHUB_READ_TOKEN" => Some("synthetic-context"),
                    _ => None,
                }
                .map(str::to_owned)
            })
        };
        let origin = "https://private.example";
        let read = "synthetic-read-secret";
        assert!(client(&parse(&[]), None).unwrap().is_none());
        assert!(client(&parse(&[]), Some(read)).unwrap().is_none());
        assert!(
            client(&parse(&["--once", "--wakeup-url", origin]), None)
                .unwrap()
                .is_none()
        );
        let enabled = parse(&["--wakeup-url", origin, "--exit-on-main-update"]);
        assert!(client(&enabled, Some(read)).unwrap().is_some());
        for invalid in [
            None,
            Some(""),
            Some("synthetic-ingest"),
            Some("synthetic-writer"),
            Some("synthetic-context"),
        ] {
            assert!(client(&enabled, invalid).is_err());
        }
        let rejected = parse(&["--wakeup-url", "http://private.example"]);
        assert!(!client(&rejected, Some(read)).err().unwrap().contains(read));
    }

    #[derive(Default)]
    struct RecordingSink {
        records: Mutex<Vec<LogRecord>>,
    }

    impl TelemetrySink for RecordingSink {
        fn emit(&self, record: LogRecord) {
            self.records.lock().unwrap().push(record);
        }
    }

    #[test]
    fn classify_run_exit_reports_capability_and_config_errors_as_failures() {
        let capability_err: Result<CycleOutcome, AgentError> = Err(
            AgentError::UnsupportedCapability("blockedBy unsupported".into()),
        );
        assert_eq!(
            classify_run_exit(&capability_err, false, false),
            (RunnerStopReason::FatalError, 1)
        );

        let yaml_err: Result<CycleOutcome, AgentError> =
            Err(AgentError::FatalConfig("invalid YAML".into()));
        assert_eq!(
            classify_run_exit(&yaml_err, false, false),
            (RunnerStopReason::FatalError, 1)
        );

        let port_err: Result<CycleOutcome, AgentError> =
            Err(AgentError::Port(AgentPortError::GitHub("502".into())));
        assert_eq!(
            classify_run_exit(&port_err, false, false),
            (RunnerStopReason::FatalError, 1)
        );

        let update_available = Ok(CycleOutcome::UpdateAvailable {
            baseline_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            remote_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
        });
        assert_eq!(
            classify_run_exit(&update_available, false, false),
            (RunnerStopReason::CompletedOnce, UPDATE_AVAILABLE_EXIT_CODE)
        );

        // Verify `runner.stopped` telemetry records matching exit codes for both error kinds.
        let sink = Arc::new(RecordingSink::default());
        let reporter = HeartbeatReporter::new(
            sink.clone(),
            Arc::new(RwLock::new(SecretRedactor::new())),
            CorrelationContext {
                agent: "agent-alpha".into(),
                repo: "acme/demo".into(),
                run_id: "run-1".into(),
                ..Default::default()
            },
            "0.1.0",
            RunnerRevision::new("unknown", UpdateMode::Pinned),
            detect_host_profile(),
            30,
            60,
            Some(2),
        );

        let (cap_reason, cap_code) = classify_run_exit(&capability_err, false, false);
        reporter.emit_stopped(cap_reason, i32::from(cap_code), 100, Utc::now());

        let (cfg_reason, cfg_code) = classify_run_exit(&yaml_err, false, false);
        reporter.emit_stopped(cfg_reason, i32::from(cfg_code), 200, Utc::now());

        let records = sink.records.lock().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].event, events::RUNNER_STOPPED);
        assert_eq!(records[0].fields["exit_code"], json!(1));
        assert_eq!(records[1].event, events::RUNNER_STOPPED);
        assert_eq!(records[1].fields["exit_code"], json!(1));
    }

    #[test]
    fn resolve_telemetry_spool_dir_follows_precedence_and_ignores_blank_values() {
        let dir = resolve_telemetry_spool_dir_with(|k| match k {
            TELEMETRY_SPOOL_DIR_ENV => Some(" /var/spool/fabrica ".to_string()),
            "XDG_STATE_HOME" => Some("/home/dev/.state".to_string()),
            "HOME" => Some("/home/dev".to_string()),
            _ => None,
        });
        assert_eq!(dir, std::path::PathBuf::from("/var/spool/fabrica"));

        let xdg_dir = resolve_telemetry_spool_dir_with(|k| match k {
            TELEMETRY_SPOOL_DIR_ENV => Some("   ".to_string()),
            "XDG_STATE_HOME" => Some("/home/dev/.state".to_string()),
            "HOME" => Some("/home/dev".to_string()),
            _ => None,
        });
        assert_eq!(
            xdg_dir,
            std::path::PathBuf::from("/home/dev/.state/fabrica/telemetry-spool")
        );

        let home_dir = resolve_telemetry_spool_dir_with(|k| match k {
            "HOME" => Some("/home/dev".to_string()),
            _ => None,
        });
        assert_eq!(
            home_dir,
            std::path::PathBuf::from("/home/dev/.local/state/fabrica/telemetry-spool")
        );

        let fallback_dir = resolve_telemetry_spool_dir_with(|_| None);
        assert_eq!(
            fallback_dir,
            std::env::temp_dir().join("fabrica-telemetry-spool")
        );
    }
}
