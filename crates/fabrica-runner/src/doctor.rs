use crate::config_loader::load_config;
use fabrica_core::config::{CliOverrides, FabricaConfig, LogFormat, ModelDiversityWarning};
use fabrica_core::diagnostics::{
    MIN_COPILOT_VERSION, MIN_GH_VERSION, MIN_GIT_VERSION, min_version,
    parse_copilot_sandbox_settings, parse_tool_version, probe_copilot_help,
    validate_read_only_token,
};
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_git::worktree::resolve_repo_root;
use fabrica_github::app::{build_app_jwt, verify_read_only_app_installation};
use fabrica_github::gh::GhClient;
use semver::Version;
use serde::Serialize;
use std::path::{Path, PathBuf};
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub runner_version: String,
    pub config_source: Option<String>,
    pub target_repo: Option<String>,
    pub backlog_issue: Option<u64>,
    pub actor_login: Option<String>,
    pub model_diversity_warning: Option<ModelDiversityWarning>,
    pub checks: Vec<CheckResult>,
}

impl DoctorReport {
    pub fn render_json(&self, redactor: &SecretRedactor) -> String {
        let raw = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string());
        redactor.redact(&raw)
    }

    pub fn render_pretty(&self, redactor: &SecretRedactor) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(out, "Fabrica Doctor (runner v{})", self.runner_version);
        if let Some(src) = &self.config_source {
            let _ = writeln!(out, "  Config:  {src}");
        }
        if let Some(repo) = &self.target_repo {
            let _ = writeln!(out, "  Repo:    {repo}");
        }
        if let Some(issue) = self.backlog_issue {
            let _ = writeln!(out, "  Backlog: #{issue}");
        }
        if let Some(actor) = &self.actor_login {
            let _ = writeln!(out, "  Actor:   @{actor}");
        }
        let _ = writeln!(out);
        for check in &self.checks {
            let badge = match check.status {
                CheckStatus::Pass => "PASS",
                CheckStatus::Warn => "WARN",
                CheckStatus::Fail => "FAIL",
            };
            let _ = writeln!(out, "  [{badge}] {}: {}", check.name, check.detail);
        }
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "Result: {}",
            if self.ok {
                "all required checks passed"
            } else {
                "fatal_config_error (one or more required checks failed)"
            }
        );
        redactor.redact(&out)
    }
}

pub struct DoctorOptions {
    pub repo_dir: PathBuf,
    pub explicit_config: Option<PathBuf>,
    pub cli_overrides: CliOverrides,
    pub prefer_origin_main: bool,
    pub refresh_remote: bool,
}

pub struct DoctorOutcome {
    pub report: DoctorReport,
    pub config: Option<FabricaConfig>,
    pub redactor: SecretRedactor,
}

