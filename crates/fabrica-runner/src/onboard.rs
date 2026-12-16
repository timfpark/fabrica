use crate::config_loader::DEFAULT_CONFIG_REL_PATH;
use crate::pool::{resolve_github_api_base_url, resolve_pool_dir};
use fabrica_core::config::{FabricaConfig, MergeConfig, MergeStrategy};
use fabrica_core::governance::{audit_branch_rules, validate_codeowners_owner};
use fabrica_core::init::onboard::{
    CONFIG, SetupDecisions, SetupFiles, managed_owners, parse_config, prepare_owners,
};
use fabrica_core::init::{InitActionStatus, InitItemReport, STARTER_BACKLOG_ISSUE_BODY};
use fabrica_core::pool::{
    DEFAULT_POOL_ROSTER_COUNT, POOL_FILE_VERSION, SPANISH_ROSTER, pool_json_path,
    pool_trusted_agent_logins,
};
use fabrica_core::secret::SecretRedactor;
use fabrica_git::worktree::{resolve_onboarding_origin, resolve_repo_root};
use fabrica_github::gh::GhClient;
use fabrica_github::init::onboard::{
    BODY, BRANCH, Governance, RepositorySetup, TITLE, rules_read_error,
};
use fabrica_github::init::{OnboardingTarget, onboarding_target, preview_setup};
use fabrica_github::pool::onboard::IdentityPlan;
use fabrica_github::pool::{ProvisionOptions, load_pool_file};
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

pub async fn handle_onboard(allow_stdin: bool) -> ExitCode {
    println!("Preview only until each separate confirmation. Readiness is not verified.");
    if !allow_stdin && !io::stdin().is_terminal() {
        eprintln!(
            "onboard requires a terminal; use --stdin for explicit answers or init --dry-run for automation"
        );
        return ExitCode::FAILURE;
    }
    match onboard().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!(
                "onboard: {message}. Correct any outstanding steps and rerun `fabrica onboard`."
            );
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
    if answer.contains(char::is_control) {
        return Err("control characters are not allowed in setup answers");
    }
    if answer.eq_ignore_ascii_case("cancel") {
        return Err("preview cancelled");
    }
    Ok(answer.to_owned())
}

fn check_checkout(root: &Path, repo: &str) -> Result<(), &'static str> {
    for key in ["FABRICA_REPO", "GH_REPO", "GH_HOST"] {
        let expected = if key == "GH_HOST" { "github.com" } else { repo };
        if let Some(value) = std::env::var_os(key)
            && !value.is_empty()
            && !value.eq_ignore_ascii_case(expected)
        {
            return Err("ambiguous target: check FABRICA_REPO, GH_REPO and GH_HOST against origin");
        }
    }
    match std::fs::read_to_string(root.join(DEFAULT_CONFIG_REL_PATH)) {
        Ok(yaml) => {
            parse_config(&yaml, repo)?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err("cannot read .fabrica/config.yml"),
    }
    Ok(())
}

fn pool_summary(
    repo: &str,
    per_repo: bool,
    redactor: &mut SecretRedactor,
) -> Result<String, &'static str> {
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
    if let Some(token) = pool
        .telemetry
        .as_ref()
        .and_then(|t| t.ingest_token.as_deref())
    {
        redactor.register_str(token);
    }
    let names = pool
        .agents
        .iter()
        .map(|(key, app)| format!("{} ({key})", app.display_name))
        .collect::<Vec<_>>()
        .join(", ");
    let context = if pool.read_only_app.is_some() {
        "recorded"
    } else {
        "missing"
    };
    Ok(format!(
        "{scope} pool: {agents} distinct write login(s), read-only App {context}; names: {}",
        redactor.redact(&names).escape_debug()
    ))
}

