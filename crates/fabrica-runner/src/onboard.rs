use crate::config_loader::{ConfigSource, DEFAULT_CONFIG_REL_PATH, load_yaml};
use crate::doctor::{CheckStatus, DoctorOptions, run_doctor_with_inputs};
use crate::pool::{resolve_github_api_base_url, resolve_pool_dir};
use fabrica_core::backlog::{DependencySource, parse_backlog_document};
use fabrica_core::config::{
    BacklogBackend, BacklogConfig, CliOverrides, EnvOverrides, FabricaConfig, MergeConfig,
    MergeStrategy,
};
use fabrica_core::governance::{CODEOWNERS_CANONICAL_PATH, validate_codeowners_owner};
use fabrica_core::init::onboard::{
    CONFIG, SetupDecisions, SetupFiles, managed_owners, native_preview, parse_config,
    prepare_owners,
};
use fabrica_core::init::{InitActionStatus, InitItemReport, STARTER_BACKLOG_ISSUE_BODY};
use fabrica_core::pool::{
    DEFAULT_POOL_ROSTER_COUNT, POOL_FILE_VERSION, PoolFile, SPANISH_ROSTER, pool_json_path,
    pool_trusted_agent_logins, shell_quote,
};
use fabrica_core::secret::SecretRedactor;
use fabrica_git::worktree::{resolve_onboarding_origin, resolve_repo_root};
use fabrica_github::gh::{GhClient, SystemGhExecutor};
use fabrica_github::init::onboard::{
    BODY, BRANCH, DependencyPlan, Governance, RepositorySetup, TITLE,
};
use fabrica_github::init::{OnboardingTarget, onboarding_target, preview_setup};
use fabrica_github::pool::onboard::IdentityPlan;
use fabrica_github::pool::{ProvisionOptions, load_pool_file};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

pub async fn handle_onboard(allow_stdin: bool) -> ExitCode {
    println!(
        "Preview only until each separate confirmation. Readiness is not verified until online doctor passes for all selected agents."
    );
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

fn recheck_checkout(root: &Path, repo: &str) -> Result<(), &'static str> {
    if resolve_onboarding_origin(root)? != repo {
        return Err("origin changed since preview");
    }
    check_checkout(root, repo)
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
        "Setup PR pending; governance, identities and launch are not verified. Review https://github.com/{repo}/pull/{number} and rerun `fabrica onboard` after merge."
    );
}

async fn show_native(
    gh: &GhClient,
    repo: &str,
    setup: &RepositorySetup,
    redactor: &mut SecretRedactor,
) -> Result<bool, &'static str> {
    let yaml = setup.existing.get(CONFIG);
    let cfg = load_yaml(
        yaml.map(String::as_str),
        ConfigSource::GitHubCommit(setup.base.clone()),
        &EnvOverrides::default(),
        &CliOverrides::default(),
    )
    .map_err(|_| "check the default branch .fabrica/config.yml and required CI contexts")?
    .config;
    redactor.register_from_env(&cfg.observability.extra_secret_env_vars, |key| {
        std::env::var(key).ok()
    });
    let probe = cfg.backlog.backend == BacklogBackend::Issue
        && cfg.backlog.dependency_source != DependencySource::Table;
    let graph = if probe {
        gh.probe_work_graph_capabilities(repo).await.ok()
    } else {
        None
    };
    let basis = if yaml.is_some() {
        "default branch with runtime defaults for omitted settings"
    } else {
        "runtime defaults; no merged config yet"
    };
    println!("\nNative GitHub preview ({basis}; not a readiness check):");
    for line in native_preview(&cfg, graph.as_ref()) {
        println!("  {line}");
    }
    match graph {
        None if probe => Err("cannot preview dependencies; check Issues read access"),
        Some(caps) if caps.blocked_by => Ok(true),
        Some(_) if cfg.backlog.dependency_source == DependencySource::Native => {
            Err("native dependencies required but blocked_by is unavailable")
        }
        _ => Ok(false),
    }
}

fn show_policy_preview(
    target: &OnboardingTarget,
    setup: &RepositorySetup,
    files: &SetupFiles,
    choices: &SetupDecisions,
    cfg: &FabricaConfig,
    redactor: &SecretRedactor,
) {
    if setup.existing.get(CODEOWNERS_CANONICAL_PATH) == files.get(CODEOWNERS_CANONICAL_PATH) {
        println!(
            "  CODEOWNERS: structural coverage verified; GitHub owner access pending merged verification."
        );
    } else {
        println!(
            "  CODEOWNERS: change needed - review scoped coverage in the setup PR; verify owners after merge."
        );
    }
    match &setup.rules {
        Err(reason) => println!("  {reason}"),
        Ok(rules) if rules.is_empty() => println!(
            "  Rulesets: change needed - no active default-branch rules; have an administrator review and activate protection after merge."
        ),
        Ok(rules) => {
            let mut audit = choices.preview_rules(cfg, rules);
            target.audit_merge_method(cfg.merge.strategy, &mut audit);
            if audit.errors.is_empty() {
                println!(
                    "  Rulesets: already effective for the proposed requirements; preserve existing protections."
                );
            } else {
                println!(
                    "  Rulesets: change needed - ask an administrator to reconcile active policy without weakening protection:"
                );
            }
            for detail in audit.errors.iter().chain(&audit.warnings) {
                println!("    {}", redactor.redact(detail).escape_debug());
            }
        }
    }
}

