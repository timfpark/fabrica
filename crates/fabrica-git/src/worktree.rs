use fabrica_core::convergence::{MergeOriginMainResult, PrDiffSnapshot};
use fabrica_core::secret::{SecretRedactor, SecretString};
use fabrica_core::worktree::{
    WorktreeHolder, WorktreePathError, issue_branch_name, validate_worktree_base_dir,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use uuid::Uuid;

const HOLDER_METADATA_FILE: &str = "fabrica-holder";

/// Structured conflict details when a pre-existing branch or worktree blocks setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeConflict {
    pub branch: Option<String>,
    pub existing_worktree_path: Option<PathBuf>,
    pub owner: Option<WorktreeHolder>,
    pub detail: String,
}

impl std::fmt::Display for WorktreeConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WorktreeError {
    #[error("git command failed ({args:?}): {stderr}")]
    GitCommand { args: Vec<String>, stderr: String },

    #[error("io error during worktree operation: {0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    InvalidPath(#[from] WorktreePathError),

    #[error("worktree invariant violated: {0}")]
    InvariantViolation(String),

    #[error("{0}")]
    AlreadyExists(Box<WorktreeConflict>),
}

fn run_git_raw(repo_dir: &Path, args: &[&str]) -> Result<String, WorktreeError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()?;

    if !output.status.success() {
        return Err(WorktreeError::GitCommand {
            args: args.iter().map(|s| (*s).to_string()).collect(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn run_git(repo_dir: &Path, args: &[&str]) -> Result<String, WorktreeError> {
    Ok(run_git_raw(repo_dir, args)?.trim().to_string())
}

/// Refreshes `origin/main` cleanly and returns its commit SHA.
pub fn refresh_origin_main(repo_root: &Path) -> Result<String, WorktreeError> {
    run_git(repo_root, &["fetch", "origin", "main", "--prune"])?;
    run_git(repo_root, &["rev-parse", "refs/remotes/origin/main"])
}

/// Ensures a PR commit SHA is present in the local repository object database by fetching
/// from `origin` (branch ref, `pull/<n>/head`, or direct SHA) after refreshing `origin/main`.
pub fn fetch_pr_commit(
    repo_root: &Path,
    pr_number: u64,
    head_sha: &str,
    head_ref: &str,
) -> Result<(), WorktreeError> {
    let _ = refresh_origin_main(repo_root)?;
    let commit_spec = format!("{head_sha}^{{commit}}");
    if run_git(repo_root, &["cat-file", "-e", &commit_spec]).is_ok() {
        return Ok(());
    }

    if !head_ref.trim().is_empty() {
        let branch_refspec = format!("refs/heads/{head_ref}:refs/remotes/origin/{head_ref}");
        let _ = run_git(repo_root, &["fetch", "origin", &branch_refspec]);
        if run_git(repo_root, &["cat-file", "-e", &commit_spec]).is_ok() {
            return Ok(());
        }
    }

    let pr_ref = format!("pull/{pr_number}/head");
    let _ = run_git(repo_root, &["fetch", "origin", &pr_ref]);
    if run_git(repo_root, &["cat-file", "-e", &commit_spec]).is_ok() {
        return Ok(());
    }

    let _ = run_git(repo_root, &["fetch", "origin", head_sha]);
    run_git(repo_root, &["cat-file", "-e", &commit_spec]).map(|_| ())
}

/// Computes the unified diff, diff stat, and changed file list for `base_branch...head_sha`.
pub fn compute_pr_diff(
    workdir: &Path,
    base_branch: &str,
    head_sha: &str,
) -> Result<PrDiffSnapshot, WorktreeError> {
    let base_ref = format!("refs/remotes/origin/{base_branch}");
    let range = format!("{base_ref}...{head_sha}");
    let unified_diff = run_git_raw(workdir, &["diff", "--unified=3", &range])?;
    let diff_stat = run_git(workdir, &["diff", "--stat", &range])?;
    // Disable rename detection so renaming/deleting a reserved path still reports the source path.
    let names_raw = run_git(workdir, &["diff", "--name-only", "--no-renames", &range])?;
    let changed_files = names_raw
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    Ok(PrDiffSnapshot {
        unified_diff,
        diff_stat,
        changed_files,
    })
}

/// Returns `true` when `refs/remotes/origin/main` is an ancestor of `HEAD` in `workdir`.
pub fn is_origin_main_ancestor(workdir: &Path) -> Result<bool, WorktreeError> {
    let _ = refresh_origin_main(workdir)?;
    let status = Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args([
            "merge-base",
            "--is-ancestor",
            "refs/remotes/origin/main",
            "HEAD",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .status()?;
    Ok(status.success())
}

/// Refreshes `origin/main` and merges it into `HEAD` in `workdir`.
///
/// If merge conflicts occur, leaves the worktree in the conflicted state so Stage 5c
/// (`conflict_resolution`) can inspect and resolve them, returning the unmerged file list.
pub fn merge_origin_main(workdir: &Path) -> Result<MergeOriginMainResult, WorktreeError> {
    if is_origin_main_ancestor(workdir)? {
        return Ok(MergeOriginMainResult::AlreadyUpToDate);
    }

    let output = Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(["merge", "--no-edit", "refs/remotes/origin/main"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()?;

    if output.status.success() {
        let new_head_sha = current_head_sha(workdir)?;
        return Ok(MergeOriginMainResult::MergedCleanly { new_head_sha });
    }

    let unmerged_raw = run_git(workdir, &["diff", "--name-only", "--diff-filter=U"])?;
    let conflict_files: Vec<String> = unmerged_raw
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();

    if !conflict_files.is_empty() {
        return Ok(MergeOriginMainResult::Conflicts { conflict_files });
    }

    Err(WorktreeError::GitCommand {
        args: vec![
            "merge".to_string(),
            "--no-edit".to_string(),
            "refs/remotes/origin/main".to_string(),
        ],
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    })
}

/// Aborts an in-progress merge in `workdir` (benign no-op if no merge is in progress).
pub fn abort_merge(workdir: &Path) -> Result<(), WorktreeError> {
    let _ = run_git(workdir, &["merge", "--abort"]);
    Ok(())
}

/// Reads a tracked file directly from `origin/main` without touching the working tree.
pub fn read_file_from_origin_main(
    repo_root: &Path,
    relative_path: &str,
) -> Result<String, WorktreeError> {
    let spec = format!("refs/remotes/origin/main:{relative_path}");
    run_git(repo_root, &["show", &spec])
}

/// Resolves the Git repository root (`--show-toplevel`) from `dir`.
pub fn resolve_repo_root(dir: &Path) -> Result<PathBuf, WorktreeError> {
    let raw = run_git(dir, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(raw))
}

/// Resolves `<owner>/<repo>` from the local Git `origin` remote URL.
pub fn resolve_origin_repo(dir: &Path) -> Result<String, WorktreeError> {
    let url = run_git(dir, &["remote", "get-url", "origin"])?;
    fabrica_core::pool::parse_owner_repo_from_git_url(&url).ok_or_else(|| {
        WorktreeError::InvariantViolation(format!(
            "could not parse <owner>/<repo> from git remote 'origin' URL '{url}'"
        ))
    })
}

/// Returns the current `HEAD` commit SHA in `workdir`.
pub fn current_head_sha(workdir: &Path) -> Result<String, WorktreeError> {
    run_git(workdir, &["rev-parse", "HEAD"])
}

/// Pushes `HEAD` to `origin/<branch>` using the agent's `GH_TOKEN` via an ephemeral
/// `GIT_ASKPASS` script (never embedding credentials in CLI arguments or remote URLs per ADR 0003).
pub fn push_branch_with_token(
    workdir: &Path,
    branch: &str,
    gh_token: Option<&SecretString>,
) -> Result<(), WorktreeError> {
    let refspec = format!("HEAD:refs/heads/{branch}");
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(workdir)
        .args(["push", "-u", "origin", &refspec])
        .env("GIT_TERMINAL_PROMPT", "0");

    // Never leak Copilot credentials into Git subprocesses.
    for (k, _) in std::env::vars() {
        if k == "COPILOT_GITHUB_TOKEN" || k.starts_with("COPILOT_PROVIDER_") {
            cmd.env_remove(&k);
        }
    }

    let mut redactor = SecretRedactor::new();
    let mut _askpass_dir: Option<tempfile::TempDir> = None;

    if let Some(token) = gh_token
        && !token.is_empty()
    {
        redactor.register(token);
        let dir = tempfile::Builder::new()
            .prefix("fabrica-git-askpass-")
            .tempdir()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        }
        let script_path = dir.path().join("askpass.sh");
        let script = "#!/bin/sh\ncase \"$1\" in\n  *Username*|*username*) printf '%s\\n' 'x-access-token' ;;\n  *) printf '%s\\n' \"$FABRICA_GIT_PUSH_TOKEN\" ;;\nesac\n";
        std::fs::write(&script_path, script)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700))?;
        }
        cmd.env("GIT_ASKPASS", &script_path)
            .env("FABRICA_GIT_PUSH_TOKEN", token.expose())
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "credential.helper")
            .env("GIT_CONFIG_VALUE_0", "");
        _askpass_dir = Some(dir);
    }

    let output = cmd.output()?;
    if !output.status.success() {
        let stderr = redactor.redact(String::from_utf8_lossy(&output.stderr).trim());
        return Err(WorktreeError::GitCommand {
            args: vec![
                "push".to_string(),
                "-u".to_string(),
                "origin".to_string(),
                refspec,
            ],
            stderr,
        });
    }

    Ok(())
}

/// RAII guard for a Git worktree (detached or feature branch).
///
/// Automatically removes only the resources created by this attempt (tracked by
/// `worktree_created` and `branch_created`, which are armed only after `git worktree add`
/// succeeds) when dropped or when [`WorktreeGuard::cleanup`] is invoked explicitly.
#[derive(Debug)]
pub struct WorktreeGuard {
    repo_root: PathBuf,
    path: PathBuf,
    branch: Option<String>,
    base_sha: String,
    worktree_created: bool,
    branch_created: bool,
    cleaned: bool,
}

impl WorktreeGuard {
    fn armed_detached(repo_root: PathBuf, path: PathBuf, base_sha: String) -> Self {
        Self {
            repo_root,
            path,
            branch: None,
            base_sha,
            worktree_created: true,
            branch_created: false,
            cleaned: false,
        }
    }

    fn armed_branch(repo_root: PathBuf, path: PathBuf, branch: String, base_sha: String) -> Self {
        Self {
            repo_root,
            path,
            branch: Some(branch),
            base_sha,
            worktree_created: true,
            branch_created: true,
            cleaned: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn branch(&self) -> Option<&str> {
        self.branch.as_deref()
    }

    /// Exact base commit SHA recorded when the worktree was created (used for Stage 3/5 invariants).
    pub fn base_sha(&self) -> &str {
        &self.base_sha
    }

    /// Verifies read-only stage invariants: working tree is clean and `HEAD` matches `expected_sha`.
    pub fn verify_clean_and_at_sha(&self, expected_sha: &str) -> Result<(), WorktreeError> {
        let status = run_git(&self.path, &["status", "--porcelain"])?;
        if !status.is_empty() {
            return Err(WorktreeError::InvariantViolation(format!(
                "worktree '{}' has uncommitted or untracked changes",
                self.path.display()
            )));
        }
        let head = run_git(&self.path, &["rev-parse", "HEAD"])?;
        if head != expected_sha {
            return Err(WorktreeError::InvariantViolation(format!(
                "worktree HEAD '{head}' drifted from expected '{expected_sha}'"
            )));
        }
        Ok(())
    }

    /// Explicitly performs forced worktree removal and local branch deletion for resources
    /// created by this guard.
    pub fn cleanup(mut self) -> Result<(), WorktreeError> {
        self.cleanup_inner()
    }

    fn cleanup_inner(&mut self) -> Result<(), WorktreeError> {
        if self.cleaned {
            return Ok(());
        }
        self.cleaned = true;

        if self.worktree_created {
            let path_str = self.path.display().to_string();
            if run_git(
                &self.repo_root,
                &["worktree", "remove", "--force", &path_str],
            )
            .is_err()
            {
                if self.path.exists() {
                    std::fs::remove_dir_all(&self.path)?;
                }
                let _ = run_git(&self.repo_root, &["worktree", "prune"]);
            }
        }

        if self.branch_created
            && let Some(branch) = &self.branch
        {
            let _ = run_git(&self.repo_root, &["branch", "-D", branch]);
        }

        Ok(())
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        let _ = self.cleanup_inner();
    }
}

/// Manages creation and lifecycle of isolated Git worktrees outside trusted parent folders.
#[derive(Debug, Clone)]
pub struct WorktreeManager {
    repo_root: PathBuf,
    base_dir: PathBuf,
    holder: Option<WorktreeHolder>,
}

impl WorktreeManager {
    /// Creates a `WorktreeManager` after verifying `base_dir` sits outside `repo_root`
    /// and outside every previously trusted parent folder (ADR 0003).
    pub fn new(
        repo_root: impl AsRef<Path>,
        base_dir: impl AsRef<Path>,
        trusted_dirs: &[PathBuf],
    ) -> Result<Self, WorktreeError> {
        let repo_root = canonicalize_best_effort(repo_root.as_ref());
        let base_dir = canonicalize_best_effort(base_dir.as_ref());
        validate_worktree_base_dir(&base_dir, &repo_root, trusted_dirs)?;
        std::fs::create_dir_all(&base_dir)?;
        Ok(Self {
            repo_root,
            base_dir,
            holder: None,
        })
    }

    /// Attaches holder metadata (`agent_login`, `run_id`, `pid`) written into each created
    /// worktree's Git admin directory for peer diagnostics.
    #[must_use]
    pub fn with_holder(mut self, holder: WorktreeHolder) -> Self {
        self.holder = Some(holder);
        self
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Creates a detached read-only worktree at `origin/main` (Stages 2 & 7).
    pub fn create_detached_at_origin_main(
        &self,
        label: &str,
    ) -> Result<WorktreeGuard, WorktreeError> {
        let origin_main_sha = refresh_origin_main(&self.repo_root)?;
        self.create_detached_at_commit(&origin_main_sha, label)
    }

    /// Creates a detached read-only worktree at an exact commit SHA (Stage 4 PR `headRefOid`).
    pub fn create_detached_at_commit(
        &self,
        commit_sha: &str,
        label: &str,
    ) -> Result<WorktreeGuard, WorktreeError> {
        let dir = self.unique_worktree_dir(label);
        check_path_conflict(&dir)?;
        let dir_str = dir.display().to_string();
        if let Err(err) = run_git(
            &self.repo_root,
            &["worktree", "add", "--detach", &dir_str, commit_sha],
        ) {
            return Err(self.classify_worktree_add_error(None, &dir, err));
        }

        let mut guard =
            WorktreeGuard::armed_detached(self.repo_root.clone(), dir.clone(), String::new());
        self.write_holder_metadata(&dir)?;
        guard.base_sha = run_git(&dir, &["rev-parse", "HEAD"])?;
        Ok(guard)
    }

    /// Fetches the PR head commit and creates a detached read-only Stage 4 review worktree.
    pub fn create_detached_review_worktree(
        &self,
        pr_number: u64,
        head_sha: &str,
        head_ref: &str,
    ) -> Result<WorktreeGuard, WorktreeError> {
        fetch_pr_commit(&self.repo_root, pr_number, head_sha, head_ref)?;
        self.create_detached_at_commit(head_sha, &format!("review-pr-{pr_number}"))
    }

    /// Creates a dedicated `issue/<n>-<slug>` feature worktree from `origin/main`
    /// and records the exact `base_sha`.
    ///
    /// Never deletes a pre-existing local branch or worktree; returns [`WorktreeError::AlreadyExists`]
    /// with conflicting owner/path diagnostics instead.
    pub fn create_feature_worktree(
        &self,
        issue_number: u64,
        title_or_slug: &str,
    ) -> Result<WorktreeGuard, WorktreeError> {
        let base_sha = refresh_origin_main(&self.repo_root)?;
        let branch = issue_branch_name(issue_number, title_or_slug);
        let dir = self.unique_worktree_dir(&format!("issue-{issue_number}"));

        self.check_branch_conflict(&branch)?;
        check_path_conflict(&dir)?;

        let dir_str = dir.display().to_string();
        if let Err(err) = run_git(
            &self.repo_root,
            &["worktree", "add", "-b", &branch, &dir_str, &base_sha],
        ) {
            return Err(self.classify_worktree_add_error(Some(&branch), &dir, err));
        }

        let guard =
            WorktreeGuard::armed_branch(self.repo_root.clone(), dir.clone(), branch, base_sha);
        self.write_holder_metadata(&dir)?;
        Ok(guard)
    }

    /// Reconstructs a local worktree from a remote PR branch after a restart (Stage 1 / Stage 5).
    ///
    /// Never deletes a pre-existing local branch or worktree; returns [`WorktreeError::AlreadyExists`]
    /// with conflicting owner/path diagnostics instead.
    pub fn reconstruct_remote_pr_worktree(
        &self,
        remote_branch: &str,
    ) -> Result<WorktreeGuard, WorktreeError> {
        let _ = refresh_origin_main(&self.repo_root)?;
        let refspec = format!("refs/heads/{remote_branch}:refs/remotes/origin/{remote_branch}");
        run_git(&self.repo_root, &["fetch", "origin", &refspec])?;

        let remote_ref = format!("refs/remotes/origin/{remote_branch}");
        let dir = self.unique_worktree_dir("pr-resume");

        self.check_branch_conflict(remote_branch)?;
        check_path_conflict(&dir)?;

        let dir_str = dir.display().to_string();
        if let Err(err) = run_git(
            &self.repo_root,
            &[
                "worktree",
                "add",
                "--track",
                "-b",
                remote_branch,
                &dir_str,
                &remote_ref,
            ],
        ) {
            return Err(self.classify_worktree_add_error(Some(remote_branch), &dir, err));
        }

        let mut guard = WorktreeGuard::armed_branch(
            self.repo_root.clone(),
            dir.clone(),
            remote_branch.to_string(),
            String::new(),
        );
        self.write_holder_metadata(&dir)?;
        guard.base_sha = run_git(&dir, &["merge-base", "refs/remotes/origin/main", "HEAD"])
            .or_else(|_| run_git(&dir, &["rev-parse", "HEAD"]))?;
        Ok(guard)
    }

    fn write_holder_metadata(&self, worktree_path: &Path) -> Result<(), WorktreeError> {
        let Some(holder) = &self.holder else {
            return Ok(());
        };
        let git_dir = resolve_worktree_git_dir(worktree_path)?;
        std::fs::write(git_dir.join(HOLDER_METADATA_FILE), holder.format_metadata())?;
        Ok(())
    }

    fn check_branch_conflict(&self, branch: &str) -> Result<(), WorktreeError> {
        if let Some(existing_path) = find_worktree_for_branch(&self.repo_root, branch) {
            let owner = read_worktree_holder(&existing_path);
            let owner_desc = owner
                .as_ref()
                .map_or_else(|| "unknown".to_string(), WorktreeHolder::display_summary);
            let detail = format!(
                "pre-existing branch '{branch}' is already checked out at worktree '{}' (owner: {owner_desc}); left untouched",
                existing_path.display()
            );
            return Err(WorktreeError::AlreadyExists(Box::new(WorktreeConflict {
                branch: Some(branch.to_string()),
                existing_worktree_path: Some(existing_path),
                owner,
                detail,
            })));
        }

        if local_branch_exists(&self.repo_root, branch) {
            let detail = format!(
                "pre-existing local branch '{branch}' already exists (no attached worktree, owner: unknown); left untouched"
            );
            return Err(WorktreeError::AlreadyExists(Box::new(WorktreeConflict {
                branch: Some(branch.to_string()),
                existing_worktree_path: None,
                owner: None,
                detail,
            })));
        }

        Ok(())
    }

    fn classify_worktree_add_error(
        &self,
        branch: Option<&str>,
        dir: &Path,
        err: WorktreeError,
    ) -> WorktreeError {
        if let Some(branch) = branch
            && let Err(conflict) = self.check_branch_conflict(branch)
        {
            return conflict;
        }
        if let Err(conflict) = check_path_conflict(dir) {
            return conflict;
        }
        err
    }

    fn unique_worktree_dir(&self, prefix: &str) -> PathBuf {
        let safe_prefix: String = prefix
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        self.base_dir.join(format!("{safe_prefix}-{short_id}"))
    }
}

fn check_path_conflict(dir: &Path) -> Result<(), WorktreeError> {
    if dir.exists() {
        let owner = read_worktree_holder(dir);
        let owner_desc = owner
            .as_ref()
            .map_or_else(|| "unknown".to_string(), WorktreeHolder::display_summary);
        let detail = format!(
            "pre-existing worktree path '{}' already exists (owner: {owner_desc}); left untouched",
            dir.display()
        );
        return Err(WorktreeError::AlreadyExists(Box::new(WorktreeConflict {
            branch: None,
            existing_worktree_path: Some(dir.to_path_buf()),
            owner,
            detail,
        })));
    }
    Ok(())
}

fn resolve_worktree_git_dir(worktree_path: &Path) -> Result<PathBuf, WorktreeError> {
    let raw = run_git(worktree_path, &["rev-parse", "--git-dir"])?;
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(worktree_path.join(path))
    }
}

fn read_worktree_holder(worktree_path: &Path) -> Option<WorktreeHolder> {
    let git_dir = resolve_worktree_git_dir(worktree_path).ok()?;
    let raw = std::fs::read_to_string(git_dir.join(HOLDER_METADATA_FILE)).ok()?;
    WorktreeHolder::parse_metadata(&raw)
}

fn local_branch_exists(repo_root: &Path, branch: &str) -> bool {
    let ref_name = format!("refs/heads/{branch}");
    Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["show-ref", "--verify", "--quiet", &ref_name])
        .env("GIT_TERMINAL_PROMPT", "0")
        .status()
        .is_ok_and(|s| s.success())
}

fn find_worktree_for_branch(repo_root: &Path, branch: &str) -> Option<PathBuf> {
    let porcelain = run_git_raw(repo_root, &["worktree", "list", "--porcelain"]).ok()?;
    let target_ref = format!("refs/heads/{branch}");
    let mut current_path: Option<PathBuf> = None;

    for line in porcelain.lines() {
        if let Some(path_str) = line.strip_prefix("worktree ") {
            current_path = Some(PathBuf::from(path_str.trim()));
        } else if let Some(branch_ref) = line.strip_prefix("branch ") {
            if branch_ref.trim() == target_ref {
                return current_path;
            }
        } else if line.trim().is_empty() {
            current_path = None;
        }
    }

    None
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if let Some(parent) = path.parent()
        && let Ok(canon_parent) = std::fs::canonicalize(parent)
        && let Some(name) = path.file_name()
    {
        return canon_parent.join(name);
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn git(dir: &Path, args: &[&str]) -> String {
        run_git(dir, args).expect("test git command should succeed")
    }

    fn init_origin_and_clone() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempdir().unwrap();
        let origin = root.path().join("origin.git");
        let clone = root.path().join("clone");
        let seed = root.path().join("seed");

        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&seed).unwrap();
        git(&origin, &["init", "--bare", "--initial-branch=main"]);
        git(&seed, &["init", "--initial-branch=main"]);
        git(&seed, &["config", "user.name", "Synthetic Test Bot"]);
        git(&seed, &["config", "user.email", "test-bot@example.invalid"]);
        std::fs::create_dir_all(seed.join(".fabrica")).unwrap();
        std::fs::write(seed.join(".fabrica/config.yml"), "version: 1\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-m", "chore: initial commit"]);
        git(
            &seed,
            &["remote", "add", "origin", &origin.display().to_string()],
        );
        git(&seed, &["push", "-u", "origin", "main"]);

        git(
            root.path(),
            &[
                "clone",
                &origin.display().to_string(),
                &clone.display().to_string(),
            ],
        );
        git(&clone, &["config", "user.name", "Synthetic Test Bot"]);
        git(
            &clone,
            &["config", "user.email", "test-bot@example.invalid"],
        );

        (root, origin, clone)
    }

    #[test]
    fn worktree_lifecycle_detached_feature_reconstruct_and_raii_cleanup() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_parent = tempdir().unwrap();
        let wt_base = wt_parent.path().join("fabrica-wt");

        let mgr = WorktreeManager::new(&clone, &wt_base, &[]).unwrap();

        // 1. Read config directly from origin/main
        let cfg_text = read_file_from_origin_main(&clone, ".fabrica/config.yml").unwrap();
        assert_eq!(cfg_text.trim(), "version: 1");

        // 2. Detached read-only worktree at origin/main + RAII drop cleanup
        let main_sha = refresh_origin_main(&clone).unwrap();
        let detached_path = {
            let guard = mgr.create_detached_at_origin_main("stage2").unwrap();
            assert_eq!(guard.base_sha(), main_sha);
            assert!(guard.path().exists());
            guard.verify_clean_and_at_sha(&main_sha).unwrap();
            guard.path().to_path_buf()
        };
        assert!(
            !detached_path.exists(),
            "RAII drop must remove detached worktree"
        );

        // 3. Feature worktree creation recording base_sha, push remote PR branch, then cleanup
        let pr_branch = {
            let guard = mgr.create_feature_worktree(8, "Bootstrap runner").unwrap();
            assert_eq!(guard.base_sha(), main_sha);
            assert_eq!(guard.branch(), Some("issue/8-bootstrap-runner"));
            std::fs::write(guard.path().join("hello.txt"), "hi\n").unwrap();
            git(guard.path(), &["add", "hello.txt"]);
            git(guard.path(), &["commit", "-m", "feat: add hello"]);
            git(
                guard.path(),
                &["push", "-u", "origin", "issue/8-bootstrap-runner"],
            );
            let pr_sha = git(guard.path(), &["rev-parse", "HEAD"]);
            let branch_name = guard.branch().unwrap().to_string();
            let wt_path = guard.path().to_path_buf();
            guard.cleanup().unwrap();
            assert!(!wt_path.exists());
            let branches = git(&clone, &["branch", "--list", &branch_name]);
            assert!(
                branches.is_empty(),
                "local branch must be deleted on cleanup"
            );

            // 4. Stage 4 detached worktree at exact PR headRefOid
            let review_guard = mgr.create_detached_at_commit(&pr_sha, "stage4").unwrap();
            assert_eq!(review_guard.base_sha(), pr_sha);
            review_guard.verify_clean_and_at_sha(&pr_sha).unwrap();
            review_guard.cleanup().unwrap();

            branch_name
        };

        // 5. Reconstruct remote PR branch worktree after simulated restart
        let resumed = mgr.reconstruct_remote_pr_worktree(&pr_branch).unwrap();
        assert_eq!(resumed.branch(), Some(pr_branch.as_str()));
        assert_eq!(resumed.base_sha(), main_sha);
        assert!(resumed.path().join("hello.txt").exists());
        let resumed_path = resumed.path().to_path_buf();
        resumed.cleanup().unwrap();
        assert!(!resumed_path.exists());
    }

    #[test]
    fn rejects_worktree_base_inside_trusted_parent_folder() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let trusted = tempdir().unwrap();
        let nested = trusted.path().join("sub/wt");

        let err =
            WorktreeManager::new(&clone, &nested, &[trusted.path().to_path_buf()]).unwrap_err();
        assert!(matches!(
            err,
            WorktreeError::InvalidPath(WorktreePathError::InsideTrustedParent { .. })
        ));
    }

    #[test]
    fn pr_diff_and_merge_origin_main_cover_clean_and_conflicting_paths() {
        let (tmp, origin, clone) = init_origin_and_clone();
        let wt_parent = tempdir().unwrap();
        let mgr = WorktreeManager::new(&clone, wt_parent.path().join("wt"), &[]).unwrap();

        // Create a feature branch and commit a file
        let feat = mgr.create_feature_worktree(12, "convergence").unwrap();
        std::fs::write(feat.path().join("shared.txt"), "branch-line\n").unwrap();
        git(feat.path(), &["add", "shared.txt"]);
        git(feat.path(), &["commit", "-m", "feat: add shared"]);
        let feat_sha = current_head_sha(feat.path()).unwrap();
        let feat_branch = feat.branch().unwrap().to_string();
        git(feat.path(), &["push", "-u", "origin", &feat_branch]);

        // Stage 4 detached review worktree + PR diff snapshot
        let review = mgr
            .create_detached_review_worktree(42, &feat_sha, &feat_branch)
            .unwrap();
        let diff = compute_pr_diff(review.path(), "main", &feat_sha).unwrap();
        assert_eq!(diff.changed_files, vec!["shared.txt".to_string()]);
        assert!(diff.unified_diff.contains("+branch-line"));
        review.cleanup().unwrap();

        // Already up to date before main advances
        assert!(matches!(
            merge_origin_main(feat.path()).unwrap(),
            MergeOriginMainResult::AlreadyUpToDate
        ));

        // Advance origin/main on a non-conflicting file -> clean merge
        let pusher = tmp.path().join("pusher");
        git(
            tmp.path(),
            &[
                "clone",
                &origin.display().to_string(),
                &pusher.display().to_string(),
            ],
        );
        git(&pusher, &["config", "user.name", "Synthetic Bot"]);
        git(&pusher, &["config", "user.email", "bot@example.invalid"]);
        std::fs::write(pusher.join("other.txt"), "main-only\n").unwrap();
        git(&pusher, &["add", "other.txt"]);
        git(&pusher, &["commit", "-m", "chore: advance main cleanly"]);
        git(&pusher, &["push", "origin", "main"]);

        assert!(!is_origin_main_ancestor(feat.path()).unwrap());
        let clean_res = merge_origin_main(feat.path()).unwrap();
        assert!(matches!(
            clean_res,
            MergeOriginMainResult::MergedCleanly { .. }
        ));
        assert!(is_origin_main_ancestor(feat.path()).unwrap());

        // Advance origin/main on the same file -> conflict detection + abort_merge
        std::fs::write(pusher.join("shared.txt"), "main-conflict\n").unwrap();
        git(&pusher, &["add", "shared.txt"]);
        git(&pusher, &["commit", "-m", "chore: conflicting main change"]);
        git(&pusher, &["push", "origin", "main"]);

        let conflict_res = merge_origin_main(feat.path()).unwrap();
        assert_eq!(
            conflict_res,
            MergeOriginMainResult::Conflicts {
                conflict_files: vec!["shared.txt".to_string()],
            }
        );
        abort_merge(feat.path()).unwrap();
        assert_eq!(git(feat.path(), &["status", "--porcelain"]), "");
        feat.cleanup().unwrap();
    }

    #[test]
    fn shared_clone_setup_failure_preserves_other_agents_worktree_and_reports_owner() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();

        let beta_holder = WorktreeHolder {
            agent_login: "agent-beta[bot]".to_string(),
            run_id: "run-beta-1".to_string(),
            pid: 2222,
        };
        let alpha_holder = WorktreeHolder {
            agent_login: "agent-alpha[bot]".to_string(),
            run_id: "run-alpha-1".to_string(),
            pid: 1111,
        };

        let beta_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(
                wt_root.path(),
                &beta_holder.agent_login,
            ),
            &[],
        )
        .unwrap()
        .with_holder(beta_holder.clone());
        let alpha_mgr = WorktreeManager::new(
            &clone,
            fabrica_core::worktree::agent_worktree_base_dir(
                wt_root.path(),
                &alpha_holder.agent_login,
            ),
            &[],
        )
        .unwrap()
        .with_holder(alpha_holder);

        assert_ne!(beta_mgr.base_dir(), alpha_mgr.base_dir());

        let beta_wt = beta_mgr
            .create_feature_worktree(45, "Implement timeline reconciler")
            .unwrap();
        let beta_path = beta_wt.path().to_path_buf();
        let beta_branch = beta_wt.branch().unwrap().to_string();

        // Holder metadata lives in `<git-dir>/fabrica-holder`, so the worktree stays clean.
        beta_wt.verify_clean_and_at_sha(beta_wt.base_sha()).unwrap();

        // Simulate live in-progress edits in Beta's worktree.
        let wip_file = beta_path.join("wip.rs");
        std::fs::write(&wip_file, "// beta live work\n").unwrap();

        // Alpha attempts to create a feature worktree for the same issue on the shared clone.
        let err = alpha_mgr
            .create_feature_worktree(45, "Implement timeline reconciler")
            .unwrap_err();
        match &err {
            WorktreeError::AlreadyExists(conflict) => {
                assert_eq!(conflict.branch.as_deref(), Some(beta_branch.as_str()));
                assert_eq!(
                    conflict.existing_worktree_path.as_deref(),
                    Some(beta_path.as_path())
                );
                assert_eq!(conflict.owner.as_ref(), Some(&beta_holder));
                assert!(conflict.detail.contains("@agent-beta[bot]"));
                assert!(conflict.detail.contains("run-beta-1"));
                assert!(conflict.detail.contains(&beta_path.display().to_string()));
            }
            other => panic!("expected AlreadyExists error, got {other:?}"),
        }

        // Beta's live worktree, uncommitted edits, and local branch must survive untouched.
        assert!(beta_path.exists(), "peer worktree directory must survive");
        assert_eq!(
            std::fs::read_to_string(&wip_file).unwrap(),
            "// beta live work\n"
        );
        assert!(
            !git(&clone, &["branch", "--list", &beta_branch]).is_empty(),
            "peer local branch must survive"
        );

        // Beta can still commit and clean up its own worktree normally.
        git(&beta_path, &["add", "wip.rs"]);
        git(&beta_path, &["commit", "-m", "feat: beta wip"]);
        beta_wt.cleanup().unwrap();
        assert!(!beta_path.exists());
    }

    #[test]
    fn preexisting_unattached_local_branch_is_never_deleted_on_setup_or_reconstruct() {
        let (_tmp, _origin, clone) = init_origin_and_clone();
        let wt_root = tempdir().unwrap();
        let mgr = WorktreeManager::new(&clone, wt_root.path().join("agent"), &[]).unwrap();

        // Simulate a human's local branch (not checked out in any worktree) with a unique commit.
        let branch = issue_branch_name(74, "human local work");
        git(&clone, &["checkout", "-b", &branch]);
        std::fs::write(clone.join("human.txt"), "do not delete\n").unwrap();
        git(&clone, &["add", "human.txt"]);
        git(&clone, &["commit", "-m", "wip: human commit"]);
        let human_sha = git(&clone, &["rev-parse", "HEAD"]);
        git(&clone, &["push", "-u", "origin", &branch]);
        git(&clone, &["checkout", "main"]);

        // 1. create_feature_worktree must fail without deleting the human's local branch.
        let setup_err = mgr
            .create_feature_worktree(74, "human local work")
            .unwrap_err();
        assert!(matches!(
            setup_err,
            WorktreeError::AlreadyExists(ref conflict)
                if conflict.branch.as_deref() == Some(branch.as_str())
                    && conflict.existing_worktree_path.is_none()
        ));
        assert_eq!(
            git(&clone, &["rev-parse", &format!("refs/heads/{branch}")]),
            human_sha,
            "human local branch must remain untouched after failed create_feature_worktree"
        );

        // 2. reconstruct_remote_pr_worktree must also fail without deleting the local branch.
        let recon_err = mgr.reconstruct_remote_pr_worktree(&branch).unwrap_err();
        assert!(matches!(
            recon_err,
            WorktreeError::AlreadyExists(ref conflict)
                if conflict.branch.as_deref() == Some(branch.as_str())
                    && conflict.existing_worktree_path.is_none()
        ));
        assert_eq!(
            git(&clone, &["rev-parse", &format!("refs/heads/{branch}")]),
            human_sha,
            "human local branch must remain untouched after failed reconstruct_remote_pr_worktree"
        );
    }
}
