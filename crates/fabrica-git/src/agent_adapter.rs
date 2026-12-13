use crate::origin_main::OriginMainPromptLoader;
use crate::worktree::{
    GitTokenProvider, WorktreeGuard, WorktreeManager, abort_merge, compute_pr_diff,
    current_head_sha, is_origin_main_ancestor_with_token, merge_origin_main_with_token,
    paths_equivalent, push_branch_with_token, read_file_from_origin_main,
    refresh_origin_main_with_token,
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
    token_provider: Option<GitTokenProvider>,
}

impl GitWorkspaceAdapter {
    pub fn new(repo_root: impl Into<PathBuf>, worktree_manager: WorktreeManager) -> Self {
        let root = repo_root.into();
        let prompt_loader = OriginMainPromptLoader::new(&root);
        let token_provider = worktree_manager.token_provider().cloned();
        Self {
            repo_root: root,
            update_repo_root: None,
            worktree_manager,
            prompt_loader,
            token_provider,
        }
    }

    #[must_use]
    pub fn with_update_repo_root(mut self, dir: impl Into<PathBuf>) -> Self {
        self.update_repo_root = Some(dir.into());
        self
    }

    /// Attaches a live Git authentication token provider resolved dynamically before each remote
    /// fetch against `repo_root` (propagated to the underlying [`WorktreeManager`]).
    ///
    /// Fetches against an independent `update_repo_root` (`update_repo_root != repo_root`) remain
    /// isolated and do not receive this token.
    #[must_use]
    pub fn with_token_provider(mut self, provider: GitTokenProvider) -> Self {
        self.worktree_manager = self.worktree_manager.with_token_provider(provider.clone());
        self.token_provider = Some(provider);
        self
    }

    fn resolve_token(&self) -> Result<Option<SecretString>, AgentPortError> {
        match &self.token_provider {
            Some(provider) => provider().map_err(|msg| {
                AgentPortError::Git(format!("failed to resolve git authentication token: {msg}"))
            }),
            None => Ok(None),
        }
    }
}

impl GitWorkspacePort for GitWorkspaceAdapter {
    fn refresh_origin_main_config(&self) -> Result<Option<String>, AgentPortError> {
        let token = self.resolve_token()?;
        refresh_origin_main_with_token(&self.repo_root, token.as_ref())
            .map_err(|e| AgentPortError::Git(e.to_string()))?;
        Ok(read_file_from_origin_main(&self.repo_root, CONFIG_REL_PATH).ok())
    }

    fn fetch_origin_main_sha(&self) -> Result<Option<String>, AgentPortError> {
        let (dir, token) = match self.update_repo_root.as_deref() {
            Some(update_dir) if !paths_equivalent(update_dir, &self.repo_root) => {
                // Keep `--update-repo-dir` fetches isolated: never send the target repository's
                // installation token to a distinct update repository's remote.
                (update_dir, None)
            }
            Some(update_dir) => (update_dir, self.resolve_token()?),
            None => (self.repo_root.as_path(), self.resolve_token()?),
        };
        refresh_origin_main_with_token(dir, token.as_ref())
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
        let token = self.resolve_token()?;
        is_origin_main_ancestor_with_token(workdir, token.as_ref())
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn merge_origin_main(&self, workdir: &Path) -> Result<MergeOriginMainResult, AgentPortError> {
        let token = self.resolve_token()?;
        merge_origin_main_with_token(workdir, token.as_ref())
            .map_err(|e| AgentPortError::Git(e.to_string()))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;

    fn run_git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_clone_pair(parent: &Path, name: &str) -> PathBuf {
        let origin = parent.join(format!("{name}-origin.git"));
        let seed = parent.join(format!("{name}-seed"));
        let clone = parent.join(format!("{name}-clone"));

        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&seed).unwrap();
        run_git_ok(&origin, &["init", "--bare", "--initial-branch=main"]);
        run_git_ok(&seed, &["init", "--initial-branch=main"]);
        run_git_ok(&seed, &["config", "user.name", "Synthetic Test Bot"]);
        run_git_ok(&seed, &["config", "user.email", "test-bot@example.invalid"]);
        std::fs::create_dir_all(seed.join(".fabrica")).unwrap();
        std::fs::write(seed.join(".fabrica/config.yml"), "version: 1\n").unwrap();
        run_git_ok(&seed, &["add", "."]);
        run_git_ok(&seed, &["commit", "-m", "chore: initial"]);
        run_git_ok(
            &seed,
            &["remote", "add", "origin", &origin.display().to_string()],
        );
        run_git_ok(&seed, &["push", "-u", "origin", "main"]);
        run_git_ok(
            parent,
            &[
                "clone",
                &origin.display().to_string(),
                &clone.display().to_string(),
            ],
        );
        clone
    }

    #[test]
    fn update_repo_root_isolation_skips_target_token_when_repos_differ() {
        let tmp = tempdir().unwrap();
        let target_clone = init_clone_pair(tmp.path(), "target");
        let update_clone = init_clone_pair(tmp.path(), "update");
        let wt_root = tempdir().unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let provider: GitTokenProvider = Arc::new(move || {
            let n = calls_clone.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(Some(SecretString::new(format!("ghs_target_token_{n}"))))
        });

        let wt_mgr =
            WorktreeManager::new(&target_clone, wt_root.path().join("wt-isolated"), &[]).unwrap();
        let adapter = GitWorkspaceAdapter::new(&target_clone, wt_mgr)
            .with_update_repo_root(&update_clone)
            .with_token_provider(provider.clone());

        // Distinct update_repo_root must NOT resolve or pass the target repository's token.
        let update_sha = adapter.fetch_origin_main_sha().unwrap();
        assert!(update_sha.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Target repo fetches still resolve fresh tokens dynamically.
        let cfg = adapter.refresh_origin_main_config().unwrap();
        assert!(cfg.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        assert!(adapter.is_origin_main_ancestor(&target_clone).unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // When update_repo_root is unset or equals repo_root, fetch_origin_main_sha uses the token.
        let wt_mgr_same =
            WorktreeManager::new(&target_clone, wt_root.path().join("wt-same"), &[]).unwrap();
        let same_adapter = GitWorkspaceAdapter::new(&target_clone, wt_mgr_same)
            .with_update_repo_root(&target_clone)
            .with_token_provider(provider);
        assert!(same_adapter.fetch_origin_main_sha().unwrap().is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
