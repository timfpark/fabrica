use clap::Args;
use fabrica_core::diagnostics::validate_read_only_token;
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_github::app::build_app_jwt;
use fabrica_telemetry::GitHubWebhookReceiver;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Notify;

#[derive(Debug, Args)]
pub(super) struct WebhookArgs {
    /// Shared read-only GitHub App ID. Requires --webhook-secret-file and --webhook-repo.
    #[arg(long, env = "FABRICA_TELEMETRY_WEBHOOK_APP_ID")]
    webhook_app_id: Option<NonZeroU64>,

    /// Private file containing the shared App webhook secret, mounted read-only.
    #[arg(
        long,
        env = "FABRICA_TELEMETRY_WEBHOOK_SECRET_FILE",
        hide_env_values = true
    )]
    webhook_secret_file: Option<PathBuf>,

    /// Allowed `INSTALLATION_ID:REPOSITORY_ID:OWNER/NAME` (repeat or comma-separate).
    #[arg(long, env = "FABRICA_TELEMETRY_WEBHOOK_REPOS", value_delimiter = ',')]
    webhook_repo: Vec<String>,

    /// Keep recovery enabled but unmount the configured webhook route for draining.
    #[arg(long, env = "FABRICA_TELEMETRY_WEBHOOK_PAUSED")]
    pub(super) webhook_paused: bool,
}

impl WebhookArgs {
    pub(super) fn configured(&self) -> bool {
        self.webhook_app_id.is_some()
            || self.webhook_secret_file.is_some()
            || !self.webhook_repo.is_empty()
            || self.webhook_paused
    }

    pub(super) fn receiver(
        &self,
        rest_repos: &[String],
        notify: Arc<Notify>,
        redactor: &mut SecretRedactor,
        bearers: [Option<&str>; 2],
    ) -> Result<Arc<GitHubWebhookReceiver>, &'static str> {
        let app = self.webhook_app_id.ok_or("missing --webhook-app-id")?;
        let file = self
            .webhook_secret_file
            .as_deref()
            .ok_or("missing --webhook-secret-file")?;
        if self.webhook_repo.is_empty() {
            return Err("missing --webhook-repo");
        }

        let mut mappings = BTreeMap::new();
        let mut ids = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut owners = BTreeMap::new();
        let mut installations = BTreeMap::new();
        for entry in &self.webhook_repo {
            let invalid = "expected --webhook-repo INSTALLATION_ID:REPOSITORY_ID:OWNER/NAME";
            let mut fields = entry.trim().splitn(3, ':');
            let installation = fields.next().ok_or(invalid)?.parse().map_err(|_| invalid)?;
            let id = fields.next().ok_or(invalid)?.parse().map_err(|_| invalid)?;
            let name = fields.next().ok_or(invalid)?;
            let (owner, repo) =
                fabrica_core::pool::validate_repo_slug(name).map_err(|_| invalid)?;
            if name.contains("..") || owner == "." || repo == "." {
                return Err(invalid);
            }
            let owner = owner.to_ascii_lowercase();
            if owners
                .insert(installation, owner.clone())
                .is_some_and(|old| old != owner)
                || installations
                    .insert(owner, installation)
                    .is_some_and(|old| old != installation)
            {
                return Err("inconsistent webhook installation and repository owner");
            }
            if !ids.insert(id) || !names.insert(name.to_ascii_lowercase()) {
                return Err("duplicate webhook repository ID or name");
            }
            if !rest_repos.is_empty() && !rest_repos.iter().any(|repo| repo == name) {
                return Err("each webhook repository must also be in --repos when set");
            }
            mappings.insert((installation, id), name.to_owned());
        }
        let secret = read_secret(file)?;
        redactor.register(&secret);
        if bearers
            .into_iter()
            .flatten()
            .any(|token| token.trim() == secret.expose().trim())
        {
            return Err("webhook secret must differ from telemetry bearer tokens");
        }
        validate_recovery_credentials(app, &secret)?;
        GitHubWebhookReceiver::new(app, secret, mappings, notify).map(Arc::new)
    }
}

fn read_secret(path: &Path) -> Result<SecretString, &'static str> {
    let invalid = "expected a private, readable, single-line webhook secret file";
    if !path.is_file() {
        return Err(invalid);
    }
    let mut file = std::fs::File::open(path).map_err(|_| invalid)?;
    let metadata = file.metadata().map_err(|_| invalid)?;
    if !metadata.is_file() {
        return Err(invalid);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err("webhook secret file must be accessible only by its owner");
        }
    }
    let mut value = String::new();
    file.read_to_string(&mut value).map_err(|_| invalid)?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    let secret = SecretString::new(value);
    if secret.expose().trim().is_empty() || secret.expose().contains(['\r', '\n', '\0']) {
        return Err(invalid);
    }
    Ok(secret)
}

// The polling-only client permits GH_TOKEN fallback and defers PEM loading.
// Ingress must have its own usable recovery credentials even when GitHub is down.
fn validate_recovery_credentials(
    app: NonZeroU64,
    secret: &SecretString,
) -> Result<(), &'static str> {
    let missing = "webhook recovery requires the matching read-only GitHub App ID and key or FABRICA_GITHUB_READ_TOKEN";
    match (
        std::env::var_os("FABRICA_GITHUB_READ_APP_ID"),
        std::env::var_os("FABRICA_GITHUB_READ_APP_KEY_FILE"),
    ) {
        (Some(id), Some(path)) => {
            let id = id.to_str().ok_or(missing)?;
            let path = path
                .to_str()
                .filter(|p| !p.trim().is_empty())
                .ok_or(missing)?;
            if id.parse() != Ok(app) {
                return Err("webhook App ID must match the read-only GitHub App ID");
            }
            build_app_jwt(id, Path::new(path))
                .map_err(|_| "invalid read-only GitHub App key file for webhook recovery")?;
        }
        (None, None) => {
            let token =
                SecretString::new(std::env::var("FABRICA_GITHUB_READ_TOKEN").map_err(|_| missing)?);
            if token.expose().trim() == secret.expose().trim() {
                return Err("webhook secret must differ from the read-only GitHub token");
            }
            if token.expose().contains(char::is_whitespace) {
                return Err(missing);
            }
            validate_read_only_token(token.expose(), std::env::var("GH_TOKEN").ok().as_deref())
                .map_err(|_| missing)?;
        }
        _ => return Err(missing),
    }
    Ok(())
}
