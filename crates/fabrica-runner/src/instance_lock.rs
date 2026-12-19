use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;

/// Dedicated non-zero exit code emitted when another `fabrica run` process on the same host
/// already holds the `(repo, agent)` advisory instance lock. Recognized by `tools/run-agent`
/// to fail fast without spin-retrying.
pub const DUPLICATE_INSTANCE_EXIT_CODE: u8 = 78;

/// Optional environment variable override for the host instance-lock directory (primarily for
/// tests and custom operator layouts).
pub const INSTANCE_LOCK_DIR_ENV: &str = "FABRICA_INSTANCE_LOCK_DIR";

const MAX_SEGMENT_LEN: usize = 64;
const HOLDER_READ_ATTEMPTS: usize = 5;
const HOLDER_READ_RETRY_DELAY: Duration = Duration::from_millis(10);

/// Diagnostic metadata recorded inside the advisory lock file by the active runner instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceLockMetadata {
    pub pid: u32,
    pub run_id: String,
    pub repo: String,
    pub agent: String,
    pub repo_root: PathBuf,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_poll_after: Option<DateTime<Utc>>,
}

/// Errors returned while acquiring the same-host `(repo, agent)` instance lock.
#[derive(Debug, Error)]
pub enum InstanceLockError {
    #[error("{}", format_already_running(repo, agent, lock_path, holder.as_deref()))]
    AlreadyRunning {
        repo: String,
        agent: String,
        lock_path: PathBuf,
        holder: Option<Box<InstanceLockMetadata>>,
    },