fn collect(choices: &mut SetupDecisions) -> Result<(), &'static str> {
    let list = |answer: &str| {
        answer
            .split(',')
            .map(|s| s.trim().to_string())
            .collect::<Vec<_>>()
    };
    if choices.check.is_none() {
        choices.check = Some(ask("Local check command (no secrets; not executed):")?);
    }
    if choices.contexts.is_none() {
        let answer = ask("Required CI contexts (comma-separated; Enter for none):")?;
        choices.contexts = Some(if answer.is_empty() {
            Vec::new()
        } else {
            list(&answer)
        });
    }
    if choices.approvals.is_none() {
        choices.approvals = Some(match ask("Required approvals (1 or 2) [1]:")?.as_str() {
            "" | "1" => 1,
            "2" => 2,
            _ => return Err("choose one or two approvals"),
        });
    }
    if choices.strategy.is_none() {
        choices.strategy = Some(
            match ask("Merge method (squash, merge, rebase) [squash]:")?.as_str() {
                "" | "squash" => MergeStrategy::Squash,
                "merge" => MergeStrategy::Merge,
                "rebase" => MergeStrategy::Rebase,
                _ => return Err("expected squash, merge or rebase"),
            },
        );
    }
    if choices.paths.is_none() {
        let defaults = MergeConfig::default().require_human_paths;
        let answer = ask(&format!(
            "Reserved paths (comma-separated) [{}]:",
            defaults.join(", ")
        ))?;
        choices.paths = Some(if answer.is_empty() {
            defaults
        } else {
            list(&answer)
        });
    }
    Ok(())
}

fn show_files(
    existing: &SetupFiles,
    proposed: &SetupFiles,
    redactor: &SecretRedactor,
) -> Result<(), &'static str> {
    println!("\nRepository files (default branch, not your local edits):");
    for (path, text) in proposed {
        let before = existing.get(path);
        if before == Some(text) {
            println!("  preserve {path}");
            continue;
        }
        let serialized = serde_json::json!(text).to_string();
        if redactor.redact(text) != *text || redactor.redact(&serialized) != serialized {
            return Err("remove secrets from the proposed files before setup");
        }
        let action = if before.is_some() { "update" } else { "create" };
        println!("  {action} {path}");
        let old = before.map_or("", String::as_str);
        let prefix = old
            .split_inclusive('\n')
            .zip(text.split_inclusive('\n'))
            .take_while(|(a, b)| a == b)
            .map(|(line, _)| line.len())
            .sum::<usize>();
        let suffix = old[prefix..]
            .split_inclusive('\n')
            .rev()
            .zip(text[prefix..].split_inclusive('\n').rev())
            .take_while(|(a, b)| a == b)
            .map(|(line, _)| line.len())
            .sum::<usize>();
        println!("  @@ line {} @@", old[..prefix].lines().count() + 1);
        for (sign, source) in [('-', old), ('+', text)] {
            for line in source[prefix..source.len() - suffix].split_inclusive('\n') {
                let content = line.strip_suffix('\n').unwrap_or(line);
                let redacted = redactor.redact(content);
                if redacted.contains(char::is_control) {
                    println!("{sign}{}", redacted.escape_debug());
                } else {
                    println!("{sign}{redacted}");
                }
                if !line.ends_with('\n') {
                    println!("\\ No newline at end of file");
                }
            }
        }
    }
    Ok(())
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
        "backlog_issue" if item.status == InitActionStatus::WouldCreate => {
            println!(
                "  {action} the central Backlog Issue: {}\n{STARTER_BACKLOG_ISSUE_BODY}",
                item.message
            );
        }
        "label" if item.status == InitActionStatus::WouldCreate => {
            println!("  create label: {} ({})", item.target, item.message);
        }
        "backlog_issue" | "backlog_pin" => println!("  {action} Backlog Issue {}", item.target),
        _ => println!("  {action} {}: {}", item.category, item.target),
    }
}

fn review(repo: &str, number: u64) {
    println!(
        "Review https://github.com/{repo}/pull/{number} and rerun `fabrica onboard` after merge."
    );
}

fn show_governance(report: &Governance, redactor: &SecretRedactor) -> Result<(), &'static str> {
    for message in report.audit.errors.iter().chain(&report.audit.warnings) {
        let safe = redactor.redact(message);
        println!("  {}", safe.escape_debug());
    }
    if let Some(plan) = &report.plan {
        let json = serde_json::to_string_pretty(plan).map_err(|_| "cannot render Ruleset")?;
        if redactor.redact(&json) != json {
            return Err("remove secrets from the required CI contexts before activation");
        }
        println!("No active protection. Canonical Ruleset plan:\n{json}");
    }
    if !report.audit.errors.is_empty() {
        return Err(
            "have an administrator reconcile repository and inherited policy without weakening review",
        );
    }
    Ok(())
}

