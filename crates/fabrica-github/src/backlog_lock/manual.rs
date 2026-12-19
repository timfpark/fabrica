//! Operator-facing ADR 0004 leases. No Backlog Issue reads or writes.

mod profile;

use super::{BacklogLockClient, BacklogLockLease};
use crate::gh::GhClient;
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::backlog_lock::{
    BACKLOG_LOCK_REF, BACKLOG_LOCK_REF_PATH, LockCommitMetadata, LockPurpose, clamp_ttl_seconds,
    evaluate_lock_expiry,
};
use fabrica_core::config::LocksConfig;
use fabrica_core::secret::{SecretRedactor, TELEMETRY_READ_TOKEN_ENV};
use fabrica_core::telemetry::{CorrelationContext, NoopMetricsSinkPort, NoopTelemetrySink};
use process_wrap::tokio::TokioCommandWrap;
use profile::Profile;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Client<'a> = BacklogLockClient<'a, &'a Profile>;

#[derive(Clone, Copy)]
pub enum Operation<'a> {
    Status,
    Acquire,
    Verify,
    Release,
    Exec(&'a [OsString]),
}

pub struct ManualLock<'a> {
    pub operation: Operation<'a>,
    pub repo: Option<&'a str>,
    pub remote: &'a str,
    pub gh_user: Option<&'a str>,
    pub use_keyring: bool,
    pub purpose: LockPurpose,
    pub issue: Option<u64>,
    pub locks: LocksConfig,
    pub sha: Option<&'a str>,
    pub state_file: Option<&'a Path>,
    pub dry_run: bool,
}