    #[error("failed to access instance lock '{}': {source}", lock_path.display())]
    Io {
        lock_path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

fn format_already_running(
    repo: &str,
    agent: &str,
    lock_path: &Path,
    holder: Option<&InstanceLockMetadata>,
) -> String {
    match holder {
        Some(h) => format!(
            "duplicate runner instance for ({repo}, {agent}): lock is already held by pid {}, run_id={}, repo={}, repo_root={}, started_at={} (lock file: {})",
            h.pid,
            h.run_id,
            h.repo,
            h.repo_root.display(),
            h.started_at.to_rfc3339(),
            lock_path.display(),
        ),
        None => format!(
            "duplicate runner instance for ({repo}, {agent}): lock is already held by another running process (lock file: {})",
            lock_path.display(),
        ),
    }
}

/// RAII guard holding an exclusive OS advisory file lock (`File::try_lock()`) for a single
/// `(repo, agent)` runner instance on this host.
///
/// Dropping the guard explicitly unlocks the open file description (`File::unlock()`) before
/// closing the descriptor so concurrent subprocess spawns cannot transiently keep the `flock(2)`
/// lock alive via an inherited descriptor prior to `exec`. On abrupt termination (`SIGKILL` /
/// `OOMKill`), the OS kernel automatically releases the lock. The lock file itself is
/// intentionally left on disk on drop to avoid the Unix `flock(2)` unlink race between concurrent
/// starters.
#[derive(Debug)]
pub struct InstanceLockGuard {
    file: File,
    pub previous: Option<InstanceLockMetadata>,
    #[cfg_attr(not(test), allow(dead_code))]
    path: PathBuf,
    #[cfg_attr(not(test), allow(dead_code))]
    metadata: InstanceLockMetadata,
}

impl Drop for InstanceLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl InstanceLockGuard {
    pub fn save_delivery_poll(&self, until: DateTime<Utc>) -> std::io::Result<()> {
        let mut metadata = self.metadata.clone();
        metadata.delivery_poll_after = Some(until);
        write_metadata(&mut self.file.try_clone()?, &metadata)
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(test)]
    pub fn metadata(&self) -> &InstanceLockMetadata {
        &self.metadata
    }
}

/// Resolves the host-scoped instance-lock directory from environment variables:
/// `FABRICA_INSTANCE_LOCK_DIR` > `XDG_RUNTIME_DIR` > `XDG_STATE_HOME` > `HOME/.local/state` >
/// `std::env::temp_dir()/fabrica-locks`.
pub fn resolve_lock_dir() -> PathBuf {
    resolve_lock_dir_with(|key| std::env::var(key).ok())
}

pub fn resolve_lock_dir_with<F>(env_lookup: F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    let non_empty = |key: &str| {
        env_lookup(key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };

    if let Some(override_dir) = non_empty(INSTANCE_LOCK_DIR_ENV) {
        return PathBuf::from(override_dir);
    }
    if let Some(runtime_dir) = non_empty("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime_dir).join("fabrica").join("locks");
    }
    if let Some(state_home) = non_empty("XDG_STATE_HOME") {
        return PathBuf::from(state_home).join("fabrica").join("locks");
    }
    if let Some(home) = non_empty("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("fabrica")
            .join("locks");
    }
    std::env::temp_dir().join("fabrica-locks")
}

/// Computes a deterministic, filesystem-safe, collision-resistant lock filename for a normalized
/// `(repo, agent)` pair.
pub fn lock_file_name(repo: &str, agent: &str) -> String {
    let norm_repo = repo.trim().to_ascii_lowercase();
    let norm_agent = agent.trim().trim_start_matches('@').to_ascii_lowercase();

    let sanitized_repo = sanitize_segment(&norm_repo, "repo");
    let sanitized_agent = sanitize_segment(&norm_agent, "agent");
    let hash = fnv1a_32_folded(&norm_repo, &norm_agent);

    format!("{sanitized_repo}--{sanitized_agent}-{hash:08x}.lock")
}

fn sanitize_segment(raw: &str, fallback: &str) -> String {
    let mut segment = String::new();
    let mut prev_dash = false;

    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            segment.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !segment.is_empty() {
            segment.push('-');
            prev_dash = true;
        }
    }

    let trimmed = segment.trim_matches('-');
    let bounded = if trimmed.len() > MAX_SEGMENT_LEN {
        trimmed[..MAX_SEGMENT_LEN].trim_matches('-')
    } else {
        trimmed
    };

    if bounded.is_empty() {
        fallback.to_string()
    } else {
        bounded.to_string()
    }
}

fn fnv1a_32_folded(norm_repo: &str, norm_agent: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in norm_repo
        .as_bytes()
        .iter()
        .chain(std::iter::once(&0u8))
        .chain(norm_agent.as_bytes().iter())
    {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Acquires the same-host `(repo, agent)` advisory file lock in the default resolved lock
/// directory.
pub fn acquire(metadata: InstanceLockMetadata) -> Result<InstanceLockGuard, InstanceLockError> {
    let lock_dir = resolve_lock_dir();
    acquire_in_dir(&lock_dir, metadata)
}

/// Acquires the same-host `(repo, agent)` advisory file lock in `lock_dir`.
pub fn acquire_in_dir(
    lock_dir: &Path,
    mut metadata: InstanceLockMetadata,
) -> Result<InstanceLockGuard, InstanceLockError> {
    fs::create_dir_all(lock_dir).map_err(|source| InstanceLockError::Io {
        lock_path: lock_dir.to_path_buf(),
        source,
    })?;

    let lock_path = lock_dir.join(lock_file_name(&metadata.repo, &metadata.agent));

    // Open without `.truncate(true)` so a contending starter never wipes the active holder's
    // diagnostic metadata before `try_lock()` fails.
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| InstanceLockError::Io {
            lock_path: lock_path.clone(),
            source,
        })?;

    match file.try_lock() {
        Ok(()) => {
            let previous: Option<InstanceLockMetadata> =
                serde_json::from_reader((&mut file).take(64 * 1024)).ok();
            metadata.delivery_poll_after = previous
                .as_ref()
                .and_then(|old| old.delivery_poll_after)
                .filter(|deadline| *deadline > metadata.started_at);
            write_metadata(&mut file, &metadata).map_err(|source| InstanceLockError::Io {
                lock_path: lock_path.clone(),
                source,
            })?;
            Ok(InstanceLockGuard {
                file,
                previous,
                path: lock_path,
                metadata,
            })
        }
        Err(TryLockError::WouldBlock) => {
            let holder = read_holder_metadata_with_retry(&mut file).map(Box::new);
            Err(InstanceLockError::AlreadyRunning {
                repo: metadata.repo,
                agent: metadata.agent,
                lock_path,
                holder,
            })
        }
        Err(TryLockError::Error(source)) => Err(InstanceLockError::Io { lock_path, source }),
    }
}

fn write_metadata(file: &mut File, metadata: &InstanceLockMetadata) -> std::io::Result<()> {
    let mut serialized = serde_json::to_vec_pretty(metadata)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    serialized.push(b'\n');

    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&serialized)?;
    file.flush()?;
    Ok(())
}

fn read_holder_metadata_with_retry(file: &mut File) -> Option<InstanceLockMetadata> {
    for attempt in 0..HOLDER_READ_ATTEMPTS {
        if file.seek(SeekFrom::Start(0)).is_ok() {
            let mut raw = String::new();
            if file.read_to_string(&mut raw).is_ok()
                && !raw.trim().is_empty()
                && let Ok(parsed) = serde_json::from_str::<InstanceLockMetadata>(&raw)
            {
                return Some(parsed);
            }
        }
        if attempt + 1 < HOLDER_READ_ATTEMPTS {
            std::thread::sleep(HOLDER_READ_RETRY_DELAY);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::process::Command;
    use tempfile::tempdir;

    fn sample_metadata(
        repo: &str,
        agent: &str,
        run_id: &str,
        repo_root: &str,
    ) -> InstanceLockMetadata {
        InstanceLockMetadata {
            pid: std::process::id(),
            run_id: run_id.to_string(),
            repo: repo.to_string(),
            agent: agent.to_string(),
            repo_root: PathBuf::from(repo_root),
            started_at: Utc::now(),
            delivery_poll_after: None,
        }
    }

    #[test]
    fn resolve_lock_dir_honors_precedence() {
        let env_all = HashMap::from([
            (INSTANCE_LOCK_DIR_ENV, "/override/locks"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("XDG_STATE_HOME", "/home/dev/.state"),
            ("HOME", "/home/dev"),
        ]);
        assert_eq!(
            resolve_lock_dir_with(|k| env_all.get(k).map(|v| (*v).to_string())),
            PathBuf::from("/override/locks")
        );

        let env_xdg_runtime = HashMap::from([
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("XDG_STATE_HOME", "/home/dev/.state"),
            ("HOME", "/home/dev"),
        ]);
        assert_eq!(
            resolve_lock_dir_with(|k| env_xdg_runtime.get(k).map(|v| (*v).to_string())),
            PathBuf::from("/run/user/1000/fabrica/locks")
        );

        let env_xdg_state = HashMap::from([
            ("XDG_STATE_HOME", "/home/dev/.state"),
            ("HOME", "/home/dev"),
        ]);
        assert_eq!(
            resolve_lock_dir_with(|k| env_xdg_state.get(k).map(|v| (*v).to_string())),
            PathBuf::from("/home/dev/.state/fabrica/locks")
        );

        let env_home = HashMap::from([("HOME", "/home/dev")]);
        assert_eq!(
            resolve_lock_dir_with(|k| env_home.get(k).map(|v| (*v).to_string())),
            PathBuf::from("/home/dev/.local/state/fabrica/locks")
        );

        assert_eq!(
            resolve_lock_dir_with(|_| None),
            std::env::temp_dir().join("fabrica-locks")
        );
    }

    #[test]
    fn lock_file_name_normalizes_case_and_at_prefix_and_avoids_slug_collisions() {
        assert_eq!(
            lock_file_name("Acme/Demo", "@acme-agent-beatriz[bot]"),
            lock_file_name("acme/demo", "acme-agent-beatriz[bot]")
        );
        assert_ne!(
            lock_file_name("a-b/c", "agent-one[bot]"),
            lock_file_name("a/b-c", "agent-one[bot]")
        );
    }

    #[test]
    fn delivery_cooldown_survives_successive_restarts_on_the_same_lock() {
        let dir = tempdir().unwrap();
        let metadata = sample_metadata("acme/demo", "agent", "first", "/clone");
        let deadline = metadata.started_at + chrono::Duration::minutes(5);
        let guard = acquire_in_dir(dir.path(), metadata.clone()).unwrap();
        guard.save_delivery_poll(deadline).unwrap();
        drop(guard);
        for _ in 0..2 {
            let resumed = acquire_in_dir(dir.path(), metadata.clone()).unwrap();
            assert_eq!(
                resumed.previous.as_ref().unwrap().delivery_poll_after,
                Some(deadline)
            );
        }
    }

    #[test]
    fn same_repo_and_agent_contends_across_clones_and_surfaces_holder_metadata() {
        let dir = tempdir().unwrap();
        let first_meta =
            sample_metadata("acme/demo", "acme-agent-alpha[bot]", "run-1111", "/clone-a");
        let guard = acquire_in_dir(dir.path(), first_meta.clone()).expect("first lock succeeds");
        assert_eq!(guard.metadata(), &first_meta);
        assert!(guard.path().exists());

        // Second starter from a different local clone (and different case / leading `@`) must fail.
        let second_meta = sample_metadata(
            "Acme/Demo",
            "@ACME-AGENT-ALPHA[bot]",
            "run-2222",
            "/clone-b",
        );
        let err = acquire_in_dir(dir.path(), second_meta).expect_err("duplicate lock must fail");

        match &err {
            InstanceLockError::AlreadyRunning { holder, .. } => {
                let holder = holder.as_deref().expect("holder metadata must be readable");
                assert_eq!(holder.pid, first_meta.pid);
                assert_eq!(holder.run_id, "run-1111");
                assert_eq!(holder.repo, "acme/demo");
                assert_eq!(holder.repo_root, PathBuf::from("/clone-a"));
            }
            other @ InstanceLockError::Io { .. } => {
                panic!("expected AlreadyRunning, got {other:?}")
            }
        }

        let msg = err.to_string();
        assert!(msg.contains(&format!("pid {}", first_meta.pid)));
        assert!(msg.contains("run_id=run-1111"));
        assert!(msg.contains("repo=acme/demo"));
    }

    #[test]
    fn same_agent_across_different_repos_succeeds_concurrently() {
        let dir = tempdir().unwrap();
        let _guard_a = acquire_in_dir(
            dir.path(),
            sample_metadata(
                "acme/repo-one",
                "acme-agent-alpha[bot]",
                "run-1",
                "/repo-one",
            ),
        )
        .expect("repo-one lock succeeds");
        let _guard_b = acquire_in_dir(
            dir.path(),
            sample_metadata(
                "acme/repo-two",
                "acme-agent-alpha[bot]",
                "run-2",
                "/repo-two",
            ),
        )
        .expect("repo-two lock succeeds concurrently");
    }

    #[test]
    fn different_agents_on_same_repo_succeed_concurrently() {
        let dir = tempdir().unwrap();
        let _guard_a = acquire_in_dir(
            dir.path(),
            sample_metadata("acme/demo", "acme-agent-alpha[bot]", "run-1", "/demo"),
        )
        .expect("alpha lock succeeds");
        let _guard_b = acquire_in_dir(
            dir.path(),
            sample_metadata("acme/demo", "acme-agent-beta[bot]", "run-2", "/demo"),
        )
        .expect("beta lock succeeds concurrently");
    }

    #[test]
    fn drop_releases_lock_for_immediate_reacquisition() {
        let dir = tempdir().unwrap();
        let guard = acquire_in_dir(
            dir.path(),
            sample_metadata("acme/demo", "acme-agent-alpha[bot]", "run-first", "/demo"),
        )
        .expect("first lock succeeds");
        drop(guard);

        let second = acquire_in_dir(
            dir.path(),
            sample_metadata("acme/demo", "acme-agent-alpha[bot]", "run-second", "/demo"),
        )
        .expect("re-acquisition after drop succeeds");
        let on_disk: InstanceLockMetadata =
            serde_json::from_str(&fs::read_to_string(second.path()).unwrap()).unwrap();
        assert_eq!(on_disk.run_id, "run-second");
    }

    #[test]
    fn drop_explicitly_unlocks_even_with_duplicated_file_descriptor() {
        let dir = tempdir().unwrap();
        let guard = acquire_in_dir(
            dir.path(),
            sample_metadata("acme/demo", "acme-agent-alpha[bot]", "run-first", "/demo"),
        )
        .expect("first lock succeeds");
        // Simulates a concurrent fork/exec child transiently holding a duplicate descriptor to the
        // same open file description while the parent drops the guard.
        let _dup_fd = guard.file.try_clone().expect("duplicate lock descriptor");
        drop(guard);

        let second = acquire_in_dir(
            dir.path(),
            sample_metadata("acme/demo", "acme-agent-alpha[bot]", "run-second", "/demo"),
        )
        .expect("re-acquisition after drop succeeds despite duplicated descriptor");
        assert_eq!(second.metadata().run_id, "run-second");
    }

    #[test]
    #[ignore = "helper subprocess invoked by sigkill_releases_lock_for_immediate_reacquisition"]
    fn sigkill_holder_helper() {
        let lock_dir =
            PathBuf::from(std::env::var("FABRICA_TEST_SIGKILL_LOCK_DIR").expect("lock dir env"));
        let ready_file = PathBuf::from(
            std::env::var("FABRICA_TEST_SIGKILL_READY_FILE").expect("ready file env"),
        );
        let _guard = acquire_in_dir(
            &lock_dir,
            sample_metadata(
                "acme/sigkill-repo",
                "acme-agent-alpha[bot]",
                "run-sigkill-child",
                "/sigkill-clone",
            ),
        )
        .expect("child acquires lock");
        fs::write(&ready_file, "ready").expect("signal parent");
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    #[test]
    fn sigkill_releases_lock_for_immediate_reacquisition() {
        let dir = tempdir().unwrap();
        let lock_dir = dir.path().join("locks");
        let ready_file = dir.path().join("ready");

        let mut child = Command::new(std::env::current_exe().expect("test binary path"))
            .args([
                "--exact",
                "instance_lock::tests::sigkill_holder_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("FABRICA_TEST_SIGKILL_LOCK_DIR", &lock_dir)
            .env("FABRICA_TEST_SIGKILL_READY_FILE", &ready_file)
            .spawn()
            .expect("spawn sigkill holder child");

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ready_file.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for child process to acquire instance lock"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        let child_pid = child.id();
        let err = acquire_in_dir(
            &lock_dir,
            sample_metadata(
                "acme/sigkill-repo",
                "acme-agent-alpha[bot]",
                "run-parent-attempt",
                "/parent-clone",
            ),
        )
        .expect_err("parent must see contention while child is alive");
        match err {
            InstanceLockError::AlreadyRunning { holder, .. } => {
                let holder = holder.expect("child holder metadata");
                assert_eq!(holder.pid, child_pid);
                assert_eq!(holder.run_id, "run-sigkill-child");
                assert_eq!(holder.repo, "acme/sigkill-repo");
            }
            other @ InstanceLockError::Io { .. } => {
                panic!("expected AlreadyRunning, got {other:?}")
            }
        }

        // Terminate abruptly (SIGKILL on Unix) without allowing Drop to run.
        child.kill().expect("kill child");
        let _ = child.wait();

        let reacquired = acquire_in_dir(
            &lock_dir,
            sample_metadata(
                "acme/sigkill-repo",
                "acme-agent-alpha[bot]",
                "run-after-sigkill",
                "/parent-clone",
            ),
        )
        .expect("lock must be immediately re-acquirable after SIGKILL");
        assert_eq!(reacquired.metadata().run_id, "run-after-sigkill");
        assert_eq!(
            reacquired.previous.as_ref().unwrap().run_id,
            "run-sigkill-child"
        );
    }
}
