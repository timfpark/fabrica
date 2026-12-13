use crate::origin_main::OriginMainPromptLoader;
use crate::worktree::{
    WorktreeGuard, WorktreeManager, abort_merge, compute_pr_diff, current_head_sha,
    is_origin_branch_ancestor, merge_origin_branch, normalize_default_branch,
    push_branch_with_token, read_file_from_origin_branch, refresh_origin_branch,
    resolve_local_default_branch,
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
    default_branch: String,
    update_repo_root: Option<PathBuf>,
    update_default_branch: Option<String>,
    worktree_manager: WorktreeManager,
    prompt_loader: OriginMainPromptLoader,
}

impl GitWorkspaceAdapter {
    pub fn new(repo_root: impl Into<PathBuf>, worktree_manager: WorktreeManager) -> Self {
        let root = repo_root.into();
        let default_branch = worktree_manager.default_branch().to_string();
        let prompt_loader = OriginMainPromptLoader::new(&root).with_default_branch(&default_branch);
        Self {
            repo_root: root,
            default_branch,
            update_repo_root: None,
            update_default_branch: None,
            worktree_manager,
            prompt_loader,
        }
    }

    /// Overrides the remote default branch for target-repository operations (worktrees,
    /// prompts/guides, config refresh, and Stage 5c sync).
    #[must_use]
    pub fn with_default_branch(mut self, default_branch: impl Into<String>) -> Self {
        let raw = default_branch.into();
        let normalized = normalize_default_branch(Some(&raw)).to_string();
        self.worktree_manager = self.worktree_manager.with_default_branch(&normalized);
        self.prompt_loader = self.prompt_loader.with_default_branch(&normalized);
        self.default_branch = normalized;
        self
    }

    #[must_use]
    pub fn with_update_repo_root(mut self, dir: impl Into<PathBuf>) -> Self {
        self.update_repo_root = Some(dir.into());
        self
    }

    /// Sets the default branch tracked in `update_repo_root` for `--exit-on-main-update`
    /// independently of the target repository's `default_branch`.
    #[must_use]
    pub fn with_update_default_branch(mut self, branch: impl Into<String>) -> Self {
        let raw = branch.into();
        self.update_default_branch = Some(normalize_default_branch(Some(&raw)).to_string());
        self
    }
}

impl GitWorkspacePort for GitWorkspaceAdapter {
    fn refresh_origin_main_config(&self) -> Result<Option<String>, AgentPortError> {
        refresh_origin_branch(&self.repo_root, &self.default_branch)
            .map_err(|e| AgentPortError::Git(e.to_string()))?;
        Ok(
            read_file_from_origin_branch(&self.repo_root, &self.default_branch, CONFIG_REL_PATH)
                .ok(),
        )
    }

    fn fetch_origin_main_sha(&self) -> Result<Option<String>, AgentPortError> {
        let (dir, branch) = match &self.update_repo_root {
            Some(update_dir) => {
                let branch = self
                    .update_default_branch
                    .clone()
                    .unwrap_or_else(|| resolve_local_default_branch(update_dir));
                (update_dir.as_path(), branch)
            }
            None => (self.repo_root.as_path(), self.default_branch.clone()),
        };
        refresh_origin_branch(dir, &branch)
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
        read_file_from_origin_branch(&self.repo_root, &self.default_branch, relative_path).ok()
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
        is_origin_branch_ancestor(workdir, &self.default_branch)
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn merge_origin_main(&self, workdir: &Path) -> Result<MergeOriginMainResult, AgentPortError> {
        merge_origin_branch(workdir, &self.default_branch)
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
    use tempfile::tempdir;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("git command should spawn");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn init_repo_with_branch(root: &Path, name: &str, branch: &str) -> (PathBuf, PathBuf) {
        let origin = root.join(format!("{name}-origin.git"));
        let seed = root.join(format!("{name}-seed"));
        let clone = root.join(format!("{name}-clone"));
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&seed).unwrap();
        git(
            &origin,
            &["init", "--bare", &format!("--initial-branch={branch}")],
        );
        git(&seed, &["init", &format!("--initial-branch={branch}")]);
        git(&seed, &["config", "user.name", "Synthetic Bot"]);
        git(&seed, &["config", "user.email", "bot@example.invalid"]);
        std::fs::write(seed.join("README.md"), format!("branch={branch}\n")).unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-m", "chore: seed"]);
        git(
            &seed,
            &["remote", "add", "origin", &origin.display().to_string()],
        );
        git(&seed, &["push", "-u", "origin", branch]);
        git(
            root,
            &[
                "clone",
                &origin.display().to_string(),
                &clone.display().to_string(),
            ],
        );
        git(&clone, &["config", "user.name", "Synthetic Bot"]);
        git(&clone, &["config", "user.email", "bot@example.invalid"]);
        (origin, clone)
    }

    #[test]
    fn adapter_tracks_target_master_and_independent_update_repo_trunk() {
        let tmp = tempdir().unwrap();
        let (_target_origin, target_clone) = init_repo_with_branch(tmp.path(), "target", "master");
        let (_update_origin, update_clone) = init_repo_with_branch(tmp.path(), "update", "trunk");

        let wt_mgr = WorktreeManager::new(&target_clone, tmp.path().join("wts"), &[])
            .unwrap()
            .with_default_branch("master");
        let adapter = GitWorkspaceAdapter::new(&target_clone, wt_mgr)
            .with_update_repo_root(&update_clone)
            .with_update_default_branch("trunk");

        assert_eq!(
            adapter.read_origin_main_file("README.md").unwrap(),
            "branch=master"
        );

        let expected_trunk_sha = git(&update_clone, &["rev-parse", "refs/remotes/origin/trunk"]);
        let expected_master_sha = git(&target_clone, &["rev-parse", "refs/remotes/origin/master"]);
        assert_ne!(expected_trunk_sha, expected_master_sha);

        // fetch_origin_main_sha tracks update_repo_root's `trunk`, not target's `master`.
        let fetched_sha = adapter.fetch_origin_main_sha().unwrap();
        assert_eq!(fetched_sha, Some(expected_trunk_sha));

        // Worktree created from adapter uses target's `master` as base and merges origin/master.
        let lease = adapter
            .create_feature_worktree(108, "non-main-adapter")
            .unwrap();
        assert!(adapter.is_origin_main_ancestor(lease.path()).unwrap());
        assert!(matches!(
            adapter.merge_origin_main(lease.path()).unwrap(),
            MergeOriginMainResult::AlreadyUpToDate
        ));
    }
}
