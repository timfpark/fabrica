use crate::backlog_lock::{LockExpiryEvaluation, evaluate_lock_expiry, lock_deadline};
use crate::config::validate_repo_slug;
use crate::copilot::BoxFuture;
use crate::worktree::{agent_logins_match, agent_segment};
use chrono::{DateTime, SecondsFormat, Utc};
use std::collections::BTreeMap;

pub const DEFAULT_TTL_SECONDS: u64 = 180;
/// The runner must schedule renewal strictly before half the effective TTL.
pub const DEFAULT_RENEW_INTERVAL_SECONDS: u64 = 60;

/// A backend owns the fencing token. Only a successful renewal advances it.
pub trait RunnerLease: Send + Sync {
    type Handle: AsRef<RunnerLeaseMetadata> + Send + Sync;

    fn acquire<'a>(
        &'a self,
        holder: &'a RunnerLeaseIdentity,
    ) -> BoxFuture<'a, Result<Self::Handle, RunnerLeaseError>>;

    /// Uncached liveness probe. Only `acquire` may reclaim an expired lease.
    fn current_version<'a>(
        &'a self,
        holder: &'a RunnerLeaseIdentity,
    ) -> BoxFuture<'a, Result<Option<String>, RunnerLeaseError>>;

    fn renew<'a>(
        &'a self,
        lease: &'a mut Self::Handle,
    ) -> BoxFuture<'a, Result<(), RunnerLeaseError>>;

    /// Returns false if the lease was already gone or no longer ours.
    fn release(&self, lease: Self::Handle) -> BoxFuture<'_, Result<bool, RunnerLeaseError>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerLeaseIdentity {
    pub repo: String,
    pub agent: String,
    pub run_id: String,
    pub holder_host: String,
    pub pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerLeaseMetadata {
    pub holder: RunnerLeaseIdentity,
    pub lease_id: String,
    pub acquired_at: DateTime<Utc>,
    pub renewed_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub ttl_seconds: u64,
}

#[derive(Debug)]
pub struct LeaseContention {
    /// Absent for an unparseable lease. The server deadline still applies.
    pub metadata: Option<RunnerLeaseMetadata>,
    pub version: String,
    pub server_now: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub takeover_deadline: DateTime<Utc>,
}

#[derive(Debug, thiserror::Error)]
pub enum RunnerLeaseError {
    #[error("runner lease is held by another process")]
    Contended(Box<LeaseContention>),
    #[error("runner lease ownership lost")]
    OwnershipLost,
    #[error("no server Date available to evaluate runner lease expiry")]
    MissingServerDate,
    #[error("invalid runner lease identity")]
    InvalidIdentity,
    #[error("runner lease acquisition retry budget exhausted")]
    AcquireExhausted,
    #[error("transient runner lease backend error: {0}")]
    Transient(String),
    #[error("runner lease backend: {0}")]
    Backend(String),
}

pub fn runner_lease_ref(agent: &str) -> String {
    let normalized = agent.trim().trim_start_matches('@').to_ascii_lowercase();
    let hash = normalized.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    format!(
        "refs/fabrica/locks/runner/{}-{hash:08x}",
        agent_segment(agent)
    )
}

pub fn effective_ttl_seconds(ttl: u64) -> u64 {
    ttl.clamp(60, 900)
}

pub fn runner_lease_expiry(
    server_now: DateTime<Utc>,
    committer_date: DateTime<Utc>,
    parsed_ttl: Option<u64>,
    configured_ttl: u64,
    grace_seconds: u64,
) -> LockExpiryEvaluation {
    evaluate_lock_expiry(
        server_now,
        committer_date,
        effective_ttl_seconds(parsed_ttl.unwrap_or(configured_ttl)),
        grace_seconds,
    )
}

fn diagnostic_host(raw: &str) -> String {
    let host: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(64)
        .collect();
    if host.is_empty() {
        "unknown".into()
    } else {
        host
    }
}

impl RunnerLeaseIdentity {
    pub fn validate(&self) -> Result<(), RunnerLeaseError> {
        if validate_repo_slug(&self.repo).is_err()
            || self.agent.trim().trim_start_matches('@').is_empty()
            || self.run_id.trim().is_empty()
            || self.pid == 0
            || [&self.repo, &self.agent, &self.run_id]
                .iter()
                .any(|s| s.contains(char::is_control))
        {
            return Err(RunnerLeaseError::InvalidIdentity);
        }
        Ok(())
    }
}

impl RunnerLeaseMetadata {
    pub fn new(
        mut holder: RunnerLeaseIdentity,
        lease_id: String,
        now: DateTime<Utc>,
        ttl: u64,
    ) -> Self {
        holder.holder_host = diagnostic_host(&holder.holder_host);
        let ttl_seconds = effective_ttl_seconds(ttl);
        Self {
            holder,
            lease_id,
            acquired_at: now,
            renewed_at: now,
            expires_at: lock_deadline(now, ttl_seconds),
            ttl_seconds,
        }
    }

