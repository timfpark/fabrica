use crate::cli::{BacklogArgs, BacklogCommand, BacklogLockArgs, BacklogTargetArgs, LockAction};
use crate::config_loader::{load_config, resolve_matching_repo_root};
use crate::doctor::{AgentAppEnvConfig, parse_origin_remote_repo, resolve_agent_app_env};
use fabrica_core::backlog::{SyncDependenciesReport, SyncDependenciesSummary};
use fabrica_core::config::{BacklogBackend, CliOverrides, FabricaConfig, LocksConfig};
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_git::worktree::resolve_repo_root;
use fabrica_github::app::AgentAppTokenProvider;
use fabrica_github::backlog::sync_backlog_dependencies;
use fabrica_github::backlog_lock::manual::{ManualLock, Operation};
use fabrica_github::gh::GhClient;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};

pub async fn handle_backlog(args: &BacklogArgs) -> ExitCode {
    let target = match &args.command {
        BacklogCommand::Lock(lock) => return handle_lock(lock).await,
        BacklogCommand::Capacity { target, .. }
        | BacklogCommand::SyncDependencies { target, .. } => target,
    };
    let mut redactor = SecretRedactor::new();
    redactor.register_from_env(&[], |key| std::env::var(key).ok());
    let mut repo = target.repo.clone().unwrap_or_default();
    let capacity = matches!(args.command, BacklogCommand::Capacity { .. });
    let context = resolve_target(target, capacity, &mut repo, &mut redactor).await;
    match &args.command {
        BacklogCommand::Lock(_) => unreachable!(),
        BacklogCommand::Capacity { window, .. } => {
            let result = match context {
                Ok(ctx) => {
                    let result = ctx
                        .gh
                        .backlog_capacity(&repo, ctx.issue, &ctx.config, *window)
                        .await;
                    redactor = ctx.final_redactor();
                    result.map_err(|e| e.to_string())
                }
                Err(e) => Err(e),
            };
            match result {
                Ok(report) => {
                    let output = if target.json {
                        serde_json::to_string(&report).expect("serializable capacity report")
                    } else {
                        report.render_pretty()
                    };
                    println!("{}", redactor.redact(&output));
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    let error = redactor.redact(&error);
                    if target.json {
                        println!("{}", serde_json::json!({"error":error}));
                    } else {
                        eprintln!("fabrica backlog capacity: {error}");
                    }
                    ExitCode::FAILURE
                }
            }
        }
        BacklogCommand::SyncDependencies { apply, .. } => {
            let report = match context {
                Ok(ctx) => {
                    let outcome =
                        sync_backlog_dependencies(&ctx.gh, &repo, ctx.issue, *apply).await;
                    redactor = ctx.final_redactor();
                    outcome.report
                }
                Err(error) => SyncDependenciesReport {
                    ok: false,
                    dry_run: !apply,
                    repo,
                    backlog_issue: target.backlog_issue,
                    malformed_rows_skipped: 0,
                    edges: Vec::new(),
                    summary: SyncDependenciesSummary::default(),
                    error: Some(error),
                },
            };
            let output = if target.json {
                report.render_json(&redactor)
            } else {
                report.render_pretty(&redactor)
            };
            println!("{output}");
            if report.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

async fn handle_lock(args: &BacklogLockArgs) -> ExitCode {
    let request = ManualLock {
        operation: match &args.action {
            LockAction::Status => Operation::Status,
            LockAction::Acquire => Operation::Acquire,
            LockAction::Verify => Operation::Verify,
            LockAction::Release => Operation::Release,
            LockAction::Exec { command } => Operation::Exec(command),
        },
        repo: args.repo.as_deref(),
        remote: &args.remote,
        gh_user: args.gh_user.as_deref(),
        use_keyring: args.use_keyring,
        purpose: args.purpose,
        issue: args.issue,
        locks: LocksConfig {
            backlog_ttl_seconds: args.ttl,
            max_acquire_attempts: args.max_attempts,
            min_remaining_ttl_seconds: args.min_remaining_ttl,
            ..Default::default()
        },
        sha: args.sha.as_deref(),
        state_file: args.state_file.as_deref(),
        dry_run: args.dry_run,
    };
    let mut redactor = SecretRedactor::new();
    redactor.register_from_env(&[], |key| std::env::var(key).ok());
    let (report, code) = match request.run(&mut redactor).await {
        Ok(result) => result,
        Err(err) => {
            let message = redactor.redact(&err.to_string());
            if args.json {
                println!("{}", serde_json::json!({"error": message}));
            } else {
                eprintln!("fabrica backlog lock: {message}");
            }
            return ExitCode::FAILURE;
        }
    };
    if args.json {
        println!("{}", redactor.redact(&report.to_string()));
    } else if let Some(fields) = report.as_object() {
        for (key, value) in fields {
            if !value.is_null() {
                println!(
                    "{key}: {}",
                    redactor.redact(value.as_str().unwrap_or(&value.to_string()))
                );
            }
        }
    }
    ExitCode::from(code)
}

struct Target {
    gh: GhClient,
    issue: u64,
    config: FabricaConfig,
    redactor: Arc<RwLock<SecretRedactor>>,
}

impl Target {
    fn final_redactor(&self) -> SecretRedactor {
        self.redactor
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

async fn resolve_target(
    args: &BacklogTargetArgs,
    capacity: bool,
    repo: &mut String,
    redactor: &mut SecretRedactor,
) -> Result<Target, String> {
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

    let config = load_config(
        repo_root.as_deref(),
        args.config.as_deref(),
        None,
        true,
        false,
        &cli_overrides,
        None,
    )
    .map_err(|e| format!("failed to load configuration: {e}"))?
    .config;
    redactor.register_from_env(&config.observability.extra_secret_env_vars, |key| {
        std::env::var(key).ok()
    });
    if capacity && config.backlog.backend != BacklogBackend::Issue {
        return Err("capacity requires backlog.backend: issue".into());
    }

    let gh_token = std::env::var("GH_TOKEN")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(SecretString::new);
    if let Some(tok) = &gh_token {
        redactor.register(tok);
    }

    let bootstrap_gh = GhClient::new(gh_token, redactor.clone());
    *repo = if let Some(repo) = config.repo.clone() {
        repo
    } else if let Some(repo) = parse_origin_remote_repo(repo_root.as_deref().unwrap_or(&cwd)).await
    {
        repo
    } else {
        bootstrap_gh
            .resolve_repo_from_cwd(repo_root.as_deref().unwrap_or(&cwd))
            .await
            .map_err(|e| {
                format!(
                    "could not resolve target GitHub repository (pass --repo <owner>/<name>): {e}"
                )
            })?
    };

    let shared_redactor = Arc::new(RwLock::new(redactor.clone()));
    let gh_client = match resolve_agent_app_env() {
        AgentAppEnvConfig::Configured { app_id, key_file } => {
            let provider = Arc::new(AgentAppTokenProvider::new(
                app_id,
                key_file,
                repo.clone(),
                shared_redactor.clone(),
            ));
            GhClient::with_agent_app(provider, redactor.clone())
        }
        AgentAppEnvConfig::Partial(msg) => return Err(msg),
        AgentAppEnvConfig::Unset => bootstrap_gh,
    };

    let gh_client = if capacity {
        gh_client.with_max_pagination_pages(1)
    } else {
        gh_client
    };
    let issue = if let Some(num) = args.backlog_issue {
        num
    } else {
        gh_client
            .discover_backlog_issue(repo, config.backlog.issue, &config.backlog.label)
            .await
            .map_err(|e| format!("failed to discover central Backlog Issue: {e}"))?
    };
    Ok(Target {
        gh: gh_client,
        issue,
        config,
        redactor: shared_redactor,
    })
}