fn show_governance(report: &Governance, redactor: &SecretRedactor) -> Result<(), &'static str> {
    for message in report
        .audit
        .details
        .iter()
        .chain(&report.audit.errors)
        .chain(&report.audit.warnings)
    {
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

async fn backfill(
    gh: &GhClient,
    root: &Path,
    repo: &str,
    target: &OnboardingTarget,
    setup: &RepositorySetup,
    plan: DependencyPlan<'_>,
) -> Result<(), &'static str> {
    let required = plan.native_required();
    let skipped = plan.has_skipped();
    if plan.has_missing() {
        if !required {
            println!("Type skip to keep using Markdown prerequisites without backfilling.");
        }
        let answer =
            ask("Create only the proposed native blocked_by links (Issues write access)? [y/N]")?;
        match answer.to_ascii_lowercase().as_str() {
            "y" | "yes" => {}
            "skip" if !required => {
                println!("Dependency backfill deferred; no links written.");
                return Ok(());
            }
            _ => return Err("dependency backfill declined; no links written"),
        }
        recheck_checkout(root, repo)?;
        setup.check_target(gh, repo, target).await?;
        plan.apply(gh, |line| println!("{line}")).await?;
        if !skipped {
            println!("Dependency backfill verified.");
        }
    }
    if skipped && required {
        return Err(
            "native mode ignores table prerequisites; resolve skipped entries before launch",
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
        recheck_checkout(root, repo)?;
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
    let api_base_url = resolve_github_api_base_url().map_err(|_| "invalid GitHub API URL")?;
    opts.api_base_url.clone_from(&api_base_url);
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
        recheck_checkout(root, repo)?;
        let current = setup.governance(gh, repo, target).await?;
        show_governance(&current, redactor)?;
        if current.plan.is_some() {
            return Err("restore default-branch protection before changing identities");
        }
    }
    let pool = plan.apply(cfg, redactor, |line| println!("{line}")).await?;
    recheck_checkout(root, repo)?;
    let report = setup.governance(gh, repo, target).await?;
    show_governance(&report, redactor)?;
    if report.plan.is_some() {
        return Err("default-branch protection is no longer active; restore it before launch");
    }
    let backlog = verify_backlog(gh, repo, &cfg.backlog).await?;
    let blocks = verify_agents(
        root,
        setup,
        &target.default_branch,
        &pool,
        backlog,
        &api_base_url,
        redactor,
    )
    .await?;
    setup.check_target(gh, repo, target).await?;
    println!(
        "\nLaunch ready: online doctor passed for every selected agent on {repo}.\n\
         Pinned Backlog: https://github.com/{repo}/issues/{backlog}\n\
         To queue the first issue, open a work item, triage it and remove needs-triage. Under the Backlog lock, insert a row in priority order. For example, for unblocked issue 42:\n\
         | 42 | #42 Update CLI help | cli | | Ready for implementation | None |\n\
         Nothing queued or started. Run each block in a separate shell on this host.\n{blocks}"
    );
    Ok(())
}

async fn verify_backlog(
    gh: &GhClient,
    repo: &str,
    cfg: &BacklogConfig,
) -> Result<u64, &'static str> {
    let backlog = gh
        .discover_backlog_issue(repo, cfg.issue, &cfg.label)
        .await
        .map_err(|_| "check the configured Backlog Issue and its label")?;
    if !gh
        .is_issue_pinned(repo, backlog)
        .await
        .map_err(|_| "cannot verify the Backlog Issue pin")?
    {
        return Err("restore the Backlog Issue pin before launch");
    }
    let Ok((issue, _)) = gh.get_issue_uncached(repo, backlog).await else {
        eprintln!("Cannot read pinned Backlog Issue {repo}#{backlog}.");
        return Err("check GitHub connectivity and Issues read access");
    };
    if let Err(error) =
        parse_backlog_document(issue.body.as_deref().unwrap_or_default(), Some(repo))
    {
        eprintln!(
            "Invalid table in pinned Backlog Issue {repo}#{backlog} ({}).",
            error.reason_code()
        );
        return Err(
            "under the Backlog lock, repair the Markdown table so it has a valid separator and the required columns: #, Work item, Subsystems, Owner, Outcome, Prerequisite",
        );
    }
    Ok(backlog)
}

