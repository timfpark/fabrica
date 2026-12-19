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
const INCONCLUSIVE: &str =
    "installation probe inconclusive; check GitHub access and retry before changing grants";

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
    Installed(Installation),
    Install,
    Register(ProvisionAppPlan),
    Blocked(&'static str),
}

#[derive(PartialEq, Eq)]
struct Installation {
    id: u64,
    settings: Option<String>,
    checks: Option<Grant>,
    statuses: Option<Grant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Grant {
    Granted,
    Missing,
    AwaitingApproval,
    UnknownRequest,
}

impl Grant {
    fn compare(effective: bool, requested: Option<bool>) -> Self {
        match (effective, requested) {
            (true, _) => Self::Granted,
            (false, Some(true)) => Self::AwaitingApproval,
            (false, Some(false)) => Self::Missing,
            (false, None) => Self::UnknownRequest,
        }
    }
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
        return Access::Blocked("App probe inconclusive; check its key and GitHub access");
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
        Err(GitHubAppError::Suspended) => {
            return Access::Blocked(
                "App installation is suspended; an administrator must restore the existing installation, not register a replacement",
            );
        }
        Err(_) => return Access::Blocked(INCONCLUSIVE),
    };
    let (id, permissions) = if read_only {
        let Ok(verified) = installation.verify_read_only() else {
            return Access::Blocked("context App must have strictly read-only permissions");
        };
        verified
    } else {
        if let Some(warning) = installation.administration_warning() {
            return Access::Blocked(warning);
        }
        let Ok(verified) = installation.verify_agent() else {
            return Access::Blocked(
                "check write grants for contents, issues, pull requests and actions",
            );
        };
        verified
    };
    let effective = AgentAppCapabilities::from_permissions(&permissions);
    let requested = info
        .permissions
        .as_ref()
        .map(AgentAppCapabilities::from_permissions);
    Access::Installed(Installation {
        id,
        settings: info.permissions_settings(),
        checks: (!read_only && cfg.checks.github_check_runs.mode != GitHubCheckRunsMode::Off)
            .then(|| Grant::compare(effective.checks_write, requested.map(|c| c.checks_write))),
        statuses: cfg
            .checks
            .include_commit_statuses
            .then(|| Grant::compare(effective.statuses_read, requested.map(|c| c.statuses_read))),
    })
}

pub struct IdentityPlan {
    opts: ProvisionOptions,
    snapshot: Value,
    identities: Vec<Identity>,
    check_runs: GitHubCheckRunsMode,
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
                webhook_url: None,
                webhook_secret_file: None,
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
        })
    }

    fn describe_grants(&self, installation: &Installation, mut show: impl FnMut(&str)) -> bool {
        let mut upgrade = false;
        let checks_impact = if self.check_runs == GitHubCheckRunsMode::Enforce {
            "required (enforce); launch blocked"
        } else {
            "optional (auto); publication skipped, use PR feedback"
        };
        for (grant, feature, setting, impact) in [
            (
                installation.checks,
                "Check Runs: checks: write",
                "Checks (Read & write)",
                checks_impact,
            ),
            (
                installation.statuses,
                "Commit Statuses: statuses: read",
                "Commit statuses (Read-only)",
                "optional; legacy statuses may be unavailable",
            ),
        ] {
            let Some(grant) = grant else { continue };
            if grant == Grant::Granted {
                show(&format!("    {feature} granted"));
                continue;
            }
            upgrade = true;
            show(&format!("    {feature} missing; {impact}."));
            if grant == Grant::AwaitingApproval {
                show(
                    "      Already requested by the App; check whether installation approval is pending or declined.",
                );
            } else {
                let action = if grant == Grant::UnknownRequest {
                    "registration permissions unknown; check before enabling"
                } else {
                    "enable"
                };
                let settings = installation.settings.as_deref().unwrap_or(
                    "owner Settings > Developer settings > GitHub Apps > Edit > Permissions & events"
                );
                show(&format!(
                    "      App owner: {action} {setting} under Repository permissions at {settings}"
                ));
            }
        }
        if upgrade {
            let owner = self
                .opts
                .org
                .as_ref()
                .map_or_else(String::new, |org| format!("/organizations/{org}"));
            show(&format!(
                "    Installation administrator for {}: review and approve only the listed changes at https://github.com{owner}/settings/installations/{} without changing repository selection.",
                self.opts.repo, installation.id
            ));
        }
        upgrade
    }

    pub fn describe(&self, redactor: &SecretRedactor, mut show: impl FnMut(&str)) {
        let mut new_write = false;
        let mut new_context = false;
        let mut upgrades = false;
        for Identity { key, slug, access } in &self.identities {
            let role = if key == READ_ONLY_APP_SLUG_KEY {
                "read-only"
            } else {
                "write"
            };
            let action = match access {
                Access::Installed(_) => "baseline verified; reuse existing App and key",
                Access::Install => {
                    "target installation missing or pending; check for an outstanding request before installing the existing App"
                }
                Access::Register(app) => {
                    new_write |= !app.is_read_only;
                    new_context |= app.is_read_only;
                    "register App, save key and install on target; grants pending"
                }
                Access::Blocked(reason) => reason,
            };
            show(&redactor.redact(&format!("  {role} {key} (@{slug}[bot]): {action}")));
            if let Access::Installed(installation) = access {
                upgrades |= self.describe_grants(installation, |line| show(&redactor.redact(line)));
            }
        }
        if upgrades {
            show(
                "Decline broader changes. After approval, rerun `fabrica onboard` with the same pool and names to verify live grants with online doctor.",
            );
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
            if self.check_runs == GitHubCheckRunsMode::Enforce
                && let Access::Installed(installation) = &identity.access
                && installation
                    .checks
                    .is_some_and(|grant| grant != Grant::Granted)
            {
                return Err(
                    "checks: write required on every writer; after approval select the same pool and names",
                );
            }
        }
        Ok(self
            .identities
            .iter()
            .any(|i| !matches!(i.access, Access::Installed(_))))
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
            let (converted, _) = session
                .wait_for_conversion(&mut redactor.clone())
                .await
                .map_err(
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
                if matches!(identity.access, Access::Installed(_)) {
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
