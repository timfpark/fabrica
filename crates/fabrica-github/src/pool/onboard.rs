//! Selected-only pool onboarding. A recorded App is never a registration candidate,
//! even when its key is missing or GitHub cannot verify the installation.

use super::registration::{
    INVALID, RECOVER, check_recovery, ensure_empty, parse_pool, record, snapshot,
    store_registration,
};
use super::{
    AgentAppCapabilities, GitHubAppError, ProvisionOptions,
    fetch_authenticated_app_info_with_base_url, inspect_agent_app_installation,
    start_manifest_loopback_server,
};
use fabrica_core::config::{FabricaConfig, GitHubCheckRunsMode};
use fabrica_core::pool::{
    PoolAppRecord, PoolFile, ProvisionAppPlan, ProvisionPlanRequest, READ_ONLY_APP_SLUG_KEY,
    SPANISH_ROSTER, app_installation_url, build_agent_app_manifest, build_provision_plan,
    build_read_only_app_manifest, describe_browser_identity, format_manifest_permissions,
    sanitize_slug_segment, validate_github_api_base_url,
};
use fabrica_core::secret::SecretRedactor;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

const CHANGED: &str = "pool changed since preview; review the selection again";

fn resolve(pool: &PoolFile, name: &str) -> Result<String, &'static str> {
    if name.is_empty() || name.eq_ignore_ascii_case(READ_ONLY_APP_SLUG_KEY) {
        return Err("choose a nonempty write identity, not the read-only App");
    }
    let mut matches = pool.agents.iter().filter(|(key, app)| {
        [key.as_str(), &app.slug_key, &app.display_name]
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(name))
    });
    if let Some((key, app)) = matches.next() {
        if matches.next().is_some() {
            return Err("ambiguous agent name; use a unique pool slug");
        }
        if key != &app.slug_key
            || key == READ_ONLY_APP_SLUG_KEY
            || sanitize_slug_segment(key) != *key
            || key.is_empty()
        {
            return Err(INVALID);
        }
        return Ok(key.clone());
    }
    SPANISH_ROSTER
        .iter()
        .find(|entry| {
            entry.name.eq_ignore_ascii_case(name) || entry.slug.eq_ignore_ascii_case(name)
        })
        .map(|entry| entry.slug.to_owned())
        .ok_or("unknown agent name; use an existing identity or a listed roster name")
}

fn selected(pool: &PoolFile, names: &str, approvals: u8) -> Result<Vec<String>, &'static str> {
    let mut keys = Vec::new();
    for name in names.split(',').map(str::trim) {
        let key = resolve(pool, name)?;
        if keys.contains(&key) {
            return Err("duplicate agent selection");
        }
        keys.push(key);
    }
    if keys.len() <= usize::from(approvals) {
        return Err(
            "not enough distinct write identities for the required approvals plus an author",
        );
    }
    keys.push(READ_ONLY_APP_SLUG_KEY.into());
    Ok(keys)
}

fn slot<'a>(snapshot: &'a Value, key: &str) -> &'a Value {
    if key == READ_ONLY_APP_SLUG_KEY {
        &snapshot["read_only_app"]
    } else {
        &snapshot["agents"][key]
    }
}