fn launch_block(
    repo: &str,
    name: &str,
    env: &BTreeMap<&str, &str>,
    redactor: &SecretRedactor,
) -> Result<String, &'static str> {
    if redactor.redact(name) != name {
        return Err("remove secrets from the selected name");
    }
    let mut block = format!(
        "\n{name}\n```sh\n(\n  set -eu\n  unset GH_TOKEN GITHUB_TOKEN FABRICA_GITHUB_READ_TOKEN\n"
    );
    if !env.contains_key("COPILOT_HOME") {
        block.push_str("  unset COPILOT_HOME\n  : \"${COPILOT_GITHUB_TOKEN:?Supply a separate Copilot token in this shell}\"\n  export COPILOT_GITHUB_TOKEN\n");
    }
    for (key, value) in env {
        if value.contains(char::is_control)
            || value.contains("```")
            || redactor.redact(value) != *value
        {
            return Err("remove secrets or unsupported characters from launch paths");
        }
        let _ = writeln!(block, "  export {key}={}", shell_quote(value));
    }
    let template = format!("fabrica-{}-{name}.XXXXXXXX", repo.replace('/', "-"));
    let _ = writeln!(
        block,
        "  checkout=$(mktemp -d \"$HOME\"/{}) &&\n  git clone -- {} \"$checkout\" &&\n  cd \"$checkout\" &&\n  fabrica run --repo {}\n)\n```",
        shell_quote(&template),
        shell_quote(&format!("https://github.com/{repo}.git")),
        shell_quote(repo)
    );
    Ok(block)
}

