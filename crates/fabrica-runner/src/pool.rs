use crate::cli::{
    PoolArgs, PoolCommand, PoolEnvArgs, PoolMintArgs, PoolProvisionArgs, PoolRosterArgs,
    PoolStatusArgs,
};
use fabrica_core::config::CliOverrides;
use fabrica_core::pool::{
    build_roster_output, default_pool_dir, format_pool_env, format_pool_status_text,
    format_roster_table, resolve_pool_telemetry_env, validate_github_api_base_url,
    validate_repo_slug,
};
use fabrica_core::secret::SecretRedactor;
use fabrica_git::worktree;
use fabrica_github::app::DEFAULT_GITHUB_API_BASE_URL;
use fabrica_github::pool::{
    ProvisionOptions, check_pool_status_with_mode, load_pool_file, mint_pool_token_with_base_url,
    provision_pool,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub async fn handle_pool(args: &PoolArgs) -> ExitCode {
    match &args.command {
        PoolCommand::Roster(roster_args) => handle_roster(roster_args),
        PoolCommand::Provision(provision_args) => handle_provision(provision_args).await,
        PoolCommand::Status(status_args) => handle_status(status_args).await,
        PoolCommand::Mint(mint_args) => handle_mint(mint_args).await,
        PoolCommand::Env(env_args) => handle_env(env_args),
    }
}

fn resolve_target_repo(explicit_repo: Option<&str>) -> Result<String, String> {
    if let Some(repo) = explicit_repo {
        validate_repo_slug(repo).map_err(|e| e.to_string())?;
        return Ok(repo.to_string());
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    worktree::resolve_origin_repo(&cwd).map_err(|err| {
        format!("could not determine target repository from git remote 'origin' ({err}); pass --repo <owner>/<repo>")
    })
}

fn resolve_pool_dir(
    repo: &str,
    per_repo: bool,
    explicit_pool_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(dir) = explicit_pool_dir {
        return Ok(dir.to_path_buf());
    }

    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.to_string_lossy().trim().is_empty());
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| !p.to_string_lossy().trim().is_empty());

    default_pool_dir(repo, per_repo, xdg.as_deref(), home.as_deref()).map_err(|e| e.to_string())
}

fn resolve_github_api_base_url() -> Result<String, String> {
    match std::env::var("FABRICA_GITHUB_API_BASE_URL") {
        Ok(raw) if !raw.trim().is_empty() => validate_github_api_base_url(&raw)
            .map_err(|err| format!("FABRICA_GITHUB_API_BASE_URL is invalid: {err}")),
        _ => Ok(DEFAULT_GITHUB_API_BASE_URL.to_string()),
    }
}

fn build_redactor() -> SecretRedactor {
    let mut redactor = SecretRedactor::new();
    redactor.register_from_env(&[], |key| std::env::var(key).ok());
    redactor
}

fn handle_roster(args: &PoolRosterArgs) -> ExitCode {
    let repo = match resolve_target_repo(args.repo.as_deref()) {
        Ok(repo) => repo,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let output = match build_roster_output(
        &repo,
        args.org.as_deref(),
        args.per_repo,
        args.prefix.as_deref(),
        args.name.as_deref(),
        args.count,
    ) {
        Ok(output) => output,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&output).expect("roster JSON serialization")
        );
    } else {
        print!("{}", format_roster_table(&output));
    }

    ExitCode::SUCCESS
}

async fn handle_provision(args: &PoolProvisionArgs) -> ExitCode {
    let redactor = build_redactor();
    let repo = match resolve_target_repo(args.repo.as_deref()) {
        Ok(repo) => repo,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err));
            return ExitCode::FAILURE;
        }
    };
    let pool_dir = match resolve_pool_dir(&repo, args.per_repo, args.pool_dir.as_deref()) {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err));
            return ExitCode::FAILURE;
        }
    };

    let api_base_url = match resolve_github_api_base_url() {
        Ok(url) => url,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err));
            return ExitCode::FAILURE;
        }
    };

    let mut opts = ProvisionOptions::new(repo, pool_dir);
    opts.org.clone_from(&args.org);
    opts.per_repo = args.per_repo;
    opts.prefix.clone_from(&args.prefix);
    opts.count = args.count;
    opts.name.clone_from(&args.name);
    opts.readonly_only = args.readonly_only;
    opts.skip_readonly = args.skip_readonly;
    opts.dry_run = args.dry_run;
    opts.open_browser = args.open_browser && !args.no_browser;
    opts.skip_install_wait = args.skip_install_wait;
    opts.api_base_url = api_base_url;

    let mut stdout = std::io::stdout();
    match provision_pool(&opts, &redactor, &mut stdout).await {
        Ok(_) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err.to_string()));
            ExitCode::FAILURE
        }
    }
}

