mod cli;
mod config_loader;
mod doctor;

use chrono::Utc;
use clap::Parser;
use cli::{Cli, Command, DoctorArgs, InitArgs, RenderPromptArgs, RunArgs, VersionArgs};
use config_loader::load_config;
use doctor::{DoctorOptions, effective_log_format, run_doctor};
use fabrica_copilot::harness::CopilotStageHarness;
use fabrica_core::config::{LogFormat, LogLevel};
use fabrica_core::copilot::OriginMainReader;
use fabrica_core::prompt::{PromptContext, PromptOverrides, render_stage_prompt};
use fabrica_core::secret::SecretRedactor;
use fabrica_core::stage::Stage;
use fabrica_core::telemetry::{CorrelationContext, LogRecord, TelemetrySink, events};
use fabrica_core::{SUPPORTED_CONFIG_VERSION, TELEMETRY_SCHEMA_VERSION};
use fabrica_git::origin_main::{GitWorktreeVerifier, OriginMainPromptLoader};
use fabrica_git::worktree::{self, read_file_from_origin_main};
use fabrica_github::app::GitHubReadOnlyCredentialProvider;
use fabrica_observability::host::detect_host_profile;
use fabrica_observability::logger::StructuredLogger;
use fabrica_observability::metrics::build_metrics_sink;
use serde::Serialize;
use serde_json::{Map, json};
use std::process::ExitCode;
use std::sync::{Arc, RwLock};
use uuid::Uuid;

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
        Command::Run(args) => handle_run(&args).await,
        Command::Init(args) => handle_init(&args),
    }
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
    })
    .await;

    let format = effective_log_format(
        args.json,
        args.overrides.log_format,
        outcome.config.as_ref(),
    );
    let rendered = match format {
        LogFormat::Json => outcome.report.render_json(&outcome.redactor),
        LogFormat::Pretty => outcome.report.render_pretty(&outcome.redactor),
    };
    println!("{rendered}");

    if outcome.report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn handle_render_prompt(args: &RenderPromptArgs) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let repo_root = worktree::resolve_repo_root(&cwd).ok();

    let mut redactor = SecretRedactor::new();
    redactor.register_from_env(&[], |key| std::env::var(key).ok());

    let loaded = match load_config(
        repo_root.as_deref(),
        args.overrides.config.as_deref(),
        true,
        false,
        &args.overrides.to_cli_overrides(),
    ) {
        Ok(loaded) => loaded,
        Err(e) => {
            eprintln!("{}", redactor.redact(&format!("fatal_config_error: {e}")));
            return ExitCode::FAILURE;
        }
    };

    redactor.register_from_env(&loaded.config.observability.extra_secret_env_vars, |key| {
        std::env::var(key).ok()
    });
    let shared_redactor = Arc::new(RwLock::new(redactor));
    let log_format = args
        .overrides
        .log_format
        .unwrap_or(loaded.config.observability.log_format);
    let logger = StructuredLogger::stderr(
        log_format,
        loaded.config.observability.log_level,
        shared_redactor,
    );

    let (overrides, scoped_guides, agents_guide, adr_index) = match &repo_root {
        Some(root) => {
            let origin_reader = OriginMainPromptLoader::new(root);
            let ov = origin_reader
                .load_prompt_overrides(&loaded.config.prompts.dir, args.stage)
                .unwrap_or_default();
            let guides = if args.stage == Stage::Review {
                origin_reader.load_scoped_guides(&args.changed_files).ok()
            } else {
                None
            };
            let agents = read_file_from_origin_main(root, "AGENTS.md")
                .unwrap_or_else(|_| "(no AGENTS.md on origin/main)".to_string());
            let adrs = read_file_from_origin_main(root, "docs/adrs/README.md")
                .unwrap_or_else(|_| "(no docs/adrs/README.md on origin/main)".to_string());
            (ov, guides, agents, adrs)
        }
        None => (
            PromptOverrides::default(),
            None,
            "(no local git repository)".to_string(),
            "(no local git repository)".to_string(),
        ),
    };

    let repo_name = loaded
        .config
        .repo
        .clone()
        .unwrap_or_else(|| "owner/repo".to_string());

    let ctx = PromptContext {
        repo: repo_name.clone(),
        issue_number: args.issue,
        issue_title: format!("Dry-run issue #{}", args.issue),
        issue_body: "(dry-run preview body)".to_string(),
        adr_index,
        agents_guide,
        pr_number: args.pr,
        pr_title: args.pr.map(|n| format!("Dry-run PR #{n}")),
        pr_body: args.pr.map(|_| "(dry-run preview PR body)".to_string()),
        changed_files: args.changed_files.clone(),
        base_branch: Some("main".to_string()),
        head_branch: Some(format!("issue/{}-dry-run", args.issue)),
        head_sha: Some("0000000000000000000000000000000000000000".to_string()),
        merge_commit_sha: Some("0000000000000000000000000000000000000000".to_string()),
        scoped_guide_sources: scoped_guides,
        ..Default::default()
    };

    match render_stage_prompt(args.stage, &ctx, &overrides, &loaded.config.prompts.budgets) {
        Ok(rendered) => {
            let corr = CorrelationContext {
                agent: "render-prompt".to_string(),
                repo: repo_name,
                run_id: Uuid::new_v4().to_string(),
                stage: Some(args.stage),
                issue_number: Some(args.issue),
                pr_number: args.pr,
                ..Default::default()
            };

            for trunc in &rendered.truncations {
                let mut fields = Map::new();
                fields.insert("category".to_string(), json!(trunc.category));
                fields.insert("original_bytes".to_string(), json!(trunc.original_bytes));
                fields.insert("budget_bytes".to_string(), json!(trunc.budget_bytes));
                fields.insert("omitted_bytes".to_string(), json!(trunc.omitted_bytes));
                logger.emit(LogRecord::new(
                    LogLevel::Warn,
                    events::PROMPT_TRUNCATED,
                    &corr,
                    Utc::now(),
                    fields,
                ));
            }

            let mut fields = Map::new();
            fields.insert(
                "template_source".to_string(),
                json!(rendered.template_source),
            );
            fields.insert("append_files".to_string(), json!(rendered.append_files));
            fields.insert("rendered_bytes".to_string(), json!(rendered.rendered_bytes));
            fields.insert(
                "truncated".to_string(),
                json!(!rendered.truncations.is_empty()),
            );
            logger.emit(LogRecord::new(
                LogLevel::Debug,
                events::PROMPT_RENDERED,
                &corr,
                Utc::now(),
                fields,
            ));

            println!("{}", rendered.content);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("prompt validation failed: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn handle_run(args: &RunArgs) -> ExitCode {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let outcome = run_doctor(&DoctorOptions {
        repo_dir: cwd.clone(),
        explicit_config: args.overrides.config.clone(),
        cli_overrides: args.overrides.to_cli_overrides(),
        prefer_origin_main: true,
        refresh_remote: true,
    })
    .await;

    if let Some(warn) = &outcome.report.model_diversity_warning {
        eprintln!("{}", outcome.redactor.redact(&format!("warning: {warn}")));
    }

    if !outcome.report.ok {
        eprintln!("{}", outcome.report.render_pretty(&outcome.redactor));
        return ExitCode::FAILURE;
    }

    let Some(config) = outcome.config else {
        return ExitCode::FAILURE;
    };

    // Validate optional worktree directory placement early (ADR 0003).
    if let Some(workdir) = &args.workdir
        && let Ok(repo_root) = worktree::resolve_repo_root(&cwd)
        && let Err(e) = worktree::WorktreeManager::new(&repo_root, workdir, &[])
    {
        eprintln!(
            "{}",
            outcome.redactor.redact(&format!("fatal_config_error: {e}"))
        );
        return ExitCode::FAILURE;
    }

    // Composition root wiring for telemetry, metrics, read-only GitHub credentials, and Copilot harness.
    let shared_redactor = Arc::new(RwLock::new(outcome.redactor.clone()));
    let log_format = effective_log_format(false, args.overrides.log_format, Some(&config));
    let logger = Arc::new(StructuredLogger::stderr(
        log_format,
        config.observability.log_level,
        shared_redactor.clone(),
    ));
    let metrics = match build_metrics_sink(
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
    let _harness = CopilotStageHarness::new(
        shared_redactor,
        logger.clone(),
        metrics,
        cred_provider,
        Arc::new(GitWorktreeVerifier),
    );

    let run_id = Uuid::new_v4().to_string();
    let corr = CorrelationContext {
        agent: outcome
            .report
            .actor_login
            .clone()
            .unwrap_or_else(|| "unknown".to_string()),
        repo: outcome
            .report
            .target_repo
            .clone()
            .unwrap_or_else(|| "unknown".to_string()),
        run_id,
        ..Default::default()
    };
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
    fields.insert(
        "backlog_issue".to_string(),
        json!(outcome.report.backlog_issue),
    );
    fields.insert("host_profile".to_string(), json!(detect_host_profile()));
    fields.insert(
        "mode".to_string(),
        json!(if args.once { "once" } else { "continuous" }),
    );
    logger.emit(LogRecord::new(
        LogLevel::Info,
        events::RUNNER_STARTED,
        &corr,
        Utc::now(),
        fields,
    ));

    ExitCode::SUCCESS
}

fn handle_init(args: &InitArgs) -> ExitCode {
    let repo_hint = args.repo.as_deref().unwrap_or("<origin>");
    let mode = if args.dry_run { " (dry-run)" } else { "" };
    eprintln!(
        "fabrica init{mode} for {repo_hint} is not yet implemented; use './tools/setup' to provision ADR 0002 labels and the central Backlog Issue"
    );
    ExitCode::SUCCESS
}