    pub fn stamp_renewal(&mut self, stamp: DateTime<Utc>) {
        self.renewed_at = stamp;
        self.expires_at = lock_deadline(stamp, self.ttl_seconds);
    }

    pub fn format_message(&self) -> String {
        let name = runner_lease_ref(&self.holder.agent);
        let timestamp = |date: DateTime<Utc>| date.to_rfc3339_opts(SecondsFormat::Secs, true);
        format!(
            "fabrica:lease {name}\n\nschema_version: 1\nlease_ref: {name}\nlease_id: {}\n\
             holder: {}\nrun_id: {}\nrepo: {}\nhost: {}\npid: {}\n\
             acquired_at: {}\nrenewed_at: {}\nexpires_at: {}\nttl_seconds: {}",
            self.lease_id,
            self.holder.agent,
            self.holder.run_id,
            self.holder.repo,
            self.holder.holder_host,
            self.holder.pid,
            timestamp(self.acquired_at),
            timestamp(self.renewed_at),
            timestamp(self.expires_at),
            self.ttl_seconds
        )
    }

    /// Malformed or out-of-scope messages supply neither holder proof nor a TTL.
    pub fn parse_message(message: &str, repo: &str, agent: &str) -> Option<Self> {
        let name = runner_lease_ref(agent);
        let mut lines = message.lines();
        if lines.next()? != format!("fabrica:lease {name}") || !lines.next()?.is_empty() {
            return None;
        }
        let mut fields = BTreeMap::new();
        for line in lines {
            let (key, value) = line.split_once(": ")?;
            if value.trim().is_empty() || fields.insert(key, value.trim()).is_some() {
                return None;
            }
        }
        let field = |key| fields.get(key).copied();
        if field("schema_version")? != "1"
            || field("lease_ref")? != name
            || !field("repo")?.eq_ignore_ascii_case(repo)
            || !agent_logins_match(field("holder")?, agent)
        {
            return None;
        }
        let holder = RunnerLeaseIdentity {
            repo: field("repo")?.into(),
            agent: field("holder")?.into(),
            run_id: field("run_id")?.into(),
            holder_host: diagnostic_host(field("host")?),
            pid: field("pid")?.parse().ok()?,
        };
        holder.validate().ok()?;
        Some(Self {
            holder,
            lease_id: field("lease_id")?.into(),
            acquired_at: field("acquired_at")?.parse().ok()?,
            renewed_at: field("renewed_at")?.parse().ok()?,
            expires_at: field("expires_at")?.parse().ok()?,
            ttl_seconds: effective_ttl_seconds(field("ttl_seconds")?.parse().ok()?),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn ref_normalizes_logins_but_hashes_before_sanitizing() {
        assert_eq!(
            runner_lease_ref(" @FoO "),
            "refs/fabrica/locks/runner/foo-a9f37ed7"
        );
        assert_ne!(runner_lease_ref("a_b"), runner_lease_ref("a-b"));
        assert!(runner_lease_ref("@Pool..One[bot]").contains("/pool-one-bot-"));
        assert!(runner_lease_ref("...").contains("/agent-"));
        assert_eq!(
            runner_lease_ref(&"a".repeat(100))
                .rsplit('/')
                .next()
                .unwrap()
                .len(),
            64 + 9
        );
    }

    #[test]
    fn malformed_or_cross_scope_metadata_cannot_identify_a_holder() {
        let holder = RunnerLeaseIdentity {
            repo: "example/demo".into(),
            agent: "pool[bot]".into(),
            run_id: "run-1".into(),
            holder_host: "pod-1\nrun_id: forged".into(),
            pid: 42,
        };
        let metadata =
            RunnerLeaseMetadata::new(holder, "lease-1".into(), DateTime::UNIX_EPOCH, 180);
        let message = metadata.format_message();
        let parse =
            |text: &str| RunnerLeaseMetadata::parse_message(text, "example/demo", "@POOL[bot]");
        assert_eq!(parse(&message), Some(metadata));
        assert!(parse(&format!("{message}\nttl_seconds: 60")).is_none());
        assert!(parse(&message.replace("example/demo", "example/other")).is_none());
        assert!(parse(&message.replace("holder: pool", "holder: other")).is_none());
        assert!(parse(&message.replace("ttl_seconds: 180", "ttl_seconds: invalid")).is_none());
    }

    #[test]
    fn expiry_clamps_runner_ttl_and_requires_strictly_past_grace() {
        let stamp = DateTime::UNIX_EPOCH;
        let deadline = stamp + Duration::seconds(65);
        assert!(!runner_lease_expiry(deadline, stamp, Some(1), 180, 5).expired);
        assert!(
            runner_lease_expiry(deadline + Duration::seconds(1), stamp, Some(1), 180, 5).expired
        );
        assert_eq!(
            runner_lease_expiry(deadline, stamp, None, 250, 5).effective_ttl_seconds,
            250
        );
        assert_eq!(
            runner_lease_expiry(deadline, stamp, Some(u64::MAX), 180, 5).effective_ttl_seconds,
            900
        );
        assert!(!runner_lease_expiry(deadline, stamp, None, 180, u64::MAX).expired);
    }
}