impl ManualLock<'_> {
    pub async fn run(&self, redactor: &mut SecretRedactor) -> Result<(Value, u8)> {
        if self.sha.is_some() && !matches!(self.operation, Operation::Verify | Operation::Release) {
            return Err("--sha applies only to verify and release".into());
        }
        let profile =
            Profile::resolve(self.repo, self.remote, self.gh_user, self.use_keyring).await?;
        redactor.register(&profile.token);
        let gh = GhClient::with_executor(&profile, None, redactor.clone());
        let (actor, _) = gh.whoami().await?;
        if actor.login.trim().is_empty()
            || self
                .gh_user
                .is_some_and(|name| !actor.login.eq_ignore_ascii_case(name))
        {
            return Err("authenticated user does not match selected profile".into());
        }
        let mut client = BacklogLockClient::new(
            &gh,
            &profile.repo,
            None,
            self.locks.clone(),
            actor.login,
            Uuid::new_v4().to_string(),
            &NoopTelemetrySink,
            &NoopMetricsSinkPort,
            CorrelationContext::default(),
        );
        client.manual = true;
        match self.operation {
            Operation::Status => Ok((inspect(&client).await?, 0)),
            Operation::Verify | Operation::Release => self.resume(&profile, &client).await,
            Operation::Acquire | Operation::Exec(_) if self.dry_run => {
                client.resolve_tree_sha().await?;
                let current = inspect(&client).await?;
                Ok((
                    json!({
                        "dry_run": true,
                        "action": if matches!(self.operation, Operation::Acquire) { "acquire" } else { "exec" },
                        "repo": profile.repo, "host": profile.host, "lock_ref": BACKLOG_LOCK_REF,
                        "holder": client.holder, "purpose": self.purpose, "issue_number": self.issue,
                        "ttl_seconds": self.locks.backlog_ttl_seconds, "current_state": current["state"],
                    }),
                    0,
                ))
            }
            Operation::Acquire | Operation::Exec(_) => {
                self.acquire(&profile, &client, redactor).await
            }
        }
    }

    async fn state_path(&self) -> Result<Option<PathBuf>> {
        if let Some(path) = self.state_file {
            return Ok(Some(std::path::absolute(path)?));
        }
        let output = tokio::process::Command::new("git")
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .env_remove(TELEMETRY_READ_TOKEN_ENV)
            .output()
            .await;
        if matches!(&output, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            return Ok(None);
        }
        let output = output?;
        if !output.status.success() {
            return Ok(None);
        }
        Ok(Some(
            Path::new(std::str::from_utf8(&output.stdout)?.trim_end())
                .join("fabrica-backlog-lock.json"),
        ))
    }

    async fn resume(&self, profile: &Profile, client: &Client<'_>) -> Result<(Value, u8)> {
        let path = if self.sha.is_some() && matches!(self.operation, Operation::Verify) {
            None
        } else {
            self.state_path().await?
        };
        let sha = if let Some(raw) = self.sha {
            raw.to_ascii_lowercase()
        } else {
            let saved = read_state(
                path.as_deref()
                    .ok_or("cannot locate Git directory; pass --state-file or --sha")?,
            )?;
            if saved["repo"] != profile.repo
                || saved["host"] != profile.host
                || saved["lock_ref"] != BACKLOG_LOCK_REF
            {
                return Err("state file belongs to another repository or ref".into());
            }
            saved["sha"].as_str().ok_or("missing state SHA")?.to_owned()
        };
        if !is_valid_sha40(&sha) {
            return Err("expected a full 40-hex lock SHA".into());
        }
        let mut report = json!({
            "host": profile.host, "repo": profile.repo, "lock_ref": BACKLOG_LOCK_REF,
            "expected_sha": sha, "dry_run": self.dry_run,
        });
        let observed = client
            .gh
            .get_git_ref(&profile.repo, BACKLOG_LOCK_REF_PATH)
            .await?
            .sha;
        let release = matches!(self.operation, Operation::Release);
        if release && observed.is_none() {
            report["reason"] = json!("already_absent");
            report["verified"] = json!(false);
        } else {
            if observed.as_deref() != Some(&sha) {
                return Err("lock ownership lost: expected SHA does not match live ref".into());
            }
            // Never trust timestamps, TTL or holder from local state.
            let commit = client.gh.get_git_commit(&profile.repo, &sha).await?;
            let meta = LockCommitMetadata::parse_for_ref(&commit.message, BACKLOG_LOCK_REF)?;
            if commit.sha != sha || !meta.holder.eq_ignore_ascii_case(&client.holder) {
                return Err("lock commit does not belong to the selected identity".into());
            }
            let lease = BacklogLockLease {
                lock_ref: meta.lock_ref,
                lock_id: meta.lock_id,
                lock_sha: sha.clone(),
                holder: meta.holder,
                run_id: meta.run_id,
                purpose: meta.purpose,
                issue_number: meta.issue_number,
                committer_date: commit.committer_date,
                ttl_seconds: clamp_ttl_seconds(
                    Some(meta.ttl_seconds),
                    self.locks.backlog_ttl_seconds,
                )
                .0,
                attempt: 0,
                wait_ms: 0,
                acquired_utc: meta.acquired_at,
                acquired_at: Instant::now(),
                lost: false,
                released: false,
            };
            report["sha"] = json!(sha);
            report["verified"] = json!(true);
            if !release {
                report["remaining_seconds"] = json!(client.verify_pre_write_fencing(&lease).await?);
                return Ok((report, 0));
            }
            if !self.dry_run {
                release_owned(client, lease).await?;
            }
        }
        report["action"] = json!("release");
        if !self.dry_run {
            if let Some(path) = path {
                remove_matching(&path, profile, &sha)?;
            }
            report["released"] = json!(true);
        }
        Ok((report, 0))
    }

    async fn acquire(
        &self,
        profile: &Profile,
        client: &Client<'_>,
        redactor: &SecretRedactor,
    ) -> Result<(Value, u8)> {
        let path = self
            .state_path()
            .await?
            .ok_or("cannot locate Git directory; pass --state-file")?;
        let interrupt = matches!(self.operation, Operation::Exec(_))
            .then(interruption)
            .transpose()?;
        let lease = client.acquire(self.purpose, self.issue).await?;
        let sha = lease.lock_sha.clone();
        let mut report = json!({
            "repo": profile.repo, "host": profile.host, "lock_ref": lease.lock_ref,
            "sha": sha, "lock_id": lease.lock_id, "run_id": lease.run_id, "holder": lease.holder,
            "purpose": lease.purpose, "issue_number": lease.issue_number, "committer_date": lease.committer_date,
            "ttl_seconds": lease.ttl_seconds, "attempt": lease.attempt, "state_file": path.display().to_string(),
        });
        if let Err(err) = save_state(&path, &report) {
            release_owned(client, lease).await?;
            return Err(err);
        }
        let (Operation::Exec(command), Some(interrupt)) = (self.operation, interrupt) else {
            return Ok((report, 0));
        };
        let outcome = async {
            tokio::pin!(interrupt);
            tokio::select! {
                biased;
                code = &mut interrupt => return Ok(code),
                fence = client.verify_pre_write_fencing(&lease) => { fence?; }
            }
            execute(command, &lease, profile, &path, redactor, interrupt).await
        }
        .await;
        let cleanup = release_owned(client, lease)
            .await
            .and_then(|()| remove_matching(&path, profile, &sha));
        if let Err(err) = cleanup {
            if let Ok(code @ 1..) = outcome {
                report["release_error"] = json!(redactor.redact(&err.to_string()));
                report["released"] = json!(false);
                return Ok((report, code));
            }
            return Err(err);
        }
        let code = outcome?;
        report["released"] = json!(true);
        report["exit_code"] = json!(code);
        Ok((report, code))
    }
}

