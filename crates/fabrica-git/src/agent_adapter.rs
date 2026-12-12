use crate::origin_main::OriginMainPromptLoader;
use crate::worktree::{
    WorktreeGuard, WorktreeManager, abort_merge, compute_pr_diff, current_head_sha,
    is_origin_main_ancestor, merge_origin_main, push_branch_with_token, read_file_from_origin_main,
    refresh_origin_main,
};
use fabrica_core::agent::{AgentPortError, GitWorkspacePort, WorktreeLease};
use fabrica_core::convergence::{MergeOriginMainResult, PrDiffSnapshot};
use fabrica_core::copilot::OriginMainReader;
use fabrica_core::prompt::{PromptOverrides, ScopedGuideSources};
use fabrica_core::secret::SecretString;
use fabrica_core::stage::Stage;
use fabrica_core::worktree::ReapedWorktree;
use std::path::{Path, PathBuf};

const CONFIG_REL_PATH: &str = ".fabrica/config.yml";

/// RAII [`WorktreeLease`] wrapping [`WorktreeGuard`].
pub struct WorktreeGuardLease(WorktreeGuard);

impl WorktreeLease for WorktreeGuardLease {
    fn path(&self) -> &Path {
        self.0.path()
    }

    fn base_sha(&self) -> &str {
        self.0.base_sha()
    }

    fn branch(&self) -> Option<&str> {
        self.0.branch()
    }

    fn reaped_worktrees(&self) -> &[ReapedWorktree] {
        self.0.reaped_worktrees()
    }

    fn cleanup(self: Box<Self>) -> Result<(), AgentPortError> {
        self.0
            .cleanup()
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }
}

/// Concrete [`GitWorkspacePort`] adapter backed by [`WorktreeManager`] and [`OriginMainPromptLoader`].
pub struct GitWorkspaceAdapter {
    repo_root: PathBuf,
    update_repo_root: Option<PathBuf>,
    worktree_manager: WorktreeManager,
    prompt_loader: OriginMainPromptLoader,
}

impl GitWorkspaceAdapter {
    pub fn new(repo_root: impl Into<PathBuf>, worktree_manager: WorktreeManager) -> Self {
        let root = repo_root.into();
        let prompt_loader = OriginMainPromptLoader::new(&root);
        Self {
            repo_root: root,
            update_repo_root: None,
            worktree_manager,
            prompt_loader,
        }
    }

    #[must_use]
    pub fn with_update_repo_root(mut self, dir: impl Into<PathBuf>) -> Self {
        self.update_repo_root = Some(dir.into());
        self
    }
}

impl GitWorkspacePort for GitWorkspaceAdapter {
    fn refresh_origin_main_config(&self) -> Result<Option<String>, AgentPortError> {
        refresh_origin_main(&self.repo_root).map_err(|e| AgentPortError::Git(e.to_string()))?;
        Ok(read_file_from_origin_main(&self.repo_root, CONFIG_REL_PATH).ok())
    }

    fn fetch_origin_main_sha(&self) -> Result<Option<String>, AgentPortError> {
        let dir = self.update_repo_root.as_deref().unwrap_or(&self.repo_root);
        refresh_origin_main(dir)
            .map(Some)
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn load_prompt_overrides(
        &self,
        prompts_dir: &str,
        stage: Stage,
    ) -> Result<PromptOverrides, AgentPortError> {
        self.prompt_loader
            .load_prompt_overrides(prompts_dir, stage)
            .map_err(AgentPortError::Git)
    }

    fn load_scoped_guides(
        &self,
        changed_files: &[String],
    ) -> Result<ScopedGuideSources, AgentPortError> {
        self.prompt_loader
            .load_scoped_guides(changed_files)
            .map_err(AgentPortError::Git)
    }

    fn read_origin_main_file(&self, relative_path: &str) -> Option<String> {
        read_file_from_origin_main(&self.repo_root, relative_path).ok()
    }

    fn reap_stale_worktrees(&self) -> Result<Vec<ReapedWorktree>, AgentPortError> {
        self.worktree_manager
            .reap_stale_own_worktrees()
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn create_detached_readiness_worktree(
        &self,
        label: &str,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError> {
        let guard = self
            .worktree_manager
            .create_detached_at_origin_main(label)
            .map_err(|e| AgentPortError::Git(e.to_string()))?;
        Ok(Box::new(WorktreeGuardLease(guard)))
    }

    fn create_detached_review_worktree(
        &self,
        pr_number: u64,
        head_sha: &str,
        head_ref: &str,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError> {
        let guard = self
            .worktree_manager
            .create_detached_review_worktree(pr_number, head_sha, head_ref)
            .map_err(|e| AgentPortError::Git(e.to_string()))?;
        Ok(Box::new(WorktreeGuardLease(guard)))
    }

    fn create_feature_worktree(
        &self,
        issue_number: u64,
        title_or_slug: &str,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError> {
        let guard = self
            .worktree_manager
            .create_feature_worktree(issue_number, title_or_slug)
            .map_err(|e| AgentPortError::Git(e.to_string()))?;
        Ok(Box::new(WorktreeGuardLease(guard)))
    }

    fn reconstruct_remote_pr_worktree(
        &self,
        remote_branch: &str,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError> {
        let guard = self
            .worktree_manager
            .reconstruct_remote_pr_worktree(remote_branch)
            .map_err(|e| AgentPortError::Git(e.to_string()))?;
        Ok(Box::new(WorktreeGuardLease(guard)))
    }

    fn compute_pr_diff(
        &self,
        workdir: &Path,
        base_branch: &str,
        head_sha: &str,
    ) -> Result<PrDiffSnapshot, AgentPortError> {
        compute_pr_diff(workdir, base_branch, head_sha)
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn current_head_sha(&self, workdir: &Path) -> Result<String, AgentPortError> {
        current_head_sha(workdir).map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn is_origin_main_ancestor(&self, workdir: &Path) -> Result<bool, AgentPortError> {
        is_origin_main_ancestor(workdir).map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn merge_origin_main(&self, workdir: &Path) -> Result<MergeOriginMainResult, AgentPortError> {
        merge_origin_main(workdir).map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn abort_merge(&self, workdir: &Path) -> Result<(), AgentPortError> {
        abort_merge(workdir).map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn push_branch(
        &self,
        workdir: &Path,
        branch: &str,
        gh_token: Option<&SecretString>,
    ) -> Result<(), AgentPortError> {
        push_branch_with_token(workdir, branch, gh_token)
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }
}
