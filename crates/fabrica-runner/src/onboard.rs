use crate::config_loader::DEFAULT_CONFIG_REL_PATH;
use crate::init::scaffold_files;
use crate::pool::resolve_pool_dir;
use fabrica_core::config::{CliOverrides, ConfigTrustSource, EnvOverrides, FabricaConfig};
use fabrica_core::governance::{
    CODEOWNERS_CANONICAL_PATH, CodeownersFile, audit_branch_rules, validate_codeowners_owner,
    verify_codeowners_parity,
};
use fabrica_core::init::{InitActionStatus, InitItemReport, starter_config_yml};
use fabrica_core::pool::{
    DEFAULT_POOL_ROSTER_COUNT, POOL_FILE_VERSION, pool_json_path, pool_trusted_agent_logins,
};
use fabrica_core::secret::SecretRedactor;
use fabrica_git::worktree::{resolve_onboarding_origin, resolve_repo_root};
use fabrica_github::gh::GhClient;
use fabrica_github::init::{onboarding_target, preview_setup};
use fabrica_github::pool::load_pool_file;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

pub async fn handle_onboard(allow_stdin: bool) -> ExitCode {
    println!("Preview only: no changes will be made. Readiness is not verified.");
    if !allow_stdin && !io::stdin().is_terminal() {
        eprintln!(
            "onboard requires a terminal; use --stdin for explicit answers or init --dry-run for automation"
        );
        return ExitCode::FAILURE;
    }
    match preview().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("onboard: {message}. No changes made.");
            ExitCode::FAILURE
        }
    }
}

fn ask(prompt: &str) -> Result<String, &'static str> {
    print!("{prompt} ");
    io::stdout().flush().map_err(|_| "cannot display prompt")?;
    let mut answer = String::new();
    if io::stdin()
        .read_line(&mut answer)
        .map_err(|_| "cannot read answer")?
        == 0
    {
        return Err("input ended; preview cancelled");
    }
    if !io::stdin().is_terminal() {
        println!();
    }
    let answer = answer.trim();
    if answer.eq_ignore_ascii_case("cancel") {
        return Err("preview cancelled");
    }
    Ok(answer.to_owned())
}

fn checkout_config(root: &Path, repo: &str) -> Result<FabricaConfig, &'static str> {
    for key in ["FABRICA_REPO", "GH_REPO", "GH_HOST"] {
        let expected = if key == "GH_HOST" { "github.com" } else { repo };
        if let Some(value) = std::env::var_os(key)
            && !value.is_empty()
            && !value.eq_ignore_ascii_case(expected)
        {
            return Err("ambiguous target: check FABRICA_REPO, GH_REPO and GH_HOST against origin");
        }
    }
    let yaml = match std::fs::read_to_string(root.join(DEFAULT_CONFIG_REL_PATH)) {
        Ok(yaml) => yaml,
        Err(err) if err.kind() == io::ErrorKind::NotFound => starter_config_yml(Some(repo)),
        Err(_) => return Err("cannot read .fabrica/config.yml"),
    };
    let config = FabricaConfig::load_from_yaml_str_with_trust_source(
        Some(&yaml),
        ConfigTrustSource::UntrustedLocalFallback,
        &EnvOverrides::default(),
        &CliOverrides::default(),
    )
    .map_err(|_| "invalid .fabrica/config.yml; check the version and settings")?;
    if config
        .repo
        .as_ref()
        .is_some_and(|name| !name.eq_ignore_ascii_case(repo))
    {
        return Err("ambiguous target: .fabrica/config.yml repo differs from origin");
    }
    config
        .check_runner_min_version(
            &semver::Version::parse(env!("CARGO_PKG_VERSION")).expect("package version"),
        )
        .map_err(|_| "upgrade fabrica to satisfy runner.min_version")?;
    Ok(config)
}

fn pool_summary(repo: &str, per_repo: bool) -> Result<String, &'static str> {
    let dir = resolve_pool_dir(repo, per_repo, None)
        .map_err(|_| "set HOME or XDG_CONFIG_HOME for pool discovery")?;
    let scope = if per_repo { "repository" } else { "shared" };
    if !pool_json_path(&dir)
        .try_exists()
        .map_err(|_| "cannot inspect pool.json")?
    {
        return Ok(format!("{scope} pool: not found"));
    }
    let pool = load_pool_file(&dir, repo).map_err(|_| "invalid or unreadable pool.json")?;
    if pool.version != POOL_FILE_VERSION || (per_repo && !pool.repo.eq_ignore_ascii_case(repo)) {
        return Err("check pool.json version and repository binding");
    }
    let agents = pool_trusted_agent_logins(&pool).len();
    let context = if pool.read_only_app.is_some() {
        "recorded"
    } else {
        "missing"
    };
    Ok(format!(
        "{scope} pool: {agents} distinct write login(s), read-only App {context}"
    ))
}

