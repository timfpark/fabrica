//! Durable handoff from the one-shot manifest conversion to a shared pool.

use super::{
    ManifestConversionResult, PoolServiceError, ProvisionOptions, SecretString,
    ensure_pool_dir_secure, lock_pool, save_pool_json, write_file_atomically_with,
};
use fabrica_core::pool::{
    POOL_FILE_VERSION, PoolAppRecord, PoolFile, ProvisionAppPlan, READ_ONLY_APP_SLUG_KEY,
    pool_json_path,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

pub(super) const INVALID: &str = "check pool.json version, repository binding and App records";
pub(super) const RECOVER: &str =
    "recover the existing App and key before retrying; do not register it again";
const PENDING: &str = "registration needs recovery: reconcile the pool's private recovery-*.json with GitHub, pool.json and the key before removing it; do not register again";
const UNSAVED: &str = "App registered but recovery could not be saved; recover the App and key in GitHub before retrying; do not register again";

pub(super) fn snapshot(opts: &ProvisionOptions) -> Result<Value, &'static str> {
    let path = pool_json_path(&opts.pool_dir);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| INVALID),
        Err(e) if e.kind() == ErrorKind::NotFound && !path.is_symlink() => {
            serde_json::to_value(PoolFile::empty(&opts.repo)).map_err(|_| INVALID)
        }
        Err(_) => Err("cannot read pool.json"),
    }
}

pub(super) fn parse_pool(
    opts: &ProvisionOptions,
    snapshot: &Value,
) -> Result<PoolFile, &'static str> {
    let pool = PoolFile::deserialize(snapshot).map_err(|_| INVALID)?;
    if !snapshot.is_object()
        || pool.version != POOL_FILE_VERSION
        || opts.per_repo && !pool.repo.eq_ignore_ascii_case(&opts.repo)
    {
        return Err(INVALID);
    }
    Ok(pool)
}

pub(super) fn record<'a>(pool: &'a PoolFile, key: &str) -> Option<&'a PoolAppRecord> {
    if key == READ_ONLY_APP_SLUG_KEY {
        pool.read_only_app.as_ref()
    } else {
        pool.agents.get(key)
    }
}

pub(super) fn check_recovery<'a>(
    dir: &Path,
    keys: impl IntoIterator<Item = &'a str>,
) -> Result<(), &'static str> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(RECOVER),
    };
    let prefixes: Vec<_> = keys
        .into_iter()
        .map(|key| format!("recovery-{key}-"))
        .collect();
    for entry in entries {
        let name = entry.map_err(|_| RECOVER)?.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".json") && prefixes.iter().any(|prefix| name.starts_with(prefix)) {
            return Err(PENDING);
        }
    }
    Ok(())
}

fn overlaps(other: &PoolAppRecord, plan: &ProvisionAppPlan) -> bool {
    other.app_slug.eq_ignore_ascii_case(&plan.app_name)
        || other.slug_key.eq_ignore_ascii_case(&plan.slug_key)
        || Path::new(&other.key_file) == plan.key_path
}

pub(super) fn ensure_empty(pool: &PoolFile, plan: &ProvisionAppPlan) -> Result<(), &'static str> {
    if record(pool, &plan.slug_key).is_some()
        || plan.key_path.try_exists().map_err(|_| RECOVER)?
        || plan.key_path.is_symlink()
        || pool
            .agents
            .values()
            .chain(&pool.read_only_app)
            .any(|other| overlaps(other, plan))
    {
        return Err(RECOVER);
    }
    Ok(())
}

pub(super) fn check_available(
    opts: &ProvisionOptions,
    plan: &ProvisionAppPlan,
) -> Result<(), &'static str> {
    check_recovery(&opts.pool_dir, [plan.slug_key.as_str()])?;
    let pool = parse_pool(opts, &snapshot(opts)?)?;
    ensure_empty(&pool, plan)
}

const INVALID_OUTPUT: &str = "--webhook-secret-file must be a new absolute file in an existing, secure directory outside Git checkouts";
const CONFLICT: &str =
    "--webhook-secret-file conflicts with a pool directory, manifest or credential";

fn webhook_directory(parent: &Path) -> Result<PathBuf, &'static str> {
    let dir = parent.canonicalize().map_err(|_| INVALID_OUTPUT)?;
    let metadata = dir.metadata().map_err(|_| INVALID_OUTPUT)?;
    if !metadata.is_dir() || metadata.permissions().readonly() {
        return Err(INVALID_OUTPUT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o022 != 0 {
            return Err(INVALID_OUTPUT);
        }
    }
    for ancestor in dir.ancestors() {
        if !matches!(ancestor.join(".git").symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound)
        {
            return Err(INVALID_OUTPUT);
        }
    }
    Ok(dir)
}

pub(super) struct WebhookOutput<'a> {
    parent: &'a Path,
    dir: PathBuf,
    name: &'a str,
}

