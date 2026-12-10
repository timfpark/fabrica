mod cli;
mod config_loader;
mod doctor;

use clap::Parser;
use cli::{Cli, Command, DoctorArgs, InitArgs, RunArgs, VersionArgs};
use doctor::{DoctorOptions, effective_log_format, run_doctor};
use fabrica_core::config::LogFormat;
use fabrica_core::{SUPPORTED_CONFIG_VERSION, TELEMETRY_SCHEMA_VERSION};
use fabrica_git::worktree;
use serde::Serialize;
use std::process::ExitCode;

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

    let mode = if args.once { "once" } else { "continuous" };
    eprintln!(
        "preflight passed for repo '{}' (backlog #{}, mode={mode}); Stages 1-7 state-machine orchestration is tracked in Issues #9-#12",
        outcome.report.target_repo.as_deref().unwrap_or("unknown"),
        outcome.report.backlog_issue.unwrap_or(0),
    );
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