fn owner_plan(root: &Path, cfg: &FabricaConfig) -> Result<String, &'static str> {
    match std::fs::read_to_string(root.join(CODEOWNERS_CANONICAL_PATH)) {
        Ok(text) => {
            let parity = verify_codeowners_parity(
                &CodeownersFile::parse(&text),
                &cfg.merge.require_human_paths,
                None,
                &[],
            );
            Ok(if parity.has_errors() {
                "review .github/CODEOWNERS: local structural coverage incomplete".into()
            } else {
                "preserve .github/CODEOWNERS: local structural coverage found; verify owners online"
                    .into()
            })
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let owner = ask("Human owner for reserved paths (@user or @org/team) [defer]:")?;
            if owner.is_empty() {
                return Ok(
                    "missing .github/CODEOWNERS: choose a human owner for reserved paths".into(),
                );
            }
            let owner = validate_codeowners_owner(&owner)
                .map_err(|_| "expected a human @user or @org/team for CODEOWNERS")?;
            Ok(format!(
                "create scoped .github/CODEOWNERS for {owner} and verify write access"
            ))
        }
        Err(_) => Err("cannot read .github/CODEOWNERS"),
    }
}

fn show_item(item: &InitItemReport) {
    let action = match item.status {
        InitActionStatus::AlreadyExists => "preserve",
        InitActionStatus::WouldCreate if item.category == "backlog_issue" => "create and pin",
        InitActionStatus::WouldCreate => "create",
        InitActionStatus::WouldUpdate => "pin",
        InitActionStatus::Skipped => "skip",
        _ => unreachable!("only successful dry-run reports are displayed"),
    };
    match item.category.as_str() {
        "file" => println!("  {action} {}", item.target),
        "backlog_issue" if item.status == InitActionStatus::WouldCreate => {
            println!("  {action} the central Backlog Issue");
        }
        "backlog_issue" | "backlog_pin" => println!("  {action} Backlog Issue {}", item.target),
        _ => println!("  {action} {}: {}", item.category, item.target),
    }
}

async fn preview() -> Result<(), &'static str> {
    let cwd = std::env::current_dir().map_err(|_| "cannot determine current directory")?;
    let root = resolve_repo_root(&cwd).map_err(|_| "install git and run inside a Git checkout")?;
    let repo = resolve_onboarding_origin(&root)?;
    let cfg = checkout_config(&root, &repo)?;
    let mut redactor = SecretRedactor::new();
    redactor.register_from_env(&[], |key| std::env::var(key).ok());
    let gh = GhClient::new(None, redactor.clone());
    let (operator, branch) = onboarding_target(&gh, &repo).await?;
    let target = format!(
        "Checkout: {}\nRepository: {repo}\nDefault branch: {branch}\nOperator: @{operator}",
        root.to_string_lossy().escape_debug()
    );
    println!("{}", redactor.redact(&target));
    match ask("Preview this target? [y/N]")?
        .to_ascii_lowercase()
        .as_str()
    {
        "yes" | "y" => {}
        _ => return Err("preview cancelled"),
    }

    let files = scaffold_files(&root, Some(&repo), true);
    let setup = preview_setup(&gh, &repo, &cfg.backlog).await?;
    let rules = gh.get_branch_rules(&repo, &branch).await;
    let shared = pool_summary(&repo, false)?;
    let local = pool_summary(&repo, true)?;
    println!("Press Enter to defer a missing decision, or type cancel to stop.");
    let check = if cfg.checks.local_command.is_some() {
        "preserve checks.local_command; verify it locally"
    } else if ask("Local check command (disabled by default; no secrets; not executed) [defer]:")?
        .is_empty()
    {
        "choose a deterministic checks.local_command (starter default: disabled)"
    } else {
        "set checks.local_command to the supplied command (not saved or executed)"
    };
    let owners = owner_plan(&root, &cfg)?;
    println!("\nLocal files:");
    for file in &files {
        show_item(file);
    }
    println!("  {check}\n  {}", redactor.redact(&owners));
    println!("\nGitHub changes:");
    for item in &setup {
        show_item(item);
    }
    if let Ok(rules) = rules {
        let audit = audit_branch_rules(&cfg, &rules);
        if audit.errors.is_empty() {
            println!("  preserve effective default-branch rules; review bypasses and warnings");
        } else {
            println!("  have a human admin review and activate compatible default-branch rules:");
            for error in audit.errors {
                println!("    {error}");
            }
        }
    } else {
        println!("  rules unknown: check repository plan and contents: read access");
    }
    let approvals = cfg.review.required_approvals;
    println!("\nPending operator steps:");
    println!(
        "  Review and merge setup into the default branch; verify CODEOWNERS and policy (required approvals: {approvals}, merge: {:?}).",
        cfg.merge.strategy
    );
    println!("  {shared}\n  {local}");
    println!(
        "  Verify at least {} distinct agent identities (pool default: {DEFAULT_POOL_ROSTER_COUNT}), read-only context access and trusted peers.",
        approvals + 1
    );
    println!(
        "  Check installations with fabrica pool status. Configure isolated Copilot authentication and run fabrica doctor before launch."
    );
    println!("\nPreview only. Nothing saved, provisioned, launched or queued.");
    Ok(())
}