#[derive(PartialEq, Eq)]
enum Access {
    Verified(AgentAppCapabilities),
    Install,
    Register(ProvisionAppPlan),
    Blocked(&'static str),
}

struct Identity {
    key: String,
    slug: String,
    access: Access,
}

async fn inspect(
    opts: &ProvisionOptions,
    app: &PoolAppRecord,
    read_only: bool,
    cfg: &FabricaConfig,
    redactor: &SecretRedactor,
) -> Access {
    let path = Path::new(&app.key_file);
    if !path.is_file() {
        return Access::Blocked(RECOVER);
    }
    let Ok(info) =
        fetch_authenticated_app_info_with_base_url(&opts.api_base_url, &app.app_id, path, redactor)
            .await
    else {
        return Access::Blocked("cannot authenticate App; check its key and GitHub access");
    };
    if info.id.to_string() != app.app_id
        || !info.slug.eq_ignore_ascii_case(&app.app_slug)
        || !info
            .bot_login()
            .eq_ignore_ascii_case(app.bot_login.trim_start_matches('@'))
    {
        return Access::Blocked("authenticated App does not match pool.json");
    }
    let installation = match inspect_agent_app_installation(
        &opts.api_base_url,
        &app.app_id,
        path,
        &opts.repo,
        redactor,
    )
    .await
    {
        Ok(installation) => installation,
        Err(GitHubAppError::InstallationNotFound(_)) => return Access::Install,
        Err(_) => return Access::Blocked("cannot verify installation; check GitHub access"),
    };
    if installation.is_suspended() {
        return Access::Blocked(
            "App installation is suspended; an administrator must restore the existing installation, not register a replacement",
        );
    }
    if read_only {
        return match installation.verify_read_only() {
            Ok((_, permissions)) => {
                Access::Verified(AgentAppCapabilities::from_permissions(&permissions))
            }
            Err(_) => Access::Blocked("context App must have strictly read-only permissions"),
        };
    }
    if let Some(warning) = installation.administration_warning() {
        return Access::Blocked(warning);
    }
    let Ok((_, permissions)) = installation.verify_agent() else {
        return Access::Blocked(
            "check write grants for contents, issues, pull requests and actions",
        );
    };
    let caps = AgentAppCapabilities::from_permissions(&permissions);
    if cfg.checks.github_check_runs.mode == GitHubCheckRunsMode::Enforce && !caps.checks_write {
        return Access::Blocked(
            "Check Runs: change needed - repository policy requires checks: write; update the existing App and approve its installation permissions",
        );
    }
    Access::Verified(caps)
}

pub struct IdentityPlan {
    opts: ProvisionOptions,
    snapshot: Value,
    identities: Vec<Identity>,
    check_runs: GitHubCheckRunsMode,
    include_commit_statuses: bool,
}

impl IdentityPlan {
    pub async fn preview(
        opts: ProvisionOptions,
        names: &str,
        cfg: &FabricaConfig,
        redactor: &SecretRedactor,
    ) -> Result<Self, &'static str> {
        validate_github_api_base_url(&opts.api_base_url).map_err(|_| "invalid GitHub API URL")?;
        let snapshot = snapshot(&opts)?;
        let pool = parse_pool(&opts, &snapshot)?;
        let keys = selected(&pool, names, cfg.review.required_approvals)?;
        check_recovery(&opts.pool_dir, keys.iter().map(String::as_str))?;
        let roster = build_provision_plan(
            &ProvisionPlanRequest {
                repo: &opts.repo,
                org: opts.org.as_deref(),
                per_repo: opts.per_repo,
                prefix: None,
                pool_dir: &opts.pool_dir,
                count: Some(SPANISH_ROSTER.len()),
                name: None,
                readonly_only: false,
                skip_readonly: false,
            },
            &pool,
            |_| true,
        )
        .map_err(|_| INVALID)?;
        let mut identities = Vec::new();
        let mut ids = BTreeSet::new();
        let mut slugs = BTreeSet::new();
        for key in keys {
            let (slug, access) = if let Some(app) = record(&pool, &key) {
                if app.slug_key != key
                    || app.app_slug.is_empty()
                    || sanitize_slug_segment(&app.app_slug) != app.app_slug
                    || !ids.insert(&app.app_id)
                    || !slugs.insert(&app.app_slug)
                {
                    return Err("invalid or duplicate App identity in pool.json");
                }
                let access =
                    inspect(&opts, app, key == READ_ONLY_APP_SLUG_KEY, cfg, redactor).await;
                (app.app_slug.clone(), access)
            } else {
                let app = roster
                    .agents
                    .iter()
                    .chain(&roster.read_only_app)
                    .find(|app| app.slug_key == key)
                    .ok_or(INVALID)?;
                ensure_empty(&pool, app)?;
                (app.app_name.clone(), Access::Register(app.clone()))
            };
            identities.push(Identity { key, slug, access });
        }
        Ok(Self {
            opts,
            snapshot,
            identities,
            check_runs: cfg.checks.github_check_runs.mode,
            include_commit_statuses: cfg.checks.include_commit_statuses,
        })
    }

    pub fn describe(&self, redactor: &SecretRedactor, mut show: impl FnMut(&str)) {
        let mut new_write = false;
        let mut new_context = false;
        for Identity { key, slug, access } in &self.identities {
            let role = if key == READ_ONLY_APP_SLUG_KEY {
                "read-only"
            } else {
                "write"
            };
            let action = match access {
                Access::Verified(_) => "baseline verified; reuse unchanged",
                Access::Install => "reuse App and key; add target installation; grants pending",
                Access::Register(app) => {
                    new_write |= !app.is_read_only;
                    new_context |= app.is_read_only;
                    "register App, save key and install on target; grants pending"
                }
                Access::Blocked(reason) => reason,
            };
            show(&redactor.redact(&format!("  {role} {key} (@{slug}[bot]): {action}")));
            if let Access::Verified(caps) = access {
                if key != READ_ONLY_APP_SLUG_KEY && self.check_runs != GitHubCheckRunsMode::Off {
                    show(&redactor.redact(&format!(
                        "    Check Runs: {}",
                        caps.checks_write_detail(slug)
                    )));
                }
                if self.include_commit_statuses {
                    show(&redactor.redact(&format!(
                        "    Commit Statuses: {}",
                        caps.statuses_read_detail(slug)
                    )));
                }
            }
        }
        if new_write || new_context {
            let browser = describe_browser_identity(&self.opts.repo, self.opts.org.as_deref());
            show(&redactor.redact(&format!("Registration browser: {browser}")));
            if new_write {
                show(&format!(
                    "  New write App permissions: {}",
                    format_manifest_permissions(false)
                ));
            }
            if new_context {
                show(&format!(
                    "  New read-only App permissions: {}",
                    format_manifest_permissions(true)
                ));
            }
        }
    }

