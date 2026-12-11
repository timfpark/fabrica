use crate::origin_main::OriginMainPromptLoader;
use crate::worktree::{
    WorktreeGuard, WorktreeManager, current_head_sha, push_branch_with_token,
    read_file_from_origin_main, refresh_origin_main,
};
use fabrica_core::agent::{AgentPortError, GitWorkspacePort, WorktreeLease};
use fabrica_core::copilot::OriginMainReader;
use fabrica_core::prompt::PromptOverrides;
use fabrica_core::secret::SecretString;
use fabrica_core::stage::Stage;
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

    fn cleanup(self: Box<Self>) -> Result<(), AgentPortError> {
        self.0
            .cleanup()
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }
}

/// Concrete [`GitWorkspacePort`] adapter backed by [`WorktreeManager`] and [`OriginMainPromptLoader`].
pub struct GitWorkspaceAdapter {
    repo_root: PathBuf,
    worktree_manager: WorktreeManager,
    prompt_loader: OriginMainPromptLoader,
}

impl GitWorkspaceAdapter {
    pub fn new(repo_root: impl Into<PathBuf>, worktree_manager: WorktreeManager) -> Self {
        let root = repo_root.into();
        let prompt_loader = OriginMainPromptLoader::new(&root);
        Self {
            repo_root: root,
            worktree_manager,
            prompt_loader,
        }
    }
}

impl GitWorkspacePort for GitWorkspaceAdapter {
    fn refresh_origin_main_config(&self) -> Result<Option<String>, AgentPortError> {
        refresh_origin_main(&self.repo_root).map_err(|e| AgentPortError::Git(e.to_string()))?;
        Ok(read_file_from_origin_main(&self.repo_root, CONFIG_REL_PATH).ok())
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

    fn read_origin_main_file(&self, relative_path: &str) -> Option<String> {
        read_file_from_origin_main(&self.repo_root, relative_path).ok()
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

    fn current_head_sha(&self, workdir: &Path) -> Result<String, AgentPortError> {
        current_head_sha(workdir).map_err(|e| AgentPortError::Git(e.to_string()))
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
