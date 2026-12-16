use crate::cli::{InitArgs, RulesetEnforcementArg};
use crate::config_loader::load_config;
use fabrica_core::config::CliOverrides;
use fabrica_core::governance::{
    DEFAULT_BRANCH_RULESET_NAME, RulesetEnforcement, RulesetOptions, RulesetPayload,
    build_default_branch_ruleset,
};
use fabrica_core::init::{InitActionStatus, InitItemReport, InitReport, starter_repository_files};
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_git::worktree;
use fabrica_github::gh::{GhClient, GhError};
use fabrica_github::init::provision_github_repository;
use std::path::PathBuf;

pub enum InitOutcome {
    Ruleset(RulesetPayload),
    Report(InitReport, SecretRedactor),
}

async fn provision_ruleset(
    gh: &GhClient,
    repo: &str,
    payload: &RulesetPayload,
    dry_run: bool,
) -> InitItemReport {
    let result = match gh.whoami().await {
        Ok((actor, _)) if !actor.is_bot => gh.upsert_repo_ruleset(repo, payload, dry_run).await,
        Ok(_) => Err(GhError::RulesetProvisioning(
            "use a human administrator, not a bot",
        )),
        Err(err) => Err(err),
    };
    let (status, message) = match result {
        Ok(status) => (status, format!("default-branch protection for {repo}")),
        Err(err) => {
            let hint = match err {
                GhError::ApiStatus {
                    status_code: 403, ..
                } => {
                    "use a human administrator with administration: write; private repositories require GitHub Pro, Team, or Enterprise"
                }
                GhError::ApiStatus {
                    status_code: 422, ..
                } => {
                    "check the payload and remove --include-conventional-commits or --ruleset-enforcement evaluate outside Enterprise"
                }
                _ => "verify operator credentials and repository settings",
            };
            (
                InitActionStatus::Failed,
                format!("{err}; {hint}, or use --print-ruleset for manual setup"),
            )
        }
    };
    InitItemReport {
        category: "ruleset".into(),
        target: DEFAULT_BRANCH_RULESET_NAME.into(),
        status,
        message,
    }
}

/// Executes `fabrica init`: idempotently provisions ADR 0002 GitHub labels, central Backlog
/// Issue, `.github/ISSUE_TEMPLATE/`, and starter `.fabrica/config.yml` (ADR 0005).
pub async fn run_init(args: &InitArgs) -> Result<InitOutcome, String> {
    let mut redactor = SecretRedactor::new();
    redactor.register_from_env(&[], |key| std::env::var(key).ok());

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let target_dir = args
        .dir
        .clone()
        .unwrap_or_else(|| worktree::resolve_repo_root(&cwd).unwrap_or(cwd));

    // Validate the entire recipe before even the ordinary init steps can mutate anything.
    let ruleset = if args.print_ruleset || args.provision_ruleset {
        let loaded = load_config(
            Some(&target_dir),
            None,
            None,
            false,
            false,
            &CliOverrides::default(),
            None,
        )
        .map_err(|err| redactor.redact(&err.to_string()))?;
        let options = RulesetOptions {
            required_checks: args.required_check.clone(),
            include_conventional_commits: args.include_conventional_commits,
            enforcement: match args.ruleset_enforcement {
                RulesetEnforcementArg::Active => RulesetEnforcement::Active,
                RulesetEnforcementArg::Evaluate => RulesetEnforcement::Evaluate,
            },
        };
        let payload = build_default_branch_ruleset(&loaded.config, &options)
            .map_err(|err| err.to_string())?;
        if args.print_ruleset {
            return Ok(InitOutcome::Ruleset(payload));
        }
        Some(payload)
    } else {
        None
    };

    let gh_token = std::env::var("GH_TOKEN")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(SecretString::new);
    if let Some(tok) = &gh_token {
        redactor.register(tok);
    }

    let gh_client = GhClient::new(gh_token, redactor.clone());
    let mut items = Vec::new();
    let mut ok = true;

    let mut target_repo = args.repo.clone().or_else(|| {
        std::env::var("FABRICA_REPO")
            .ok()
            .filter(|v| !v.trim().is_empty())
    });

    if !args.skip_github {
        if target_repo.is_none() {
            match gh_client.resolve_repo_from_cwd(&target_dir).await {
                Ok(resolved) => target_repo = Some(resolved),
                Err(err) => {
                    ok = false;
                    items.push(InitItemReport {
                        category: "repository".to_string(),
                        target: target_dir.display().to_string(),
                        status: InitActionStatus::Failed,
                        message: format!(
                            "could not resolve GitHub repository (pass --repo <owner>/<name> or --skip-github): {err}"
                        ),
                    });
                }
            }
        }

        if let Some(repo) = &target_repo {
            let (gh_ok, gh_items) =
                provision_github_repository(&gh_client, repo, args.dry_run).await;
            ok = ok && gh_ok;
            items.extend(gh_items);
        }
    }

    let files = scaffold_files(&target_dir, target_repo.as_deref(), args.dry_run);
    ok &= files
        .iter()
        .all(|item| item.status != InitActionStatus::Failed);
    items.extend(files);

    if let (Some(payload), Some(repo)) = (ruleset, &target_repo) {
        let item = provision_ruleset(&gh_client, repo, &payload, args.dry_run).await;
        ok &= item.status != InitActionStatus::Failed;
        items.push(item);
    }

    Ok(InitOutcome::Report(
        InitReport {
            ok,
            dry_run: args.dry_run,
            target_repo,
            target_dir: target_dir.display().to_string(),
            items,
        },
        redactor,
    ))
}

pub(crate) fn scaffold_files(
    target_dir: &std::path::Path,
    repo: Option<&str>,
    dry_run: bool,
) -> Vec<InitItemReport> {
    let mut items = Vec::new();
    for starter in starter_repository_files(repo) {
        let dest = target_dir.join(starter.relative_path);
        if dest.exists() {
            items.push(InitItemReport {
                category: "file".to_string(),
                target: starter.relative_path.to_string(),
                status: InitActionStatus::AlreadyExists,
                message: "already exists (preserved)".to_string(),
            });
            continue;
        }

        if dry_run {
            items.push(InitItemReport {
                category: "file".to_string(),
                target: starter.relative_path.to_string(),
                status: InitActionStatus::WouldCreate,
                message: "would write starter file".to_string(),
            });
            continue;
        }

        if let Some(parent) = dest.parent()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            items.push(InitItemReport {
                category: "file".to_string(),
                target: starter.relative_path.to_string(),
                status: InitActionStatus::Failed,
                message: format!("failed to create parent directory: {err}"),
            });
            continue;
        }

        match std::fs::write(&dest, starter.content) {
            Ok(()) => items.push(InitItemReport {
                category: "file".to_string(),
                target: starter.relative_path.to_string(),
                status: InitActionStatus::Created,
                message: "created starter file".to_string(),
            }),
            Err(err) => {
                items.push(InitItemReport {
                    category: "file".to_string(),
                    target: starter.relative_path.to_string(),
                    status: InitActionStatus::Failed,
                    message: format!("failed to write starter file: {err}"),
                });
            }
        }
    }

    items
}