async fn inspect(client: &Client<'_>) -> Result<Value> {
    let lookup = client
        .gh
        .get_git_ref(&client.repo, BACKLOG_LOCK_REF_PATH)
        .await?;
    let mut report =
        json!({"repo": client.repo, "lock_ref": BACKLOG_LOCK_REF, "state": "unlocked"});
    if let Some(sha) = lookup.sha {
        let now = client.server_now(lookup.server_date)?;
        let commit = client.gh.get_git_commit(&client.repo, &sha).await?;
        let meta = LockCommitMetadata::parse_for_ref(&commit.message, BACKLOG_LOCK_REF)?;
        let (ttl, _) = clamp_ttl_seconds(Some(meta.ttl_seconds), client.locks.backlog_ttl_seconds);
        let expiry = evaluate_lock_expiry(
            now,
            commit.committer_date,
            ttl,
            client.locks.clock_skew_grace_seconds,
        );
        report = json!({
            "repo": client.repo, "lock_ref": BACKLOG_LOCK_REF, "sha": sha,
            "state": if expiry.expired { "expired" } else { "locked" },
            "holder": meta.holder, "lock_id": meta.lock_id, "run_id": meta.run_id,
            "purpose": meta.purpose, "issue_number": meta.issue_number, "server_now": now,
            "committer_date": commit.committer_date, "effective_ttl_seconds": ttl,
            "remaining_seconds": (expiry.expires_at - now).num_seconds(),
            "expired_by_seconds": expiry.expired_by_seconds.max(0),
        });
    }
    Ok(report)
}

async fn release_owned(client: &Client<'_>, lease: BacklogLockLease) -> Result<()> {
    let report = client.release(lease).await?;
    if !report.verified {
        return Err("refusing release: lock ownership changed".into());
    }
    Ok(())
}

fn save_state(path: &Path, report: &Value) -> Result<()> {
    let parent = path.parent().ok_or("invalid state file path")?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut file, report)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn read_state(path: &Path) -> Result<Value> {
    let file = fs::File::open(path)
        .map_err(|e| format!("cannot open lock state; pass --sha or --state-file: {e}"))?;
    Ok(serde_json::from_reader(file)?)
}

fn remove_matching(path: &Path, profile: &Profile, sha: &str) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let saved = read_state(path)?;
    if saved["sha"] == sha
        && saved["repo"] == profile.repo
        && saved["host"] == profile.host
        && saved["lock_ref"] == BACKLOG_LOCK_REF
    {
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(unix)]
fn interruption() -> Result<impl Future<Output = u8>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => 130,
            _ = terminate.recv() => 143,
        }
    })
}

#[cfg(not(unix))]
fn interruption() -> Result<impl Future<Output = u8>> {
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
        130
    })
}

async fn execute(
    command: &[OsString],
    lease: &BacklogLockLease,
    profile: &Profile,
    path: &Path,
    redactor: &SecretRedactor,
    interrupt: impl Future<Output = u8>,
) -> Result<u8> {
    let (program, args) = command.split_first().ok_or("exec requires -- <command>")?;
    let mut wrap = TokioCommandWrap::with_new(program, |cmd| {
        profile.configure_child(cmd);
        cmd.args(args)
            .env("FABRICA_BACKLOG_LOCK_SHA", &lease.lock_sha)
            .env("FABRICA_BACKLOG_LOCK_ID", &lease.lock_id)
            .env("FABRICA_BACKLOG_REPO", &profile.repo)
            .env("FABRICA_BACKLOG_STATE_FILE", path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    });
    #[cfg(unix)]
    wrap.wrap(process_wrap::tokio::ProcessSession);
    let mut child = wrap.spawn()?;
    let stdout = child.stdout().take().ok_or("missing child stdout")?;
    let stderr = child.stderr().take().ok_or("missing child stderr")?;
    let wait = async {
        tokio::select! {
            code = interrupt => {
                std::pin::Pin::from(child.kill()).await?;
                Ok(code)
            }
            status = std::pin::Pin::from(child.wait()) => {
                let status = status?;
                #[cfg(unix)]
                if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
                    return Ok(u8::try_from(128 + signal).unwrap_or(1));
                }
                Ok::<_, std::io::Error>(status.code().and_then(|n| u8::try_from(n).ok()).unwrap_or(1))
            }
        }
    };
    let (status, out, err) = tokio::join!(wait, relay(stdout, redactor), relay(stderr, redactor));
    out?;
    err?;
    Ok(status?)
}

async fn relay(stream: impl AsyncRead + Unpin, redactor: &SecretRedactor) -> std::io::Result<()> {
    let mut lines = BufReader::new(stream).split(b'\n');
    while let Some(line) = lines.next_segment().await? {
        writeln!(
            std::io::stderr(),
            "{}",
            redactor.redact(&String::from_utf8_lossy(&line))
        )?;
    }
    Ok(())
}
