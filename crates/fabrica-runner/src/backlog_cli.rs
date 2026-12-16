use crate::cli::{BacklogArgs, BacklogCommand, BacklogSyncDependenciesArgs};
use crate::config_loader::{load_config, resolve_matching_repo_root};
use crate::doctor::{AgentAppEnvConfig, parse_origin_remote_repo, resolve_agent_app_env};
use fabrica_core::backlog::{SyncDependenciesReport, SyncDependenciesSummary};
use fabrica_core::config::CliOverrides;
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_git::worktree::resolve_repo_root;
use fabrica_github::app::AgentAppTokenProvider;
use fabrica_github::backlog::sync_backlog_dependencies;
use fabrica_github::gh::GhClient;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};

pub async fn handle_backlog(args: &BacklogArgs) -> ExitCode {
    match &args.command {
        BacklogCommand::SyncDependencies(sync_args) => handle_sync_dependencies(sync_args).await,
    }
}

async fn handle_sync_dependencies(args: &BacklogSyncDependenciesArgs) -> ExitCode {
    let mut redactor = SecretRedactor::new();
    redactor.register_from_env(&[], |key| std::env::var(key).ok());

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let env_repo = std::env::var("FABRICA_REPO").ok();
    let explicit_repo = args
        .repo
        .as_deref()
        .or_else(|| env_repo.as_deref().map(str::trim).filter(|s| !s.is_empty()));
    let repo_root = match explicit_repo {
        Some(repo) => resolve_matching_repo_root(&cwd, args.config.as_deref(), repo),
        None => resolve_repo_root(&cwd).ok(),
    };

    let cli_overrides = CliOverrides {
        repo: args.repo.clone(),
        ..Default::default()
    };

    let loaded_config = match load_config(
        repo_root.as_deref(),
        args.config.as_deref(),
        None,
        true,
        false,
        &cli_overrides,
        None,
    ) {
        Ok(loaded) => {
            redactor.register_from_env(&loaded.config.observability.extra_secret_env_vars, |key| {
                std::env::var(key).ok()
            });
            Some(loaded.config)
        }
        Err(err) => {
            return emit_error_report(
                args,
                &redactor,
                args.repo.clone().unwrap_or_default(),
                args.backlog_issue,
                format!("failed to load configuration: {err}"),
            );
        }
    };

    let gh_token = std::env::var("GH_TOKEN")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(SecretString::new);
    if let Some(tok) = &gh_token {
        redactor.register(tok);
    }

    let bootstrap_gh = GhClient::new(gh_token.clone(), redactor.clone());
    let target_repo = if let Some(repo) = loaded_config.as_ref().and_then(|c| c.repo.clone()) {
        repo
    } else if let Some(repo) = parse_origin_remote_repo(repo_root.as_deref().unwrap_or(&cwd)).await
    {
        repo
    } else {
        match bootstrap_gh
            .resolve_repo_from_cwd(repo_root.as_deref().unwrap_or(&cwd))
            .await
        {
            Ok(repo) => repo,
            Err(err) => {
                return emit_error_report(
                    args,
                    &redactor,
                    String::new(),
                    args.backlog_issue,
                    format!(
                        "could not resolve target GitHub repository (pass --repo <owner>/<name>): {err}"
                    ),
                );
            }
        }
    };

    let shared_redactor = Arc::new(RwLock::new(redactor.clone()));
    let gh_client = match resolve_agent_app_env() {
        AgentAppEnvConfig::Configured { app_id, key_file } => {
            let provider = Arc::new(AgentAppTokenProvider::new(
                app_id,
                key_file,
                target_repo.clone(),
                shared_redactor.clone(),
            ));
            GhClient::with_agent_app(provider, redactor.clone())
        }
        AgentAppEnvConfig::Partial(msg) => {
            return emit_error_report(args, &redactor, target_repo, args.backlog_issue, msg);
        }
        AgentAppEnvConfig::Unset => bootstrap_gh,
    };

    let backlog_issue_number = if let Some(num) = args.backlog_issue {
        num
    } else {
        let configured_issue = loaded_config.as_ref().and_then(|c| c.backlog.issue);
        let label = loaded_config
            .as_ref()
            .map_or("fabrica:backlog", |c| c.backlog.label.as_str());
        match gh_client
            .discover_backlog_issue(&target_repo, configured_issue, label)
            .await
        {
            Ok(num) => num,
            Err(err) => {
                return emit_error_report(
                    args,
                    &redactor,
                    target_repo,
                    None,
                    format!("failed to discover central Backlog Issue: {err}"),
                );
            }
        }
    };

    let outcome =
        sync_backlog_dependencies(&gh_client, &target_repo, backlog_issue_number, args.apply).await;

    let final_redactor = shared_redactor
        .read()
        .map_or_else(|e| e.into_inner().clone(), |r| r.clone());
    let rendered = if args.json {
        outcome.report.render_json(&final_redactor)
    } else {
        outcome.report.render_pretty(&final_redactor)
    };
    println!("{rendered}");

    if outcome.report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn emit_error_report(
    args: &BacklogSyncDependenciesArgs,
    redactor: &SecretRedactor,
    repo: String,
    backlog_issue: Option<u64>,
    error: String,
) -> ExitCode {
    let report = SyncDependenciesReport {
        ok: false,
        dry_run: !args.apply,
        repo,
        backlog_issue,
        malformed_rows_skipped: 0,
        edges: Vec::new(),
        summary: SyncDependenciesSummary::default(),
        error: Some(error),
    };
    let rendered = if args.json {
        report.render_json(redactor)
    } else {
        report.render_pretty(redactor)
    };
    println!("{rendered}");
    ExitCode::FAILURE
}
