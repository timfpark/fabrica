use crate::config_loader::{LoadedConfig, load_config_with_env};
use crate::git_auth::{build_app_git_token_provider, build_static_git_token_provider};
use fabrica_core::backlog::{IssueTypeCatalog, WorkGraphCapabilities};
use fabrica_core::config::{
    BacklogBackend, BacklogConflictPolicy, CliOverrides, DependencySource, EffectiveConflictPolicy,
    FabricaConfig, GitHubCheckRunsMode, LogFormat, ModelDiversityWarning,
};
use fabrica_core::diagnostics::{
    CopilotProbeOptions, MIN_COPILOT_VERSION, MIN_GH_VERSION, MIN_GIT_VERSION, is_bot_login,
    is_default_personal_copilot_home, min_version, parse_copilot_sandbox_settings,
    parse_tool_version, probe_copilot_help, validate_read_only_token,
};
use fabrica_core::governance::{RulesetAudit, audit_branch_rules};
use fabrica_core::secret::{SecretRedactor, SecretString, TELEMETRY_READ_TOKEN_ENV};
use fabrica_git::worktree::{
    DEFAULT_BRANCH_NAME, GitTokenProvider, resolve_local_default_branch, resolve_repo_root,
};
use fabrica_github::app::{
    AgentAppCapabilities, AgentAppTokenProvider, DEFAULT_GITHUB_API_BASE_URL, InstallationResponse,
    build_app_jwt, fetch_authenticated_app_info_with_base_url, inspect_agent_app_installation,
    verify_read_only_app_installation_with_base_url,
};
use fabrica_github::gh::{GhClient, GhError, GhExecutor, RulesetForbidden, SystemGhExecutor};
use semver::Version;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, RwLock};
use tokio::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentAppEnvConfig {
    Unset,
    Configured { app_id: String, key_file: PathBuf },
    Partial(String),
}

/// Resolves per-agent GitHub App credentials from `FABRICA_AGENT_APP_ID` and
/// `FABRICA_AGENT_APP_KEY_FILE` (ADR 0006).
pub fn resolve_agent_app_env() -> AgentAppEnvConfig {
    resolve_agent_app_env_from_lookup(|k| std::env::var(k).ok())
}

fn resolve_agent_app_env_from_lookup<F>(mut lookup: F) -> AgentAppEnvConfig
where
    F: FnMut(&str) -> Option<String>,
{
    let app_id = lookup("FABRICA_AGENT_APP_ID")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let key_file = lookup("FABRICA_AGENT_APP_KEY_FILE")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match (app_id, key_file) {
        (Some(app_id), Some(key_file)) => AgentAppEnvConfig::Configured {
            app_id,
            key_file: PathBuf::from(key_file),
        },
        (Some(_), None) | (None, Some(_)) => AgentAppEnvConfig::Partial(
            "both FABRICA_AGENT_APP_ID and FABRICA_AGENT_APP_KEY_FILE must be set together"
                .to_string(),
        ),
        (None, None) => AgentAppEnvConfig::Unset,
    }
}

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
    pub default_branch: Option<String>,
    pub backlog_issue: Option<u64>,
    pub actor_login: Option<String>,
    pub model_diversity_warning: Option<ModelDiversityWarning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_graph_capabilities: Option<WorkGraphCapabilities>,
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
        if let Some(branch) = &self.default_branch {
            let _ = writeln!(out, "  Branch:  {branch}");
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
    pub offline: bool,
}

pub struct DoctorOutcome {
    pub report: DoctorReport,
    pub checks_write: bool,
    pub config: Option<FabricaConfig>,
    pub work_graph_capabilities: Option<WorkGraphCapabilities>,
    pub issue_type_catalog: Option<IssueTypeCatalog>,
    pub redactor: SecretRedactor,
}