async fn governance(
    gh: &GhClient,
    root: &Path,
    repo: &str,
    target: &OnboardingTarget,
    setup: &RepositorySetup,
    redactor: &SecretRedactor,
) -> Result<(), &'static str> {
    let report = setup.governance(gh, repo, target).await?;
    show_governance(&report, redactor)?;
    if let Some(plan) = report.plan {
        if !matches!(
            ask("Create and activate this Ruleset as a human administrator (administration: write)? [y/N]")?
                .to_ascii_lowercase().as_str(),
            "y" | "yes"
        ) {
            return Err("activation cancelled; ask a repository administrator to activate the reviewed policy");
        }
        if resolve_onboarding_origin(root)? != repo {
            return Err("origin changed since preview");
        }
        check_checkout(root, repo)?;
        let verified = setup.activate(gh, repo, target, &plan).await?;
        show_governance(&verified, redactor)?;
        if verified.plan.is_some() {
            return Err("Ruleset not active after creation; inspect default-branch enforcement");
        }
    }
    println!(
        "Governance verified: merged CODEOWNERS and active default-branch rules at {}.",
        setup.base
    );
    Ok(())
}

async fn identities(
    gh: &GhClient,
    root: &Path,
    repo: &str,
    target: &OnboardingTarget,
    setup: &RepositorySetup,
    cfg: &FabricaConfig,
    redactor: &SecretRedactor,
) -> Result<(), &'static str> {
    println!("GitHub App identities for {repo}. Copilot sign-in is separate.");
    let per_repo = match ask("Choose a pool (shared, repository, or later) [shared]:")?.as_str() {
        "" | "shared" => false,
        "repository" => true,
        "later" => {
            println!("Identities pending; rerun `fabrica onboard` to resume.");
            return Ok(());
        }
        _ => return Err("choose shared, repository or later"),
    };
    let dir =
        resolve_pool_dir(repo, per_repo, None).map_err(|_| "cannot resolve pool directory")?;
    if !dir.is_absolute() || dir.starts_with(root) {
        return Err("use an absolute pool directory outside the checkout");
    }
    let mut opts = ProvisionOptions::new(repo, dir);
    opts.per_repo = per_repo;
    opts.org = target.organization().map(str::to_owned);
    opts.api_base_url = resolve_github_api_base_url().map_err(|_| "invalid GitHub API URL")?;
    let roster = SPANISH_ROSTER
        .iter()
        .map(|r| r.name)
        .collect::<Vec<_>>()
        .join(", ");
    println!("Reuse recorded names or provision missing roster Apps: {roster}");
    let names = ask("Write identities (comma-separated, e.g. Alejandro,Beatriz,Carlos):")?;
    let plan = IdentityPlan::preview(opts, &names, cfg, redactor).await?;
    println!("Identity preview for {repo} (existing keys and other repositories stay unchanged):");
    plan.describe(redactor, |line| println!("{line}"));
    if plan.needs_changes()? {
        println!(
            "Use a GitHub administrator's browser. Add only {repo}; retain all existing repository selections."
        );
        if !matches!(
            ask("Proceed with only these App registrations and installation steps? [y/N]")?
                .to_ascii_lowercase()
                .as_str(),
            "y" | "yes"
        ) {
            return Err("identity setup cancelled; no pool changes made");
        }
        if resolve_onboarding_origin(root)? != repo {
            return Err("origin changed since preview");
        }
        check_checkout(root, repo)?;
        setup.check_target(gh, repo, target).await?;
        plan.apply(cfg, redactor, |line| println!("{line}")).await?;
    }
    println!(
        "Selected write identities and read-only context verified for {repo}. Configure trusted peers and isolated Copilot sign-in, then run `fabrica doctor` separately. Launch readiness is not verified."
    );
    Ok(())
}

