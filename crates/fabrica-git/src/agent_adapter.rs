use crate::origin_main::OriginMainPromptLoader;
use crate::worktree::{
    GitTokenProvider, WorktreeGuard, WorktreeManager, abort_merge, compute_pr_diff,
    current_head_sha, ensure_pr_commit, is_ancestor, is_working_tree_clean, merge_sync_target,
    normalize_default_branch, paths_equivalent, push_branch_with_token,
    read_file_from_origin_branch, refresh_origin_branch_with_token, remote_branch_sha_with_token,
    resolve_local_default_branch,
};
use fabrica_core::agent::{AgentPortError, GitWorkspacePort, WorktreeLease};
use fabrica_core::convergence::{MergeOriginMainResult, PrDiffSnapshot, Stage5cTarget};
use fabrica_core::copilot::OriginMainReader;
use fabrica_core::prompt::{PromptOverrides, ScopedGuideSources};
use fabrica_core::secret::SecretString;
use fabrica_core::stage::ReasoningStage;
use fabrica_core::worktree::ReapedWorktree;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

mod security_review;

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
    token_provider: Option<GitTokenProvider>,
    lease_lost: Option<Arc<AtomicBool>>,
}

impl GitWorkspaceAdapter {
    pub fn new(repo_root: impl Into<PathBuf>, worktree_manager: WorktreeManager) -> Self {
        let root = repo_root.into();
        let default_branch = worktree_manager.default_branch().to_string();
        let prompt_loader = OriginMainPromptLoader::new(&root).with_default_branch(&default_branch);
        let token_provider = worktree_manager.token_provider().cloned();
        Self {
            repo_root: root,
            default_branch,
            update_repo_root: None,
            update_default_branch: None,
            worktree_manager,
            prompt_loader,
            token_provider,
            lease_lost: None,
        }
    }

    #[must_use]
    pub fn with_lease_fence(mut self, lost: Arc<AtomicBool>) -> Self {
        self.lease_lost = Some(lost);
        self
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

    /// Attaches a live Git authentication token provider resolved dynamically before each remote
    /// fetch or branch lookup against `repo_root` (propagated to the underlying [`WorktreeManager`]).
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

    fn check_push_lease(&self) -> Result<(), AgentPortError> {
        if self
            .lease_lost
            .as_ref()
            .is_some_and(|lost| lost.load(Ordering::Acquire))
        {
            return Err(AgentPortError::Git("runner lease ownership lost".into()));
        }
        Ok(())
    }
}

impl GitWorkspacePort for GitWorkspaceAdapter {
    fn verification_base(&self, head: &str) -> Result<String, AgentPortError> {
        if !fabrica_core::attempt::is_valid_sha40(head) {
            return Err(AgentPortError::Git("invalid verification head".into()));
        }
        let remote = format!("refs/remotes/origin/{}", self.default_branch);
        let base =
            crate::worktree::run_git(&self.repo_root, &["merge-base", "--all", &remote, head])
                .map_err(|e| AgentPortError::Git(e.to_string()))?;
        if !fabrica_core::attempt::is_valid_sha40(&base) {
            return Err(AgentPortError::Git(
                "expected a unique verification base".into(),
            ));
        }
        Ok(base)
    }

    fn verification_checkout(
        &self,
        sha: &str,
        overlay: Option<(&str, &str)>,
    ) -> Result<Box<dyn WorktreeLease>, AgentPortError> {
        if !fabrica_core::attempt::is_valid_sha40(sha) {
            return Err(AgentPortError::Git("invalid verification revision".into()));
        }
        let guard = self
            .worktree_manager
            .create_detached_at_commit(sha, "verify")
            .map_err(|e| AgentPortError::Git(e.to_string()))?;
        if let Some((head, path)) = overlay {
            if !fabrica_core::attempt::is_valid_sha40(head) {
                return Err(AgentPortError::Git("invalid overlay revision".into()));
            }
            crate::worktree::run_git(
                guard.path(),
                &[
                    "--literal-pathspecs",
                    "restore",
                    "--source",
                    head,
                    "--worktree",
                    "--",
                    path,
                ],
            )
            .map_err(|e| AgentPortError::Git(e.to_string()))?;
        }
        Ok(Box::new(WorktreeGuardLease(guard)))
    }

