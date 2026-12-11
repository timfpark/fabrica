use crate::cli::InitArgs;
use fabrica_core::init::{InitActionStatus, InitItemReport, InitReport, starter_repository_files};
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_git::worktree;
use fabrica_github::gh::GhClient;
use fabrica_github::init::provision_github_repository;
use std::path::PathBuf;

pub struct InitOutcome {
    pub report: InitReport,
    pub redactor: SecretRedactor,
}

/// Executes `fabrica init`: idempotently provisions ADR 0002 GitHub labels, central Backlog
/// Issue, `.github/ISSUE_TEMPLATE/`, and starter `.fabrica/config.yml` (ADR 0005).
pub async fn run_init(args: &InitArgs) -> InitOutcome {
    let mut redactor = SecretRedactor::new();
    redactor.register_from_env(&[], |key| std::env::var(key).ok());

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let target_dir = args
        .dir
        .clone()
        .unwrap_or_else(|| worktree::resolve_repo_root(&cwd).unwrap_or(cwd));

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

    // Scaffold local starter files idempotently (never clobbering existing files).
    for starter in starter_repository_files(target_repo.as_deref()) {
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

        if args.dry_run {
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
            ok = false;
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
                ok = false;
                items.push(InitItemReport {
                    category: "file".to_string(),
                    target: starter.relative_path.to_string(),
                    status: InitActionStatus::Failed,
                    message: format!("failed to write starter file: {err}"),
                });
            }
        }
    }

    InitOutcome {
        report: InitReport {
            ok,
            dry_run: args.dry_run,
            target_repo,
            target_dir: target_dir.display().to_string(),
            items,
        },
        redactor,
    }
}