async fn verify_agents(
    root: &Path,
    setup: &RepositorySetup,
    branch: &str,
    pool: &PoolFile,
    backlog: u64,
    api_base_url: &str,
    redactor: &SecretRedactor,
) -> Result<String, &'static str> {
    let opts = DoctorOptions {
        repo_dir: root.into(),
        explicit_config: None,
        cli_overrides: CliOverrides::default(),
        prefer_origin_main: false,
        refresh_remote: false,
        offline: false,
    };
    let yaml = setup
        .existing
        .get(CONFIG)
        .ok_or("merge .fabrica/config.yml first")?;
    let context = pool
        .read_only_app
        .as_ref()
        .ok_or("restore the read-only App")?;
    let home = std::env::var("COPILOT_HOME")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut blocks = String::new();
    let mut warnings = BTreeMap::<_, Vec<String>>::new();
    let mut failed = false;
    for (name, agent) in &pool.agents {
        let peers = pool
            .agents
            .iter()
            .filter(|(key, _)| *key != name)
            .map(|(_, app)| format!("{}[bot]", app.app_slug))
            .collect::<Vec<_>>()
            .join(",");
        let mut env = BTreeMap::from([
            ("FABRICA_REPO", pool.repo.as_str()),
            ("FABRICA_AGENT_APP_ID", agent.app_id.as_str()),
            ("FABRICA_AGENT_APP_KEY_FILE", agent.key_file.as_str()),
            ("FABRICA_GITHUB_READ_APP_ID", context.app_id.as_str()),
            (
                "FABRICA_GITHUB_READ_APP_KEY_FILE",
                context.key_file.as_str(),
            ),
            ("FABRICA_TRUSTED_AGENT_LOGINS", peers.as_str()),
        ]);
        if let Some(home) = home.as_deref() {
            env.insert("COPILOT_HOME", home);
        }
        let lookup = |key: &str| match key {
            "COPILOT_GITHUB_TOKEN" => std::env::var(key).ok(),
            _ => env.get(key).map(|v| (*v).to_owned()),
        };
        let config = load_yaml(
            Some(yaml),
            ConfigSource::GitHubCommit(setup.base.clone()),
            &EnvOverrides::from_lookup(lookup).map_err(|_| "check selected peer logins")?,
            &opts.cli_overrides,
        )
        .map_err(|_| "check merged config and selected peer logins")?;
        let outcome =
            run_doctor_with_inputs(&opts, SystemGhExecutor, lookup, Some(config), api_base_url)
                .await;
        let report = outcome.report;
        let login = format!("{}[bot]", agent.app_slug);
        for check in report.checks {
            if check.status == CheckStatus::Pass {
                continue;
            }
            // The identity preview routes upgrades to the actual App owner and installation.
            let detail = match (check.name.as_str(), &check.status) {
                ("checks_write", _) => {
                    format!("@{login}: checks: write missing; no Check Run publication")
                }
                ("statuses_read", _) => {
                    format!("@{login}: statuses: read missing; legacy statuses may be unavailable")
                }
                ("read_only_github_credential", CheckStatus::Warn) => format!(
                    "@{}[bot]: statuses: read missing for read-only context",
                    context.app_slug
                ),
                _ => check.detail,
            };
            let detail = redactor.redact(&outcome.redactor.redact(&detail));
            if check.status == CheckStatus::Warn {
                warnings
                    .entry((check.name, detail))
                    .or_default()
                    .push(redactor.redact(name));
            } else {
                eprintln!(
                    "doctor failed for {} ({}): {}",
                    redactor.redact(name),
                    check.name,
                    detail.escape_debug()
                );
            }
        }
        if !report.ok {
            failed = true;
        } else if !report
            .actor_login
            .as_ref()
            .is_some_and(|actor| actor.eq_ignore_ascii_case(&login))
            || report.default_branch.as_deref() != Some(branch)
            || report.backlog_issue != Some(backlog)
        {
            eprintln!(
                "doctor for {name} disagrees with the selected App, default branch or pinned Backlog"
            );
            failed = true;
        } else if [&agent.key_file, &context.key_file]
            .into_iter()
            .chain(home.iter())
            .any(|p| !Path::new(p).is_absolute() || p.trim() != p)
        {
            eprintln!("Use absolute App key and COPILOT_HOME paths for {name}");
            failed = true;
        } else {
            match launch_block(&pool.repo, name, &env, redactor) {
                Ok(block) => blocks.push_str(&block),
                Err(reason) => {
                    eprintln!(
                        "Cannot prepare launch for {}: {reason}",
                        redactor.redact(name)
                    );
                    failed = true;
                }
            }
        }
    }
    for ((check, detail), names) in warnings {
        eprintln!(
            "doctor warning for {} ({check}): {}",
            names.join(", "),
            detail.escape_debug()
        );
    }
    if failed {
        return Err("fix the reported preflight checks and select the same pool and names");
    }
    Ok(blocks)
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
    println!(
        "Default branch commit: {}. Type cancel to stop.",
        repo_setup.base
    );
    let supports_dependencies = show_native(&gh, &repo, &repo_setup, &mut redactor).await?;
    if let Some(number) = repo_setup.pull {
        review(&repo, number);
        return Ok(());
    }
    if let Err(err) = repo_setup.rules
        && repo_setup.existing.contains_key(CONFIG)
    {
        return Err(err);
    }
    let shared = pool_summary(&repo, false, &mut redactor)?;
    let local = pool_summary(&repo, true, &mut redactor)?;
    let source = repo_setup.pending.as_ref().unwrap_or(&repo_setup.existing);
    let mut choices = SetupDecisions::discover(
        &repo,
        source.get(CONFIG).map(String::as_str),
        repo_setup.rules.as_deref().unwrap_or_default(),
    )?;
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
    show_policy_preview(&target, &repo_setup, &files, &choices, &cfg, &redactor);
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
    }
    if cfg.backlog.backend == BacklogBackend::ProjectV2 {
        return Err("project_v2 cannot launch on this runner; review the backlog backend manually");
    }
    cfg.merge.check_runner_support()?;
    let dependencies = if supports_dependencies {
        let plan = DependencyPlan::preview(&gh, &repo, &cfg.backlog, &setup).await?;
        if let Some(plan) = &plan {
            for line in plan.preview_lines() {
                println!("{line}");
            }
            if plan.has_missing() && files != repo_setup.existing {
                println!(
                    "  Review links again after merging the setup PR; no dependency writes on this run."
                );
            }
        }
        plan
    } else {
        None
    };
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
        "  Select identities after governance verification. Configure isolated Copilot authentication for online doctor."
    );
    if files == repo_setup.existing
        && setup.iter().all(|item| {
            matches!(
                item.status,
                InitActionStatus::AlreadyExists | InitActionStatus::Skipped
            )
        })
    {
        println!("Repository setup already configured.");
    } else {
        if !matches!(
            ask("Apply only the proposed repository setup above? [y/N]")?
                .to_ascii_lowercase()
                .as_str(),
            "y" | "yes"
        ) {
            return Err("setup cancelled; no changes made");
        }
        recheck_checkout(&root, &repo)?;
        if let Some(number) = repo_setup
            .apply(&gh, &repo, &target, &files, &cfg.backlog, &setup)
            .await
            .inspect_err(|_| {
                eprintln!("Setup incomplete; recheck labels, Backlog pin and setup branch on rerun. Confirmed changes are not rolled back.");
            })?
        {
            review(&repo, number);
            return Ok(());
        }
        println!("GitHub setup applied; no repository file changes needed.");
    }
    if let Some(plan) = dependencies {
        backfill(&gh, &root, &repo, &target, &repo_setup, plan).await?;
    }
    governance(&gh, &root, &repo, &target, &repo_setup, &redactor).await?;
    identities(&gh, &root, &repo, &target, &repo_setup, &cfg, &redactor).await
}