    pub fn needs_changes(&self) -> Result<bool, &'static str> {
        for identity in &self.identities {
            if let Access::Blocked(reason) = identity.access {
                return Err(reason);
            }
        }
        Ok(self
            .identities
            .iter()
            .any(|i| !matches!(i.access, Access::Verified(_))))
    }

    fn check_preview(&self) -> Result<(), &'static str> {
        check_recovery(
            &self.opts.pool_dir,
            self.identities.iter().map(|i| i.key.as_str()),
        )?;
        if snapshot(&self.opts)? != self.snapshot {
            return Err(CHANGED);
        }
        Ok(())
    }

    /// Return only the verified selection, never unrelated pool identities or telemetry.
    fn verified_pool(self) -> Result<PoolFile, &'static str> {
        self.check_preview()?;
        let mut pool = parse_pool(&self.opts, &self.snapshot)?;
        pool.agents.retain(|key, _| {
            key != READ_ONLY_APP_SLUG_KEY && self.identities.iter().any(|i| i.key == *key)
        });
        pool.telemetry = None;
        pool.repo = self.opts.repo;
        Ok(pool)
    }

    pub async fn apply(
        mut self,
        cfg: &FabricaConfig,
        redactor: &SecretRedactor,
        mut show: impl FnMut(&str),
    ) -> Result<PoolFile, &'static str> {
        if !self.needs_changes()? {
            return self.verified_pool();
        }
        let opts = &self.opts;
        self.check_preview()?;
        let pool = parse_pool(opts, &self.snapshot)?;
        for identity in &self.identities {
            if let Some(app) = record(&pool, &identity.key)
                && inspect(
                    opts,
                    app,
                    identity.key == READ_ONLY_APP_SLUG_KEY,
                    cfg,
                    redactor,
                )
                .await
                    != identity.access
            {
                return Err(
                    "installation or permissions changed since preview; review the selection again",
                );
            }
        }
        for identity in &self.identities {
            let Access::Register(app) = &identity.access else {
                continue;
            };
            self.check_preview()?;
            ensure_empty(&parse_pool(opts, &self.snapshot)?, app)?;
            let session = start_manifest_loopback_server(
                &app.app_name,
                &opts.repo,
                opts.org.as_deref(),
                &opts.api_base_url,
                &opts.web_base_url,
                opts.callback_timeout,
                if app.is_read_only {
                    build_read_only_app_manifest
                } else {
                    build_agent_app_manifest
                },
            )
            .await
            .map_err(|_| "cannot start local registration callback")?;
            show(&redactor.redact(&format!(
                "Open {} to register {}. After redirect add only {}; keep other repositories selected.",
                session.start_url(), app.app_name, opts.repo
            )));
            let (converted, _) = session.wait_for_conversion(redactor).await.map_err(
                |_| "registration incomplete; check GitHub for an existing App before retrying",
            )?;
            let (latest, _) = store_registration(opts, app, converted)?;
            // A completed conversion is durable, but no other selection was approved to change.
            if self.identities.iter().any(|other| {
                other.key != identity.key
                    && slot(&latest, &other.key) != slot(&self.snapshot, &other.key)
            }) {
                return Err(CHANGED);
            }
            self.snapshot = latest;
        }
        self.check_preview()?;
        let pool = parse_pool(opts, &self.snapshot)?;
        let mut ids = BTreeSet::new();
        for identity in &mut self.identities {
            let app = record(&pool, &identity.key).ok_or(INVALID)?;
            if !ids.insert(&app.app_id) {
                return Err("duplicate App identity after registration");
            }
            let access = inspect(
                opts,
                app,
                identity.key == READ_ONLY_APP_SLUG_KEY,
                cfg,
                redactor,
            )
            .await;
            if access == Access::Install {
                if matches!(identity.access, Access::Verified(_)) {
                    return Err("installation changed since preview");
                }
                let url = app_installation_url(&opts.web_base_url, &app.app_slug);
                show(&redactor.redact(&format!(
                    "Add only {} without removing other repositories: {url}",
                    opts.repo
                )));
            }
            identity.access = access;
        }
        self.describe(redactor, &mut show);
        if self.needs_changes()? {
            return Err(
                "browser installation pending; finish the listed steps and select the same names",
            );
        }
        self.verified_pool()
    }
}