    fn refresh_origin_main_config(&self) -> Result<Option<String>, AgentPortError> {
        let token = self.resolve_token()?;
        refresh_origin_branch_with_token(&self.repo_root, &self.default_branch, token.as_ref())
            .map_err(|e| AgentPortError::Git(e.to_string()))?;
        Ok(
            read_file_from_origin_branch(&self.repo_root, &self.default_branch, CONFIG_REL_PATH)
                .ok(),
        )
    }

    fn fetch_origin_main_sha(&self) -> Result<Option<String>, AgentPortError> {
        let (dir, branch, token) = match self.update_repo_root.as_deref() {
            Some(update_dir) if !paths_equivalent(update_dir, &self.repo_root) => {
                // Keep `--update-repo-dir` fetches isolated: never send the target repository's
                // installation token to a distinct update repository's remote.
                let branch = self
                    .update_default_branch
                    .clone()
                    .unwrap_or_else(|| resolve_local_default_branch(update_dir));
                (update_dir, branch, None)
            }
            Some(update_dir) => {
                let branch = self
                    .update_default_branch
                    .clone()
                    .unwrap_or_else(|| self.default_branch.clone());
                (update_dir, branch, self.resolve_token()?)
            }
            None => (
                self.repo_root.as_path(),
                self.default_branch.clone(),
                self.resolve_token()?,
            ),
        };
        refresh_origin_branch_with_token(dir, &branch, token.as_ref())
            .map(Some)
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn load_prompt_overrides(
        &self,
        prompts_dir: &str,
        stage: ReasoningStage,
    ) -> Result<PromptOverrides, AgentPortError> {
        self.prompt_loader
            .load_prompt_overrides(prompts_dir, stage)
            .map_err(AgentPortError::Git)
    }

    fn origin_adr_blobs(
        &self,
    ) -> Result<std::collections::BTreeMap<String, String>, AgentPortError> {
        let origin = crate::worktree::origin_branch_ref(&self.default_branch);
        let tree = crate::worktree::run_git(
            &self.repo_root,
            &[
                "ls-tree",
                "-r",
                "--format=%(path)%x09%(objectname)",
                &origin,
                "--",
                "docs/adrs/",
            ],
        )
        .map_err(|e| AgentPortError::Git(e.to_string()))?;
        tree.lines()
            .map(|line| {
                line.split_once('\t')
                    .map(|(path, sha)| (path.to_owned(), sha.to_owned()))
                    .ok_or_else(|| AgentPortError::Git("invalid ADR tree entry".into()))
            })
            .collect()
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

    fn remote_branch_sha(&self, branch: &str) -> Result<Option<String>, AgentPortError> {
        let token = self.resolve_token()?;
        remote_branch_sha_with_token(&self.repo_root, branch, token.as_ref())
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn delete_remote_branch(&self, branch: &str, expected_sha: &str) -> Result<(), AgentPortError> {
        let token = self.resolve_token()?;
        let target = format!("refs/heads/{branch}");
        if branch == self.default_branch
            || !fabrica_core::attempt::is_valid_sha40(expected_sha)
            || crate::worktree::run_git(&self.repo_root, &["check-ref-format", &target]).is_err()
        {
            return Err(AgentPortError::Git("invalid branch deletion target".into()));
        }
        let url = |args: &[&str]| {
            crate::worktree::run_git(&self.repo_root, args)
                .map_err(|_| AgentPortError::Git("unverified origin for branch deletion".into()))
        };
        let fetch = url(&["remote", "get-url", "--all", "origin"])?;
        let push = url(&["remote", "get-url", "--push", "--all", "origin"])?;
        if fetch.lines().count() != 1 || fetch != push {
            return Err(AgentPortError::Git(
                "ambiguous origin for branch deletion".into(),
            ));
        }
        self.check_push_lease()?;
        crate::worktree::run_git_with_token(
            &self.repo_root,
            &[
                "push",
                &format!("--force-with-lease={target}:{expected_sha}"),
                "origin",
                &format!(":{target}"),
            ],
            token.as_ref(),
        )
        .map(|_| ())
        .map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn uses_push_token_for(&self, repo: &str) -> bool {
        let Ok(url) = crate::worktree::run_git(
            &self.repo_root,
            &["remote", "get-url", "--push", "--all", "origin"],
        ) else {
            return false;
        };
        if !url.starts_with("https://github.com/")
            || url.lines().count() != 1
            || !fabrica_core::pool::parse_owner_repo_from_git_url(&url)
                .is_some_and(|target| target.eq_ignore_ascii_case(repo))
        {
            return false;
        }
        // A configured HTTP header can supply a different identity ahead of GIT_ASKPASS.
        // Only exit 1 proves absence. Never capture the header or report the remote URL.
        crate::worktree::scrubbed_git_command(&self.repo_root)
            .args(["config", "--get-urlmatch", "http.extraheader", &url])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.code() == Some(1))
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

    fn recover_pr_diff(
        &self,
        pr_number: u64,
        target_sha: &str,
        head_sha: &str,
    ) -> Result<PrDiffSnapshot, AgentPortError> {
        let token = self.resolve_token()?;
        for sha in [head_sha, target_sha] {
            ensure_pr_commit(&self.repo_root, pr_number, sha, "", token.as_ref())
                .map_err(|e| AgentPortError::Git(e.to_string()))?;
        }
        crate::worktree::diff_against(&self.repo_root, target_sha, head_sha)
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn current_head_sha(&self, workdir: &Path) -> Result<String, AgentPortError> {
        current_head_sha(workdir).map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn is_working_tree_clean(&self, workdir: &Path) -> Result<bool, AgentPortError> {
        is_working_tree_clean(workdir).map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn commit_tracked_paths(
        &self,
        workdir: &Path,
        paths: &[&str],
        message: &str,
    ) -> Result<(), AgentPortError> {
        if paths.is_empty() {
            return Err(AgentPortError::Git("no tracked paths to commit".into()));
        }
        let mut args = vec![
            "--literal-pathspecs",
            "commit",
            "--only",
            "-m",
            message,
            "--",
        ];
        args.extend_from_slice(paths);
        crate::worktree::run_git(workdir, &args)
            .map(|_| ())
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn stage5c_target(
        &self,
        pr_number: u64,
        head_sha: &str,
        head_ref: &str,
    ) -> Result<Stage5cTarget, AgentPortError> {
        let token = self.resolve_token()?;
        let sha =
            refresh_origin_branch_with_token(&self.repo_root, &self.default_branch, token.as_ref())
                .map_err(|e| AgentPortError::Git(e.to_string()))?;
        ensure_pr_commit(
            &self.repo_root,
            pr_number,
            head_sha,
            head_ref,
            token.as_ref(),
        )
        .map_err(|e| AgentPortError::Git(e.to_string()))?;
        let is_ancestor = is_ancestor(&self.repo_root, &sha, head_sha)
            .map_err(|e| AgentPortError::Git(e.to_string()))?;
        Ok(Stage5cTarget { sha, is_ancestor })
    }

    fn is_sync_target_ancestor(
        &self,
        workdir: &Path,
        target_sha: &str,
    ) -> Result<bool, AgentPortError> {
        is_ancestor(workdir, target_sha, "HEAD").map_err(|e| AgentPortError::Git(e.to_string()))
    }

    fn merge_sync_target(
        &self,
        workdir: &Path,
        target_sha: &str,
    ) -> Result<MergeOriginMainResult, AgentPortError> {
        merge_sync_target(workdir, target_sha).map_err(|e| AgentPortError::Git(e.to_string()))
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
        self.check_push_lease()?;
        push_branch_with_token(workdir, branch, gh_token)
            .map_err(|e| AgentPortError::Git(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    mod security_review;

    use super::*;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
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
        std::fs::create_dir_all(seed.join(".fabrica")).unwrap();
        std::fs::write(seed.join(".fabrica/config.yml"), "version: 1\n").unwrap();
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
    fn verification_uses_merge_base_and_only_restores_the_committed_test() {
        let tmp = tempdir().unwrap();
        let (_, repo) = init_repo_with_branch(tmp.path(), "target", "trunk");
        let manager = WorktreeManager::new(&repo, tmp.path().join("wts"), &[]).unwrap();
        let adapter = GitWorkspaceAdapter::new(&repo, manager).with_default_branch("trunk");
        let base = git(&repo, &["rev-parse", "HEAD"]);
        std::fs::create_dir(repo.join("tests")).unwrap();
        let path = "tests/check.rs";
        std::fs::write(repo.join(path), "regression").unwrap();
        std::fs::write(repo.join("README.md"), "fixed").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "fix: synthetic regression"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        std::fs::write(repo.join(path), "not committed").unwrap();
        assert_eq!(adapter.verification_base(&head).unwrap(), base);
        let lease = adapter
            .verification_checkout(&base, Some((&head, path)))
            .unwrap();
        let dir = lease.path().to_owned();
        assert_eq!(
            std::fs::read_to_string(dir.join(path)).unwrap(),
            "regression"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("README.md")).unwrap(),
            "branch=trunk\n"
        );
        assert_eq!(git(&dir, &["rev-parse", "HEAD"]), base);
        drop(lease);
        assert!(!dir.exists());
        assert_eq!(
            std::fs::read_to_string(repo.join(path)).unwrap(),
            "not committed"
        );
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]), head);
    }

    #[test]
    fn workflow_push_requires_one_matching_https_destination_without_auth_overrides() {
        let tmp = tempdir().unwrap();
        let (_, repo) = init_repo_with_branch(tmp.path(), "target", "main");
        let manager = WorktreeManager::new(&repo, tmp.path().join("wts"), &[]).unwrap();
        let adapter = GitWorkspaceAdapter::new(&repo, manager);
        let target = "octo/demo";
        let url = "https://github.com/Octo/demo.git";
        assert!(!adapter.uses_push_token_for(target));
        git(
            &repo,
            &[
                "config",
                "remote.origin.pushurl",
                "git@github.com:octo/demo.git",
            ],
        );
        assert!(!adapter.uses_push_token_for(target));
        git(&repo, &["config", "remote.origin.pushurl", url]);
        assert!(adapter.uses_push_token_for(target));
        assert!(!adapter.uses_push_token_for("octo/other"));
        git(
            &repo,
            &[
                "config",
                "http.https://github.com/.extraheader",
                "Authorization: synthetic",
            ],
        );
        assert!(!adapter.uses_push_token_for(target));
        git(
            &repo,
            &["config", "--unset", "http.https://github.com/.extraheader"],
        );
        git(&repo, &["config", "--add", "remote.origin.pushurl", url]);
        assert!(!adapter.uses_push_token_for(target));
    }

    #[test]
    fn remote_branch_sha_reads_only_the_exact_live_head_without_changing_refs() {
        let tmp = tempdir().unwrap();
        let (origin, repo) = init_repo_with_branch(tmp.path(), "target", "main");
        let manager = WorktreeManager::new(&repo, tmp.path().join("wts"), &[]).unwrap();
        let adapter = GitWorkspaceAdapter::new(&repo, manager);
        let branch = "issue/11-work";
        let remote_refs = || git(&origin, &["--git-dir=.", "show-ref"]);
        assert_eq!(adapter.remote_branch_sha(branch).unwrap(), None);
        git(
            &repo,
            &["update-ref", "refs/remotes/origin/issue/11-work", "HEAD"],
        );
        git(&origin, &["--git-dir=.", "tag", branch]);
        git(
            &origin,
            &["--git-dir=.", "branch", "nested/refs/heads/issue/11-work"],
        );
        let refs = remote_refs();
        assert_eq!(adapter.remote_branch_sha(branch).unwrap(), None);
        assert_eq!(remote_refs(), refs);

        git(&origin, &["--git-dir=.", "branch", branch]);
        let refs = remote_refs();
        assert_eq!(
            adapter.remote_branch_sha(branch).unwrap(),
            Some(git(
                &origin,
                &["--git-dir=.", "rev-parse", "refs/heads/issue/11-work"]
            ))
        );
        assert_eq!(remote_refs(), refs);
    }

    #[test]
    fn branch_deletion_rejects_reuse_at_push_time_and_honors_runner_lease() {
        let tmp = tempdir().unwrap();
        let (origin, repo) = init_repo_with_branch(tmp.path(), "target", "main");
        let manager = WorktreeManager::new(&repo, tmp.path().join("wts"), &[]).unwrap();
        let lost = Arc::new(AtomicBool::new(false));
        let adapter = GitWorkspaceAdapter::new(&repo, manager).with_lease_fence(lost.clone());
        let branch = "issue/11-work";
        git(&origin, &["--git-dir=.", "branch", branch]);
        let head = adapter.remote_branch_sha(branch).unwrap().unwrap();
        assert!(
            adapter
                .delete_remote_branch(branch, &"d".repeat(40))
                .is_err()
        );
        assert!(adapter.delete_remote_branch("main", &head).is_err());
        lost.store(true, Ordering::Release);
        assert!(adapter.delete_remote_branch(branch, &head).is_err());
        assert_eq!(
            adapter.remote_branch_sha(branch).unwrap().as_ref(),
            Some(&head)
        );
        lost.store(false, Ordering::Release);
        adapter.delete_remote_branch(branch, &head).unwrap();
        assert_eq!(adapter.remote_branch_sha(branch).unwrap(), None);
    }

    #[test]
    fn remote_branch_sha_redacts_unreachable_origin_instead_of_reporting_absence() {
        let tmp = tempdir().unwrap();
        let (origin, repo) = init_repo_with_branch(tmp.path(), "synthetic-private-value", "main");
        let manager = WorktreeManager::new(&repo, tmp.path().join("wts"), &[]).unwrap();
        let adapter =
            GitWorkspaceAdapter::new(&repo, manager).with_token_provider(Arc::new(|| {
                Ok(Some(SecretString::new("synthetic-private-value")))
            }));
        std::fs::rename(origin, tmp.path().join("offline")).unwrap();
        let err = adapter
            .remote_branch_sha("issue/11-work")
            .unwrap_err()
            .to_string();
        assert!(err.contains("ls-remote"));
        assert!(err.contains("[REDACTED]"));
        assert!(!err.contains("synthetic-private-value"));
    }

    #[test]
    fn commit_tracked_paths_uses_literal_names_and_excludes_unrelated_staged_changes() {
        let tmp = tempdir().unwrap();
        let (_, repo) = init_repo_with_branch(tmp.path(), "target", "main");
        let manager = WorktreeManager::new(&repo, tmp.path().join("wts"), &[]).unwrap();
        let adapter = GitWorkspaceAdapter::new(&repo, manager);
        std::fs::write(repo.join("*.md"), "before").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "chore: seed literal name"]);
        std::fs::write(repo.join("README.md"), "unrelated").unwrap();
        git(&repo, &["add", "README.md"]);
        std::fs::write(repo.join("*.md"), "after").unwrap();
        adapter
            .commit_tracked_paths(&repo, &["*.md"], "fix(review): apply suggestion")
            .unwrap();
        assert_eq!(git(&repo, &["show", "HEAD:*.md"]), "after");
        assert_eq!(git(&repo, &["show", "HEAD:README.md"]), "branch=main");
        assert!(!adapter.is_working_tree_clean(&repo).unwrap());
    }

    #[test]
    fn working_tree_clean_checks_index_worktree_and_untracked_files() {
        let tmp = tempdir().unwrap();
        let (_, repo) = init_repo_with_branch(tmp.path(), "target", "main");
        let manager = WorktreeManager::new(&repo, tmp.path().join("wts"), &[]).unwrap();
        let adapter = GitWorkspaceAdapter::new(&repo, manager);
        assert!(adapter.is_working_tree_clean(&repo).unwrap());
        std::fs::write(repo.join("untracked"), "new").unwrap();
        assert!(!adapter.is_working_tree_clean(&repo).unwrap());
        std::fs::remove_file(repo.join("untracked")).unwrap();
        std::fs::write(repo.join("README.md"), "changed").unwrap();
        assert!(!adapter.is_working_tree_clean(&repo).unwrap());
        git(&repo, &["add", "README.md"]);
        assert!(!adapter.is_working_tree_clean(&repo).unwrap());
        assert!(adapter.is_working_tree_clean(tmp.path()).is_err());
    }

    #[test]
    fn recovered_diff_uses_original_pr_even_after_an_unrelated_landing() {
        let tmp = tempdir().unwrap();
        let (_, repo) = init_repo_with_branch(tmp.path(), "target", "trunk");
        let base = git(&repo, &["rev-parse", "HEAD"]);
        let seed = tmp.path().join("target-seed");
        std::fs::write(seed.join("change"), "original\n").unwrap();
        git(&seed, &["add", "change"]);
        git(&seed, &["commit", "-m", "feat: original"]);
        let head = git(&seed, &["rev-parse", "HEAD"]);
        git(&seed, &["push", "origin", "HEAD:refs/pull/12/head"]);
        std::fs::write(seed.join("unrelated"), "other PR\n").unwrap();
        git(&seed, &["add", "unrelated"]);
        git(&seed, &["commit", "-m", "feat: other PR"]);
        git(&seed, &["push", "origin", "trunk"]);
        let manager = WorktreeManager::new(&repo, tmp.path().join("wts"), &[]).unwrap();
        let adapter = GitWorkspaceAdapter::new(&repo, manager).with_default_branch("trunk");
        let diff = adapter.recover_pr_diff(12, &base, &head).unwrap();
        assert_eq!(diff.changed_files, ["change"]);
        assert!(diff.unified_diff.contains("+original"));
        assert!(!diff.unified_diff.contains("other PR"));
        assert!(adapter.recover_pr_diff(12, &base, &"f".repeat(40)).is_err());
    }

    #[test]
    fn stage5c_pins_trunk_against_the_pr_not_the_host_checkout() {
        let tmp = tempdir().unwrap();
        let (origin, repo) = init_repo_with_branch(tmp.path(), "target", "trunk");
        let branch = "issue/11-work";
        let head = git(&repo, &["rev-parse", "HEAD"]);
        git(&origin, &["--git-dir=.", "branch", branch]);
        let advance = || {
            git(&repo, &["commit", "--allow-empty", "-m", "chore: advance"]);
            git(&repo, &["push", "origin", "trunk"]);
            git(&repo, &["rev-parse", "HEAD"])
        };
        let pinned = advance();
        let manager = WorktreeManager::new(&repo, tmp.path().join("wts"), &[]).unwrap();
        let adapter = GitWorkspaceAdapter::new(&repo, manager).with_default_branch("trunk");
        let target = adapter.stage5c_target(11, &head, branch).unwrap();
        assert_eq!(target.sha, pinned);
        assert!(!target.is_ancestor);
        assert!(adapter.stage5c_target(11, "", branch).is_err());
        let next = advance();
        let wt = adapter.reconstruct_remote_pr_worktree(branch).unwrap();
        assert_eq!(
            adapter.merge_sync_target(wt.path(), &target.sha).unwrap(),
            MergeOriginMainResult::MergedCleanly {
                new_head_sha: pinned
            }
        );
        assert!(
            adapter
                .is_sync_target_ancestor(wt.path(), &target.sha)
                .unwrap()
        );
        assert!(!adapter.is_sync_target_ancestor(wt.path(), &next).unwrap());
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

        let target = adapter
            .stage5c_target(108, &expected_master_sha, "topic")
            .unwrap();
        assert_eq!(target.sha, expected_master_sha);
        assert!(target.is_ancestor);
        // Worktree created from adapter uses target's `master` as base and merges origin/master.
        let lease = adapter
            .create_feature_worktree(108, "non-main-adapter")
            .unwrap();
        assert!(
            adapter
                .is_sync_target_ancestor(lease.path(), &target.sha)
                .unwrap()
        );
        assert!(matches!(
            adapter
                .merge_sync_target(lease.path(), &target.sha)
                .unwrap(),
            MergeOriginMainResult::AlreadyUpToDate
        ));
    }

    #[test]
    fn update_repo_root_isolation_skips_target_token_when_repos_differ() {
        let tmp = tempdir().unwrap();
        let (_target_origin, target_clone) = init_repo_with_branch(tmp.path(), "target", "main");
        let (_update_origin, update_clone) = init_repo_with_branch(tmp.path(), "update", "main");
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

        let head = git(&target_clone, &["rev-parse", "HEAD"]);
        assert!(
            adapter
                .stage5c_target(12, &head, "topic")
                .unwrap()
                .is_ancestor
        );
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
