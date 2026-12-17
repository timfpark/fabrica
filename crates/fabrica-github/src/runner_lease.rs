use crate::gh::{GhClient, GhError, GhExecutor};
use chrono::Utc;
use fabrica_core::backlog_lock::compute_stale_delete_jitter_ms;
use fabrica_core::config::LocksConfig;
use fabrica_core::copilot::BoxFuture;
use fabrica_core::runner_lease::{
    LeaseContention, RunnerLease, RunnerLeaseError, RunnerLeaseIdentity, RunnerLeaseMetadata,
    runner_lease_expiry, runner_lease_ref,
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

pub struct GitHubRunnerLeaseAdapter<E: GhExecutor> {
    gh: Arc<GhClient<E>>,
    default_branch: String,
    ttl_seconds: u64,
    grace_seconds: u64,
    max_attempts: u32,
}

#[derive(Debug)]
pub struct GitHubRunnerLease {
    metadata: RunnerLeaseMetadata,
    tree: String,
    sha: String,
}

impl AsRef<RunnerLeaseMetadata> for GitHubRunnerLease {
    fn as_ref(&self) -> &RunnerLeaseMetadata {
        &self.metadata
    }
}

impl From<GhError> for RunnerLeaseError {
    fn from(error: GhError) -> Self {
        Self::Backend(error.to_string())
    }
}

fn unexpected_status(status: u16) -> RunnerLeaseError {
    RunnerLeaseError::Backend(format!("unexpected Git ref response: HTTP {status}"))
}

impl<E: GhExecutor> GitHubRunnerLeaseAdapter<E> {
    pub fn new(
        gh: Arc<GhClient<E>>,
        default_branch: impl Into<String>,
        locks: &LocksConfig,
        ttl_seconds: u64,
    ) -> Self {
        Self {
            gh,
            default_branch: default_branch.into(),
            ttl_seconds,
            grace_seconds: locks.clock_skew_grace_seconds,
            max_attempts: locks.max_acquire_attempts.max(1),
        }
    }

    async fn delete_matching(
        &self,
        repo: &str,
        path: &str,
        sha: &str,
    ) -> Result<bool, RunnerLeaseError> {
        if self.gh.get_git_ref(repo, path).await?.sha.as_deref() != Some(sha) {
            return Ok(false);
        }
        let endpoint = format!("/repos/{repo}/git/refs/{path}");
        match self
            .gh
            .write_git_ref_once("DELETE", &endpoint, None)
            .await?
        {
            204 => Ok(true),
            404 | 422 => Ok(false),
            status => Err(unexpected_status(status)),
        }
    }

    async fn inspect_holder(
        &self,
        holder: &RunnerLeaseIdentity,
        path: &str,
    ) -> Result<(), RunnerLeaseError> {
        let repo = &holder.repo;
        let lookup = self.gh.get_git_ref(repo, path).await?;
        let Some(sha) = lookup.sha else {
            return Ok(());
        };
        let commit = match self.gh.get_git_commit(repo, &sha).await {
            Err(GhError::ApiStatus {
                status_code: 404, ..
            }) => return Ok(()),
            result => result?,
        };
        if commit.sha != sha {
            return Err(RunnerLeaseError::Backend(
                "lease commit SHA mismatch".into(),
            ));
        }
        let server_now = lookup
            .server_date
            .or(commit.server_date)
            .ok_or(RunnerLeaseError::MissingServerDate)?;
        let mut metadata = RunnerLeaseMetadata::parse_message(&commit.message, repo, &holder.agent);
        let expiry = runner_lease_expiry(
            server_now,
            commit.committer_date,
            metadata.as_ref().map(|m| m.ttl_seconds),
            self.ttl_seconds,
            self.grace_seconds,
        );
        if !expiry.expired {
            if let Some(active) = &mut metadata {
                active.stamp_renewal(commit.committer_date);
            }
            return Err(RunnerLeaseError::Contended(Box::new(LeaseContention {
                metadata,
                version: sha,
                server_now,
                expires_at: expiry.expires_at,
                takeover_deadline: expiry.expiry_deadline,
            })));
        }
        let jitter = compute_stale_delete_jitter_ms(rand::random());
        tokio::time::sleep(Duration::from_millis(jitter)).await;
        self.delete_matching(repo, path, &sha).await?;
        Ok(())
    }
}

impl<E: GhExecutor> RunnerLease for GitHubRunnerLeaseAdapter<E> {
    type Handle = GitHubRunnerLease;

    fn acquire<'a>(
        &'a self,
        holder: &'a RunnerLeaseIdentity,
    ) -> BoxFuture<'a, Result<Self::Handle, RunnerLeaseError>> {
        Box::pin(async move {
            holder.validate()?;
            let repo = &holder.repo;
            let name = runner_lease_ref(&holder.agent);
            let path = name.trim_start_matches("refs/");
            let tree = self
                .gh
                .get_commit_tree_sha(repo, &self.default_branch)
                .await?;
            let endpoint = format!("/repos/{repo}/git/refs");
            for _ in 0..self.max_attempts {
                let mut metadata = RunnerLeaseMetadata::new(
                    holder.clone(),
                    Uuid::new_v4().to_string(),
                    Utc::now(),
                    self.ttl_seconds,
                );
                let commit = self
                    .gh
                    .create_orphan_commit(repo, &tree, &metadata.format_message())
                    .await?;
                let body = json!({"ref": name, "sha": commit.sha});
                match self
                    .gh
                    .write_git_ref_once("POST", &endpoint, Some(&body))
                    .await?
                {
                    201 => {
                        metadata.stamp_renewal(commit.committer_date);
                        return Ok(GitHubRunnerLease {
                            metadata,
                            tree,
                            sha: commit.sha,
                        });
                    }
                    422 => self.inspect_holder(holder, path).await?,
                    status => return Err(unexpected_status(status)),
                }
            }
            Err(RunnerLeaseError::AcquireExhausted)
        })
    }

    fn renew<'a>(
        &'a self,
        lease: &'a mut Self::Handle,
    ) -> BoxFuture<'a, Result<(), RunnerLeaseError>> {
        Box::pin(async move {
            let mut metadata = lease.metadata.clone();
            metadata.stamp_renewal(Utc::now());
            let repo = &metadata.holder.repo;
            let name = runner_lease_ref(&metadata.holder.agent);
            let commit = self
                .gh
                .create_git_commit(repo, &lease.tree, &metadata.format_message(), &[&lease.sha])
                .await?;
            let endpoint = format!("/repos/{repo}/git/{name}");
            let body = json!({"sha": commit.sha, "force": false});
            match self
                .gh
                .write_git_ref_once("PATCH", &endpoint, Some(&body))
                .await?
            {
                200 => {
                    metadata.stamp_renewal(commit.committer_date);
                    lease.metadata = metadata;
                    lease.sha = commit.sha;
                    Ok(())
                }
                404 | 422 => Err(RunnerLeaseError::OwnershipLost),
                status => Err(unexpected_status(status)),
            }
        })
    }

    fn release(&self, lease: Self::Handle) -> BoxFuture<'_, Result<bool, RunnerLeaseError>> {
        Box::pin(async move {
            let holder = &lease.metadata.holder;
            let name = runner_lease_ref(&holder.agent);
            self.delete_matching(&holder.repo, name.trim_start_matches("refs/"), &lease.sha)
                .await
        })
    }
}