fn resolve_status_config_root(
    cwd: &Path,
    explicit_config: Option<&Path>,
    repo: &str,
) -> Option<PathBuf> {
    if explicit_config.is_some() {
        return None;
    }
    let origin_repo = worktree::resolve_origin_repo(cwd).ok()?;
    if !origin_repo.eq_ignore_ascii_case(repo) {
        return None;
    }
    worktree::resolve_repo_root(cwd).ok()
}

async fn handle_status(args: &PoolStatusArgs) -> ExitCode {
    let mut redactor = build_redactor();
    let repo = match resolve_target_repo(args.repo.as_deref()) {
        Ok(repo) => repo,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err));
            return ExitCode::FAILURE;
        }
    };
    let pool_dir = match resolve_pool_dir(&repo, args.per_repo, args.pool_dir.as_deref()) {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err));
            return ExitCode::FAILURE;
        }
    };

    if let Ok(pool) = load_pool_file(&pool_dir, &repo)
        && let Some(token) = pool
            .telemetry
            .as_ref()
            .and_then(|t| t.ingest_token.as_deref())
    {
        redactor.register_str(token);
    }

    let api_base_url = match resolve_github_api_base_url() {
        Ok(url) => url,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err));
            return ExitCode::FAILURE;
        }
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = resolve_status_config_root(&cwd, args.config.as_deref(), &repo);
    let mode = match crate::config_loader::load_config(
        root.as_deref(),
        args.config.as_deref(),
        None,
        true,
        false,
        &CliOverrides::default(),
        None,
    ) {
        Ok(loaded) => loaded.config.checks.github_check_runs.mode,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err.to_string()));
            return ExitCode::FAILURE;
        }
    };
    let report =
        match check_pool_status_with_mode(&api_base_url, &pool_dir, &repo, mode, &redactor).await {
            Ok(report) => report,
            Err(err) => {
                eprintln!("error: {}", redactor.redact(&err.to_string()));
                return ExitCode::FAILURE;
            }
        };

    if args.json {
        let rendered = serde_json::to_string_pretty(&report).expect("status JSON serialization");
        println!("{}", redactor.redact(&rendered));
    } else {
        print!("{}", redactor.redact(&format_pool_status_text(&report)));
    }

    if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

async fn handle_mint(args: &PoolMintArgs) -> ExitCode {
    let redactor = build_redactor();
    let repo = match resolve_target_repo(args.repo.as_deref()) {
        Ok(repo) => repo,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err));
            return ExitCode::FAILURE;
        }
    };
    let pool_dir = match resolve_pool_dir(&repo, args.per_repo, args.pool_dir.as_deref()) {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err));
            return ExitCode::FAILURE;
        }
    };

    let api_base_url = match resolve_github_api_base_url() {
        Ok(url) => url,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err));
            return ExitCode::FAILURE;
        }
    };
    match mint_pool_token_with_base_url(&api_base_url, &pool_dir, &repo, &args.name, &redactor)
        .await
    {
        Ok(token) => {
            println!("{}", token.expose());
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err.to_string()));
            ExitCode::FAILURE
        }
    }
}

fn handle_env(args: &PoolEnvArgs) -> ExitCode {
    let mut redactor = build_redactor();
    if let Some(cli_token) = args.telemetry_ingest_token.as_deref() {
        redactor.register_str(cli_token);
    }

    let repo = match resolve_target_repo(args.repo.as_deref()) {
        Ok(repo) => repo,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err));
            return ExitCode::FAILURE;
        }
    };
    let pool_dir = match resolve_pool_dir(&repo, args.per_repo, args.pool_dir.as_deref()) {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err));
            return ExitCode::FAILURE;
        }
    };

    let pool = match load_pool_file(&pool_dir, &repo) {
        Ok(pool) => pool,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err.to_string()));
            return ExitCode::FAILURE;
        }
    };

    if let Some(pool_token) = pool
        .telemetry
        .as_ref()
        .and_then(|t| t.ingest_token.as_deref())
    {
        redactor.register_str(pool_token);
    }

    let env_api_url = std::env::var("FABRICA_TELEMETRY_API_URL").ok();
    let env_ingest_token = std::env::var("FABRICA_TELEMETRY_INGEST_TOKEN").ok();
    let telemetry = match resolve_pool_telemetry_env(
        args.telemetry_api_url.as_deref(),
        args.telemetry_ingest_token.as_deref(),
        env_api_url.as_deref(),
        env_ingest_token.as_deref(),
        pool.telemetry.as_ref(),
        args.no_telemetry,
    ) {
        Ok(telemetry) => telemetry,
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err.to_string()));
            return ExitCode::FAILURE;
        }
    };

    let read_only_available = pool
        .read_only_app
        .as_ref()
        .is_some_and(|ro| Path::new(&ro.key_file).exists());

    match format_pool_env(
        &pool,
        &repo,
        args.name.as_deref(),
        args.format.into(),
        read_only_available,
        telemetry.as_ref(),
    ) {
        Ok(rendered) => {
            print!("{rendered}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {}", redactor.redact(&err.to_string()));
            ExitCode::FAILURE
        }
    }
}