async fn onboard() -> Result<(), &'static str> {
    let cwd = std::env::current_dir().map_err(|_| "cannot determine current directory")?;
    let root = resolve_repo_root(&cwd).map_err(|_| "install git and run inside a Git checkout")?;
    let repo = resolve_onboarding_origin(&root)?;
    check_checkout(&root, &repo)?;
    let mut redactor = SecretRedactor::new();
    redactor.register_from_env(&[], |key| std::env::var(key).ok());
    let gh = GhClient::new(None, redactor.clone());
    let target = onboarding_target(&gh, &repo).await?;
    let (operator, branch) = (&target.operator, &target.default_branch);
    let display = format!(
        "Checkout: {}\nRepository: {repo}\nDefault branch: {branch}\nOperator: @{operator}",
        root.to_string_lossy().escape_debug()
    );
    println!("{}", redactor.redact(&display));
    match ask("Preview this target? [y/N]")?
        .to_ascii_lowercase()
        .as_str()
    {
        "yes" | "y" => {}
        _ => return Err("preview cancelled"),
    }

    let repo_setup = RepositorySetup::inspect(&gh, &repo, branch).await?;
    if let Some(number) = repo_setup.pull {
        review(&repo, number);
        return Ok(());
    }
    let rules = gh.get_branch_rules(&repo, branch).await;
    if let Err(err) = &rules
        && repo_setup.existing.contains_key(CONFIG)
    {
        return Err(rules_read_error(err));
    }
    let shared = pool_summary(&repo, false, &mut redactor)?;
    let local = pool_summary(&repo, true, &mut redactor)?;
    let source = repo_setup.pending.as_ref().unwrap_or(&repo_setup.existing);
    let mut choices = SetupDecisions::discover(
        &repo,
        source.get(CONFIG).map(String::as_str),
        rules.as_deref().unwrap_or_default(),
    )?;
    println!(
        "Default branch commit: {}. Type cancel to stop.",
        repo_setup.base
    );
    collect(&mut choices)?;
    let (mut files, cfg) = choices.prepare(&repo, &repo_setup.existing)?;
    let paths = &cfg.merge.require_human_paths;
    if !prepare_owners(&mut files, paths, &managed_owners(source)?)? {
        let owner = ask("Human owner for reserved paths (@user or @org/team):")?;
        let owner = validate_codeowners_owner(&owner)
            .map_err(|_| "expected a human @user or @org/team for CODEOWNERS")?;
        prepare_owners(&mut files, paths, &[owner])?;
    }
    repo_setup.validate(&files)?;
    let setup = preview_setup(&gh, &repo, &cfg.backlog).await?;
    show_files(&repo_setup.existing, &files, &redactor)?;
    println!("  CODEOWNERS structural coverage verified; confirm write access online.");
    println!(
        "  Required CI contexts: {}",
        redactor.redact(&serde_json::json!(choices.contexts).to_string())
    );
    println!("\nGitHub changes:");
    for item in &setup {
        show_item(item);
    }
    if files != repo_setup.existing {
        let action = if repo_setup.pending.is_some() {
            "reuse"
        } else {
            "create"
        };
        println!("  {action} {BRANCH} from {branch}; open PR against {branch}: {TITLE}\n  {BODY}");
        if let Ok(rules) = rules {
            let audit = audit_branch_rules(&cfg, &rules);
            if audit.errors.is_empty() {
                println!("  review effective rules and required checks after merge");
            } else {
                println!(
                    "  have a human admin review and activate compatible default-branch rules:"
                );
                for error in audit.errors {
                    println!("    {error}");
                }
            }
        } else {
            println!("  rules unknown: check repository plan and contents: read access");
        }
    }
    let approvals = cfg.review.required_approvals;
    println!("\nPending operator steps:");
    println!(
        "  Verify CODEOWNERS and policy on the default branch (required approvals: {approvals}, merge: {:?}).",
        cfg.merge.strategy
    );
    println!("  {shared}\n  {local}");
    println!(
        "  Verify at least {} distinct agent identities (pool default: {DEFAULT_POOL_ROSTER_COUNT}), read-only context access and trusted peers.",
        approvals + 1
    );
    println!(
        "  Select identities after governance verification. Configure isolated Copilot authentication and run fabrica doctor before launch."
    );
    if files == repo_setup.existing
        && setup.iter().all(|item| {
            matches!(
                item.status,
                InitActionStatus::AlreadyExists | InitActionStatus::Skipped
            )
        })
    {
        println!("Repository setup already configured. Checking governance.");
    } else {
        if !matches!(
            ask("Apply only the proposed repository setup above? [y/N]")?
                .to_ascii_lowercase()
                .as_str(),
            "y" | "yes"
        ) {
            return Err("setup cancelled; no changes made");
        }
        if resolve_onboarding_origin(&root)? != repo {
            return Err("origin changed since preview");
        }
        check_checkout(&root, &repo)?;
        if let Some(number) = repo_setup
            .apply(&gh, &repo, &target, &files, &cfg.backlog, &setup)
            .await?
        {
            review(&repo, number);
            return Ok(());
        }
        println!("GitHub setup applied; no repository file changes needed.");
    }
    governance(&gh, &root, &repo, &target, &repo_setup, &redactor).await?;
    identities(&gh, &root, &repo, &target, &repo_setup, &cfg, &redactor).await
}
