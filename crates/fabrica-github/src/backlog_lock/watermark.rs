use super::{BacklogLockClient, BacklogLockLease, LockError, LockRuntime, SystemLockRuntime};
use crate::gh::{GhError, GhExecutor};
use fabrica_core::attempt::is_valid_sha40;
use fabrica_core::copilot::BoxFuture;
use fabrica_core::security_review::{
    VersionedWatermark, WatermarkError, WorkflowWatermark, WorkflowWatermarkStore,
};
use fabrica_core::telemetry::WorkflowId;

/// ADR 0015 Git-ref cursors. Discovery can read without a lease; publishing
/// requires a fresh fence on this workflow's lease after preparing the commit.
pub struct GitRefWorkflowWatermarkStore<'a, E: GhExecutor, R: LockRuntime = SystemLockRuntime> {
    client: &'a BacklogLockClient<'a, E, R>,
    lease: Option<&'a BacklogLockLease>,
}

impl<'a, E: GhExecutor, R: LockRuntime> GitRefWorkflowWatermarkStore<'a, E, R> {
    pub const fn new(
        client: &'a BacklogLockClient<'a, E, R>,
        lease: Option<&'a BacklogLockLease>,
    ) -> Self {
        Self { client, lease }
    }

    fn path(&self, repo: &str, workflow: &WorkflowId) -> Result<String, WatermarkError> {
        if repo != self.client.repo
            || self.client.lock_ref == super::BACKLOG_LOCK_REF
            || self.client.lock_ref.strip_prefix("refs/fabrica/locks/") != Some(workflow.as_str())
        {
            return Err(WatermarkError::Invalid);
        }
        Ok(format!("fabrica/watermarks/{workflow}"))
    }
}

impl From<GhError> for WatermarkError {
    fn from(error: GhError) -> Self {
        Self::Unavailable(error.to_string())
    }
}

impl<E: GhExecutor, R: LockRuntime> WorkflowWatermarkStore
    for GitRefWorkflowWatermarkStore<'_, E, R>
{
    fn read<'a>(
        &'a self,
        repo: &'a str,
        workflow: &'a WorkflowId,
    ) -> BoxFuture<'a, Result<Option<VersionedWatermark>, WatermarkError>> {
        Box::pin(async move {
            let path = self.path(repo, workflow)?;
            let gh = self.client.gh;
            let Some(version) = gh.get_git_ref(repo, &path).await?.sha else {
                return Ok(None);
            };
            if !is_valid_sha40(&version) {
                return Err(WatermarkError::Invalid);
            }
            let commit = gh.get_git_commit(repo, &version).await?;
            let watermark: WorkflowWatermark =
                serde_json::from_str(&commit.message).map_err(|_| WatermarkError::Invalid)?;
            if commit.sha != version || &watermark.workflow != workflow {
                return Err(WatermarkError::Invalid);
            }
            Ok(Some(VersionedWatermark { version, watermark }))
        })
    }

    fn write<'a>(
        &'a self,
        repo: &'a str,
        workflow: &'a WorkflowId,
        expected_version: Option<&'a str>,
        watermark: &'a WorkflowWatermark,
    ) -> BoxFuture<'a, Result<String, WatermarkError>> {
        Box::pin(async move {
            let path = self.path(repo, workflow)?;
            if &watermark.workflow != workflow {
                return Err(WatermarkError::Invalid);
            }
            let lease = self
                .lease
                .filter(|lease| !lease.lost && lease.lock_ref == self.client.lock_ref)
                .ok_or(WatermarkError::LeaseLost)?;
            let gh = self.client.gh;
            if let Some(expected) = expected_version
                && (!is_valid_sha40(expected)
                    || gh.get_git_ref(repo, &path).await?.sha.as_deref() != Some(expected))
            {
                return Err(WatermarkError::Conflict);
            }
            let message = serde_json::to_string(watermark).map_err(|_| WatermarkError::Invalid)?;
            let tree = self.client.resolve_tree_sha().await?;
            let commit = gh
                .create_git_commit(repo, &tree, &message, expected_version.as_slice())
                .await?;
            if !is_valid_sha40(&commit.sha) {
                return Err(WatermarkError::Invalid);
            }
            self.client
                .verify_pre_write_fencing(lease)
                .await
                .map_err(|error| match error {
                    LockError::OwnershipLost { .. } | LockError::InsufficientTtl { .. } => {
                        WatermarkError::LeaseLost
                    }
                    _ => WatermarkError::Unavailable(error.to_string()),
                })?;
            if !gh
                .publish_git_ref_once(
                    repo,
                    &format!("refs/{path}"),
                    &commit.sha,
                    expected_version.is_none(),
                )
                .await?
            {
                return Err(WatermarkError::Conflict);
            }
            Ok(commit.sha)
        })
    }
}
