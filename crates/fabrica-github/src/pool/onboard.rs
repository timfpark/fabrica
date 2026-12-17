//! Selected-only pool onboarding. A recorded App is never a registration candidate,
//! even when its key is missing or GitHub cannot verify the installation.

use super::{
    AgentAppCapabilities, GitHubAppError, ManifestConversionResult, ProvisionOptions,
    ensure_pool_dir_secure, fetch_authenticated_app_info_with_base_url,
    inspect_agent_app_installation, save_pool_json, start_manifest_loopback_server,
    write_file_atomically_with,
};
use fabrica_core::config::{FabricaConfig, GitHubCheckRunsMode};
use fabrica_core::pool::{
    POOL_FILE_VERSION, PoolAppRecord, PoolFile, ProvisionAppPlan, ProvisionPlanRequest,
    READ_ONLY_APP_SLUG_KEY, SPANISH_ROSTER, app_installation_url, build_agent_app_manifest,
    build_provision_plan, build_read_only_app_manifest, describe_browser_identity,
    format_manifest_permissions, pool_json_path, sanitize_slug_segment,
    validate_github_api_base_url,
};
use fabrica_core::secret::SecretRedactor;
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

const CHANGED: &str = "pool changed since preview; review the selection again";
const INVALID: &str = "check pool.json version, repository binding and App records";
const RECOVER: &str = "recover the existing App and key before retrying; do not register it again";

fn snapshot(opts: &ProvisionOptions) -> Result<Value, &'static str> {
    let path = pool_json_path(&opts.pool_dir);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| INVALID),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => {
            serde_json::to_value(PoolFile::empty(&opts.repo)).map_err(|_| INVALID)
        }
        Err(_) => Err("cannot read pool.json"),
    }
}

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

fn record<'a>(pool: &'a PoolFile, key: &str) -> Option<&'a PoolAppRecord> {
    if key == READ_ONLY_APP_SLUG_KEY {
        pool.read_only_app.as_ref()
    } else {
        pool.agents.get(key)
    }
}

#[derive(PartialEq, Eq)]
enum Access {
    Verified,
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
    if read_only {
        if installation.verify_read_only().is_err() {
            return Access::Blocked("context App must have strictly read-only permissions");
        }
    } else {
        if let Some(warning) = installation.administration_warning() {
            return Access::Blocked(warning);
        }
        let Ok((_, permissions)) = installation.verify_agent() else {
            return Access::Blocked(
                "check write grants for contents, issues, pull requests and actions",
            );
        };
        if cfg.checks.github_check_runs.mode == GitHubCheckRunsMode::Enforce
            && !AgentAppCapabilities::from_permissions(&permissions).checks_write
        {
            return Access::Blocked("repository policy requires checks: write");
        }
    }
    Access::Verified
}

pub struct IdentityPlan {
    opts: ProvisionOptions,
    snapshot: Value,
    identities: Vec<Identity>,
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
        let pool: PoolFile = serde_json::from_value(snapshot.clone()).map_err(|_| INVALID)?;
        if pool.version != POOL_FILE_VERSION
            || opts.per_repo && !pool.repo.eq_ignore_ascii_case(&opts.repo)
        {
            return Err(INVALID);
        }
        let keys = selected(&pool, names, cfg.review.required_approvals)?;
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
                if app.key_path.try_exists().map_err(|_| RECOVER)?
                    || app.key_path.is_symlink()
                    || pool
                        .agents
                        .values()
                        .chain(&pool.read_only_app)
                        .any(|other| {
                            other.app_slug.eq_ignore_ascii_case(&app.app_name)
                                || Path::new(&other.key_file) == app.key_path
                        })
                {
                    return Err(RECOVER);
                }
                (app.app_name.clone(), Access::Register(app.clone()))
            };
            identities.push(Identity { key, slug, access });
        }
        Ok(Self {
            opts,
            snapshot,
            identities,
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
                Access::Verified => "verified; reuse unchanged",
                Access::Install => "reuse App and key; add target installation",
                Access::Register(app) => {
                    new_write |= !app.is_read_only;
                    new_context |= app.is_read_only;
                    "register App, save key and install on target"
                }
                Access::Blocked(reason) => reason,
            };
            show(&redactor.redact(&format!("  {role} {key} (@{slug}[bot]): {action}")));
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
        Ok(self.identities.iter().any(|i| i.access != Access::Verified))
    }

    /// Return only the verified selection, never unrelated pool identities or telemetry.
    fn verified_pool(self) -> Result<PoolFile, &'static str> {
        if snapshot(&self.opts)? != self.snapshot {
            return Err(CHANGED);
        }
        let mut pool: PoolFile = serde_json::from_value(self.snapshot).map_err(|_| INVALID)?;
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
        if snapshot(opts)? != self.snapshot {
            return Err(CHANGED);
        }
        for identity in &self.identities {
            let Access::Register(app) = &identity.access else {
                continue;
            };
            if app.key_path.try_exists().map_err(|_| RECOVER)? || app.key_path.is_symlink() {
                return Err(RECOVER);
            }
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
            if snapshot(opts)? != self.snapshot {
                return Err(CHANGED);
            }
            store_registration(opts, app, converted, &mut self.snapshot)?;
        }
        let pool: PoolFile = serde_json::from_value(self.snapshot.clone()).map_err(|_| INVALID)?;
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
                if identity.access == Access::Verified {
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

fn store_registration(
    opts: &ProvisionOptions,
    app: &ProvisionAppPlan,
    converted: ManifestConversionResult,
    snapshot: &mut Value,
) -> Result<(), &'static str> {
    if converted.slug != app.app_name {
        return Err("unexpected registered App; inspect GitHub before continuing");
    }
    ensure_pool_dir_secure(&opts.pool_dir).map_err(|_| RECOVER)?;
    let path = write_file_atomically_with(
        &opts.pool_dir,
        &format!("{}.pem", app.slug_key),
        0o400,
        false,
        |file| file.write_all(converted.pem.expose().as_bytes()),
    )
    .map_err(|_| RECOVER)?;
    let record = converted.into_record(app, &path);
    // Patch just this entry so even legacy fields and unrelated repository metadata survive.
    let slot = if app.is_read_only {
        &mut snapshot["read_only_app"]
    } else {
        &mut snapshot["agents"][&app.slug_key]
    };
    *slot = serde_json::to_value(record).map_err(|_| RECOVER)?;
    save_pool_json(&opts.pool_dir, snapshot).map_err(|_| RECOVER)?;
    Ok(())
}