pub async fn run_doctor(opts: &DoctorOptions) -> DoctorOutcome {
    let mut redactor = SecretRedactor::new();
    redactor.register_from_env(&[], |key| std::env::var(key).ok());

    let runner_version_str = env!("CARGO_PKG_VERSION").to_string();
    let runner_semver =
        Version::parse(&runner_version_str).unwrap_or_else(|_| Version::new(0, 1, 0));

    let repo_root = resolve_repo_root(&opts.repo_dir).ok();
    let mut checks = Vec::new();
    let mut loaded_config: Option<FabricaConfig> = None;
    let mut config_source: Option<String> = None;
    let mut diversity_warning: Option<ModelDiversityWarning> = None;

    // 1. Load and validate .fabrica/config.yml with strict precedence
    match load_config(
        repo_root.as_deref(),
        opts.explicit_config.as_deref(),
        opts.prefer_origin_main,
        opts.refresh_remote,
        &opts.cli_overrides,
    ) {
        Ok(loaded) => {
            redactor.register_from_env(&loaded.config.observability.extra_secret_env_vars, |key| {
                std::env::var(key).ok()
            });
            config_source = Some(loaded.source.to_string());
            checks.push(CheckResult {
                name: "config".to_string(),
                status: CheckStatus::Pass,
                detail: format!(
                    "loaded version {} from {} (impl={}, review={})",
                    loaded.config.version,
                    loaded.source,
                    loaded
                        .config
                        .resolved_model(fabrica_core::stage::Stage::Implementation),
                    loaded
                        .config
                        .resolved_model(fabrica_core::stage::Stage::Review),
                ),
            });

            // runner.min_version check
            match loaded.config.check_runner_min_version(&runner_semver) {
                Ok(()) => {
                    let detail = match &loaded.config.runner.min_version {
                        Some(min) => format!("runner {runner_semver} satisfies min_version {min}"),
                        None => {
                            format!("no runner.min_version floor set (running {runner_semver})")
                        }
                    };
                    checks.push(CheckResult {
                        name: "runner_min_version".to_string(),
                        status: CheckStatus::Pass,
                        detail,
                    });
                }
                Err(e) => {
                    checks.push(CheckResult {
                        name: "runner_min_version".to_string(),
                        status: CheckStatus::Fail,
                        detail: e.to_string(),
                    });
                }
            }

            // Cross-model family diversity check (ADR 0002 Section 2)
            if let Some(warn) = loaded.diversity_warning {
                checks.push(CheckResult {
                    name: "model_diversity".to_string(),
                    status: CheckStatus::Warn,
                    detail: warn.to_string(),
                });
                diversity_warning = Some(warn);
            } else {
                checks.push(CheckResult {
                    name: "model_diversity".to_string(),
                    status: CheckStatus::Pass,
                    detail: "implementation and review resolve to distinct model families"
                        .to_string(),
                });
            }

            loaded_config = Some(loaded.config);
        }
        Err(e) => {
            checks.push(CheckResult {
                name: "config".to_string(),
                status: CheckStatus::Fail,
                detail: redactor.redact(&e.to_string()),
            });
        }
    }

    let sandbox_enabled = loaded_config.as_ref().is_none_or(|cfg| cfg.copilot.sandbox);

    // 2. Verify git, gh, and copilot versions
    checks.push(check_cli_version("git", &["--version"], min_version(MIN_GIT_VERSION)).await);
    checks.push(check_cli_version("gh", &["--version"], min_version(MIN_GH_VERSION)).await);
    checks
        .push(check_cli_version("copilot", &["--version"], min_version(MIN_COPILOT_VERSION)).await);

    // 3. Empirical `copilot --help` capability probe
    checks.push(check_copilot_help_flags(sandbox_enabled).await);

    // 4. GH_TOKEN identity and Copilot credential decoupling
    let gh_token_env = std::env::var("GH_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(SecretString::new);
    let copilot_token_env = std::env::var("COPILOT_GITHUB_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(SecretString::new);

    let gh_client = GhClient::new(gh_token_env.clone(), redactor.clone());
    let mut actor_login: Option<String> = None;

    if gh_token_env.is_none() {
        checks.push(CheckResult {
            name: "gh_token_identity".to_string(),
            status: CheckStatus::Fail,
            detail: "GH_TOKEN environment variable is unset; set a per-agent GH_TOKEN decoupled from Copilot CLI credentials".to_string(),
        });
    } else {
        match gh_client.whoami().await {
            Ok((actor, _)) => {
                actor_login = Some(actor.login.clone());
                checks.push(CheckResult {
                    name: "gh_token_identity".to_string(),
                    status: CheckStatus::Pass,
                    detail: format!("GH_TOKEN authenticated as @{}", actor.login),
                });
            }
            Err(e) => {
                checks.push(CheckResult {
                    name: "gh_token_identity".to_string(),
                    status: CheckStatus::Fail,
                    detail: redactor.redact(&format!("GH_TOKEN validation failed: {e}")),
                });
            }
        }
    }

    checks.push(check_copilot_auth_decoupling(
        gh_token_env.as_ref(),
        copilot_token_env.as_ref(),
        sandbox_enabled,
    ));

    // 5. Target repository resolution
    let target_repo = resolve_target_repo(
        loaded_config.as_ref().and_then(|c| c.repo.as_deref()),
        &gh_client,
        repo_root.as_deref().unwrap_or(&opts.repo_dir),
    )
    .await;

    let resolved_repo = match target_repo {
        Ok((repo, source)) => {
            checks.push(CheckResult {
                name: "target_repo".to_string(),
                status: CheckStatus::Pass,
                detail: format!("resolved '{repo}' ({source})"),
            });
            Some(repo)
        }
        Err(msg) => {
            checks.push(CheckResult {
                name: "target_repo".to_string(),
                status: CheckStatus::Fail,
                detail: redactor.redact(&msg),
            });
            None
        }
    };

    // 6. Optional read-only GitHub credential validation
    checks.push(
        check_read_only_github_credential(
            gh_token_env.as_ref(),
            resolved_repo.as_deref(),
            &redactor,
        )
        .await,
    );

    // 7. Central Backlog Issue discovery (fatal on 0 or >1 open matches when backlog.issue unset)
    let mut backlog_issue: Option<u64> = None;
    if let (Some(repo), Some(cfg)) = (resolved_repo.as_deref(), loaded_config.as_ref()) {
        if actor_login.is_some() {
            match gh_client
                .discover_backlog_issue(repo, cfg.backlog.issue, &cfg.backlog.label)
                .await
            {
                Ok(num) => {
                    backlog_issue = Some(num);
                    checks.push(CheckResult {
                        name: "backlog_issue".to_string(),
                        status: CheckStatus::Pass,
                        detail: format!(
                            "resolved central Backlog Issue #{num} (label '{}')",
                            cfg.backlog.label
                        ),
                    });
                }
                Err(e) => {
                    checks.push(CheckResult {
                        name: "backlog_issue".to_string(),
                        status: CheckStatus::Fail,
                        detail: redactor.redact(&e.to_string()),
                    });
                }
            }
        } else {
            checks.push(CheckResult {
                name: "backlog_issue".to_string(),
                status: CheckStatus::Fail,
                detail: "skipped Backlog Issue discovery because GH_TOKEN identity check failed"
                    .to_string(),
            });
        }
    } else {
        checks.push(CheckResult {
            name: "backlog_issue".to_string(),
            status: CheckStatus::Fail,
            detail: "cannot discover Backlog Issue without valid config and target repository"
                .to_string(),
        });
    }

    let ok = checks.iter().all(|c| c.status != CheckStatus::Fail);
    let report = DoctorReport {
        ok,
        runner_version: runner_version_str,
        config_source,
        target_repo: resolved_repo,
        backlog_issue,
        actor_login,
        model_diversity_warning: diversity_warning,
        checks,
    };

    DoctorOutcome {
        report,
        config: loaded_config,
        redactor,
    }
}

async fn check_cli_version(
    binary: &'static str,
    args: &[&str],
    min_required: Version,
) -> CheckResult {
    let name = format!("{binary}_version");
    let output = match Command::new(binary).args(args).output().await {
        Ok(o) => o,
        Err(e) => {
            return CheckResult {
                name,
                status: CheckStatus::Fail,
                detail: format!("failed to execute '{binary}': {e}"),
            };
        }
    };
    if !output.status.success() {
        return CheckResult {
            name,
            status: CheckStatus::Fail,
            detail: format!(
                "'{binary} {}' exited with status {}",
                args.join(" "),
                output.status
            ),
        };
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    match parse_tool_version(binary, &combined) {
        Ok(found) if found >= min_required => CheckResult {
            name,
            status: CheckStatus::Pass,
            detail: format!("{binary} {found} (>= {min_required})"),
        },
        Ok(found) => CheckResult {
            name,
            status: CheckStatus::Fail,
            detail: format!("{binary} {found} is below minimum required version {min_required}"),
        },
        Err(e) => CheckResult {
            name,
            status: CheckStatus::Fail,
            detail: e.to_string(),
        },
    }
}

async fn check_copilot_help_flags(sandbox_enabled: bool) -> CheckResult {
    let name = "copilot_flags".to_string();
    let output = match Command::new("copilot").arg("--help").output().await {
        Ok(o) => o,
        Err(e) => {
            return CheckResult {
                name,
                status: CheckStatus::Fail,
                detail: format!("failed to run 'copilot --help': {e}"),
            };
        }
    };
    if !output.status.success() {
        return CheckResult {
            name,
            status: CheckStatus::Fail,
            detail: format!("'copilot --help' exited with status {}", output.status),
        };
    }

    let help = String::from_utf8_lossy(&output.stdout);
    let probe = probe_copilot_help(&help, sandbox_enabled);
    if probe.is_ok() {
        CheckResult {
            name,
            status: CheckStatus::Pass,
            detail: format!(
                "verified all {} required non-interactive flags (sandbox={sandbox_enabled})",
                probe.required_flags.len()
            ),
        }
    } else {
        CheckResult {
            name,
            status: CheckStatus::Fail,
            detail: format!(
                "copilot CLI is missing required flags: {}",
                probe.missing_flags.join(", ")
            ),
        }
    }
}

fn check_copilot_auth_decoupling(
    gh_token: Option<&SecretString>,
    copilot_token: Option<&SecretString>,
    sandbox_enabled: bool,
) -> CheckResult {
    let name = "copilot_auth_decoupling".to_string();

    if let (Some(gh), Some(cp)) = (gh_token, copilot_token)
        && gh.expose().trim() == cp.expose().trim()
    {
        return CheckResult {
            name,
            status: CheckStatus::Fail,
            detail: "COPILOT_GITHUB_TOKEN must not equal GH_TOKEN; keep Copilot CLI credentials decoupled from the repository actor identity".to_string(),
        };
    }

    let explicit_copilot_home = std::env::var("COPILOT_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let copilot_home = explicit_copilot_home.clone().or_else(|| {
        std::env::var("HOME")
            .ok()
            .map(|h| PathBuf::from(h).join(".copilot"))
    });

    let has_copilot_auth =
        copilot_token.is_some() || copilot_home.as_ref().is_some_and(|dir| dir.exists());

    if !has_copilot_auth {
        return CheckResult {
            name,
            status: CheckStatus::Fail,
            detail: "no Copilot CLI authentication detected (set COPILOT_GITHUB_TOKEN or authenticate COPILOT_HOME via 'copilot login')".to_string(),
        };
    }

    // Check COPILOT_HOME/settings.json sandbox.auth.gh and sandbox.auth.git flags when applicable.
    if let Some(home) = &copilot_home {
        let settings_path = home.join("settings.json");
        if settings_path.is_file() {
            match std::fs::read_to_string(&settings_path)
                .map_err(|e| e.to_string())
                .and_then(|raw| parse_copilot_sandbox_settings(&raw).map_err(|e| e.to_string()))
            {
                Ok(status) if status.is_compliant() => {
                    return CheckResult {
                        name,
                        status: CheckStatus::Pass,
                        detail: format!(
                            "Copilot auth decoupled; {} disables sandbox.auth.gh and sandbox.auth.git",
                            settings_path.display()
                        ),
                    };
                }
                Ok(_) if sandbox_enabled => {
                    let severity = if explicit_copilot_home.is_some() {
                        CheckStatus::Fail
                    } else {
                        CheckStatus::Warn
                    };
                    return CheckResult {
                        name,
                        status: severity,
                        detail: format!(
                            "{} does not set sandbox.auth.gh=false and sandbox.auth.git=false (required for unattended --sandbox runs per ADR 0003)",
                            settings_path.display()
                        ),
                    };
                }
                Ok(_) => {}
                Err(e) => {
                    return CheckResult {
                        name,
                        status: CheckStatus::Fail,
                        detail: format!("failed to inspect {}: {e}", settings_path.display()),
                    };
                }
            }
        } else if sandbox_enabled && explicit_copilot_home.is_some() {
            return CheckResult {
                name,
                status: CheckStatus::Fail,
                detail: format!(
                    "COPILOT_HOME is set and copilot.sandbox=true, but {} is missing (must set sandbox.auth.gh=false and sandbox.auth.git=false)",
                    settings_path.display()
                ),
            };
        } else if sandbox_enabled {
            return CheckResult {
                name,
                status: CheckStatus::Warn,
                detail: format!(
                    "Copilot auth decoupled, but {} not found; configure sandbox.auth.gh=false and sandbox.auth.git=false before unattended --sandbox runs",
                    settings_path.display()
                ),
            };
        }
    }

    CheckResult {
        name,
        status: CheckStatus::Pass,
        detail: "Copilot CLI authentication is present and decoupled from GH_TOKEN".to_string(),
    }
}

async fn check_read_only_github_credential(
    gh_token: Option<&SecretString>,
    target_repo: Option<&str>,
    redactor: &SecretRedactor,
) -> CheckResult {
    let name = "read_only_github_credential".to_string();

    let app_id = std::env::var("FABRICA_GITHUB_READ_APP_ID")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let app_key_file = std::env::var("FABRICA_GITHUB_READ_APP_KEY_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let read_token = std::env::var("FABRICA_GITHUB_READ_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(SecretString::new);

    if app_id.is_some() || app_key_file.is_some() {
        let (Some(id), Some(key_path_str)) = (app_id, app_key_file) else {
            return CheckResult {
                name,
                status: CheckStatus::Fail,
                detail: "both FABRICA_GITHUB_READ_APP_ID and FABRICA_GITHUB_READ_APP_KEY_FILE must be set together".to_string(),
            };
        };

        let key_path = Path::new(&key_path_str);
        if let Some(repo) = target_repo {
            match verify_read_only_app_installation(&id, key_path, repo, redactor).await {
                Ok((install_id, perms)) => {
                    return CheckResult {
                        name,
                        status: CheckStatus::Pass,
                        detail: format!(
                            "verified read-only GitHub App installation {install_id} ({} read-only permissions)",
                            perms.len()
                        ),
                    };
                }
                Err(e) => {
                    return CheckResult {
                        name,
                        status: CheckStatus::Fail,
                        detail: redactor.redact(&e.to_string()),
                    };
                }
            }
        }

        // Fallback if target repo could not be resolved: still validate key file PEM locally.
        return match build_app_jwt(&id, key_path) {
            Ok(_) => CheckResult {
                name,
                status: CheckStatus::Warn,
                detail: "validated GitHub App private key PEM locally, but skipped live permission check because target repo is unresolved".to_string(),
            },
            Err(e) => CheckResult {
                name,
                status: CheckStatus::Fail,
                detail: redactor.redact(&e.to_string()),
            },
        };
    }

    if let Some(tok) = read_token {
        return match validate_read_only_token(tok.expose(), gh_token.map(SecretString::expose)) {
            Ok(kind) => CheckResult {
                name,
                status: CheckStatus::Pass,
                detail: format!("validated read-only token ({kind:?}) distinct from GH_TOKEN"),
            },
            Err(e) => CheckResult {
                name,
                status: CheckStatus::Fail,
                detail: e.to_string(),
            },
        };
    }

    CheckResult {
        name,
        status: CheckStatus::Pass,
        detail: "not configured (Copilot stages will run without live read-only gh access)"
            .to_string(),
    }
}

async fn resolve_target_repo(
    configured_repo: Option<&str>,
    gh_client: &GhClient,
    repo_dir: &Path,
) -> Result<(String, &'static str), String> {
    if let Some(repo) = configured_repo {
        return Ok((
            repo.to_string(),
            "configured via CLI/env/.fabrica/config.yml",
        ));
    }

    gh_client
        .resolve_repo_from_cwd(repo_dir)
        .await
        .map(|repo| (repo, "resolved via gh repo view"))
        .map_err(|e| format!("unable to resolve target repository: {e}"))
}

/// Helper to pick output format from CLI/config preferences.
pub fn effective_log_format(
    json_flag: bool,
    cli_format: Option<LogFormat>,
    config: Option<&FabricaConfig>,
) -> LogFormat {
    if json_flag {
        LogFormat::Json
    } else if let Some(fmt) = cli_format {
        fmt
    } else if let Some(cfg) = config {
        cfg.observability.log_format
    } else {
        LogFormat::Pretty
    }
}