impl DoctorOutcome {
    pub fn exit_code(&self) -> ExitCode {
        if self.report.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}

pub async fn run_doctor(opts: &DoctorOptions) -> DoctorOutcome {
    run_doctor_with(opts, SystemGhExecutor, |key| std::env::var(key).ok()).await
}

async fn run_doctor_with<E, F>(opts: &DoctorOptions, gh_executor: E, env_lookup: F) -> DoctorOutcome
where
    E: GhExecutor + Clone,
    F: Fn(&str) -> Option<String>,
{
    run_doctor_with_inputs(
        opts,
        gh_executor,
        env_lookup,
        None,
        DEFAULT_GITHUB_API_BASE_URL,
    )
    .await
}

pub(crate) async fn run_doctor_with_inputs<E, F>(
    opts: &DoctorOptions,
    gh_executor: E,
    env_lookup: F,
    pinned_config: Option<LoadedConfig>,
    api_base_url: &str,
) -> DoctorOutcome
where
    E: GhExecutor + Clone,
    F: Fn(&str) -> Option<String>,
{
    let mut redactor = SecretRedactor::new();
    redactor.register_from_env(&[], &env_lookup);
    let shared_redactor = Arc::new(RwLock::new(redactor.clone()));

    let runner_version_str = env!("CARGO_PKG_VERSION").to_string();
    let runner_semver =
        Version::parse(&runner_version_str).unwrap_or_else(|_| Version::new(0, 1, 0));

    let repo_root = resolve_repo_root(&opts.repo_dir).ok();
    let initial_default_branch = repo_root.as_deref().map_or_else(
        || DEFAULT_BRANCH_NAME.to_string(),
        resolve_local_default_branch,
    );
    let gh_token_env = env_lookup("GH_TOKEN")
        .filter(|s| !s.trim().is_empty())
        .map(SecretString::new);
    let copilot_token_env = env_lookup("COPILOT_GITHUB_TOKEN")
        .filter(|s| !s.trim().is_empty())
        .map(SecretString::new);
    let agent_app_env = resolve_agent_app_env_from_lookup(&env_lookup);

    let mut bootstrap_app_provider: Option<(String, Arc<AgentAppTokenProvider>)> = None;
    let refresh_remote = opts.refresh_remote && !opts.offline;
    let mut git_token_provider: Option<GitTokenProvider> = if refresh_remote
        && opts.prefer_origin_main
        && opts.explicit_config.is_none()
    {
        match &agent_app_env {
            AgentAppEnvConfig::Configured { app_id, key_file } => {
                let bootstrap_repo = match opts.cli_overrides.repo.clone().or_else(|| {
                    env_lookup("FABRICA_REPO")
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                }) {
                    Some(repo) => Some(repo),
                    None => match repo_root.as_deref() {
                        Some(root) => parse_origin_remote_repo(root).await,
                        None => None,
                    },
                };
                bootstrap_repo.map(|repo| {
                    let provider = Arc::new(AgentAppTokenProvider::new(
                        app_id.clone(),
                        key_file.clone(),
                        repo.clone(),
                        shared_redactor.clone(),
                    ));
                    bootstrap_app_provider = Some((repo, provider.clone()));
                    build_app_git_token_provider(provider)
                })
            }
            AgentAppEnvConfig::Unset => gh_token_env.clone().map(build_static_git_token_provider),
            AgentAppEnvConfig::Partial(_) => None,
        }
    } else {
        None
    };
    let mut checks = Vec::new();
    let mut loaded_config: Option<FabricaConfig> = None;
    let mut config_source: Option<String> = None;
    let mut diversity_warning: Option<ModelDiversityWarning> = None;

    // 1. Load and validate .fabrica/config.yml with strict precedence
    let loaded = pinned_config.map_or_else(
        || {
            load_config_with_env(
                repo_root.as_deref(),
                opts.explicit_config.as_deref(),
                Some(&initial_default_branch),
                opts.prefer_origin_main,
                refresh_remote,
                &opts.cli_overrides,
                git_token_provider.as_ref(),
                &env_lookup,
            )
        },
        Ok,
    );
    match loaded {
        Ok(loaded) => {
            if let Ok(mut guard) = shared_redactor.write() {
                guard.register_from_env(
                    &loaded.config.observability.extra_secret_env_vars,
                    &env_lookup,
                );
            }
            config_source = Some(loaded.source.to_string());
            diversity_warning.clone_from(&loaded.diversity_warning);
            checks.extend(build_config_checks(&loaded, &runner_semver));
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

    let mut copilot_probe_options = loaded_config.as_ref().map_or(
        CopilotProbeOptions {
            sandbox: true,
            reasoning_effort: opts.cli_overrides.reasoning_effort.is_some(),
            context_tier: opts.cli_overrides.context_tier.is_some(),
        },
        CopilotProbeOptions::from_config,
    );
    let sandbox_enabled = copilot_probe_options.sandbox;

    // 2. Verify git, gh, and copilot versions
    checks.push(check_cli_version("git", &["--version"], min_version(MIN_GIT_VERSION)).await);
    checks.push(check_cli_version("gh", &["--version"], min_version(MIN_GH_VERSION)).await);
    checks
        .push(check_cli_version("copilot", &["--version"], min_version(MIN_COPILOT_VERSION)).await);

    // 3. Empirical `copilot --help` capability probe
    checks.push(check_copilot_help_flags(copilot_probe_options).await);

    // 4. Target repository resolution (resolved early so Agent GitHub App installation can be verified)
    redactor = shared_redactor
        .read()
        .map_or_else(|e| e.into_inner().clone(), |r| r.clone());
    if opts.offline {
        return DoctorOutcome {
            report: DoctorReport {
                ok: checks.iter().all(|c| c.status != CheckStatus::Fail),
                runner_version: runner_version_str,
                config_source,
                target_repo: loaded_config.as_ref().and_then(|cfg| cfg.repo.clone()),
                default_branch: repo_root.map(|_| initial_default_branch),
                backlog_issue: None,
                actor_login: None,
                model_diversity_warning: diversity_warning,
                work_graph_capabilities: None,
                checks,
            },
            checks_write: false,
            config: loaded_config,
            work_graph_capabilities: None,
            issue_type_catalog: None,
            redactor,
        };
    }
    let bootstrap_gh =
        GhClient::with_executor(gh_executor.clone(), gh_token_env.clone(), redactor.clone());
    let target_repo = resolve_target_repo(
        loaded_config.as_ref().and_then(|c| c.repo.as_deref()),
        &bootstrap_gh,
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

    // 5. Agent GitHub identity (FABRICA_AGENT_APP_* per ADR 0006 or GH_TOKEN) and Copilot decoupling
    let mut actor_login: Option<String> = None;
    let mut agent_app_id = None;
    let mut verified_app = None;
    let mut gh_client = bootstrap_gh;

    match &agent_app_env {
        AgentAppEnvConfig::Partial(msg) => {
            checks.push(CheckResult {
                name: "gh_token_identity".to_string(),
                status: CheckStatus::Fail,
                detail: msg.clone(),
            });
        }
        AgentAppEnvConfig::Configured { app_id, key_file } => {
            match fetch_authenticated_app_info_with_base_url(
                api_base_url,
                app_id,
                key_file,
                &redactor,
            )
            .await
            {
                Ok(app_info) => {
                    agent_app_id = Some(app_info.id);
                    let bot_login = app_info.bot_login();
                    if let Some(repo) = resolved_repo.as_deref() {
                        let installation = inspect_agent_app_installation(
                            api_base_url,
                            app_id,
                            key_file,
                            repo,
                            &redactor,
                        )
                        .await;
                        if let Ok(info) = &installation
                            && let Some(warning) = info.administration_warning()
                        {
                            checks.push(CheckResult {
                                name: "agent_app_administration".into(),
                                status: CheckStatus::Warn,
                                detail: format!("@{bot_login}: {warning}"),
                            });
                        }
                        match installation.and_then(InstallationResponse::verify_agent) {
                            Ok((install_id, permissions)) => {
                                actor_login = Some(bot_login.clone());
                                let provider = match bootstrap_app_provider.as_ref() {
                                    Some((boot_repo, prov))
                                        if boot_repo.eq_ignore_ascii_case(repo) =>
                                    {
                                        prov.clone()
                                    }
                                    _ => Arc::new(
                                        AgentAppTokenProvider::new(
                                            app_id.clone(),
                                            key_file.clone(),
                                            repo.to_string(),
                                            shared_redactor.clone(),
                                        )
                                        .with_api_base_url(api_base_url),
                                    ),
                                };
                                git_token_provider =
                                    Some(build_app_git_token_provider(provider.clone()));
                                gh_client = GhClient::with_executor_and_agent_app(
                                    gh_executor,
                                    provider,
                                    redactor.clone(),
                                );
                                checks.push(CheckResult {
                                    name: "gh_token_identity".to_string(),
                                    status: CheckStatus::Pass,
                                    detail: format!(
                                        "GitHub App authenticated as @{bot_login} (installation {install_id}, write permissions verified)"
                                    ),
                                });
                                let capabilities =
                                    AgentAppCapabilities::from_permissions(&permissions);
                                verified_app = Some((app_info.slug, capabilities));
                            }
                            Err(e) => {
                                checks.push(CheckResult {
                                    name: "gh_token_identity".to_string(),
                                    status: CheckStatus::Fail,
                                    detail: redactor.redact(&format!(
                                        "GitHub App @{bot_login} installation verification failed on '{repo}': {e}"
                                    )),
                                });
                            }
                        }
                    } else {
                        actor_login = Some(bot_login.clone());
                        checks.push(CheckResult {
                            name: "gh_token_identity".to_string(),
                            status: CheckStatus::Warn,
                            detail: format!(
                                "GitHub App authenticated as @{bot_login}, but skipped installation permission check because target repo is unresolved"
                            ),
                        });
                    }
                }
                Err(e) => {
                    checks.push(CheckResult {
                        name: "gh_token_identity".to_string(),
                        status: CheckStatus::Fail,
                        detail: redactor.redact(&format!(
                            "GitHub App identity validation failed (FABRICA_AGENT_APP_ID={app_id}): {e}"
                        )),
                    });
                }
            }
        }
        AgentAppEnvConfig::Unset => {
            if gh_token_env.is_none() {
                checks.push(CheckResult {
                    name: "gh_token_identity".to_string(),
                    status: CheckStatus::Fail,
                    detail: "no agent GitHub identity configured; set FABRICA_AGENT_APP_ID + FABRICA_AGENT_APP_KEY_FILE (recommended: run 'fabrica pool provision') or set a per-agent GH_TOKEN".to_string(),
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
        }
    }

    checks.push(check_copilot_auth_decoupling(
        if matches!(agent_app_env, AgentAppEnvConfig::Configured { .. }) {
            None
        } else {
            gh_token_env.as_ref()
        },
        copilot_token_env.as_ref(),
        sandbox_enabled,
    ));

    // Resolve GitHub's authoritative default branch when online; if it differs from the local
    // bootstrap branch (e.g. `origin/HEAD` was unset on a non-`main` repo), reload config from it.
    let online_branch = match (resolved_repo.as_deref(), actor_login.as_ref()) {
        (Some(repo), Some(_)) => match gh_client.get_repo_default_branch(repo).await {
            Ok(branch) if !branch.trim().is_empty() => Ok(branch.trim().to_owned()),
            Ok(_) => Err("GitHub returned an empty default branch".to_string()),
            Err(e) => Err(format!("cannot resolve GitHub default branch: {e}")),
        },
        _ => Err("cannot verify branch rules without a repository and GitHub identity".into()),
    };
    if let Ok(gh_branch) = online_branch.as_deref()
        && opts.prefer_origin_main
        && opts.explicit_config.is_none()
        && gh_branch != initial_default_branch
    {
        let reloaded = load_config_with_env(
            repo_root.as_deref(),
            None,
            Some(gh_branch),
            opts.prefer_origin_main,
            refresh_remote,
            &opts.cli_overrides,
            git_token_provider.as_ref(),
            &env_lookup,
        );
        checks.retain(|c| {
            !matches!(
                c.name.as_str(),
                "config"
                    | "merge_policy"
                    | "backlog_conflict_policy"
                    | "runner_min_version"
                    | "model_diversity"
                    | "decomposition_model_diversity"
            )
        });
        match reloaded {
            Ok(reloaded) => {
                if let Ok(mut guard) = shared_redactor.write() {
                    guard.register_from_env(
                        &reloaded.config.observability.extra_secret_env_vars,
                        &env_lookup,
                    );
                }
                redactor = shared_redactor
                    .read()
                    .map_or_else(|e| e.into_inner().clone(), |r| r.clone());
                config_source = Some(reloaded.source.to_string());
                diversity_warning.clone_from(&reloaded.diversity_warning);
                let refreshed_checks = build_config_checks(&reloaded, &runner_semver);
                for (idx, check) in refreshed_checks.into_iter().enumerate() {
                    checks.insert(idx, check);
                }
                let reloaded_probe_options = CopilotProbeOptions::from_config(&reloaded.config);
                if reloaded_probe_options != copilot_probe_options {
                    copilot_probe_options = reloaded_probe_options;
                    let refreshed_flags_check =
                        check_copilot_help_flags(copilot_probe_options).await;
                    if let Some(existing) = checks.iter_mut().find(|c| c.name == "copilot_flags") {
                        *existing = refreshed_flags_check;
                    } else {
                        checks.push(refreshed_flags_check);
                    }
                }
                loaded_config = Some(reloaded.config);
            }
            Err(err) => {
                loaded_config = None;
                config_source = None;
                diversity_warning = None;
                checks.push(CheckResult {
                    name: "config".into(),
                    status: CheckStatus::Fail,
                    detail: redactor
                        .redact(&format!("cannot load configuration for {gh_branch}: {err}")),
                });
            }
        }
    }

    // 6. Check both App roles against the final default-branch configuration.
    if let Some((slug, capabilities)) = &verified_app {
        checks.push(
            evaluate_statuses_read_check(loaded_config.as_ref(), *capabilities, async {
                Ok(slug.clone())
            })
            .await,
        );
    }
    checks.push(
        check_read_only_github_credential(
            if matches!(agent_app_env, AgentAppEnvConfig::Configured { .. }) {
                None
            } else {
                gh_token_env.as_ref()
            },
            resolved_repo.as_deref(),
            loaded_config.as_ref(),
            &redactor,
            &env_lookup,
            api_base_url,
        )
        .await,
    );

    let rulesets = match (
        loaded_config.as_ref(),
        resolved_repo.as_deref(),
        &online_branch,
    ) {
        (Some(cfg), Some(repo), Ok(branch)) => {
            check_rulesets(&gh_client, repo, branch, cfg, agent_app_id).await
        }
        (_, _, result) => vec![CheckResult {
            name: "rulesets_audit".into(),
            status: CheckStatus::Fail,
            detail: result
                .as_ref()
                .err()
                .cloned()
                .unwrap_or_else(|| "cannot audit rules without valid configuration".into()),
        }],
    };
    checks.extend(rulesets);
    let resolved_default_branch = online_branch.ok();

    if let (Some(actor), Some(cfg)) = (actor_login.as_deref(), loaded_config.as_ref()) {
        if let Some(check) = evaluate_checks_write_check(
            cfg.checks.github_check_runs.mode,
            verified_app
                .as_ref()
                .map(|(slug, caps)| (slug.as_str(), *caps)),
        ) {
            checks.push(check);
        }
        checks.push(evaluate_trusted_agent_logins_check(actor, cfg));
    }

    // 7. Central Backlog target discovery and ADR 0019 work-graph capability preflight
    let mut backlog_issue: Option<u64> = None;
    let mut work_graph_capabilities: Option<WorkGraphCapabilities> = None;
    let mut issue_type_catalog = None;
    if let Some(cfg) = loaded_config.as_ref() {
        checks.extend(draft_workflow_advisory(
            repo_root.as_deref().unwrap_or(&opts.repo_dir),
            cfg,
        ));
        if cfg.backlog.backend == BacklogBackend::ProjectV2 {
            checks.push(CheckResult {
                name: "backlog_issue".to_string(),
                status: CheckStatus::Fail,
                detail: "backlog.backend 'project_v2' is configured, but GitHub Projects v2 runtime adapter is not yet enabled; use backlog.backend 'issue'".to_string(),
            });
        } else if let Some(repo) = resolved_repo.as_deref() {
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

                match cfg.backlog.dependency_source {
                    DependencySource::Table => {
                        checks.push(CheckResult {
                            name: "backlog_dependency_source".to_string(),
                            status: CheckStatus::Pass,
                            detail: "using Markdown table prerequisites (dependency_source=table)"
                                .to_string(),
                        });
                    }
                    DependencySource::Merged | DependencySource::Native => {
                        match gh_client.probe_work_graph_capabilities(repo).await {
                            Ok(caps) if caps.blocked_by => {
                                checks.push(CheckResult {
                                    name: "backlog_dependency_source".to_string(),
                                    status: CheckStatus::Pass,
                                    detail: format!(
                                        "GitHub host supports native blocked_by (owner_type={}, dependency_source={})",
                                        caps.repo_owner_type.as_str(),
                                        cfg.backlog.dependency_source,
                                    ),
                                });
                                work_graph_capabilities = Some(caps);
                            }
                            Ok(caps) => {
                                let reason = redactor.redact(caps.blocked_by_reason_or_default());
                                if cfg.backlog.dependency_source == DependencySource::Native {
                                    checks.push(CheckResult {
                                        name: "backlog_dependency_source".to_string(),
                                        status: CheckStatus::Fail,
                                        detail: format!(
                                            "backlog.dependency_source 'native' requires GitHub Issue.blockedBy support, which is unavailable on '{repo}' (owner_type={}): {reason}",
                                            caps.repo_owner_type.as_str(),
                                        ),
                                    });
                                } else {
                                    checks.push(CheckResult {
                                        name: "backlog_dependency_source".to_string(),
                                        status: CheckStatus::Warn,
                                        detail: format!(
                                            "native GitHub blocked_by is unavailable on '{repo}' (owner_type={}); falling back from 'merged' to 'table': {reason}",
                                            caps.repo_owner_type.as_str(),
                                        ),
                                    });
                                }
                                work_graph_capabilities = Some(caps);
                            }
                            Err(e) => {
                                checks.push(CheckResult {
                                    name: "backlog_dependency_source".to_string(),
                                    status: CheckStatus::Fail,
                                    detail: redactor.redact(&format!(
                                        "failed to probe GitHub blocked_by capability on '{repo}': {e}"
                                    )),
                                });
                            }
                        }
                    }
                }
                if cfg.backlog.issue_types.enabled {
                    let owner = work_graph_capabilities
                        .as_ref()
                        .map(|caps| caps.repo_owner_type);
                    let catalog = gh_client.probe_issue_types(repo, owner).await;
                    let (status, detail) = match catalog.fallback(&cfg.backlog.issue_types) {
                        Some(warning) => (
                            CheckStatus::Warn,
                            redactor
                                .redact(&format!("{}; falling back to labels", warning.details)),
                        ),
                        None => (
                            CheckStatus::Pass,
                            "validated organization Issue Type mapping".into(),
                        ),
                    };
                    checks.push(CheckResult {
                        name: "backlog_issue_types".into(),
                        status,
                        detail,
                    });
                    issue_type_catalog = Some(catalog);
                }
            } else {
                checks.push(CheckResult {
                    name: "backlog_issue".to_string(),
                    status: CheckStatus::Fail,
                    detail:
                        "skipped Backlog Issue discovery because GH_TOKEN identity check failed"
                            .to_string(),
                });
                if cfg.backlog.dependency_source == DependencySource::Native {
                    checks.push(CheckResult {
                        name: "backlog_dependency_source".to_string(),
                        status: CheckStatus::Fail,
                        detail: "skipped GitHub blocked_by capability probe because GitHub identity check failed".to_string(),
                    });
                }
            }
        } else {
            checks.push(CheckResult {
                name: "backlog_issue".to_string(),
                status: CheckStatus::Fail,
                detail: "cannot discover Backlog Issue without valid config and target repository"
                    .to_string(),
            });
            if cfg.backlog.dependency_source == DependencySource::Native {
                checks.push(CheckResult {
                    name: "backlog_dependency_source".to_string(),
                    status: CheckStatus::Fail,
                    detail: "cannot probe GitHub blocked_by capability without target repository"
                        .to_string(),
                });
            }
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
        default_branch: resolved_default_branch,
        backlog_issue,
        actor_login,
        model_diversity_warning: diversity_warning,
        work_graph_capabilities: work_graph_capabilities.clone(),
        checks,
    };

    let final_redactor = shared_redactor
        .read()
        .map_or_else(|e| e.into_inner().clone(), |r| r.clone());

    DoctorOutcome {
        report,
        checks_write: verified_app.is_some_and(|(_, caps)| caps.checks_write),
        config: loaded_config,
        work_graph_capabilities,
        issue_type_catalog,
        redactor: final_redactor,
    }
}

async fn check_rulesets<E: GhExecutor>(
    gh: &GhClient<E>,
    repo: &str,
    branch: &str,
    cfg: &FabricaConfig,
    agent_app_id: Option<u64>,
) -> Vec<CheckResult> {
    let name = "rulesets_audit".to_string();
    let rules = match gh.get_branch_rules(repo, branch).await {
        Ok(rules) => rules,
        Err(err) => {
            let reason = match err.ruleset_forbidden() {
                Some(RulesetForbidden::PlanRestriction) => {
                    "private repositories require GitHub Pro, Team, or Enterprise for Repository Rulesets; upgrade or make the repository public"
                }
                Some(RulesetForbidden::Permission) => "verify contents: read access",
                None => "effective rules unavailable",
            };
            return vec![CheckResult {
                name,
                status: CheckStatus::Fail,
                detail: format!("{branch}: {reason}: {err}"),
            }];
        }
    };
    let mut audit = audit_branch_rules(cfg, &rules);
    if audit.errors.is_empty() {
        audit
            .details
            .push(format!("active rules verified on {branch}"));
    }
    inspect_rulesets(gh, repo, branch, cfg, agent_app_id, &mut audit).await;
    let status = if !audit.errors.is_empty() {
        CheckStatus::Fail
    } else if !audit.warnings.is_empty() {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };
    let mut messages = audit.errors;
    messages.extend(audit.warnings);
    messages.extend(audit.details);
    let audit_result = CheckResult {
        name,
        status,
        detail: messages.join("; "),
    };
    let result = gh
        .delivery_evidence(repo, branch, &cfg.merge, rules)
        .await
        .map_err(|err| err.to_string())
        .and_then(|evidence| evidence.check(cfg, branch));
    let (status, detail) = match result {
        Ok(()) => (
            CheckStatus::Pass,
            format!("verified target, operations and actor grants on {branch}"),
        ),
        Err(reason) => (CheckStatus::Fail, format!("{branch}: {reason}")),
    };
    vec![
        audit_result,
        CheckResult {
            name: "delivery_capabilities".into(),
            status,
            detail,
        },
    ]
}

async fn inspect_rulesets<E: GhExecutor>(
    gh: &GhClient<E>,
    repo: &str,
    branch: &str,
    cfg: &FabricaConfig,
    agent_app_id: Option<u64>,
    audit: &mut RulesetAudit,
) {
    let summaries = match gh.list_repo_rulesets(repo, true).await {
        Ok(summaries) => summaries,
        Err(err) => {
            note_unavailable(audit, "ruleset list", &err);
            return;
        }
    };
    let mut ids: Vec<_> = agent_app_id.into_iter().collect();
    let mut trusted_apps = cfg
        .agents
        .trusted_logins
        .iter()
        .filter_map(|s| s.strip_suffix("[bot]"));
    for summary in summaries {
        if !matches!(summary.target.as_str(), "branch" | "push") {
            continue;
        }
        let ruleset = match gh.get_repo_ruleset(repo, summary.id).await {
            Ok(ruleset) => ruleset,
            Err(err) => {
                note_unavailable(audit, &format!("ruleset {}", summary.id), &err);
                continue;
            }
        };
        // Least-privilege callers normally see no actors. Resolve peer IDs at most once.
        if ruleset
            .bypass_actors
            .as_ref()
            .is_some_and(|actors| actors.iter().any(|actor| actor.actor_type == "Integration"))
        {
            for slug in trusted_apps.by_ref() {
                match gh.get_app_id(slug).await {
                    Ok(id) => ids.push(id),
                    Err(err) => audit
                        .warnings
                        .push(format!("cannot check bypass for {slug}[bot]: {err}")),
                }
            }
        }
        audit.inspect_ruleset(&ruleset, branch, &cfg.merge.require_human_paths, &ids);
    }
}

fn note_unavailable(audit: &mut RulesetAudit, target: &str, err: &GhError) {
    let message = format!("skipped Tier 2 {target}: {err}");
    if matches!(
        err,
        GhError::ApiStatus {
            status_code: 403 | 404,
            ..
        }
    ) {
        audit.details.push(message);
    } else {
        audit.warnings.push(message);
    }
}

fn draft_workflow_advisory(root: &Path, config: &FabricaConfig) -> Option<CheckResult> {
    if !config.review.draft_pr_lifecycle {
        return None;
    }
    let detail = match draft_sensitive_workflow(root) {
        Ok(Some(file)) => format!(
            "{file} references ready_for_review or pull_request.draft. Promoting Draft PRs after CI can duplicate runs or skip required jobs. Use standard on: pull_request triggers or set review.draft_pr_lifecycle: false."
        ),
        Ok(None) => return None,
        Err(err) => {
            format!("Could not inspect .github/workflows for Draft PR compatibility: {err}")
        }
    };
    Some(CheckResult {
        name: "draft_pr_workflows".into(),
        status: CheckStatus::Warn,
        detail,
    })
}

fn draft_sensitive_workflow(root: &Path) -> std::io::Result<Option<String>> {
    let workflows = match std::fs::read_dir(root.join(".github/workflows")) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    for entry in workflows {
        let entry = entry?;
        let path = entry.path();
        if !matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("yml" | "yaml")
        ) || !entry.file_type()?.is_file()
        {
            continue;
        }
        let contents = std::fs::read_to_string(path)?;
        if contents.contains("ready_for_review") || contents.contains("pull_request.draft") {
            return Ok(Some(entry.file_name().to_string_lossy().into_owned()));
        }
    }
    Ok(None)
}

fn build_config_checks(loaded: &LoadedConfig, runner_semver: &Version) -> Vec<CheckResult> {
    let mut out = Vec::with_capacity(5);
    out.push(CheckResult {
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

    let merge = &loaded.config.merge;
    let (status, detail) = match merge.check_runner_support() {
        Ok(()) => (
            CheckStatus::Pass,
            format!(
                "merge.mode: {}, merge.update_branch: {}",
                serde_json::json!(merge.mode),
                serde_json::json!(merge.update_branch)
            ),
        ),
        Err(detail) => (CheckStatus::Fail, detail.into()),
    };
    out.push(CheckResult {
        name: "merge_policy".into(),
        status,
        detail,
    });

    let backlog = &loaded.config.backlog;
    let (status, detail) = match backlog.effective_conflict_policy() {
        Ok(EffectiveConflictPolicy::Off)
            if backlog.conflict_policy == BacklogConflictPolicy::Prefer =>
        {
            (
                CheckStatus::Warn,
                format!(
                    "backlog.conflict_policy 'prefer' is unsupported on '{}'; using off (human priority)",
                    backlog.backend
                ),
            )
        }
        Ok(EffectiveConflictPolicy::Off) => (CheckStatus::Pass, "off (human priority)".into()),
        Ok(EffectiveConflictPolicy::Prefer { max_deferral_age }) => (
            CheckStatus::Pass,
            format!(
                "prefer (max_deferral_age_seconds: {})",
                max_deferral_age.num_seconds()
            ),
        ),
        Err(error) => (CheckStatus::Fail, error.to_string()),
    };
    out.push(CheckResult {
        name: "backlog_conflict_policy".into(),
        status,
        detail,
    });

    match loaded.config.check_runner_min_version(runner_semver) {
        Ok(()) => {
            let detail = match &loaded.config.runner.min_version {
                Some(min) => format!("runner {runner_semver} satisfies min_version {min}"),
                None => format!("no runner.min_version floor set (running {runner_semver})"),
            };
            out.push(CheckResult {
                name: "runner_min_version".to_string(),
                status: CheckStatus::Pass,
                detail,
            });
        }
        Err(e) => {
            out.push(CheckResult {
                name: "runner_min_version".to_string(),
                status: CheckStatus::Fail,
                detail: e.to_string(),
            });
        }
    }

    if let Some(detail) = loaded.config.decomposition_diversity_warning() {
        out.push(CheckResult {
            name: "decomposition_model_diversity".to_string(),
            status: CheckStatus::Warn,
            detail,
        });
    }
    if let Some(warn) = &loaded.diversity_warning {
        out.push(CheckResult {
            name: "model_diversity".to_string(),
            status: CheckStatus::Warn,
            detail: warn.to_string(),
        });
    } else {
        out.push(CheckResult {
            name: "model_diversity".to_string(),
            status: CheckStatus::Pass,
            detail: "implementation and review resolve to distinct model families".to_string(),
        });
    }

    out
}

fn evaluate_checks_write_check(
    mode: GitHubCheckRunsMode,
    app: Option<(&str, AgentAppCapabilities)>,
) -> Option<CheckResult> {
    if mode == GitHubCheckRunsMode::Off {
        return None;
    }
    let status = if app.is_some_and(|(_, caps)| caps.checks_write) {
        CheckStatus::Pass
    } else if mode == GitHubCheckRunsMode::Enforce {
        CheckStatus::Fail
    } else {
        CheckStatus::Warn
    };
    Some(CheckResult {
        name: "checks_write".into(),
        status,
        detail: app.map_or_else(
            || "checks: write unavailable with GH_TOKEN; configure a GitHub App with Checks (Read & write) using 'fabrica pool provision'".into(),
            |(slug, caps)| caps.checks_write_detail(slug),
        ),
    })
}

async fn evaluate_statuses_read_check(
    config: Option<&FabricaConfig>,
    capabilities: AgentAppCapabilities,
    app_slug: impl Future<Output = Result<String, String>>,
) -> CheckResult {
    let (status, detail) = if config.is_some_and(|cfg| !cfg.checks.include_commit_statuses) {
        (
            CheckStatus::Pass,
            "Commit Status polling disabled (checks.include_commit_statuses: false)".into(),
        )
    } else if capabilities.statuses_read {
        (CheckStatus::Pass, "statuses: read granted".into())
    } else {
        let detail = match app_slug.await {
            Ok(slug) => capabilities.statuses_read_detail(&slug),
            Err(err) => format!(
                "statuses: read missing; enable Commit statuses (Read-only) and accept the updated installation permissions (could not resolve App permissions URL: {err})"
            ),
        };
        (CheckStatus::Warn, detail)
    };
    CheckResult {
        name: "statuses_read".to_string(),
        status,
        detail,
    }
}

async fn evaluate_read_only_app_installation(
    config: Option<&FabricaConfig>,
    install_id: u64,
    permissions: &BTreeMap<String, String>,
    app_slug: impl Future<Output = Result<String, String>>,
) -> CheckResult {
    let capabilities = AgentAppCapabilities::from_permissions(permissions);
    let statuses = evaluate_statuses_read_check(config, capabilities, app_slug).await;
    CheckResult {
        name: "read_only_github_credential".into(),
        status: statuses.status,
        detail: format!(
            "verified read-only GitHub App installation {install_id} ({} read-only permissions); {}",
            permissions.len(),
            statuses.detail
        ),
    }
}

fn evaluate_trusted_agent_logins_check(actor_login: &str, config: &FabricaConfig) -> CheckResult {
    let name = "trusted_agent_logins".to_string();
    let policy = config.trusted_actor_policy(actor_login);
    let peer_count = policy
        .trusted_logins()
        .iter()
        .filter(|login| !policy.is_self(login))
        .count();

    if is_bot_login(actor_login) && peer_count == 0 {
        CheckResult {
            name,
            status: CheckStatus::Warn,
            detail: format!(
                "authenticated as [bot] actor @{actor_login} with no peer logins in agents.trusted_logins; cross-agent [bot] Tier 1 markers (review-claim, review_failure, cross-agent idempotency) will fail closed until agents.trusted_logins, FABRICA_TRUSTED_AGENT_LOGINS (emitted by 'fabrica pool env'), or --trusted-agent-login is configured"
            ),
        }
    } else if peer_count > 0 {
        CheckResult {
            name,
            status: CheckStatus::Pass,
            detail: format!(
                "configured {peer_count} trusted peer agent login(s) alongside @{actor_login}"
            ),
        }
    } else {
        CheckResult {
            name,
            status: CheckStatus::Pass,
            detail: format!(
                "@{actor_login} has no configured peers; this is valid for a single agent. In a multi-agent GH_TOKEN pool, list all automated peers (not human reviewers) in agents.trusted_logins, FABRICA_TRUSTED_AGENT_LOGINS or repeated --trusted-agent-login flags for re-review and human-only routing"
            ),
        }
    }
}

async fn check_cli_version(
    binary: &'static str,
    args: &[&str],
    min_required: Version,
) -> CheckResult {
    let name = format!("{binary}_version");
    let output = match Command::new(binary)
        .args(args)
        .env_remove(TELEMETRY_READ_TOKEN_ENV)
        .output()
        .await
    {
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

async fn check_copilot_help_flags(options: CopilotProbeOptions) -> CheckResult {
    let name = "copilot_flags".to_string();
    let output = match Command::new("copilot")
        .arg("--help")
        .env_remove(TELEMETRY_READ_TOKEN_ENV)
        .output()
        .await
    {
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
    evaluate_copilot_help_flags(&help, options)
}

fn evaluate_copilot_help_flags(help_output: &str, options: CopilotProbeOptions) -> CheckResult {
    let name = "copilot_flags".to_string();
    let probe = probe_copilot_help(help_output, options);
    if probe.is_ok() {
        CheckResult {
            name,
            status: CheckStatus::Pass,
            detail: format!(
                "verified all {} required non-interactive flags (sandbox={}, reasoning_effort={}, context_tier={})",
                probe.required_flags.len(),
                options.sandbox,
                options.reasoning_effort,
                options.context_tier,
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
    let explicit_copilot_home = std::env::var("COPILOT_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let home_dir = std::env::var("HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);

    evaluate_copilot_auth_decoupling(
        gh_token,
        copilot_token,
        explicit_copilot_home.as_deref(),
        home_dir.as_deref(),
        sandbox_enabled,
    )
}

fn points_to_personal_copilot_home(copilot_home: &Path, home_dir: Option<&Path>) -> bool {
    let resolved_candidate = if copilot_home.is_relative() {
        std::env::current_dir()
            .map_or_else(|_| copilot_home.to_path_buf(), |cwd| cwd.join(copilot_home))
    } else {
        copilot_home.to_path_buf()
    };

    if is_default_personal_copilot_home(&resolved_candidate, home_dir) {
        return true;
    }

    if let Some(home) = home_dir
        && let (Ok(canon_candidate), Ok(canon_default)) = (
            std::fs::canonicalize(&resolved_candidate),
            std::fs::canonicalize(home.join(".copilot")),
        )
    {
        return canon_candidate == canon_default;
    }

    false
}

fn evaluate_copilot_auth_decoupling(
    gh_token: Option<&SecretString>,
    copilot_token: Option<&SecretString>,
    explicit_copilot_home: Option<&Path>,
    home_dir: Option<&Path>,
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

    if let Some(home) = explicit_copilot_home {
        if points_to_personal_copilot_home(home, home_dir) {
            return CheckResult {
                name,
                status: CheckStatus::Fail,
                detail: "COPILOT_HOME must not point to your personal ~/.copilot directory; use a dedicated directory such as $HOME/.copilot-fabrica".to_string(),
            };
        }

        if copilot_token.is_none() && !home.is_dir() {
            return CheckResult {
                name,
                status: CheckStatus::Fail,
                detail: format!(
                    "COPILOT_HOME is set to '{}', but that directory does not exist; create it and run 'copilot login' (or set COPILOT_GITHUB_TOKEN)",
                    home.display()
                ),
            };
        }

        if sandbox_enabled {
            let settings_path = home.join("settings.json");
            if !settings_path.is_file() {
                return CheckResult {
                    name,
                    status: CheckStatus::Fail,
                    detail: format!(
                        "COPILOT_HOME is set and copilot.sandbox=true, but {} is missing (must set sandbox.auth.gh=false and sandbox.auth.git=false)",
                        settings_path.display()
                    ),
                };
            }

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
                Ok(_) => {
                    return CheckResult {
                        name,
                        status: CheckStatus::Fail,
                        detail: format!(
                            "{} does not set sandbox.auth.gh=false and sandbox.auth.git=false (required for unattended --sandbox runs per ADR 0003)",
                            settings_path.display()
                        ),
                    };
                }
                Err(e) => {
                    return CheckResult {
                        name,
                        status: CheckStatus::Fail,
                        detail: format!("failed to inspect {}: {e}", settings_path.display()),
                    };
                }
            }
        }

        return CheckResult {
            name,
            status: CheckStatus::Pass,
            detail: format!(
                "Copilot CLI authentication is present in isolated COPILOT_HOME ({}) and decoupled from GH_TOKEN",
                home.display()
            ),
        };
    }

    if copilot_token.is_some() {
        return CheckResult {
            name,
            status: CheckStatus::Pass,
            detail: "Copilot CLI authentication configured via COPILOT_GITHUB_TOKEN (decoupled from GH_TOKEN; stages use an isolated ephemeral COPILOT_HOME)".to_string(),
        };
    }

    CheckResult {
        name,
        status: CheckStatus::Fail,
        detail: "no isolated Copilot CLI authentication configured; export a dedicated COPILOT_HOME (for example COPILOT_HOME=\"$HOME/.copilot-fabrica\") and run 'copilot login', or set COPILOT_GITHUB_TOKEN distinct from GH_TOKEN (sharing ~/.copilot is not supported)".to_string(),
    }
}

async fn check_read_only_github_credential(
    gh_token: Option<&SecretString>,
    target_repo: Option<&str>,
    config: Option<&FabricaConfig>,
    redactor: &SecretRedactor,
    env_lookup: impl Fn(&str) -> Option<String>,
    api_base_url: &str,
) -> CheckResult {
    let name = "read_only_github_credential".to_string();

    let app_id = env_lookup("FABRICA_GITHUB_READ_APP_ID").filter(|s| !s.trim().is_empty());
    let app_key_file =
        env_lookup("FABRICA_GITHUB_READ_APP_KEY_FILE").filter(|s| !s.trim().is_empty());
    let read_token = env_lookup("FABRICA_GITHUB_READ_TOKEN")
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
            match verify_read_only_app_installation_with_base_url(
                api_base_url,
                &id,
                key_path,
                repo,
                redactor,
            )
            .await
            {
                Ok((install_id, perms)) => {
                    return evaluate_read_only_app_installation(
                        config,
                        install_id,
                        &perms,
                        async {
                            fetch_authenticated_app_info_with_base_url(
                                api_base_url,
                                &id,
                                key_path,
                                redactor,
                            )
                            .await
                            .map(|info| info.slug)
                            .map_err(|err| redactor.redact(&err.to_string()))
                        },
                    )
                    .await;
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
        detail: "not configured (Copilot stages will run without live read-only gh access; run 'fabrica pool provision --readonly-only' to enable)"
            .to_string(),
    }
}

async fn resolve_target_repo<E: GhExecutor>(
    configured_repo: Option<&str>,
    gh_client: &GhClient<E>,
    repo_dir: &Path,
) -> Result<(String, &'static str), String> {
    if let Some(repo) = configured_repo {
        return Ok((
            repo.to_string(),
            "configured via CLI/env/.fabrica/config.yml",
        ));
    }

    if let Some(repo) = parse_origin_remote_repo(repo_dir).await {
        return Ok((repo, "resolved via git remote origin"));
    }

    gh_client
        .resolve_repo_from_cwd(repo_dir)
        .await
        .map(|repo| (repo, "resolved via gh repo view"))
        .map_err(|e| format!("unable to resolve target repository: {e}"))
}

pub(crate) async fn parse_origin_remote_repo(repo_dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .env_remove(TELEMETRY_READ_TOKEN_ENV)
        .arg("-C")
        .arg(repo_dir)
        .args(["remote", "get-url", "origin"])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    parse_github_owner_repo_from_url(&url)
}

fn parse_github_owner_repo_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/').trim_end_matches(".git");
    let path_part = if let Some(rest) = trimmed.strip_prefix("https://") {
        rest.split_once('/')?.1
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        rest.split_once('/')?.1
    } else if let Some(rest) = trimmed.strip_prefix("ssh://") {
        rest.split_once('/')?.1
    } else if let Some((_, rest)) = trimmed.split_once(':') {
        rest
    } else {
        return None;
    };
    let (owner, repo) = path_part.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some(format!("{owner}/{repo}"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_warns_only_for_draft_sensitive_workflows_when_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let workflows = tmp.path().join(".github/workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        let mut config = FabricaConfig::default();
        std::fs::write(workflows.join("notes.txt"), "ready_for_review").unwrap();
        for (enabled, file, contents, expected) in [
            (true, "ci.yml", "on: pull_request", false),
            (true, "ci.yml", "types: [ready_for_review]", true),
            (
                true,
                "ci.yaml",
                "if: !github.event.pull_request.draft",
                true,
            ),
            (false, "ci.yml", "types: [ready_for_review]", false),
        ] {
            config.review.draft_pr_lifecycle = enabled;
            std::fs::write(workflows.join(file), contents).unwrap();
            let warning = draft_workflow_advisory(tmp.path(), &config);
            assert_eq!(warning.is_some(), expected, "{file}: {contents}");
            if let Some(check) = warning {
                assert_eq!(check.status, CheckStatus::Warn);
                assert!(check.detail.contains("review.draft_pr_lifecycle: false"));
            }
            std::fs::remove_file(workflows.join(file)).unwrap();
        }
    }

    #[test]
    fn fails_when_neither_copilot_home_nor_token_is_set_even_if_personal_dir_exists() {
        let fake_home = tempfile::tempdir().unwrap();
        let personal = fake_home.path().join(".copilot");
        std::fs::create_dir_all(&personal).unwrap();
        std::fs::write(
            personal.join("settings.json"),
            r#"{"sandbox":{"auth":{"gh":false,"git":false}}}"#,
        )
        .unwrap();

        let res = evaluate_copilot_auth_decoupling(
            Some(&SecretString::new("ghp_agent")),
            None,
            None,
            Some(fake_home.path()),
            true,
        );
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("COPILOT_HOME"));
    }

    #[test]
    fn fails_when_copilot_home_points_to_personal_dot_copilot() {
        let fake_home = tempfile::tempdir().unwrap();
        let personal = fake_home.path().join(".copilot");
        std::fs::create_dir_all(&personal).unwrap();
        std::fs::write(
            personal.join("settings.json"),
            r#"{"sandbox":{"auth":{"gh":false,"git":false}}}"#,
        )
        .unwrap();

        let res = evaluate_copilot_auth_decoupling(
            Some(&SecretString::new("ghp_agent")),
            None,
            Some(&personal),
            Some(fake_home.path()),
            true,
        );
        assert_eq!(res.status, CheckStatus::Fail);
        assert!(res.detail.contains("~/.copilot"));
    }

    #[test]
    fn passes_with_dedicated_copilot_home_and_compliant_settings() {
        let fake_home = tempfile::tempdir().unwrap();
        let isolated = fake_home.path().join(".copilot-fabrica");
        std::fs::create_dir_all(&isolated).unwrap();
        std::fs::write(
            isolated.join("settings.json"),
            r#"{"sandbox":{"auth":{"gh":false,"git":false}}}"#,
        )
        .unwrap();

        let res = evaluate_copilot_auth_decoupling(
            Some(&SecretString::new("ghp_agent")),
            None,
            Some(&isolated),
            Some(fake_home.path()),
            true,
        );
        assert_eq!(res.status, CheckStatus::Pass);
    }

    #[test]
    fn fails_with_dedicated_copilot_home_when_sandbox_settings_missing_or_non_compliant() {
        let fake_home = tempfile::tempdir().unwrap();
        let isolated = fake_home.path().join(".copilot-fabrica");
        std::fs::create_dir_all(&isolated).unwrap();

        let missing = evaluate_copilot_auth_decoupling(
            Some(&SecretString::new("ghp_agent")),
            None,
            Some(&isolated),
            Some(fake_home.path()),
            true,
        );
        assert_eq!(missing.status, CheckStatus::Fail);

        std::fs::write(
            isolated.join("settings.json"),
            r#"{"sandbox":{"auth":{"gh":true,"git":false}}}"#,
        )
        .unwrap();
        let non_compliant = evaluate_copilot_auth_decoupling(
            Some(&SecretString::new("ghp_agent")),
            None,
            Some(&isolated),
            Some(fake_home.path()),
            true,
        );
        assert_eq!(non_compliant.status, CheckStatus::Fail);
    }

    #[test]
    fn passes_in_headless_token_mode_without_copilot_home_and_rejects_matching_tokens() {
        let fake_home = tempfile::tempdir().unwrap();

        let pass = evaluate_copilot_auth_decoupling(
            Some(&SecretString::new("github_pat_agent")),
            Some(&SecretString::new("github_pat_copilot")),
            None,
            Some(fake_home.path()),
            true,
        );
        assert_eq!(pass.status, CheckStatus::Pass);
        assert!(pass.detail.contains("ephemeral COPILOT_HOME"));

        let same = evaluate_copilot_auth_decoupling(
            Some(&SecretString::new("github_pat_same")),
            Some(&SecretString::new("github_pat_same")),
            None,
            Some(fake_home.path()),
            true,
        );
        assert_eq!(same.status, CheckStatus::Fail);
    }

    #[test]
    fn parses_agent_app_env_and_github_remote_urls() {
        assert_eq!(
            resolve_agent_app_env_from_lookup(|_| None),
            AgentAppEnvConfig::Unset
        );
        assert!(matches!(
            resolve_agent_app_env_from_lookup(
                |k| (k == "FABRICA_AGENT_APP_ID").then(|| "123".to_string())
            ),
            AgentAppEnvConfig::Partial(_)
        ));
        assert_eq!(
            resolve_agent_app_env_from_lookup(|k| match k {
                "FABRICA_AGENT_APP_ID" => Some("12345".to_string()),
                "FABRICA_AGENT_APP_KEY_FILE" => Some("/run/secrets/alejandro.pem".to_string()),
                _ => None,
            }),
            AgentAppEnvConfig::Configured {
                app_id: "12345".to_string(),
                key_file: PathBuf::from("/run/secrets/alejandro.pem"),
            }
        );

        assert_eq!(
            parse_github_owner_repo_from_url("https://github.com/timfpark/fabrica.git"),
            Some("timfpark/fabrica".to_string())
        );
        assert_eq!(
            parse_github_owner_repo_from_url("git@github.com:timfpark/fabrica.git"),
            Some("timfpark/fabrica".to_string())
        );
        assert_eq!(parse_github_owner_repo_from_url("/tmp/bare-repo.git"), None);
    }

    #[derive(Clone)]
    struct StubGhExecutor {
        blocked_by_supported: bool,
    }

    impl StubGhExecutor {
        const fn supported() -> Self {
            Self {
                blocked_by_supported: true,
            }
        }

        const fn unsupported_blocked_by() -> Self {
            Self {
                blocked_by_supported: false,
            }
        }
    }

    impl GhExecutor for StubGhExecutor {
        fn exec(
            &self,
            args: &[String],
            _cwd: Option<&Path>,
            _env_overrides: &[(String, String)],
            _env_removals: &[String],
        ) -> impl std::future::Future<
            Output = Result<fabrica_github::gh::GhCommandOutput, fabrica_github::gh::GhError>,
        > + Send {
            let joined = args.join(" ");
            let body = if joined.contains("/user") {
                r#"{"login":"agent-alpha","type":"User"}"#
            } else if joined.contains("/graphql") {
                if self.blocked_by_supported {
                    r#"{"data":{"repository":{"owner":{"__typename":"Organization"},"issues":{"nodes":[{"blockedBy":{"totalCount":0}}]}}}}"#
                } else {
                    r#"{"errors":[{"type":"undefinedField","path":["query","repository","issues","nodes","blockedBy"],"message":"Field 'blockedBy' doesn't exist on type 'Issue'"}]}"#
                }
            } else if joined.contains("/repos/acme/demo/issues") {
                r#"[{"number":7,"title":"Backlog","state":"open","labels":[],"assignees":[]}]"#
            } else if joined.contains("/repos/acme/demo") {
                r#"{"default_branch":"master","owner":{"type":"Organization"}}"#
            } else {
                r"{}"
            };
            std::future::ready(Ok(fabrica_github::gh::GhCommandOutput {
                status_code: 0,
                stdout: format!(
                    "HTTP/2.0 200 OK\r\nDate: Thu, 10 Dec 2026 21:00:00 GMT\r\n\r\n{body}"
                ),
                stderr: String::new(),
            }))
        }
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    async fn reloaded_default_branch_config_registers_extra_secret_env_vars_in_outcome_redactor() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("origin.git");
        let seed = tmp.path().join("seed");
        let clone = tmp.path().join("clone");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&seed).unwrap();

        run_git(&bare, &["init", "--bare", "--initial-branch=master"]);
        run_git(&seed, &["init", "--initial-branch=master"]);
        run_git(&seed, &["config", "user.name", "Test Bot"]);
        run_git(&seed, &["config", "user.email", "test@example.com"]);
        std::fs::create_dir_all(seed.join(".fabrica")).unwrap();
        std::fs::write(
            seed.join(".fabrica/config.yml"),
            "version: 1\nrepo: acme/demo\nmerge: {mode: merge_queue}\nbacklog: {conflict_policy: prefer, max_deferral_age_seconds: 37}\nobservability:\n  extra_secret_env_vars:\n    - FABRICA_RELOADED_SECRET\n",
        )
        .unwrap();
        run_git(&seed, &["add", ".fabrica/config.yml"]);
        run_git(&seed, &["commit", "-m", "chore: seed master config"]);
        run_git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
        run_git(&seed, &["push", "origin", "master"]);

        let clone_out = std::process::Command::new("git")
            .args(["clone", bare.to_str().unwrap(), clone.to_str().unwrap()])
            .output()
            .expect("git clone");
        assert!(clone_out.status.success());
        // Unset origin/HEAD and remove the working-tree config so the initial bootstrap load
        // falls back to defaults while the GitHub-authoritative `master` reload loads the config.
        run_git(&clone, &["remote", "set-head", "origin", "-d"]);
        std::fs::remove_file(clone.join(".fabrica/config.yml")).unwrap();

        let reloaded_secret = "synthetic_reloaded_secret_value_98765";
        let opts = DoctorOptions {
            repo_dir: clone,
            explicit_config: None,
            cli_overrides: CliOverrides {
                repo: Some("acme/demo".to_string()),
                ..Default::default()
            },
            prefer_origin_main: true,
            refresh_remote: false,
            offline: false,
        };

        let outcome = run_doctor_with(&opts, StubGhExecutor::supported(), |key| match key {
            "GH_TOKEN" => Some("ghp_synthetic_agent_token_12345".to_string()),
            "FABRICA_RELOADED_SECRET" => Some(reloaded_secret.to_string()),
            _ => None,
        })
        .await;

        assert_eq!(outcome.report.default_branch.as_deref(), Some("master"));
        let policy: Vec<_> = outcome
            .report
            .checks
            .iter()
            .filter(|c| c.name == "merge_policy")
            .collect();
        assert_eq!(policy.len(), 1);
        assert_eq!(policy[0].status, CheckStatus::Fail);
        assert!(policy[0].detail.contains("merge_queue"));
        let backlog: Vec<_> = outcome
            .report
            .checks
            .iter()
            .filter(|c| c.name == "backlog_conflict_policy")
            .collect();
        assert_eq!(backlog.len(), 1);
        assert_eq!(backlog[0].status, CheckStatus::Pass);
        assert_eq!(backlog[0].detail, "prefer (max_deferral_age_seconds: 37)");
        assert!(
            outcome
                .report
                .config_source
                .as_deref()
                .is_some_and(|s| s.contains("origin/master")),
            "expected config_source from origin/master, got {:?}",
            outcome.report.config_source
        );
        let redacted = outcome.redactor.redact(&format!("token={reloaded_secret}"));
        assert!(
            !redacted.contains(reloaded_secret),
            "expected reloaded secret to be redacted by DoctorOutcome.redactor, got: {redacted}"
        );
        assert!(redacted.contains("[REDACTED]"));
    }

    #[test]
    fn evaluate_copilot_help_flags_checks_context_and_reasoning_only_when_configured() {
        let base_help = "\
      --add-dir <directory>
      --allow-tool [<tools>...]
      --deny-tool [<tools>...]
      --disable-builtin-mcps
      --no-custom-instructions
      --output-format <format>
      --sandbox
      --secret-env-vars [<vars>...]
      --sync-session[=<on|off>]
      --usage-output-file <file>
";
        let default_check = evaluate_copilot_help_flags(
            base_help,
            CopilotProbeOptions {
                sandbox: true,
                reasoning_effort: false,
                context_tier: false,
            },
        );
        assert_eq!(default_check.status, CheckStatus::Pass);

        let missing_check = evaluate_copilot_help_flags(
            base_help,
            CopilotProbeOptions {
                sandbox: true,
                reasoning_effort: true,
                context_tier: true,
            },
        );
        assert_eq!(missing_check.status, CheckStatus::Fail);
        assert!(missing_check.detail.contains("--reasoning-effort"));
        assert!(missing_check.detail.contains("--context"));

        let full_help =
            format!("{base_help}      --reasoning-effort <level>\n      --context <tier>\n");
        let full_check = evaluate_copilot_help_flags(
            &full_help,
            CopilotProbeOptions {
                sandbox: true,
                reasoning_effort: true,
                context_tier: true,
            },
        );
        assert_eq!(full_check.status, CheckStatus::Pass);
        assert!(full_check.detail.contains("context_tier=true"));
        assert!(full_check.detail.contains("reasoning_effort=true"));
    }

    #[tokio::test]
    async fn preflight_probes_blocked_by_capabilities_for_native_merged_and_table_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let native_cfg = tmp.path().join("native.yml");
        std::fs::write(
            &native_cfg,
            "version: 1\nrepo: acme/demo\nbacklog:\n  backend: issue\n  dependency_source: native\n",
        )
        .unwrap();

        // 1. Native mode on an unsupported host fails preflight.
        let native_unsupported = run_doctor_with(
            &DoctorOptions {
                repo_dir: tmp.path().to_path_buf(),
                explicit_config: Some(native_cfg.clone()),
                cli_overrides: CliOverrides {
                    repo: Some("acme/demo".to_string()),
                    ..Default::default()
                },
                prefer_origin_main: false,
                refresh_remote: false,
                offline: false,
            },
            StubGhExecutor::unsupported_blocked_by(),
            |key| match key {
                "GH_TOKEN" => Some("ghp_synthetic_agent_token_12345".to_string()),
                _ => None,
            },
        )
        .await;

        assert!(!native_unsupported.report.ok);
        assert_eq!(native_unsupported.exit_code(), ExitCode::FAILURE);
        let dep_check = native_unsupported
            .report
            .checks
            .iter()
            .find(|c| c.name == "backlog_dependency_source")
            .expect("expected backlog_dependency_source check");
        assert_eq!(dep_check.status, CheckStatus::Fail);
        assert!(dep_check.detail.contains("native"));
        assert!(dep_check.detail.contains("blockedBy"));
        assert_eq!(native_unsupported.report.backlog_issue, Some(7));

        // 2. Native mode on supported host passes backlog_dependency_source.
        let native_supported = run_doctor_with(
            &DoctorOptions {
                repo_dir: tmp.path().to_path_buf(),
                explicit_config: Some(native_cfg),
                cli_overrides: CliOverrides {
                    repo: Some("acme/demo".to_string()),
                    ..Default::default()
                },
                prefer_origin_main: false,
                refresh_remote: false,
                offline: false,
            },
            StubGhExecutor::supported(),
            |key| match key {
                "GH_TOKEN" => Some("ghp_synthetic_agent_token_12345".to_string()),
                _ => None,
            },
        )
        .await;
        assert!(
            native_supported
                .report
                .checks
                .iter()
                .any(|c| c.name == "backlog_dependency_source" && c.status == CheckStatus::Pass),
            "checks={:?}",
            native_supported.report.checks
        );
        assert!(
            native_supported
                .work_graph_capabilities
                .as_ref()
                .is_some_and(|c| c.blocked_by)
        );

        // 3. Merged mode on unsupported host warns and records fallback capability (no config error).
        let merged_cfg = tmp.path().join("merged.yml");
        std::fs::write(
            &merged_cfg,
            "version: 1\nrepo: acme/demo\nbacklog:\n  backend: issue\n  dependency_source: merged\n",
        )
        .unwrap();
        let merged_unsupported = run_doctor_with(
            &DoctorOptions {
                repo_dir: tmp.path().to_path_buf(),
                explicit_config: Some(merged_cfg),
                cli_overrides: CliOverrides {
                    repo: Some("acme/demo".to_string()),
                    ..Default::default()
                },
                prefer_origin_main: false,
                refresh_remote: false,
                offline: false,
            },
            StubGhExecutor::unsupported_blocked_by(),
            |key| match key {
                "GH_TOKEN" => Some("ghp_synthetic_agent_token_12345".to_string()),
                _ => None,
            },
        )
        .await;
        let merged_check = merged_unsupported
            .report
            .checks
            .iter()
            .find(|c| c.name == "backlog_dependency_source")
            .expect("expected backlog_dependency_source check");
        assert_eq!(merged_check.status, CheckStatus::Warn);
        assert!(merged_check.detail.contains("falling back"));
        assert!(merged_check.detail.contains("table"));
        assert!(
            merged_unsupported
                .work_graph_capabilities
                .as_ref()
                .is_some_and(|c| !c.blocked_by)
        );

        // 4. Table mode passes without needing blocked_by support.
        let table_cfg = tmp.path().join("table.yml");
        std::fs::write(
            &table_cfg,
            "version: 1\nrepo: acme/demo\nbacklog:\n  backend: issue\n  dependency_source: table\n",
        )
        .unwrap();
        let table_outcome = run_doctor_with(
            &DoctorOptions {
                repo_dir: tmp.path().to_path_buf(),
                explicit_config: Some(table_cfg),
                cli_overrides: CliOverrides {
                    repo: Some("acme/demo".to_string()),
                    ..Default::default()
                },
                prefer_origin_main: false,
                refresh_remote: false,
                offline: false,
            },
            StubGhExecutor::unsupported_blocked_by(),
            |key| match key {
                "GH_TOKEN" => Some("ghp_synthetic_agent_token_12345".to_string()),
                _ => None,
            },
        )
        .await;
        assert!(
            table_outcome
                .report
                .checks
                .iter()
                .any(|c| c.name == "backlog_dependency_source" && c.status == CheckStatus::Pass)
        );
        assert!(table_outcome.work_graph_capabilities.is_none());

        // 5. project_v2 fails only with the backend diagnostic.
        let project_cfg = tmp.path().join("project.yml");
        std::fs::write(
            &project_cfg,
            "version: 1\nrepo: acme/demo\nbacklog:\n  backend: project_v2\n  project_v2:\n    number: 7\n",
        )
        .unwrap();
        let project_outcome = run_doctor_with(
            &DoctorOptions {
                repo_dir: tmp.path().to_path_buf(),
                explicit_config: Some(project_cfg),
                cli_overrides: CliOverrides {
                    repo: Some("acme/demo".to_string()),
                    ..Default::default()
                },
                prefer_origin_main: false,
                refresh_remote: false,
                offline: false,
            },
            StubGhExecutor::supported(),
            |key| match key {
                "GH_TOKEN" => Some("ghp_synthetic_agent_token_12345".to_string()),
                _ => None,
            },
        )
        .await;
        assert!(!project_outcome.report.ok);
        assert_eq!(project_outcome.exit_code(), ExitCode::FAILURE);
        assert!(project_outcome.report.checks.iter().any(|c| {
            c.name == "backlog_issue"
                && c.status == CheckStatus::Fail
                && c.detail.contains("project_v2")
        }));
        assert!(
            project_outcome
                .report
                .checks
                .iter()
                .all(|c| c.name != "backlog_dependency_source"),
            "project_v2 should fail only with the backend diagnostic, not probe issue dependency_source"
        );
    }

    #[test]
    fn checks_write_requires_an_upgraded_app_only_in_enforce_mode() {
        use GitHubCheckRunsMode::{Auto, Enforce, Off};
        for app in [
            None,
            Some(("example-agent", AgentAppCapabilities::default())),
        ] {
            assert!(evaluate_checks_write_check(Off, app).is_none());
            let warning = evaluate_checks_write_check(Auto, app).unwrap();
            assert_eq!(warning.status, CheckStatus::Warn);
            assert!(warning.detail.contains(if app.is_some() {
                "/example-agent/permissions"
            } else {
                "GH_TOKEN"
            }));
            assert_eq!(
                evaluate_checks_write_check(Enforce, app).unwrap().status,
                CheckStatus::Fail
            );
        }
        let granted = AgentAppCapabilities {
            checks_write: true,
            ..Default::default()
        };
        assert_eq!(
            evaluate_checks_write_check(Enforce, Some(("example-agent", granted)))
                .unwrap()
                .status,
            CheckStatus::Pass
        );
    }

    #[tokio::test]
    async fn statuses_read_is_optional_and_points_to_the_verified_app() {
        let missing = evaluate_statuses_read_check(None, AgentAppCapabilities::default(), async {
            Ok("example-agent".into())
        })
        .await;
        assert_eq!(missing.status, CheckStatus::Warn);
        assert!(missing.detail.contains("statuses: read"));
        assert!(
            missing
                .detail
                .contains("https://github.com/settings/apps/example-agent/permissions")
        );
        assert!(missing.detail.contains("accept"));

        let granted = evaluate_statuses_read_check(
            Some(&FabricaConfig::default()),
            AgentAppCapabilities {
                statuses_read: true,
                ..Default::default()
            },
            async { panic!("granted permissions need no upgrade URL") },
        )
        .await;
        assert_eq!(granted.status, CheckStatus::Pass);
        assert!(granted.detail.contains("statuses: read"));
        assert!(!granted.detail.contains("https://"));
    }

    #[tokio::test]
    async fn disabled_commit_status_polling_passes_for_both_apps_without_upgrade_hints() {
        let mut config = FabricaConfig::default();
        config.checks.include_commit_statuses = false;
        let agent =
            evaluate_statuses_read_check(Some(&config), AgentAppCapabilities::default(), async {
                Ok("example-agent".into())
            })
            .await;
        let reader =
            evaluate_read_only_app_installation(Some(&config), 42, &BTreeMap::new(), async {
                panic!("disabled polling must not look up the read-only App")
            })
            .await;
        for check in [agent, reader] {
            assert_eq!(check.status, CheckStatus::Pass);
            assert!(check.detail.contains("Commit Status polling disabled"));
            assert!(!check.detail.contains("https://"));
        }
    }

    #[tokio::test]
    async fn read_only_app_reports_statuses_read_from_verified_permissions() {
        let config = FabricaConfig::default();
        let mut permissions = BTreeMap::from([("contents".into(), "read".into())]);
        let missing = evaluate_read_only_app_installation(Some(&config), 42, &permissions, async {
            Ok("example-reader".into())
        })
        .await;
        assert_eq!(missing.status, CheckStatus::Warn);
        assert!(missing.detail.contains("installation 42"));
        assert!(missing.detail.contains("statuses: read missing"));
        assert!(
            missing
                .detail
                .contains("https://github.com/settings/apps/example-reader/permissions")
        );

        permissions.insert("statuses".into(), "read".into());
        let granted = evaluate_read_only_app_installation(Some(&config), 42, &permissions, async {
            panic!("granted permissions need no upgrade URL")
        })
        .await;
        assert_eq!(granted.status, CheckStatus::Pass);
        assert!(granted.detail.contains("statuses: read granted"));
    }

    #[tokio::test]
    async fn read_only_app_slug_lookup_failure_keeps_missing_permission_nonfatal() {
        let check = evaluate_read_only_app_installation(None, 42, &BTreeMap::new(), async {
            Err("GET /app unavailable".into())
        })
        .await;
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(check.detail.contains("statuses: read missing"));
        assert!(check.detail.contains("GET /app unavailable"));
        assert!(!check.detail.contains("https://"));
    }

    #[test]
    fn backlog_preflight_reports_default_and_unsupported_preference_fallback() {
        let check = |yaml| {
            let loaded = crate::config_loader::load_yaml(
                Some(yaml),
                crate::config_loader::ConfigSource::OriginBranch("main".into()),
                &fabrica_core::config::EnvOverrides::default(),
                &CliOverrides::default(),
            )
            .unwrap();
            build_config_checks(&loaded, &Version::new(1, 0, 0))
                .into_iter()
                .find(|c| c.name == "backlog_conflict_policy")
                .unwrap()
        };
        let default = check("version: 1");
        assert_eq!(default.status, CheckStatus::Pass);
        assert!(default.detail.contains("off"));
        let fallback = check(
            "version: 1\nbacklog:\n  backend: project_v2\n  project_v2: {number: 7}\n  conflict_policy: prefer\n  max_deferral_age_seconds: 1",
        );
        assert_eq!(fallback.status, CheckStatus::Warn);
        assert!(fallback.detail.contains("project_v2") && fallback.detail.contains("off"));
    }

    #[test]
    fn decomposition_preflight_warns_on_shared_effective_family_only_when_active() {
        let mut loaded = LoadedConfig {
            config: FabricaConfig::default(),
            source: crate::config_loader::ConfigSource::BuiltInDefaults,
            diversity_warning: None,
        };
        loaded.config.models.decomposition = Some("gpt-5.2".into());
        loaded.config.models.decomposition_critique = Some("gpt-5.3".into());
        let warns = |cfg: &LoadedConfig| {
            build_config_checks(cfg, &Version::new(1, 0, 0))
                .iter()
                .any(|c| c.name == "decomposition_model_diversity" && c.status == CheckStatus::Warn)
        };
        assert!(!warns(&loaded));
        loaded.config.decomposition.mode = fabrica_core::config::DecompositionMode::Manual;
        assert!(warns(&loaded));
        loaded.config.decomposition.require_critique = false;
        assert!(!warns(&loaded));
    }

    #[test]
    fn trusted_agent_logins_check_warns_for_bot_without_peers_and_passes_with_peers() {
        let empty_cfg = FabricaConfig::default();

        let bot_no_peers =
            evaluate_trusted_agent_logins_check("acme-agent-alejandro[bot]", &empty_cfg);
        assert_eq!(bot_no_peers.status, CheckStatus::Warn);
        assert!(bot_no_peers.detail.contains("agents.trusted_logins"));
        assert!(bot_no_peers.detail.contains("FABRICA_TRUSTED_AGENT_LOGINS"));

        let mut self_only_cfg = FabricaConfig::default();
        self_only_cfg.agents.trusted_logins = vec!["acme-agent-alejandro[bot]".to_string()];
        let bot_self_only =
            evaluate_trusted_agent_logins_check("Acme-Agent-Alejandro[BOT]", &self_only_cfg);
        assert_eq!(bot_self_only.status, CheckStatus::Warn);

        let mut pool_cfg = FabricaConfig::default();
        pool_cfg.agents.trusted_logins = vec![
            "acme-agent-alejandro[bot]".to_string(),
            "acme-agent-beatriz[bot]".to_string(),
        ];
        let bot_with_peer =
            evaluate_trusted_agent_logins_check("acme-agent-alejandro[bot]", &pool_cfg);
        assert_eq!(bot_with_peer.status, CheckStatus::Pass);
        assert!(bot_with_peer.detail.contains("1 trusted peer"));
    }

    #[test]
    fn trusted_agent_logins_check_explains_machine_user_pools_without_requiring_peers() {
        let mut config = FabricaConfig::default();
        for logins in [vec![], vec!["Agent-Alpha".to_string()]] {
            config.agents.trusted_logins = logins;
            let check = evaluate_trusted_agent_logins_check("agent-alpha", &config);
            assert_eq!(check.status, CheckStatus::Pass);
            assert!(check.detail.contains("single agent"));
            assert!(check.detail.contains("multi-agent GH_TOKEN"));
            assert!(check.detail.contains("all automated peers"));
            assert!(check.detail.contains("not human reviewers"));
            assert!(check.detail.contains("agents.trusted_logins"));
        }

        config.agents.trusted_logins = vec!["Agent-Alpha".to_string(), "agent-beta".to_string()];
        let check = evaluate_trusted_agent_logins_check("agent-alpha", &config);
        assert_eq!(check.status, CheckStatus::Pass);
        assert!(check.detail.contains("1 trusted peer"));
        assert!(!check.detail.contains("single agent"));
    }
}