impl<'a> WebhookOutput<'a> {
    pub(super) fn prepare(
        path: &'a Path,
        opts: &ProvisionOptions,
        pool: &PoolFile,
    ) -> Result<Self, &'static str> {
        if !cfg!(unix) {
            return Err("webhook secret output requires Unix file permissions");
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or(INVALID_OUTPUT)?;
        let parent = path.parent().ok_or(INVALID_OUTPUT)?;
        if !path.is_absolute()
            || parent.join(name).as_os_str() != path.as_os_str()
            || name.eq_ignore_ascii_case(".git")
            || !matches!(path.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound)
        {
            return Err(INVALID_OUTPUT);
        }
        let dir = webhook_directory(parent)?;

        let pool_dir = std::path::absolute(&opts.pool_dir).map_err(|_| CONFLICT)?;
        let conflicts = |other: &Path| {
            other
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
                && other.parent().and_then(|p| p.canonicalize().ok()).as_ref() == Some(&dir)
        };
        let lower = name.to_ascii_lowercase();
        if pool_dir.ancestors().any(conflicts)
            || (pool_dir.canonicalize().as_ref().ok() == Some(&dir)
                && (lower == "pool.json"
                    || path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("pem"))
                    || lower.starts_with("recovery-")))
            || pool
                .agents
                .values()
                .any(|app| std::path::absolute(&app.key_file).is_ok_and(|key| conflicts(&key)))
        {
            return Err(CONFLICT);
        }
        if !opts.dry_run {
            tempfile::tempfile_in(&dir)
                .map_err(|_| "cannot write to --webhook-secret-file directory")?;
        }
        Ok(Self { parent, dir, name })
    }

    pub(super) fn save(self, secret: Option<&SecretString>) -> Result<(), PoolServiceError> {
        let secret = secret.ok_or(PoolServiceError::Registration(
            "missing webhook_secret in manifest conversion response",
        ))?;
        // The browser interaction may have taken minutes. Recheck before publishing without replacement.
        if webhook_directory(self.parent).map_err(PoolServiceError::Registration)? != self.dir {
            return Err(PoolServiceError::Registration(
                "webhook output directory changed during registration",
            ));
        }
        write_file_atomically_with(&self.dir, self.name, 0o600, false, |file| {
            file.write_all(secret.expose().as_bytes())
        })?;
        Ok(())
    }
}

#[derive(Serialize)]
struct Recovery<'a> {
    repo: &'a str,
    app: &'a PoolAppRecord,
    pem: &'a str,
}

pub(super) fn store_registration(
    opts: &ProvisionOptions,
    plan: &ProvisionAppPlan,
    converted: ManifestConversionResult,
) -> Result<(Value, PoolAppRecord), &'static str> {
    let (app, pem) = converted.into_registration(plan);
    let dir = &opts.pool_dir;
    ensure_pool_dir_secure(dir).map_err(|_| UNSAVED)?;
    // Never depend on a readable pool or a free canonical key path to retain the conversion.
    let name = format!("recovery-{}-{}.json", plan.slug_key, uuid::Uuid::new_v4());
    let recovery = Recovery {
        repo: &opts.repo,
        app: &app,
        pem: pem.expose(),
    };
    let path = write_file_atomically_with(dir, &name, 0o400, false, |file| {
        serde_json::to_writer(file, &recovery).map_err(std::io::Error::other)
    })
    .map_err(|_| UNSAVED)?;

    let _lock = lock_pool(dir).map_err(|_| PENDING)?;
    let mut latest = snapshot(opts).map_err(|_| PENDING)?;
    let mut pool = parse_pool(opts, &latest).map_err(|_| PENDING)?;
    let existing = if plan.is_read_only {
        pool.read_only_app.take()
    } else {
        pool.agents.remove(&plan.slug_key)
    };
    if app.app_slug != plan.app_name
        || pool
            .agents
            .values()
            .chain(&pool.read_only_app)
            .any(|other| other.app_id == app.app_id || overlaps(other, plan))
    {
        return Err(PENDING);
    }
    if let Some(current) = existing {
        if current.app_id != app.app_id
            || current.slug_key != app.slug_key
            || current.app_slug != app.app_slug
            || current.bot_login.trim_start_matches('@') != app.bot_login
            || Path::new(&current.key_file) != plan.key_path
            || plan.key_path.is_symlink()
            || !plan.key_path.is_file()
            || fs::read(&plan.key_path).map_err(|_| PENDING)? != pem.expose().as_bytes()
        {
            return Err(PENDING);
        }
    } else {
        let slot = if plan.is_read_only {
            &mut latest["read_only_app"]
        } else {
            &mut latest["agents"][&plan.slug_key]
        };
        *slot = serde_json::to_value(&app).map_err(|_| PENDING)?;
        let key_name = format!("{}.pem", plan.slug_key);
        write_file_atomically_with(dir, &key_name, 0o400, false, |file| {
            file.write_all(pem.expose().as_bytes())
        })
        .map_err(|_| PENDING)?;
        save_pool_json(dir, &latest).map_err(|_| PENDING)?;
    }
    fs::remove_file(path).map_err(|_| PENDING)?;
    Ok((latest, app))
}
